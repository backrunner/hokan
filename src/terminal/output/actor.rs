use std::{collections::VecDeque, io::Write, sync::Arc, time::Instant};

use super::super::{
    AnchorConfidence, BoundaryId, BufferRevision, ChildOutputBatch, DrainState, FrameRevision,
    FrameTicket, OverlayCompositor, OverlaySurfaceRenderer, RenderBoundaryDecoder,
    RenderBoundaryEvent, RenderReadiness, SafeBoundaryScanner, ScreenEpoch, ScreenRevision,
    SessionToken, SurfaceTheme, SyncOutputCapability, TerminalGuard, TerminalModel, TerminalSize,
};
use super::{
    ActorCommand, ControlCommand, FrameRequest, MailboxCloseGuard, OutputActorExit, OutputError,
    OutputHandle, OutputMailbox, OutputReport, OutputState,
    gate::{ObservedBoundary, RECENT_BOUNDARY_LIMIT, RedisplayConvergence},
};
use crate::diagnostics::DebugLog;

pub struct OutputActor<W: Write> {
    pub(super) title: super::title::TitleSync,
    pub(super) cwd: super::title::CwdSync,
    pub(super) mailbox: Arc<OutputMailbox>,
    pub(super) guard: TerminalGuard<W>,
    pub(super) decoder: RenderBoundaryDecoder,
    pub(super) scanner: SafeBoundaryScanner,
    pub(super) model: TerminalModel,
    pub(super) compositor: OverlayCompositor,
    pub(super) renderer: OverlaySurfaceRenderer,
    pub(super) surface_theme: SurfaceTheme,
    pub(super) nerd_fonts: bool,
    pub(super) max_overlay_height: u16,
    pub(super) max_overlay_width: u16,
    pub(super) capability: SyncOutputCapability,
    pub(super) readiness: RenderReadiness,
    pub(super) buffer_revision: BufferRevision,
    pub(super) newest_frame_revision: FrameRevision,
    pub(super) latest_frame: Option<FrameRequest>,
    pub(super) last_committed_ticket: Option<FrameTicket>,
    pub(super) recent_boundaries: VecDeque<ObservedBoundary>,
    pub(super) pending_redisplays: VecDeque<(BoundaryId, u64, ScreenEpoch, ScreenRevision)>,
    pub(super) recent_convergences: VecDeque<RedisplayConvergence>,
    pub(super) expected_prompt: Option<BoundaryId>,
    /// Prompt control messages travel over a separate FIFO from PTY output.
    /// Defer mode/alternate-screen recovery until the authenticated marker
    /// itself has crossed the output actor when the two streams race.
    pub(super) pending_prompt_recovery: Option<BoundaryId>,
    pub(super) cursor_probe_ready: bool,
    pub(super) cursor_probe_revision: Option<BufferRevision>,
    pub(super) foreground: bool,
    /// A hide that arrived while the byte stream was unsafe to touch. Holds
    /// the compositor's paint serial at rejection time so a newer committed
    /// frame supersedes it instead of being erased by the retry.
    pub(super) pending_hide: Option<u64>,
    pub(super) pending_probes: VecDeque<Vec<u8>>,
    pub(super) size: TerminalSize,
    pub(super) report: OutputReport,
    pub(super) debug_log: Option<DebugLog>,
    /// Most recent pump read cycle seen from the child; lets hokan's own
    /// commits re-attempt deferred redisplay drains.
    pub(super) last_read_cycle: u64,
}

impl<W: Write> OutputActor<W> {
    #[must_use]
    pub fn new(writer: W, token: SessionToken, size: TerminalSize, overlay_height: u16) -> Self {
        Self::with_guard(TerminalGuard::new(writer), token, size, overlay_height)
    }

