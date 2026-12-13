//! Hot-reload modules (`hot-reload = true`): each link writes a new numbered file (game.7.dll with game.7.pdb,
//! libgame.7.so), so a module a program has loaded, or a PDB a debugger holds, never blocks the next link. A pointer
//! file beside the normal one (game.dll.hot) names the current file, for the program that loads it.

use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Stands for the link's number in a hot-reload link's arguments, filled in when the link runs: the command stays the
/// same from build to build, so a build with nothing to do stays one.
pub const VERSION_PLACEHOLDER: &str = "{hot-version}";

// The pointer file is the normal file's name with this extension added (game.dll.hot)
const POINTER_EXTENSION: &str = "hot";

// The files of one version besides the binary: the MSVC linkers' debug information and incremental state
const COMPANION_EXTENSIONS: &[&str] = &["pdb", "ilk"];

// Tries at replacing the pointer while a program reads it (Windows refuses to replace a file opened without sharing
// its deletion, as fopen and std::ifstream open it), a few milliseconds apart; then it is rewritten in place
const POINTER_REPLACE_ATTEMPTS: usize = 15;
const POINTER_REPLACE_PAUSE: Duration = Duration::from_millis(20);

/// A hot-reload link's files: the normal file name (game.dll), which only names the others, and its pointer file.
#[derive(Debug, Clone)]
pub struct HotModule {
    pub binary: PathBuf,
    pub pointer: PathBuf,
}

impl HotModule {
    pub fn new(binary: &Path) -> HotModule {
        HotModule {
            binary: binary.to_path_buf(),
            pointer: pointer_path(binary),
        }
    }

    /// The number the next link takes: above the pointer's and every version's in the folder, so no number is used
    /// twice (a program's loader caches a module by its path).
    pub fn next_version(&self) -> u64 {
        let pointed = self.pointed_version();
        let found = self.folder_entries().iter().filter_map(|name| self.version_of(name)).max();

        pointed.max(found).unwrap_or(0) + 1
    }

    /// The file of version `version` (game.7.dll).
    pub fn versioned(&self, version: u64) -> PathBuf {
        self.binary.with_file_name(versioned_name(&self.file_name(), &version.to_string()))
    }

    /// The newest version's file when it is newer than the one the pointer names: a link whose pointer could not be
    /// written, which the next build makes again.
    pub fn newer_than_pointer(&self) -> Option<PathBuf> {
        let pointed = self.pointed_version();
        let binary_names = self.folder_entries().into_iter().filter(|name| self.is_binary(name));
        let newest = binary_names.filter_map(|name| self.version_of(&name)).max()?;

        (Some(newest) > pointed).then(|| self.versioned(newest))
    }

    /// The number of the version the pointer names.
    pub fn pointed_version(&self) -> Option<u64> {
        self.version_of(std::fs::read_to_string(&self.pointer).ok()?.trim())
    }

    /// The file the pointer names, when it names one.
    pub fn current(&self) -> Option<PathBuf> {
        let name = std::fs::read_to_string(&self.pointer).ok()?;
        let name = name.trim();
        if name.is_empty() || name.contains(['/', '\\']) {
            return None;
        }

        Some(self.binary.with_file_name(name))
    }

