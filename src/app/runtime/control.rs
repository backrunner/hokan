use std::{
    sync::{Arc, RwLock},
    time::Instant,
};

use super::{
    TERMINAL_QUERY_TIMEOUT,
    engine::build_engine,
    history::{history_control_ignores_space, record_history, sync_history},
    output_error,
    render::{hide_overlay_if_query_suppressed, render_current},
    state::RuntimeState,
    worker::ProviderWorker,
};
use crate::{
    completion::SyncQuality,
    config::{Config, ConfigPaths, ConfigReload, ConfigWatcher},
    history::{HistoryIndex, HistoryPolicy, HistoryStore},
    shell::{ControlMessage, ShellEvent},
    terminal::{OutputHandle, RenderGateRequest},
};

pub(super) fn handle_control_message(
    message: ControlMessage,
    state: &mut RuntimeState,
    output: &OutputHandle,
    worker: &ProviderWorker,
    store: Option<&HistoryStore>,
    history: &Arc<RwLock<HistoryIndex>>,
    policy: &HistoryPolicy,
) -> crate::Result<()> {
    match message {
        ControlMessage::Event(ShellEvent::PathChanged { path }) => {
            if state.commands.refresh_from_path(Some(path.as_os_str()))
                && state.editing()
                && state.buffer.sync != SyncQuality::Uncertain
                && (!state.buffer.text.trim().is_empty() || state.history_only)
            {
                state.schedule_query(worker)?;
            }
        }
        ControlMessage::Event(ShellEvent::Prompt {
            boundary_id,
            cwd,
            history_control,
        }) => {
            let queued_enter = std::mem::take(&mut state.queued_startup_enter);
            state.begin_prompt(worker, queued_enter)?;
            state.ignore_leading_space_history = history_control
                .as_deref()
                .is_some_and(history_control_ignores_space);
            if let Some(command) = state.pending_command.take() {
                if !state.ignore_leading_space_history || !command.starts_with(char::is_whitespace)
                {
                    record_history(command, None, state, store, history, policy)?;
                }
            } else {
                sync_history(state, store, history, policy)?;
            }
            state.cwd = cwd.clone();
            if !queued_enter {
                state.pending_command_title = None;
            }
            output.sync_cwd(cwd).map_err(output_error)?;
            state.history_only = false;
            state.history_navigation = false;
            state.need_cpr = !queued_enter;
            state
                .buffer
                .reset_prompt(if state.shell.exact_buffer_sync() {
                    SyncQuality::Exact
                } else {
                    SyncQuality::Mirrored
                })?;
            state.pending_reanchor = false;
            // An Enter already sent to the PTY belongs to the command after
            // this initial prompt. Do not briefly return ownership to shell
            // editing while its CommandStart event is still in flight.
            output.set_foreground(queued_enter).map_err(output_error)?;
            output.arm_prompt_gate(boundary_id).map_err(output_error)?;
        }
        ControlMessage::Event(ShellEvent::Buffer {
            redisplay_id,
            cursor,
            text,
        }) => {
            // Redisplay frames can lag behind Enter on the separate control
            // FIFO. Once input belongs to a command, a late shell buffer must
            // not update the mirror or start filesystem/help providers.
            if !state.editing() {
                return Ok(());
            }
            if state.buffer.set_exact(text, cursor)? {
                output
                    .arm_render_gate(RenderGateRequest {
                        boundary_id: redisplay_id,
                        buffer_revision: state.buffer.revision,
                        deadline: Instant::now() + TERMINAL_QUERY_TIMEOUT,
                    })
                    .map_err(output_error)?;
                state.schedule_query(worker)?;
                hide_overlay_if_query_suppressed(state, output)?;
            }
        }
        ControlMessage::Event(ShellEvent::CommandStart { command }) => {
            state.begin_foreground(worker);
            // A STARTX marker decodes to an empty command: the real text
            // exceeded the control-frame budget. Leave pending_command empty
            // so history falls back to the shell's own records instead of
            // persisting a stale mirror or an empty row.
            let title_command = (!command.is_empty()).then(|| command.clone());
            state.pending_command = (!command.is_empty()).then_some(command);
            output.hide_overlay().map_err(output_error)?;
            output.set_foreground(true).map_err(output_error)?;
            if state.sync_title
                && state.title_mode == crate::config::TitleMode::Command
                && let Some(command_text) = title_command
                && let Some(summary) =
                    super::title_summary::summarize_command(&command_text, state.shell)
            {
                state.pending_command_title = Some((
                    summary,
                    Instant::now() + super::title::COMMAND_TITLE_BUILTIN_DELAY,
                ));
            } else {
                state.pending_command_title = None;
            }
        }
        ControlMessage::Event(ShellEvent::CommandEnd {
            exit_code,
            cwd,
            command,
        }) => {
            state.cancel_ai();
            state.pending_command = None;
            state.pending_command_title = None;
            record_history(command, Some(exit_code), state, store, history, policy)?;
            state.cwd = cwd.clone();
            output.sync_cwd(cwd).map_err(output_error)?;
        }
        ControlMessage::Diagnostic(diagnostic) => {
            if let Some(log) = &state.debug_log {
                log.shell_diagnostic(diagnostic.code);
            }
            if let Some(message) = diagnostic.user_message() {
                state.status = Some(format!("{} {message}", diagnostic.code));
            }
        }
        ControlMessage::BufferUncertain => {
            worker.cancel();
            state.cancel_ai();
            state.buffer.mark_uncertain();
            state.overlay_visible = false;
            state.pending_confirm = None;
            state.selection_intent = None;
            state.pending_accept = None;
            output.hide_overlay().map_err(output_error)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_config_reload(
    watcher: &mut ConfigWatcher,
    now: Instant,
    config: &mut Arc<Config>,
    paths: &ConfigPaths,
    history: &Arc<RwLock<HistoryIndex>>,
    worker: &ProviderWorker,
    state: &mut RuntimeState,
    output: &OutputHandle,
) -> crate::Result<()> {
    match watcher.poll(now) {
        ConfigReload::Unchanged => return Ok(()),
        ConfigReload::Invalid(error) => {
            if let Some(log) = &state.debug_log {
                log.config_reload("invalid", None);
            }
            state.status = Some(format!(
                "HK-CFG-RELOAD 配置有误，已保留上次可用配置；修正后会自动重载。{error}"
            ));
            return render_current(state, output);
        }
        ConfigReload::Loaded(loaded) => {
            if let Some(log) = &state.debug_log {
                log.config_reload("loaded", None);
            }
            watcher.watch_credential_path(
                crate::config::resolve_credential_path(&loaded.ai, &paths.credentials_file)
                    .unwrap_or_else(|| paths.credentials_file.clone()),
            );
            let (live, restart_required) = merge_live_config(config, *loaded);
            let live = Arc::new(live);
            let (engine, specs, _, help) = build_engine(
                paths,
                &live,
                Arc::clone(history),
                Some(Arc::clone(&state.commands)),
            );
            worker.replace_engine(engine)?;
            state.specs = specs;
            state.help_revision = help.revision();
            state.help = help;
            state.cancel_ai();
            state.overlay_visible = false;
            state.pending_confirm = None;
            state.update_overlay_height(u16::try_from(live.ui.max_rows).unwrap_or(u16::MAX).max(1));
            configure_overlay(output, &live)?;
            output
                .configure_title(live.ui.sync_title.then(|| state.shell.name().to_owned()))
                .map_err(output_error)?;
            state.sync_title = live.ui.sync_title;
            state.title_mode = live.ui.title_mode;
            if !live.ui.sync_title || live.ui.title_mode != crate::config::TitleMode::Command {
                state.pending_command_title = None;
            }
            *config = live;
            if state.editing()
                && state.buffer.sync != SyncQuality::Uncertain
                && (!state.buffer.text.trim().is_empty() || state.history_only)
            {
                state.schedule_query(worker)?;
            }
            // A routine success must not create a status-only overlay that
            // looks like an empty recommendation list. Restart warnings are
            // actionable, so preserve them even when no rows are available.
            state.status = config_reload_status(&restart_required, !state.candidates.is_empty());
            render_current(state, output)?;
        }
    }
    Ok(())
}

pub(super) fn config_reload_status(
    restart_required: &[&str],
    has_candidates: bool,
) -> Option<String> {
    if !restart_required.is_empty() {
        return Some(format!(
            "HK-CFG-RESTART {} 设置已保存；重新打开 Hokan 后生效。",
            restart_required.join(", ")
        ));
    }
    has_candidates.then(|| "HK-CFG-RELOAD 补全与界面配置已更新。".into())
}

pub(super) fn merge_live_config(
    current: &Config,
    mut loaded: Config,
) -> (Config, Vec<&'static str>) {
    let mut restart_required = Vec::new();
    if loaded.core != current.core {
        loaded.core = current.core.clone();
        restart_required.push("core");
    }
    if loaded.history != current.history {
        loaded.history = current.history.clone();
        restart_required.push("history");
    }
    if loaded.logging != current.logging {
        loaded.logging = current.logging.clone();
        restart_required.push("logging");
    }
    (loaded, restart_required)
}

pub(super) fn configure_overlay(output: &OutputHandle, config: &Config) -> crate::Result<()> {
    let color = match config.ui.color.as_str() {
        "always" => true,
        "never" => false,
        _ => std::env::var_os("NO_COLOR").is_none(),
    };
    output
        .configure_overlay(
            u16::try_from(config.ui.max_rows).unwrap_or(u16::MAX),
            u16::try_from(config.ui.max_width).unwrap_or(u16::MAX),
            color,
            config.ui.nerd_fonts,
        )
        .map_err(output_error)
}
