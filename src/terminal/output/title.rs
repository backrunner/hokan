use std::{io::Write, path::PathBuf};

use super::{OutputActor, OutputError};

/// Configuration for synchronizing the active shell working directory to the
/// host terminal (`OSC 7` universally, or `OSC 633;P;Cwd` for VS Code / Cursor).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CwdSyncConfig {
    pub vscode_mode: bool,
    pub vscode_nonce: Option<String>,
    pub hostname: String,
}

/// A fallback title belongs to one shell command. Child OSC titles win for
/// the rest of that command, including when a slow process-name lookup or
/// delayed control-FIFO event arrives after the application published its own
/// title.
#[derive(Default)]
pub(super) struct TitleSync {
    pub(super) shell: Option<String>,
    pub(super) generation: u64,
    sync_process_comm: bool,
    child_owned: bool,
    command_owned: bool,
    first_prompt_seen: bool,
    shell_owns_prompt: bool,
    pending: Option<String>,
    published: Option<String>,
}

impl TitleSync {
    pub(super) fn probe_generation(&self) -> Option<u64> {
        (self.shell.is_some() && !self.child_owned && !self.command_owned)
            .then_some(self.generation)
    }

    pub(super) fn configure(&mut self, shell: Option<String>, sync_process_comm: bool) {
        self.sync_process_comm = sync_process_comm;
        if self.shell == shell {
            return;
        }
        self.shell = shell;
        self.next_command();
        self.pending = self.shell.clone();
    }

    pub(super) fn next_command(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.child_owned = false;
        self.command_owned = false;
        self.pending = None;
    }

    pub(super) fn child_title(&mut self, foreground: bool) {
        // A shell/theme that publishes a title during startup already owns
        // prompt titles (including fish's native fish_title). Leave those
        // alone when subsequent prompts race their FIFO notifications.
        if !self.first_prompt_seen && !foreground {
            self.shell_owns_prompt = true;
        }
        self.child_owned = true;
        self.command_owned = false;
        self.pending = None;
        self.published = None;
    }

    pub(super) fn command_title(&mut self, title: String) {
        if self.shell.is_some() && !self.child_owned {
            self.command_owned = true;
            self.pending = Some(title);
        }
    }

    pub(super) fn foreground_title(&mut self, generation: u64, title: String) {
        if self.shell.is_some()
            && generation == self.generation
            && !self.child_owned
            && !self.command_owned
        {
            self.pending = Some(title);
        }
    }

    pub(super) fn prompt(&mut self) {
        self.first_prompt_seen = true;
        self.next_command();
        if !self.shell_owns_prompt {
            self.pending = self.shell.clone();
        }
    }

    fn take_sequence(&mut self) -> Option<(String, String)> {
        let title = self.pending.take()?;
        // Never allow control bytes or an unbounded payload into OSC 0. In
        // particular BEL/ESC/C1 must not terminate the title and turn the
        // suffix into terminal instructions.
        let title: String = title
            .chars()
            .filter(|c| !c.is_control())
            .take(128)
            .collect();
        if title.is_empty() || self.published.as_ref() == Some(&title) {
            return None;
        }
        self.published = Some(title.clone());
        let sequence = format!("\x1b]0;{title}\x07");
        Some((title, sequence))
    }
}

/// Publishes CWD changes to the host terminal unless the child shell already
/// emits its own `OSC 7` or `OSC 633;P;Cwd` updates.
#[derive(Default)]
pub(super) struct CwdSync {
    config: Option<CwdSyncConfig>,
    child_owns_cwd: bool,
    pending: Option<PathBuf>,
    published: Option<PathBuf>,
}

impl CwdSync {
    pub(super) fn configure(&mut self, config: Option<CwdSyncConfig>) {
        if self.config == config {
            return;
        }
        self.config = config;
        if self.config.is_none() {
            self.pending = None;
            self.published = None;
        }
    }

    pub(super) fn child_cwd(&mut self) {
        self.child_owns_cwd = true;
        self.pending = None;
        self.published = None;
    }

