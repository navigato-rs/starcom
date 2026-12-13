//! Visible-row terminal painting and local selection. No TextEdit, no widget per
//! cell, and no path from GUI input to the remote application in this increment.

use alacritty_terminal::{grid::Dimensions, index, selection, term, vte::ansi};

use crate::{input, snapshot};

use super::{gesture, grid, layout};

const BACKGROUND: egui::Color32 = egui::Color32::from_rgb(18, 21, 26);
const FOREGROUND: egui::Color32 = egui::Color32::from_rgb(214, 220, 229);

/// Keyboard-focus id for a pane. The white border and key translation both
/// use this; they must stay the same widget egui's focus graph knows about.
pub(crate) fn focus_id(generation: u64, pane: tmuxctl::PaneId) -> egui::Id {
    egui::Id::new(("terminal", generation, pane.0))
}

fn scroll_id(generation: u64, pane: tmuxctl::PaneId) -> egui::Id {
    egui::Id::new(("starcom-scroll", generation, pane.0))
}

/// Font cell size used both to paint and to tell tmux the client size.
pub(crate) fn cell_metrics(ui: &mut egui::Ui, font_size: f32) -> (f32, f32) {
    let font = egui::FontId::monospace(font_size);
    ui.fonts_mut(|fonts| {
        (
            fonts.glyph_width(&font, 'M'),
            fonts.row_height(&font).ceil() + 2.0,
        )
    })
}

pub struct PaneUi {
    pub rect: egui::Rect,
    pub painted_rows: usize,
    /// Points of leftover wheel (egui smoothing after a notch) not yet a tick.
    remainder: f32,
    /// Sub-row remainder so a trackpad does not snap to whole history lines.
    scroll_frac: f32,
    /// True while the viewport is pinned to the live tip.
    stuck: bool,
    /// Pointer gesture state machine: turns per-frame egui signals into one
    /// link-copy / app-click / local-selection decision.
    pointer: gesture::Pointer,
    /// Glyph quads for this pane's cells, kept across frames.
    glyphs: grid::Glyphs,
}

impl Default for PaneUi {
    fn default() -> Self {
        Self {
            rect: egui::Rect::NOTHING,
            painted_rows: 0,
            remainder: 0.0,
            scroll_frac: 0.0,
            stuck: true,
            pointer: gesture::Pointer::default(),
            glyphs: grid::Glyphs::default(),
        }
    }
}

/// One application-wheel tick. Smaller than a local history line so the first
/// trackpad fragment is not held until 40 points have piled up.
const WHEEL_LINE: f32 = 20.0;

fn at_live_tip(scroll_y: f32, content_height: f32, view_height: f32) -> bool {
    let max_off = (content_height - view_height).max(0.0);
    max_off <= 1.0 || scroll_y >= max_off - 1.0
}

/// Pixel offset of a history viewport. `display_offset` 0 is the live tip.
fn scroll_origin(history: usize, display_offset: usize, row_height: f32, frac: f32) -> f32 {
    history.saturating_sub(display_offset) as f32 * row_height + frac
}

/// Offset that shows the last `view_height` of the buffer. The content height
/// itself is past the last row; show_rows uses the offset before egui clamps,
/// so that paints into empty space (blank panes with a sliver of the prompt).
fn tip_origin(total_rows: usize, row_height: f32, view_height: f32, fit: TipFit) -> f32 {
    let overflow = (total_rows as f32 * row_height - view_height).max(0.0);
    if fit == TipFit::Bottom || row_height <= 0.0 {
        return overflow;
    }
    // Round up to a whole row, so the top row is not cut in half; the
    // leftover sliver is blank space under the last row. The small tolerance
    // keeps float error from hiding one more row when the view is an exact
    // number of rows. show_rows clamps afterwards, so the offset may pass
    // the clamp by less than one row.
    (overflow / row_height - 0.01).ceil().max(0.0) * row_height
}

/// How a pane at its live tip lines up when it is shorter than the screen.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum TipFit {
    /// The last row sits on the bottom edge, as in any terminal.
    Bottom,
    /// Local chrome (the notes editor) covers rows tmux still counts: hide
    /// whole rows at the top instead of cutting the top row in half.
    WholeRows,
}

struct HistoryViewport {
    stuck: bool,
    frac: f32,
    offset: usize,
}

fn history_viewport(
    scroll_y: f32,
    content_height: f32,
    view_height: f32,
    row_height: f32,
    history: usize,
    was_stuck: bool,
    user_scrolled: bool,
) -> HistoryViewport {
    if at_live_tip(scroll_y, content_height, view_height) {
        return HistoryViewport {
            stuck: true,
            frac: 0.0,
            offset: 0,
        };
    }
    // A stuck pane whose offset jumped to 0 is a lost ScrollArea state, not a
    // user scroll to the oldest line. Treating it as the latter locks the view
    // on blank history after a reconnect (empty frozen panes).
    if was_stuck && scroll_y <= 1.0 {
        return HistoryViewport {
            stuck: true,
            frac: 0.0,
            offset: 0,
        };
    }
    // OpenTUI apps erase then redraw. Content height jumps, egui keeps the old
    // offset for a frame, and that looks like a user scroll into the blank
    // erase. Stay on the live tip unless the wheel actually moved.
    if was_stuck && !user_scrolled {
        return HistoryViewport {
            stuck: true,
            frac: 0.0,
            offset: 0,
        };
    }
    let whole = (scroll_y / row_height).floor() as usize;
    HistoryViewport {
        stuck: false,
        frac: (scroll_y - whole as f32 * row_height).clamp(0.0, row_height),
        offset: history.saturating_sub(whole),
    }
}

fn screen_cell(
    position: egui::Pos2,
    content: egui::Rect,
    cell_width: f32,
    row_height: f32,
    columns: usize,
    rows: usize,
    row_origin: i64,
) -> (usize, usize) {
    let column = ((position.x - content.left()) / cell_width)
        .floor()
        .clamp(0.0, columns.saturating_sub(1) as f32) as usize;
    let visible = ((position.y - content.top()) / row_height).floor() as i64;
    let row = (visible + row_origin).clamp(0, rows.saturating_sub(1) as i64) as usize;
    (column, row)
}

fn wheel_ticks(remainder: &mut f32, delta: f32) -> i32 {
    // Turning the other way starts over: what is left from one direction
    // must not swallow a notch in the other.
    if *remainder * delta < 0.0 {
        *remainder = 0.0;
    }
    *remainder += delta;
    let ticks = (*remainder / WHEEL_LINE) as i32;
    let ticks = ticks.clamp(-8, 8);
    *remainder -= ticks as f32 * WHEEL_LINE;
    ticks
}

