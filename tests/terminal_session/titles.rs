use super::*;

#[test]
fn real_session_title_tracks_foreground_and_returns_to_shell() {
    use std::os::unix::fs::PermissionsExt;

    for shell in ["zsh", "bash", "fish"] {
        if !command_exists(shell) {
            continue;
        }
        let (home, work) = fixture_directories();
        let bin_dir = work.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let stub = bin_dir.join("sleep");
        fs::write(
            &stub,
            "#!/bin/sh\nprintf 'SLEEP_READY\\n'\nPATH=\"$HOKAN_ORIG_PATH\" exec sleep \"$@\"\n",
        )
        .expect("stub sleep");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod stub");
        let path_env = format!("{}:{orig_path}", bin_dir.display());
        fs::write(home.path().join(".bashrc"), "PS1='HK> '\n").expect("bash fixture");
        fs::create_dir_all(home.path().join(".config/fish")).expect("fish directory");
        fs::write(
            home.path().join(".config/fish/config.fish"),
            "function fish_prompt; printf 'HK> '; end\nfunction fish_title; end\n",
        )
        .expect("fish fixture");
        let mut command = CommandBuilder::new(hokan_test_bin());
        command.args(["--shell", shell]);
        configure_command(&mut command, &home, &work);
        command.env("HOKAN_ORIG_PATH", &orig_path);
        command.env("PATH", path_env);
        let mut terminal = TerminalSession::spawn_command(home, work, command, 2);
        terminal.wait_for_screen("HK> ");
        terminal.wait_for_sync_replies(1);
        let start = terminal.transcript.len();
        terminal.write(b"sleep 30\r");
        terminal.wait_for_bytes_since(start, b"\x1b]0;sleep\x07");
        // Wait until the child has completed execve with default SIGINT
        // handling; sending Ctrl-C right after tcsetpgrp can be swallowed by
        // the shell's pre-exec signal handler and leave `sleep 30` running.
        terminal.wait_for_bytes_since(start, b"SLEEP_READY");
        let start = terminal.transcript.len();
        terminal.write(b"\x03");
        terminal.wait_for_bytes_since(start, format!("\x1b]0;{shell}\x07").as_bytes());
        terminal.exit_shell();
        terminal.wait_until_exit();
    }
}

#[test]
fn real_session_title_preserves_application_osc_until_prompt() {
    if !command_exists("zsh") {
        return;
    }
    let mut terminal = TerminalSession::spawn();
    terminal.wait_for_screen("HK> ");
    let start = terminal.transcript.len();
    terminal.write(b"printf '\\033]0;APP_CUSTOM\\007'; sleep 30\r");
    terminal.wait_for_bytes_since(start, b"\x1b]0;APP_CUSTOM\x07");
    let custom = terminal.transcript.len();
    terminal.settle(Duration::from_millis(1200));
    assert!(
        !terminal.transcript[custom..]
            .windows(4)
            .any(|b| b == b"\x1b]0;")
    );
    terminal.write(b"\x03");
    terminal.wait_for_bytes_since(custom, b"\x1b]0;zsh\x07");
    terminal.exit_shell();
    terminal.wait_until_exit();
}

#[test]
fn real_session_title_tracks_exec_replacing_the_shell() {
    if !command_exists("zsh") {
        return;
    }
    let mut terminal = TerminalSession::spawn();
    terminal.wait_for_screen("HK> ");
    let start = terminal.transcript.len();
    terminal.write(b"exec sleep 30\r");
    terminal.wait_for_bytes_since(start, b"\x1b]0;sleep\x07");
    terminal.write(b"\x03");
    terminal.wait_until_exit();
}

#[test]
fn real_session_title_crosses_tmux_when_window_titles_are_enabled() {
    if !command_exists("zsh") || !command_exists("tmux") {
        return;
    }
    let mut terminal = TerminalSession::spawn_in_tmux();
    terminal.wait_for_screen("HK> ");
    let start = terminal.transcript.len();
    terminal.write(b"tmux set -g set-titles-string '#{pane_title}'; tmux set -g set-titles on\r");
    terminal.wait_for_bytes_since(start, b";zsh\x07");
    let start = terminal.transcript.len();
    terminal.write(b"sleep 30\r");
    terminal.wait_for_bytes_since(start, b";sleep\x07");
    let start = terminal.transcript.len();
    terminal.write(b"\x03");
    terminal.wait_for_bytes_since(start, b";zsh\x07");
    terminal.exit_shell();
    terminal.wait_until_exit();
}

