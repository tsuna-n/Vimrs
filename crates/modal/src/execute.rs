//! Action execution, transaction building, visual operators, insert/replace sessions, and dot-repeat.

use vimrs_core::grapheme::{byte_offset_to_grapheme, grapheme_to_byte_offset};
use vimrs_core::{Buffer, Cursor, Edit, Position, Range, SelectionKind, Transaction};

use crate::action::{
    Action, InsertEntry, Motion, Operator, OperatorTarget, TextObject, ViewportContext,
};
use crate::engine::{ModalEngine, ModalOutcome};
use crate::mode::{Mode, VisualKind};
use crate::motion::{
    first_non_blank_col, first_non_blank_in_str, line_graphemes, resolve_motion_internal,
    resolve_operator_motion, LastFind, OperatorSpan, STICKY_EOL,
};
use crate::register::{Register, RegisterContent, RegisterKind};
use crate::text_object::{resolve_paragraph_lines, resolve_text_object};
use crate::ModalError;

/// Atomic edit operation recorded during an Insert or Replace session for dot-repeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InsertOp {
    Char(char),
    Newline,
    Tab,
    Backspace,
    DeleteForward,
}

/// Relative shape of a visual selection, recorded so `.` can replay visual edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VisualShape {
    pub(crate) kind: VisualKind,
    pub(crate) line_delta: usize,
    pub(crate) col_delta: usize,
}

/// Command that initiated an Insert session (replayed by `.`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InsertTrigger {
    EnterInsert {
        entry: InsertEntry,
        count: usize,
        register: Register,
    },
    Change {
        target: OperatorTarget,
        count: usize,
        register: Register,
        visual_shape: Option<VisualShape>,
    },
}

/// Visual-block change metadata so text typed on the first line is replicated across the block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockChange {
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) col: usize,
}

/// Tracks the minimal byte span modified during an Insert/Replace session so `<Esc>` coalesces
/// all incremental keystroke transactions into a single undo/redo step.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UndoWindow {
    pub(crate) base_cursor: Position,
    pub(crate) orig_start_byte: usize,
    pub(crate) orig_end_byte: usize,
    pub(crate) win_start_byte: usize,
    pub(crate) win_end_byte: usize,
    pub(crate) steps_applied: usize,
}

impl UndoWindow {
    pub(crate) fn new(base_cursor: Position) -> Self {
        Self {
            base_cursor,
            orig_start_byte: 0,
            orig_end_byte: 0,
            win_start_byte: 0,
            win_end_byte: 0,
            steps_applied: 0,
        }
    }

    pub(crate) fn record_edit(
        &mut self,
        e_start_byte: usize,
        e_end_byte: usize,
        replacement_len: usize,
    ) {
        if self.steps_applied == 0 {
            self.orig_start_byte = e_start_byte;
            self.orig_end_byte = e_end_byte;
            self.win_start_byte = e_start_byte;
            self.win_end_byte = e_start_byte.saturating_add(replacement_len);
            self.steps_applied = 1;
            return;
        }
        if e_start_byte < self.win_start_byte {
            let delta = self.win_start_byte - e_start_byte;
            self.orig_start_byte = self.orig_start_byte.saturating_sub(delta);
            self.win_start_byte = e_start_byte;
        }
        if e_end_byte > self.win_end_byte {
            let delta = e_end_byte - self.win_end_byte;
            self.orig_end_byte = self.orig_end_byte.saturating_add(delta);
            self.win_end_byte = e_end_byte;
        }
        let removed = e_end_byte.saturating_sub(e_start_byte);
        self.win_end_byte = self
            .win_end_byte
            .saturating_sub(removed)
            .saturating_add(replacement_len);
        self.steps_applied += 1;
    }

    /// Coalesces all edits recorded in this window into one atomic [`Transaction`].
    pub(crate) fn coalesce(
        self,
        buffer: &mut Buffer,
        final_cursor: Position,
    ) -> Result<(), ModalError> {
        if self.steps_applied == 0 {
            return Ok(());
        }

        let buf_len = buffer.len_bytes();
        let mut win_start = self.win_start_byte.min(buf_len);
        let mut win_end = self.win_end_byte.min(buf_len).max(win_start);
        let mut orig_start = self.orig_start_byte;
        let mut orig_end = self.orig_end_byte;

        // Snap start backward to grapheme boundary if a combining mark merged across the boundary.
        let snapped_start_pos = buffer.byte_to_pos(win_start);
        let snapped_start_byte = buffer.pos_to_byte(snapped_start_pos);
        if snapped_start_byte < win_start {
            let delta = win_start - snapped_start_byte;
            win_start = snapped_start_byte;
            orig_start = orig_start.saturating_sub(delta);
        }

        // Snap end forward to grapheme boundary if a combining mark merged across the boundary.
        let mut snapped_end_pos = buffer.byte_to_pos(win_end);
        let snapped_end_byte = buffer.pos_to_byte(snapped_end_pos);
        if snapped_end_byte < win_end {
            snapped_end_pos.col_grapheme += 1;
            let next_byte = buffer.pos_to_byte(snapped_end_pos);
            let delta = next_byte.saturating_sub(win_end);
            win_end = next_byte;
            orig_end = orig_end.saturating_add(delta);
        }

        let final_text = buffer.slice_range(Range::new(snapped_start_pos, snapped_end_pos));
        let _ = (win_start, win_end);

        for _ in 0..self.steps_applied {
            let _ = buffer.undo();
        }
        buffer.discard_undone_redo_tail(self.steps_applied);

        let orig_buf_len = buffer.len_bytes();
        let orig_start_pos = buffer.byte_to_pos(orig_start.min(orig_buf_len));
        let orig_end_pos = buffer.byte_to_pos(orig_end.min(orig_buf_len));
        let orig_range = Range::new(orig_start_pos, orig_end_pos);

        if buffer.slice_range(orig_range) == final_text {
            return Ok(());
        }

        let tx = Transaction::single(
            Edit::replace(orig_range, final_text),
            self.base_cursor,
            final_cursor,
        )
        .with_description("insert session");
        let _ = buffer.apply(tx)?;
        Ok(())
    }
}

/// Active Insert-mode recording session.
#[derive(Clone, Debug)]
pub(crate) struct InsertSession {
    pub(crate) trigger: InsertTrigger,
    pub(crate) ops: Vec<InsertOp>,
    pub(crate) undo_window: UndoWindow,
    pub(crate) block_change: Option<BlockChange>,
    pub(crate) moved_cursor: bool,
}

/// Active Replace-mode (`R`) recording session.
#[derive(Clone, Debug)]
pub(crate) struct ReplaceSession {
    pub(crate) overwritten: Vec<Option<String>>,
    pub(crate) ops: Vec<InsertOp>,
    pub(crate) undo_window: UndoWindow,
}

/// Last repeatable buffer modification for dot-repeat (`.`).
#[derive(Clone, Debug)]
pub(crate) enum RepeatableChange {
    Operate {
        operator: Operator,
        target: OperatorTarget,
        count: usize,
        register: Register,
        visual_shape: Option<VisualShape>,
    },
    Insert {
        trigger: InsertTrigger,
        ops: Vec<InsertOp>,
    },
    ReplaceSession {
        ops: Vec<InsertOp>,
    },
    ReplaceChar {
        ch: char,
        count: usize,
    },
    DeleteChar {
        before: bool,
        count: usize,
        register: Register,
    },
    ToggleCaseChar {
        count: usize,
    },
    Put {
        before: bool,
        count: usize,
        register: Register,
    },
    JoinLines {
        count: usize,
    },
}

