use std::{
    io::{Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};

use crate::{
    completion::CompletionEngine,
    config::{Config, ConfigPaths},
    history::{
        HistoryCursor, HistoryIndex, HistoryPolicy, HistoryStore, default_history_path,
        parse_history,
    },
    platform::CommandPathCache,
    project::ProjectCache,
    providers::{
        AiActionProvider, CommandHelpCache, CommandHelpProvider, CommandSpecProvider,
        FilesystemProvider, HistoryProvider, NetworkInterfaceProvider, PathCommandProvider,
        ProcessProvider, ProjectProvider, PythonModuleProvider, ToolchainProvider,
    },
    shell::{AliasCache, ShellKind},
    specs::SpecRegistry,
};
use nix::fcntl::OFlag;

const SHELL_HISTORY_STARTUP_MAX_BYTES: u64 = 8 * 1024 * 1024;

type EngineParts = (
    Arc<CompletionEngine>,
    Arc<SpecRegistry>,
    Arc<CommandPathCache>,
    Arc<CommandHelpCache>,
);

pub(super) struct LoadedHistory {
    pub(super) store: Option<HistoryStore>,
    pub(super) index: Arc<RwLock<HistoryIndex>>,
    pub(super) policy: HistoryPolicy,
    pub(super) cursor: HistoryCursor,
    pub(super) native: HistoryIndex,
    pub(super) warning: Option<String>,
}

pub(super) fn load_history(
    paths: &ConfigPaths,
    config: &Config,
    shell: ShellKind,
) -> crate::Result<LoadedHistory> {
    let max_bytes = if config.history.enabled {
        config.history.max_command_bytes
    } else {
        0
    };
    let policy = HistoryPolicy::new(max_bytes, &config.history.exclude)?;
    let mut index = HistoryIndex::default();
    let mut native = HistoryIndex::default();
    let mut store = None;
    let mut cursor = HistoryCursor::default();
    let mut warning = None;
    if config.history.enabled {
        match open_history(&paths.state_directory) {
            Ok((opened, delta)) => {
                store = Some(opened);
                if let Some(delta) = delta {
                    cursor = delta.cursor;
                    for event in delta.events {
                        index.ingest_event(&event, &policy);
                    }
                }
            }
            Err(error) => {
                warning = Some(format!(
                    "HK-HIS-OPEN {}: {error}",
                    paths.state_directory.display()
                ))
            }
        }
    }
    if config.history.enabled
        && let Some(path) = default_history_path(shell)
        && let Ok(bytes) = read_history_tail(&path, SHELL_HISTORY_STARTUP_MAX_BYTES)
    {
        let now = crate::history_now_ms();
        // Ingest in chronological order so the transition bigram learns the
        // real command sequences; the timestamp assignment matches the old
        // newest-first enumeration exactly.
        let imported = parse_history(shell, &bytes);
        let total = imported.len();
        for (offset, imported) in imported.into_iter().enumerate() {
            let timestamp = imported
                .timestamp_ms
                .unwrap_or_else(|| now.saturating_sub((total - 1 - offset) as i64));
            index.ingest(&imported.command, timestamp, shell, None, None, &policy);
            native.ingest(&imported.command, timestamp, shell, None, None, &policy);
        }
    }
    Ok(LoadedHistory {
        store,
        index: Arc::new(RwLock::new(index)),
        policy,
        cursor,
        native,
        warning,
    })
}

fn open_history(
    path: &Path,
) -> crate::Result<(HistoryStore, Option<crate::history::HistoryDelta>)> {
    let store = HistoryStore::open(path)?;
    let delta = store.try_read_since_repairing(HistoryCursor::default())?;
    Ok((store, delta))
}

pub(super) fn read_history_tail(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    if max_bytes == 0 {
        return Ok(Vec::new());
    }
    let path = std::fs::canonicalize(path)?;
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits());
    let mut file = options.open(&path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular history file", path.display()),
        ));
    }
    let length = metadata.len();
    let logical_start = length.saturating_sub(max_bytes);
    let read_start = logical_start.saturating_sub(u64::from(logical_start > 0));
    file.seek(SeekFrom::Start(read_start))?;
    let read_limit = max_bytes.saturating_add(u64::from(logical_start > 0));
    let capacity = usize::try_from(read_limit.min(length)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    Read::by_ref(&mut file)
        .take(read_limit)
        .read_to_end(&mut bytes)?;

    if logical_start > 0 {
        if bytes.first() == Some(&b'\n') {
            bytes.remove(0);
        } else if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            bytes.drain(..=newline);
        } else {
            bytes.clear();
        }
    }
    Ok(bytes)
}