    pub(super) fn with_guard(
        guard: TerminalGuard<W>,
        token: SessionToken,
        size: TerminalSize,
        overlay_height: u16,
    ) -> Self {
        let surface_theme = SurfaceTheme::default();
        let current_height = overlay_height.min(size.rows.saturating_sub(1)).max(1);
        Self {
            title: super::title::TitleSync::default(),
            cwd: super::title::CwdSync::default(),
            mailbox: Arc::new(OutputMailbox::default()),
            guard,
            decoder: RenderBoundaryDecoder::new(token),
            scanner: SafeBoundaryScanner::default(),
            model: TerminalModel::new(size),
            compositor: OverlayCompositor::default(),
            renderer: OverlaySurfaceRenderer::new(current_height, surface_theme, true),
            surface_theme,
            nerd_fonts: true,
            max_overlay_height: overlay_height.max(1),
            max_overlay_width: u16::MAX,
            capability: SyncOutputCapability::UnsupportedFallback,
            readiness: RenderReadiness::Unknown,
            buffer_revision: BufferRevision::ZERO,
            newest_frame_revision: FrameRevision::ZERO,
            latest_frame: None,
            last_committed_ticket: None,
            recent_boundaries: VecDeque::with_capacity(RECENT_BOUNDARY_LIMIT),
            pending_redisplays: VecDeque::with_capacity(RECENT_BOUNDARY_LIMIT),
            recent_convergences: VecDeque::with_capacity(RECENT_BOUNDARY_LIMIT),
            expected_prompt: None,
            pending_prompt_recovery: None,
            cursor_probe_ready: false,
            cursor_probe_revision: None,
            foreground: false,
            pending_hide: None,
            pending_probes: VecDeque::new(),
            size,
            report: OutputReport::default(),
            debug_log: None,
            last_read_cycle: 0,
        }
    }

    #[must_use]
    pub fn handle(&self) -> OutputHandle {
        OutputHandle {
            mailbox: Arc::clone(&self.mailbox),
        }
    }

    pub fn run(self) -> Result<OutputActorExit<W>, OutputError> {
        let _close_mailbox = MailboxCloseGuard(Arc::clone(&self.mailbox));
        self.run_inner()
    }

    fn run_inner(mut self) -> Result<OutputActorExit<W>, OutputError> {
        loop {
            let deadline = match self.readiness {
                RenderReadiness::AwaitingRedisplay { deadline, .. } => Some(deadline),
                _ => None,
            };
            let command = self.mailbox.take(deadline)?;
            let mut barrier = None;
            match command {
                ActorCommand::Tick => {}
                ActorCommand::RestoreAndExit => {
                    // Erase a painted footprint before the decoder tail can
                    // scroll it away and before `finish` restores the
                    // terminal: an orphaned box cannot be addressed after
                    // the writer is returned.
                    let _ = self.force_erase_footprint();
                    self.flush_decoder_tail()?;
                    self.title.prompt();
                    self.flush_title()?;
                    let writer = self.guard.finish()?;
                    return Ok(OutputActorExit {
                        writer,
                        report: self.report,
                    });
                }
                ActorCommand::Suspend(sender) => {
                    let result = self.suspend_terminal();
                    let _ = sender.send(result);
                }
                ActorCommand::Resume(size, sender) => {
                    let result = self.resume_terminal(size);
                    let _ = sender.send(result);
                }
                ActorCommand::Child(batch) => self.handle_child(batch)?,
                ActorCommand::Hide => self.hide_overlay()?,
                ActorCommand::Control(control) => self.handle_control(control)?,
                ActorCommand::Frame(frame) => self.accept_frame(frame),
                ActorCommand::Barrier(sender) => barrier = Some(sender),
            }
            self.retry_pending_hide()?;
            self.flush_title()?;
            self.flush_probes()?;
            self.try_commit_latest(Instant::now())?;
            if let Some(sender) = barrier {
                let _ = sender.send(());
            }
        }
    }

    fn accept_frame(&mut self, frame: FrameRequest) {
        if frame.ticket.frame_revision <= self.newest_frame_revision {
            self.report.rejected_frames = self.report.rejected_frames.saturating_add(1);
            return;
        }
        self.newest_frame_revision = frame.ticket.frame_revision;
        self.latest_frame = Some(frame);
    }

