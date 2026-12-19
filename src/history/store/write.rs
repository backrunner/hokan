use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use crate::history::normalize::normalize_command;
use fs2::FileExt;
use nix::fcntl::OFlag;

use super::{
    lock::try_lock_exclusive,
    read::{parse_event_bytes, read_optional, read_optional_with_identity},
    *,
};

impl HistoryStore {
    pub(crate) fn validate_event(event: &HistoryEventV1) -> crate::Result<()> {
        encode_event(event, &mut Vec::new())
    }

    pub fn append(&self, event: &HistoryEventV1) -> crate::Result<()> {
        self.append_many(std::slice::from_ref(event))
    }

    pub fn append_many(&self, events: &[HistoryEventV1]) -> crate::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut encoded = Vec::new();
        for event in events {
            encode_event(event, &mut encoded)?;
        }

        let lock = self.open_lock()?;
        lock.lock_exclusive()?;
        self.append_locked(&encoded)
    }

    pub fn try_append_many(&self, events: &[HistoryEventV1]) -> crate::Result<bool> {
        if events.is_empty() {
            return Ok(true);
        }
        let mut encoded = Vec::new();
        for event in events {
            encode_event(event, &mut encoded)?;
        }

        let lock = self.open_lock()?;
        if !try_lock_exclusive(&lock)? {
            return Ok(false);
        }
        self.append_locked(&encoded)?;
        Ok(true)
    }

    fn append_locked(&self, encoded: &[u8]) -> crate::Result<()> {
        let mut file = self.open_private_append(&self.path)?;
        let length = file.metadata()?.len();
        if length >= MAX_EVENT_LOG_BYTES as u64 {
            ensure_event_log_capacity(length, encoded.len())?;
        }
        // Another process may have died during an append after this session
        // read the log. Repair under the same lock that protects the write.
        let start = self.repair_append_position(&mut file)?;
        ensure_event_log_capacity(start, encoded.len())?;
        let result = (|| -> crate::Result<()> {
            file.write_all(encoded)?;
            file.sync_data()?;
            if start == 0 {
                sync_directory(&self.state_directory)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            // Leave a retryable log when a write only succeeded in part.
            file.set_len(start)?;
            file.sync_data()?;
            return Err(error);
        }
        Ok(())
    }

    pub fn repair_torn_tail(&self) -> crate::Result<u64> {
        let lock = self.open_lock()?;
        lock.lock_exclusive()?;
        self.repair_torn_tail_locked()
    }

    fn repair_torn_tail_locked(&self) -> crate::Result<u64> {
        let report = self.read_locked()?;
        if let Some(offset) = report.corrupt_offset {
            return Err(crate::Error::History(format!(
                "refusing to truncate corruption at byte {offset}"
            )));
        }
        if !report.torn_tail {
            return Ok(0);
        }
        let file = OpenOptions::new()
            .write(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(&self.path)?;
        ensure_private_file(&file, &self.path)?;
        let removed = file
            .metadata()?
            .len()
            .saturating_sub(report.valid_event_bytes);
        file.set_len(report.valid_event_bytes)?;
        file.sync_data()?;
        Ok(removed)
    }

    pub fn compact(&self) -> crate::Result<HistoryCompactionReport> {
        let lock = self.open_lock()?;
        lock.lock_exclusive()?;
        let result = (|| {
            let report = self.read_locked()?;
            if let Some(offset) = report.corrupt_offset {
                return Err(crate::Error::History(format!(
                    "refusing to compact corruption at byte {offset}"
                )));
            }
            if report.snapshot_corrupt {
                return Err(crate::Error::History(
                    "refusing to compact a corrupt history snapshot".into(),
                ));
            }
            let bytes_before = file_len(&self.path).saturating_add(file_len(&self.snapshot_path));
            let records_before = report.events.len();
            let events = aggregate_events(report.events);
            let logical_events = events.iter().fold(0_u64, |total, event| {
                total.saturating_add(event.occurrences.max(1))
            });
            let records_after = events.len();
            self.replace_events_locked(events)?;
            Ok(HistoryCompactionReport {
                records_before,
                records_after,
                logical_events: usize::try_from(logical_events).unwrap_or(usize::MAX),
                bytes_before,
                bytes_after: file_len(&self.snapshot_path),
            })
        })();
        let unlock = FileExt::unlock(&lock);
        let report = result?;
        unlock?;
        Ok(report)
    }

    pub fn quarantine_corrupt(&self) -> crate::Result<Vec<PathBuf>> {
        let lock = self.open_lock()?;
        lock.lock_exclusive()?;
        self.quarantine_corrupt_locked()
    }

    fn quarantine_corrupt_locked(&self) -> crate::Result<Vec<PathBuf>> {
        let report = self.read_locked()?;
        let mut backups = Vec::new();
        if report.snapshot_corrupt {
            backups.push(copy_to_unique_backup(
                &self.snapshot_path,
                MAX_SNAPSHOT_FILE_BYTES,
            )?);
        }
        if report.corrupt_offset.is_some() {
            backups.push(copy_to_unique_backup(&self.path, MAX_EVENT_LOG_BYTES)?);
        }
        if backups.is_empty() {
            return Ok(backups);
        }
        self.replace_events_locked(report.events)?;
        Ok(backups)
    }

    pub(crate) fn try_read_since_repairing(
        &self,
        cursor: HistoryCursor,
    ) -> crate::Result<Option<HistoryDelta>> {
        let Some(delta) = self.try_read_since(cursor)? else {
            return Ok(None);
        };
        if !delta.snapshot_corrupt && delta.corrupt_offset.is_none() && !delta.torn_tail {
            return Ok(Some(delta));
        }
        let lock = self.open_lock()?;
        if !try_lock_exclusive(&lock)? {
            return Ok(None);
        }
        let current = self.read_since_locked(cursor)?;
        if current.snapshot_corrupt || current.corrupt_offset.is_some() {
            self.quarantine_corrupt_locked()?;
        } else if current.torn_tail {
            self.repair_torn_tail_locked()?;
        } else {
            return Ok(Some(current));
        }
        self.read_since_locked(cursor).map(Some)
    }

    pub fn rewrite(&self, events: &[HistoryEventV1]) -> crate::Result<()> {
        let lock = self.open_lock()?;
        lock.lock_exclusive()?;
        self.replace_events_locked(events.to_vec())
    }

    pub(crate) fn prune(&self, keep: usize) -> crate::Result<(usize, usize)> {
        let lock = self.open_lock()?;
        lock.lock_exclusive()?;
        let mut report = self.read_locked()?;
        if report.snapshot_corrupt || report.corrupt_offset.is_some() {
            return Err(crate::Error::History(
                "refusing to prune a corrupt history store; run repair first".into(),
            ));
        }
        let removed = report.events.len().saturating_sub(keep);
        if removed > 0 {
            report.events.sort_by(|left, right| {
                left.timestamp_ms
                    .cmp(&right.timestamp_ms)
                    .then_with(|| left.event_id.cmp(&right.event_id))
                    .then_with(|| left.command.cmp(&right.command))
            });
            report.events.drain(..removed);
        }
        let retained = report.events.len();
        if removed > 0 || report.torn_tail {
            self.replace_events_locked(report.events)?;
        }
        Ok((retained, removed))
    }

    pub fn clear(&self) -> crate::Result<()> {
        self.clear_with_backups().map(|_| ())
    }

    pub(crate) fn clear_with_backups(&self) -> crate::Result<Vec<PathBuf>> {
        let lock = self.open_lock()?;
        lock.lock_exclusive()?;
        let report = self.read_locked()?;
        if report.events.is_empty()
            && !report.snapshot_corrupt
            && report.corrupt_offset.is_none()
            && !report.torn_tail
        {
            return Ok(Vec::new());
        }
        let mut backups = Vec::new();
        for (path, limit, extension) in [
            (&self.path, MAX_EVENT_LOG_BYTES, "events.cleared"),
            (
                &self.snapshot_path,
                MAX_SNAPSHOT_FILE_BYTES,
                "snapshot.cleared",
            ),
        ] {
            let bytes = read_optional(path, limit)?;
            if !bytes.is_empty() {
                let backup = path.with_extension(extension);
                write_backup(&backup, &bytes, false)?;
                backups.push(backup);
            }
        }
        if !backups.is_empty() {
            self.replace_events_locked(Vec::new())?;
        }
        Ok(backups)
    }

    fn replace_events_locked(&self, events: Vec<HistoryEventV1>) -> crate::Result<()> {
        let (event_bytes, consumed_log) =
            read_optional_with_identity(&self.path, MAX_EVENT_LOG_BYTES)?;
        self.publish_snapshot(&SnapshotV1 {
            consumed_event_bytes: event_bytes.len() as u64,
            consumed_event_crc32: crc32fast::hash(&event_bytes),
            consumed_log,
            events,
        })
    }

    fn publish_snapshot(&self, snapshot: &SnapshotV1) -> crate::Result<()> {
        let replacement = tempfile::Builder::new()
            .prefix(".history.events.")
            .tempfile_in(&self.state_directory)?;
        replacement.as_file().sync_all()?;
        self.write_snapshot_atomic(snapshot)?;
        // Readers can skip the old log if interrupted before truncation.
        // Make the snapshot durable before discarding that log.
        sync_directory(&self.state_directory)?;
        replacement
            .persist(&self.path)
            .map_err(|error| error.error)?;
        sync_directory(&self.state_directory)
    }

    pub(super) fn write_snapshot_atomic(&self, snapshot: &SnapshotV1) -> crate::Result<()> {
        let payload = serde_json::to_vec(snapshot)?;
        if payload.len() > MAX_SNAPSHOT_BYTES {
            return Err(crate::Error::History(
                "history snapshot is too large".into(),
            ));
        }
        let mut file = tempfile::Builder::new()
            .prefix(".history.snapshot.")
            .tempfile_in(&self.state_directory)?;
        file.write_all(SNAPSHOT_MAGIC)?;
        file.write_all(&[1])?;
        file.write_all(&(payload.len() as u64).to_be_bytes())?;
        file.write_all(&crc32fast::hash(&payload).to_be_bytes())?;
        file.write_all(&payload)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(&self.snapshot_path)
            .map_err(|error| error.error)?;
        Ok(())
    }

    fn repair_append_position(&self, file: &mut File) -> crate::Result<u64> {
        let length = file.metadata()?.len();
        ensure_event_log_capacity(length, 0)?;
        if length == 0 {
            return Ok(0);
        }
        // Verify the last frame without rescanning the full log on every append.
        let max_tail = (MAX_EVENT_BYTES + EVENT_HEADER_BYTES) as u64;
        if last_frame_is_complete(file, length, length.min(4096) as usize)?
            || (length > 4096
                && last_frame_is_complete(file, length, length.min(max_tail) as usize)?)
        {
            return Ok(length);
        }
        let report = self.read_locked()?;
        if let Some(offset) = report.corrupt_offset {
            return Err(crate::Error::History(format!(
                "refusing to append after corruption at byte {offset}"
            )));
        }
        file.set_len(report.valid_event_bytes)?;
        Ok(report.valid_event_bytes)
    }
}

fn encode_event(event: &HistoryEventV1, output: &mut Vec<u8>) -> crate::Result<()> {
    if event.occurrences == 0 {
        return Err(crate::Error::History(
            "history event occurrences must be positive".into(),
        ));
    }
    if event.event_id.as_ref().is_some_and(|event_id| {
        event_id.is_empty()
            || event_id.len() > 128
            || !event_id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b':')
    }) {
        return Err(crate::Error::History("history event id is invalid".into()));
    }
    let payload = serde_json::to_vec(event)?;
    if payload.len() > MAX_EVENT_BYTES {
        return Err(crate::Error::History("history event is too large".into()));
    }
    output.extend_from_slice(EVENT_MAGIC);
    output.push(1);
    output.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    output.extend_from_slice(&crc32fast::hash(&payload).to_be_bytes());
    output.extend_from_slice(&payload);
    Ok(())
}

fn last_frame_is_complete(file: &mut File, length: u64, tail_len: usize) -> crate::Result<bool> {
    let mut tail = vec![0; tail_len];
    file.seek(SeekFrom::Start(length - tail_len as u64))?;
    file.read_exact(&mut tail)?;
    for start in memchr::memmem::find_iter(&tail, b"HKE1\x01") {
        let frame = &tail[start..];
        if frame.len() >= EVENT_HEADER_BYTES
            && u32::from_be_bytes(frame[5..9].try_into().expect("four-byte length slice")) as usize
                == frame.len() - EVENT_HEADER_BYTES
            && parse_event_bytes(frame, 0).valid_bytes == frame.len() as u64
        {
            return Ok(true);
        }
    }

    Ok(false)
}

fn ensure_event_log_capacity(current_bytes: u64, append_bytes: usize) -> crate::Result<()> {
    let append_bytes = u64::try_from(append_bytes)
        .map_err(|_| crate::Error::History("history append is too large".into()))?;
    if current_bytes
        .checked_add(append_bytes)
        .is_none_or(|total| total > MAX_EVENT_LOG_BYTES as u64)
    {
        return Err(crate::Error::History(
            "history event log would exceed the 256 MiB limit".into(),
        ));
    }
    Ok(())
}

fn aggregate_events(events: Vec<HistoryEventV1>) -> Vec<HistoryEventV1> {
    let mut aggregated: HashMap<(String, Option<PathBuf>, bool), HistoryEventV1> = HashMap::new();
    for mut event in events {
        event.occurrences = event.occurrences.max(1);
        event.cwd_occurrences = event.cwd.as_ref().map(|_| {
            event
                .cwd_occurrences
                .unwrap_or(1)
                .clamp(1, event.occurrences)
        });
        let key = (
            normalize_command(&event.command),
            event.cwd.clone(),
            crate::history::is_failed_exit(event.exit_code),
        );
        match aggregated.get_mut(&key) {
            Some(existing) => {
                let cwd_occurrences = existing
                    .cwd_occurrences
                    .zip(event.cwd_occurrences)
                    .map(|(existing, incoming)| existing.saturating_add(incoming));
                existing.occurrences = existing.occurrences.saturating_add(event.occurrences);
                if event.timestamp_ms >= existing.timestamp_ms {
                    let occurrences = existing.occurrences;
                    *existing = event;
                    existing.occurrences = occurrences;
                }
                existing.cwd_occurrences = cwd_occurrences;
            }
            None => {
                aggregated.insert(key, event);
            }
        }
    }
    let mut events: Vec<_> = aggregated.into_values().collect();
    events.sort_by(|left, right| {
        left.command
            .cmp(&right.command)
            .then_with(|| left.cwd.cmp(&right.cwd))
            .then_with(|| left.timestamp_ms.cmp(&right.timestamp_ms))
    });
    events
}

fn write_backup(path: &Path, bytes: &[u8], no_clobber: bool) -> std::io::Result<()> {
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    if no_clobber {
        temporary
            .persist_noclobber(path)
            .map_err(|error| error.error)?;
    } else {
        temporary.persist(path).map_err(|error| error.error)?;
    }
    Ok(())
}

fn copy_to_unique_backup(path: &Path, limit: usize) -> crate::Result<PathBuf> {
    let bytes = read_optional(path, limit)?;
    for sequence in 0_u32..=u32::MAX {
        let suffix = if sequence == 0 {
            "corrupt".to_owned()
        } else {
            format!("corrupt.{sequence}")
        };
        let mut backup = path.as_os_str().to_os_string();
        backup.push(format!(".{suffix}"));
        let backup = PathBuf::from(backup);
        match write_backup(&backup, &bytes, true) {
            Ok(()) => return Ok(backup),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(crate::Error::History(
        "could not allocate a corruption backup path".into(),
    ))
}

fn sync_directory(path: &Path) -> crate::Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}