/// High-resolution wheels report fractions of a line per event. Rounding each
/// one lost quarter lines entirely and turned half lines into whole ones, so
/// every unit feeds the same accumulator.
fn unit_wheel_ticks(remainder: &mut f32, unit: egui::MouseWheelUnit, delta: f32) -> i32 {
    let points = match unit {
        egui::MouseWheelUnit::Point => delta,
        egui::MouseWheelUnit::Line => delta * WHEEL_LINE,
        egui::MouseWheelUnit::Page => delta * 8.0 * WHEEL_LINE,
    };
    wheel_ticks(remainder, points)
}

/// One mouse-wheel notch is one remote tick. `smooth_scroll_delta` alone
/// undershoots discrete wheels (a notch is often < `WHEEL_LINE` points).
fn app_wheel_ticks(ui: &egui::Ui, remainder: &mut f32) -> i32 {
    let mut ticks = 0_i32;
    ui.input(|input| {
        for event in &input.events {
            let egui::Event::MouseWheel {
                unit,
                delta,
                modifiers,
                ..
            } = event
            else {
                continue;
            };
            if modifiers.shift {
                continue;
            }
            ticks += unit_wheel_ticks(remainder, *unit, delta.y);
        }
    });
    ticks.clamp(-8, 8)
}

fn terminal_scroll_source(to_app: bool) -> egui::scroll_area::ScrollSource {
    if to_app {
        // Application wheel handling and the local scrollbar are independent.
        // Codex/Grok can own wheel events without disabling history-thumb drag.
        egui::scroll_area::ScrollSource::SCROLL_BAR
    } else {
        egui::scroll_area::ScrollSource::SCROLL_BAR | egui::scroll_area::ScrollSource::MOUSE_WHEEL
    }
}

fn vertical_scrollbar_rect(outer: egui::Rect, width: f32) -> egui::Rect {
    outer.with_min_x((outer.right() - width).max(outer.left()))
}

/// Pointer primary click only. [`egui::Response::clicked`] is also true for
/// Space and Enter on a focused click-sense widget, which would inject mouse
/// CSI into the remote application instead of those keys.
fn pointer_primary_click(response: &egui::Response) -> bool {
    response.clicked_by(egui::PointerButton::Primary)
}

fn terminal_interact_rect(
    content: egui::Rect,
    clip: egui::Rect,
    floating_scrollbar: Option<egui::Rect>,
) -> egui::Rect {
    let mut interact = content.intersect(clip);
    if let Some(scrollbar) = floating_scrollbar {
        interact.max.x = interact.max.x.min(scrollbar.left()).max(interact.min.x);
    }
    interact
}

impl PaneUi {
    /// A snapshot replace rebuilds the Alacritty model at offset 0. If the
    /// previous model was scrolled, stay unstuck so the copied offset paints.
    #[cfg(test)]
    pub(crate) fn keep_history_viewport(&mut self, offset: usize) {
        if offset > 0 {
            self.stuck = false;
        }
    }

    /// Layout rebuilds keep stuck/offset. Pixel and wheel remainders belong to
    /// the old geometry and must not carry momentum into a split or resize.
    pub(crate) fn on_layout_rebuild(&mut self) {
        self.remainder = 0.0;
        self.scroll_frac = 0.0;
    }

    /// Keyboard input and paste snap the viewport to the live tip, like a
    /// conventional terminal. The wheel does not.
    pub(crate) fn follow_live_tip(&mut self) {
        self.stuck = true;
        self.scroll_frac = 0.0;
    }

