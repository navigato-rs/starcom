//! Rebuild pane models from tmux captures and observable terminal state.
//!
//! This is not a serialization of tmux's complete input parser. The active SGR
//! pen, saved DEC cursor/charset state and some modes are not exported by stock
//! tmux. See docs/SYNCHRONIZATION.md before treating a restored model as exact.

use std::collections;

use crate::{core, terminal};
use anyhow::Context;

/// Every pane of the server's managed session, across all its logical
/// sessions, is captured in one atomic command list.
pub const MAX_PANES: usize = 128;
pub const MAX_HISTORY_LINES: usize = 1000;
/// One user-visible logical session is one tmux window. Keep a hostile split
/// tree from consuming an unbounded amount without charging unrelated windows
/// on the same shared server workspace against each other.
const MAX_WINDOW_CELLS: usize = 1_048_576;
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

// No names or free-form text: every separator has an unambiguous meaning.
pub const STATE_FORMAT: &str = concat!(
    "#{pane_id}|#{window_id}|#{pane_width}|#{pane_height}|",
    "#{pane_left}|#{pane_top}|#{cursor_x}|#{cursor_y}|",
    "#{alternate_on}|#{history_size}|#{history_limit}|",
    "#{alternate_saved_x}|#{alternate_saved_y}|",
    "#{scroll_region_upper}|#{scroll_region_lower}|",
    "#{cursor_flag}|#{insert_flag}|#{keypad_cursor_flag}|#{keypad_flag}|",
    "#{wrap_flag}|#{mouse_standard_flag}|#{mouse_button_flag}|#{mouse_all_flag}|",
    "#{mouse_utf8_flag}|#{mouse_sgr_flag}|#{bracket_paste_flag}|#{pane_tabs}"
);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct State {
    pub pane: tmuxctl::PaneId,
    pub window: tmuxctl::WindowId,
    pub size: core::Size,
    pub left: usize,
    pub top: usize,
    pub cursor: (usize, usize),
    pub alternate: bool,
    pub history_size: usize,
    pub history_limit: usize,
    saved_cursor: (usize, usize),
    scroll_region: (usize, usize),
    // Cursor, insert, application cursor, application keypad, wrap, mouse
    // 1000/1002/1003/UTF8/SGR. modes[7] is mouse_all_flag (1003), not
    // mouse_any_flag (1000|1002|1003).
    modes: [bool; 10],
    // Older tmux versions do not export this input-side mode.
    bracketed_paste: Option<bool>,
    tabs: Vec<usize>,
}

impl State {
    pub fn parse(line: &str) -> anyhow::Result<Self> {
        let fields: Vec<_> = line.split('|').collect();
        anyhow::ensure!(fields.len() == 27, "incomplete tmux pane state");
        let number = |index: usize| -> anyhow::Result<usize> {
            fields[index]
                .parse()
                .with_context(|| format!("invalid pane state field {index}"))
        };
        let flag = |index: usize| -> anyhow::Result<bool> {
            match fields[index] {
                "0" => Ok(false),
                "1" => Ok(true),
                _ => anyhow::bail!("missing or invalid pane mode {index}"),
            }
        };
        let pane = tmuxctl::PaneId(
            fields[0]
                .strip_prefix('%')
                .context("invalid pane id")?
                .parse()?,
        );
        let window = tmuxctl::WindowId(
            fields[1]
                .strip_prefix('@')
                .context("invalid window id")?
                .parse()?,
        );
        let size = core::Size::new(number(2)?, number(3)?)?;
        let cursor = size.clamp_cursor(number(6)?, number(7)?);
        let alternate = flag(8)?;
        let saved_cursor = if alternate {
            size.clamp_cursor(number(11)?, number(12)?)
        } else {
            // tmux leaves alternate_saved_* empty when no saved grid exists.
            (0, 0)
        };
        let scroll_region = (number(13)?, number(14)?);
        anyhow::ensure!(
            scroll_region.0 <= scroll_region.1 && scroll_region.1 < size.rows(),
            "invalid scroll region"
        );
        let mut modes = [false; 10];
        for (offset, mode) in modes.iter_mut().enumerate() {
            *mode = flag(15 + offset)?;
        }
        let bracketed_paste = if fields[25].is_empty() {
            None
        } else {
            Some(flag(25)?)
        };
        let mut tabs = Vec::new();
        if !fields[26].is_empty() {
            for value in fields[26].split(',') {
                let column: usize = value.parse().context("invalid tab stop")?;
                anyhow::ensure!(column < size.columns(), "tab stop outside pane");
                anyhow::ensure!(
                    tabs.last().is_none_or(|last| *last < column),
                    "unordered tab stops"
                );
                tabs.push(column);
            }
        }
        let left = number(4)?;
        let top = number(5)?;
        anyhow::ensure!(
            left <= 65535 && top <= 65535,
            "pane position exceeds budget"
        );
        Ok(Self {
            pane,
            window,
            size,
            left,
            top,
            cursor,
            alternate,
            history_size: number(9)?,
            history_limit: number(10)?,
            saved_cursor,
            scroll_region,
            modes,
            bracketed_paste,
            tabs,
        })
    }

    /// None means the tmux server did not export this input-side mode.
    pub fn bracketed_paste(&self) -> Option<bool> {
        self.bracketed_paste
    }

    /// The pane asked for mouse reports (1000/1002/1003). Wheel belongs to it.
    pub fn reports_mouse(&self) -> bool {
        self.modes[5] || self.modes[6] || self.modes[7]
    }

    /// SGR mouse (1006).
    pub fn sgr_mouse(&self) -> bool {
        self.modes[9]
    }

