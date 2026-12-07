use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

use super::{
    super::buffer::EditableBuffer,
    cursor_probe::{CursorProbeBackend, PendingTerminalCursor, PendingTmuxCursor},
    worker::ProviderWorker,
};
use crate::{
    completion::{
        BufferSnapshot, Candidate, CompletionContext, CompletionMode, EditEpoch, SyncQuality,
    },
    diagnostics::DebugLog,
    history::{HistoryCursor, HistoryEventV1, HistoryIndex},
    platform::CommandPathCache,
    providers::CommandHelpCache,
    shell::ShellKind,
    specs::SpecRegistry,
    terminal::{
        BufferRevision, FrameRequest, FrameRevision, FrameTicket, LatestFrameScheduler, QueryId,
        TerminalSize,
    },
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum InputOwner {
    Starting,
    Editing,
    Foreground,
}

pub(super) struct RuntimeState {
    pub(super) shell: ShellKind,
    pub(super) terminal_size: TerminalSize,
    pub(super) cwd: PathBuf,
    pub(super) buffer: EditableBuffer,
    pub(super) query_id: QueryId,
    pub(super) context: Option<Arc<CompletionContext>>,
    /// Context that produced `candidates`. A background refresh can advance
    /// `context` while the previous list remains visible, so activation must
    /// validate against the list's own snapshot rather than the newest query.
    pub(super) candidates_context: Option<Arc<CompletionContext>>,
    pub(super) candidates: Vec<Candidate>,
    pub(super) selected: Option<crate::completion::CandidateId>,
    pub(super) selection_intent: Option<SelectionIntent>,
    /// One-shot Tab fill deferred until candidates for the latest
    /// authoritative shell buffer arrive. Every subsequent input event clears
    /// it; shell buffer events for bytes typed before Tab do not.
    pub(super) pending_accept: Option<EditEpoch>,
    pub(super) history_only: bool,
    pub(super) history_navigation: bool,
    pub(super) provider_pending: bool,
    /// Give partial rows one frame to accumulate before replacing a visible
    /// list. First appearance, final results and navigation bypass the delay.
    pub(super) provider_batch_deadline: Option<Instant>,
    pub(super) overlay_visible: bool,
    /// Explicit dismissal lasts until the buffer changes or the user reopens
    /// the list, including across background help/config refreshes.
    pub(super) dismissed_revision: Option<BufferRevision>,
    /// Set when `render_current` had rows to show but the terminal was not
    /// ready (render gate, anchor, or geometry) — the main loop retries the
    /// repaint on every tick until it lands or the query moves on.
    pub(super) repaint_pending: bool,
    /// A queued output frame is not necessarily committed: child output can
    /// invalidate its ticket before the actor gets to it.
    pub(super) in_flight_frame: Option<FrameTicket>,
    pub(super) frame_revision: FrameRevision,
    pub(super) input_owner: InputOwner,
    edit_epoch: EditEpoch,
    /// Enter was forwarded before the shell's first PROMPT control event.
    pub(super) queued_startup_enter: bool,
    pub(super) pending_mirror_revision: Option<BufferRevision>,
    pub(super) status: Option<String>,
    pub(super) escape_deadline: Option<Instant>,
    pub(super) need_cpr: bool,
    pub(super) cursor_probe_backend: CursorProbeBackend,
    pub(super) cursor_probe_generation: u64,
    pub(super) pending_terminal_cursor: Option<PendingTerminalCursor>,
    pub(super) pending_tmux_cursor: Option<PendingTmuxCursor>,
    pub(super) tmux_cursor_retry_at: Option<Instant>,
    pub(super) pending_command: Option<String>,
    /// Last command recorded as executed in this session; feeds the
    /// transition bigram signal on the next completion query.
    pub(super) previous_command: Option<String>,
    pub(super) workspace_probe: crate::project::WorkspaceProbe,
    pub(super) commands: Arc<CommandPathCache>,
    pub(super) specs: Arc<SpecRegistry>,
    pub(super) help: Arc<CommandHelpCache>,
    pub(super) help_revision: u64,
    pub(super) pending_confirm: Option<PendingConfirm>,
    pub(super) ai_query: Option<ActiveAiRequest>,
    /// Bumped for every AI request so a late result from a superseded request
    /// (which can share the query id) never matches the active one.
    pub(super) ai_generation: u64,
    /// True from `start_ai_request` until the next `schedule_query`: while the
    /// AI wait screen or its results own the overlay, provider batches for the
    /// same query must not replace them.
    pub(super) ai_owns_candidates: bool,
    pub(super) suspended: bool,
    pub(super) pending_reanchor: bool,
    pub(super) history_cursor: HistoryCursor,
    pub(super) native_history: HistoryIndex,
    pub(super) pending_history: VecDeque<HistoryEventV1>,
    pub(super) local_history_ids: HashSet<String>,
    pub(super) history_retry_at: Instant,
    pub(super) history_sync_at: Option<Instant>,
    pub(super) history_session_id: String,
    pub(super) history_sequence: u64,
    pub(super) history_compaction: Arc<AtomicBool>,
    pub(super) ignore_leading_space_history: bool,
    pub(super) page_size: usize,
    pub(super) max_overlay_height: u16,
    pub(super) sync_title: bool,
    pub(super) title_mode: crate::config::TitleMode,
    pub(super) pending_command_title: Option<(String, Instant)>,
    pub(super) credentials_file: PathBuf,
    pub(super) scheduler: LatestFrameScheduler<FrameRequest>,
    pub(super) theme_revision: u64,
    pub(super) debug_log: Option<DebugLog>,
}

impl RuntimeState {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        shell: ShellKind,
        terminal_size: TerminalSize,
        cwd: PathBuf,
        exact: bool,
        history_cursor: HistoryCursor,
        max_overlay_height: u16,
        credentials_file: PathBuf,
        history_session_id: String,
        debug_log: Option<DebugLog>,
        commands: Arc<CommandPathCache>,
        specs: Arc<SpecRegistry>,
        help: Arc<CommandHelpCache>,
    ) -> Self {
        let help_revision = help.revision();
        Self {
            shell,
            terminal_size,
            cwd,
            buffer: EditableBuffer::new(if exact {
                SyncQuality::Exact
            } else {
                SyncQuality::Mirrored
            }),
            query_id: QueryId::ZERO,
            context: None,
            candidates_context: None,
            candidates: Vec::new(),
            selected: None,
            selection_intent: None,
            pending_accept: None,
            history_only: false,
            history_navigation: false,
            provider_pending: false,
            provider_batch_deadline: None,
            overlay_visible: false,
            dismissed_revision: None,
            repaint_pending: false,
            in_flight_frame: None,
            frame_revision: FrameRevision::ZERO,
            input_owner: InputOwner::Starting,
            edit_epoch: EditEpoch::default(),
            queued_startup_enter: false,
            pending_mirror_revision: None,
            status: None,
            escape_deadline: None,
            need_cpr: false,
            cursor_probe_backend: CursorProbeBackend::TerminalPrivate,
            cursor_probe_generation: 0,
            pending_terminal_cursor: None,
            pending_tmux_cursor: None,
            tmux_cursor_retry_at: None,
            pending_command: None,
            previous_command: None,
            workspace_probe: crate::project::WorkspaceProbe::default(),
            commands,
            specs,
            help,
            help_revision,
            pending_confirm: None,
            ai_query: None,
            ai_generation: 0,
            ai_owns_candidates: false,
            suspended: false,
            pending_reanchor: false,
            history_cursor,
            native_history: HistoryIndex::default(),
            pending_history: VecDeque::new(),
            local_history_ids: HashSet::new(),
            history_retry_at: Instant::now(),
            history_sync_at: None,
            history_session_id,
            history_sequence: 0,
            history_compaction: Arc::new(AtomicBool::new(false)),
            ignore_leading_space_history: false,
            page_size: visible_page_size(max_overlay_height, terminal_size),
            max_overlay_height,
            sync_title: true,
            title_mode: crate::config::TitleMode::Command,
            pending_command_title: None,
            credentials_file,
            scheduler: LatestFrameScheduler::new(60),
            theme_revision: 1,
            debug_log,
        }
    }

    pub(super) fn editing(&self) -> bool {
        self.input_owner == InputOwner::Editing
    }
    pub(super) fn foreground_process(&self) -> bool {
        self.input_owner == InputOwner::Foreground
    }
    pub(super) fn editing_epoch(&self) -> Option<EditEpoch> {
        self.editing().then_some(self.edit_epoch)
    }
    pub(super) fn take_pending_accept(&mut self) -> bool {
        self.pending_accept
            .take()
            .is_some_and(|epoch| self.editing_epoch() == Some(epoch))
    }

    pub(super) fn owns_context(&self, context: &CompletionContext) -> bool {
        self.editing_epoch() == Some(context.edit_epoch)
    }
    pub(super) fn begin_prompt(
        &mut self,
        worker: &ProviderWorker,
        queued_enter: bool,
    ) -> crate::Result<()> {
        worker.cancel();
        self.clear_completion();
        self.edit_epoch = self
            .edit_epoch
            .checked_next()
            .ok_or_else(|| crate::Error::Runtime("editing epoch exhausted".into()))?;
        self.input_owner = if queued_enter {
            InputOwner::Foreground
        } else {
            InputOwner::Editing
        };
        Ok(())
    }

    pub(super) fn update_terminal_size(&mut self, size: TerminalSize) {
        self.terminal_size = size;
        self.page_size = visible_page_size(self.max_overlay_height, size);
    }

    pub(super) fn update_overlay_height(&mut self, max_overlay_height: u16) {
        self.max_overlay_height = max_overlay_height.max(1);
        self.page_size = visible_page_size(self.max_overlay_height, self.terminal_size);
        self.theme_revision = self.theme_revision.saturating_add(1);
    }

    pub(super) fn snapshot(&self) -> crate::Result<BufferSnapshot> {
        BufferSnapshot::new(
            Arc::<str>::from(self.buffer.text.as_str()),
            self.buffer.cursor,
            self.buffer.revision,
            self.buffer.sync,
        )
    }

    pub(super) fn schedule_query(&mut self, worker: &ProviderWorker) -> crate::Result<()> {
        self.cancel_ai();
        self.ai_owns_candidates = false;
        self.repaint_pending = false;
        self.in_flight_frame = None;
        self.provider_batch_deadline = None;
        self.scheduler.discard_pending();
        self.status = None;
        self.pending_confirm = None;
        if !self.editing()
            || self.dismissed_revision == Some(self.buffer.revision)
            || self.buffer.sync == SyncQuality::Uncertain
            || (self.buffer.text.trim().is_empty() && !self.history_only)
        {
            worker.cancel();
            self.context = None;
            self.candidates_context = None;
            self.candidates.clear();
            self.selected = None;
            self.pending_accept = None;
            self.overlay_visible = false;
            self.provider_pending = false;
            return Ok(());
        }
        // The previous candidates stay visible and routable while the new
        // query is in flight: queued buffer events arrive in bursts, and
        // clearing here would flap the overlay closed mid-burst — leaking
        // navigation keys to the shell and wiping selections made against
        // the still-visible list. Their producer context remains attached to
        // the list, so activation succeeds only while the buffer snapshot is
        // still identical; the next provider result replaces both together.
        self.query_id = self
            .query_id
            .checked_next()
            .ok_or_else(|| crate::Error::Runtime("query id exhausted".into()))?;
        let context = Arc::new(
            CompletionContext::new(
                self.query_id,
                self.shell,
                self.cwd.clone(),
                self.snapshot()?,
            )?
            .with_edit_epoch(self.edit_epoch)
            .with_mode(if self.history_navigation {
                CompletionMode::HistoryNavigation
            } else if self.history_only {
                CompletionMode::HistoryOnly
            } else {
                CompletionMode::Normal
            })
            .with_previous_command(self.previous_command.clone())
            .with_workspace(self.workspace_probe.markers(&self.cwd)),
        );
        if !self.history_only {
            prefetch_command_help(&context, &self.commands, &self.specs, &self.help);
        }
        self.context = Some(Arc::clone(&context));
        self.provider_pending = true;
        worker.schedule(context)
    }

    pub(super) fn dismiss_overlay(&mut self) {
        self.dismissed_revision = Some(self.buffer.revision);
        self.clear_completion();
    }

    pub(super) fn begin_foreground(&mut self, worker: &ProviderWorker) {
        worker.cancel();
        self.clear_completion();
        self.input_owner = InputOwner::Foreground;
        self.history_only = false;
        self.history_navigation = false;
    }

    fn clear_completion(&mut self) {
        self.cancel_ai();
        self.context = None;
        self.candidates_context = None;
        self.candidates.clear();
        self.selected = None;
        self.selection_intent = None;
        self.pending_accept = None;
        self.pending_confirm = None;
        self.provider_pending = false;
        self.provider_batch_deadline = None;
        self.overlay_visible = false;
        self.repaint_pending = false;
        self.in_flight_frame = None;
        self.status = None;
        self.scheduler.discard_pending();
    }

    pub(super) fn refresh_help_results(&mut self, worker: &ProviderWorker) -> crate::Result<()> {
        let revision = self.help.revision();
        if revision == self.help_revision {
            return Ok(());
        }
        self.help_revision = revision;
        // A help fetch can finish long after the buffer that requested it.
        // Never let that background completion steal the overlay from an AI
        // request/result or a dangerous-command confirmation; the next real
        // buffer edit will query the warmed cache normally.
        if self.pending_confirm.is_some() || self.ai_query.is_some() || self.ai_owns_candidates {
            return Ok(());
        }
        if self.editing()
            && self.buffer.sync != SyncQuality::Uncertain
            && (!self.buffer.text.trim().is_empty() || self.history_only)
        {
            self.schedule_query(worker)?;
        }
        Ok(())
    }

    pub(super) fn cancel_ai(&mut self) {
        if let Some(request) = self.ai_query.take() {
            request.cancel.cancel();
            if let Some(log) = &self.debug_log {
                log.ai_event("cancelled");
            }
        }
    }

    pub(super) fn ai_query_id(&self) -> Option<QueryId> {
        self.ai_query.as_ref().map(|request| request.query_id)
    }

    pub(super) fn next_history_event_id(&mut self) -> crate::Result<String> {
        self.history_sequence = self
            .history_sequence
            .checked_add(1)
            .ok_or_else(|| crate::Error::History("session history sequence exhausted".into()))?;
        Ok(format!(
            "{}:{:016x}",
            self.history_session_id, self.history_sequence
        ))
    }
}