    #[cfg(test)]
    pub(crate) fn is_stuck(&self) -> bool {
        self.stuck
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        pane: &mut snapshot::Pane,
        generation: u64,
        font_size: f32,
        focused: &mut Option<tmuxctl::PaneId>,
        notice: &mut Option<String>,
        notice_until: &mut Option<std::time::Instant>,
        controls: bool,
        can_kill: bool,
        can_move_to_session: bool,
        neighbors: layout::Neighbors,
        zoomed: bool,
        frozen: bool,
        fit: TipFit,
    ) -> Vec<input::Action> {
        self.rect = rect;
        self.painted_rows = 0;
        let pane_id = pane.state.pane;
        let id = focus_id(generation, pane_id);
        if rect.width() < 16.0 || rect.height() < 40.0 {
            if *focused == Some(pane_id) {
                *focused = None;
            }
            return Vec::new();
        }
        let mut events = Vec::new();
        // The white border is keyboard focus, not a sticky selection.
        let active = ui.ctx().memory(|memory| memory.has_focus(id));
        if active {
            *focused = Some(pane_id);
        } else if *focused == Some(pane_id) {
            *focused = None;
        }
        let border = if active {
            ui.visuals().selection.stroke.color
        } else {
            ui.visuals().widgets.noninteractive.bg_stroke.color
        };
        ui.painter().rect_filled(rect, 3.0, BACKGROUND);
        ui.painter().rect_stroke(
            rect,
            3.0,
            egui::Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt(("pane-scope", pane_id.0))
                .max_rect(rect.shrink(4.0)),
            |ui| {
                ui.set_clip_rect(rect.shrink(1.0).intersect(ui.clip_rect()));
                ui.set_min_size(rect.shrink(4.0).size());
                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                // Paint tmux's grid at the real font cell size. Never locally
                // reflow it: Alacritty resize is not tmux resize, and that is
                // what scrambled shells after a font-size or window change.
                let columns = pane.terminal.size().columns();
                let screen_rows = pane.terminal.size().rows();
                let font = egui::FontId::monospace(font_size);
                let (cell_width, row_height) = cell_metrics(ui, font_size);
                let history = pane.terminal.model().grid().history_size();
                let total_rows = pane.terminal.model().grid().total_lines();
                let display = pane.terminal.history_offset();
                let rows = &mut self.painted_rows;
                let remainder = &mut self.remainder;
                let pointer = &mut self.pointer;
                let glyphs = &mut self.glyphs;
                let mouse = pane.reports_mouse();
                let wants_wheel = pane.wants_wheel();
                let sgr_mouse = pane.sgr_mouse();
                let shift_scroll = ui.input(|input| input.modifiers.shift);
                let to_app = wants_wheel && !shift_scroll;
                let scroll_outer = ui.available_rect_before_wrap();
                let scroll_style = ui.spacing().scroll;
                let scrollable = total_rows as f32 * row_height > scroll_outer.height() + 1.0;
                let scrollbar = scrollable
                    .then(|| vertical_scrollbar_rect(scroll_outer, scroll_style.bar_width));
                let scrollbar_scrolled = scrollbar.is_some_and(|bar| {
                    ui.input(|input| {
                        input.pointer.primary_down()
                            && input
                                .pointer
                                .press_origin()
                                .is_some_and(|origin| bar.contains(origin))
                    })
                });
                // Sample the wheel before the ScrollArea runs: it zeroes
                // smooth_scroll_delta the instant it consumes a notch, so
                // reading it after show_rows always saw zero. That made a
                // stuck pane treat every real wheel scroll as an OpenTUI
                // content-height jump and snap straight back to the live tip,
                // i.e. local history scrolling looked completely dead.
                let user_scrolled = scrollbar_scrolled
                    || !to_app && ui.input(|input| input.smooth_scroll_delta.y.abs() > 0.1);
                // Follow the live tip with content-minus-view, not the content
                // height: show_rows applies the offset before clamp, and an
                // offset at the content height sits past the last row. Once
                // the user has scrolled up, Alacritty's display_offset is
                // the lock. Default ScrollArea offset is 0 (oldest history).
                let mut area = egui::ScrollArea::vertical()
                    // A split replaces pane geometry. Reusing egui's stored
                    // offset/velocity can overshoot the rebuilt terminal;
                    // history position itself is restored explicitly below.
                    .id_salt(scroll_id(generation, pane_id))
                    .auto_shrink([false, false])
                    .stick_to_bottom(self.stuck)
                    // Dragging contents is local selection, never a pan. The
                    // scrollbar stays local even when wheel belongs to the app.
                    .scroll_source(terminal_scroll_source(to_app));
                let tip = tip_origin(total_rows, row_height, ui.available_height(), fit);
                if self.stuck {
                    area = area.vertical_scroll_offset(tip);
                } else {
                    area = area.vertical_scroll_offset(
                        scroll_origin(history, display, row_height, self.scroll_frac).min(tip),
                    );
                }
                let output = area.show_rows(ui, row_height, total_rows, |ui, range| {
                    *rows = range.len();
                    let (_, content) = ui.allocate_space(egui::vec2(
                        columns as f32 * cell_width,
                        range.len() as f32 * row_height,
                    ));
                    let floating_scrollbar = (scroll_style.floating && scrollable)
                        .then(|| vertical_scrollbar_rect(ui.clip_rect(), scroll_style.bar_width));
                    let interact =
                        terminal_interact_rect(content, ui.clip_rect(), floating_scrollbar);
                    let row_origin = range.start as i64 - history as i64;
                    let response = ui
                        .interact(interact, id, egui::Sense::click_and_drag())
                        .on_hover_cursor(egui::CursorIcon::Text);
                    let point_at = |position: egui::Pos2| {
                        let row = (range.start as isize
                            + ((position.y - content.top()) / row_height).floor() as isize)
                            .clamp(0, total_rows as isize - 1)
                            as usize;
                        let x = ((position.x - content.left()) / cell_width)
                            .clamp(0.0, columns as f32 - 0.001);
                        (
                            index::Point::new(
                                index::Line(row as i32 - history as i32),
                                index::Column(x as usize),
                            ),
                            if x.fract() < 0.5 {
                                index::Side::Left
                            } else {
                                index::Side::Right
                            },
                        )
                    };
                    if pointer_primary_click(&response)
                        || response.drag_started()
                        || response.secondary_clicked()
                    {
                        *focused = Some(pane_id);
                        response.request_focus();
                    }
                    if response.has_focus() {
                        // Last-frame filter is what begin_pass consults, so
                        // this has to be set every frame we hold focus.
                        // Otherwise ArrowUp walks to Paste and Tab/Escape
                        // leave the remote application.
                        ui.ctx().memory_mut(|memory| {
                            memory.set_focus_lock_filter(
                                id,
                                egui::EventFilter {
                                    tab: true,
                                    horizontal_arrows: true,
                                    vertical_arrows: true,
                                    escape: true,
                                },
                            );
                        });
                    }
                    if pointer_primary_click(&response) {
                        events.push(input::Action::SelectPane);
                    }
                    let pointer_in_pane =
                        response.contains_pointer() || ui.rect_contains_pointer(interact);
                    if to_app && pointer_in_pane {
                        let ticks = app_wheel_ticks(ui, remainder);
                        if ticks != 0 {
                            let up = ticks > 0;
                            let n = ticks.unsigned_abs();
                            // Only CSI mouse-wheel, never synthesized keys.
                            let (column, row) = response
                                .hover_pos()
                                .map(|position| {
                                    screen_cell(
                                        position,
                                        content,
                                        cell_width,
                                        row_height,
                                        columns,
                                        screen_rows,
                                        row_origin,
                                    )
                                })
                                .unwrap_or((0, 0));
                            for _ in 0..n {
                                events.push(input::Action::Bytes(input::mouse_wheel_bytes(
                                    up, column, row, sgr_mouse,
                                )));
                            }
                        }
                        if remainder.abs() >= WHEEL_LINE {
                            ui.ctx().request_repaint();
                        }
                        ui.ctx().input_mut(|input| {
                            input.smooth_scroll_delta.y = 0.0;
                        });
                    } else if !pointer_in_pane {
                        *remainder = 0.0;
                    }
                    let unmodified = ui.input(|input| {
                        let modifiers = input.modifiers;
                        !modifiers.shift && !modifiers.ctrl && !modifiers.alt && !modifiers.command
                    });
                    // `press_origin` is cleared on the release frame, so it
                    // cannot distinguish a tap from a drag after the pointer
                    // is up. Fall back to the current pointer for that frame.
                    let origin_pos = ui
                        .input(|input| input.pointer.press_origin())
                        .or_else(|| response.interact_pointer_pos())
                        .or_else(|| ui.input(|input| input.pointer.latest_pos()))
                        .or_else(|| response.hover_pos());
                    let pointer_pos = response
                        .interact_pointer_pos()
                        .or_else(|| ui.input(|input| input.pointer.latest_pos()))
                        .or_else(|| response.hover_pos())
                        .or(origin_pos);
                    // Hover feedback: a link cell shows a hand and its target.
                    if let Some(pos) = response.hover_pos() {
                        let (point, _) = point_at(pos);
                        if let Some(uri) = pane.terminal.link_destination(point) {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            response.clone().on_hover_text(uri);
                        }
                    }
                    // Snapshot the selection before this frame mutates it: the
                    // forward-vs-copy split and the drag-release copy both key
                    // off whether a drag actually produced text. The range
                    // exists exactly when the text would, without building it.
                    let has_selection = pane.terminal.selection_range().is_some();
                    let origin_point = origin_pos.map(point_at);
                    let pointer_point = pointer_pos.map(point_at);
                    let click = if response.triple_clicked() {
                        Some(gesture::Click::Triple)
                    } else if response.double_clicked() {
                        Some(gesture::Click::Double)
                    } else if pointer_primary_click(&response) {
                        Some(gesture::Click::Single)
                    } else {
                        None
                    };
                    // drag_started also reports as dragging, so it wins; a stop
                    // frame no longer reports as dragging.
                    let drag = if response.drag_started() {
                        Some(gesture::DragPhase::Start)
                    } else if response.drag_stopped() {
                        Some(gesture::DragPhase::Stop)
                    } else if response.dragged() {
                        Some(gesture::DragPhase::Continue)
                    } else {
                        None
                    };
                    let primary_pressed = response.is_pointer_button_down_on()
                        && ui.input(|input| input.pointer.primary_pressed());
                    // Finding a link reads the row and its wrapped neighbours;
                    // only a gesture's first frame asks.
                    let link_at_origin = gesture::first_frame(primary_pressed, click, drag)
                        && origin_point
                            .map(|(point, _)| point)
                            .and_then(|point| pane.terminal.link_destination(point))
                            .is_some();
                    let outcome = pointer.update(gesture::Signals {
                        unmodified,
                        primary_pressed,
                        primary_down: ui.input(|input| input.pointer.primary_down()),
                        click,
                        drag,
                        link_at_origin,
                        has_selection,
                        mouse_app: !frozen && mouse,
                    });
                    // Send a paired press+release to the application at a cell.
                    let mut forward_click = |position: egui::Pos2| {
                        let (column, row) = screen_cell(
                            position,
                            content,
                            cell_width,
                            row_height,
                            columns,
                            screen_rows,
                            row_origin,
                        );
                        events.push(input::Action::Bytes(input::mouse_click_bytes(
                            true, column, row, sgr_mouse,
                        )));
                        events.push(input::Action::Bytes(input::mouse_click_bytes(
                            false, column, row, sgr_mouse,
                        )));
                    };
                    let mut extend_drag = false;
                    match outcome {
                        gesture::Outcome::Idle => {}
                        gesture::Outcome::CopyLink => {
                            if let Some(uri) = origin_point
                                .and_then(|(point, _)| pane.terminal.link_destination(point))
                            {
                                copy(ui.ctx(), uri, notice, notice_until, "Link copied!");
                            }
                            pane.terminal.clear_selection();
                            pane.terminal.hold_output(false);
                        }
                        gesture::Outcome::Click { forward_to_app } => {
                            pane.terminal.clear_selection();
                            pane.terminal.hold_output(false);
                            if forward_to_app && let Some(position) = pointer_pos.or(origin_pos) {
                                forward_click(position);
                            }
                        }
                        gesture::Outcome::SelectWord | gesture::Outcome::SelectLine => {
                            if let Some((point, side)) = pointer_point {
                                let kind = if matches!(outcome, gesture::Outcome::SelectLine) {
                                    selection::SelectionType::Lines
                                } else {
                                    selection::SelectionType::Semantic
                                };
                                pane.terminal.begin_selection(point, side, kind);
                                if let Some(text) = pane.terminal.selected_text() {
                                    copy(ui.ctx(), text, notice, notice_until, "Copied!");
                                    pane.terminal.clear_selection();
                                }
                            }
                        }
                        gesture::Outcome::DragBegin => {
                            pane.terminal.hold_output(true);
                            if let Some((point, side)) = origin_point {
                                pane.terminal.begin_selection(
                                    point,
                                    side,
                                    selection::SelectionType::Simple,
                                );
                            }
                            extend_drag = true;
                        }
                        gesture::Outcome::DragExtend => extend_drag = true,
                        gesture::Outcome::DragEnd { forward_to_app } => {
                            // Nothing above changed the selection this frame.
                            if let Some(text) = pane.terminal.selected_text() {
                                copy(ui.ctx(), text, notice, notice_until, "Copied!");
                                pane.terminal.clear_selection();
                            }
                            pane.terminal.hold_output(false);
                            if forward_to_app && let Some(position) = pointer_pos.or(origin_pos) {
                                forward_click(position);
                            }
                        }
                    }
                    if !ui.input(|input| input.pointer.primary_down()) {
                        pane.terminal.hold_output(false);
                    }
                    if extend_drag
                        && let (Some((point, side)), Some(position)) = (pointer_point, pointer_pos)
                    {
                        pane.terminal.update_selection(point, side);
                        let clip = ui.clip_rect();
                        let delta = if position.y < clip.top() + 12.0 {
                            row_height
                        } else if position.y > clip.bottom() - 12.0 {
                            -row_height
                        } else {
                            0.0
                        };
                        if delta != 0.0 {
                            ui.scroll_with_delta(egui::vec2(0.0, delta));
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(30));
                        }
                    }
                    let model = pane.terminal.model();
                    let selection_range = pane.terminal.selection_range();
                    let grid = model.grid();
                    let clip = ui.clip_rect();
                    let mut cells = grid::Builder::new(ui, glyphs, font.clone(), clip);
                    let mut cluster = String::new();
                    for row in range.clone() {
                        let line = index::Line(row as i32 - history as i32);
                        let y = content.top() + (row - range.start) as f32 * row_height;
                        // Paint backgrounds before glyphs. In particular, a wide
                        // glyph spans its following spacer cell; painting that
                        // spacer afterwards would erase half of the glyph.
                        for column in 0..columns {
                            let cell = &grid[line][index::Column(column)];
                            let point = index::Point::new(line, index::Column(column));
                            let selected = selection_range.is_some_and(|range| {
                                range.contains(point)
                                    || cell.flags.contains(term::cell::Flags::WIDE_CHAR)
                                        && range.contains(index::Point::new(
                                            point.line,
                                            point.column + 1,
                                        ))
                            });
                            let background = if selected {
                                ui.visuals().selection.bg_fill
                            } else {
                                let background = cell_colors(cell, model.colors()).1;
                                if frozen {
                                    freeze(background)
                                } else {
                                    background
                                }
                            };
                            if background != BACKGROUND {
                                cells.fill(
                                    egui::Rect::from_min_size(
                                        egui::pos2(content.left() + column as f32 * cell_width, y),
                                        egui::vec2(cell_width, row_height),
                                    ),
                                    background,
                                );
                            }
                        }
                        for column in 0..columns {
                            let cell = &grid[line][index::Column(column)];
                            if cell.flags.intersects(
                                term::cell::Flags::WIDE_CHAR_SPACER
                                    | term::cell::Flags::LEADING_WIDE_CHAR_SPACER
                                    | term::cell::Flags::HIDDEN,
                            ) {
                                continue;
                            }
                            let style = grid::Style {
                                italics: cell.flags.contains(term::cell::Flags::ITALIC),
                                underline: cell.flags.intersects(term::cell::Flags::ALL_UNDERLINES),
                                strikethrough: cell.flags.contains(term::cell::Flags::STRIKEOUT),
                            };
                            let blank = cell.c.is_control() || cell.c == ' ';
                            let zerowidth = cell.zerowidth().unwrap_or_default();
                            if blank && zerowidth.is_empty() && !style.underline && !style.strikethrough
                            {
                                continue;
                            }
                            cluster.clear();
                            cluster.push(if cell.c.is_control() { ' ' } else { cell.c });
                            cluster.extend(zerowidth);
                            let foreground = {
                                let color = cell_colors(cell, model.colors()).0;
                                if frozen { freeze(color) } else { color }
                            };
                            let width = if cell.flags.contains(term::cell::Flags::WIDE_CHAR) {
                                2.0
                            } else {
                                1.0
                            };
                            // Each cell is positioned on its own column, so a
                            // fallback font's advance cannot move the next one.
                            let span = egui::Rect::from_min_size(
                                egui::pos2(content.left() + column as f32 * cell_width, y),
                                egui::vec2(width * cell_width, row_height),
                            );
                            cells.text(ui, &cluster, span, span, style, foreground);
                        }
                    }
                    let cursor = model.renderable_content().cursor;
                    let row = (cursor.point.line.0 + history as i32) as usize;
                    if !frozen && range.contains(&row) && cursor.shape != ansi::CursorShape::Hidden
                    {
                        let rect = egui::Rect::from_min_size(
                            egui::pos2(
                                content.left() + cursor.point.column.0 as f32 * cell_width,
                                content.top() + (row - range.start) as f32 * row_height,
                            ),
                            egui::vec2(cell_width, row_height),
                        );
                        let stroke = egui::Stroke::new(1.0_f32, FOREGROUND);
                        match cursor.shape {
                            ansi::CursorShape::Beam => {
                                cells.line(rect.left_top(), rect.left_bottom(), stroke);
                            }
                            ansi::CursorShape::Underline => {
                                cells.line(rect.left_bottom(), rect.right_bottom(), stroke);
                            }
                            _ if active => {
                                cells.fill(rect.shrink(0.5), FOREGROUND);
                                let cell = &grid[cursor.point.line][cursor.point.column];
                                if !cell.c.is_control() && cell.c != ' ' {
                                    cluster.clear();
                                    cluster.push(cell.c);
                                    if let Some(chars) = cell.zerowidth() {
                                        cluster.extend(chars);
                                    }
                                    cells.text(
                                        ui,
                                        &cluster,
                                        rect,
                                        clip,
                                        grid::Style::default(),
                                        BACKGROUND,
                                    );
                                }
                            }
                            _ => cells.outline(rect.shrink(0.5), stroke),
                        }
                    }
                    if let Some(batch) = cells.finish() {
                        ui.painter().add(batch);
                    }
                });
                let viewport = history_viewport(
                    output.state.offset.y,
                    output.content_size.y,
                    output.inner_rect.height(),
                    row_height,
                    history,
                    self.stuck,
                    user_scrolled,
                );
                self.stuck = viewport.stuck;
                self.scroll_frac = viewport.frac;
                pane.terminal.scroll_history(viewport.offset);
                let selected = *focused == Some(pane_id);
                let show_icons = controls && selected;
                if show_icons {
                    let size = pane.terminal.size();
                    let alternate = pane.terminal.is_alternate_screen();
                    let mouse = pane.terminal.reports_mouse();
                    let buttons = 2
                        + usize::from(can_move_to_session)
                        + usize::from(can_kill) * 2
                        + neighbors.count();
                    // Pin the first-frame size: egui Area otherwise starts at
                    // Spacing::default_area_size (600px).
                    let bar_width = (8.0 + buttons as f32 * CHROME_BUTTON)
                        .max(104.0)
                        .min((rect.width() - 8.0).max(24.0));
                    // Buttons that do not fit are left out rather than laid
                    // past the bar into the neighbouring pane.
                    let room = ((bar_width - 6.0) / CHROME_BUTTON).floor() as usize;
                    let shown = chrome_buttons(
                        can_kill,
                        can_move_to_session,
                        neighbors,
                        zoomed,
                        room,
                    );
                    let bar_size = egui::vec2(bar_width, 44.0);
                    // Above the terminal, below dialogs (Foreground).
                    egui::Area::new(id.with("chrome"))
                        .order(egui::Order::Middle)
                        .pivot(egui::Align2::RIGHT_TOP)
                        .fixed_pos(egui::pos2(rect.max.x - 4.0, rect.min.y + 4.0))
                        .default_size(bar_size)
                        .constrain_to(rect)
                        .show(ui.ctx(), |ui| {
                            // Area state remembers its previous measured size. Explicitly
                            // constrain both axes so changing from one row to two cannot
                            // inherit the surrounding pane's full available height.
                            ui.set_min_size(bar_size);
                            ui.set_max_size(bar_size);
                            // The status row can still be wider than a very
                            // narrow pane; never paint or click outside it.
                            ui.set_clip_rect(ui.clip_rect().intersect(rect));
                            egui::Frame::NONE
                                .fill(egui::Color32::from_rgba_unmultiplied(16, 18, 22, 220))
                                .corner_radius(5.0)
                                .inner_margin(egui::Margin::symmetric(4, 2))
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    let row_size = egui::vec2(ui.available_width(), 20.0);
                                    ui.allocate_ui_with_layout(
                                        row_size,
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            chrome_icons(ui, &mut events, id, shown);
                                        },
                                    );
                                    ui.allocate_ui_with_layout(
                                        row_size,
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            // Right-to-left insertion keeps the visible order
                                            // as size, A, M beneath the pane controls. Keys
                                            // need no letter: the bar only shows on the
                                            // pane that takes them.
                                            mode_letter(
                                                ui,
                                                'M',
                                                mouse,
                                                "App enabled mouse reporting: wheel and clicks go to it.",
                                                "App did not enable mouse: wheel is local history, drags select.",
                                            );
                                            mode_letter(
                                                ui,
                                                'A',
                                                alternate,
                                                "Alternate screen: the app owns a fullscreen canvas.",
                                                "Primary screen: output accumulates in terminal history.",
                                            );
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{}×{}",
                                                    size.columns(),
                                                    size.rows()
                                                ))
                                                .monospace()
                                                .size(11.0)
                                                .color(egui::Color32::from_gray(168)),
                                            )
                                            .on_hover_text("Pane size in terminal cells");
                                        },
                                    );
                                });
                        });
                }
            },
        );
        events
    }
}

