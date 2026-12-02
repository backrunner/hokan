use std::{
    sync::{Arc, RwLock, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use super::state::RuntimeState;
use crate::history::{HistoryEventV1, HistoryIndex, HistoryPolicy, HistoryStore};

const HISTORY_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const HISTORY_COMPACTION_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PENDING_HISTORY_EVENTS: usize = 512;

pub(super) fn record_history(
    command: String,
    exit_code: Option<i32>,
    state: &mut RuntimeState,
    store: Option<&HistoryStore>,
    history: &Arc<RwLock<HistoryIndex>>,
    policy: &HistoryPolicy,
) -> crate::Result<()> {
    if command.is_empty() {
        // Oversized commands arrive via the shell's STARTX marker without
        // their text; recording them would persist an empty row.
        return Ok(());
    }
    let timestamp_ms = crate::history_now_ms();
    state.previous_command = Some(command.clone());
    if !policy.allows(&command) {
        return Ok(());
    }
    // Record the physical directory while it is known. A later symlink
    // retarget must not move this execution into another project's history.
    let cwd = std::fs::canonicalize(&state.cwd).unwrap_or_else(|_| state.cwd.clone());
    let event = HistoryEventV1 {
        event_id: Some(state.next_history_event_id()?),
        timestamp_ms,
        command: command.clone(),
        cwd: cwd.to_str().is_some().then_some(cwd),
        shell: state.shell,
        exit_code,
        imported: false,
        occurrences: 1,
        cwd_occurrences: Some(1),
    };
    {
        let mut index = history
            .write()
            .map_err(|_| crate::Error::History("history index was poisoned".into()))?;
        index.ingest_weighted(
            &event.command,
            event.timestamp_ms,
            event.shell,
            event.cwd.as_deref(),
            event.occurrences,
            event.exit_code,
            policy,
        );
    }
    let Some(store) = store else {
        return Ok(());
    };
    if let Err(error) = HistoryStore::validate_event(&event) {
        state.status = Some(format!("HK-HIS-WRITE: {error}"));
        return Ok(());
    }
    if state.pending_history.len() == MAX_PENDING_HISTORY_EVENTS
        && let Some(dropped) = state.pending_history.pop_front()
        && let Some(id) = dropped.event_id
    {
        state.local_history_ids.remove(&id);
        state.status = Some("HK-HIS-WRITE: history retry queue is full".into());
    }
    if let Some(event_id) = &event.event_id {
        state.local_history_ids.insert(event_id.clone());
    }
    state.pending_history.push_back(event);
    flush_pending_history(state, store)?;
    sync_history(state, Some(store), history, policy)
}

pub(super) fn sync_history(
    state: &mut RuntimeState,
    store: Option<&HistoryStore>,
    history: &Arc<RwLock<HistoryIndex>>,
    policy: &HistoryPolicy,
) -> crate::Result<()> {
    let Some(store) = store else {
        return Ok(());
    };
    flush_pending_history(state, store)?;
    let delta = match store.try_read_since_repairing(state.history_cursor) {
        Ok(Some(delta)) => {
            state.history_sync_at = None;
            delta
        }
        Ok(None) => {
            state.history_sync_at = Some(Instant::now() + HISTORY_RETRY_INTERVAL);
            return Ok(());
        }
        Err(error) => {
            state.history_sync_at = None;
            state.status = Some(format!("HK-HIS-READ {}: {error}", store.path().display()));
            return Ok(());
        }
    };
    let mut index = history
        .write()
        .map_err(|_| crate::Error::History("history index was poisoned".into()))?;
    if delta.reset {
        *index = state.native_history.clone();
        index.merge_events_absolute(&delta.events, policy);
        state.local_history_ids.clear();
        for event in &state.pending_history {
            index.ingest_event(event, policy);
            if let Some(id) = &event.event_id {
                state.local_history_ids.insert(id.clone());
            }
        }
    } else {
        for event in &delta.events {
            if event
                .event_id
                .as_ref()
                .is_some_and(|event_id| state.local_history_ids.remove(event_id))
            {
                continue;
            }
            index.ingest_event(event, policy);
        }
    }
    state.history_cursor = delta.cursor;
    Ok(())
}

pub(super) fn flush_pending_history(
    state: &mut RuntimeState,
    store: &HistoryStore,
) -> crate::Result<()> {
    if state.pending_history.is_empty() || Instant::now() < state.history_retry_at {
        return Ok(());
    }
    maybe_start_history_compaction(state, store);
    let batch: Vec<_> = state.pending_history.iter().cloned().collect();
    match store.try_append_many(&batch) {
        Ok(true) => {
            state.pending_history.clear();
            state.history_retry_at = Instant::now();
            maybe_start_history_compaction(state, store);
        }
        Ok(false) => {
            state.history_retry_at = Instant::now() + HISTORY_RETRY_INTERVAL;
        }
        Err(error) => {
            state.history_retry_at = Instant::now() + HISTORY_RETRY_INTERVAL;
            state.status = Some(format!("HK-HIS-WRITE queued for retry: {error}"));
        }
    }
    Ok(())
}

fn maybe_start_history_compaction(state: &mut RuntimeState, store: &HistoryStore) {
    if !store.needs_compaction(HISTORY_COMPACTION_THRESHOLD_BYTES)
        || state.history_compaction.swap(true, Ordering::AcqRel)
    {
        return;
    }
    let store = store.clone();
    let active = Arc::clone(&state.history_compaction);
    if let Err(error) = thread::Builder::new()
        .name("hokan-history-compact".into())
        .spawn(move || {
            let _ = store.compact();
            active.store(false, Ordering::Release);
        })
    {
        state.history_compaction.store(false, Ordering::Release);
        state.status = Some(format!("HK-HIS-COMPACT: {error}"));
    }
}

pub(super) fn flush_history_before_exit(state: &mut RuntimeState, store: &HistoryStore) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while !state.pending_history.is_empty() && Instant::now() < deadline {
        state.history_retry_at = Instant::now();
        let _ = flush_pending_history(state, store);
        if !state.pending_history.is_empty() {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

pub(super) fn new_history_session_id() -> crate::Result<String> {
    let mut bytes = [0_u8; 12];
    getrandom::fill(&mut bytes)
        .map_err(|error| crate::Error::History(format!("random session id failed: {error}")))?;
    let mut id = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut id, "{byte:02x}").map_err(|error| crate::Error::History(error.to_string()))?;
    }
    Ok(id)
}

pub(super) fn history_control_ignores_space(value: &str) -> bool {
    value
        .split(':')
        .any(|setting| matches!(setting, "ignorespace" | "ignoreboth"))
}