    pub(super) fn handle_control(&mut self, control: ControlCommand) -> Result<(), OutputError> {
        match control {
            ControlCommand::ConfigureTitle {
                shell,
                sync_process_comm,
            } => self.title.configure(shell, sync_process_comm),
            ControlCommand::CommandTitle(title) => {
                if self.foreground {
                    self.title.command_title(title);
                }
            }
            ControlCommand::ForegroundTitle { generation, title } => {
                if self.foreground {
                    self.title.foreground_title(generation, title);
                }
            }
            ControlCommand::ConfigureCwd(config) => self.cwd.configure(config),
            ControlCommand::SyncCwd(cwd) => self.cwd.update(cwd),
            ControlCommand::ArmPromptGate(boundary_id) => self.arm_prompt_gate(boundary_id)?,
            ControlCommand::ArmRenderGate(request) => self.arm_gate(request),
            ControlCommand::ConfirmCursor(position) => {
                self.confirm_cursor(position)?;
            }
            ControlCommand::ConfirmCursorIfCurrent {
                position,
                screen_revision,
                screen_epoch,
                sender,
            } => {
                let current = self.model.screen_revision() == screen_revision
                    && self.model.screen_epoch() == screen_epoch
                    && !self.foreground
                    && !self.model.alternate_screen()
                    && self.scanner.is_safe();
                let confirmed = current && self.confirm_cursor(position)?;
                let _ = sender.send(confirmed);
            }
            ControlCommand::SetSyncCapability(capability) => self.capability = capability,
            ControlCommand::SetBracketedPaste(enabled) => {
                self.guard.set_bracketed_paste(enabled)?;
            }
            ControlCommand::Probe(bytes) => {
                self.pending_probes.push_back(bytes);
                self.flush_probes()?;
            }
            ControlCommand::Resize(size) => {
                self.model.resize(size)?;
                self.size = size;
                let height = self
                    .max_overlay_height
                    .min(size.rows.saturating_sub(1))
                    .max(1);
                self.renderer =
                    OverlaySurfaceRenderer::new(height, self.surface_theme, self.nerd_fonts);
                if self.pending_hide.is_some() {
                    self.compositor.invalidate_diff_base();
                } else {
                    self.compositor.invalidate();
                }
                self.latest_frame = None;
                self.readiness = RenderReadiness::Unknown;
                self.cursor_probe_ready = false;
                self.cursor_probe_revision = None;
            }
            ControlCommand::ConfigureOverlay {
                max_height,
                max_width,
                color,
                nerd_fonts,
            } => {
                self.hide_overlay()?;
                self.max_overlay_height = max_height.max(1);
                self.max_overlay_width = max_width.max(1);
                self.surface_theme = if color {
                    SurfaceTheme::default()
                } else {
                    SurfaceTheme::plain()
                };
                self.nerd_fonts = nerd_fonts;
                let height = self
                    .max_overlay_height
                    .min(self.size.rows.saturating_sub(1))
                    .max(1);
                self.renderer =
                    OverlaySurfaceRenderer::new(height, self.surface_theme, self.nerd_fonts);
                if self.pending_hide.is_some() {
                    self.compositor.invalidate_diff_base();
                } else {
                    self.compositor.invalidate();
                }
                self.latest_frame = None;
            }
            ControlCommand::SetForeground(foreground) => {
                if foreground {
                    self.mailbox
                        .colors
                        .lock()
                        .map_err(|_| OutputError::Poisoned)?
                        .begin_foreground();
                }
                if foreground && !self.foreground {
                    self.title.next_command();
                }
                self.foreground = foreground;
                if foreground {
                    self.model.begin_foreground();
                } else {
                    self.model.end_foreground();
                }
                self.decoder.set_foreground(foreground);
                if foreground {
                    self.compositor.invalidate();
                    self.latest_frame = None;
                    self.readiness = RenderReadiness::Unknown;
                    self.cursor_probe_ready = false;
                    self.cursor_probe_revision = None;
                }
            }
            ControlCommand::SetDebugLog(log) => self.debug_log = log,
            ControlCommand::UnlockMirrored(buffer_revision) => {
                self.buffer_revision = buffer_revision;
                self.readiness = if !self.foreground
                    && self.scanner.is_safe()
                    && self.model.confidence() != AnchorConfidence::Unknown
                    && !self.model.alternate_screen()
                {
                    RenderReadiness::Ready {
                        buffer_revision,
                        screen_revision: self.model.screen_revision(),
                    }
                } else {
                    RenderReadiness::Unknown
                };
            }
            ControlCommand::Snapshot(sender) => {
                let _ = sender.send(self.output_state());
            }
            ControlCommand::PrepareSurface {
                status,
                compact_rows,
                sender,
            } => {
                let geometry = self.prepare_surface_geometry(status.as_ref(), compact_rows)?;
                let _ = sender.send(geometry);
            }
            ControlCommand::InvalidateAnchor => {
                self.model.invalidate()?;
                self.compositor.invalidate();
                self.latest_frame = None;
                self.readiness = RenderReadiness::Unknown;
                self.cursor_probe_ready = false;
                self.cursor_probe_revision = None;
            }
            ControlCommand::AllowCursorProbe(revision) => {
                self.cursor_probe_ready =
                    !self.foreground && !self.model.alternate_screen() && self.scanner.is_safe();
                self.cursor_probe_revision = self.cursor_probe_ready.then_some(revision);
            }
        }
        Ok(())
    }