/// Main action executor called by [`ModalEngine::execute_action`].
pub(crate) fn execute_action(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    action: &Action,
    viewport: ViewportContext,
) -> Result<ModalOutcome, ModalError> {
    let tabstop = viewport.tabstop.max(1);

    match *action {
        Action::Noop => Ok(ModalOutcome::Noop),
        Action::Scroll(scroll) => Ok(ModalOutcome::Scroll(scroll)),
        Action::Window(window) => Ok(ModalOutcome::Window(window)),
        Action::CommandLine(ref ev) => Ok(ModalOutcome::CommandLine(ev.clone())),
        Action::Search(search) => Ok(ModalOutcome::Search(search)),

        Action::Move { motion, count } => {
            execute_move(engine, buffer, cursor, motion, count, viewport)
        }
        Action::Operate {
            operator,
            target,
            count,
            register,
        } => execute_operate(
            engine, buffer, cursor, operator, target, count, register, viewport, None, true,
        ),
        Action::EnterInsert {
            entry,
            count,
            register,
        } => execute_enter_insert(engine, buffer, cursor, entry, count, register, viewport),
        Action::ExitToNormal => execute_exit_to_normal(engine, buffer, cursor, tabstop),
        Action::EnterVisual(kind) => {
            engine.set_mode_keep_anchor(Mode::Visual(kind));
            if engine.visual_anchor.is_none() {
                let pos = buffer.clamp_position(cursor.pos, false);
                cursor.pos = pos;
                engine.visual_anchor = Some(pos);
            }
            Ok(ModalOutcome::Handled)
        }
        Action::SwapVisualEnds => {
            if let Some(anchor) = engine.visual_anchor {
                let old_head = buffer.clamp_position(cursor.pos, false);
                let new_head = buffer.clamp_position(anchor, false);
                cursor.pos = new_head;
                cursor.desired_col = buffer.visual_col(new_head, tabstop);
                engine.visual_anchor = Some(old_head);
                Ok(ModalOutcome::Handled)
            } else {
                Ok(ModalOutcome::Noop)
            }
        }
        Action::EnterReplace => {
            let pos = buffer.clamp_position(cursor.pos, false);
            cursor.pos = pos;
            engine.mode = Mode::Replace;
            engine.replace_session = Some(ReplaceSession {
                overwritten: Vec::new(),
                ops: Vec::new(),
                undo_window: UndoWindow::new(pos),
            });
            Ok(ModalOutcome::Handled)
        }
        Action::InsertChar(ch) => {
            execute_insert_op(engine, buffer, cursor, InsertOp::Char(ch), tabstop)
        }
        Action::InsertNewline => {
            execute_insert_op(engine, buffer, cursor, InsertOp::Newline, tabstop)
        }
        Action::InsertTab => execute_insert_op(engine, buffer, cursor, InsertOp::Tab, tabstop),
        Action::InsertBackspace => {
            execute_insert_op(engine, buffer, cursor, InsertOp::Backspace, tabstop)
        }
        Action::InsertDeleteForward => {
            execute_insert_op(engine, buffer, cursor, InsertOp::DeleteForward, tabstop)
        }
        Action::ReplaceChar {
            ch,
            count,
            advance_cursor,
        } => {
            if advance_cursor {
                execute_replace_mode_char(engine, buffer, cursor, ch, tabstop)
            } else if let Some((anchor, kind)) = engine.pending_visual.take() {
                execute_visual_replace_char(engine, buffer, cursor, anchor, kind, ch, tabstop)
            } else {
                execute_normal_replace_char(engine, buffer, cursor, ch, count, tabstop, true)
            }
        }
        Action::DeleteChar {
            before,
            count,
            register,
        } => execute_delete_char(
            engine, buffer, cursor, before, count, register, tabstop, true,
        ),
        Action::ToggleCaseChar { count } => {
            execute_toggle_case_char(engine, buffer, cursor, count, tabstop, true)
        }
        Action::Put {
            before,
            count,
            register,
        } => {
            if let Some((anchor, kind)) = engine.pending_visual.take() {
                execute_visual_put(engine, buffer, cursor, anchor, kind, register, tabstop)
            } else {
                execute_put(
                    engine, buffer, cursor, before, count, register, tabstop, true,
                )
            }
        }
        Action::JoinLines { count } => {
            if let Some((anchor, _kind)) = engine.pending_visual.take() {
                let start = anchor.unwrap_or(cursor.pos).line.min(cursor.pos.line);
                let end = anchor.unwrap_or(cursor.pos).line.max(cursor.pos.line);
                cursor.pos.line = start;
                let line_count = (end - start + 1).max(2);
                execute_join_lines(engine, buffer, cursor, line_count, tabstop, true)
            } else {
                execute_join_lines(engine, buffer, cursor, count, tabstop, true)
            }
        }
        Action::Undo { count } => execute_undo(buffer, cursor, count, tabstop),
        Action::Redo { count } => execute_redo(buffer, cursor, count, tabstop),
        Action::DotRepeat { count } => execute_dot_repeat(engine, buffer, cursor, count, viewport),
        Action::SetMark(name) => {
            let pos = buffer.clamp_position(cursor.pos, false);
            buffer.marks_mut().set(name, pos)?;
            Ok(ModalOutcome::Handled)
        }
        Action::JumpMark { name, linewise } => {
            let Some(mark_pos) = buffer.marks().get(name) else {
                return Err(ModalError::MarkNotSet(name));
            };
            let clamped = buffer.clamp_position(mark_pos, false);
            let target = if linewise {
                Position::new(clamped.line, first_non_blank_col(buffer, clamped.line))
            } else {
                clamped
            };
            cursor.pos = target;
            cursor.desired_col = buffer.visual_col(target, tabstop);
            Ok(ModalOutcome::Handled)
        }
    }
}

fn execute_move(
    engine: &mut ModalEngine,
    buffer: &Buffer,
    cursor: &mut Cursor,
    motion: Motion,
    count: usize,
    viewport: ViewportContext,
) -> Result<ModalOutcome, ModalError> {
    let tabstop = viewport.tabstop.max(1);

    // Track last inline character search for `;` and `,`.
    if let Motion::FindChar { ch, forward, till } = motion {
        engine.last_find = Some(LastFind { ch, forward, till });
    }

    // In Insert/Replace mode, arrow/Home/End keys allow reaching EOL (`allow_eol = true`).
    if matches!(engine.mode, Mode::Insert | Mode::Replace) {
        if let Some(session) = engine.insert_session.as_mut() {
            session.moved_cursor = true;
        }
        let len_lines = buffer.len_lines().max(1);
        let pos = buffer.clamp_position(cursor.pos, true);
        let line_len = buffer.line_grapheme_len(pos.line);
        let new_pos = match motion {
            Motion::Left => Position::new(pos.line, pos.col_grapheme.saturating_sub(count)),
            Motion::Right => Position::new(
                pos.line,
                pos.col_grapheme.saturating_add(count).min(line_len),
            ),
            Motion::LineStart => Position::new(pos.line, 0),
            Motion::LineEnd => Position::new(pos.line, line_len),
            Motion::Up => {
                let target_line = pos.line.saturating_sub(count);
                buffer.pos_from_visual_col(target_line, cursor.desired_col, tabstop, true)
            }
            Motion::Down => {
                let target_line = pos.line.saturating_add(count).min(len_lines - 1);
                buffer.pos_from_visual_col(target_line, cursor.desired_col, tabstop, true)
            }
            _ => pos,
        };
        cursor.pos = new_pos;
        if !matches!(motion, Motion::Up | Motion::Down) {
            cursor.desired_col = buffer.visual_col(new_pos, tabstop);
        }
        return Ok(ModalOutcome::Handled);
    }

    let resolved =
        resolve_motion_internal(buffer, *cursor, motion, count, viewport, engine.last_find);
    cursor.pos = resolved.result.target;

    if resolved.sets_sticky_eol {
        cursor.desired_col = STICKY_EOL;
    } else if !matches!(motion, Motion::Up | Motion::Down) {
        cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    }

    Ok(ModalOutcome::Handled)
}