pub(super) struct ActiveAiRequest {
    pub(super) edit_epoch: EditEpoch,
    pub(super) query_id: QueryId,
    pub(super) generation: u64,
    pub(super) cancel: CancellationToken,
}

/// A dangerous candidate execution awaiting explicit confirmation: the full
/// final command text plus the effective risk that triggered the prompt.
pub(super) struct PendingConfirm {
    pub(super) edit_epoch: EditEpoch,
    pub(super) text: String,
    pub(super) risk: crate::terminal::RiskLevel,
    pub(super) reasons: Vec<String>,
}

/// Number of candidate rows visible per page: the overlay box height minus
/// its two border rows (pagination lives in the top border, status/hints in
/// the bottom border, so no item row is reserved).
pub(super) fn visible_page_size(max_overlay_height: u16, terminal_size: TerminalSize) -> usize {
    let height = max_overlay_height
        .min(terminal_size.rows.saturating_sub(1))
        .max(1);
    usize::from(height.saturating_sub(2).max(1))
}

pub(super) fn prefetch_command_help(
    context: &CompletionContext,
    commands: &CommandPathCache,
    specs: &SpecRegistry,
    help: &Arc<CommandHelpCache>,
) {
    let Some(command) = context.command() else {
        return;
    };
    if !(crate::providers::command_position_open(context)
        || crate::providers::explicit_executable_path_position(context))
        || specs.get(command).is_some()
        || !crate::providers::effective_command_accepts_external(context)
    {
        return;
    }
    let Some(executable) = crate::providers::resolved_executable_path(context, commands) else {
        return;
    };
    help.request(command, Some(executable));
}