    fn output_state(&self) -> OutputState {
        OutputState {
            title_generation: self.title.probe_generation(),
            cursor: self.model.cursor(),
            confidence: self.model.confidence(),
            screen_revision: self.model.screen_revision(),
            screen_epoch: self.model.screen_epoch(),
            readiness: self.readiness,
            last_committed_frame: self.last_committed_ticket,
            alternate_screen: self.model.alternate_screen(),
            foreground: self.foreground,
            cursor_probe_ready: self.cursor_probe_ready,
        }
    }

    fn confirm_cursor(&mut self, position: super::super::CellPos) -> Result<bool, OutputError> {
        let confirmed = self.cursor_probe_ready && self.model.confirm_cursor(position)?;
        if !confirmed {
            self.readiness = RenderReadiness::Unknown;
        } else if let Some(buffer_revision) = self.cursor_probe_revision.take() {
            self.buffer_revision = buffer_revision;
            self.readiness = RenderReadiness::Ready {
                buffer_revision,
                screen_revision: self.model.screen_revision(),
            };
        }
        self.cursor_probe_ready = false;
        Ok(confirmed)
    }

    pub(super) fn handle_child(&mut self, batch: ChildOutputBatch) -> Result<(), OutputError> {
        self.last_read_cycle = batch.read_cycle;
        let overlay_before = self
            .compositor
            .current_key()
            .map(|key| self.model.snapshot_region(key.rect));
        let decoded = self.decoder.feed(&batch.bytes);
        let mut start = 0;
        let mut written_bytes = 0usize;
        for boundary in &decoded.boundaries {
            let segment = &decoded.passthrough[start..boundary.passthrough_offset];
            self.erase_before_risky_child(segment)?;
            self.process_child_segment(segment)?;
            self.guard.write_child(segment)?;
            written_bytes = written_bytes.saturating_add(segment.len());
            start = boundary.passthrough_offset;
            if matches!(boundary.event, RenderBoundaryEvent::PromptRendered { .. }) {
                self.mailbox
                    .colors
                    .lock()
                    .map_err(|_| OutputError::Poisoned)?
                    .prompt(Instant::now());
            }
            self.observe_boundary(
                boundary.event,
                batch.read_cycle,
                batch.drain == DrainState::DrainedToEagain,
            );
            if matches!(
                boundary.event,
                RenderBoundaryEvent::PromptRendered { boundary_id }
                    if self
                        .pending_prompt_recovery
                        .is_some_and(|pending| boundary_id >= pending)
            ) {
                self.recover_prompt_terminal_state()?;
            }
        }
        let tail = &decoded.passthrough[start..];
        self.erase_before_risky_child(tail)?;
        self.process_child_segment(tail)?;
        self.guard.write_child(tail)?;
        written_bytes = written_bytes.saturating_add(tail.len());
        if batch.drain == DrainState::DrainedToEagain {
            self.observe_drain(batch.read_cycle);
        }

        if overlay_before
            .as_ref()
            .is_some_and(|snapshot| self.model.region_changed(snapshot))
        {
            self.compositor.invalidate_diff_base();
        }

        self.report.child_batches = self.report.child_batches.saturating_add(1);
        self.report.child_bytes = self.report.child_bytes.saturating_add(written_bytes as u64);
        self.guard
            .observe_external_ownership(self.model.sync_ownership());
        Ok(())
    }