    fn restore_modes(&self, terminal: &mut terminal::Terminal) {
        terminal.feed(b"\x1b[0m\x0f\x1b[3g");
        for &column in &self.tabs {
            terminal.feed(format!("\x1b[1;{}H\x1bH", column + 1).as_bytes());
        }
        terminal.feed(
            format!(
                "\x1b[{};{}r",
                self.scroll_region.0 + 1,
                self.scroll_region.1 + 1
            )
            .as_bytes(),
        );
        for (index, prefix) in [
            (0, "?25"),
            (1, "4"),
            (2, "?1"),
            (4, "?7"),
            (5, "?1000"),
            (6, "?1002"),
            (7, "?1003"),
            (8, "?1005"),
            (9, "?1006"),
        ] {
            let suffix = if self.modes[index] { 'h' } else { 'l' };
            terminal.feed(format!("\x1b[{prefix}{suffix}").as_bytes());
        }
        if let Some(enabled) = self.bracketed_paste {
            let suffix = if enabled { 'h' } else { 'l' };
            terminal.feed(format!("\x1b[?2004{suffix}").as_bytes());
        }
        terminal.feed(if self.modes[3] { b"\x1b=" } else { b"\x1b>" });
        terminal.restore_cursor(self.cursor.0, self.cursor.1);
    }
}

fn charge_window_cells(
    windows: &mut collections::BTreeMap<tmuxctl::WindowId, usize>,
    window: tmuxctl::WindowId,
    additional: usize,
) -> anyhow::Result<()> {
    let cells = windows.entry(window).or_default();
    *cells = cells
        .checked_add(additional)
        .context("cell budget overflow")?;
    anyhow::ensure!(
        *cells <= MAX_WINDOW_CELLS,
        "window exceeds terminal cell budget"
    );
    Ok(())
}

/// Check each logical window before allocating any replacement grids.
pub fn validate_budget(states: &[State], history: usize) -> anyhow::Result<()> {
    anyhow::ensure!(history <= MAX_HISTORY_LINES, "history exceeds budget");
    anyhow::ensure!(
        !states.is_empty() && states.len() <= MAX_PANES,
        "invalid pane count"
    );
    let mut window_cells = collections::BTreeMap::<tmuxctl::WindowId, usize>::new();
    let mut ids = collections::BTreeSet::new();
    for state in states {
        anyhow::ensure!(ids.insert(state.pane), "duplicate pane");
        charge_window_cells(
            &mut window_cells,
            state.window,
            terminal::Terminal::estimated_cells(state.size, history),
        )?;
    }
    Ok(())
}

/// A reconstructed, read-only pane. Metadata describes the capture boundary;
/// obtain the current cursor and active screen from `terminal` after live data.
pub struct Pane {
    pub state: State,
    pub terminal: terminal::Terminal,
    pub history_may_be_truncated: bool,
}

impl Pane {
    pub fn restore(
        state: State,
        active: &[String],
        saved: &[String],
        pending: &[String],
        history_lines: usize,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(history_lines <= MAX_HISTORY_LINES, "history exceeds budget");
        let mut terminal = terminal::Terminal::new(state.size, history_lines);
        if state.alternate {
            feed_grid(&mut terminal, saved)?;
            terminal.restore_cursor(state.saved_cursor.0, state.saved_cursor.1);
            terminal.feed(b"\x1b[?1049h");
        } else {
            anyhow::ensure!(
                saved.iter().all(String::is_empty),
                "unexpected saved primary grid"
            );
        }
        feed_grid(&mut terminal, active)?;
        state.restore_modes(&mut terminal);
        // -P encodes newlines; it must be a single logical line. Empty capture
        // responses differ across tmux versions and both forms are accepted.
        anyhow::ensure!(pending.len() <= 1, "multiline pending capture");
        if let Some(bytes) = pending.first() {
            terminal.feed(&decode_escaped(bytes.as_bytes())?);
        }
        // Alternate screen is not missing scrollback: full-screen programs do
        // not keep their UI in the primary history. tmux having more lines than
        // the History setting is the cap we asked for, not a surprise discard.
        let history_may_be_truncated =
            !state.alternate && state.history_size > terminal.history_capacity();
        Ok(Self {
            state,
            terminal,
            history_may_be_truncated,
        })
    }

    /// Live mouse reporting (1000/1002/1003). Snapshot flags are applied to the
    /// model at restore; later DECSET/DECRST in pane output update it.
    pub fn reports_mouse(&self) -> bool {
        self.terminal.reports_mouse()
    }

    /// Wheel belongs to the application only when it enabled mouse reporting.
    pub fn wants_wheel(&self) -> bool {
        self.terminal.wants_wheel()
    }

    /// SGR (1006) extended mouse encoding is in effect.
    pub fn sgr_mouse(&self) -> bool {
        self.terminal.sgr_mouse()
    }
}

fn feed_grid(terminal: &mut terminal::Terminal, lines: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(!lines.is_empty(), "missing screen capture");
    let mut total = 0usize;
    // tmux's capture uses SO/SI for its DEC special-graphics cells.
    terminal.feed(b"\x1b[0m\x0f\x1b)0\x1b[H");
    for (index, line) in lines.iter().enumerate() {
        total = total
            .checked_add(line.len())
            .context("capture size overflow")?;
        anyhow::ensure!(total <= MAX_CAPTURE_BYTES, "screen capture exceeds 1 MiB");
        if index != 0 {
            // -J joins soft wraps. Only hard line breaks remain in the reply.
            terminal.feed(b"\r\n");
        }
        terminal.feed(&decode_escaped(line.as_bytes())?);
    }
    Ok(())
}

/// `capture-pane -C` is not the same escaping as `%output`: screen text uses
/// doubled backslashes, while -P and synthesized controls use octal escapes.
/// Never decode a second time (a literal `\\033` must stay literal).
pub fn decode_escaped(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(bytes.len() <= MAX_CAPTURE_BYTES, "capture exceeds 1 MiB");
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'\\' {
            decoded.push(bytes[index]);
            index += 1;
        } else if bytes.get(index + 1) == Some(&b'\\') {
            decoded.push(b'\\');
            index += 2;
        } else {
            let digits = bytes
                .get(index + 1..index + 4)
                .context("truncated capture escape")?;
            anyhow::ensure!(
                digits[0] <= b'3' && digits.iter().all(|byte| (b'0'..=b'7').contains(byte)),
                "invalid capture escape"
            );
            decoded.push((digits[0] - b'0') * 64 + (digits[1] - b'0') * 8 + (digits[2] - b'0'));
            index += 4;
        }
    }
    Ok(decoded)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Watching,
    NeedsResync,
    Disconnected,
}