/// Neither state is a fault, so off is grey rather than red.
fn mode_letter(ui: &mut egui::Ui, letter: char, on: bool, on_tip: &str, off_tip: &str) {
    let color = if on {
        egui::Color32::from_rgb(72, 196, 112)
    } else {
        ui.visuals().weak_text_color()
    };
    ui.label(
        egui::RichText::new(letter.to_string())
            .monospace()
            .strong()
            .size(11.0)
            .color(color),
    )
    .on_hover_text(if on { on_tip } else { off_tip });
}

#[derive(Clone, Copy)]
enum ChromeIcon {
    NewSession,
    SplitRight,
    SplitBelow,
    MoveLeft,
    MoveRight,
    MoveUp,
    MoveDown,
    Zoom,
    Restore,
    Close,
}

/// Width of one control: a 22-point button and the 2-point gap after it.
const CHROME_BUTTON: f32 = 24.0;

/// One pane control, and whether the pane keeps keyboard focus after it.
struct ChromeButton {
    icon: ChromeIcon,
    tip: &'static str,
    action: input::Action,
    keep_focus: bool,
}

/// The controls that fit in `room` buttons, in display order (right to
/// left). Zoom goes last of all: a zoomed narrow pane has the width to show
/// the rest.
fn chrome_buttons(
    can_kill: bool,
    can_move_to_session: bool,
    neighbors: layout::Neighbors,
    zoomed: bool,
    room: usize,
) -> Vec<ChromeButton> {
    let button = |icon, tip, action, keep_focus| ChromeButton {
        icon,
        tip,
        action,
        keep_focus,
    };
    // (rank, button): a lower rank is kept first.
    let mut all = Vec::new();
    if can_kill {
        all.push((
            1,
            button(
                ChromeIcon::Close,
                "Close this pane",
                input::Action::KillPane,
                false,
            ),
        ));
    }
    if can_move_to_session {
        all.push((
            4,
            button(
                ChromeIcon::NewSession,
                "Move this pane to a new session tab",
                input::Action::MoveToNewSession,
                false,
            ),
        ));
    }
    if can_kill {
        let (icon, tip) = if zoomed {
            (ChromeIcon::Restore, "Restore pane layout")
        } else {
            (ChromeIcon::Zoom, "Maximize this pane")
        };
        all.push((0, button(icon, tip, input::Action::ZoomPane, true)));
    }
    for (rank, icon, tip, other) in [
        (8, ChromeIcon::MoveDown, "Move down", neighbors.down),
        (7, ChromeIcon::MoveUp, "Move up", neighbors.up),
        (6, ChromeIcon::MoveRight, "Move right", neighbors.right),
        (5, ChromeIcon::MoveLeft, "Move left", neighbors.left),
    ] {
        if let Some(other) = other {
            all.push((
                rank,
                button(icon, tip, input::Action::SwapPane(other), true),
            ));
        }
    }
    all.push((
        3,
        button(
            ChromeIcon::SplitBelow,
            "Split below",
            input::Action::Split(input::Axis::Rows),
            true,
        ),
    ));
    all.push((
        2,
        button(
            ChromeIcon::SplitRight,
            "Split right",
            input::Action::Split(input::Axis::Columns),
            true,
        ),
    ));
    let mut ranks: Vec<u8> = all.iter().map(|&(rank, _)| rank).collect();
    ranks.sort_unstable();
    let cutoff = ranks.get(room).copied();
    all.into_iter()
        .filter(|&(rank, _)| cutoff.is_none_or(|cutoff| rank < cutoff))
        .map(|(_, button)| button)
        .collect()
}