pub(super) fn build_engine(
    paths: &ConfigPaths,
    config: &Arc<Config>,
    history: Arc<RwLock<HistoryIndex>>,
    commands: Option<Arc<CommandPathCache>>,
) -> EngineParts {
    let specs = Arc::new(SpecRegistry::load(Some(&paths.specs_directory)));
    let commands = commands.unwrap_or_else(|| Arc::new(CommandPathCache::from_environment()));
    let projects = Arc::new(ProjectCache::default());
    let help = Arc::new(CommandHelpCache::with_commands(Arc::clone(&commands)));
    let git_status = Arc::new(crate::project::GitStatusCache::default());
    let aliases = Arc::new(AliasCache::default());
    let mut engine = CompletionEngine::new(config.completion.max_candidates, config.ui.max_rows)
        .with_local_timeout(Duration::from_millis(config.completion.local_timeout_ms));
    engine.register(CommandSpecProvider::new(
        Arc::clone(&specs),
        Arc::clone(&commands),
    ));
    engine.register(
        ProjectProvider::new(
            Arc::clone(&projects),
            Arc::clone(&commands),
            Arc::clone(&history),
        )
        .with_help(Arc::clone(&help)),
    );
    engine.register(ToolchainProvider::new(Arc::clone(&commands)));
    engine.register(crate::providers::GitProvider::new(
        git_status,
        Arc::new(crate::project::GitRefsCache::default()),
        Arc::clone(&commands),
    ));
    engine.register(crate::providers::SshHostProvider::new(Arc::clone(
        &commands,
    )));
    // Publish semantic command help early, then merge session/PATH rows and
    // slower generic providers into the same list.
    engine.register(CommandHelpProvider::new(
        Arc::clone(&specs),
        Arc::clone(&commands),
        Arc::clone(&help),
    ));
    engine.register(crate::providers::SessionCommandProvider);
    engine.register(PathCommandProvider::new(Arc::clone(&commands)));
    engine.register(PythonModuleProvider::new(
        Arc::clone(&commands),
        Arc::clone(&help),
    ));
    if config.history.enabled {
        engine.register(
            HistoryProvider::new(
                Arc::clone(&history),
                Arc::clone(&commands),
                Arc::clone(&aliases),
                Arc::clone(&specs),
                Arc::clone(&help),
            )
            // The engine applies the global limit after cross-source dedupe,
            // transition scoring and removal of edits that add nothing.
            .with_project_cache(projects),
        );
    }
    // Publish full-line history continuations before scanning function
    // directories, process tables, or network interfaces.
    engine.register(crate::providers::AliasProvider::new(Arc::clone(&aliases)));
    engine.register(ProcessProvider::new());
    engine.register(NetworkInterfaceProvider::new(Arc::clone(&commands)));
    // Directory scans have the largest local latency budget. Publish
    // semantic, PATH, and history rows before scanning a large cwd.
    engine.register(
        FilesystemProvider::new(
            config.ui.show_hidden,
            Arc::clone(&specs),
            Arc::clone(&help),
            Arc::clone(&aliases),
        )
        .with_cd_enter_behavior(config.completion.cd_enter_behavior),
    );
    engine.register(AiActionProvider::new(
        Arc::new(config.ai.clone()),
        crate::config::configured_credential_available(&config.ai, &paths.credentials_file),
        Arc::clone(&commands),
        Arc::clone(&specs),
        Arc::clone(&aliases),
    ));
    (Arc::new(engine), specs, commands, help)
}