    pub(super) fn update(&mut self, cwd: PathBuf) {
        if self.config.is_some()
            && !self.child_owns_cwd
            && cwd.is_absolute()
            && self.published.as_ref() != Some(&cwd)
        {
            self.pending = Some(cwd);
        }
    }

    fn take_sequence(&mut self) -> Option<String> {
        let config = self.config.as_ref()?;
        if self.child_owns_cwd {
            self.pending = None;
            return None;
        }
        let cwd = self.pending.take()?;
        if !cwd.is_absolute() || self.published.as_ref() == Some(&cwd) {
            return None;
        }
        let path_str = cwd.to_str()?;
        if path_str.is_empty() || path_str.contains('\0') {
            return None;
        }
        let sequence = if config.vscode_mode {
            format_vscode_cwd(path_str, config.vscode_nonce.as_deref())
        } else {
            format_osc7_cwd(&config.hostname, path_str)
        };
        self.published = Some(cwd);
        Some(sequence)
    }
}

fn format_osc7_cwd(hostname: &str, path: &str) -> String {
    let host: String = hostname
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        .collect();
    let encoded = percent_encode_path(path);
    format!("\x1b]7;file://{host}{encoded}\x07")
}

fn percent_encode_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn format_vscode_cwd(path: &str, nonce: Option<&str>) -> String {
    let escaped = escape_vscode_osc_value(path);
    let valid_nonce = nonce.filter(|value| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b';')
    });
    match valid_nonce {
        Some(nonce) => format!("\x1b]633;P;Cwd={escaped};{nonce}\x07"),
        None => format!("\x1b]633;P;Cwd={escaped}\x07"),
    }
}

/// Escape property payloads according to VS Code's `deserializeVSCodeOscMessage`
/// convention: control characters (C0, DEL, and C1) as `\xHH`, `\` as `\\`,
/// `;` as `\x3b`.
fn escape_vscode_osc_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() {
            use std::fmt::Write as _;
            let _ = write!(out, "\\x{:02x}", ch as u32);
        } else if ch == '\\' {
            out.push_str("\\\\");
        } else if ch == ';' {
            out.push_str("\\x3b");
        } else {
            out.push(ch);
        }
    }
    out
}

/// Truncate a title to the Linux `TASK_COMM_LEN - 1` (15-byte) limit without
/// splitting a UTF-8 codepoint or leaving control characters.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn truncate_linux_comm(title: &str) -> Option<String> {
    let mut out = String::new();
    for ch in title.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > 15 {
            break;
        }
        out.push(ch);
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(target_os = "linux")]
fn sync_linux_process_comm(title: &str) {
    if let Some(comm) = truncate_linux_comm(title) {
        // Writing `/proc/self/comm` updates the main thread's kernel `comm`
        // (equivalent to `prctl(PR_SET_NAME)` on the thread group leader)
        // without requiring `unsafe` code.
        let _ = std::fs::write("/proc/self/comm", comm);
    }
}

#[cfg(not(target_os = "linux"))]
fn sync_linux_process_comm(_title: &str) {}

