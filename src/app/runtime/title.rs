use std::{
    path::Path,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};

use crate::{pty::PtyChild, terminal::OutputHandle};

use super::output_error;

const RETRY_INTERVAL: Duration = Duration::from_millis(500);
const STABLE_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const COMMAND_START_GRACE: Duration = Duration::from_millis(80);
pub(super) const COMMAND_TITLE_BUILTIN_DELAY: Duration = Duration::from_millis(120);
#[cfg(not(target_os = "linux"))]
const PROBE_TIMEOUT: Duration = Duration::from_millis(150);

const WRAPPER_SHELLS: &[&str] = &["sh", "bash", "zsh", "fish", "dash", "ash", "ksh"];

#[derive(Clone, Copy, Debug)]
struct Request {
    process_group: i32,
    generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct GroupMember {
    pid: i32,
    name: String,
    zombie: bool,
}

/// Process-name discovery never runs on the input/output thread. One bounded
/// request at a time keeps a busy or missing lookup from affecting interaction.
pub(super) struct ForegroundTitleProbe {
    requests: Option<Sender<Request>>,
    results: Receiver<(Request, Option<String>)>,
    join: Option<JoinHandle<()>>,
    pending: bool,
    previous_group: Option<i32>,
    next_refresh: Instant,
}

impl ForegroundTitleProbe {
    pub(super) fn start() -> Option<Self> {
        let (requests, receiver) = bounded::<Request>(1);
        let (sender, results) = bounded(1);
        let join = thread::Builder::new()
            .name("hokan-title".into())
            .spawn(move || {
                while let Ok(request) = receiver.recv() {
                    let title = process_group_name(request.process_group);
                    if sender.send((request, title)).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            requests: Some(requests),
            results,
            join: Some(join),
            pending: false,
            previous_group: None,
            next_refresh: Instant::now(),
        })
    }

    pub(super) fn tick(
        &mut self,
        enabled: bool,
        command_mode_grace: bool,
        has_pending_command_title: bool,
        pty: &PtyChild,
        output: &OutputHandle,
        now: Instant,
    ) -> crate::Result<()> {
        let group = enabled
            .then(|| pty.foreground_process_group())
            .flatten()
            .filter(|group| *group > 0);
        while let Ok((request, title)) = self.results.try_recv() {
            self.pending = false;
            if group == Some(request.process_group) {
                if let Some(title) = title {
                    output
                        .foreground_title(request.generation, title)
                        .map_err(output_error)?;
                    self.next_refresh = now + STABLE_REFRESH_INTERVAL;
                } else {
                    self.next_refresh = now + RETRY_INTERVAL;
                }
            }
        }
        let changed = group != self.previous_group;
        let entered_foreground = self.previous_group.is_none() && group.is_some();
        self.previous_group = group;
        if changed {
            self.next_refresh = if entered_foreground && command_mode_grace {
                // Give `ShellEvent::CommandStart` a short head start so normal
                // commands in `title_mode = "command"` never spawn a process
                // lookup at all.
                now + COMMAND_START_GRACE
            } else {
                now
            };
        }
        if !has_pending_command_title
            && !self.pending
            && now >= self.next_refresh
            && let Some(process_group) = group
        {
            self.next_refresh = now + RETRY_INTERVAL;
            let state = output.state().map_err(output_error)?;
            if state.foreground
                && let Some(generation) = state.title_generation
            {
                self.pending = self.requests.as_ref().is_some_and(|sender| {
                    sender
                        .try_send(Request {
                            process_group,
                            generation,
                        })
                        .is_ok()
                });
            }
        }
        Ok(())
    }
}

impl Drop for ForegroundTitleProbe {
    fn drop(&mut self) {
        self.requests.take();
        // At most one request is outstanding, so the one-slot results channel
        // can accept it even while shutdown waits for the bounded probe.
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(target_os = "linux")]
fn process_group_name(pgid: i32) -> Option<String> {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pgid}/stat"))
        && let Some((pid, pgrp, member)) = parse_linux_proc_stat(&stat)
        && pgrp == pgid
        && pid == pgid
        && !member.zombie
        && !WRAPPER_SHELLS.contains(&member.name.as_str())
    {
        return Some(member.name);
    }
    let mut members = Vec::new();
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((_, pgrp, member)) = parse_linux_proc_stat(&stat)
            && pgrp == pgid
        {
            members.push(member);
        }
    }
    select_group_member(pgid, &members)
}

#[cfg(not(target_os = "linux"))]
fn process_group_name(pgid: i32) -> Option<String> {
    use crate::platform::run_bounded;

    let pgid_text = pgid.to_string();
    if let Ok(output) = run_bounded(
        "/bin/ps",
        ["-g", &pgid_text, "-o", "pid=,stat=,comm="],
        PROBE_TIMEOUT,
        16 * 1024,
    ) && output.status.success()
        && let Ok(text) = std::str::from_utf8(&output.stdout)
    {
        let members = parse_ps_group_output(text);
        if let Some(selected) = select_group_member(pgid, &members) {
            return Some(selected);
        }
    }

    // Fallback for environments where `ps -g` is unavailable or restricted.
    let output = run_bounded(
        "/bin/ps",
        ["-p", &pgid_text, "-o", "comm="],
        PROBE_TIMEOUT,
        4096,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?.trim();
    normalize_comm_name(text)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_linux_proc_stat(stat: &str) -> Option<(i32, i32, GroupMember)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid = stat[..open].trim().parse::<i32>().ok()?;
    let raw_comm = &stat[open + 1..close];
    let rest = stat[close + 1..].trim_start();
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    let zombie = matches!(state.as_bytes().first(), Some(b'Z' | b'X'));
    let name = normalize_comm_name(raw_comm)?;
    Some((pid, pgrp, GroupMember { pid, name, zombie }))
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn parse_ps_group_output(output: &str) -> Vec<GroupMember> {
    let mut members = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((pid_str, rest)) = split_first_field(trimmed) else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<i32>() else {
            continue;
        };
        let Some((stat, comm)) = split_first_field(rest) else {
            continue;
        };
        let zombie = stat.starts_with('Z') || stat.starts_with('X');
        if let Some(name) = normalize_comm_name(comm) {
            members.push(GroupMember { pid, name, zombie });
        }
    }
    members
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn split_first_field(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim_start();
    let split = trimmed.find(char::is_whitespace)?;
    let head = &trimmed[..split];
    let tail = trimmed[split..].trim_start();
    (!head.is_empty() && !tail.is_empty()).then_some((head, tail))
}

fn select_group_member(pgid: i32, members: &[GroupMember]) -> Option<String> {
    let live: Vec<&GroupMember> = members.iter().filter(|member| !member.zombie).collect();
    if live.is_empty() {
        return None;
    }
    // Prefer a live non-shell member (for example `sleep` inside `sh -c 'sleep 5'`
    // or `less` after `cat` exits in `cat big | less`). Within that tier, prefer
    // the group leader when alive, otherwise the newest (highest-PID) member.
    let non_shell = live
        .iter()
        .copied()
        .filter(|member| !WRAPPER_SHELLS.contains(&member.name.as_str()));
    let pick = |candidates: &[&GroupMember]| -> Option<String> {
        candidates
            .iter()
            .copied()
            .find(|member| member.pid == pgid)
            .or_else(|| candidates.iter().copied().max_by_key(|member| member.pid))
            .map(|member| member.name.clone())
    };
    let non_shell_vec: Vec<&GroupMember> = non_shell.collect();
    if !non_shell_vec.is_empty() {
        pick(&non_shell_vec)
    } else {
        pick(&live)
    }
}

fn normalize_comm_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = Path::new(trimmed)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(trimmed)
        .trim_start_matches('-');
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_probe_reads_only_the_executable_name() {
        // Production retries this best-effort probe on later ticks.
        // A busy parallel test runner may exhaust one attempt; this test
        // checks the discovered name, not the scheduler's latency.
        let pgid = nix::unistd::getpgrp().as_raw();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let name = loop {
            if let Some(name) = process_group_name(pgid) {
                break name;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "current process group"
            );
            std::thread::sleep(RETRY_INTERVAL);
        };
        assert!(!name.contains('/'), "{name:?}");
        assert!(!name.contains("--"), "{name:?}");
    }

    #[test]
    fn parses_ps_group_output_with_exited_leader_and_spaces_in_path() {
        let output = "\
  100 Z+   (true)
  101 S+   /Applications/Visual Studio Code.app/Contents/MacOS/sleep
";
        let members = parse_ps_group_output(output);
        assert_eq!(select_group_member(100, &members).as_deref(), Some("sleep"));
    }

    #[test]
    fn prefers_non_shell_child_over_wrapper_shell_leader() {
        let members = vec![
            GroupMember {
                pid: 200,
                name: "sh".into(),
                zombie: false,
            },
            GroupMember {
                pid: 201,
                name: "python3".into(),
                zombie: false,
            },
        ];
        assert_eq!(
            select_group_member(200, &members).as_deref(),
            Some("python3")
        );
    }

    #[test]
    fn parses_linux_proc_stat_including_parens_and_spaces() {
        let stat = "1234 (my (app) name) S 1000 1230 1000 0 -1 0 0 0";
        let (pid, pgrp, member) = parse_linux_proc_stat(stat).expect("stat");
        assert_eq!(pid, 1234);
        assert_eq!(pgrp, 1230);
        assert_eq!(member.name, "my (app) name");
        assert!(!member.zombie);

        let zombie = "1230 (true) Z 1000 1230 1000 0 -1 0 0 0";
        let (_, _, member) = parse_linux_proc_stat(zombie).expect("zombie");
        assert!(member.zombie);
    }
}