/// Published models. Invalidated views remain readable; no input API is exposed.
pub struct View {
    pub session: tmuxctl::SessionId,
    windows: collections::BTreeMap<tmuxctl::WindowId, String>,
    panes: collections::BTreeMap<tmuxctl::PaneId, Pane>,
    status: Status,
    /// tmux's own `%exit` reason, when it gave one. Reconnection policy needs to
    /// tell an orderly detach apart from a server that went away.
    exit: Option<ExitReason>,
    /// A linked window disappeared since the last coherent snapshot. If the
    /// control client exits before a resync, that was the attached session's
    /// final window rather than an unrelated detach or server failure.
    window_closed: bool,
    /// Window ids explicitly removed by tmux. This survives the replacement
    /// snapshot until the desktop consumes it, so a fast resync cannot turn a
    /// deliberate last-pane exit into a persistent red tab.
    closed_windows: collections::BTreeSet<tmuxctl::WindowId>,
    session_closed: bool,
    /// Bumped when a notification changes what is on screen. Idle polls that
    /// carry no output must not wake the GUI. Mid-2026 synchronized updates
    /// do not bump this until ESU or timeout, so a torn erase is never painted.
    display_seq: u64,
    window_display_seq: collections::BTreeMap<tmuxctl::WindowId, u64>,
    /// Bumped only when pane output changes a window's model. Layout changes,
    /// resynchronization, and redraws Starcom caused by resizing repaint the
    /// window without counting as activity in it.
    output_seq: u64,
    window_output_seq: collections::BTreeMap<tmuxctl::WindowId, u64>,
}

/// Whether applied output is news from the remote program or its answer to a
/// resize Starcom just made.
#[derive(Clone, Copy, PartialEq)]
enum Activity {
    Output,
    Redraw,
}

/// `%exit` carries no reason on older servers; the distinction matters, so an
/// absent reason is kept distinct from a missing exit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExitReason(Option<String>);

impl ExitReason {
    pub fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

impl View {
    pub fn new(session: tmuxctl::SessionId, panes: Vec<Pane>) -> anyhow::Result<Self> {
        let windows = panes
            .iter()
            .map(|pane| (pane.state.window, pane.state.window.to_string()))
            .collect();
        Self::new_named(session, panes, windows)
    }

    pub(crate) fn new_named(
        session: tmuxctl::SessionId,
        panes: Vec<Pane>,
        windows: collections::BTreeMap<tmuxctl::WindowId, String>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !panes.is_empty() && panes.len() <= MAX_PANES,
            "pane count exceeds budget"
        );
        anyhow::ensure!(!windows.is_empty(), "window list is empty");
        for name in windows.values() {
            crate::core::SessionName::new(name.clone())?;
        }
        let mut window_cells = collections::BTreeMap::<tmuxctl::WindowId, usize>::new();
        let mut map = collections::BTreeMap::new();
        for pane in panes {
            anyhow::ensure!(
                windows.contains_key(&pane.state.window),
                "pane refers to an unknown window"
            );
            // Charge the complete per-pane allocation ceiling, including both
            // visible grids, rather than only the number of nonblank cells.
            charge_window_cells(
                &mut window_cells,
                pane.state.window,
                pane.terminal.cell_budget(),
            )?;
            anyhow::ensure!(
                map.insert(pane.state.pane, pane).is_none(),
                "duplicate pane"
            );
        }
        let window_display_seq: collections::BTreeMap<_, _> =
            windows.keys().map(|window| (*window, 0)).collect();
        Ok(Self {
            session,
            windows,
            panes: map,
            status: Status::Watching,
            exit: None,
            window_closed: false,
            closed_windows: collections::BTreeSet::new(),
            session_closed: false,
            display_seq: 0,
            window_output_seq: window_display_seq.clone(),
            window_display_seq,
            output_seq: 0,
        })
    }

    pub fn panes(&self) -> &collections::BTreeMap<tmuxctl::PaneId, Pane> {
        &self.panes
    }

    pub(crate) fn windows(&self) -> &collections::BTreeMap<tmuxctl::WindowId, String> {
        &self.windows
    }

    /// The unique window with this name. An ambiguous name is addressable
    /// only by id, so this returns `None`.
    pub(crate) fn window_named(&self, name: &str) -> Option<tmuxctl::WindowId> {
        let mut found = None;
        for (id, candidate) in &self.windows {
            if candidate != name {
                continue;
            }
            if found.is_some() {
                return None;
            }
            found = Some(*id);
        }
        found
    }

    /// True when another window already uses this name.
    pub(crate) fn name_in_use(&self, name: &str, except: Option<tmuxctl::WindowId>) -> bool {
        self.windows
            .iter()
            .any(|(id, candidate)| candidate == name && except != Some(*id))
    }

    pub(crate) fn window_name(&self, window: tmuxctl::WindowId) -> Option<&str> {
        self.windows.get(&window).map(String::as_str)
    }
    /// Local selection changes only the client model, never the remote pane.
    #[cfg(feature = "gui")]
    pub(crate) fn panes_mut(&mut self) -> &mut collections::BTreeMap<tmuxctl::PaneId, Pane> {
        &mut self.panes
    }

    pub(crate) fn invalidate(&mut self) {
        if self.status == Status::Watching {
            self.status = Status::NeedsResync;
            self.bump_all();
        }
    }

    pub fn status(&self) -> Status {
        self.status
    }
    pub fn disconnect(&mut self) {
        // Repaint the frozen view. Activity is `output_seq`, which a
        // transport drop leaves where it was.
        if self.status != Status::Disconnected {
            self.bump_all();
        }
        self.status = Status::Disconnected;
    }

    pub(crate) fn display_seq(&self) -> u64 {
        self.display_seq
    }

    pub(crate) fn window_display_seq(&self, window: tmuxctl::WindowId) -> u64 {
        self.window_display_seq.get(&window).copied().unwrap_or(0)
    }