    fn flush_probes(&mut self) -> Result<(), OutputError> {
        if !self.scanner.is_safe() || self.decoder.has_pending_bytes() {
            return Ok(());
        }
        while let Some(bytes) = self.pending_probes.pop_front() {
            self.guard.write_control(&bytes)?;
        }
        Ok(())
    }

    fn flush_decoder_tail(&mut self) -> Result<(), OutputError> {
        let tail = self.decoder.finish();
        if tail.is_empty() {
            return Ok(());
        }
        self.scanner.feed(&tail);
        self.guard.write_child(&tail)?;
        self.report.child_bytes = self.report.child_bytes.saturating_add(tail.len() as u64);
        Ok(())
    }

    fn process_child_segment(&mut self, bytes: &[u8]) -> Result<(), OutputError> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.mailbox
            .colors
            .lock()
            .map_err(|_| OutputError::Poisoned)?
            .observe_output(bytes, Instant::now());
        let scan = self.scanner.feed(bytes);
        let update = self.model.process(bytes)?;
        if self.model.take_title_changed() {
            self.title.child_title(self.foreground);
        }
        if self.model.take_cwd_changed() {
            self.cwd.child_cwd();
        }
        if (scan.became_desynchronized || scan.opaque_control_seen) && !update.epoch_changed {
            self.model.invalidate()?;
        }
        if update.epoch_changed
            || update.alternate_screen
            || scan.became_desynchronized
            || scan.opaque_control_seen
        {
            self.readiness = RenderReadiness::Unknown;
            self.latest_frame = None;
            self.compositor.invalidate();
            self.cursor_probe_ready = false;
            self.cursor_probe_revision = None;
        }
        Ok(())
    }
}