#[allow(clippy::too_many_arguments)]
fn execute_operate(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    operator: Operator,
    target: OperatorTarget,
    count: usize,
    register: Register,
    viewport: ViewportContext,
    replay_visual_shape: Option<VisualShape>,
    record_repeat: bool,
) -> Result<ModalOutcome, ModalError> {
    let count = count.max(1);
    let tabstop = viewport.tabstop.max(1);
    let orig_pos = buffer.clamp_position(cursor.pos, false);
    cursor.pos = orig_pos;

    // Track `last_find` if operator targeted `FindChar`.
    if let OperatorTarget::Motion(Motion::FindChar { ch, forward, till }) = target {
        engine.last_find = Some(LastFind { ch, forward, till });
    }

    // Handle VisualSelection target (either live from visual mode or replayed via dot-repeat).
    if target == OperatorTarget::VisualSelection {
        let visual_info = if let Some(shape) = replay_visual_shape {
            let last_line = buffer.len_lines().saturating_sub(1);
            let end_line = (orig_pos.line + shape.line_delta).min(last_line);
            let end_col = if shape.line_delta == 0 {
                orig_pos.col_grapheme + shape.col_delta
            } else {
                shape.col_delta
            };
            let end_pos = buffer.clamp_position(Position::new(end_line, end_col), false);
            Some((orig_pos, end_pos, shape.kind))
        } else if let Some((captured_anchor, kind)) = engine.pending_visual.take() {
            let anchor = buffer.clamp_position(captured_anchor.unwrap_or(orig_pos), false);
            Some((anchor, orig_pos, kind))
        } else {
            engine
                .visual_selection(orig_pos)
                .map(|sel| (sel.anchor, sel.head, selection_kind_to_visual(sel.kind)))
        };

        let Some((anchor, head, kind)) = visual_info else {
            if operator == Operator::Change {
                engine.mode = Mode::Normal;
            }
            return Ok(ModalOutcome::Noop);
        };

        // Ensure visual mode is cleared after consuming selection.
        engine.visual_anchor = None;
        if operator != Operator::Change {
            engine.mode = Mode::Normal;
        }

        let norm_start = anchor.min(head);
        let norm_end = anchor.max(head);
        let shape = VisualShape {
            kind,
            line_delta: norm_end.line.saturating_sub(norm_start.line),
            col_delta: if norm_end.line == norm_start.line {
                norm_end
                    .col_grapheme
                    .saturating_sub(norm_start.col_grapheme)
            } else {
                norm_end.col_grapheme
            },
        };

        return execute_visual_operator(
            engine,
            buffer,
            cursor,
            operator,
            anchor,
            head,
            kind,
            count,
            register,
            tabstop,
            shape,
            record_repeat,
        );
    }

    // Resolve non-visual operator target into a charwise range or linewise span.
    let (span, allow_empty_change_pos) = match target {
        OperatorTarget::Lines => {
            let last_line = buffer.len_lines().saturating_sub(1);
            let end_line = orig_pos
                .line
                .saturating_add(count.saturating_sub(1))
                .min(last_line);
            (
                Some(OperatorSpan::Linewise {
                    start_line: orig_pos.line,
                    end_line,
                }),
                None,
            )
        }
        OperatorTarget::ToLineEnd => {
            let last_line = buffer.len_lines().saturating_sub(1);
            let end_line = orig_pos
                .line
                .saturating_add(count.saturating_sub(1))
                .min(last_line);
            let end_col = buffer.line_grapheme_len(end_line);
            let end_pos = Position::new(end_line, end_col);
            if orig_pos == end_pos {
                (None, Some(orig_pos))
            } else {
                (
                    Some(OperatorSpan::Charwise(Range::new(orig_pos, end_pos))),
                    None,
                )
            }
        }
        OperatorTarget::Motion(motion) => {
            let span = resolve_operator_motion(
                buffer,
                *cursor,
                operator,
                motion,
                count,
                viewport,
                engine.last_find,
            );
            (span, None)
        }
        OperatorTarget::TextObject { scope, object } => {
            if object == TextObject::Paragraph {
                let lines = resolve_paragraph_lines(buffer, orig_pos, scope, count);
                (
                    lines.map(|(start_line, end_line)| OperatorSpan::Linewise {
                        start_line,
                        end_line,
                    }),
                    None,
                )
            } else {
                match resolve_text_object(buffer, orig_pos, scope, object, count) {
                    Some(range) if range.is_empty() => (None, Some(range.start)),
                    Some(range) => (Some(OperatorSpan::Charwise(range)), None),
                    None => (None, None),
                }
            }
        }
        OperatorTarget::VisualSelection => (None, None),
    };

    let Some(span) = span else {
        // Empty inner delimiter (`ci"` on `""`, `ci(` on `()`, `C` on empty line): still enter Insert!
        if operator == Operator::Change {
            if let Some(insert_pos) = allow_empty_change_pos {
                cursor.pos = insert_pos;
                cursor.desired_col = buffer.visual_col(insert_pos, tabstop);
                engine.mode = Mode::Insert;
                engine.insert_session = Some(InsertSession {
                    trigger: InsertTrigger::Change {
                        target,
                        count,
                        register,
                        visual_shape: None,
                    },
                    ops: Vec::new(),
                    undo_window: UndoWindow::new(orig_pos),
                    block_change: None,
                    moved_cursor: false,
                });
                return Ok(ModalOutcome::Handled);
            }
            engine.mode = Mode::Normal;
        }
        return Ok(ModalOutcome::Noop);
    };

    // For indent/dedent, any motion or text object operates linewise over touched lines.
    if matches!(operator, Operator::Indent | Operator::Dedent) {
        let (start_line, end_line) = span_to_lines(span);
        let outcome = apply_indent_dedent(
            buffer,
            cursor,
            start_line,
            end_line,
            operator == Operator::Indent,
            1,
            tabstop,
        )?;
        if record_repeat {
            engine.last_change = Some(RepeatableChange::Operate {
                operator,
                target,
                count,
                register,
                visual_shape: None,
            });
        }
        return Ok(outcome);
    }

    let outcome = match span {
        OperatorSpan::Charwise(range) => apply_charwise_operator(
            engine, buffer, cursor, operator, range, register, tabstop, orig_pos,
        )?,
        OperatorSpan::Linewise {
            start_line,
            end_line,
        } => apply_linewise_operator(
            engine, buffer, cursor, operator, start_line, end_line, register, tabstop, orig_pos,
        )?,
    };

    if record_repeat {
        if operator == Operator::Change {
            if let Some(session) = engine.insert_session.as_mut() {
                session.trigger = InsertTrigger::Change {
                    target,
                    count,
                    register,
                    visual_shape: None,
                };
            }
        } else if operator != Operator::Yank {
            engine.last_change = Some(RepeatableChange::Operate {
                operator,
                target,
                count,
                register,
                visual_shape: None,
            });
        }
    }

    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn execute_visual_operator(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    operator: Operator,
    anchor: Position,
    head: Position,
    kind: VisualKind,
    count: usize,
    register: Register,
    tabstop: usize,
    shape: VisualShape,
    record_repeat: bool,
) -> Result<ModalOutcome, ModalError> {
    let undo_pos = match kind {
        VisualKind::Char => anchor.min(head),
        VisualKind::Line => {
            let start_line = anchor.line.min(head.line);
            Position::new(start_line, first_non_blank_col(buffer, start_line))
        }
        VisualKind::Block => Position::new(
            anchor.line.min(head.line),
            anchor.col_grapheme.min(head.col_grapheme),
        ),
    };

    let outcome = match kind {
        VisualKind::Line => {
            let start_line = anchor.line.min(head.line);
            let end_line = anchor.line.max(head.line);
            match operator {
                Operator::Indent | Operator::Dedent => apply_indent_dedent(
                    buffer,
                    cursor,
                    start_line,
                    end_line,
                    operator == Operator::Indent,
                    count,
                    tabstop,
                )?,
                _ => apply_linewise_operator(
                    engine, buffer, cursor, operator, start_line, end_line, register, tabstop,
                    undo_pos,
                )?,
            }
        }
        VisualKind::Char => {
            let (start, end_incl) = if anchor <= head {
                (anchor, head)
            } else {
                (head, anchor)
            };
            match operator {
                Operator::Indent | Operator::Dedent => apply_indent_dedent(
                    buffer,
                    cursor,
                    start.line,
                    end_incl.line,
                    operator == Operator::Indent,
                    count,
                    tabstop,
                )?,
                _ => {
                    let end_line_len = buffer.line_grapheme_len(end_incl.line);
                    let end_excl =
                        Position::new(end_incl.line, (end_incl.col_grapheme + 1).min(end_line_len));
                    apply_charwise_operator(
                        engine,
                        buffer,
                        cursor,
                        operator,
                        Range::new(start, end_excl),
                        register,
                        tabstop,
                        undo_pos,
                    )?
                }
            }
        }
        VisualKind::Block => apply_blockwise_operator(
            engine, buffer, cursor, operator, anchor, head, count, register, tabstop, undo_pos,
        )?,
    };

    if record_repeat {
        if operator == Operator::Change {
            if let Some(session) = engine.insert_session.as_mut() {
                session.trigger = InsertTrigger::Change {
                    target: OperatorTarget::VisualSelection,
                    count,
                    register,
                    visual_shape: Some(shape),
                };
            }
        } else if operator != Operator::Yank {
            engine.last_change = Some(RepeatableChange::Operate {
                operator,
                target: OperatorTarget::VisualSelection,
                count,
                register,
                visual_shape: Some(shape),
            });
        }
    }

    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn apply_charwise_operator(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    operator: Operator,
    range: Range,
    register: Register,
    tabstop: usize,
    orig_pos: Position,
) -> Result<ModalOutcome, ModalError> {
    let norm = range.normalized();
    let selected = buffer.slice_range(norm);

    match operator {
        Operator::Yank => {
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(selected, RegisterKind::Charwise),
                true,
            );
            cursor.pos = buffer.clamp_position(norm.start, false);
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            Ok(outcome)
        }
        Operator::Delete => {
            if norm.is_empty() {
                return Ok(ModalOutcome::Noop);
            }
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(selected, RegisterKind::Charwise),
                false,
            );
            let tx = Transaction::single(Edit::delete(norm), orig_pos, norm.start)
                .with_description("delete charwise");
            let new_pos = buffer.apply(tx)?;
            cursor.pos = buffer.clamp_position(new_pos, false);
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            Ok(outcome)
        }
        Operator::Change => {
            let start_byte = buffer.pos_to_byte(norm.start);
            let end_byte = buffer.pos_to_byte(norm.end);
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(selected, RegisterKind::Charwise),
                false,
            );
            let mut undo_window = UndoWindow::new(orig_pos);
            if !norm.is_empty() {
                let tx = Transaction::single(Edit::delete(norm), orig_pos, norm.start)
                    .with_description("change charwise");
                let _ = buffer.apply(tx)?;
                undo_window.record_edit(start_byte, end_byte, 0);
            }
            cursor.pos = buffer.clamp_position(norm.start, true);
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            engine.mode = Mode::Insert;
            engine.insert_session = Some(InsertSession {
                trigger: InsertTrigger::Change {
                    target: OperatorTarget::ToLineEnd,
                    count: 1,
                    register,
                    visual_shape: None,
                },
                ops: Vec::new(),
                undo_window,
                block_change: None,
                moved_cursor: false,
            });
            Ok(outcome)
        }
        Operator::Uppercase | Operator::Lowercase | Operator::ToggleCase => {
            let transformed = transform_case(&selected, operator);
            if transformed == selected {
                cursor.pos = buffer.clamp_position(norm.start, false);
                cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
                return Ok(ModalOutcome::Handled);
            }
            let target_cursor = norm.start;
            let tx = Transaction::single(Edit::replace(norm, transformed), orig_pos, target_cursor)
                .with_description("case transform");
            let new_pos = buffer.apply(tx)?;
            cursor.pos = buffer.clamp_position(new_pos, false);
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            Ok(ModalOutcome::Handled)
        }
        Operator::Indent | Operator::Dedent => {
            let (start_line, end_line) = span_to_lines(OperatorSpan::Charwise(norm));
            apply_indent_dedent(
                buffer,
                cursor,
                start_line,
                end_line,
                operator == Operator::Indent,
                1,
                tabstop,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_linewise_operator(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    operator: Operator,
    start_line: usize,
    end_line: usize,
    register: Register,
    tabstop: usize,
    orig_pos: Position,
) -> Result<ModalOutcome, ModalError> {
    let len_lines = buffer.len_lines().max(1);
    let last_line = len_lines - 1;
    let start_line = start_line.min(last_line);
    let end_line = end_line.min(last_line).max(start_line);

    let linewise_text = extract_lines_text(buffer, start_line, end_line);

    match operator {
        Operator::Yank => {
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(linewise_text, RegisterKind::Linewise),
                true,
            );
            // In Neovim, `yy` keeps cursor column; multi-line yank moves to start_line.
            if start_line != orig_pos.line {
                cursor.pos = Position::new(start_line, first_non_blank_col(buffer, start_line));
                cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            }
            Ok(outcome)
        }
        Operator::Delete => {
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(linewise_text, RegisterKind::Linewise),
                false,
            );
            let (del_range, after_cursor) = if start_line == 0 && end_line == last_line {
                let end_len = buffer.line_grapheme_len(end_line);
                (
                    Range::new(Position::zero(), Position::new(end_line, end_len)),
                    Position::zero(),
                )
            } else if end_line < last_line {
                let next_first = first_non_blank_col(buffer, end_line + 1);
                (
                    Range::new(Position::new(start_line, 0), Position::new(end_line + 1, 0)),
                    Position::new(start_line, next_first),
                )
            } else {
                let prev_line = start_line - 1;
                let prev_len = buffer.line_grapheme_len(prev_line);
                let end_len = buffer.line_grapheme_len(end_line);
                let prev_first = first_non_blank_col(buffer, prev_line);
                (
                    Range::new(
                        Position::new(prev_line, prev_len),
                        Position::new(end_line, end_len),
                    ),
                    Position::new(prev_line, prev_first),
                )
            };

            if !del_range.is_empty() {
                let tx = Transaction::single(Edit::delete(del_range), orig_pos, after_cursor)
                    .with_description("delete lines");
                let new_pos = buffer.apply(tx)?;
                cursor.pos = buffer.clamp_position(new_pos, false);
            } else {
                cursor.pos = after_cursor;
            }
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            Ok(outcome)
        }
        Operator::Change => {
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(linewise_text, RegisterKind::Linewise),
                false,
            );
            let end_len = buffer.line_grapheme_len(end_line);
            let del_range = Range::new(
                Position::new(start_line, 0),
                Position::new(end_line, end_len),
            );
            let after_cursor = Position::new(start_line, 0);
            let mut undo_window = UndoWindow::new(orig_pos);
            if !del_range.is_empty() {
                let start_byte = buffer.pos_to_byte(del_range.start);
                let end_byte = buffer.pos_to_byte(del_range.end);
                let tx = Transaction::single(Edit::delete(del_range), orig_pos, after_cursor)
                    .with_description("change lines");
                let _ = buffer.apply(tx)?;
                undo_window.record_edit(start_byte, end_byte, 0);
            }
            cursor.pos = after_cursor;
            cursor.desired_col = 0;
            engine.mode = Mode::Insert;
            engine.insert_session = Some(InsertSession {
                trigger: InsertTrigger::Change {
                    target: OperatorTarget::Lines,
                    count: end_line - start_line + 1,
                    register,
                    visual_shape: None,
                },
                ops: Vec::new(),
                undo_window,
                block_change: None,
                moved_cursor: false,
            });
            Ok(outcome)
        }
        Operator::Uppercase | Operator::Lowercase | Operator::ToggleCase => {
            let end_len = buffer.line_grapheme_len(end_line);
            let range = Range::new(
                Position::new(start_line, 0),
                Position::new(end_line, end_len),
            );
            let current = buffer.slice_range(range);
            let transformed = transform_case(&current, operator);
            let target_cursor = Position::new(start_line, first_non_blank_col(buffer, start_line));
            if transformed != current {
                let tx =
                    Transaction::single(Edit::replace(range, transformed), orig_pos, target_cursor)
                        .with_description("case transform lines");
                let new_pos = buffer.apply(tx)?;
                cursor.pos = buffer.clamp_position(new_pos, false);
            } else {
                cursor.pos = target_cursor;
            }
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            Ok(ModalOutcome::Handled)
        }
        Operator::Indent | Operator::Dedent => apply_indent_dedent(
            buffer,
            cursor,
            start_line,
            end_line,
            operator == Operator::Indent,
            1,
            tabstop,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_blockwise_operator(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    operator: Operator,
    anchor: Position,
    head: Position,
    count: usize,
    register: Register,
    tabstop: usize,
    orig_pos: Position,
) -> Result<ModalOutcome, ModalError> {
    let start_line = anchor.line.min(head.line);
    let end_line = anchor.line.max(head.line);
    let min_col = anchor.col_grapheme.min(head.col_grapheme);
    let max_col = anchor.col_grapheme.max(head.col_grapheme);

    // Collect per-line half-open ranges `[start_col, end_col)` within the rectangular block.
    let mut block_lines = Vec::with_capacity(end_line - start_line + 1);
    let mut edits = Vec::new();

    for line in start_line..=end_line {
        let len = buffer.line_grapheme_len(line);
        if len <= min_col {
            block_lines.push(String::new());
            continue;
        }
        let g_start = min_col;
        let g_end = (max_col + 1).min(len);
        let range = Range::new(Position::new(line, g_start), Position::new(line, g_end));
        let slice = buffer.slice_range(range);
        block_lines.push(slice.clone());

        match operator {
            Operator::Delete | Operator::Change => {
                edits.push(Edit::delete(range));
            }
            Operator::Uppercase | Operator::Lowercase | Operator::ToggleCase => {
                let transformed = transform_case(&slice, operator);
                if transformed != slice {
                    edits.push(Edit::replace(range, transformed));
                }
            }
            Operator::Indent => {
                let pad = " ".repeat(tabstop.saturating_mul(count.max(1)));
                edits.push(Edit::insert(Position::new(line, g_start), pad));
            }
            Operator::Dedent => {
                let text = buffer.line_text(line).unwrap_or_default();
                let gs = line_graphemes(&text);
                let remove_cols =
                    count_dedent_graphemes(gs.get(g_start..).unwrap_or(&[]), tabstop, count.max(1));
                if remove_cols > 0 {
                    edits.push(Edit::delete(Range::new(
                        Position::new(line, g_start),
                        Position::new(line, g_start + remove_cols),
                    )));
                }
            }
            Operator::Yank => {}
        }
    }

    let block_text = block_lines.join("\n");
    let target_cursor = Position::new(start_line, min_col);

    match operator {
        Operator::Yank => {
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(block_text, RegisterKind::Blockwise),
                true,
            );
            cursor.pos = buffer.clamp_position(target_cursor, false);
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            Ok(outcome)
        }
        Operator::Delete => {
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(block_text, RegisterKind::Blockwise),
                false,
            );
            if !edits.is_empty() {
                let tx = Transaction::new(edits, orig_pos, target_cursor)
                    .with_description("delete block");
                let new_pos = buffer.apply(tx)?;
                cursor.pos = buffer.clamp_position(new_pos, false);
            } else {
                cursor.pos = buffer.clamp_position(target_cursor, false);
            }
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            Ok(outcome)
        }
        Operator::Change => {
            let outcome = write_register(
                engine,
                register,
                RegisterContent::new(block_text, RegisterKind::Blockwise),
                false,
            );
            let mut undo_window = UndoWindow::new(orig_pos);
            if !edits.is_empty() {
                let min_byte = edits
                    .iter()
                    .map(|e| buffer.pos_to_byte(e.range.start))
                    .min()
                    .unwrap_or(0);
                let max_byte = edits
                    .iter()
                    .map(|e| buffer.pos_to_byte(e.range.end))
                    .max()
                    .unwrap_or(min_byte);
                let old_len = buffer.len_bytes();
                let tx = Transaction::new(edits, orig_pos, target_cursor)
                    .with_description("change block");
                let _ = buffer.apply(tx)?;
                let new_len = buffer.len_bytes();
                let removed = old_len.saturating_sub(new_len);
                let new_span = max_byte.saturating_sub(min_byte).saturating_sub(removed);
                undo_window.record_edit(min_byte, max_byte, new_span);
            }
            cursor.pos = buffer.clamp_position(target_cursor, true);
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            engine.mode = Mode::Insert;
            engine.insert_session = Some(InsertSession {
                trigger: InsertTrigger::Change {
                    target: OperatorTarget::VisualSelection,
                    count: 1,
                    register,
                    visual_shape: None,
                },
                ops: Vec::new(),
                undo_window,
                block_change: (end_line > start_line).then_some(BlockChange {
                    start_line,
                    end_line,
                    col: min_col,
                }),
                moved_cursor: false,
            });
            Ok(outcome)
        }
        Operator::Uppercase
        | Operator::Lowercase
        | Operator::ToggleCase
        | Operator::Indent
        | Operator::Dedent => {
            if !edits.is_empty() {
                let tx = Transaction::new(edits, orig_pos, target_cursor)
                    .with_description("block operator");
                let new_pos = buffer.apply(tx)?;
                cursor.pos = buffer.clamp_position(new_pos, false);
            } else {
                cursor.pos = buffer.clamp_position(target_cursor, false);
            }
            cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
            Ok(ModalOutcome::Handled)
        }
    }
}

fn apply_indent_dedent(
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    start_line: usize,
    end_line: usize,
    indent: bool,
    levels: usize,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    let last_line = buffer.len_lines().saturating_sub(1);
    let start_line = start_line.min(last_line);
    let end_line = end_line.min(last_line).max(start_line);
    let orig_pos = cursor.pos;
    let levels = levels.max(1);

    let mut edits = Vec::new();
    for line in start_line..=end_line {
        let text = buffer.line_text(line).unwrap_or_default();
        if text.is_empty() {
            continue;
        }
        if indent {
            let spaces = " ".repeat(tabstop.saturating_mul(levels));
            edits.push(Edit::insert(Position::new(line, 0), spaces));
        } else {
            let gs = line_graphemes(&text);
            let remove = count_dedent_graphemes(&gs, tabstop, levels);
            if remove > 0 {
                edits.push(Edit::delete(Range::new(
                    Position::new(line, 0),
                    Position::new(line, remove),
                )));
            }
        }
    }

    if !edits.is_empty() {
        let tx = Transaction::new(edits, orig_pos, Position::new(start_line, 0))
            .with_description(if indent { "indent" } else { "dedent" });
        let _ = buffer.apply(tx)?;
    }

    let first_nb = first_non_blank_col(buffer, start_line);
    cursor.pos = Position::new(start_line, first_nb);
    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    Ok(ModalOutcome::Handled)
}

fn count_dedent_graphemes(gs: &[&str], tabstop: usize, levels: usize) -> usize {
    let mut idx = 0;
    for _ in 0..levels {
        if idx >= gs.len() {
            break;
        }
        if gs[idx] == "\t" {
            idx += 1;
            continue;
        }
        let mut spaces = 0;
        while idx < gs.len() && spaces < tabstop && gs[idx] == " " {
            idx += 1;
            spaces += 1;
        }
    }
    idx
}

fn execute_enter_insert(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    entry: InsertEntry,
    count: usize,
    register: Register,
    viewport: ViewportContext,
) -> Result<ModalOutcome, ModalError> {
    let count = count.max(1);
    let tabstop = viewport.tabstop.max(1);
    let orig_pos = buffer.clamp_position(cursor.pos, false);
    let line_len = buffer.line_grapheme_len(orig_pos.line);
    let mut undo_window = UndoWindow::new(orig_pos);
    let mut outcome = ModalOutcome::Handled;

    match entry {
        InsertEntry::Before => {
            cursor.pos = orig_pos;
        }
        InsertEntry::After => {
            let col = if line_len == 0 {
                0
            } else {
                (orig_pos.col_grapheme + 1).min(line_len)
            };
            cursor.pos = Position::new(orig_pos.line, col);
        }
        InsertEntry::LineStart => {
            cursor.pos = Position::new(orig_pos.line, first_non_blank_col(buffer, orig_pos.line));
        }
        InsertEntry::LineEnd => {
            cursor.pos = Position::new(orig_pos.line, line_len);
        }
        InsertEntry::OpenBelow => {
            let insert_pos = Position::new(orig_pos.line, line_len);
            let byte_pos = buffer.pos_to_byte(insert_pos);
            let after = Position::new(orig_pos.line + 1, 0);
            let tx = Transaction::single(Edit::insert(insert_pos, "\n"), orig_pos, after)
                .with_description("open below");
            let _ = buffer.apply(tx)?;
            undo_window.record_edit(byte_pos, byte_pos, 1);
            cursor.pos = after;
        }
        InsertEntry::OpenAbove => {
            let insert_pos = Position::new(orig_pos.line, 0);
            let byte_pos = buffer.pos_to_byte(insert_pos);
            let after = Position::new(orig_pos.line, 0);
            let tx = Transaction::single(Edit::insert(insert_pos, "\n"), orig_pos, after)
                .with_description("open above");
            let _ = buffer.apply(tx)?;
            undo_window.record_edit(byte_pos, byte_pos, 1);
            cursor.pos = after;
        }
        InsertEntry::SubstituteChar => {
            let end_col = orig_pos.col_grapheme.saturating_add(count).min(line_len);
            let range = Range::new(orig_pos, Position::new(orig_pos.line, end_col));
            if !range.is_empty() {
                let start_byte = buffer.pos_to_byte(range.start);
                let end_byte = buffer.pos_to_byte(range.end);
                let deleted = buffer.slice_range(range);
                outcome = write_register(
                    engine,
                    register,
                    RegisterContent::new(deleted, RegisterKind::Charwise),
                    false,
                );
                let tx = Transaction::single(Edit::delete(range), orig_pos, orig_pos)
                    .with_description("substitute char");
                let _ = buffer.apply(tx)?;
                undo_window.record_edit(start_byte, end_byte, 0);
            }
            cursor.pos = orig_pos;
        }
        InsertEntry::SubstituteLine => {
            let last_line = buffer.len_lines().saturating_sub(1);
            let end_line = orig_pos
                .line
                .saturating_add(count.saturating_sub(1))
                .min(last_line);
            let linewise_text = extract_lines_text(buffer, orig_pos.line, end_line);
            outcome = write_register(
                engine,
                register,
                RegisterContent::new(linewise_text, RegisterKind::Linewise),
                false,
            );
            let end_len = buffer.line_grapheme_len(end_line);
            let del_range = Range::new(
                Position::new(orig_pos.line, 0),
                Position::new(end_line, end_len),
            );
            let after = Position::new(orig_pos.line, 0);
            if !del_range.is_empty() {
                let start_byte = buffer.pos_to_byte(del_range.start);
                let end_byte = buffer.pos_to_byte(del_range.end);
                let tx = Transaction::single(Edit::delete(del_range), orig_pos, after)
                    .with_description("substitute line");
                let _ = buffer.apply(tx)?;
                undo_window.record_edit(start_byte, end_byte, 0);
            }
            cursor.pos = after;
        }
    }

    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    engine.mode = Mode::Insert;
    engine.insert_session = Some(InsertSession {
        trigger: InsertTrigger::EnterInsert {
            entry,
            count,
            register,
        },
        ops: Vec::new(),
        undo_window,
        block_change: None,
        moved_cursor: false,
    });
    Ok(outcome)
}

fn execute_insert_op(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    op: InsertOp,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    // Handle Replace mode backspace separately to restore overwritten graphemes.
    if op == InsertOp::Backspace {
        if let Some(mut session) = engine.replace_session.take() {
            let res = apply_replace_backspace(buffer, cursor, &mut session, tabstop);
            engine.replace_session = Some(session);
            return res;
        }
    }

    let before = buffer.clamp_position(cursor.pos, true);
    let mut record = |e_start_byte: usize, e_end_byte: usize, repl_len: usize| {
        if let Some(session) = engine.insert_session.as_mut() {
            session.ops.push(op);
            session
                .undo_window
                .record_edit(e_start_byte, e_end_byte, repl_len);
        } else if let Some(session) = engine.replace_session.as_mut() {
            session.ops.push(op);
            session
                .undo_window
                .record_edit(e_start_byte, e_end_byte, repl_len);
        }
    };

    match op {
        InsertOp::Char(ch) => {
            let line_before = buffer.line_text(before.line).unwrap_or_default();
            let byte_in_line = grapheme_to_byte_offset(&line_before, before.col_grapheme);
            let mut ch_buf = [0u8; 4];
            let ch_str: &str = ch.encode_utf8(&mut ch_buf);
            let mut line_after = String::with_capacity(line_before.len() + ch_str.len());
            line_after.push_str(&line_before[..byte_in_line]);
            line_after.push_str(ch_str);
            line_after.push_str(&line_before[byte_in_line..]);
            let new_col = byte_offset_to_grapheme(&line_after, byte_in_line + ch_str.len());
            let after = Position::new(before.line, new_col);

            let start_byte = buffer.pos_to_byte(before);
            let tx = Transaction::single(Edit::insert(before, ch_str), before, after)
                .with_description("insert char");
            let _ = buffer.apply(tx)?;
            record(start_byte, start_byte, ch_str.len());
            cursor.pos = after;
        }
        InsertOp::Newline => {
            let start_byte = buffer.pos_to_byte(before);
            let after = Position::new(before.line + 1, 0);
            let tx = Transaction::single(Edit::insert(before, "\n"), before, after)
                .with_description("insert newline");
            let _ = buffer.apply(tx)?;
            record(start_byte, start_byte, 1);
            cursor.pos = after;
        }
        InsertOp::Tab => {
            let start_byte = buffer.pos_to_byte(before);
            let after = Position::new(before.line, before.col_grapheme + 1);
            let tx = Transaction::single(Edit::insert(before, "\t"), before, after)
                .with_description("insert tab");
            let _ = buffer.apply(tx)?;
            record(start_byte, start_byte, 1);
            cursor.pos = after;
        }
        InsertOp::Backspace => {
            if before.col_grapheme > 0 {
                let start = Position::new(before.line, before.col_grapheme - 1);
                let range = Range::new(start, before);
                let start_byte = buffer.pos_to_byte(range.start);
                let end_byte = buffer.pos_to_byte(range.end);
                let tx = Transaction::single(Edit::delete(range), before, start)
                    .with_description("backspace");
                let _ = buffer.apply(tx)?;
                record(start_byte, end_byte, 0);
                cursor.pos = start;
            } else if before.line > 0 {
                let prev_line = before.line - 1;
                let prev_len = buffer.line_grapheme_len(prev_line);
                let start = Position::new(prev_line, prev_len);
                let range = Range::new(start, before);
                let start_byte = buffer.pos_to_byte(range.start);
                let end_byte = buffer.pos_to_byte(range.end);
                let tx = Transaction::single(Edit::delete(range), before, start)
                    .with_description("backspace join");
                let _ = buffer.apply(tx)?;
                record(start_byte, end_byte, 0);
                cursor.pos = start;
            } else {
                return Ok(ModalOutcome::Noop);
            }
        }
        InsertOp::DeleteForward => {
            let line_len = buffer.line_grapheme_len(before.line);
            if before.col_grapheme < line_len {
                let end = Position::new(before.line, before.col_grapheme + 1);
                let range = Range::new(before, end);
                let start_byte = buffer.pos_to_byte(range.start);
                let end_byte = buffer.pos_to_byte(range.end);
                let tx = Transaction::single(Edit::delete(range), before, before)
                    .with_description("delete forward");
                let _ = buffer.apply(tx)?;
                record(start_byte, end_byte, 0);
                cursor.pos = before;
            } else if before.line + 1 < buffer.len_lines() {
                let end = Position::new(before.line + 1, 0);
                let range = Range::new(before, end);
                let start_byte = buffer.pos_to_byte(range.start);
                let end_byte = buffer.pos_to_byte(range.end);
                let tx = Transaction::single(Edit::delete(range), before, before)
                    .with_description("delete forward join");
                let _ = buffer.apply(tx)?;
                record(start_byte, end_byte, 0);
                cursor.pos = before;
            } else {
                return Ok(ModalOutcome::Noop);
            }
        }
    }

    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    Ok(ModalOutcome::Handled)
}

fn execute_replace_mode_char(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    ch: char,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    let before = buffer.clamp_position(cursor.pos, true);
    let line_len = buffer.line_grapheme_len(before.line);
    let mut ch_buf = [0u8; 4];
    let ch_str: &str = ch.encode_utf8(&mut ch_buf);

    let (orig_grapheme, range) = if before.col_grapheme < line_len {
        let range = Range::new(before, Position::new(before.line, before.col_grapheme + 1));
        (Some(buffer.slice_range(range)), range)
    } else {
        (None, Range::new(before, before))
    };

    let start_byte = buffer.pos_to_byte(range.start);
    let end_byte = buffer.pos_to_byte(range.end);

    let line_before = buffer.line_text(before.line).unwrap_or_default();
    let b_start = grapheme_to_byte_offset(&line_before, range.start.col_grapheme);
    let b_end = grapheme_to_byte_offset(&line_before, range.end.col_grapheme);
    let mut line_after =
        String::with_capacity(line_before.len() - (b_end - b_start) + ch_str.len());
    line_after.push_str(&line_before[..b_start]);
    line_after.push_str(ch_str);
    line_after.push_str(&line_before[b_end..]);
    let new_col = byte_offset_to_grapheme(&line_after, b_start + ch_str.len());
    let after = Position::new(before.line, new_col);

    let tx = Transaction::single(Edit::replace(range, ch_str), before, after)
        .with_description("replace mode char");
    let _ = buffer.apply(tx)?;

    if let Some(session) = engine.replace_session.as_mut() {
        session.overwritten.push(orig_grapheme);
        session.ops.push(InsertOp::Char(ch));
        session
            .undo_window
            .record_edit(start_byte, end_byte, ch_str.len());
    }

    cursor.pos = after;
    cursor.desired_col = buffer.visual_col(after, tabstop);
    Ok(ModalOutcome::Handled)
}

fn apply_replace_backspace(
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    session: &mut ReplaceSession,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    let before = buffer.clamp_position(cursor.pos, true);
    if before.col_grapheme == 0 {
        return Ok(ModalOutcome::Noop);
    }
    let target = Position::new(before.line, before.col_grapheme - 1);
    let range = Range::new(target, before);
    let start_byte = buffer.pos_to_byte(range.start);
    let end_byte = buffer.pos_to_byte(range.end);

    match session.overwritten.pop() {
        Some(Some(orig)) => {
            let repl_len = orig.len();
            let tx = Transaction::single(Edit::replace(range, orig), before, target)
                .with_description("replace mode restore");
            let _ = buffer.apply(tx)?;
            session.ops.push(InsertOp::Backspace);
            session
                .undo_window
                .record_edit(start_byte, end_byte, repl_len);
            cursor.pos = target;
        }
        Some(None) => {
            let tx = Transaction::single(Edit::delete(range), before, target)
                .with_description("replace mode backspace");
            let _ = buffer.apply(tx)?;
            session.ops.push(InsertOp::Backspace);
            session.undo_window.record_edit(start_byte, end_byte, 0);
            cursor.pos = target;
        }
        None => {
            cursor.pos = target;
        }
    }

    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    Ok(ModalOutcome::Handled)
}

fn execute_exit_to_normal(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    engine.mode = Mode::Normal;
    engine.visual_anchor = None;
    engine.pending_visual = None;

    if let Some(mut session) = engine.insert_session.take() {
        // Replicate visual-block changed text onto remaining lines of the block.
        if let Some(block) = session.block_change {
            let typed_text = replay_ops_to_string(&session.ops);
            if !typed_text.is_empty() && !typed_text.contains('\n') {
                let mut edits = Vec::new();
                for line in (block.start_line + 1)..=block.end_line {
                    let len = buffer.line_grapheme_len(line);
                    if block.col <= len {
                        edits.push(Edit::insert(
                            Position::new(line, block.col),
                            typed_text.clone(),
                        ));
                    }
                }
                if !edits.is_empty() {
                    let min_byte = edits
                        .iter()
                        .map(|e| buffer.pos_to_byte(e.range.start))
                        .min()
                        .unwrap_or(0);
                    let max_byte = edits
                        .iter()
                        .map(|e| buffer.pos_to_byte(e.range.end))
                        .max()
                        .unwrap_or(min_byte);
                    let old_len = buffer.len_bytes();
                    let tx = Transaction::new(edits, cursor.pos, cursor.pos)
                        .with_description("block change replicate");
                    let _ = buffer.apply(tx)?;
                    let added = buffer.len_bytes().saturating_sub(old_len);
                    session.undo_window.record_edit(
                        min_byte,
                        max_byte,
                        max_byte.saturating_sub(min_byte).saturating_add(added),
                    );
                }
            }
        }

        // Repeat inserted text when entering Insert with `count > 1` (e.g. `3a!<Esc>`, `2o---<Esc>`).
        if !session.moved_cursor {
            if let InsertTrigger::EnterInsert {
                entry,
                count,
                register: _,
            } = session.trigger
            {
                if count > 1
                    && !matches!(
                        entry,
                        InsertEntry::SubstituteChar | InsertEntry::SubstituteLine
                    )
                {
                    let ops_snapshot = session.ops.clone();
                    let is_open = matches!(entry, InsertEntry::OpenBelow | InsertEntry::OpenAbove);
                    engine.insert_session = Some(session);
                    for _ in 1..count {
                        if is_open {
                            let _ = execute_insert_op(
                                engine,
                                buffer,
                                cursor,
                                InsertOp::Newline,
                                tabstop,
                            )?;
                        }
                        for &op in &ops_snapshot {
                            let _ = execute_insert_op(engine, buffer, cursor, op, tabstop)?;
                        }
                    }
                    let mut restored = engine.insert_session.take().unwrap_or(InsertSession {
                        trigger: InsertTrigger::EnterInsert {
                            entry,
                            count,
                            register: Register::Unnamed,
                        },
                        ops: ops_snapshot.clone(),
                        undo_window: UndoWindow::new(cursor.pos),
                        block_change: None,
                        moved_cursor: false,
                    });
                    restored.ops = ops_snapshot;
                    session = restored;
                }
            }
        }

        // Exiting Insert mode shifts cursor left by 1 grapheme (clamped to Normal bounds).
        let final_col = cursor.pos.col_grapheme.saturating_sub(1);
        let final_pos = buffer.clamp_position(Position::new(cursor.pos.line, final_col), false);
        session.undo_window.coalesce(buffer, final_pos)?;
        cursor.pos = buffer.clamp_position(final_pos, false);
        cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);

        engine.last_change = Some(RepeatableChange::Insert {
            trigger: session.trigger,
            ops: session.ops,
        });
        return Ok(ModalOutcome::Handled);
    }

    if let Some(session) = engine.replace_session.take() {
        let final_col = cursor.pos.col_grapheme.saturating_sub(1);
        let final_pos = buffer.clamp_position(Position::new(cursor.pos.line, final_col), false);
        session.undo_window.coalesce(buffer, final_pos)?;
        cursor.pos = buffer.clamp_position(final_pos, false);
        cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);

        if !session.ops.is_empty() {
            engine.last_change = Some(RepeatableChange::ReplaceSession { ops: session.ops });
        }
        return Ok(ModalOutcome::Handled);
    }

    cursor.pos = buffer.clamp_position(cursor.pos, false);
    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    Ok(ModalOutcome::Handled)
}