    /// Points the pointer file at version `version`: written beside it, then renamed over it, so a program never reads
    /// half of it. A program holding it open without sharing its deletion (fopen, std::ifstream) has it rewritten in
    /// place instead, once it held it a few hundred milliseconds.
    pub fn point_at(&self, version: u64) -> Result<()> {
        let name = versioned_name(&self.file_name(), &version.to_string());
        let text = format!("{name}\n");
        let temporary = self.pointer.with_extension(format!("{POINTER_EXTENSION}.tmp{}", std::process::id()));
        std::fs::write(&temporary, &text).with_context(|| format!("writing {}", temporary.display()))?;

        // Replaced whole
        let mut attempt = 1;
        let refused = loop {
            match std::fs::rename(&temporary, &self.pointer) {
                Ok(()) => return Ok(()),
                Err(_) if attempt < POINTER_REPLACE_ATTEMPTS => {
                    attempt += 1;
                    std::thread::sleep(POINTER_REPLACE_PAUSE);
                }
                Err(error) => break error,
            }
        };
        let _ = std::fs::remove_file(&temporary);

        // Else rewritten where it is, which a reader sharing writing allows: the line is written at once, and never
        // shorter than the last (the number only grows)
        let rewrite = || -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new().write(true).open(&self.pointer)?;
            file.write_all(text.as_bytes())?;
            file.set_len(text.len() as u64)
        };
        rewrite().map_err(|error| {
            anyhow::anyhow!(
                "{} is held open by a program that lets Anvil neither replace it ({refused}) nor write it ({error})",
                self.pointer.display()
            )
        })
    }

    /// Deletes the versions before the previous one (`current` - 1 stays, and `previous`, the one the pointer named
    /// before: a program that just read the pointer may be loading it). A version whose binary cannot be deleted (a loaded module) keeps its PDB too, for a debugger that
    /// attaches later; a file that cannot be deleted is left for the next link.
    pub fn remove_old_versions(&self, current: u64, previous: Option<u64>) {
        let folder = self.binary.parent().unwrap_or(Path::new(""));
        let entries = self.folder_entries();
        let stale = self.stale_names(&entries, current, previous);
        let versions: BTreeSet<u64> = stale.iter().filter_map(|name| self.version_of(name)).collect();

        for version in versions {
            let binary = self.versioned(version);
            if binary.exists() && std::fs::remove_file(&binary).is_err() {
                continue;
            }
            for name in stale.iter().filter(|name| self.version_of(name) == Some(version)) {
                let _ = std::fs::remove_file(folder.join(name));
            }
        }
    }

    /// Every version's files and the pointer, for `anvil clean <target>`.
    pub fn all_files(&self) -> Vec<PathBuf> {
        let folder = self.binary.parent().unwrap_or(Path::new(""));
        let mut files: Vec<PathBuf> = self
            .folder_entries()
            .into_iter()
            .filter(|name| self.version_of(name).is_some())
            .map(|name| folder.join(name))
            .collect();
        files.push(self.pointer.clone());

        files
    }

    /// The names among `names` of versions below `current` - 1, but `previous`.
    fn stale_names<'n>(&self, names: &'n [String], current: u64, previous: Option<u64>) -> Vec<&'n str> {
        names
            .iter()
            .filter(|name| {
                self.version_of(name)
                    .is_some_and(|version| version + 1 < current && Some(version) != previous)
            })
            .map(String::as_str)
            .collect()
    }

    /// The number of a version's file (game.7.dll, game.7.pdb), or None for any other name.
    fn version_of(&self, name: &str) -> Option<u64> {
        let file_name = self.file_name();
        let (stem, extension) = split_extension(&file_name);
        let rest = name.strip_prefix(stem)?.strip_prefix('.')?;

        let extensions = extension.into_iter().chain(COMPANION_EXTENSIONS.iter().copied());
        let number = extensions
            .filter_map(|extension| rest.strip_suffix(extension)?.strip_suffix('.'))
            .next()
            .or_else(|| extension.is_none().then_some(rest))?;
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }

        number.parse().ok()
    }

    /// A version's binary (game.7.dll), not its PDB.
    fn is_binary(&self, name: &str) -> bool {
        self.version_of(name)
            .is_some_and(|version| versioned_name(&self.file_name(), &version.to_string()) == name)
    }

    fn file_name(&self) -> String {
        self.binary.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    fn folder_entries(&self) -> Vec<String> {
        let folder = self.binary.parent().unwrap_or(Path::new(""));
        std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }
}

/// The pointer file of a hot-reload module's normal file: game.dll.hot.
pub fn pointer_path(binary: &Path) -> PathBuf {
    let mut name = binary.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{POINTER_EXTENSION}"));
    binary.with_file_name(name)
}

/// A version's file name: the number before the extension (game.dll -> game.7.dll, libgame.so -> libgame.7.so).
pub fn versioned_name(file_name: &str, version: &str) -> String {
    match split_extension(file_name) {
        (stem, Some(extension)) => format!("{stem}.{version}.{extension}"),
        (stem, None) => format!("{stem}.{version}"),
    }
}

