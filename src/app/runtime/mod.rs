mod auto_update;
mod control;
mod cursor_probe;
mod engine;
mod history;
mod input;
mod render;
mod results;
mod shutdown;
mod state;
mod title;
mod title_summary;
mod worker;

#[cfg(test)]
mod tests;

use std::{
    io::{IsTerminal, Read},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use control::*;
use cursor_probe::*;
use engine::*;
use history::*;
use input::*;
use render::*;
use results::*;
use shutdown::*;
use state::*;
use worker::*;

use crate::{
    config::{Config, ConfigPaths, ConfigWatcher},
    diagnostics::DebugLog,
    pty::{PtyChild, PtyReadEvent, PtyReadPump, SignalBridge},
    shell::{ShellKind, ShellSession},
    terminal::{
        InputDecoder, OutputHandle, OutputJoin, TerminalQueryKind, TerminalReplyRouter,
        TerminalSize,
    },
};
use crossbeam_channel::{Receiver, never, select, unbounded};
use portable_pty::ExitStatus;

pub(super) const ESCAPE_TIMEOUT: Duration = Duration::from_millis(24);
pub(super) const TERMINAL_QUERY_TIMEOUT: Duration = Duration::from_millis(250);
const LOOP_TICK: Duration = Duration::from_millis(8);
/// Once the child closes the PTY it should become reapable immediately; a
/// child wedged in the kernel's exit path never does, so the session loop
/// must stop waiting for it.
const CHILD_REAP_GRACE: Duration = Duration::from_secs(3);
/// A killed child reaps near-instantly; this only bounds a stuck reap.
const POST_KILL_REAP_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default)]
pub struct SessionOptions {
    pub shell: Option<ShellKind>,
    pub login: bool,
}

