//! Session cache, background fetch deduplication, and executable invalidation.
use super::{
    CommandHelp,
    probe::{
        fetch_command_help, fetch_command_help_from, fetch_scoped_help_from, help_probe_allowed,
    },
};
use crate::platform::CommandPathCache;
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
};
const MAX_CONCURRENT_FETCHES: usize = 4;

/// Fingerprint of the binary a help entry was probed from. Checked whenever
/// an entry is read or replaced so an upgraded executable (same path, new
/// build) invalidates its cached help — not just a PATH resolution change.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ExecutableStamp {
    /// The resolution the entry was probed for; also serves as the cache's
    /// path-matching key so a PATH change still invalidates.
    path: PathBuf,
    /// The file's contents fingerprint at fetch time. `None` when the file
    /// could not be stat'd then — a binary appearing later at the same path
    /// (previously a permanent stale negative entry) now invalidates too.
    file: Option<FileStamp>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStamp {
    length: u64,
    modified_ns: u128,
}

impl FileStamp {
    fn for_path(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            length: metadata.len(),
            modified_ns: metadata
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0),
        })
    }
}

impl ExecutableStamp {
    fn resolved(path: PathBuf) -> Self {
        Self {
            file: FileStamp::for_path(&path),
            path,
        }
    }

    /// One `stat` to confirm the recorded file is still what was probed —
    /// or still absent when `file` is `None`. Cheap compared to a
    /// `man`/`--help` fetch, so staleness is caught at read time instead of
    /// only when a new request happens to fire.
    fn is_current(&self) -> bool {
        FileStamp::for_path(&self.path) == self.file
    }
}

/// Cache identity includes the interpreter/helper search path, even when
/// the launcher itself resolves to the same executable after a PATH change.
#[derive(Clone, Debug, Eq, PartialEq)]
struct HelpProbe {
    executable: Option<ExecutableStamp>,
    search_path: Option<OsString>,
}

impl HelpProbe {
    fn is_current(&self) -> bool {
        self.executable
            .as_ref()
            .is_none_or(ExecutableStamp::is_current)
    }
}

/// Session-scoped command → parsed help cache. Negative results (man failed,
/// page unparsable, `--help` fallback empty) are cached as empty entries so a
/// missing or slow page costs at most one bounded fetch per command and
/// PATH/executable snapshot. Shared between the help provider (which fetches) and the
/// filesystem provider (which only peeks) so the suppression check never
/// spawns a subprocess.
type CommandHelpEntries = HashMap<String, (Option<HelpProbe>, Arc<CommandHelp>)>;

#[derive(Default)]
pub struct CommandHelpCache {
    commands: Option<Arc<CommandPathCache>>,
    entries: Mutex<CommandHelpEntries>,
    pending: Mutex<HashMap<String, HelpProbe>>,
    fetches: AtomicUsize,
    revision: AtomicU64,
}

impl CommandHelpCache {
    /// Follow the same PATH snapshot used to resolve interactive commands.
    #[must_use]
    pub fn with_commands(commands: Arc<CommandPathCache>) -> Self {
        Self {
            commands: Some(commands),
            ..Self::default()
        }
    }

    fn search_path(&self) -> Option<OsString> {
        self.commands
            .as_ref()
            .and_then(|commands| commands.search_path())
    }

    /// Cached entry only; never runs `man`. Cheap enough for `applies`-time
    /// suppression checks in other providers. Entries stamped from a binary
    /// are revalidated against the file so an in-place upgrade drops the
    /// entry instead of serving stale help for the rest of the session.
    #[must_use]
    pub fn peek(&self, command: &str) -> Option<Arc<CommandHelp>> {
        let search_path = self.search_path();
        let base_command = command_for_cache_key(command);
        let expected_executable = (!base_command.contains('/'))
            .then(|| {
                self.commands
                    .as_ref()
                    .map(|commands| commands.path(base_command))
            })
            .flatten();
        let mut entries = lock(&self.entries);
        let stale = matches!(
            entries.get(command),
            Some((Some(probe), _))
                if probe.search_path != search_path
                    || expected_executable.as_ref().is_some_and(|expected| {
                        !same_executable_option(
                            probe.executable.as_ref().map(|stamp| stamp.path.as_path()),
                            expected.as_deref(),
                        )
                    })
                    || !probe.is_current()
        );
        if stale {
            entries.remove(command);
            return None;
        }
        entries.get(command).map(|(_, help)| Arc::clone(help))
    }

    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn is_pending(&self, command: &str) -> bool {
        lock(&self.pending).contains_key(command)
    }