fn chrome_icons(
    ui: &mut egui::Ui,
    events: &mut Vec<input::Action>,
    focus: egui::Id,
    buttons: Vec<ChromeButton>,
) {
    for button in buttons {
        if chrome_button(ui, button.icon, button.tip) {
            events.push(button.action);
            if button.keep_focus {
                ui.ctx().memory_mut(|memory| memory.request_focus(focus));
            }
        }
    }
}

fn chrome_button(ui: &mut egui::Ui, icon: ChromeIcon, tip: &str) -> bool {
    let id = ui.id().with(tip);
    let (_, rect) = ui.allocate_space(egui::vec2(22.0, 20.0));
    let response = ui.interact(rect, id, egui::Sense::CLICK);
    let hovered = response.hovered();
    let fill = if hovered {
        match icon {
            ChromeIcon::Close => egui::Color32::from_rgb(168, 52, 52),
            _ => egui::Color32::from_white_alpha(28),
        }
    } else {
        egui::Color32::TRANSPARENT
    };
    if fill.a() > 0 {
        ui.painter().rect_filled(rect, 4.0, fill);
    }
    let color = if hovered {
        egui::Color32::WHITE
    } else {
        egui::Color32::from_gray(168)
    };
    paint_chrome_icon(
        ui.painter(),
        rect.shrink2(egui::vec2(5.0, 4.5)),
        icon,
        color,
    );
    response.on_hover_text(tip).clicked()
}