fn replay_ops_to_string(ops: &[InsertOp]) -> String {
    let mut s = String::new();
    for &op in ops {
        match op {
            InsertOp::Char(c) => s.push(c),
            InsertOp::Newline => s.push('\n'),
            InsertOp::Tab => s.push('\t'),
            InsertOp::Backspace => {
                let _ = s.pop();
            }
            InsertOp::DeleteForward => {}
        }
    }
    s
}

fn execute_normal_replace_char(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    ch: char,
    count: usize,
    tabstop: usize,
    record_repeat: bool,
) -> Result<ModalOutcome, ModalError> {
    let count = count.max(1);
    let pos = buffer.clamp_position(cursor.pos, false);
    let line_len = buffer.line_grapheme_len(pos.line);
    if pos.col_grapheme.saturating_add(count) > line_len {
        return Ok(ModalOutcome::Noop);
    }

    let range = Range::new(pos, Position::new(pos.line, pos.col_grapheme + count));
    let (replacement, after) = if ch == '\n' {
        (String::from("\n"), Position::new(pos.line + 1, 0))
    } else {
        let mut s = String::with_capacity(ch.len_utf8() * count);
        for _ in 0..count {
            s.push(ch);
        }
        (s, Position::new(pos.line, pos.col_grapheme + count - 1))
    };

    let tx = Transaction::single(Edit::replace(range, replacement), pos, after)
        .with_description("replace char");
    let new_pos = buffer.apply(tx)?;
    cursor.pos = buffer.clamp_position(new_pos, false);
    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);

    if record_repeat {
        engine.last_change = Some(RepeatableChange::ReplaceChar { ch, count });
    }
    Ok(ModalOutcome::Handled)
}