/// A navigation the user made against the overlay, kept across query changes.
///
/// Buffer events queued behind user input each create a new query whose
/// candidates carry fresh ids, so the old id-based carry-over cannot survive
/// the catch-up: without this, an Up/Down press that landed while the app was
/// catching up would be silently lost. The intent is re-applied to fresh
/// provider results by content identity first (the same command keeps its
/// selection), falling back to the navigation delta against the fresh list
/// (Down from nothing selects the first row again). Any further real keypress
/// clears it, so typing after selecting keeps the existing "selection
/// cleared" behavior.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SelectionIntent {
    /// Ordinary lists store a navigation delta; history stores an offset
    /// encoded as -1 for newest, -2 for the next older row, and so on.
    pub(super) delta: isize,
    pub(super) key: Option<SelectionKey>,
}

/// Content identity of a candidate row: two queries for different buffer
/// revisions agree on it while per-query candidate ids never match.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SelectionKey {
    ResultingBuffer(String),
    Action {
        source: crate::completion::CandidateSource,
        primary: String,
    },
}

impl SelectionKey {
    fn of(candidate: &Candidate, buffer: &str) -> Option<Self> {
        match &candidate.edit {
            Some(edit) => crate::parser::apply_edit(buffer, edit.range.clone(), &edit.replacement)
                .ok()
                .map(Self::ResultingBuffer),
            None => Some(Self::Action {
                source: candidate.source,
                primary: candidate.display.primary.clone(),
            }),
        }
    }