pub fn run_session(options: SessionOptions) -> crate::Result<u8> {
    validate_terminal_session()?;
    if std::env::var_os("HOKAN_ACTIVE").is_some() {
        return Err(crate::Error::Runtime(
            "refusing to start a recursive Hokan session".into(),
        ));
    }

    let paths = ConfigPaths::discover()?;
    let mut config_watcher = ConfigWatcher::new(
        paths.config_file.clone(),
        paths.credentials_file.clone(),
        Instant::now(),
    );
    let mut config = Arc::new(Config::load(&paths.config_file)?);
    config_watcher.watch_credential_path(
        crate::config::resolve_credential_path(&config.ai, &paths.credentials_file)
            .unwrap_or_else(|| paths.credentials_file.clone()),
    );
    let mut auto_update = auto_update::AutoUpdateScheduler::new();
    auto_update.tick(&config.update, Instant::now());
    let shell = options
        .shell
        .or(config.core.shell)
        .map_or_else(ShellKind::detect, Ok)?;
    let login = options.login || config.core.login_shell;
    let terminal_size = current_terminal_size()?;
    let overlay_height = u16::try_from(config.ui.max_rows).unwrap_or(u16::MAX).max(1);
    let logging = DebugLog::from_config(&paths.state_directory, &config.logging);
    let logging_warning = logging
        .as_ref()
        .err()
        .map(|error| format!("HK-LOG-OPEN: {error}"));
    let debug_log = logging.ok().flatten();
    // Support diagnostics shortcut: `HOKAN_DEBUG_LOG=1` forces the bounded
    // JSONL debug log on without editing the config file.
    let debug_log = debug_log.or_else(|| {
        (std::env::var_os("HOKAN_DEBUG_LOG").is_some_and(|value| value != "0"))
            .then(|| {
                DebugLog::from_config(
                    &paths.state_directory,
                    &crate::config::LoggingConfig {
                        enabled: true,
                        ..config.logging.clone()
                    },
                )
                .ok()
                .flatten()
            })
            .flatten()
    });
    if let Some(log) = &debug_log {
        log.session_started(shell, terminal_size);
    }

    let engine::LoadedHistory {
        store: history_store,
        index: history_index,
        policy: history_policy,
        cursor: history_cursor,
        native: native_history,
        warning: history_warning,
    } = load_history(&paths, &config, shell)?;
    if let Some(warning) = history_warning.as_ref().or(logging_warning.as_ref()) {
        eprintln!("hokan: {warning}");
    }
    let initial_cwd = std::env::current_dir()?;
    let shell_session = ShellSession::new(shell)?;
    let command = shell_session.command_builder(login)?;
    let (control_sender, mut control_receiver) = unbounded();
    let control_reader = shell_session.start_control_reader(control_sender)?;
    let mut pty = PtyChild::spawn(command, terminal_size)?;

    let token = shell_session.token();
    let (output_handle, output_join) =
        crate::terminal::spawn_stdout(token, terminal_size, overlay_height)
            .map_err(output_error)?;
    let mut output = OutputLease::new(output_handle, output_join);
    configure_overlay(output.handle(), &config)?;
    output
        .handle()
        .configure_title(config.ui.sync_title.then(|| shell.name().to_owned()))
        .map_err(output_error)?;
    output
        .handle()
        .configure_cwd(Some(build_cwd_sync_config()))
        .map_err(output_error)?;
    output
        .handle()
        .sync_cwd(initial_cwd.clone())
        .map_err(output_error)?;
    let mut title_probe = title::ForegroundTitleProbe::start();
    // Normalize any mode leaked by a previous process before child output is
    // forwarded. Native line editors re-enable bracketed paste themselves.
    output
        .handle()
        .set_bracketed_paste(false)
        .map_err(output_error)?;
    output.handle().barrier().map_err(output_error)?;
    if let Some(log) = &debug_log {
        output
            .handle()
            .set_debug_log(Some(log.clone()))
            .map_err(output_error)?;
    }

    let pty_descriptor = pty.enable_nonblocking_reads()?;
    let pty_reader = pty.take_reader()?;
    let (pty_sender, mut pty_receiver) = unbounded();
    let pty_pump = PtyReadPump::start(
        pty_reader,
        pty_descriptor,
        output.handle().clone(),
        pty_sender,
    )?;
    let (signal_sender, signal_receiver) = unbounded();
    let signal_bridge = SignalBridge::start(signal_sender)?;
    let mut input_receiver = spawn_input_reader()?;

    let (engine, specs, commands, help) =
        build_engine(&paths, &config, Arc::clone(&history_index), None);
    let worker = ProviderWorker::start(engine, debug_log.clone())?;
    let (ai_sender, ai_receiver) = unbounded();
    let mut state = RuntimeState::new(
        shell,
        terminal_size,
        initial_cwd,
        shell.exact_buffer_sync(),
        history_cursor,
        overlay_height,
        paths.credentials_file.clone(),
        new_history_session_id()?,
        debug_log,
        commands,
        specs,
        help,
    );
    state.native_history = native_history;
    state.sync_title = config.ui.sync_title;
    state.title_mode = config.ui.title_mode;
    let mut decoder = InputDecoder::default();
    let mut reply_router = TerminalReplyRouter::default();
    let tmux_cursor_probe = TmuxCursorProbe::start_from_env();
    let mut tmux_cursor_results = tmux_cursor_probe
        .as_ref()
        .map(|probe| probe.results().clone())
        .unwrap_or_else(never);
    if tmux_cursor_probe.is_some() {
        state.cursor_probe_backend = CursorProbeBackend::Tmux;
    }

    let sync_query = reply_router.register(
        TerminalQueryKind::SynchronizedOutput,
        Instant::now(),
        TERMINAL_QUERY_TIMEOUT,
    )?;
    output
        .handle()
        .probe(sync_query.bytes)
        .map_err(output_error)?;

    let mut signal_receiver = signal_receiver;
    let mut worker_results = worker.results().clone();
    let mut ai_receiver = ai_receiver;
    let mut exit_status: Option<ExitStatus> = None;
    let mut terminating = false;
    let mut termination_started = None;
    let mut kill_sent = false;
    let mut reap_deadline: Option<Instant> = None;
    while exit_status.is_none() {
        let wait = state
            .scheduler
            .time_until_ready(Instant::now())
            .unwrap_or(LOOP_TICK)
            .min(LOOP_TICK);
        select! {
            recv(input_receiver) -> message => {
                if let Ok(bytes) = message {
                    route_terminal_input(
                        &bytes,
                        &mut reply_router,
                        &mut decoder,
                        &mut state,
                        &mut pty,
                        &shell_session,
                        output.handle(),
                        &worker,
                        &config,
                        &ai_sender,
                    )?;
                } else {
                    input_receiver = never();
                    terminating = true;
                    let _ = pty.signal_foreground(nix::sys::signal::Signal::SIGHUP);
                }
            }
            recv(control_receiver) -> message => {
                if let Ok(message) = message {
                    handle_control_message(
                        message,
                        &mut state,
                        output.handle(),
                        &worker,
                        history_store.as_ref(),
                        &history_index,
                        &history_policy,
                    )?;
                } else {
                    control_receiver = never();
                }
            }
            recv(pty_receiver) -> message => {
                if let Ok(message) = message {
                    if matches!(message, PtyReadEvent::Eof) {
                        reap_deadline
                            .get_or_insert_with(|| Instant::now() + CHILD_REAP_GRACE);
                    }
                    handle_pty_event(message, &mut state, output.handle())?;
                } else {
                    pty_receiver = never();
                    reap_deadline.get_or_insert_with(|| Instant::now() + CHILD_REAP_GRACE);
                }
            }
            recv(signal_receiver) -> message => {
                if let Ok(message) = message {
                    terminating |= handle_signal(message, &mut state, &mut pty, output.handle())?;
                } else {
                    signal_receiver = never();
                }
            }
            recv(worker_results) -> message => {
                if let Ok(result) = message {
                    handle_provider_result(result, &mut state, output.handle())?;
                    retry_pending_accept(
                        &mut state,
                        &mut pty,
                        &shell_session,
                        output.handle(),
                        &worker,
                        &config,
                        &ai_sender,
                    )?;
                } else {
                    worker_results = never();
                }
            }
            recv(ai_receiver) -> message => {
                if let Ok(result) = message {
                    handle_ai_result(result, &mut state, output.handle())?;
                } else {
                    ai_receiver = never();
                }
            }
            recv(tmux_cursor_results) -> message => {
                match message {
                    Ok(result) => {
                        if handle_tmux_cursor_result(result, &mut state, output.handle())? {
                            render_current(&mut state, output.handle())?;
                        }
                    }
                    Err(_) => {
                        // A panicked or otherwise failed helper must not leave a
                        // disconnected receiver permanently ready in `select!`.
                        tmux_cursor_results = never();
                        state.pending_tmux_cursor = None;
                        state.tmux_cursor_retry_at = None;
                        if state.cursor_probe_backend == CursorProbeBackend::Tmux {
                            state.cursor_probe_backend = CursorProbeBackend::TerminalPrivate;
                            state.need_cpr = state.editing() && !state.foreground_process();
                        }
                    }
                }
            }
            default(wait) => {}
        }

        let now = Instant::now();
        if decoder.has_pending_ambiguity() && state.escape_deadline.is_none() {
            state.escape_deadline = Some(now + ESCAPE_TIMEOUT);
        }
        if state
            .escape_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            state.escape_deadline = None;
            if let Some(event) = decoder.flush_ambiguous() {
                handle_input_event(
                    event,
                    &mut state,
                    &mut pty,
                    &shell_session,
                    output.handle(),
                    &worker,
                    &config,
                    &ai_sender,
                )?;
            }
        }
        // Keep terminal-reply ownership aligned with the shell state. Expired
        // Hokan replies are released when a foreground child takes the PTY,
        // because the child can issue the same terminal queries itself.
        route_terminal_input(
            &[],
            &mut reply_router,
            &mut decoder,
            &mut state,
            &mut pty,
            &shell_session,
            output.handle(),
            &worker,
            &config,
            &ai_sender,
        )?;
        let mut routed_input = reply_router.set_foreground(state.foreground_process());
        let expired = reply_router.expire(now);
        for reply in expired.replies {
            if handle_terminal_reply(reply, &mut state, output.handle())? {
                render_current(&mut state, output.handle())?;
            }
        }
        routed_input.extend_from_slice(&expired.input);
        let routed_input = output
            .handle()
            .filter_color_replies(&routed_input, state.foreground_process())
            .map_err(output_error)?;
        forward_terminal_input(
            &routed_input,
            &mut decoder,
            &mut state,
            &mut pty,
            &shell_session,
            output.handle(),
            &worker,
            &config,
            &ai_sender,
        )?;
        maybe_probe_cursor(
            &mut state,
            &mut reply_router,
            tmux_cursor_probe.as_ref(),
            output.handle(),
        )?;
        state.refresh_help_results(&worker)?;
        flush_scheduled_frame(&mut state, output.handle())?;
        if let Some(store) = &history_store {
            if state
                .history_sync_at
                .is_some_and(|deadline| now >= deadline)
            {
                sync_history(&mut state, Some(store), &history_index, &history_policy)?;
            } else {
                flush_pending_history(&mut state, store)?;
            }
        }
        handle_config_reload(
            &mut config_watcher,
            now,
            &mut config,
            &paths,
            &history_index,
            &worker,
            &mut state,
            output.handle(),
        )?;
        if !terminating {
            auto_update.tick(&config.update, now);
        }
        detect_foreground_process(&mut state, &pty, output.handle(), &worker)?;
        if config.ui.sync_title && state.foreground_process() {
            if let Some((summary, deadline)) = state.pending_command_title.as_ref()
                && (pty.shell_is_foreground() == Some(false) || now >= *deadline)
            {
                let summary = summary.clone();
                state.pending_command_title = None;
                output
                    .handle()
                    .command_title(summary)
                    .map_err(output_error)?;
            }
        } else {
            state.pending_command_title = None;
        }
        if let Some(probe) = &mut title_probe {
            probe.tick(
                config.ui.sync_title && state.foreground_process(),
                config.ui.title_mode == crate::config::TitleMode::Command,
                state.pending_command_title.is_some(),
                &pty,
                output.handle(),
                now,
            )?;
        }
        exit_status = pty.try_wait()?;
        if terminating {
            let started = *termination_started.get_or_insert(now);
            if !kill_sent
                && exit_status.is_none()
                && now.saturating_duration_since(started) >= Duration::from_secs(1)
            {
                pty.kill()?;
                kill_sent = true;
                reap_deadline = Some(now + POST_KILL_REAP_GRACE);
            }
        }
        if exit_status.is_none() && reap_deadline.is_some_and(|deadline| now >= deadline) {
            // The child's output ended or it survived SIGKILL: either way it
            // is not coming back, and waiting on its reap could hang forever.
            let _ = pty.kill();
            break;
        }
    }

    if let Some(store) = &history_store {
        flush_history_before_exit(&mut state, store);
    }
    pty.close_writer();
    state.cancel_ai();
    // Settle in-flight terminal replies while the guard still owns raw mode,
    // before any output-shutdown path may restore the terminal.
    drain_terminal_queries_before_exit(&mut reply_router, &input_receiver);
    // If the drain wedges (a producer parked on a full mailbox, or a terminal
    // that stopped reading) the watchdog closes the mailbox so the joins
    // below can still complete.
    let watchdog = ShutdownWatchdog::start(output.handle().clone());
    pty_pump.join()?;
    let _ = output.handle().barrier();
    output.finish()?;
    watchdog.disarm();
    drop(signal_bridge);
    drop(control_reader);
    drop(worker);
    let exit_code = exit_status.map_or(1, |status| status.exit_code().min(255) as u8);
    let leave_requested = shell_session.leave_requested()?;
    if leave_requested {
        shell_session.record_integration_leave()?;
    }
    if let Some(log) = &state.debug_log {
        log.session_finished(exit_code);
    }
    Ok(if leave_requested { 0 } else { exit_code })
}

