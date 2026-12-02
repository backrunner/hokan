use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use nix::unistd::{AccessFlags, access};

#[derive(Debug, Default)]
pub struct CommandPathCache {
    snapshot: RwLock<Arc<PathSnapshot>>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PathSnapshot {
    search_path: Option<OsString>,
    commands: HashMap<String, PathBuf>,
    // Sorted on the same Unicode lowercase spelling used by the ranker.
    folded_names: Vec<(String, String)>,
}

impl PathSnapshot {
    fn new(path: Option<&OsStr>, commands: HashMap<String, PathBuf>) -> Self {
        let mut folded_names: Vec<_> = commands
            .keys()
            .map(|name| (name.to_lowercase(), name.clone()))
            .collect();
        folded_names.sort_unstable();
        Self {
            search_path: path.map(OsStr::to_owned),
            commands,
            folded_names,
        }
    }

    pub(crate) fn contains(&self, command: &str) -> bool {
        self.commands.contains_key(command)
    }

    pub(crate) fn prefix_names<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> {
        let start = self
            .folded_names
            .partition_point(|(folded, _)| folded.as_str() < prefix);
        self.folded_names[start..]
            .iter()
            .take_while(move |(folded, _)| folded.starts_with(prefix))
            .map(|(_, name)| name.as_str())
    }
}

impl Clone for CommandPathCache {
    fn clone(&self) -> Self {
        Self {
            snapshot: RwLock::new(self.snapshot()),
        }
    }
}

impl CommandPathCache {
    #[must_use]
    pub fn from_environment() -> Self {
        Self::from_path(env::var_os("PATH").as_deref())
    }

    #[must_use]
    pub fn from_path(path: Option<&OsStr>) -> Self {
        Self {
            snapshot: RwLock::new(Arc::new(PathSnapshot::new(path, scan_path(path)))),
        }
    }

    /// Replace the cache with a snapshot of the child shell's current PATH.
    /// Also tracks PATH changes that leave the executable map unchanged:
    /// script interpreters and child programs need the shell's search path.
    pub fn refresh_from_path(&self, path: Option<&OsStr>) -> bool {
        let commands = scan_path(path);
        let mut snapshot = write(&self.snapshot);
        if snapshot.search_path.as_deref() == path && snapshot.commands == commands {
            return false;
        }
        *snapshot = Arc::new(PathSnapshot::new(path, commands));
        true
    }

    #[must_use]
    pub(crate) fn search_path(&self) -> Option<OsString> {
        read(&self.snapshot).search_path.clone()
    }

    #[must_use]
    pub fn contains(&self, command: &str) -> bool {
        read(&self.snapshot).contains(command)
    }

    #[must_use]
    pub fn has_prefix(&self, prefix: &str) -> bool {
        read(&self.snapshot)
            .commands
            .keys()
            .any(|command| command.starts_with(prefix))
    }

    #[must_use]
    pub fn has_longer_prefix(&self, prefix: &str) -> bool {
        read(&self.snapshot)
            .commands
            .keys()
            .any(|command| command.len() > prefix.len() && command.starts_with(prefix))
    }

    pub(crate) fn snapshot(&self) -> Arc<PathSnapshot> {
        Arc::clone(&read(&self.snapshot))
    }

    pub(crate) fn has_folded_prefix(&self, prefix: &str) -> bool {
        read(&self.snapshot).prefix_names(prefix).next().is_some()
    }

    pub fn names(&self) -> Vec<String> {
        read(&self.snapshot).commands.keys().cloned().collect()
    }

    #[must_use]
    pub fn path(&self, command: &str) -> Option<PathBuf> {
        read(&self.snapshot).commands.get(command).cloned()
    }
}

fn scan_path(path: Option<&std::ffi::OsStr>) -> HashMap<String, PathBuf> {
    let mut commands = HashMap::new();
    let mut visited = HashSet::new();
    for directory in path.into_iter().flat_map(env::split_paths) {
        let canonical = fs::canonicalize(&directory).unwrap_or(directory);
        if !visited.insert(canonical.clone()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(canonical) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            if !commands.contains_key(name) && is_executable(&path) {
                commands.insert(name.to_owned(), path);
            }
        }
    }
    commands
}

fn read(snapshot: &RwLock<Arc<PathSnapshot>>) -> RwLockReadGuard<'_, Arc<PathSnapshot>> {
    snapshot.read().unwrap_or_else(PoisonError::into_inner)
}