fn execute_visual_replace_char(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    anchor: Option<Position>,
    kind: VisualKind,
    ch: char,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    let orig_pos = buffer.clamp_position(cursor.pos, false);
    let anchor = buffer.clamp_position(anchor.unwrap_or(orig_pos), false);
    let mut edits = Vec::new();
    let target_cursor;

    match kind {
        VisualKind::Line => {
            let start_line = anchor.line.min(orig_pos.line);
            let end_line = anchor.line.max(orig_pos.line);
            target_cursor = Position::new(start_line, 0);
            for line in start_line..=end_line {
                let len = buffer.line_grapheme_len(line);
                if len > 0 {
                    let repl: String = std::iter::repeat_n(ch, len).collect();
                    edits.push(Edit::replace(
                        Range::new(Position::new(line, 0), Position::new(line, len)),
                        repl,
                    ));
                }
            }
        }
        VisualKind::Char => {
            let (start, end_incl) = if anchor <= orig_pos {
                (anchor, orig_pos)
            } else {
                (orig_pos, anchor)
            };
            target_cursor = start;
            for line in start.line..=end_incl.line {
                let len = buffer.line_grapheme_len(line);
                let c_start = if line == start.line {
                    start.col_grapheme
                } else {
                    0
                };
                let c_end = if line == end_incl.line {
                    (end_incl.col_grapheme + 1).min(len)
                } else {
                    len
                };
                if c_end > c_start {
                    let repl: String = std::iter::repeat_n(ch, c_end - c_start).collect();
                    edits.push(Edit::replace(
                        Range::new(Position::new(line, c_start), Position::new(line, c_end)),
                        repl,
                    ));
                }
            }
        }
        VisualKind::Block => {
            let start_line = anchor.line.min(orig_pos.line);
            let end_line = anchor.line.max(orig_pos.line);
            let min_col = anchor.col_grapheme.min(orig_pos.col_grapheme);
            let max_col = anchor.col_grapheme.max(orig_pos.col_grapheme);
            target_cursor = Position::new(start_line, min_col);
            for line in start_line..=end_line {
                let len = buffer.line_grapheme_len(line);
                if len > min_col {
                    let c_end = (max_col + 1).min(len);
                    let repl: String = std::iter::repeat_n(ch, c_end - min_col).collect();
                    edits.push(Edit::replace(
                        Range::new(Position::new(line, min_col), Position::new(line, c_end)),
                        repl,
                    ));
                }
            }
        }
    }

    if !edits.is_empty() {
        let tx =
            Transaction::new(edits, orig_pos, target_cursor).with_description("visual replace");
        let new_pos = buffer.apply(tx)?;
        cursor.pos = buffer.clamp_position(new_pos, false);
    } else {
        cursor.pos = buffer.clamp_position(target_cursor, false);
    }
    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    engine.mode = Mode::Normal;
    Ok(ModalOutcome::Handled)
}