fn paint_chrome_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    icon: ChromeIcon,
    color: egui::Color32,
) {
    let stroke = egui::Stroke::new(1.4_f32, color);
    match icon {
        ChromeIcon::NewSession => {
            let body = egui::Rect::from_min_max(
                rect.min + egui::vec2(0.0, 3.0),
                rect.max - egui::vec2(3.0, 0.0),
            );
            painter.rect_stroke(body, 1.0, stroke, egui::StrokeKind::Outside);
            let from = egui::pos2(rect.center().x - 1.0, rect.center().y + 1.0);
            let to = egui::pos2(rect.right(), rect.top());
            painter.line_segment([from, to], stroke);
            painter.line_segment([to, egui::pos2(to.x - 4.0, to.y)], stroke);
            painter.line_segment([to, egui::pos2(to.x, to.y + 4.0)], stroke);
        }
        ChromeIcon::SplitRight => {
            painter.rect_stroke(rect, 1.5, stroke, egui::StrokeKind::Outside);
            let x = rect.center().x;
            painter.line_segment(
                [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                stroke,
            );
        }
        ChromeIcon::SplitBelow => {
            painter.rect_stroke(rect, 1.5, stroke, egui::StrokeKind::Outside);
            let y = rect.center().y;
            painter.line_segment(
                [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
                stroke,
            );
        }
        ChromeIcon::Zoom => {
            painter.rect_stroke(rect.shrink(0.5), 1.5, stroke, egui::StrokeKind::Outside);
        }
        ChromeIcon::Restore => {
            let back = egui::Rect::from_min_max(
                rect.min + egui::vec2(2.0, 0.0),
                rect.max - egui::vec2(0.0, 2.0),
            );
            let front = egui::Rect::from_min_max(
                rect.min + egui::vec2(0.0, 2.0),
                rect.max - egui::vec2(2.0, 0.0),
            );
            painter.rect_stroke(back, 1.0, stroke, egui::StrokeKind::Outside);
            painter.rect_filled(front, 1.0, BACKGROUND);
            painter.rect_stroke(front, 1.0, stroke, egui::StrokeKind::Outside);
        }
        ChromeIcon::Close => {
            let r = rect.shrink(1.0);
            painter.line_segment([r.left_top(), r.right_bottom()], stroke);
            painter.line_segment([r.right_top(), r.left_bottom()], stroke);
        }
        ChromeIcon::MoveLeft => {
            let c = rect.center();
            painter.line_segment(
                [egui::pos2(c.x + 3.0, c.y - 4.5), egui::pos2(c.x - 3.0, c.y)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x - 3.0, c.y), egui::pos2(c.x + 3.0, c.y + 4.5)],
                stroke,
            );
        }
        ChromeIcon::MoveRight => {
            let c = rect.center();
            painter.line_segment(
                [egui::pos2(c.x - 3.0, c.y - 4.5), egui::pos2(c.x + 3.0, c.y)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x + 3.0, c.y), egui::pos2(c.x - 3.0, c.y + 4.5)],
                stroke,
            );
        }
        ChromeIcon::MoveUp => {
            let c = rect.center();
            painter.line_segment(
                [egui::pos2(c.x - 4.5, c.y + 3.0), egui::pos2(c.x, c.y - 3.0)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x, c.y - 3.0), egui::pos2(c.x + 4.5, c.y + 3.0)],
                stroke,
            );
        }
        ChromeIcon::MoveDown => {
            let c = rect.center();
            painter.line_segment(
                [egui::pos2(c.x - 4.5, c.y - 3.0), egui::pos2(c.x, c.y + 3.0)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x, c.y + 3.0), egui::pos2(c.x + 4.5, c.y - 3.0)],
                stroke,
            );
        }
    }
}