    pub(super) fn peek_scope(&self, command: &str, scope: &[String]) -> Option<Arc<CommandHelp>> {
        if scope.is_empty() {
            self.peek(command)
        } else {
            self.peek(&scope_cache_key(command, scope))
        }
    }

    pub(super) fn scope_is_pending(&self, command: &str, scope: &[String]) -> bool {
        if scope.is_empty() {
            self.is_pending(command)
        } else {
            self.is_pending(&scope_cache_key(command, scope))
        }
    }

    /// Schedule one background fetch for a cold command. Completion queries
    /// never wait for `man` or `<command> --help`; the populated cache is used
    /// on the next keystroke. Pending and negative results are both deduped.
    pub fn request(self: &Arc<Self>, command: &str, executable: Option<PathBuf>) {
        if !help_probe_allowed(command, executable.as_deref()) {
            return;
        }
        let fetch_path = executable.clone();
        self.request_with_environment(command, executable, move |command, search_path| {
            fetch_command_help_from(command, fetch_path.as_deref(), search_path)
        });
    }

    pub(super) fn request_scope(
        self: &Arc<Self>,
        command: &str,
        executable: Option<PathBuf>,
        scope: Vec<String>,
    ) {
        if !help_probe_allowed(command, executable.as_deref()) {
            return;
        }
        if scope.is_empty() {
            self.request(command, executable);
            return;
        }
        let key = scope_cache_key(command, &scope);
        let command = command.to_owned();
        let fetch_path = executable.clone();
        self.request_with_environment(&key, executable, move |_, search_path| {
            fetch_scoped_help_from(&command, fetch_path.as_deref(), &scope, search_path)
        });
    }

    #[cfg(test)]
    pub(crate) fn request_with(
        self: &Arc<Self>,
        command: &str,
        fetch: impl FnOnce(&str) -> CommandHelp + Send + 'static,
    ) {
        self.request_with_path(command, None, fetch);
    }

    pub(crate) fn request_with_path(
        self: &Arc<Self>,
        command: &str,
        executable: Option<PathBuf>,
        fetch: impl FnOnce(&str) -> CommandHelp + Send + 'static,
    ) {
        self.request_with_environment(command, executable, move |command, _| fetch(command));
    }

    fn request_with_environment(
        self: &Arc<Self>,
        command: &str,
        executable: Option<PathBuf>,
        fetch: impl FnOnce(&str, Option<&OsStr>) -> CommandHelp + Send + 'static,
    ) {
        // Capture identity before probing, so an upgrade during the fetch
        // cannot stamp old output as belonging to the new executable.
        let probe = HelpProbe {
            executable: executable.map(ExecutableStamp::resolved),
            search_path: self.search_path(),
        };
        {
            let mut entries = lock(&self.entries);
            if entries
                .get(command)
                .is_some_and(|entry| entry_satisfies(entry, &probe))
            {
                return;
            }
            entries.remove(command);
        }
        {
            let mut pending = lock(&self.pending);
            if pending.get(command) == Some(&probe) {
                return;
            }
            if !pending.contains_key(command) && pending.len() >= MAX_CONCURRENT_FETCHES {
                return;
            }
            pending.insert(command.to_owned(), probe.clone());
        }
        // Close the small race with a synchronous cache fill between the
        // first lookup and the pending insertion.
        if lock(&self.entries)
            .get(command)
            .is_some_and(|entry| entry_satisfies(entry, &probe))
        {
            let mut pending = lock(&self.pending);
            if pending.get(command) == Some(&probe) {
                pending.remove(command);
            }
            return;
        }

        self.fetches.fetch_add(1, Ordering::Relaxed);
        let cache = Arc::clone(self);
        let command = command.to_owned();
        let pending_command = command.clone();
        let pending_probe = probe.clone();
        let spawned = thread::Builder::new()
            .name("hokan-command-help".into())
            .spawn(move || {
                let fetched = catch_unwind(AssertUnwindSafe(|| {
                    fetch(&command, probe.search_path.as_deref())
                }))
                .unwrap_or_default();
                let mut pending = lock(&cache.pending);
                let current = pending.get(&command) == Some(&probe);
                let inserted =
                    current && probe.search_path == cache.search_path() && probe.is_current() && {
                        let mut entries = lock(&cache.entries);
                        if entries
                            .get(&command)
                            .is_some_and(|entry| entry_satisfies(entry, &probe))
                        {
                            false
                        } else {
                            entries.insert(command.clone(), (Some(probe), Arc::new(fetched)));
                            true
                        }
                    };
                if current {
                    pending.remove(&command);
                }
                drop(pending);
                if inserted {
                    cache.revision.fetch_add(1, Ordering::Release);
                }
            });
        if spawned.is_err() {
            let mut pending = lock(&self.pending);
            if pending.get(pending_command.as_str()) == Some(&pending_probe) {
                pending.remove(pending_command.as_str());
            }
        }
    }