    fn bump_window(&mut self, window: tmuxctl::WindowId) {
        self.display_seq = self.display_seq.wrapping_add(1);
        if let Some(seq) = self.window_display_seq.get_mut(&window) {
            *seq = seq.wrapping_add(1);
        }
    }

    /// The window's pane output changed what it shows.
    pub(crate) fn output_seq(&self) -> u64 {
        self.output_seq
    }

    pub(crate) fn window_output_seq(&self, window: tmuxctl::WindowId) -> u64 {
        self.window_output_seq.get(&window).copied().unwrap_or(0)
    }

    fn note_output(&mut self, window: tmuxctl::WindowId) {
        self.bump_window(window);
        self.output_seq = self.output_seq.wrapping_add(1);
        if let Some(seq) = self.window_output_seq.get_mut(&window) {
            *seq = seq.wrapping_add(1);
        }
    }

    fn bump_all(&mut self) {
        self.display_seq = self.display_seq.wrapping_add(1);
        for seq in self.window_display_seq.values_mut() {
            *seq = seq.wrapping_add(1);
        }
    }

    pub(crate) fn invalidate_window(&mut self, window: tmuxctl::WindowId) {
        if self.status == Status::Watching {
            self.status = Status::NeedsResync;
            self.bump_window(window);
        }
    }