pub fn copy(
    ctx: &egui::Context,
    text: String,
    notice: &mut Option<String>,
    notice_until: &mut Option<std::time::Instant>,
    message: &str,
) {
    if text.len() > 1024 * 1024 {
        *notice = Some("Selection exceeds the 1 MiB clipboard limit.".to_owned());
        *notice_until = None;
    } else {
        ctx.copy_text(text);
        *notice = Some(message.to_owned());
        *notice_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
    }
}

fn freeze(color: egui::Color32) -> egui::Color32 {
    let mix = |channel: u8, toward: u8| ((u16::from(channel) * 5 + u16::from(toward)) / 6) as u8;
    egui::Color32::from_rgb(
        mix(color.r(), BACKGROUND.r()),
        mix(color.g(), BACKGROUND.g()),
        mix(color.b(), BACKGROUND.b()),
    )
}

fn cell_colors(
    cell: &term::cell::Cell,
    colors: &term::color::Colors,
) -> (egui::Color32, egui::Color32) {
    let mut foreground = color(cell.fg, colors);
    let mut background = color(cell.bg, colors);
    if cell.flags.contains(term::cell::Flags::BOLD) {
        foreground = match cell.fg {
            ansi::Color::Named(named) if (named as usize) < 8 => {
                indexed(named as usize + 8, colors)
            }
            ansi::Color::Indexed(index) if index < 8 => indexed(usize::from(index) + 8, colors),
            _ => foreground,
        };
    }
    if cell.flags.contains(term::cell::Flags::DIM) {
        foreground = foreground.gamma_multiply(0.65);
    }
    if cell.flags.contains(term::cell::Flags::INVERSE) {
        std::mem::swap(&mut foreground, &mut background);
    }
    (foreground, background)
}

fn color(color: ansi::Color, colors: &term::color::Colors) -> egui::Color32 {
    match color {
        ansi::Color::Spec(rgb) => egui::Color32::from_rgb(rgb.r, rgb.g, rgb.b),
        ansi::Color::Indexed(index) => indexed(usize::from(index), colors),
        ansi::Color::Named(named) => indexed(named as usize, colors),
    }
}