/// Finish probes already written to the terminal while raw mode still owns
/// their replies. Otherwise a fast shell exit can restore canonical echo
/// before its last CPR arrives, leaking the response into the outer shell.
/// No new probes are issued here, and an unresponsive terminal cannot hold
/// shutdown longer than one normal query timeout.
fn drain_terminal_queries_before_exit(router: &mut TerminalReplyRouter, input: &Receiver<Vec<u8>>) {
    let deadline = Instant::now() + TERMINAL_QUERY_TIMEOUT;
    while router.has_outstanding() {
        let now = Instant::now();
        router.expire(now);
        if !router.has_outstanding() || now >= deadline {
            break;
        }
        match input.recv_timeout(deadline.saturating_duration_since(now).min(LOOP_TICK)) {
            Ok(bytes) => {
                // The child has exited: route only to settle reply ownership,
                // never apply cursor positions or schedule replacement probes.
                router.route(&bytes, Instant::now());
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
    router.cancel();
}

fn validate_terminal_session() -> crate::Result<()> {
    if !std::io::stdin().is_terminal() || !crate::terminal::process_stdout_is_terminal() {
        return Err(crate::Error::Runtime(
            "hokan requires terminal stdin and stdout".into(),
        ));
    }
    if std::env::var("TERM").ok().as_deref() == Some("dumb") {
        return Err(crate::Error::Runtime(
            "TERM=dumb does not support the Hokan overlay".into(),
        ));
    }
    Ok(())
}

pub(super) fn current_terminal_size() -> crate::Result<TerminalSize> {
    let (cols, rows) = crossterm::terminal::size()?;
    TerminalSize::new(rows, cols)
}

fn spawn_input_reader() -> crate::Result<Receiver<Vec<u8>>> {
    let (sender, receiver) = unbounded();
    thread::Builder::new()
        .name("hokan-stdin".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut bytes = vec![0_u8; 16 * 1024];
            loop {
                match stdin.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(count) => {
                        if sender.send(bytes[..count].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })?;
    Ok(receiver)
}

pub(super) fn output_error(error: crate::terminal::OutputError) -> crate::Error {
    crate::Error::Runtime(error.to_string())
}

fn build_cwd_sync_config() -> crate::terminal::CwdSyncConfig {
    let vscode_mode = std::env::var("TERM_PROGRAM").ok().as_deref() == Some("vscode")
        && std::env::var_os("TMUX").is_none();
    let vscode_nonce = vscode_mode
        .then(|| {
            std::env::var("VSCODE_NONCE")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .flatten();
    let hostname = std::env::var("HOSTNAME").unwrap_or_default();
    crate::terminal::CwdSyncConfig {
        vscode_mode,
        vscode_nonce,
        hostname,
    }
}

struct OutputLease {
    handle: OutputHandle,
    join: Option<OutputJoin<std::io::Stdout>>,
}

impl OutputLease {
    const fn new(handle: OutputHandle, join: OutputJoin<std::io::Stdout>) -> Self {
        Self {
            handle,
            join: Some(join),
        }
    }

    const fn handle(&self) -> &OutputHandle {
        &self.handle
    }

    fn finish(&mut self) -> crate::Result<()> {
        self.handle.restore_and_exit().map_err(output_error)?;
        self.join_actor()
    }

    /// Join the actor with a bounded wait: a wedged stdout write would
    /// otherwise pin teardown forever. Past the grace period stdout is
    /// switched to nonblocking so the write fails fast; if the actor still
    /// does not exit, raw mode is restored directly and the thread is left
    /// for process exit to reclaim.
    fn join_actor(&mut self) -> crate::Result<()> {
        let Some(join) = self.join.take() else {
            return Ok(());
        };
        let waiter = spawn_join_waiter(join);
        let result = match waiter.recv_timeout(ACTOR_JOIN_GRACE) {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let saved = set_stdout_nonblocking();
                let forced = waiter.recv_timeout(ACTOR_FORCE_GRACE).ok();
                restore_stdout_flags(saved);
                if forced.is_none() {
                    let _ = crossterm::terminal::disable_raw_mode();
                }
                forced
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
        };
        match result {
            None => Ok(()),
            Some(Err(_)) => Err(crate::Error::Runtime("output actor panicked".into())),
            Some(Ok(actor_result)) => actor_result.map_err(output_error).map(|_| ()),
        }
    }
}

impl Drop for OutputLease {
    fn drop(&mut self) {
        let _ = self.handle.restore_and_exit();
        let _ = self.join_actor();
    }
}