#[allow(clippy::too_many_arguments)]
fn execute_delete_char(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    before: bool,
    count: usize,
    register: Register,
    tabstop: usize,
    record_repeat: bool,
) -> Result<ModalOutcome, ModalError> {
    let count = count.max(1);
    let pos = buffer.clamp_position(cursor.pos, false);
    let line_len = buffer.line_grapheme_len(pos.line);

    let range = if before {
        if pos.col_grapheme == 0 {
            return Ok(ModalOutcome::Noop);
        }
        let start_col = pos.col_grapheme.saturating_sub(count);
        Range::new(Position::new(pos.line, start_col), pos)
    } else {
        if line_len == 0 || pos.col_grapheme >= line_len {
            return Ok(ModalOutcome::Noop);
        }
        let end_col = pos.col_grapheme.saturating_add(count).min(line_len);
        Range::new(pos, Position::new(pos.line, end_col))
    };

    let deleted = buffer.slice_range(range);
    let outcome = write_register(
        engine,
        register,
        RegisterContent::new(deleted, RegisterKind::Charwise),
        false,
    );
    let new_line_len = line_len.saturating_sub(range.end.col_grapheme - range.start.col_grapheme);
    let after_col = range.start.col_grapheme.min(new_line_len.saturating_sub(1));
    let after = Position::new(pos.line, after_col);

    let tx = Transaction::single(Edit::delete(range), pos, after).with_description("delete char");
    let new_pos = buffer.apply(tx)?;
    cursor.pos = buffer.clamp_position(new_pos, false);
    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);

    if record_repeat {
        engine.last_change = Some(RepeatableChange::DeleteChar {
            before,
            count,
            register,
        });
    }
    Ok(outcome)
}