fn write(snapshot: &RwLock<Arc<PathSnapshot>>) -> RwLockWriteGuard<'_, Arc<PathSnapshot>> {
    snapshot.write().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        && access(path, AccessFlags::X_OK).is_ok()
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        io::Write,
        os::unix::fs::{PermissionsExt, symlink},
    };

    use super::*;

    #[test]
    fn scans_each_path_directory_once() {
        let directory = tempfile::tempdir().expect("temp directory");
        let executable = directory.path().join("demo-command");
        fs::File::create(&executable)
            .expect("create executable")
            .write_all(b"#!/bin/sh\n")
            .expect("write executable");
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))
            .expect("set executable mode");
        let path = OsString::from(format!(
            "{}:{}",
            directory.path().display(),
            directory.path().display()
        ));
        let cache = CommandPathCache::from_path(Some(&path));
        assert!(cache.contains("demo-command"));
        assert_eq!(
            cache
                .names()
                .iter()
                .filter(|name| name.as_str() == "demo-command")
                .count(),
            1
        );
    }

    #[test]
    fn indexes_only_regular_files_executable_by_the_current_user() {
        let directory = tempfile::tempdir().expect("temp directory");
        let runnable = directory.path().join("runnable");
        let plain = directory.path().join("plain-file");
        let child_directory = directory.path().join("directory-entry");
        for (path, mode) in [(&runnable, 0o700), (&plain, 0o600)] {
            fs::write(path, b"#!/bin/sh\n").expect("write PATH entry");
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set mode");
        }
        fs::create_dir(&child_directory).expect("child directory");
        symlink(&runnable, directory.path().join("runnable-link")).expect("executable symlink");
        symlink(&plain, directory.path().join("plain-link")).expect("plain symlink");
        symlink("missing-target", directory.path().join("broken-link")).expect("broken symlink");

        let path = OsString::from(directory.path());
        let cache = CommandPathCache::from_path(Some(&path));
        assert!(cache.contains("runnable"));
        assert!(cache.contains("runnable-link"));
        for name in ["plain-file", "directory-entry", "plain-link", "broken-link"] {
            assert!(
                !cache.contains(name),
                "non-executable PATH entry leaked: {name}"
            );
        }

        if !nix::unistd::Uid::current().is_root() {
            let wrong_permission_class = directory.path().join("other-execute-only");
            fs::write(&wrong_permission_class, b"#!/bin/sh\n").expect("write mode fixture");
            fs::set_permissions(&wrong_permission_class, fs::Permissions::from_mode(0o001))
                .expect("set other-only execute mode");
            let cache = CommandPathCache::from_path(Some(&path));
            assert!(
                !cache.contains("other-execute-only"),
                "an execute bit for a different permission class is not runnable"
            );
        }
    }

    #[test]
    fn refreshes_from_the_child_shell_path() {
        let initial = tempfile::tempdir().expect("initial");
        let refreshed = tempfile::tempdir().expect("refreshed");
        let first = initial.path().join("first-command");
        let second = refreshed.path().join("second-command");
        for path in [&first, &second] {
            fs::File::create(path).expect("create executable");
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("mode");
        }

        let initial_path = OsString::from(initial.path());
        let refreshed_path = OsString::from(refreshed.path());
        let cache = CommandPathCache::from_path(Some(&initial_path));
        assert!(cache.contains("first-command"));
        assert!(!cache.contains("second-command"));

        assert!(cache.refresh_from_path(Some(&refreshed_path)));
        assert!(!cache.contains("first-command"));
        assert!(cache.contains("second-command"));
        assert!(!cache.refresh_from_path(Some(&refreshed_path)));
    }

    #[test]
    fn search_path_changes_are_kept_even_when_command_resolution_is_unchanged() {
        let directory = tempfile::tempdir().expect("PATH fixture");
        let initial = directory.path().join("initial");
        let extra = directory.path().join("extra");
        fs::create_dir(&initial).expect("initial directory");
        fs::create_dir(&extra).expect("extra directory");
        let cache = CommandPathCache::from_path(Some(initial.as_os_str()));
        let changed = env::join_paths([&extra, &initial]).expect("search path");
        assert!(cache.refresh_from_path(Some(&changed)));
        assert!(cache.names().is_empty());
        assert_eq!(cache.search_path(), Some(changed.clone()));
        assert!(!cache.refresh_from_path(Some(&changed)));
        assert_eq!(cache.clone().search_path(), Some(changed));
    }

    #[test]
    fn folded_prefix_lookup_retains_spelling_and_refreshes_atomically() {
        let temp = tempfile::tempdir().expect("bin");
        let executable = temp.path().join("İmageTool");
        fs::write(&executable, "").expect("command");
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).expect("mode");
        let path = Some(temp.path().as_os_str());
        let cache = CommandPathCache::from_path(path);
        let first = cache.snapshot();
        assert_eq!(
            first
                .prefix_names("İM".to_lowercase().as_str())
                .collect::<Vec<_>>(),
            ["İmageTool"]
        );
        fs::rename(executable, temp.path().join("draw")).expect("rename");
        assert!(cache.refresh_from_path(path));
        assert!(!cache.has_folded_prefix("i"));
        assert!(cache.has_folded_prefix("dr"));
        assert!(first.contains("İmageTool") && !first.contains("draw"));
    }

    #[test]
    fn distinguishes_an_exact_command_from_a_longer_completion() {
        let directory = tempfile::tempdir().expect("commands");
        for name in ["code", "codex"] {
            let path = directory.path().join(name);
            fs::File::create(&path).expect("create executable");
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("mode");
        }
        let path = OsString::from(directory.path());
        let cache = CommandPathCache::from_path(Some(&path));
        assert!(cache.contains("code"));
        assert!(cache.has_longer_prefix("code"));
        assert!(!cache.has_longer_prefix("codex"));
    }
}