#[test]
fn real_session_title_preserves_theme_prompt_and_can_be_disabled() {
    if !command_exists("zsh") {
        return;
    }
    for enabled in [true, false] {
        let (home, work) = fixture_directories();
        fs::write(
            home.path().join(".config/hokan/config.toml"),
            format!("version = 1\n[ui]\nsync_title = {enabled}\n"),
        )
        .expect("title config");
        fs::write(
            home.path().join(".zshrc"),
            "PROMPT='HK> '\nRPROMPT=''\nprecmd() { printf '\\033]0;THEME\\007'; }\n",
        )
        .expect("theme fixture");
        let mut terminal = TerminalSession::spawn_hokan(home, work, 2);
        terminal.wait_for_screen("HK> ");
        terminal.wait_for_sync_replies(1);
        let start = terminal.transcript.len();
        terminal.write(b"sleep 30\r");
        if enabled {
            terminal.wait_for_bytes_since(start, b"\x1b]0;sleep\x07");
        } else {
            terminal.settle(Duration::from_millis(700));
        }
        let start = terminal.transcript.len();
        terminal.write(b"\x03");
        terminal.wait_for_bytes_since(start, b"\x1b]0;THEME\x07");
        terminal.settle(Duration::from_millis(150));
        assert!(
            !terminal.transcript[start..]
                .windows(8)
                .any(|b| b == b"\x1b]0;zsh\x07")
        );
        if !enabled {
            assert!(
                !terminal
                    .transcript
                    .windows(10)
                    .any(|b| b == b"\x1b]0;sleep\x07")
            );
        }
        terminal.exit_shell();
        terminal.wait_until_exit();
    }
}

#[test]
fn real_session_title_publishes_sanitized_command_summary_across_shells() {
    use std::os::unix::fs::PermissionsExt;

    for shell in ["zsh", "bash", "fish"] {
        if !command_exists(shell) {
            continue;
        }
        let (home, work) = fixture_directories();
        let bin_dir = work.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        let stub = bin_dir.join("npm");
        fs::write(&stub, "#!/bin/sh\nprintf 'NPM_READY\\n'\nexec sleep 30\n").expect("stub npm");
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod stub");

        let path_env = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        fs::write(home.path().join(".bashrc"), "PS1='HK> '\n").expect("bash fixture");
        fs::create_dir_all(home.path().join(".config/fish")).expect("fish directory");
        fs::write(
            home.path().join(".config/fish/config.fish"),
            "function fish_prompt; printf 'HK> '; end\nfunction fish_title; end\n",
        )
        .expect("fish fixture");

        let mut command = CommandBuilder::new(hokan_test_bin());
        command.args(["--shell", shell]);
        configure_command(&mut command, &home, &work);
        command.env("PATH", path_env);
        let mut terminal = TerminalSession::spawn_command(home, work, command, 2);
        terminal.wait_for_screen("HK> ");
        terminal.wait_for_sync_replies(1);
        let start = terminal.transcript.len();
        terminal.write(b"API_KEY=sk-secret1234567890 npm run dev --token=topsecret\r");
        terminal.wait_for_bytes_since(start, b"\x1b]0;npm run dev\x07");
        // Wait until the stub has completed execve with default SIGINT
        // handling before interrupting it with Ctrl-C.
        terminal.wait_for_bytes_since(start, b"NPM_READY");
        for osc_title in extract_osc0_titles(&terminal.transcript[start..]) {
            assert!(
                !osc_title.contains("sk-secret") && !osc_title.contains("topsecret"),
                "secret leaked into OSC 0 title: {osc_title:?}"
            );
        }
        let start = terminal.transcript.len();
        terminal.write(b"\x03");
        terminal.wait_for_bytes_since(start, format!("\x1b]0;{shell}\x07").as_bytes());
        terminal.exit_shell();
        terminal.wait_until_exit();
    }
}

#[test]
fn real_session_process_mode_tracks_pipeline_after_leader_exits() {
    if !command_exists("zsh") {
        return;
    }
    let (home, work) = fixture_directories();
    fs::write(
        home.path().join(".config/hokan/config.toml"),
        "version = 1\n[ui]\nsync_title = true\ntitle_mode = \"process\"\n",
    )
    .expect("process mode config");
    let mut terminal = TerminalSession::spawn_hokan(home, work, 2);
    terminal.wait_for_screen("HK> ");
    terminal.wait_for_sync_replies(1);
    let start = terminal.transcript.len();
    // Leader exits immediately while `sleep` stays alive in the foreground pgrp.
    terminal.write(b"sh -c 'exit 0' | sleep 30\r");
    terminal.wait_for_bytes_since(start, b"\x1b]0;sleep\x07");
    let start = terminal.transcript.len();
    terminal.write(b"\x03");
    terminal.wait_for_bytes_since(start, b"\x1b]0;zsh\x07");
    terminal.exit_shell();
    terminal.wait_until_exit();
}