    /// Soonest DECSET 2026 timeout across panes, if a synchronized update is open.
    pub(crate) fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.panes
            .values()
            .filter_map(|pane| pane.terminal.sync_deadline())
            .min()
    }

    /// Apply synchronized updates whose 150ms timeout elapsed.
    pub(crate) fn flush_expired_sync(&mut self) -> bool {
        let mut changed = collections::BTreeSet::new();
        for pane in self.panes.values_mut() {
            if pane.terminal.flush_expired_sync() {
                changed.insert(pane.state.window);
            }
        }
        for window in &changed {
            self.note_output(*window);
        }
        !changed.is_empty()
    }

    /// Why tmux ended this control session, if it said. `None` means the view
    /// was disconnected locally (cancelled, or the transport dropped first).
    pub fn exit_reason(&self) -> Option<&ExitReason> {
        self.exit.as_ref()
    }

    pub(crate) fn session_closed(&self) -> bool {
        self.session_closed
    }

    pub(crate) fn window_closed(&self) -> bool {
        self.window_closed
    }

    /// A window closed before this view's snapshot was taken. The snapshot
    /// already lacks it; this only tells the workspace the close was real.
    pub(crate) fn record_closed_window(&mut self, window: tmuxctl::WindowId) {
        self.closed_windows.insert(window);
    }

    pub(crate) fn take_closed_windows(&mut self) -> collections::BTreeSet<tmuxctl::WindowId> {
        std::mem::take(&mut self.closed_windows)
    }

    /// Keep each surviving pane's local history viewport across a snapshot
    /// replace. Zoom, split, and reconnect rebuild the Alacritty model at
    /// offset 0; without this, maximizing while scrolled jumps to the live tip.
    pub fn preserve_history_offsets(&mut self, previous: &View) {
        for (id, pane) in &mut self.panes {
            if let Some(old) = previous.panes.get(id) {
                let offset = old.terminal.history_offset();
                if offset > 0 {
                    pane.terminal.scroll_history(offset);
                }
            }
        }
        // A reconstructed view is a continuation of the same managed tmux
        // session. Preserve per-window counters so an unrelated window does
        // not appear active merely because every model was rebuilt.
        self.display_seq = previous.display_seq.wrapping_add(self.display_seq);
        for (window, seq) in &mut self.window_display_seq {
            if let Some(previous) = previous.window_display_seq.get(window) {
                *seq = previous.wrapping_add(*seq);
            }
        }
        self.output_seq = previous.output_seq.wrapping_add(self.output_seq);
        for (window, seq) in &mut self.window_output_seq {
            if let Some(previous) = previous.window_output_seq.get(window) {
                *seq = previous.wrapping_add(*seq);
            }
        }
        self.closed_windows
            .extend(previous.closed_windows.iter().copied());
    }

    pub fn apply(&mut self, notification: tmuxctl::Notification) {
        self.apply_as(notification, Activity::Output);
    }

    /// Apply notifications drained right after Starcom resized the client or
    /// a pane. The SIGWINCH redraw repaints the window, but the program did
    /// not say anything new, so the window's activity clock stays.
    pub(crate) fn apply_redraw(&mut self, notification: tmuxctl::Notification) {
        self.apply_as(notification, Activity::Redraw);
    }

    fn apply_as(&mut self, notification: tmuxctl::Notification, activity: Activity) {
        // A detach must remain observable even if a preceding layout change
        // already invalidated the models in this same network read.
        if let tmuxctl::Notification::Exit(ref reason) = notification {
            // Keep the FIRST reason: it explains why the session is ending.
            self.exit.get_or_insert_with(|| ExitReason(reason.clone()));
            let explicitly_detached = reason
                .as_deref()
                .is_some_and(|reason| reason.to_ascii_lowercase().contains("detach"));
            // Some tmux versions tear down a one-pane session without first
            // emitting `%window-close`. An orderly, non-detach exit while our
            // coherent model contains exactly one pane is the same terminal
            // condition: there is no session left to keep as a red tab.
            self.session_closed = (self.window_closed && self.windows.len() == 1)
                || (self.panes.len() == 1 && !explicitly_detached);
            self.disconnect();
            return;
        }
        // A deliberate close must survive a pending resync, or the window
        // goes missing from the next snapshot and its tab turns red instead
        // of closing. tmux reports `%unlinked-window-close` when a
        // non-current window's final pane exits, even though that window
        // belongs to the attached session; both remove the same logical tab.
        if let tmuxctl::Notification::WindowClose(window)
        | tmuxctl::Notification::UnlinkedWindowClose(window) = notification
        {
            self.window_closed = true;
            self.closed_windows.insert(window);
            self.invalidate_window(window);
            return;
        }
        if self.status != Status::Watching {
            return;
        }
        match notification {
            tmuxctl::Notification::Output { pane, bytes }
            | tmuxctl::Notification::ExtendedOutput { pane, bytes, .. } => {
                let changed = match self.panes.get_mut(&pane) {
                    Some(terminal) if !bytes.is_empty() => {
                        if terminal.terminal.feed(&bytes) {
                            Some(terminal.state.window)
                        } else {
                            None
                        }
                    }
                    Some(_) => None,
                    None => {
                        self.status = Status::NeedsResync;
                        self.bump_all();
                        None
                    }
                };
                match (changed, activity) {
                    (Some(window), Activity::Output) => self.note_output(window),
                    (Some(window), Activity::Redraw) => self.bump_window(window),
                    (None, _) => {}
                }
            }
            tmuxctl::Notification::Exit(_) => self.disconnect(),
            tmuxctl::Notification::Unknown(ref line)
                if line.starts_with("%paste-buffer-changed ")
                    || line.starts_with("%paste-buffer-deleted ") => {}
            // Unknown mutations, changes to pane geometry, and flow-control
            // gaps require a fresh snapshot. Never guess dimensions or replay
            // queued data into models whose topology may now be wrong.
            tmuxctl::Notification::SessionRenamed(id, _)
            | tmuxctl::Notification::SessionChanged(id, _)
                if id == self.session =>
            {
                // Same attached session, new name. Pane models are unchanged;
                // a full snapshot here is what froze the GUI after rename.
            }
            tmuxctl::Notification::WindowRenamed(id, ref name) => {
                if self.windows.contains_key(&id)
                    && crate::core::SessionName::new(name.clone()).is_ok()
                    && !self
                        .windows
                        .iter()
                        .any(|(other, existing)| *other != id && existing == name)
                {
                    self.windows.insert(id, name.clone());
                    self.bump_window(id);
                } else {
                    self.invalidate();
                }
            }
            tmuxctl::Notification::SessionsChanged
            | tmuxctl::Notification::WindowPaneChanged { .. }
            | tmuxctl::Notification::SessionWindowChanged { .. }
            | tmuxctl::Notification::ClientSessionChanged { .. }
            | tmuxctl::Notification::PaneModeChanged(_) => {}
            tmuxctl::Notification::LayoutChange { window, .. } => {
                self.invalidate_window(window);
            }
            // A new window needs a snapshot. The other windows did not produce
            // output, so their activity counters stay.
            tmuxctl::Notification::WindowAdd(_) => {
                if self.status == Status::Watching {
                    self.status = Status::NeedsResync;
                }
            }
            tmuxctl::Notification::Pause(_)
            | tmuxctl::Notification::Continue(_)
            | tmuxctl::Notification::SessionChanged(..)
            | tmuxctl::Notification::Unknown(_) => {
                self.status = Status::NeedsResync;
                self.bump_all();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(columns: usize, rows: usize) -> State {
        State::parse(&format!(
            "%1|@2|{columns}|{rows}|0|0|0|0|0|0|2000|||0|{}|1|0|0|0|1|0|0|0|0|0|1|",
            rows - 1
        ))
        .unwrap()
    }
    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|line| (*line).to_owned()).collect()
    }

    fn mouse_state(standard: bool, button: bool, all: bool, sgr: bool) -> State {
        let flag = |on| if on { "1" } else { "0" };
        State::parse(&format!(
            "%1|@2|12|3|0|0|0|0|0|0|2000|||0|2|1|0|0|0|1|{}|{}|{}|0|{}|1|",
            flag(standard),
            flag(button),
            flag(all),
            flag(sgr)
        ))
        .unwrap()
    }

    #[test]
    fn mouse_standard_flag_means_the_pane_wants_the_wheel() {
        let off = state(12, 3);
        assert!(!off.reports_mouse());
        let on = mouse_state(true, false, false, false);
        assert!(on.reports_mouse());
        assert!(!on.sgr_mouse());
        let all = mouse_state(false, false, true, false);
        assert!(all.reports_mouse(), "mouse_all_flag is DECSET 1003");
        let sgr = mouse_state(false, false, false, true);
        assert!(sgr.sgr_mouse());
        assert!(!sgr.reports_mouse());
    }

    #[test]
    fn restored_mouse_modes_follow_live_decset_and_decrst() {
        let grid = lines(&["shell", "", ""]);
        let mut pane = Pane::restore(state(12, 3), &grid, &[], &[], 0).unwrap();
        assert!(!pane.reports_mouse());
        assert!(!pane.sgr_mouse());
        pane.terminal.feed(b"\x1b[?1000h\x1b[?1006h");
        assert!(pane.reports_mouse());
        assert!(pane.sgr_mouse());

        // Snapshot flags stay on until the next layout restore. Live DECRST must
        // win, or a later tap in the shell is sent as SGR CSI and typed as
        // `0;71;34M0;71;34m`.
        let mut pane =
            Pane::restore(mouse_state(true, false, false, true), &grid, &[], &[], 0).unwrap();
        assert!(pane.reports_mouse());
        assert!(pane.sgr_mouse());
        pane.terminal.feed(b"\x1b[?1000l\x1b[?1006l");
        assert!(!pane.reports_mouse());
        assert!(!pane.sgr_mouse());
    }

    #[test]
    fn standard_mouse_restore_does_not_enable_any_event_tracking() {
        // tmux `mouse_any_flag` is 1000|1002|1003. Restoring it as 1003 left
        // MOTION on after the application sent only 1000l.
        let mut pane = Pane::restore(
            mouse_state(true, false, false, false),
            &lines(&["shell", "", ""]),
            &[],
            &[],
            0,
        )
        .unwrap();
        assert!(pane.reports_mouse());
        pane.terminal.feed(b"\x1b[?1000l");
        assert!(!pane.reports_mouse());
    }

    #[test]
    fn older_tmux_missing_bracketed_paste_is_explicitly_unknown() {
        let original = "%1|@2|12|3|0|0|0|0|0|0|2000|||0|2|1|0|0|0|1|0|0|0|0|0||";
        assert_eq!(State::parse(original).unwrap().bracketed_paste(), None);
        assert_eq!(state(12, 3).bracketed_paste(), Some(true));
    }

    #[test]
    fn captures_decode_once_and_preserve_literal_backslashes() {
        assert_eq!(
            decode_escaped(br"a\\033b\033[31m\134\012").unwrap(),
            b"a\\033b\x1b[31m\\\n"
        );
        assert_eq!(decode_escaped(br"\177\377").unwrap(), [127, 255]);
        assert_eq!(
            decode_escaped("café 界".as_bytes()).unwrap(),
            "café 界".as_bytes()
        );
        for bytes in [br"\".as_slice(), br"\0", br"\400", br"\999", br"\x1b"] {
            assert!(decode_escaped(bytes).is_err());
        }
    }

    #[test]
    fn history_viewport_survives_a_replaced_view() {
        fn pane_with_history() -> Pane {
            let mut pane =
                Pane::restore(state(20, 4), &lines(&["a", "b", "c", "d"]), &[], &[], 8).unwrap();
            for i in 0..12 {
                pane.terminal.feed(format!("line{i:02}\r\n").as_bytes());
            }
            pane
        }
        let mut first = pane_with_history();
        first.terminal.scroll_history(3);
        let offset = first.terminal.history_offset();
        assert_eq!(offset, 3);

        let previous = View::new(tmuxctl::SessionId(0), vec![first]).unwrap();
        let replacement = pane_with_history();
        let mut next = View::new(tmuxctl::SessionId(0), vec![replacement]).unwrap();
        assert_eq!(
            next.panes()[&tmuxctl::PaneId(1)].terminal.history_offset(),
            0
        );
        next.preserve_history_offsets(&previous);
        assert_eq!(
            next.panes()[&tmuxctl::PaneId(1)].terminal.history_offset(),
            offset
        );
    }

    #[test]
    fn renaming_the_attached_session_does_not_invalidate_models() {
        let pane = Pane::restore(state(12, 3), &lines(&["a", "", ""]), &[], &[], 0).unwrap();
        let mut view = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        view.apply(tmuxctl::Notification::SessionRenamed(
            tmuxctl::SessionId(0),
            "new".into(),
        ));
        assert_eq!(view.status(), Status::Watching);
        view.apply(tmuxctl::Notification::SessionChanged(
            tmuxctl::SessionId(0),
            "new".into(),
        ));
        assert_eq!(view.status(), Status::Watching);
        view.apply(tmuxctl::Notification::SessionChanged(
            tmuxctl::SessionId(7),
            "other".into(),
        ));
        assert_eq!(view.status(), Status::NeedsResync);
    }

    #[test]
    fn reconstructs_primary_screen_and_continues_pending_escape() {
        let mut state = state(12, 3);
        state.cursor = (3, 0);
        let mut pane = Pane::restore(
            state,
            &lines(&["old", "", ""]),
            &[],
            &lines(&[r"\033[2"]),
            10,
        )
        .unwrap();
        pane.terminal.feed(b"K\rnew");
        assert_eq!(pane.terminal.screen_lines()[0], "new");
    }

    #[test]
    fn alternate_screen_is_not_truncated_history() {
        let mut state = state(12, 3);
        state.alternate = true;
        state.history_size = 2000;
        let pane = Pane::restore(
            state,
            &lines(&["alternate", "", ""]),
            &lines(&["home", "", ""]),
            &[],
            10,
        )
        .unwrap();
        assert!(!pane.history_may_be_truncated);
    }

    #[test]
    fn primary_history_beyond_the_cap_is_truncated() {
        let mut over = state(12, 3);
        over.history_size = 50;
        let pane = Pane::restore(over, &lines(&["a", "", ""]), &[], &[], 10).unwrap();
        assert!(pane.history_may_be_truncated);
        let mut under = state(12, 3);
        under.history_size = 5;
        let pane = Pane::restore(under, &lines(&["a", "", ""]), &[], &[], 10).unwrap();
        assert!(!pane.history_may_be_truncated);
    }

    #[test]
    fn alternate_exit_restores_primary_and_saved_cursor() {
        let mut state = state(12, 3);
        state.alternate = true;
        state.saved_cursor = (4, 0);
        let mut pane = Pane::restore(
            state,
            &lines(&["alternate", "", ""]),
            &lines(&["home", "", ""]),
            &[],
            10,
        )
        .unwrap();
        assert!(pane.terminal.is_alternate_screen());
        assert_eq!(pane.terminal.screen_lines()[0], "alternate");
        pane.terminal.feed(b"\x1b[?1049l!");
        assert!(!pane.terminal.is_alternate_screen());
        assert_eq!(pane.terminal.screen_lines()[0], "home!");
    }

    #[test]
    fn a_saved_cursor_from_before_a_resize_is_clamped() {
        let state = State::parse("%1|@2|80|24|0|0|0|0|1|0|2000|120|40|0|23|1|0|0|0|1|0|0|0|0|0|1|")
            .unwrap();
        assert!(state.alternate);
        assert_eq!(state.cursor, (0, 0));
        assert_eq!(state.saved_cursor, (80, 23));
    }

    #[test]
    fn wrap_pending_is_not_lost_at_snapshot_boundary() {
        let mut state = state(4, 2);
        state.cursor = (4, 0);
        let mut pane = Pane::restore(state, &lines(&["abcd", ""]), &[], &[], 0).unwrap();
        pane.terminal.feed(b"E");
        assert_eq!(pane.terminal.screen_lines(), ["abcd", "E"]);
    }

    #[test]
    fn joined_soft_wraps_do_not_add_a_hard_line() {
        let mut state = state(4, 3);
        state.cursor = (2, 1);
        let pane = Pane::restore(state, &lines(&["abcdef", ""]), &[], &[], 0).unwrap();
        assert_eq!(pane.terminal.screen_lines(), ["abcd", "ef", ""]);
    }

    #[test]
    fn synchronized_output_does_not_publish_a_torn_frame() {
        let pane = Pane::restore(state(12, 3), &lines(&["old", "", ""]), &[], &[], 0).unwrap();
        let mut view = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        let seq = view.display_seq();
        view.apply(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(1),
            bytes: b"\x1b[?2026h\x1b[2J\x1b[Htorn".to_vec(),
        });
        assert_eq!(view.display_seq(), seq, "BSU must not wake the GUI");
        assert_eq!(
            view.panes()[&tmuxctl::PaneId(1)].terminal.screen_lines()[0],
            "old"
        );
        view.apply(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(1),
            bytes: b"\x1b[?2026l".to_vec(),
        });
        assert_ne!(view.display_seq(), seq);
        assert_eq!(
            view.panes()[&tmuxctl::PaneId(1)].terminal.screen_lines()[0],
            "torn"
        );
    }

    #[test]
    fn layout_change_stops_output_until_resync() {
        let pane = Pane::restore(state(12, 3), &lines(&["before", "", ""]), &[], &[], 0).unwrap();
        let mut view = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        let seq = view.window_display_seq(tmuxctl::WindowId(2));
        view.apply(tmuxctl::Notification::WindowAdd(tmuxctl::WindowId(9)));
        assert_eq!(
            view.window_display_seq(tmuxctl::WindowId(2)),
            seq,
            "adding a window leaves the existing window's activity alone"
        );
        view.apply(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(1),
            bytes: b"bad".to_vec(),
        });
        assert_eq!(view.status(), Status::NeedsResync);
        assert_eq!(
            view.panes()[&tmuxctl::PaneId(1)].terminal.screen_lines()[0],
            "before"
        );
        let output = view.window_output_seq(tmuxctl::WindowId(2));
        view.apply(tmuxctl::Notification::Exit(None));
        assert_eq!(view.status(), Status::Disconnected);
        assert_eq!(
            view.window_output_seq(tmuxctl::WindowId(2)),
            output,
            "a transport drop does not count as new output"
        );
    }

    #[test]
    fn window_close_followed_by_exit_marks_the_session_gone() {
        let pane = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut closed = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        closed.apply(tmuxctl::Notification::WindowClose(tmuxctl::WindowId(2)));
        closed.apply(tmuxctl::Notification::Exit(None));
        assert!(closed.session_closed());

        let pane = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut one_pane = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        one_pane.apply(tmuxctl::Notification::Exit(None));
        assert!(
            one_pane.session_closed(),
            "older tmux may omit window-close for the final pane"
        );

        let pane = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut detached = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        detached.apply(tmuxctl::Notification::Exit(Some("detached".into())));
        assert!(!detached.session_closed());
    }

    #[test]
    fn duplicate_window_names_keep_both_windows() {
        let first = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut second_state = state(12, 3);
        second_state.pane = tmuxctl::PaneId(2);
        second_state.window = tmuxctl::WindowId(3);
        let second = Pane::restore(second_state, &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let duplicate = collections::BTreeMap::from([
            (tmuxctl::WindowId(2), "work".to_owned()),
            (tmuxctl::WindowId(3), "work".to_owned()),
        ]);
        let view = View::new_named(tmuxctl::SessionId(0), vec![first, second], duplicate).unwrap();
        assert_eq!(view.windows().len(), 2);
        assert!(
            view.window_named("work").is_none(),
            "a shared name is not a unique target"
        );
        assert!(view.name_in_use("work", None));
        assert!(view.name_in_use("work", Some(tmuxctl::WindowId(2))));
        assert!(!view.name_in_use("build", None));
        assert_eq!(view.window_name(tmuxctl::WindowId(2)), Some("work"));
        assert_eq!(view.window_name(tmuxctl::WindowId(3)), Some("work"));
    }

    #[test]
    fn output_activity_is_scoped_to_its_logical_window() {
        let first = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut second_state = state(12, 3);
        second_state.pane = tmuxctl::PaneId(2);
        second_state.window = tmuxctl::WindowId(3);
        let second = Pane::restore(second_state, &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let windows = collections::BTreeMap::from([
            (tmuxctl::WindowId(2), "work".to_owned()),
            (tmuxctl::WindowId(3), "build".to_owned()),
        ]);
        let mut view =
            View::new_named(tmuxctl::SessionId(0), vec![first, second], windows).unwrap();
        view.apply(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(1),
            bytes: b"changed".to_vec(),
        });
        assert_eq!(view.window_display_seq(tmuxctl::WindowId(2)), 1);
        assert_eq!(view.window_display_seq(tmuxctl::WindowId(3)), 0);

        let work = view.window_display_seq(tmuxctl::WindowId(2));
        view.apply(tmuxctl::Notification::WindowClose(tmuxctl::WindowId(3)));
        assert_eq!(
            view.window_display_seq(tmuxctl::WindowId(2)),
            work,
            "closing one window leaves the other window's activity alone"
        );
    }

    #[test]
    fn only_pane_output_counts_as_window_activity() {
        let pane = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut view = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        let window = tmuxctl::WindowId(2);

        view.apply(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(1),
            bytes: b"news".to_vec(),
        });
        assert_eq!(view.window_output_seq(window), 1);
        assert_eq!(view.window_display_seq(window), 1);

        view.apply_redraw(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(1),
            bytes: b"\x1b[Hredrawn".to_vec(),
        });
        assert_eq!(
            view.window_output_seq(window),
            1,
            "a redraw after Starcom's own resize is not news"
        );
        assert_eq!(view.window_display_seq(window), 2, "but it repaints");

        view.invalidate();
        assert_eq!(view.window_output_seq(window), 1, "a resync is not news");
        assert_eq!(view.window_display_seq(window), 3);

        let pane = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut replacement = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        replacement.preserve_history_offsets(&view);
        assert_eq!(
            replacement.window_output_seq(window),
            1,
            "a rebuilt view continues the same activity count"
        );
    }

    #[test]
    fn replacement_snapshots_preserve_activity_per_window() {
        let first = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut second_state = state(12, 3);
        second_state.pane = tmuxctl::PaneId(2);
        second_state.window = tmuxctl::WindowId(3);
        let second = Pane::restore(second_state, &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let windows = collections::BTreeMap::from([
            (tmuxctl::WindowId(2), "work".to_owned()),
            (tmuxctl::WindowId(3), "build".to_owned()),
        ]);
        let mut previous =
            View::new_named(tmuxctl::SessionId(0), vec![first, second], windows.clone()).unwrap();
        previous.apply(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(1),
            bytes: b"old".to_vec(),
        });

        let first = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut second_state = state(12, 3);
        second_state.pane = tmuxctl::PaneId(2);
        second_state.window = tmuxctl::WindowId(3);
        let second = Pane::restore(second_state, &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut replacement =
            View::new_named(tmuxctl::SessionId(0), vec![first, second], windows).unwrap();
        replacement.apply(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(2),
            bytes: b"new".to_vec(),
        });
        replacement.preserve_history_offsets(&previous);

        assert_eq!(replacement.window_display_seq(tmuxctl::WindowId(2)), 1);
        assert_eq!(replacement.window_display_seq(tmuxctl::WindowId(3)), 1);
        assert_eq!(replacement.window_output_seq(tmuxctl::WindowId(2)), 1);
        assert_eq!(replacement.window_output_seq(tmuxctl::WindowId(3)), 1);
    }

    #[test]
    fn only_pane_output_moves_a_windows_age() {
        let first = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut second_state = state(12, 3);
        second_state.pane = tmuxctl::PaneId(2);
        second_state.window = tmuxctl::WindowId(3);
        let second = Pane::restore(second_state, &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let windows = collections::BTreeMap::from([
            (tmuxctl::WindowId(2), "work".to_owned()),
            (tmuxctl::WindowId(3), "build".to_owned()),
        ]);
        let mut view =
            View::new_named(tmuxctl::SessionId(0), vec![first, second], windows).unwrap();
        let display = view.window_display_seq(tmuxctl::WindowId(3));
        // A notification tmuxctl does not type forces a resync of every window.
        view.apply(tmuxctl::Notification::Unknown("%message hello".to_owned()));
        assert_ne!(view.window_display_seq(tmuxctl::WindowId(3)), display);
        view.disconnect();
        assert_eq!(view.window_output_seq(tmuxctl::WindowId(2)), 0);
        assert_eq!(
            view.window_output_seq(tmuxctl::WindowId(3)),
            0,
            "a resync and a disconnect repaint but do not age a window"
        );
    }

    #[test]
    fn a_closed_window_is_durable_until_the_workspace_consumes_it() {
        let pane = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut view = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        // This is the notification tmux emits when `exit` closes a non-current
        // window in the shared managed session.
        view.apply(tmuxctl::Notification::UnlinkedWindowClose(
            tmuxctl::WindowId(2),
        ));
        assert_eq!(
            view.take_closed_windows(),
            collections::BTreeSet::from([tmuxctl::WindowId(2)])
        );
        assert!(view.take_closed_windows().is_empty());
    }

    #[test]
    fn a_window_closed_during_a_resync_is_still_reported() {
        let pane = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut view = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        // A layout change already asked for a resync; the user then exits the
        // last shell of another window before the new snapshot is taken.
        view.apply(tmuxctl::Notification::Output {
            pane: tmuxctl::PaneId(9),
            bytes: b"unknown pane".to_vec(),
        });
        assert_eq!(view.status(), Status::NeedsResync);
        view.apply(tmuxctl::Notification::WindowClose(tmuxctl::WindowId(2)));

        // The replacement snapshot no longer lists window 2. Without the
        // carried close, its tab would turn red as a missing window.
        let pane = Pane::restore(state(12, 3), &lines(&["", "", ""]), &[], &[], 0).unwrap();
        let mut replacement = View::new(tmuxctl::SessionId(0), vec![pane]).unwrap();
        replacement.record_closed_window(tmuxctl::WindowId(4));
        replacement.preserve_history_offsets(&view);
        assert_eq!(
            replacement.take_closed_windows(),
            collections::BTreeSet::from([tmuxctl::WindowId(2), tmuxctl::WindowId(4)])
        );
    }

    #[test]
    fn custom_tabs_and_scroll_region_survive_restore() {
        let mut state = state(12, 4);
        state.tabs = vec![3];
        state.scroll_region = (1, 2);
        state.cursor = (0, 2);
        let mut pane = Pane::restore(
            state,
            &lines(&["top", "first", "second", "bottom"]),
            &[],
            &[],
            0,
        )
        .unwrap();
        pane.terminal.feed(b"\r\n\tZ");
        assert_eq!(
            pane.terminal.screen_lines(),
            ["top", "second", "\tZ", "bottom"]
        );
        // Text extraction preserves tabs; the cursor checks their actual width.
        assert_eq!(pane.terminal.model().grid().cursor.point.column.0, 4);
    }

    #[test]
    fn allocation_budget_is_checked_before_model_construction() {
        let mut states = Vec::new();
        for id in 0..16 {
            let mut state = state(120, 60);
            state.pane = tmuxctl::PaneId(id);
            states.push(state);
        }
        assert!(validate_budget(&states, 1000).is_err());
        assert!(validate_budget(&states[..1], 1000).is_ok());
    }

    #[test]
    fn independent_windows_do_not_share_a_cell_budget() {
        let mut states = Vec::new();
        for id in 0..16 {
            let mut state = state(120, 60);
            state.pane = tmuxctl::PaneId(id);
            state.window = tmuxctl::WindowId(id);
            states.push(state);
        }
        assert!(validate_budget(&states, 1000).is_ok());
    }

    #[test]
    fn state_and_capture_limits_fail_before_unbounded_work() {
        assert!(State::parse("%1|@2").is_err());
        let valid = state(12, 3);
        assert!(Pane::restore(valid.clone(), &[], &[], &[], 0).is_err());
        assert!(Pane::restore(valid, &lines(&["x"]), &[], &[], MAX_HISTORY_LINES + 1).is_err());
        assert!(decode_escaped(&vec![b'x'; MAX_CAPTURE_BYTES + 1]).is_err());
    }
}
