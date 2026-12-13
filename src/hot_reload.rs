//! Hot-reload modules (`hot-reload = true`): each link writes a new numbered file (game.7.dll with game.7.pdb,
//! libgame.7.so), so a module a program has loaded, or a PDB a debugger holds, never blocks the next link. A pointer
//! file beside the normal one (game.dll.hot) names the current file, for the program that loads it.

use anyhow::{Context, Result};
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
// its deletion), a few milliseconds apart
const POINTER_WRITE_ATTEMPTS: usize = 50;
const POINTER_WRITE_PAUSE: Duration = Duration::from_millis(20);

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
        let pointed = std::fs::read_to_string(&self.pointer).ok().and_then(|name| self.version_of(name.trim()));
        let found = self.folder_entries().iter().filter_map(|name| self.version_of(name)).max();

        pointed.max(found).unwrap_or(0) + 1
    }

    /// The file of version `version` (game.7.dll).
    pub fn versioned(&self, version: u64) -> PathBuf {
        self.binary.with_file_name(versioned_name(&self.file_name(), &version.to_string()))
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
    /// half of it.
    pub fn point_at(&self, version: u64) -> Result<()> {
        let name = versioned_name(&self.file_name(), &version.to_string());
        let temporary = self.pointer.with_extension(format!("{POINTER_EXTENSION}.tmp{}", std::process::id()));
        std::fs::write(&temporary, format!("{name}\n")).with_context(|| format!("writing {}", temporary.display()))?;

        let mut attempt = 1;
        loop {
            match std::fs::rename(&temporary, &self.pointer) {
                Ok(()) => return Ok(()),
                Err(_) if attempt < POINTER_WRITE_ATTEMPTS => {
                    attempt += 1;
                    std::thread::sleep(POINTER_WRITE_PAUSE);
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&temporary);
                    return Err(error).with_context(|| format!("replacing {}", self.pointer.display()));
                }
            }
        }
    }

    /// Deletes the versions before the previous one (`current` - 1 stays: a program that just read the pointer may be
    /// loading it). A file that cannot be deleted (a loaded module, a PDB a debugger holds) is left for the next link.
    pub fn remove_old_versions(&self, current: u64) {
        let folder = self.binary.parent().unwrap_or(Path::new(""));
        for name in self.stale_names(&self.folder_entries(), current) {
            let _ = std::fs::remove_file(folder.join(name));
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

    /// The names among `names` of versions below `current` - 1.
    fn stale_names<'n>(&self, names: &'n [String], current: u64) -> Vec<&'n str> {
        names
            .iter()
            .filter(|name| self.version_of(name).is_some_and(|version| version + 1 < current))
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

        assert_eq!(game.stale_names(&names, 4), ["game.1.dll", "game.1.pdb", "game.2.dll"]);
        assert_eq!(game.stale_names(&names, 2), Vec::<&str>::new());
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

        // Cleaning: the versions before the previous one, then everything
        for version in [8, 9] {
            std::fs::write(game.versioned(version), "").unwrap();
        }
        game.remove_old_versions(10);
        assert!(!folder.join("game.8.dll").exists());
        assert!(folder.join("game.9.dll").exists() && folder.join("game.9.pdb").exists());
        let mut all = game.all_files();
        all.sort();
        assert_eq!(all, [folder.join("game.9.dll"), folder.join("game.9.pdb"), folder.join("game.dll.hot")]);

        let _ = std::fs::remove_dir_all(&folder);
    }
}