    /// Synchronous cache-first lookup used by focused tests and callers that
    /// explicitly opt into waiting. Interactive completion uses `request`.
    pub fn get(&self, command: &str) -> Arc<CommandHelp> {
        self.get_with(command, fetch_command_help)
    }

    pub(super) fn get_with(
        &self,
        command: &str,
        fetch: impl Fn(&str) -> CommandHelp,
    ) -> Arc<CommandHelp> {
        let mut entries = lock(&self.entries);
        if let Some((_, help)) = entries.get(command) {
            return Arc::clone(help);
        }
        self.fetches.fetch_add(1, Ordering::Relaxed);
        let fetched = Arc::new(fetch(command));
        let fetched = entries
            .entry(command.to_owned())
            .or_insert_with(|| (None, fetched))
            .1
            .clone();
        self.revision.fetch_add(1, Ordering::Release);
        fetched
    }

    #[cfg(test)]
    pub(crate) fn seed(&self, command: &str, help: CommandHelp) {
        lock(&self.entries).insert(command.to_owned(), (None, Arc::new(help)));
        self.revision.fetch_add(1, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn seed_scope(&self, command: &str, scope: &[&str], help: CommandHelp) {
        let scope: Vec<String> = scope.iter().map(|word| (*word).to_owned()).collect();
        lock(&self.entries).insert(scope_cache_key(command, &scope), (None, Arc::new(help)));
        self.revision.fetch_add(1, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn fetch_count(&self) -> usize {
        self.fetches.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }
}

fn scope_cache_key(command: &str, scope: &[String]) -> String {
    let mut key = String::from("\0help-scope");
    key.push('\0');
    key.push_str(command);
    for word in scope {
        key.push('\0');
        key.push_str(word);
    }
    key
}

fn command_for_cache_key(key: &str) -> &str {
    key.strip_prefix("\0help-scope\0")
        .and_then(|rest| rest.split('\0').next())
        .unwrap_or(key)
}

fn same_executable_option(probed: Option<&Path>, expected: Option<&Path>) -> bool {
    match (probed, expected) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left == right
                || fs::canonicalize(left)
                    .ok()
                    .zip(fs::canonicalize(right).ok())
                    .is_some_and(|(left, right)| left == right)
        }
        _ => false,
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An entry is usable for `requested` when it was probed from the same
/// binary and shell PATH (or carries no stamp at all — test seeds and
/// explicit `get` fills) and that binary is still on disk unchanged.
fn entry_satisfies(entry: &(Option<HelpProbe>, Arc<CommandHelp>), requested: &HelpProbe) -> bool {
    let (stamp, _) = entry;
    stamp
        .as_ref()
        .is_none_or(|stamp| stamp == requested && stamp.is_current())
}
