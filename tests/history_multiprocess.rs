#![cfg(unix)]

use std::{env, path::PathBuf, process::Command};

use hokan::{history::HistoryEventV1, shell::ShellKind};

const DIRECTORY_ENV: &str = "HOKAN_TEST_HISTORY_DIRECTORY";
const WORKER_ENV: &str = "HOKAN_TEST_HISTORY_WORKER";

#[test]
fn history_worker_process() {
    let Some(directory) = env::var_os(DIRECTORY_ENV).map(PathBuf::from) else {
        return;
    };
    let worker: u64 = env::var(WORKER_ENV)
        .expect("worker id")
        .parse()
        .expect("numeric worker id");
    let store = hokan::history::HistoryStore::open(&directory).expect("worker store");
    for batch in 0..50_u64 {
        let events: Vec<_> = (0..1_000_u64)
            .map(|offset| {
                let sequence = batch * 1_000 + offset;
                HistoryEventV1 {
                    event_id: Some(format!("{worker:x}:{sequence:x}")),
                    timestamp_ms: sequence as i64,
                    command: format!("worker-{worker} command-{sequence}"),
                    cwd: None,
                    shell: ShellKind::Bash,
                    exit_code: Some(0),
                    imported: false,
                    occurrences: 1,
                    cwd_occurrences: None,
                }
            })
            .collect();
        store.append_many(&events).expect("append worker batch");
    }
}

#[test]
fn two_processes_append_one_hundred_thousand_events_without_loss() {
    let directory = tempfile::tempdir().expect("history directory");
    let executable = env::current_exe().expect("test executable");
    let mut children = Vec::new();
    for worker in 0..2_u64 {
        children.push(
            Command::new(&executable)
                .args(["--exact", "history_worker_process", "--nocapture"])
                .env(DIRECTORY_ENV, directory.path())
                .env(WORKER_ENV, worker.to_string())
                .spawn()
                .expect("spawn history worker"),
        );
    }
    for mut child in children {
        let status = child.wait().expect("wait for history worker");
        assert!(status.success(), "history worker failed: {status}");
    }

    let store = hokan::history::HistoryStore::open(directory.path()).expect("parent store");
    let stats = store.stats().expect("history stats");
    assert_eq!(stats.events, 100_000);
    assert_eq!(stats.records, 100_000);
    assert!(!stats.torn_tail);
    assert!(!stats.snapshot_corrupt);
}

#[test]
fn concurrent_imports_share_checkpoints_and_preserve_repeated_commands() {
    let directory = tempfile::tempdir().expect("history directory");
    let state = directory.path().join("state");
    let sources = ["first", "second"].map(|name| {
        let path = directory.path().join(name);
        std::fs::write(&path, format!("echo {name}\necho {name}\n")).expect("source");
        path
    });
    let mut children = Vec::new();
    for path in sources.iter().chain(&sources) {
        children.push(
            Command::new(env!("CARGO_BIN_EXE_hokan"))
                .args(["history", "import", "--shell", "bash", "--path"])
                .arg(path)
                .env("HOME", directory.path())
                .env("XDG_CONFIG_HOME", directory.path().join("config"))
                .env("HOKAN_STATE_DIR", &state)
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn import"),
        );
    }
    for mut child in children {
        assert!(child.wait().expect("wait for import").success());
    }
    let store = hokan::history::HistoryStore::open(&state).expect("store");
    let stats = store.stats().expect("history stats");
    assert_eq!((stats.events, stats.records), (4, 2));
    let checkpoints = hokan::history::ImportCheckpoints::load(&state.join("imports.toml"))
        .expect("load checkpoints");
    for path in sources {
        let source = hokan::history::ImportSourceState::inspect(&path).expect("source");
        assert!(checkpoints.is_unchanged(ShellKind::Bash, &source));
    }
}