fn execute_toggle_case_char(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    count: usize,
    tabstop: usize,
    record_repeat: bool,
) -> Result<ModalOutcome, ModalError> {
    let count = count.max(1);
    let pos = buffer.clamp_position(cursor.pos, false);
    let line_len = buffer.line_grapheme_len(pos.line);
    if line_len == 0 || pos.col_grapheme >= line_len {
        return Ok(ModalOutcome::Noop);
    }

    let end_col = pos.col_grapheme.saturating_add(count).min(line_len);
    let range = Range::new(pos, Position::new(pos.line, end_col));
    let slice = buffer.slice_range(range);
    let toggled = transform_case(&slice, Operator::ToggleCase);
    let after_col = end_col.min(line_len.saturating_sub(1));
    let after = Position::new(pos.line, after_col);

    if toggled != slice {
        let tx = Transaction::single(Edit::replace(range, toggled), pos, after)
            .with_description("toggle case");
        let new_pos = buffer.apply(tx)?;
        cursor.pos = buffer.clamp_position(new_pos, false);
    } else {
        cursor.pos = after;
    }
    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);

    if record_repeat {
        engine.last_change = Some(RepeatableChange::ToggleCaseChar { count });
    }
    Ok(ModalOutcome::Handled)
}

#[allow(clippy::too_many_arguments)]
fn execute_put(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    before: bool,
    count: usize,
    register: Register,
    tabstop: usize,
    record_repeat: bool,
) -> Result<ModalOutcome, ModalError> {
    let count = count.max(1);
    let Some(content) = engine.registers.read(register).cloned() else {
        return Ok(ModalOutcome::Noop);
    };

    let pos = buffer.clamp_position(cursor.pos, false);

    match content.kind {
        RegisterKind::Charwise => {
            if content.text.is_empty() {
                return Ok(ModalOutcome::Noop);
            }
            let payload: String = std::iter::repeat_n(content.text.as_str(), count).collect();
            let line_len = buffer.line_grapheme_len(pos.line);
            let insert_pos = if before || line_len == 0 {
                pos
            } else {
                Position::new(pos.line, (pos.col_grapheme + 1).min(line_len))
            };
            let after = cursor_after_charwise_insert(insert_pos, &payload);
            let tx = Transaction::single(Edit::insert(insert_pos, payload), pos, after)
                .with_description("put charwise");
            let new_pos = buffer.apply(tx)?;
            cursor.pos = buffer.clamp_position(new_pos, false);
        }
        RegisterKind::Linewise => {
            let block = std::iter::repeat_n(content.text.as_str(), count)
                .collect::<Vec<_>>()
                .join("\n");
            let first_line = block.split('\n').next().unwrap_or("");
            let first_nb = first_non_blank_in_str(first_line);

            let (insert_pos, text, after) = if before {
                (
                    Position::new(pos.line, 0),
                    format!("{block}\n"),
                    Position::new(pos.line, first_nb),
                )
            } else {
                let line_len = buffer.line_grapheme_len(pos.line);
                (
                    Position::new(pos.line, line_len),
                    format!("\n{block}"),
                    Position::new(pos.line + 1, first_nb),
                )
            };

            let tx = Transaction::single(Edit::insert(insert_pos, text), pos, after)
                .with_description("put linewise");
            let new_pos = buffer.apply(tx)?;
            cursor.pos = buffer.clamp_position(new_pos, false);
        }
        RegisterKind::Blockwise => {
            let lines: Vec<String> = content
                .text
                .split('\n')
                .map(|l| std::iter::repeat_n(l, count).collect())
                .collect();
            let line_len = buffer.line_grapheme_len(pos.line);
            let insert_col = if before || line_len == 0 {
                pos.col_grapheme
            } else {
                (pos.col_grapheme + 1).min(line_len)
            };

            let mut edits = Vec::new();
            let mut extra_lines = String::new();
            let len_lines = buffer.len_lines();

            for (offset, b_line) in lines.iter().enumerate() {
                let target_line = pos.line + offset;
                if target_line < len_lines {
                    let t_len = buffer.line_grapheme_len(target_line);
                    if insert_col <= t_len {
                        edits.push(Edit::insert(
                            Position::new(target_line, insert_col),
                            b_line.clone(),
                        ));
                    } else {
                        let pad = " ".repeat(insert_col - t_len);
                        edits.push(Edit::insert(
                            Position::new(target_line, t_len),
                            format!("{pad}{b_line}"),
                        ));
                    }
                } else {
                    let pad = " ".repeat(insert_col);
                    extra_lines.push('\n');
                    extra_lines.push_str(&pad);
                    extra_lines.push_str(b_line);
                }
            }

            if !extra_lines.is_empty() {
                let last_line = len_lines.saturating_sub(1);
                let last_len = buffer.line_grapheme_len(last_line);
                edits.push(Edit::insert(
                    Position::new(last_line, last_len),
                    extra_lines,
                ));
            }

            let after = Position::new(pos.line, insert_col);
            if !edits.is_empty() {
                let tx = Transaction::new(edits, pos, after).with_description("put blockwise");
                let new_pos = buffer.apply(tx)?;
                cursor.pos = buffer.clamp_position(new_pos, false);
            }
        }
    }

    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    if record_repeat {
        engine.last_change = Some(RepeatableChange::Put {
            before,
            count,
            register,
        });
    }
    Ok(ModalOutcome::Handled)
}

fn execute_visual_put(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    anchor: Option<Position>,
    kind: VisualKind,
    register: Register,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    let Some(content) = engine.registers.read(register).cloned() else {
        return Ok(ModalOutcome::Noop);
    };

    let orig_pos = buffer.clamp_position(cursor.pos, false);
    let anchor = buffer.clamp_position(anchor.unwrap_or(orig_pos), false);
    let (start, end_incl) = if anchor <= orig_pos {
        (anchor, orig_pos)
    } else {
        (orig_pos, anchor)
    };

    let (range, replaced_kind) = match kind {
        VisualKind::Line => {
            let end_len = buffer.line_grapheme_len(end_incl.line);
            (
                Range::new(
                    Position::new(start.line, 0),
                    Position::new(end_incl.line, end_len),
                ),
                RegisterKind::Linewise,
            )
        }
        VisualKind::Char | VisualKind::Block => {
            let end_len = buffer.line_grapheme_len(end_incl.line);
            (
                Range::new(
                    start,
                    Position::new(end_incl.line, (end_incl.col_grapheme + 1).min(end_len)),
                ),
                RegisterKind::Charwise,
            )
        }
    };

    let overwritten = buffer.slice_range(range);
    let after = cursor_after_charwise_insert(range.start, &content.text);
    let tx = Transaction::single(Edit::replace(range, content.text), orig_pos, after)
        .with_description("visual put");
    let new_pos = buffer.apply(tx)?;

    if register != Register::BlackHole {
        engine.registers.write(
            Register::Unnamed,
            RegisterContent::new(overwritten, replaced_kind),
            false,
        );
    }

    cursor.pos = buffer.clamp_position(new_pos, false);
    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
    Ok(ModalOutcome::Handled)
}

fn execute_join_lines(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    count: usize,
    tabstop: usize,
    record_repeat: bool,
) -> Result<ModalOutcome, ModalError> {
    let last_line = buffer.len_lines().saturating_sub(1);
    let pos = buffer.clamp_position(cursor.pos, false);
    let lines_to_join = count.max(2);
    let end_line = pos.line.saturating_add(lines_to_join - 1).min(last_line);

    if end_line == pos.line {
        return Ok(ModalOutcome::Noop);
    }

    let mut joined = buffer.line_text(pos.line).unwrap_or_default();
    let mut join_col = line_graphemes(&joined).len();

    for line in (pos.line + 1)..=end_line {
        let next = buffer.line_text(line).unwrap_or_default();
        let trimmed = next.trim_start_matches([' ', '\t']);
        join_col = line_graphemes(&joined).len();
        if !joined.is_empty() && !joined.ends_with([' ', '\t']) && !trimmed.is_empty() {
            joined.push(' ');
        }
        joined.push_str(trimmed);
    }

    let end_len = buffer.line_grapheme_len(end_line);
    let range = Range::new(Position::new(pos.line, 0), Position::new(end_line, end_len));
    let after = Position::new(pos.line, join_col);

    let tx = Transaction::single(Edit::replace(range, joined), pos, after)
        .with_description("join lines");
    let new_pos = buffer.apply(tx)?;
    cursor.pos = buffer.clamp_position(new_pos, false);
    cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);

    if record_repeat {
        engine.last_change = Some(RepeatableChange::JoinLines { count });
    }
    Ok(ModalOutcome::Handled)
}

