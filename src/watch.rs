//! `anvil watch`: builds, then builds again whenever a file of the project changes, and runs a command after each build
//! that made something (to tell a running program its hot-reload module is new).

use crate::commands;
use crate::exec::{Summary, INTERRUPTED};
use crate::plan::{ActionKind, Plan};
use crate::project::{self, Model};
use crate::ui;
use crate::util::{self, slash};
use crate::BuildArgs;
use anyhow::{bail, Context, Result};
use notify::{Config, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

// A build starts once changes have settled this long (editors save in bursts), and at most this long after the first
const SETTLE: Duration = Duration::from_millis(150);
const LONGEST_WAIT: Duration = Duration::from_secs(1);

// How often a watch waiting for changes looks for Ctrl+C
const INTERRUPT_POLL: Duration = Duration::from_millis(100);

// Ctrl+C's exit code, as an interrupted `anvil test`'s
const INTERRUPTED_EXIT_CODE: i32 = 130;

// Folders no build reads: git's and Anvil's own
const IGNORED_FOLDER_NAMES: &[&str] = &[".git", ".anvil"];

// Editors' temporary, swap and backup files (vim's 4913 is its test of whether a folder is writable)
const EDITOR_FILE_SUFFIXES: &[&str] = &["~", ".swp", ".swx", ".tmp"];
const EDITOR_FILE_NAMES: &[&str] = &["4913"];

/// What a watch leaves alone, besides IGNORED_FOLDER_NAMES and editors' files: the output folders and the files Anvil
/// writes outside them, as `util::path_key`s.
#[derive(Default)]
struct Ignored {
    folders: Vec<String>,
    files: Vec<String>,
}

/// When the build after a burst of changes starts: SETTLE after the last change, LONGEST_WAIT after the first at most.
#[derive(Default)]
struct Debounce {
    first: Option<Instant>,
    last: Option<Instant>,
}

/// What is watched: the project's root and the path dependencies outside it, and what is left alone there.
#[derive(Default)]
struct Watched {
    root: PathBuf,
    folders: Vec<PathBuf>,
    ignored: Ignored,
}

impl Ignored {
    /// Leaves alone a folder and what is inside it, by each spelling of its path (macOS reports /var as /private/var).
    fn add_folder(&mut self, folder: &Path) {
        for spelling in spellings(folder) {
            self.folders.push(format!("{}/", util::path_key(&spelling).trim_end_matches('/')));
        }
    }

    fn add_file(&mut self, file: &Path) {
        for spelling in spellings(file) {
            self.files.push(util::path_key(&spelling));
        }
    }

    /// Whether a change to `path` is one a build has no use for.
    fn covers(&self, path: &Path) -> bool {
        let key = util::path_key(path);
        let in_folder = self
            .folders
            .iter()
            .any(|folder| key.starts_with(folder.as_str()) || key == folder.trim_end_matches('/'));
        let named = path
            .components()
            .any(|component| IGNORED_FOLDER_NAMES.iter().any(|name| component.as_os_str() == *name));
        let editor_file = path.file_name().is_some_and(|name| is_editor_file(&name.to_string_lossy()));

        in_folder || named || editor_file || self.files.contains(&key)
    }
}

impl Debounce {
    fn note(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    /// When the build starts, once a change came.
    fn deadline(&self) -> Option<Instant> {
        Some((self.last? + SETTLE).min(self.first? + LONGEST_WAIT))
    }
}

/// Builds, then again after every change, until Ctrl+C. `notify` runs after each build that made something.
pub fn watch(start_dir: &Path, build: &BuildArgs, names: &[String], include_tests: bool, notify: Option<&str>) -> Result<i32> {
    let (sender, receiver) = mpsc::channel();
    let config = Config::default().with_event_kinds(EventKindMask::CORE);
    let mut watcher = RecommendedWatcher::new(sender, config).context("starting to watch the project's files")?;
    let mut first = true;

    // Watched from the start: what changes during the first build is built next
    let mut watched = rewatch(&mut watcher, Watched::default(), watched_without_model(start_dir)?);

    loop {
        // Build, then watch what the project holds now (its manifests may have changed). After the first, a build with
        // nothing to do says nothing, not even what changed
        let built = commands::build_reporting(start_dir, build, names, include_tests, first);
        first = false;
        if INTERRUPTED.load(Ordering::Relaxed) {
            return Ok(INTERRUPTED_EXIT_CODE);
        }
        match built {
            // Watched before --notify's command runs, which may change files itself
            Ok((model, plan, summary)) => {
                watched = rewatch(&mut watcher, watched, watched_from_model(&model));
                if let Some(command) = notify.filter(|_| summary.ran > 0) {
                    run_notify(command, &model, &plan, &summary);
                }
            }

            // What was watched stays watched
            Err(error) => ui::error(&format!("{error:#}")),
        }
        ui::drop_held();
        if INTERRUPTED.load(Ordering::Relaxed) {
            return Ok(INTERRUPTED_EXIT_CODE);
        }

        // The next changes, named before the output of the build they start
        let Some(changed) = wait_for_changes(&receiver, &watched.ignored)? else {
            return Ok(INTERRUPTED_EXIT_CODE);
        };
        ui::hold_status("Changed", &describe_changes(&changed, &watched.root));
    }
}

/// Waits for changes a build may need, and returns them once they settle; None after Ctrl+C.
fn wait_for_changes(receiver: &Receiver<notify::Result<notify::Event>>, ignored: &Ignored) -> Result<Option<Vec<PathBuf>>> {
    let mut debounce = Debounce::default();
    let mut changed: Vec<PathBuf> = Vec::new();

    loop {
        if INTERRUPTED.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let now = Instant::now();
        if debounce.deadline().is_some_and(|deadline| now >= deadline) {
            // Temporary files come and go while a program saves: what is still there is what changed
            if changed.iter().any(|path| path.exists()) {
                changed.retain(|path| path.exists());
            }
            return Ok(Some(changed));
        }

        let wait = debounce
            .deadline()
            .map_or(INTERRUPT_POLL, |deadline| deadline.saturating_duration_since(now).min(INTERRUPT_POLL));
        match receiver.recv_timeout(wait) {
            Ok(Ok(event)) => {
                // Events may have been lost: anything may have changed
                if event.need_rescan() {
                    debounce.note(Instant::now());
                    continue;
                }
                if matches!(event.kind, EventKind::Access(_) | EventKind::Other) {
                    continue;
                }
                // A folder is modified when a file in it is made or removed, which has its own event
                let modified = matches!(event.kind, EventKind::Modify(_));
                let relevant = |path: &PathBuf| !ignored.covers(path) && !(modified && path.is_dir());
                for path in event.paths.into_iter().filter(relevant) {
                    debounce.note(Instant::now());
                    if !changed.contains(&path) {
                        changed.push(path);
                    }
                }
            }
            Ok(Err(error)) => ui::warn(&format!("watching files: {error}")),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the file watcher stopped"),
        }
    }
}

/// "src/game.cpp", "src/game.cpp and 3 more".
fn describe_changes(changed: &[PathBuf], root: &Path) -> String {
    let Some(first) = changed.first() else {
        return "files (some changes were missed)".into();
    };

    let first = spellings(root)
        .iter()
        .find_map(|root| util::strip_prefix_ci(first, root).map(|relative| slash(&relative)))
        .unwrap_or_else(|| slash(first));
    match changed.len() {
        1 => first,
        count => format!("{first} and {} more", count - 1),
    }
}

/// The folders to watch, and what to leave alone there: the project's root, the path dependencies outside it (not
/// git checkouts, which are not edited), their output folders and the files Anvil writes beside the sources.
fn watched_from_model(model: &Model) -> Watched {
    let git_cache = util::user_data_dir().join("git");
    let mut watched = Watched {
        root: model.root.clone(),
        folders: vec![model.root.clone()],
        ignored: Ignored::default(),
    };

    for package in &model.packages {
        let outside = util::strip_prefix_ci(&package.root, &model.root).is_none();
        let checkout = util::strip_prefix_ci(&package.root, &git_cache).is_some();
        if outside && !checkout && !watched.folders.contains(&package.root) {
            watched.folders.push(package.root.clone());
        }
        if let Ok(out_root) = project::output_root(&package.root, &package.manifest) {
            watched.ignored.add_folder(&out_root);
        }
    }
    watched.ignored.add_folder(&model.out_root);

    // compile_commands.json, and the IDE files `anvil ide` set up
    watched.ignored.add_file(&model.root.join("compile_commands.json"));
    for file in crate::ide::written_files(&model.root, &model.packages[0].name) {
        watched.ignored.add_file(&file);
        watched.ignored.add_folder(&file);
    }

    watched
}

/// Before the project loaded (or when its manifest is broken): the folder of the nearest anvil.toml, its `out` left
/// alone.
fn watched_without_model(start_dir: &Path) -> Result<Watched> {
    let start = util::absolute(&std::env::current_dir()?, start_dir);
    let root = start
        .ancestors()
        .find(|folder| folder.join(project::MANIFEST_NAME).is_file())
        .unwrap_or(&start)
        .to_path_buf();

    let mut watched = Watched {
        root: root.clone(),
        folders: vec![root.clone()],
        ignored: Ignored::default(),
    };
    watched.ignored.add_folder(&root.join("out"));

    Ok(watched)
}

/// Watches the folders newly in `wanted`, and stops watching those no longer there.
fn rewatch(watcher: &mut RecommendedWatcher, current: Watched, wanted: Watched) -> Watched {
    for folder in current.folders.iter().filter(|folder| !wanted.folders.contains(folder)) {
        let _ = watcher.unwatch(folder);
    }
    for folder in wanted.folders.iter().filter(|folder| !current.folders.contains(folder)) {
        if let Err(error) = watcher.watch(folder, RecursiveMode::Recursive) {
            ui::warn(&format!("cannot watch {}: {error}", slash(folder)));
        }
    }

    wanted
}

/// Runs `--notify`'s command through the shell and waits for it, its output shown; its failure is only a warning.
fn run_notify(command_line: &str, model: &Model, plan: &Plan, summary: &Summary) {
    let made: Vec<String> = made_files(plan, summary).iter().map(|file| slash(file)).collect();

    let mut command = shell_command(command_line);
    command.env("ANVIL_PROFILE", &model.profile.name).env("ANVIL_CHANGED", made.join("\n"));
    crate::job::end_with_anvil(&mut command);
    match command.status() {
        Ok(status) if status.success() => {}
        Ok(status) => ui::warn(&format!("--notify `{command_line}` failed ({status})")),
        Err(error) => ui::warn(&format!("--notify `{command_line}` could not start: {error}")),
    }
}

/// The programs and shared libraries a build linked (a hot-reload module's new file), in the plan's order.
fn made_files(plan: &Plan, summary: &Summary) -> Vec<PathBuf> {
    let mut linked: Vec<usize> = summary
        .succeeded
        .iter()
        .copied()
        .filter(|index| plan.actions[*index].kind == ActionKind::Link)
        .collect();
    linked.sort_unstable();

    linked
        .into_iter()
        .filter_map(|index| {
            let action = &plan.actions[index];
            match &action.hot_module {
                Some(hot_module) => hot_module.current(),
                None => action.outputs.first().cloned(),
            }
        })
        .collect()
}

/// A command line run by the system's shell: cmd on Windows (as written), sh elsewhere.
fn shell_command(command_line: &str) -> Command {
    if cfg!(windows) {
        let mut command = Command::new("cmd.exe");
        add_raw_arg(&mut command, &format!("/d /s /c \"{command_line}\""));
        command
    } else {
        let mut command = Command::new("sh");
        command.arg("-c").arg(command_line);
        command
    }
}

#[cfg(windows)]
fn add_raw_arg(command: &mut Command, text: &str) {
    use std::os::windows::process::CommandExt;

    command.raw_arg(text);
}

#[cfg(not(windows))]
fn add_raw_arg(command: &mut Command, text: &str) {
    command.arg(text);
}

/// A path as given, and as the file system spells it when that differs.
fn spellings(path: &Path) -> Vec<PathBuf> {
    let mut spellings = vec![path.to_path_buf()];
    let resolved = std::fs::canonicalize(path).ok().filter(|resolved| !cfg!(windows) && resolved != path);
    spellings.extend(resolved);

    spellings
}

fn is_editor_file(name: &str) -> bool {
    let jetbrains = name.contains("___jb_") && name.ends_with("___");

    jetbrains || name.starts_with(".#") || EDITOR_FILE_NAMES.contains(&name) || EDITOR_FILE_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_alone_outputs_anvils_folders_and_editors_files() {
        let root = std::env::temp_dir().join("anvil_watch_ignored");
        let mut ignored = Ignored::default();
        ignored.add_folder(&root.join("out"));
        ignored.add_file(&root.join("compile_commands.json"));

        for path in [
            "out/debug/game.dll",
            "out",
            ".git/index",
            "sub/.anvil/ide.toml",
            "compile_commands.json",
            "src/game.cpp~",
            "src/.#game.cpp",
            "src/.game.cpp.swp",
            "src/.game.cpp.swx",
            "src/4913",
            "src/game.cpp.tmp",
            "src/game.cpp___jb_tmp___",
            "src/game.cpp___jb_old___",
        ] {
            assert!(ignored.covers(&root.join(path)), "{path}");
        }
        for path in ["src/game.cpp", "anvil.toml", "output/x.cpp", "sub/compile_commands.json", "src/49130.cpp"] {
            assert!(!ignored.covers(&root.join(path)), "{path}");
        }
    }

    #[test]
    fn a_build_starts_once_changes_settle_or_after_the_longest_wait() {
        let start = Instant::now();
        let mut debounce = Debounce::default();
        assert_eq!(debounce.deadline(), None);

        // One change: SETTLE after it
        debounce.note(start);
        assert_eq!(debounce.deadline(), Some(start + SETTLE));

        // A burst moves it on, but never past LONGEST_WAIT after the first
        debounce.note(start + Duration::from_millis(100));
        assert_eq!(debounce.deadline(), Some(start + Duration::from_millis(100) + SETTLE));
        for step in 1..20 {
            debounce.note(start + Duration::from_millis(100 * step));
        }
        assert_eq!(debounce.deadline(), Some(start + LONGEST_WAIT));
    }

    #[test]
    fn names_the_first_change_and_counts_the_rest() {
        let root = Path::new("/project");
        assert_eq!(describe_changes(&[root.join("src/game.cpp")], root), "src/game.cpp");
        let three = [root.join("src/a.cpp"), root.join("src/b.cpp"), root.join("anvil.toml")];
        assert_eq!(describe_changes(&three, root), "src/a.cpp and 2 more");
        assert_eq!(describe_changes(&[], root), "files (some changes were missed)");
    }
}