#[test]
fn real_session_osc1_does_not_suppress_hokan_titles() {
    if !command_exists("zsh") {
        return;
    }
    let (home, work) = fixture_directories();
    fs::write(
        home.path().join(".zshrc"),
        "PROMPT='HK> '\nRPROMPT=''\nprintf '\\033]1;ICON_ONLY\\007'\n",
    )
    .expect("osc1 zshrc");
    let mut terminal = TerminalSession::spawn_hokan(home, work, 2);
    terminal.wait_for_screen("HK> ");
    terminal.wait_for_sync_replies(1);
    let start = terminal.transcript.len();
    terminal.write(b"sleep 30\r");
    terminal.wait_for_bytes_since(start, b"\x1b]0;sleep\x07");
    let start = terminal.transcript.len();
    terminal.write(b"\x03");
    terminal.wait_for_bytes_since(start, b"\x1b]0;zsh\x07");
    terminal.exit_shell();
    terminal.wait_until_exit();
}

#[test]
fn real_session_bridges_vscode_cwd_with_nonce_and_isolates_child_env() {
    if !command_exists("zsh") {
        return;
    }
    let (home, work) = fixture_directories();
    let subdir = work.path().join("sub dir");
    fs::create_dir(&subdir).expect("subdir");
    let canonical_sub = fs::canonicalize(&subdir).expect("canonical subdir");

    let mut command = CommandBuilder::new(hokan_test_bin());
    command.args(["--shell", "zsh"]);
    configure_command(&mut command, &home, &work);
    command.env("TERM_PROGRAM", "vscode");
    command.env("VSCODE_INJECTION", "1");
    command.env("VSCODE_NONCE", "testnonce123");
    let mut terminal = TerminalSession::spawn_command(home, work, command, 2);
    terminal.wait_for_screen("HK> ");
    terminal.wait_for_sync_replies(1);

    let start = terminal.transcript.len();
    terminal.write(b"cd 'sub dir'\r");
    let expected = format!(
        "\x1b]633;P;Cwd={};testnonce123\x07",
        canonical_sub.display()
    );
    terminal.wait_for_bytes_since(start, expected.as_bytes());

    terminal.write(b"echo \"NONCE=${VSCODE_NONCE:-unset}\"\r");
    terminal.wait_for_screen("NONCE=unset");
    terminal.exit_shell();
    terminal.wait_until_exit();
}

#[test]
fn real_session_emits_osc7_cwd_outside_vscode() {
    if !command_exists("zsh") {
        return;
    }
    let (home, work) = fixture_directories();
    let subdir = work.path().join("sub dir");
    fs::create_dir(&subdir).expect("subdir");

    let mut command = CommandBuilder::new(hokan_test_bin());
    command.args(["--shell", "zsh"]);
    configure_command(&mut command, &home, &work);
    command.env_remove("TERM_PROGRAM");
    command.env_remove("VSCODE_INJECTION");
    command.env_remove("VSCODE_NONCE");
    let mut terminal = TerminalSession::spawn_command(home, work, command, 2);
    terminal.wait_for_screen("HK> ");
    terminal.wait_for_sync_replies(1);

    let start = terminal.transcript.len();
    terminal.write(b"cd 'sub dir'\r");
    terminal.wait_for_bytes_since(start, b"/sub%20dir\x07");
    assert!(
        terminal.transcript[start..]
            .windows(b"\x1b]7;file://".len())
            .any(|window| window == b"\x1b]7;file://")
    );
    terminal.exit_shell();
    terminal.wait_until_exit();
}

fn extract_osc0_titles(bytes: &[u8]) -> Vec<String> {
    let mut titles = Vec::new();
    let mut index = 0usize;
    while index + 4 <= bytes.len() {
        if &bytes[index..index + 4] == b"\x1b]0;" {
            let payload_start = index + 4;
            if let Some(end) = bytes[payload_start..].iter().position(|&b| b == 0x07) {
                titles.push(
                    String::from_utf8_lossy(&bytes[payload_start..payload_start + end])
                        .into_owned(),
                );
                index = payload_start + end + 1;
                continue;
            }
        }
        index += 1;
    }
    titles
}