fn execute_undo(
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    count: usize,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    let count = count.max(1);
    let mut last_pos = None;
    for _ in 0..count {
        if let Some(pos) = buffer.undo() {
            last_pos = Some(pos);
        } else {
            break;
        }
    }

    if let Some(pos) = last_pos {
        cursor.pos = buffer.clamp_position(pos, false);
        cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
        Ok(ModalOutcome::Handled)
    } else {
        Ok(ModalOutcome::StatusMessage(String::from(
            "Already at oldest change",
        )))
    }
}

fn execute_redo(
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    count: usize,
    tabstop: usize,
) -> Result<ModalOutcome, ModalError> {
    let count = count.max(1);
    let mut last_pos = None;
    for _ in 0..count {
        if let Some(pos) = buffer.redo() {
            last_pos = Some(pos);
        } else {
            break;
        }
    }

    if let Some(pos) = last_pos {
        cursor.pos = buffer.clamp_position(pos, false);
        cursor.desired_col = buffer.visual_col(cursor.pos, tabstop);
        Ok(ModalOutcome::Handled)
    } else {
        Ok(ModalOutcome::StatusMessage(String::from(
            "Already at newest change",
        )))
    }
}

fn execute_dot_repeat(
    engine: &mut ModalEngine,
    buffer: &mut Buffer,
    cursor: &mut Cursor,
    override_count: Option<usize>,
    viewport: ViewportContext,
) -> Result<ModalOutcome, ModalError> {
    let Some(change) = engine.last_change.clone() else {
        return Ok(ModalOutcome::Noop);
    };
    let tabstop = viewport.tabstop.max(1);

    match change {
        RepeatableChange::Operate {
            operator,
            target,
            count,
            register,
            visual_shape,
        } => {
            let eff_count = override_count.unwrap_or(count).max(1);
            let outcome = execute_operate(
                engine,
                buffer,
                cursor,
                operator,
                target,
                eff_count,
                register,
                viewport,
                visual_shape,
                false,
            )?;
            if override_count.is_some() {
                engine.last_change = Some(RepeatableChange::Operate {
                    operator,
                    target,
                    count: eff_count,
                    register,
                    visual_shape,
                });
            }
            Ok(outcome)
        }
        RepeatableChange::Insert { trigger, ops } => {
            let saved_change = RepeatableChange::Insert {
                trigger: match (&trigger, override_count) {
                    (
                        InsertTrigger::EnterInsert {
                            entry,
                            count: _,
                            register,
                        },
                        Some(c),
                    ) => InsertTrigger::EnterInsert {
                        entry: *entry,
                        count: c.max(1),
                        register: *register,
                    },
                    (
                        InsertTrigger::Change {
                            target,
                            count: _,
                            register,
                            visual_shape,
                        },
                        Some(c),
                    ) => InsertTrigger::Change {
                        target: *target,
                        count: c.max(1),
                        register: *register,
                        visual_shape: *visual_shape,
                    },
                    _ => trigger.clone(),
                },
                ops: ops.clone(),
            };

            let outcome = match trigger {
                InsertTrigger::EnterInsert {
                    entry,
                    count,
                    register,
                } => {
                    let eff_count = override_count.unwrap_or(count).max(1);
                    execute_enter_insert(
                        engine, buffer, cursor, entry, eff_count, register, viewport,
                    )?
                }
                InsertTrigger::Change {
                    target,
                    count,
                    register,
                    visual_shape,
                } => {
                    let eff_count = override_count.unwrap_or(count).max(1);
                    let res = execute_operate(
                        engine,
                        buffer,
                        cursor,
                        Operator::Change,
                        target,
                        eff_count,
                        register,
                        viewport,
                        visual_shape,
                        false,
                    )?;
                    if engine.mode != Mode::Insert {
                        return Ok(res);
                    }
                    res
                }
            };

            for &op in &ops {
                let _ = execute_insert_op(engine, buffer, cursor, op, tabstop)?;
            }
            let _ = execute_exit_to_normal(engine, buffer, cursor, tabstop)?;
            engine.last_change = Some(saved_change);
            Ok(outcome)
        }
        RepeatableChange::ReplaceSession { ops } => {
            let pos = buffer.clamp_position(cursor.pos, false);
            cursor.pos = pos;
            engine.mode = Mode::Replace;
            engine.replace_session = Some(ReplaceSession {
                overwritten: Vec::new(),
                ops: Vec::new(),
                undo_window: UndoWindow::new(pos),
            });
            for &op in &ops {
                match op {
                    InsertOp::Char(ch) => {
                        let _ = execute_replace_mode_char(engine, buffer, cursor, ch, tabstop)?;
                    }
                    other => {
                        let _ = execute_insert_op(engine, buffer, cursor, other, tabstop)?;
                    }
                }
            }
            let _ = execute_exit_to_normal(engine, buffer, cursor, tabstop)?;
            engine.last_change = Some(RepeatableChange::ReplaceSession { ops });
            Ok(ModalOutcome::Handled)
        }
        RepeatableChange::ReplaceChar { ch, count } => {
            let eff_count = override_count.unwrap_or(count).max(1);
            let outcome =
                execute_normal_replace_char(engine, buffer, cursor, ch, eff_count, tabstop, false)?;
            if override_count.is_some() {
                engine.last_change = Some(RepeatableChange::ReplaceChar {
                    ch,
                    count: eff_count,
                });
            }
            Ok(outcome)
        }
        RepeatableChange::DeleteChar {
            before,
            count,
            register,
        } => {
            let eff_count = override_count.unwrap_or(count).max(1);
            let outcome = execute_delete_char(
                engine, buffer, cursor, before, eff_count, register, tabstop, false,
            )?;
            if override_count.is_some() {
                engine.last_change = Some(RepeatableChange::DeleteChar {
                    before,
                    count: eff_count,
                    register,
                });
            }
            Ok(outcome)
        }
        RepeatableChange::ToggleCaseChar { count } => {
            let eff_count = override_count.unwrap_or(count).max(1);
            let outcome =
                execute_toggle_case_char(engine, buffer, cursor, eff_count, tabstop, false)?;
            if override_count.is_some() {
                engine.last_change = Some(RepeatableChange::ToggleCaseChar { count: eff_count });
            }
            Ok(outcome)
        }
        RepeatableChange::Put {
            before,
            count,
            register,
        } => {
            let eff_count = override_count.unwrap_or(count).max(1);
            let outcome = execute_put(
                engine, buffer, cursor, before, eff_count, register, tabstop, false,
            )?;
            if override_count.is_some() {
                engine.last_change = Some(RepeatableChange::Put {
                    before,
                    count: eff_count,
                    register,
                });
            }
            Ok(outcome)
        }
        RepeatableChange::JoinLines { count } => {
            let eff_count = override_count.unwrap_or(count).max(1);
            let outcome = execute_join_lines(engine, buffer, cursor, eff_count, tabstop, false)?;
            if override_count.is_some() {
                engine.last_change = Some(RepeatableChange::JoinLines { count: eff_count });
            }
            Ok(outcome)
        }
    }
}

fn write_register(
    engine: &mut ModalEngine,
    register: Register,
    content: RegisterContent,
    is_yank: bool,
) -> ModalOutcome {
    let clipboard_text = (register == Register::SystemClipboard).then(|| content.text.clone());
    engine.registers.write(register, content, is_yank);
    if let Some(text) = clipboard_text {
        ModalOutcome::ClipboardWrite(text)
    } else {
        ModalOutcome::Handled
    }
}

fn extract_lines_text(buffer: &Buffer, start_line: usize, end_line: usize) -> String {
    let mut out = String::new();
    for line in start_line..=end_line {
        if line > start_line {
            out.push('\n');
        }
        if let Some(text) = buffer.line_text(line) {
            out.push_str(&text);
        }
    }
    out
}

fn transform_case(text: &str, operator: Operator) -> String {
    match operator {
        Operator::Uppercase => text.to_uppercase(),
        Operator::Lowercase => text.to_lowercase(),
        Operator::ToggleCase => {
            let mut out = String::with_capacity(text.len());
            for ch in text.chars() {
                if ch.is_uppercase() {
                    for lower in ch.to_lowercase() {
                        out.push(lower);
                    }
                } else if ch.is_lowercase() {
                    for upper in ch.to_uppercase() {
                        out.push(upper);
                    }
                } else {
                    out.push(ch);
                }
            }
            out
        }
        _ => text.to_string(),
    }
}

fn span_to_lines(span: OperatorSpan) -> (usize, usize) {
    match span {
        OperatorSpan::Linewise {
            start_line,
            end_line,
        } => (start_line, end_line),
        OperatorSpan::Charwise(range) => {
            let norm = range.normalized();
            let end_line = if norm.end.line > norm.start.line && norm.end.col_grapheme == 0 {
                norm.end.line - 1
            } else {
                norm.end.line
            };
            (norm.start.line, end_line)
        }
    }
}

fn cursor_after_charwise_insert(insert_pos: Position, text: &str) -> Position {
    if text.is_empty() {
        return insert_pos;
    }
    let newline_count = text.bytes().filter(|&b| b == b'\n').count();
    if newline_count == 0 {
        let count = line_graphemes(text).len();
        Position::new(
            insert_pos.line,
            insert_pos.col_grapheme + count.saturating_sub(1),
        )
    } else {
        let last_segment = text.rsplit('\n').next().unwrap_or("");
        let count = line_graphemes(last_segment).len();
        Position::new(insert_pos.line + newline_count, count.saturating_sub(1))
    }
}

fn selection_kind_to_visual(kind: SelectionKind) -> VisualKind {
    match kind {
        SelectionKind::Char => VisualKind::Char,
        SelectionKind::Line => VisualKind::Line,
        SelectionKind::Block => VisualKind::Block,
    }
}