impl<W: Write> OutputActor<W> {
    pub(super) fn flush_title(&mut self) -> Result<(), OutputError> {
        // The decoder may be withholding an ESC that has not reached the
        // scanner yet. Neither a partial marker nor an arbitrary child
        // UTF-8/control sequence may be interrupted by our title or CWD OSC.
        if self.scanner.is_safe() && !self.decoder.has_pending_bytes() {
            if let Some((title, sequence)) = self.title.take_sequence() {
                self.guard.write_control(sequence.as_bytes())?;
                if self.title.sync_process_comm {
                    sync_linux_process_comm(&title);
                }
            }
            if let Some(sequence) = self.cwd.take_sequence() {
                self.guard.write_control(sequence.as_bytes())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::output::ControlCommand;
    use crate::terminal::{ChildOutputBatch, DrainState, SessionToken, TerminalSize};

    fn actor() -> OutputActor<Vec<u8>> {
        OutputActor::new(
            Vec::new(),
            SessionToken::parse("0123456789abcdef0123456789abcdef").expect("token"),
            TerminalSize::new(24, 80).expect("size"),
            8,
        )
    }

    fn child(actor: &mut OutputActor<Vec<u8>>, bytes: &[u8]) {
        actor
            .handle_child(ChildOutputBatch {
                bytes: bytes.to_vec(),
                read_cycle: 1,
                drain: DrainState::DrainedToEagain,
            })
            .expect("child output");
        actor.flush_title().expect("flush title");
    }

    #[test]
    fn title_waits_for_split_utf8_csi_osc_and_decoder_prefixes() {
        for (head, tail) in [
            (b"\xe4".as_slice(), b"\xb8\xad".as_slice()),
            (b"\x1b[31", b"m"),
            (b"\x1b]7;file:///tmp", b"\x07"),
            (b"\x1b", b"[0m"),
        ] {
            let mut actor = actor();
            child(&mut actor, head);
            actor.title.configure(Some("zsh".into()), false);
            actor.flush_title().expect("defer title");
            assert!(actor.title.pending.is_some());
            child(&mut actor, tail);
            assert!(actor.title.pending.is_none());
            let bytes = actor.guard.finish().expect("finish");
            let prefix = [head, tail, b"\x1b]0;zsh\x07"].concat();
            assert!(bytes.starts_with(&prefix), "{bytes:?}");
        }
    }

    #[test]
    fn child_title_wins_over_late_probe_and_command_summary() {
        let mut actor = actor();
        actor.title.configure(Some("zsh".into()), false);
        actor.title.prompt();
        actor
            .handle_control(ControlCommand::SetForeground(true))
            .expect("foreground");
        let generation = actor.title.generation;
        child(&mut actor, b"\x1b]2;application");
        actor.title.foreground_title(generation, "sleep".into());
        actor.flush_title().expect("defer");
        child(&mut actor, b"\x1b\\");
        actor.title.foreground_title(generation, "sleep".into());
        actor.title.command_title("npm run dev".into());
        actor.flush_title().expect("child owns title");
        let bytes = actor.guard.finish().expect("finish");
        assert!(bytes.starts_with(b"\x1b]2;application\x1b\\"));
        assert!(!bytes.windows(7).any(|b| b == b";sleep\x07"));
        assert!(!bytes.windows(12).any(|b| b == b"npm run dev\x07"));
    }

    #[test]
    fn osc1_and_empty_osc0_do_not_suppress_hokan_titles() {
        let mut actor = actor();
        actor.title.configure(Some("zsh".into()), false);
        // OSC 1 (icon name only) and empty OSC 0 must not claim prompt ownership.
        child(&mut actor, b"\x1b]1;icon\x07\x1b]0;\x07");
        actor.recover_prompt_terminal_state().expect("prompt");
        actor.flush_title().expect("title after osc1");
        let bytes = actor.guard.finish().expect("finish");
        assert!(
            bytes
                .windows(b"\x1b]0;zsh\x07".len())
                .any(|b| b == b"\x1b]0;zsh\x07"),
            "{bytes:?}"
        );
    }

    #[test]
    fn command_title_suppresses_probe_until_next_command() {
        let mut title = TitleSync::default();
        title.configure(Some("zsh".into()), false);
        title.prompt();
        title.next_command();
        let generation = title.generation;
        assert_eq!(title.probe_generation(), Some(generation));
        title.command_title("npm run dev".into());
        assert_eq!(title.probe_generation(), None);
        assert_eq!(
            title.take_sequence().map(|(_, seq)| seq).as_deref(),
            Some("\x1b]0;npm run dev\x07")
        );
        title.foreground_title(generation, "node".into());
        assert!(title.take_sequence().is_none());
        title.prompt();
        assert_eq!(
            title.take_sequence().map(|(_, seq)| seq).as_deref(),
            Some("\x1b]0;zsh\x07")
        );
    }

    #[test]
    fn stale_probe_cannot_replace_prompt_or_next_command() {
        let mut title = TitleSync::default();
        title.configure(Some("bash".into()), false);
        title.prompt();
        title.next_command();
        let generation = title.generation;
        title.foreground_title(generation, "sleep".into());
        assert_eq!(
            title.take_sequence().map(|(_, seq)| seq).as_deref(),
            Some("\x1b]0;sleep\x07")
        );
        title.prompt();
        title.foreground_title(generation, "sleep".into());
        assert_eq!(
            title.take_sequence().map(|(_, seq)| seq).as_deref(),
            Some("\x1b]0;bash\x07")
        );
        title.next_command();
        title.foreground_title(generation, "sleep".into());
        assert!(title.take_sequence().is_none());
    }

    #[test]
    fn native_shell_title_survives_prompt_recovery() {
        let mut actor = actor();
        actor.title.configure(Some("fish".into()), false);
        child(&mut actor, b"\x1b]0;fish ~/project\x07");
        actor.recover_prompt_terminal_state().expect("prompt");
        actor.flush_title().expect("native title");
        let bytes = actor.guard.finish().expect("finish");
        assert!(!bytes.windows(9).any(|b| b == b"\x1b]0;fish\x07"));
    }

    #[test]
    fn title_is_bounded_sanitized_deduplicated_and_can_be_disabled() {
        let mut title = TitleSync::default();
        title.configure(Some("zsh".into()), false);
        title.next_command();
        title.foreground_title(
            title.generation,
            format!("\x1b\x07\n\u{009c}{}", "中".repeat(200)),
        );
        let expected = format!("\x1b]0;{}\x07", "中".repeat(128));
        assert_eq!(title.take_sequence().map(|(_, seq)| seq), Some(expected));
        title.foreground_title(title.generation, "中".repeat(200));
        assert!(title.take_sequence().is_none());
        title.configure(None, false);
        title.foreground_title(title.generation, "sleep".into());
        title.prompt();
        assert!(title.take_sequence().is_none());
    }

    #[test]
    fn cwd_sync_emits_osc7_and_vscode_osc633_and_yields_to_child() {
        let mut cwd = CwdSync::default();
        cwd.configure(Some(CwdSyncConfig {
            vscode_mode: false,
            vscode_nonce: None,
            hostname: "my-mac".into(),
        }));
        cwd.update(PathBuf::from("/Users/test/my project"));
        assert_eq!(
            cwd.take_sequence().as_deref(),
            Some("\x1b]7;file://my-mac/Users/test/my%20project\x07")
        );
        // Deduplicated for unchanged path.
        cwd.update(PathBuf::from("/Users/test/my project"));
        assert!(cwd.take_sequence().is_none());

        let mut vscode = CwdSync::default();
        vscode.configure(Some(CwdSyncConfig {
            vscode_mode: true,
            vscode_nonce: Some("abc-123".into()),
            hostname: "my-mac".into(),
        }));
        vscode.update(PathBuf::from("/tmp/a;b\\c"));
        assert_eq!(
            vscode.take_sequence().as_deref(),
            Some("\x1b]633;P;Cwd=/tmp/a\\x3bb\\\\c;abc-123\x07")
        );

        vscode.child_cwd();
        vscode.update(PathBuf::from("/tmp/other"));
        assert!(vscode.take_sequence().is_none());
    }

    #[test]
    fn linux_comm_truncation_respects_utf8_and_15_byte_limit() {
        assert_eq!(
            truncate_linux_comm("npm run dev").as_deref(),
            Some("npm run dev")
        );
        assert_eq!(
            truncate_linux_comm("python3 -m http.server").as_deref(),
            Some("python3 -m http")
        );
        let chinese = truncate_linux_comm("中".repeat(10).as_str()).expect("truncated");
        assert!(chinese.len() <= 15);
        assert_eq!(chinese, "中".repeat(5));
    }

    #[test]
    fn vscode_osc_escapes_del_and_c1_and_rejects_non_ascii_nonces() {
        assert_eq!(escape_vscode_osc_value("a\x7fb\u{009c}c"), "a\\x7fb\\x9cc");
        assert_eq!(
            format_vscode_cwd("/tmp/dir", Some("bad\u{009c}nonce")),
            "\x1b]633;P;Cwd=/tmp/dir\x07"
        );
        assert_eq!(
            format_vscode_cwd("/tmp/dir", Some("ok-nonce_1")),
            "\x1b]633;P;Cwd=/tmp/dir;ok-nonce_1\x07"
        );
    }
}