/// A file name's stem and extension, at its last dot (none for a name without one, or one starting with it).
fn split_extension(file_name: &str) -> (&str, Option<&str>) {
    match file_name.rfind('.') {
        Some(dot) if dot > 0 => (&file_name[..dot], Some(&file_name[dot + 1..])),
        _ => (file_name, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(name: &str) -> HotModule {
        HotModule::new(&Path::new("out").join(name))
    }

    #[test]
    fn versions_go_before_the_extension() {
        assert_eq!(versioned_name("game.dll", "7"), "game.7.dll");
        assert_eq!(versioned_name("libgame.so", "12"), "libgame.12.so");
        assert_eq!(versioned_name("libgame.dylib", VERSION_PLACEHOLDER), "libgame.{hot-version}.dylib");
        assert_eq!(versioned_name("game.core.dll", "3"), "game.core.3.dll");
        assert_eq!(versioned_name("game", "3"), "game.3");
        assert_eq!(pointer_path(Path::new("out/game.dll")), Path::new("out/game.dll.hot"));
    }

    #[test]
    fn reads_the_numbers_of_its_own_versions_only() {
        let game = module("game.dll");
        assert_eq!(game.version_of("game.7.dll"), Some(7));
        assert_eq!(game.version_of("game.12.pdb"), Some(12));
        assert_eq!(game.version_of("game.3.ilk"), Some(3));
        for other in [
            "game.dll",
            "game.dll.hot",
            "game.x.dll",
            "game.7.exe",
            "game.core.7.dll",
            "game..dll",
            "games.7.dll",
            "game.-1.dll",
        ] {
            assert_eq!(game.version_of(other), None, "{other}");
        }

        // A module whose name has a dot is not another's version
        assert_eq!(module("game.core.dll").version_of("game.core.4.dll"), Some(4));
        assert_eq!(game.version_of("game.core.4.dll"), None);

        let linux = module("libgame.so");
        assert_eq!(linux.version_of("libgame.5.so"), Some(5));
        assert_eq!(linux.version_of("libgame.so.5"), None);
    }

    #[test]
    fn old_versions_go_but_the_previous_one() {
        let game = module("game.dll");
        let names: Vec<String> = [
            "game.1.dll",
            "game.1.pdb",
            "game.2.dll",
            "game.3.dll",
            "game.3.pdb",
            "game.4.dll",
            "game.dll.hot",
            "other.1.dll",
        ]
        .map(String::from)
        .to_vec();

        assert_eq!(game.stale_names(&names, 4, Some(3)), ["game.1.dll", "game.1.pdb", "game.2.dll"]);
        assert_eq!(game.stale_names(&names, 2, Some(1)), Vec::<&str>::new());

        // The version the pointer named before a link that failed to point it elsewhere stays too
        assert_eq!(game.stale_names(&names, 4, Some(1)), ["game.2.dll"]);
    }

    #[test]
    fn numbers_only_grow_and_the_pointer_names_the_current_file() {
        let folder = std::env::temp_dir().join(format!("anvil_hot_reload_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let game = HotModule::new(&folder.join("game.dll"));

        // Nothing yet: 1; then above the pointer's and every file's, a lone PDB included
        assert_eq!(game.next_version(), 1);
        assert_eq!(game.current(), None);
        game.point_at(4).unwrap();
        assert_eq!(game.next_version(), 5);
        std::fs::write(folder.join("game.9.pdb"), "").unwrap();
        assert_eq!(game.next_version(), 10);
        assert_eq!(game.current(), Some(folder.join("game.4.dll")));
        assert_eq!(std::fs::read_to_string(&game.pointer).unwrap(), "game.4.dll\n");

        // A newer binary than the pointer's is a link whose pointer was not written; a lone PDB is not
        assert_eq!(game.newer_than_pointer(), None);
        for version in [8, 9] {
            std::fs::write(game.versioned(version), "").unwrap();
        }
        assert_eq!(game.newer_than_pointer(), Some(folder.join("game.9.dll")));

        // Cleaning: the versions before the previous one, then everything
        game.remove_old_versions(10, Some(9));
        assert!(!folder.join("game.8.dll").exists());
        assert!(folder.join("game.9.dll").exists() && folder.join("game.9.pdb").exists());
        let mut all = game.all_files();
        all.sort();
        assert_eq!(all, [folder.join("game.9.dll"), folder.join("game.9.pdb"), folder.join("game.dll.hot")]);

        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A file opened as a loaded DLL or a C runtime's fopen holds it: no sharing of its deletion (Windows).
    #[cfg(windows)]
    fn hold(file: &Path, share_mode: u32) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).share_mode(share_mode).open(file).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_held_version_keeps_its_pdb_and_a_held_pointer_is_rewritten() {
        const SHARE_READ: u32 = 1;
        const SHARE_WRITE: u32 = 2;

        let folder = std::env::temp_dir().join(format!("anvil_hot_reload_held_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let game = HotModule::new(&folder.join("game.dll"));

        // Version 1 still loaded keeps its PDB; version 2, released, goes whole
        for version in [1, 2, 3, 4] {
            std::fs::write(game.versioned(version), "").unwrap();
            std::fs::write(folder.join(format!("game.{version}.pdb")), "").unwrap();
        }
        let loaded = hold(&game.versioned(1), SHARE_READ);
        game.remove_old_versions(4, Some(3));
        assert!(folder.join("game.1.dll").exists() && folder.join("game.1.pdb").exists());
        assert!(!folder.join("game.2.dll").exists() && !folder.join("game.2.pdb").exists());
        drop(loaded);
        game.remove_old_versions(4, Some(3));
        assert!(!folder.join("game.1.dll").exists() && !folder.join("game.1.pdb").exists());

        // A pointer held open as fopen holds it is rewritten where it is
        game.point_at(9).unwrap();
        let reader = hold(&game.pointer, SHARE_READ | SHARE_WRITE);
        game.point_at(10).unwrap();
        assert_eq!(std::fs::read_to_string(&game.pointer).unwrap(), "game.10.dll\n");
        drop(reader);

        // One held without sharing writing either cannot be pointed elsewhere, and says so
        let reader = hold(&game.pointer, SHARE_READ);
        let error = game.point_at(11).unwrap_err().to_string();
        assert!(error.contains("held open by a program"), "{error}");
        drop(reader);
        assert_eq!(std::fs::read_to_string(&game.pointer).unwrap(), "game.10.dll\n");
        assert_eq!(file_names(&folder).iter().filter(|name| name.contains(".tmp")).count(), 0);

        let _ = std::fs::remove_dir_all(&folder);
    }

    #[cfg(windows)]
    fn file_names(folder: &Path) -> Vec<String> {
        std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }
}