    pub(super) fn matches(&self, candidate: &Candidate, buffer: &str) -> bool {
        match (self, &candidate.edit) {
            (Self::ResultingBuffer(resulting), Some(edit)) => {
                let (Some(before), Some(after)) =
                    (buffer.get(..edit.range.start), buffer.get(edit.range.end..))
                else {
                    return false;
                };
                edit.range.start <= edit.range.end
                    && before
                        .bytes()
                        .chain(edit.replacement.bytes())
                        .chain(after.bytes())
                        .eq(resulting.bytes())
            }
            (Self::Action { source, primary }, None) => {
                *source == candidate.source && *primary == candidate.display.primary
            }
            _ => false,
        }
    }
}

pub(super) fn selected_candidate(state: &RuntimeState) -> Option<&Candidate> {
    let id = state.selected?;
    state.candidates.iter().find(|candidate| candidate.id == id)
}

pub(super) fn move_selection(state: &mut RuntimeState, delta: isize) {
    if state.candidates.is_empty() {
        state.selected = None;
        return;
    }
    let length = state.candidates.len() as isize;
    let next = match state.selected.and_then(|id| {
        state
            .candidates
            .iter()
            .position(|candidate| candidate.id == id)
    }) {
        Some(current) if state.history_navigation => {
            // Candidates are newest first. Up recalls an older command;
            // Down returns toward the newest. Both wrap at the list edges.
            (current as isize - delta).rem_euclid(length) as usize
        }
        Some(current) => (current as isize + delta).rem_euclid(length) as usize,
        None if state.history_navigation => {
            history_landing_row(state.candidates.len(), delta.min(-1))
        }
        // Ordinary completion has no implicit selection: Down lands on the
        // first row and Up on the last.
        None => landing_row(state.candidates.len(), state.page_size, delta),
    };
    state.selected = Some(state.candidates[next].id);
    state.selection_intent = Some(SelectionIntent {
        delta: if state.history_navigation {
            -(next as isize) - 1
        } else {
            delta
        },
        // Dedupe can retain a different source and edit range in a later
        // batch. Identify the command produced by the edit, as ranking does.
        key: SelectionKey::of(
            &state.candidates[next],
            state
                .candidates_context
                .as_ref()
                .map_or(state.buffer.text.as_str(), |context| {
                    context.buffer.text.as_ref()
                }),
        ),
    });
}