/// True when forwarding `segment` could scroll the screen: newline-class
/// bytes, index/reverse-index escapes, scrolling or scroll-region CSI
/// commands, or enough printable cells to wrap past the bottom-right corner.
/// Painted overlay cells must be erased before such bytes reach the
/// terminal — once they scroll into scrollback they can never be removed.
/// The scan is deliberately conservative: a false positive only costs an
/// extra erase + repaint cycle.
pub(super) fn segment_may_scroll(
    segment: &[u8],
    model: &TerminalModel,
    size: TerminalSize,
) -> bool {
    let mut printable_cells = 0_u64;
    let mut cursor_repositioned = false;
    let mut index = 0;
    while index < segment.len() {
        match segment[index] {
            b'\n' | 0x0b | 0x0c => return true,
            0x84 | 0x85 | 0x8d => return true, // C1 IND, NEL, RI
            0x1b => {
                index += 1;
                match segment.get(index) {
                    // ESC D/E/M: IND, NEL, RI. ESC c: RIS (the reset clears
                    // the box anyway; flagging it keeps ordering simple).
                    Some(b'D' | b'E' | b'M' | b'c') => return true,
                    Some(b'[') => {
                        index += 1;
                        if let Some((final_byte, has_params)) = scan_csi_final(segment, &mut index)
                        {
                            if matches!(final_byte, b'S' | b'T' | b'L' | b'M' | b'r' | b'b')
                                // Bare CSI s is SCOSC (save cursor — no
                                // scroll); with params it is DECSLRM.
                                || final_byte == b's' && has_params
                            {
                                return true;
                            }
                            if matches!(final_byte, b'H' | b'f' | b'B' | b'E' | b'd') {
                                cursor_repositioned = true;
                            }
                        }
                        continue;
                    }
                    // Opaque strings (OSC/DCS/SOS/PM/APC): skip their payload
                    // so embedded text cannot trip the newline checks. A bare
                    // ESC aborts the string — re-dispatch it as an escape.
                    Some(b']' | b'P' | b'X' | b'^' | b'_') => {
                        index += 1;
                        if skip_string(segment, &mut index) {
                            continue;
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            0x9b => {
                index += 1;
                if let Some((final_byte, has_params)) = scan_csi_final(segment, &mut index) {
                    if matches!(final_byte, b'S' | b'T' | b'L' | b'M' | b'r' | b'b')
                        || final_byte == b's' && has_params
                    {
                        return true;
                    }
                    if matches!(final_byte, b'H' | b'f' | b'B' | b'E' | b'd') {
                        cursor_repositioned = true;
                    }
                }
                continue;
            }
            0x90 | 0x98 | 0x9d..=0x9f => {
                if skip_string(segment, &mut index) {
                    continue;
                }
                continue;
            }
            0x20..=0x7e => printable_cells += 1,
            // Count 3- and 4-byte UTF-8 sequences conservatively as 2 cells so
            // wide CJK/emoji cannot wrap past the bottom corner undetected, and
            // only step past actual continuation bytes so malformed UTF-8 cannot
            // hide a following newline or escape.
            0xc0..=0xdf => {
                printable_cells += 1;
                skip_utf8_continuations(segment, &mut index, 1);
            }
            0xe0..=0xef => {
                printable_cells += 2;
                skip_utf8_continuations(segment, &mut index, 2);
            }
            0xf0..=0xf7 => {
                printable_cells += 2;
                skip_utf8_continuations(segment, &mut index, 3);
            }
            _ => {}
        }
        index += 1;
    }
    // Autowrap at the bottom-right corner scrolls on the next cell; a pending
    // wrap leaves the cursor parked at the last column, so `>=` also catches
    // the first printable byte of the following segment.
    let cursor = model.cursor();
    let last_row = size.rows.saturating_sub(1);
    let to_corner = u64::from(last_row.saturating_sub(cursor.row)) * u64::from(size.cols)
        + u64::from(size.cols.saturating_sub(cursor.col));
    printable_cells != 0 && (cursor_repositioned || printable_cells >= to_corner)
}

fn skip_utf8_continuations(segment: &[u8], index: &mut usize, max: usize) {
    for _ in 0..max {
        if segment
            .get(*index + 1)
            .is_some_and(|byte| (0x80..=0xbf).contains(byte))
        {
            *index += 1;
        } else {
            break;
        }
    }
}

/// Advance `index` past a CSI's parameter and intermediate bytes and return
/// its final byte (0x40..=0x7e) plus whether any parameter bytes were seen,
/// leaving `index` on the byte after the final. A truncated or malformed
/// sequence consumes the rest of the segment.
fn scan_csi_final(segment: &[u8], index: &mut usize) -> Option<(u8, bool)> {
    let mut has_params = false;
    while let Some(&byte) = segment.get(*index) {
        if (0x40..=0x7e).contains(&byte) {
            *index += 1;
            return Some((byte, has_params));
        }
        if !(0x20..=0x3f).contains(&byte) {
            break;
        }
        has_params |= (0x30..=0x3f).contains(&byte);
        *index += 1;
    }
    None
}

/// Advance `index` past an OSC/DCS/SOS/PM/APC payload: everything up to and
/// including a BEL or ST terminator. Returns `true` when a bare ESC aborted
/// the string — `index` then sits on the ESC so the caller can re-dispatch
/// it as a new escape sequence.
fn skip_string(segment: &[u8], index: &mut usize) -> bool {
    while let Some(&byte) = segment.get(*index) {
        match byte {
            0x07 | 0x9c => {
                *index += 1;
                return false;
            }
            0x1b => {
                if segment.get(*index + 1) == Some(&b'\\') {
                    *index += 2;
                    return false;
                }
                return true;
            }
            _ => *index += 1,
        }
    }
    false
}