fn indexed(index: usize, colors: &term::color::Colors) -> egui::Color32 {
    if let Some(rgb) = colors[index] {
        return egui::Color32::from_rgb(rgb.r, rgb.g, rgb.b);
    }
    const ANSI: [[u8; 3]; 16] = [
        [30, 34, 42],
        [224, 108, 117],
        [152, 195, 121],
        [229, 192, 123],
        [97, 175, 239],
        [198, 120, 221],
        [86, 182, 194],
        [214, 220, 229],
        [110, 121, 138],
        [239, 134, 143],
        [174, 217, 143],
        [245, 215, 151],
        [129, 194, 249],
        [215, 151, 235],
        [121, 205, 213],
        [244, 246, 250],
    ];
    let rgb = match index {
        0..=15 => ANSI[index],
        16..=231 => {
            let n = index - 16;
            let level = |n| if n == 0 { 0 } else { 55 + n as u8 * 40 };
            [level(n / 36), level(n / 6 % 6), level(n % 6)]
        }
        232..=255 => [8 + (index - 232) as u8 * 10; 3],
        257 => return BACKGROUND,
        268 => return FOREGROUND.gamma_multiply(0.65),
        259..=266 => return indexed(index - 259, colors).gamma_multiply(0.65),
        _ => return FOREGROUND,
    };
    egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indexed_rgb_and_inverse_colors_are_preserved() {
        let colors = term::color::Colors::default();
        assert_eq!(indexed(196, &colors), egui::Color32::from_rgb(255, 0, 0));
        assert_eq!(
            color(ansi::Color::Named(ansi::NamedColor::DimForeground), &colors),
            FOREGROUND.gamma_multiply(0.65)
        );
        let cell = term::cell::Cell {
            fg: ansi::Color::Spec(ansi::Rgb {
                r: 12,
                g: 34,
                b: 56,
            }),
            bg: ansi::Color::Named(ansi::NamedColor::Background),
            flags: term::cell::Flags::INVERSE,
            ..Default::default()
        };
        assert_eq!(
            cell_colors(&cell, &colors),
            (BACKGROUND, egui::Color32::from_rgb(12, 34, 56))
        );
    }

    #[test]
    fn freeze_dims_toward_the_background() {
        let frozen = freeze(egui::Color32::from_rgb(255, 0, 0));
        assert!(frozen.r() > frozen.g(), "hue is kept, only dimmed");
        assert!(frozen.r() < 255);
        assert!(frozen.r() > BACKGROUND.r());
    }

    #[test]
    fn leftover_wheel_accumulates_instead_of_rounding_up() {
        let mut remainder = 0.0;
        assert_eq!(wheel_ticks(&mut remainder, 8.0), 0);
        assert_eq!(wheel_ticks(&mut remainder, 8.0), 0);
        assert_eq!(wheel_ticks(&mut remainder, 8.0), 1);
        assert!(remainder.abs() < 5.0, "{remainder}");
        remainder = 0.0;
        assert_eq!(wheel_ticks(&mut remainder, -20.0), -1);
        assert_eq!(remainder, 0.0);
        assert_eq!(wheel_ticks(&mut remainder, 80.0), 4);
    }

    #[test]
    fn a_narrow_pane_keeps_the_controls_that_fit() {
        let neighbors = layout::Neighbors {
            left: Some(tmuxctl::PaneId(1)),
            right: Some(tmuxctl::PaneId(2)),
            up: None,
            down: Some(tmuxctl::PaneId(3)),
        };
        let tips = |room| -> Vec<&str> {
            chrome_buttons(true, true, neighbors, false, room)
                .iter()
                .map(|button| button.tip)
                .collect()
        };
        assert_eq!(tips(0), Vec::<&str>::new());
        assert_eq!(tips(1), ["Maximize this pane"]);
        assert_eq!(
            tips(3),
            ["Close this pane", "Maximize this pane", "Split right"]
        );
        assert_eq!(tips(8).len(), 8, "everything fits");
        assert_eq!(tips(100), tips(8));
        assert_eq!(
            tips(8),
            [
                "Close this pane",
                "Move this pane to a new session tab",
                "Maximize this pane",
                "Move down",
                "Move right",
                "Move left",
                "Split below",
                "Split right",
            ],
            "display order is unchanged"
        );
    }

    #[test]
    fn fractional_line_deltas_add_up_to_whole_ticks() {
        let mut remainder = 0.0;
        let line = egui::MouseWheelUnit::Line;
        let quarters: Vec<_> = (0..8)
            .map(|_| unit_wheel_ticks(&mut remainder, line, 0.25))
            .collect();
        assert_eq!(quarters, [0, 0, 0, 1, 0, 0, 0, 1]);
        remainder = 0.0;
        assert_eq!(
            unit_wheel_ticks(&mut remainder, line, 0.5),
            0,
            "half a line is not one"
        );
        assert_eq!(unit_wheel_ticks(&mut remainder, line, 0.5), 1);
        remainder = 0.0;
        assert_eq!(unit_wheel_ticks(&mut remainder, line, -1.0), -1);
        assert_eq!(unit_wheel_ticks(&mut remainder, line, 0.75), 0);
        assert_eq!(
            unit_wheel_ticks(&mut remainder, line, -1.0),
            -1,
            "a notch the other way is not swallowed by what was left"
        );
        assert_eq!(
            unit_wheel_ticks(&mut remainder, egui::MouseWheelUnit::Page, 1.0),
            8
        );
    }

    #[test]
    fn application_wheel_mode_keeps_the_local_scrollbar() {
        let app = terminal_scroll_source(true);
        assert!(app.scroll_bar);
        assert!(!app.mouse_wheel);
        assert!(!app.drag);

        let local = terminal_scroll_source(false);
        assert!(local.scroll_bar);
        assert!(local.mouse_wheel);
        assert!(!local.drag, "dragging terminal text is selection");
    }

    #[test]
    fn screen_cell_is_pty_row_not_history_row() {
        let content = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(80.0, 60.0));
        let top = screen_cell(egui::pos2(10.0, 20.0), content, 8.0, 10.0, 10, 4, 0);
        assert_eq!(top, (0, 0));
        let next = screen_cell(egui::pos2(18.0, 31.0), content, 8.0, 10.0, 10, 4, 0);
        assert_eq!(next, (1, 1));
        let history = screen_cell(egui::pos2(10.0, 20.0), content, 8.0, 10.0, 10, 4, -8);
        assert_eq!(history, (0, 0), "clicks in history clamp to the screen");
    }

    #[test]
    fn floating_scrollbar_gutter_is_not_terminal_input() {
        let clip = egui::Rect::from_min_max(egui::pos2(10.0, 20.0), egui::pos2(210.0, 320.0));
        let content = egui::Rect::from_min_max(egui::pos2(10.0, 20.0), egui::pos2(260.0, 420.0));
        let scrollbar = vertical_scrollbar_rect(clip, 10.0);
        let interact = terminal_interact_rect(content, clip, Some(scrollbar));

        assert_eq!(scrollbar.x_range(), 200.0..=210.0);
        assert_eq!(interact.right(), scrollbar.left());
        assert!(interact.contains(egui::pos2(199.0, 100.0)));
        assert!(!interact.contains(egui::pos2(205.0, 100.0)));
    }

    #[test]
    fn tip_origin_is_the_last_viewport_not_past_the_end() {
        assert!((tip_origin(100, 20.0, 800.0, TipFit::Bottom) - 1200.0).abs() < 0.01);
        assert_eq!(tip_origin(10, 20.0, 800.0, TipFit::Bottom), 0.0);
    }

    #[test]
    fn with_notes_open_the_tip_hides_whole_rows() {
        // The notes editor leaves 790 px for a screen of 40 rows of 20 px:
        // one row and a half would be cut at the top. Hide two whole rows.
        let whole = TipFit::WholeRows;
        assert!((tip_origin(40, 20.0, 770.0, whole) - 40.0).abs() < 0.01);
        assert!((tip_origin(100, 20.0, 790.0, whole) - 1220.0).abs() < 0.01);
        assert!(
            (tip_origin(100, 17.3, 865.0, whole) - 865.0).abs() < 0.01,
            "an exact fit stays exact despite float error"
        );
        assert!(
            (tip_origin(100, 20.0, 790.0, TipFit::Bottom) - 1210.0).abs() < 0.01,
            "without notes the last row stays on the bottom edge"
        );
    }

    #[test]
    fn at_live_tip_only_when_offset_is_at_the_end() {
        assert!(!at_live_tip(800.0, 2000.0, 800.0));
        assert!(at_live_tip(1200.0, 2000.0, 800.0));
        assert!(at_live_tip(0.0, 200.0, 800.0));
    }

    #[test]
    fn viewport_moves_up_the_list_when_history_is_full() {
        let row_height = 20.0;
        let origin = scroll_origin(8, 3, row_height, 4.0);
        let after = scroll_origin(8, 4, row_height, 4.0);
        assert!((origin - after - row_height).abs() < 0.01);
    }

    #[test]
    fn viewport_stays_when_history_and_offset_grow_together() {
        let origin = scroll_origin(8, 3, 20.0, 4.0);
        let after = scroll_origin(9, 4, 20.0, 4.0);
        assert!((origin - after).abs() < 0.01);
    }

    #[test]
    fn layout_generations_have_independent_scroll_state() {
        let pane = tmuxctl::PaneId(7);
        assert_eq!(scroll_id(1, pane), scroll_id(1, pane));
        assert_ne!(scroll_id(1, pane), scroll_id(2, pane));
    }

    #[test]
    fn history_viewport_at_the_tip_clears_the_offset() {
        let tip = history_viewport(1200.0, 2000.0, 800.0, 20.0, 60, true, false);
        assert!(tip.stuck);
        assert_eq!(tip.frac, 0.0);
        assert_eq!(tip.offset, 0);
        let mid = history_viewport(800.0, 2000.0, 800.0, 20.0, 60, true, true);
        assert!(!mid.stuck);
        assert!((mid.frac - 0.0).abs() < 0.01);
        assert_eq!(mid.offset, 20);
        let redraw = history_viewport(800.0, 2000.0, 800.0, 20.0, 60, true, false);
        assert!(
            redraw.stuck,
            "content-height jumps while following the tip are not a user scroll"
        );
    }

    #[test]
    fn a_lost_tip_offset_does_not_lock_onto_the_oldest_line() {
        let lost = history_viewport(0.0, 2000.0, 800.0, 20.0, 60, true, false);
        assert!(lost.stuck);
        assert_eq!(lost.offset, 0);
        let from_top = history_viewport(0.0, 2000.0, 800.0, 20.0, 60, false, false);
        assert!(!from_top.stuck);
        assert_eq!(from_top.offset, 60);
    }
}