/// Preserve an arrow press while a hidden overlay is waiting for its first
/// provider batch. History keeps repeated presses as an offset from the newest
/// row; ordinary completion uses its no-selection landing rule.
pub(super) fn defer_selection(state: &mut RuntimeState, delta: isize) {
    state.selected = None;
    let delta = if state.history_navigation {
        // -1 denotes the newest row; subtracting steps moves toward older
        // rows. Keep the unbounded offset until the result supplies the list
        // length, so key repeats can wrap in either direction even here.
        state
            .selection_intent
            .as_ref()
            .map_or(delta.min(-1), |intent| intent.delta.saturating_add(delta))
    } else {
        delta
    };
    state.selection_intent = Some(SelectionIntent { delta, key: None });
}

/// Decode the pending history offset once its list length is known. Offsets
/// at or above zero represent Down presses that wrapped beyond the newest row.
pub(super) fn history_landing_row(candidate_count: usize, delta: isize) -> usize {
    delta
        .saturating_neg()
        .saturating_sub(1)
        .rem_euclid(candidate_count.max(1) as isize) as usize
}

/// Where a navigation lands when nothing is selected yet: Down on the first
/// row, Up on the last, page-down on the first row, page-up at the start of
/// the last page.
pub(super) fn landing_row(candidate_count: usize, page_size: usize, delta: isize) -> usize {
    if delta == 1 {
        0
    } else if delta == -1 {
        candidate_count - 1
    } else if delta < -1 {
        (candidate_count - 1) / page_size * page_size
    } else {
        0
    }
}
