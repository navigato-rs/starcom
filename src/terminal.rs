use alacritty_terminal::{event, grid, index, selection, term, vte};

use crate::core;

const MAX_BUFFER_CELLS: usize = 131_072;
const MAX_HISTORY_LINES: usize = 10_000;
const MAX_HELD_OUTPUT: usize = 1024 * 1024;
/// Longest underlined run still treated as a "click here"-style link
/// affordance. Longer runs are underlined content, not a hidden link.
const MAX_AFFORDANCE_CELLS: usize = 40;

#[derive(Clone, Copy)]
enum HardWrapTarget {
    Cell,
    SameLineAffordance,
}

impl grid::Dimensions for core::Size {
    fn columns(&self) -> usize {
        (*self).columns()
    }

    fn screen_lines(&self) -> usize {
        (*self).rows()
    }

    fn total_lines(&self) -> usize {
        (*self).rows()
    }
}

/// A pane model with no local PTY and no renderer.
/// VoidListener intentionally suppresses device replies and side effects during
/// replay. tmux owns application-side terminal responses; never blindly forward
/// Alacritty's PtyWrite/clipboard events into send-keys.
pub struct Terminal {
    model: term::Term<event::VoidListener>,
    parser: vte::ansi::Processor,
    size: core::Size,
    history_limit: usize,
    /// Remote bytes held back while the user is drag-selecting.
    held_output: Option<Vec<u8>>,
}

impl Terminal {
    pub fn new(size: core::Size, history_lines: usize) -> Self {
        let history_lines = history_lines
            .min(MAX_HISTORY_LINES)
            .min((MAX_BUFFER_CELLS / size.columns()).saturating_sub(size.rows()));
        let config = term::Config {
            scrolling_history: history_lines,
            osc52: term::Osc52::Disabled,
            ..term::Config::default()
        };
        Self {
            model: term::Term::new(config, &size, event::VoidListener),
            parser: vte::ansi::Processor::new(),
            size,
            history_limit: history_lines,
            held_output: None,
        }
    }

    /// Returns whether the grid may have changed. False while a DECSET 2026
    /// update is still buffered (no ESU yet, timeout not elapsed).
    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        if let Some(held) = self.held_output.as_mut() {
            if held.len() + bytes.len() <= MAX_HELD_OUTPUT {
                held.extend_from_slice(bytes);
                return false;
            }
            // More than a drag may freeze. Dropping the excess would leave
            // the model wrong until the next resync; the rest of this drag
            // sees live output instead.
            let held = self.held_output.take().unwrap_or_default();
            self.parser.advance(&mut self.model, &held);
        }
        // OpenTUI/Grok use DECSET 2026. VTE buffers those bytes until ESU or
        // the 150ms timeout; Alacritty's PTY loop calls stop_sync, we must too.
        let flushed = self.flush_expired_sync();
        self.parser.advance(&mut self.model, bytes);
        flushed || !self.sync_pending()
    }

    /// True while a DECSET 2026 synchronized update has not been applied.
    pub fn sync_pending(&self) -> bool {
        use vte::ansi::Timeout;
        self.parser.sync_timeout().pending_timeout()
    }

    pub fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// Apply a synchronized update whose 150ms timeout has elapsed.
    pub fn flush_expired_sync(&mut self) -> bool {
        if self.held_output.is_some() {
            return false;
        }
        let Some(deadline) = self.sync_deadline() else {
            return false;
        };
        if std::time::Instant::now() < deadline {
            return false;
        }
        self.parser.stop_sync(&mut self.model);
        true
    }

    /// Freeze the grid for a drag-select. Bytes are applied when the drag ends.
    pub fn hold_output(&mut self, hold: bool) {
        if hold {
            if self.held_output.is_none() {
                self.held_output = Some(Vec::new());
            }
            return;
        }
        if let Some(held) = self.held_output.take()
            && !held.is_empty()
        {
            self.parser.advance(&mut self.model, &held);
        }
    }

    /// Conservative maximum cell allocation for the primary and alternate grids.
    pub fn estimated_cells(size: core::Size, history_lines: usize) -> usize {
        let history = history_lines
            .min(MAX_HISTORY_LINES)
            .min((MAX_BUFFER_CELLS / size.columns()).saturating_sub(size.rows()));
        (history + 2 * size.rows()) * size.columns()
    }

    pub fn history_capacity(&self) -> usize {
        self.history_limit
    }

    pub fn cell_budget(&self) -> usize {
        (self.history_limit + 2 * self.size.rows()) * self.size.columns()
    }

    /// Restore tmux's cursor convention, including x == width (pending wrap).
    /// Called only after State has validated these coordinates.
    pub(crate) fn restore_cursor(&mut self, column: usize, row: usize) {
        debug_assert!(column <= self.size.columns() && row < self.size.rows());
        let cursor = &mut self.model.grid_mut().cursor;
        cursor.point = index::Point::new(
            index::Line(row as i32),
            index::Column(column.min(self.size.columns() - 1)),
        );
        cursor.input_needs_wrap = column == self.size.columns();
    }

    pub fn size(&self) -> core::Size {
        self.size
    }

    pub fn model(&self) -> &term::Term<event::VoidListener> {
        &self.model
    }

    /// Current active screen, not a reconstructed application transcript.
    /// The real renderer should use model().renderable_content(), not this
    /// allocation-heavy diagnostic representation.
    pub fn screen_lines(&self) -> Vec<String> {
        self.lines_from(0)
    }

    /// The rows on display: the live screen, or the history the local
    /// viewport is scrolled to.
    pub fn visible_lines(&self) -> Vec<String> {
        self.lines_from(-(self.history_offset() as i32))
    }

    fn lines_from(&self, top: i32) -> Vec<String> {
        (0..self.size.rows())
            .map(|row| {
                let row = top + row as i32;
                self.model
                    .bounds_to_string(
                        index::Point::new(index::Line(row), index::Column(0)),
                        index::Point::new(index::Line(row), index::Column(self.size.columns() - 1)),
                    )
                    .trim_end_matches(&[' ', '\r', '\n'][..])
                    .to_owned()
            })
            .collect()
    }

    /// Selection remains in Alacritty's model so incoming scrolls rotate its
    /// anchors along with the text, including wide and combining characters.
    pub fn begin_selection(
        &mut self,
        point: index::Point,
        side: index::Side,
        kind: selection::SelectionType,
    ) {
        let point = self.clamp_point(point);
        self.model.selection = Some(selection::Selection::new(kind, point, side));
    }

    pub fn update_selection(&mut self, point: index::Point, side: index::Side) {
        let point = self.clamp_point(point);
        if let Some(ref mut selection) = self.model.selection {
            selection.update(point, side);
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        self.model.selection_to_string()
    }

    pub fn selection_range(&self) -> Option<selection::SelectionRange> {
        self.model
            .selection
            .as_ref()
            .and_then(|selection| selection.to_range(&self.model))
    }

    pub fn clear_selection(&mut self) {
        self.model.selection = None;
    }

    /// OSC 8 URI on this cell, if the application set one.
    pub fn hyperlink_at(&self, point: index::Point) -> Option<String> {
        let point = self.clamp_point(point);
        self.model.grid()[point]
            .hyperlink()
            .map(|link| link.uri().to_owned())
    }

    /// Destination to copy for a click: OSC 8 first, then an `http(s)` URL or
    /// an absolute path covering this cell, then a URL on this or an
    /// adjacent line when the cell is a short underlined affordance (Grok's
    /// "click here to copy" without OSC 8). The last case is a heuristic, so
    /// it is deliberately narrow: a long underlined run (prose, a filename)
    /// stays ordinary content.
    pub fn link_destination(&self, point: index::Point) -> Option<String> {
        let point = self.clamp_point(point);
        if let Some(uri) = self.hyperlink_at(point).filter(|uri| !uri.is_empty()) {
            return Some(uri);
        }
        if let Some(url) = self.hard_wrapped_link(point, HardWrapTarget::Cell) {
            return Some(url);
        }
        let (column, line) = self.wrapped_line_text(point)?;
        if let Some(link) = link_at(&line, column) {
            return Some(link.to_owned());
        }
        // Only a short underlined affordance stands in for a stripped OSC 8
        // link. Bounding the run keeps ordinary underlined text from turning
        // every URL within a line of it into a spurious hover/click target.
        let run = self.underline_run(point);
        if run == 0 || run > MAX_AFFORDANCE_CELLS {
            return None;
        }
        if let Some(url) = self.hard_wrapped_link(point, HardWrapTarget::SameLineAffordance) {
            return Some(url);
        }
        if let Some(url) = first_http_url(&line) {
            return Some(url.to_owned());
        }
        use grid::Dimensions;
        let top = self.model.grid().topmost_line().0;
        let bottom = self.size.rows() as i32 - 1;
        for delta in [-1_i32, 1] {
            let nearby_line = point.line.0 + delta;
            if nearby_line < top || nearby_line > bottom {
                continue;
            }
            let Some((_, nearby)) =
                self.wrapped_line_text(index::Point::new(index::Line(nearby_line), point.column))
            else {
                continue;
            };
            if let Some(url) = first_http_url(&nearby) {
                return Some(url.to_owned());
            }
        }
        None
    }

    /// Reconstruct an application-wrapped link. Some TUIs print a newline and
    /// repeat their indentation, leaving WRAPLINE unset across the break.
    /// Vertical box gutters are stripped so a hyphenated URL inside a panel
    /// still joins. A right-aligned clock after the URL (Grok's message
    /// timestamp) counts as the end of the URL column. `continues_link`
    /// decides whether the next row's first token is more of the same link.
    fn hard_wrapped_link(&self, point: index::Point, target: HardWrapTarget) -> Option<String> {
        use grid::Dimensions;
        const MAX_GROUPS: usize = 8;

        let point = self.clamp_point(point);
        let top = self.model.grid().topmost_line().0;
        let bottom = self.size.rows() as i32 - 1;
        let clicked_start = self.logical_line_start(point.line.0, top);
        let (clicked_column, _) = self.wrapped_line_text(point)?;

        let mut starts = Vec::with_capacity(MAX_GROUPS);
        let mut start = clicked_start;
        for _ in 0..MAX_GROUPS {
            starts.push(start);
            if start <= top {
                break;
            }
            start = self.logical_line_start(start - 1, top);
        }

        for start in starts {
            let (_, raw_line) =
                self.wrapped_line_text(index::Point::new(index::Line(start), index::Column(0)))?;
            let (gutter, line) = line_without_box_gutter(&raw_line);
            let mut search = 0;
            while search < line.len() {
                let rest = &line[search..];
                let Some(relative) = link_start(rest) else {
                    break;
                };
                let url_start = search + relative;
                let Some((first, reaches_end)) = url_line_piece(&line[url_start..]) else {
                    search = url_start.saturating_add(1);
                    continue;
                };
                let reaches_end = reaches_end || beside_a_column(line, url_start, first);
                let start_column = gutter + line[..url_start].chars().count();
                let mut touched = clicked_start == start
                    && clicked_column >= start_column
                    && clicked_column < start_column + first.chars().count();
                let mut url = first.to_owned();
                let mut groups = 1;
                let mut row = self.logical_line_end(start, bottom);
                let mut continues = reaches_end && self.url_may_continue(first, line);
                let mut continuation_indent = None;

                while continues && row < bottom && groups < MAX_GROUPS {
                    let next = row + 1;
                    let (_, raw_next) = self.wrapped_line_text(index::Point::new(
                        index::Line(next),
                        index::Column(0),
                    ))?;
                    let (next_gutter, next_line) = line_without_box_gutter(&raw_next);
                    let indent_bytes = next_line.len() - next_line.trim_start().len();
                    let indent_columns = next_gutter + next_line[..indent_bytes].chars().count();
                    // A row that steps back out of the continuation's indent,
                    // or opens a list item, starts a new block.
                    if continuation_indent.is_some_and(|indent| indent_columns < indent)
                        || starts_list_item(&next_line[indent_bytes..])
                    {
                        break;
                    }
                    let Some((piece, piece_reaches_end)) =
                        url_line_piece(&next_line[indent_bytes..])
                    else {
                        break;
                    };
                    if !continues_link(&url, piece, indent_bytes == 0) {
                        break;
                    }
                    if clicked_start == next
                        && clicked_column >= indent_columns
                        && clicked_column < indent_columns + piece.chars().count()
                    {
                        touched = true;
                    }
                    url.push_str(piece);
                    continuation_indent = Some(indent_columns);
                    groups += 1;
                    row = self.logical_line_end(next, bottom);
                    continues = piece_reaches_end && self.url_may_continue(piece, next_line);
                }

                if groups > 1
                    && (touched
                        || matches!(target, HardWrapTarget::SameLineAffordance)
                            && start == clicked_start)
                    && acceptable_link(&url)
                {
                    return Some(url);
                }
                search = url_start + first.len().max(1);
            }
        }
        None
    }

    fn logical_line_start(&self, mut row: i32, top: i32) -> i32 {
        while row > top && self.line_wraps(index::Line(row - 1)) {
            row -= 1;
        }
        row
    }

    fn logical_line_end(&self, mut row: i32, bottom: i32) -> i32 {
        while row < bottom && self.line_wraps(index::Line(row)) {
            row += 1;
        }
        row
    }

    fn url_may_continue(&self, piece: &str, line: &str) -> bool {
        url_ends_unfinished(piece) || line.chars().count().saturating_add(8) >= self.size.columns()
    }

    fn line_wraps(&self, line: index::Line) -> bool {
        let last = index::Column(self.size.columns().saturating_sub(1));
        self.model.grid()[line][last]
            .flags
            .contains(term::cell::Flags::WRAPLINE)
    }

    /// Soft-wrapped rows joined into one logical line, and the click column
    /// inside that join. Trailing spaces are kept on wrapping rows so a URL
    /// split at the margin is still one string.
    fn wrapped_line_text(&self, point: index::Point) -> Option<(usize, String)> {
        use grid::Dimensions;
        let point = self.clamp_point(point);
        let top = self.model.grid().topmost_line().0;
        let bottom = self.size.rows() as i32 - 1;
        let mut start = point.line.0;
        while start > top && self.line_wraps(index::Line(start - 1)) {
            start -= 1;
        }
        let mut text = String::new();
        let mut column = 0;
        let mut row = start;
        loop {
            if row == point.line.0 {
                column = text.chars().count() + point.column.0;
            }
            let wraps = self.line_wraps(index::Line(row));
            let mut piece = self.model.bounds_to_string(
                index::Point::new(index::Line(row), index::Column(0)),
                index::Point::new(
                    index::Line(row),
                    index::Column(self.size.columns().saturating_sub(1)),
                ),
            );
            piece = piece.trim_end_matches(&['\r', '\n'][..]).to_owned();
            if !wraps {
                piece = piece.trim_end_matches(' ').to_owned();
            }
            text.push_str(&piece);
            if !wraps || row >= bottom {
                break;
            }
            row += 1;
        }
        Some((column, text))
    }

    /// Cells in the contiguous underlined run containing `point`, or 0 when the
    /// cell itself is not underlined. Used to reject long underlined content as
    /// a link affordance.
    fn underline_run(&self, point: index::Point) -> usize {
        let grid = self.model.grid();
        let underlined = |column: usize| {
            grid[index::Point::new(point.line, index::Column(column))]
                .flags
                .intersects(term::cell::Flags::ALL_UNDERLINES)
        };
        if !underlined(point.column.0) {
            return 0;
        }
        let mut left = point.column.0;
        while left > 0 && underlined(left - 1) {
            left -= 1;
        }
        let mut right = point.column.0;
        while right + 1 < self.size.columns() && underlined(right + 1) {
            right += 1;
        }
        right - left + 1
    }

    fn clamp_point(&self, point: index::Point) -> index::Point {
        use grid::Dimensions;
        index::Point::new(
            index::Line(point.line.0.clamp(
                self.model.grid().topmost_line().0,
                self.size.rows() as i32 - 1,
            )),
            index::Column(point.column.0.min(self.size.columns() - 1)),
        )
    }

    pub fn is_alternate_screen(&self) -> bool {
        self.model.mode().contains(term::TermMode::ALT_SCREEN)
    }

    /// Application cursor keys (DECCKM) or application keypad (DECKPAM).
    pub fn app_keyboard(&self) -> bool {
        self.model
            .mode()
            .intersects(term::TermMode::APP_CURSOR | term::TermMode::APP_KEYPAD)
    }

    /// DECSET 1000/1002/1003. The application asked for mouse reports, so the
    /// wheel belongs to it rather than local history scrolling.
    pub fn reports_mouse(&self) -> bool {
        self.model.mode().intersects(term::TermMode::MOUSE_MODE)
    }

    pub fn sgr_mouse(&self) -> bool {
        self.model.mode().contains(term::TermMode::SGR_MOUSE)
    }

    /// Wheel belongs to the application only when it enabled mouse reporting.
    pub fn wants_wheel(&self) -> bool {
        self.reports_mouse()
    }

    /// Lines between the live tip and the local history viewport. 0 follows
    /// new output; a positive value is how far the user has scrolled up.
    pub fn history_offset(&self) -> usize {
        self.model.grid().display_offset()
    }

    /// Pin the local history viewport. New output keeps this offset so a
    /// scrolled-up view does not walk with the live tip.
    pub fn scroll_history(&mut self, offset: usize) {
        use grid::Dimensions;
        let current = self.model.grid().display_offset();
        let target = offset.min(self.model.grid().history_size());
        let delta = target as i32 - current as i32;
        if delta != 0 {
            self.model
                .grid_mut()
                .scroll_display(grid::Scroll::Delta(delta));
        }
    }
}

fn first_http_url(text: &str) -> Option<&str> {
    let start = text.find("https://").or_else(|| text.find("http://"))?;
    http_url_from(&text[start..])
}

fn http_url_from(text: &str) -> Option<&str> {
    if !text.starts_with("https://") && !text.starts_with("http://") {
        return None;
    }
    let (url, _) = url_line_piece(text)?;
    let min = if url.starts_with("https://") { 8 } else { 7 };
    (url.len() > min).then_some(url)
}

/// One URL-shaped token from a printed row and whether it reaches the end of
/// the URL column. Trailing spaces and a right-aligned message clock count as
/// padding, so a wrap after `?` still joins. The first piece may be only
/// `https://`; a later indented row supplies the host.
fn url_line_piece(text: &str) -> Option<(&str, bool)> {
    let raw_len = text
        .find(|ch: char| {
            ch.is_whitespace()
                || is_box_gutter(ch)
                || matches!(ch, '"' | '\'' | '`' | '<' | '>' | ')' | ']' | '|')
        })
        .unwrap_or(text.len());
    let raw = &text[..raw_len];
    let padding = url_tail_is_padding(&text[raw_len..]);
    let piece = if padding {
        raw.trim_end_matches(['.', ',', ';', '!'])
    } else {
        raw.trim_end_matches(['.', ',', ';', '!', '?'])
    };
    (!piece.is_empty()).then_some((piece, padding && piece.len() == raw.len()))
}

/// An `http(s)` URL that stops on an unfinished marker, followed by a gap of
/// three spaces and more text: a column printed beside the one the URL wraps
/// in, such as a sidebar beside a transcript. Only the URL's first row, and
/// not a row laid out as a table, which has such a gap before the URL too.
fn beside_a_column(line: &str, url_start: usize, piece: &str) -> bool {
    const GAP: &str = "   ";
    let rest = &line[url_start + piece.len()..];
    (piece.starts_with("https://") || piece.starts_with("http://"))
        && url_ends_unfinished(piece)
        && rest.starts_with(GAP)
        && !rest.trim().is_empty()
        && !line[..url_start].trim_start().contains(GAP)
}

/// `- `, `* `, `+ `, `• `, `1. ` or `2) ` opening a Markdown-style list item.
fn starts_list_item(text: &str) -> bool {
    let marker = if text.starts_with(['-', '*', '+', '•']) {
        text.chars().next().map_or(0, char::len_utf8)
    } else {
        let digits = text.len()
            - text
                .trim_start_matches(|ch: char| ch.is_ascii_digit())
                .len();
        if digits == 0 || digits > 3 || !text[digits..].starts_with(['.', ')']) {
            return false;
        }
        digits + 1
    };
    text[marker..].starts_with(' ')
}

fn url_ends_unfinished(piece: &str) -> bool {
    piece
        .chars()
        .last()
        .is_some_and(|last| matches!(last, '/' | '-' | '_' | '?' | '&' | '=' | '%' | '#'))
}

/// Whether `piece`, the first token on the next row, continues `link`.
/// Stopping on an unfinished marker is strong evidence of a wrap; only
/// reaching the margin is weak evidence.
fn continues_link(link: &str, piece: &str, unindented: bool) -> bool {
    // A `/` and then a `/` is the next entry of a list, not one wrapped path.
    if link.ends_with('/') && piece.starts_with('/') {
        return false;
    }
    // A rule such as `---` has no letter or digit.
    if !piece.chars().any(char::is_alphanumeric) {
        return false;
    }
    if unindented {
        // Column zero usually starts a paragraph or a list entry, so it needs
        // strong evidence, a path or query shape, and no link of its own.
        url_ends_unfinished(link)
            && piece.contains(['/', '.', '?', '&', '=', '%', '#', '{'])
            && link_start(piece) != Some(0)
    } else {
        // After weak evidence, a label such as `exec:` starts a sentence.
        url_ends_unfinished(link) || !piece.ends_with(':')
    }
}

/// One whole `http(s)` URL, or an absolute path with at least two slashes
/// (`/home/user/file`). `//` is a comment marker, not a path.
fn acceptable_link(text: &str) -> bool {
    if let Some(path) = text.strip_prefix('/') {
        return !path.starts_with('/') && path.contains('/');
    }
    http_url_from(text).is_some_and(|parsed| parsed.len() == text.len())
}

/// The `http(s)` URL or absolute path covering `column`.
fn link_at(text: &str, column: usize) -> Option<&str> {
    let mut offset = 0;
    while let Some(relative) = link_start(&text[offset..]) {
        let start = offset + relative;
        let Some((link, _)) = url_line_piece(&text[start..]) else {
            offset = start + 1;
            continue;
        };
        let start_column = text[..start].chars().count();
        if acceptable_link(link)
            && (start_column..start_column + link.chars().count()).contains(&column)
        {
            return Some(link);
        }
        offset = start + link.len();
    }
    None
}

/// Earliest `http(s)://` or absolute path. A path starts the text or follows
/// whitespace or a quote, so the `/` in `https://host/a` stays in its URL.
fn link_start(text: &str) -> Option<usize> {
    let mut previous = None;
    for (at, ch) in text.char_indices() {
        let rest = &text[at..];
        if rest.starts_with("https://") || rest.starts_with("http://") {
            return Some(at);
        }
        let opens_path =
            |before: char| before.is_whitespace() || matches!(before, '\'' | '"' | '`');
        if ch == '/' && previous.is_none_or(opens_path) {
            return Some(at);
        }
        previous = Some(ch);
    }
    None
}

fn url_tail_is_padding(rest: &str) -> bool {
    let rest = rest.trim();
    rest.is_empty() || looks_like_clock(rest)
}

fn looks_like_clock(text: &str) -> bool {
    let (time, suffix) = match text.split_once(char::is_whitespace) {
        Some((time, rest)) => (time, rest.trim()),
        None => (text, ""),
    };
    let Some((hours, minutes)) = time.split_once(':') else {
        return false;
    };
    if hours.is_empty()
        || hours.len() > 2
        || minutes.len() != 2
        || !hours.bytes().all(|b| b.is_ascii_digit())
        || !minutes.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(hour) = hours.parse::<u8>() else {
        return false;
    };
    let Ok(minute) = minutes.parse::<u8>() else {
        return false;
    };
    if minute > 59 {
        return false;
    }
    match suffix {
        "" => hour <= 23,
        "AM" | "PM" | "am" | "pm" | "Am" | "Pm" => hour <= 12,
        _ => false,
    }
}

fn is_box_gutter(ch: char) -> bool {
    matches!(
        ch,
        '│' | '┃' | '║' | '┆' | '┊' | '╎' | '╏' | '├' | '┤' | '╟' | '╢' | '╠' | '╣'
    )
}

/// Strip a TUI vertical border so a URL wrapped inside a box still joins.
/// Returns the left-gutter width in cells and the remaining text.
fn line_without_box_gutter(line: &str) -> (usize, &str) {
    let mut s = line.trim_end();
    s = s.trim_end_matches(is_box_gutter).trim_end();
    let spaces = s.len() - s.trim_start_matches(' ').len();
    let after_spaces = &s[spaces..];
    match after_spaces.chars().next() {
        Some(ch) if is_box_gutter(ch) => (
            s[..spaces].chars().count() + 1,
            &after_spaces[ch.len_utf8()..],
        ),
        _ => (0, s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carriage_return_and_ansi_are_emulated_not_stripped() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        terminal.feed(b"working\r\x1b[2K\x1b[32mdone\x1b[0m");
        assert_eq!(terminal.screen_lines()[0], "done");
    }

    #[test]
    fn visible_lines_follow_the_scrolled_back_viewport() {
        let mut terminal = Terminal::new(core::Size::new(20, 3).unwrap(), 50);
        for line in 1..=10 {
            terminal.feed(format!("line {line}\r\n").as_bytes());
        }
        assert_eq!(terminal.visible_lines(), terminal.screen_lines());
        terminal.scroll_history(4);
        assert_eq!(terminal.visible_lines(), ["line 5", "line 6", "line 7"]);
        assert_eq!(terminal.screen_lines(), ["line 9", "line 10", ""]);
    }

    #[test]
    fn a_long_drag_never_drops_output() {
        let mut terminal = Terminal::new(core::Size::new(20, 3).unwrap(), 0);
        terminal.hold_output(true);
        let chunk = "x".repeat(19) + "\r\n";
        for _ in 0..(MAX_HELD_OUTPUT / chunk.len() + 10) {
            terminal.feed(chunk.as_bytes());
        }
        terminal.feed(b"END");
        terminal.hold_output(false);
        assert_eq!(terminal.screen_lines()[2], "END");
    }

    #[test]
    fn alternate_screen_restores_primary_content() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        terminal.feed(b"primary\x1b[?1049h\x1b[Halternate");
        assert!(terminal.is_alternate_screen());
        assert_eq!(terminal.screen_lines()[0], "alternate");
        terminal.feed(b"\x1b[?1049l");
        assert!(!terminal.is_alternate_screen());
        assert_eq!(terminal.screen_lines()[0], "primary");
    }

    fn line_text(terminal: &Terminal, line: i32) -> String {
        let columns = terminal.size().columns();
        terminal
            .model
            .bounds_to_string(
                index::Point::new(index::Line(line), index::Column(0)),
                index::Point::new(index::Line(line), index::Column(columns.saturating_sub(1))),
            )
            .trim_end()
            .to_owned()
    }

    #[test]
    fn scrolled_history_stays_put_when_a_line_is_appended() {
        use grid::Dimensions;
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 8);
        for i in 0..12 {
            terminal.feed(format!("line{i:02}\r\n").as_bytes());
        }
        assert_eq!(terminal.model().grid().history_size(), 8);
        terminal.scroll_history(3);
        let offset = terminal.history_offset();
        assert_eq!(offset, 3);
        let shown = line_text(&terminal, -(offset as i32));
        assert!(!shown.is_empty(), "{shown:?}");
        terminal.feed(b"ping\r\n");
        let offset_after = terminal.history_offset();
        assert_eq!(offset_after, offset + 1);
        assert_eq!(line_text(&terminal, -(offset_after as i32)), shown);
    }

    #[test]
    fn osc8_hyperlink_is_stored_on_the_cell() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        terminal.feed(b"\x1b]8;;https://example.com/login\x07here\x1b]8;;\x07.");
        assert_eq!(
            terminal
                .hyperlink_at(index::Point::new(index::Line(0), index::Column(0)))
                .as_deref(),
            Some("https://example.com/login")
        );
        assert_eq!(
            terminal
                .hyperlink_at(index::Point::new(index::Line(0), index::Column(3)))
                .as_deref(),
            Some("https://example.com/login")
        );
        assert!(
            terminal
                .hyperlink_at(index::Point::new(index::Line(0), index::Column(4)))
                .is_none()
        );
    }

    #[test]
    fn osc8_st_terminator_is_stored_on_the_cell() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        terminal.feed(b"\x1b]8;;https://example.com/st\x1b\\here\x1b]8;;\x1b\\.");
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(1)))
                .as_deref(),
            Some("https://example.com/st")
        );
    }

    #[test]
    fn underlined_here_copies_a_nearby_http_url() {
        let mut terminal = Terminal::new(core::Size::new(40, 4).unwrap(), 0);
        terminal.feed(b"\x1b[4mhere\x1b[0m to copy\r\nhttps://auth.example/device\r\n");
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(1)))
                .as_deref(),
            Some("https://auth.example/device")
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(4)))
                .as_deref(),
            Some("https://auth.example/device")
        );
        assert!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(8)))
                .is_none(),
            "plain text next to the underline is not a link"
        );
    }

    #[test]
    fn a_long_underlined_run_near_a_url_is_content_not_a_link() {
        let mut terminal = Terminal::new(core::Size::new(80, 4).unwrap(), 0);
        // A whole underlined sentence is ordinary content; a URL one line away
        // must not turn it into a click target.
        terminal.feed(
            b"\x1b[4mthis entire sentence is underlined and clearly is not a link\x1b[0m\r\nhttps://not.a.link/here\r\n",
        );
        assert!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(3)))
                .is_none(),
            "a long underlined run is content, not a link affordance"
        );
    }

    #[test]
    fn an_underlined_affordance_two_lines_from_a_url_is_not_a_link() {
        let mut terminal = Terminal::new(core::Size::new(40, 5).unwrap(), 0);
        // Only adjacent lines count; a URL two rows away is too far to associate.
        terminal.feed(b"\x1b[4mhere\x1b[0m\r\nfiller line\r\nhttps://far.example/x\r\n");
        assert!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(1)))
                .is_none(),
            "a URL two lines away is not associated with the affordance"
        );
    }

    #[test]
    fn a_url_split_across_wrapped_rows_copies_in_one_piece() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        terminal.feed(b"https://example.com/wrap-path");
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(2)))
                .as_deref(),
            Some("https://example.com/wrap-path")
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(2)))
                .as_deref(),
            Some("https://example.com/wrap-path"),
            "the continuation row is the same URL"
        );
    }

    #[test]
    fn a_near_margin_url_does_not_swallow_the_next_sentence() {
        let mut terminal = Terminal::new(core::Size::new(72, 6).unwrap(), 0);
        terminal.feed(
            concat!(
                "! Failed opening a web browser at https://github.com/login/device\r\n",
                "  exec: \"none\": executable file not found in $PATH\r\n",
            )
            .as_bytes(),
        );
        let column = "! Failed opening a web browser at ".chars().count();
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(column)))
                .as_deref(),
            Some("https://github.com/login/device")
        );
        assert!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(2)))
                .is_none(),
            "the following sentence stays a separate row"
        );
    }

    #[test]
    fn urls_and_local_paths_join_across_unindented_rows() {
        // 120 columns keeps these short rows as hard breaks. The rows are the
        // wrapped paste as printed.
        let mut terminal = Terminal::new(core::Size::new(120, 16).unwrap(), 0);
        terminal.feed(
            concat!(
                "PNG: https://files.example.com/storage/s11/\r\n",
                "cluster/api/v1/fetch_file?path=/home/\r\n",
                "user/perf/realtime_pct_comparison.png\r\n",
                "SVG: https://files.example.com/storage/s11/\r\n",
                "cluster/api/v1/fetch_file?path=/home/\r\n",
                "user/perf/realtime_pct_comparison.svg\r\n",
                "Local files: /home/user/perf/\r\n",
                "realtime_pct_comparison.{png,svg} (generated by /\r\n",
                "home/user/perf/plot_realtime_bars.py).\r\n",
            )
            .as_bytes(),
        );
        let png = concat!(
            "https://files.example.com/storage/s11/",
            "cluster/api/v1/fetch_file?path=/home/",
            "user/perf/realtime_pct_comparison.png",
        );
        let svg = concat!(
            "https://files.example.com/storage/s11/",
            "cluster/api/v1/fetch_file?path=/home/",
            "user/perf/realtime_pct_comparison.svg",
        );
        let files = "/home/user/perf/realtime_pct_comparison.{png,svg}";
        let script = "/home/user/perf/plot_realtime_bars.py";
        let dest = |line, column| {
            terminal.link_destination(index::Point::new(index::Line(line), index::Column(column)))
        };

        let https = "PNG: ".chars().count();
        assert_eq!(dest(0, https).as_deref(), Some(png));
        assert_eq!(dest(1, 0).as_deref(), Some(png));
        assert_eq!(dest(2, 0).as_deref(), Some(png));
        assert!(dest(0, 0).is_none(), "the PNG label is prose");

        let svg_https = "SVG: ".chars().count();
        assert_eq!(dest(3, svg_https).as_deref(), Some(svg));
        assert_eq!(dest(4, 10).as_deref(), Some(svg));
        assert_eq!(dest(5, 0).as_deref(), Some(svg));
        assert!(dest(3, 0).is_none(), "the SVG label is prose");

        let path = "Local files: ".chars().count();
        assert_eq!(dest(6, path).as_deref(), Some(files));
        let brace = "realtime_pct_comparison.".chars().count();
        assert_eq!(dest(7, brace).as_deref(), Some(files));
        let slash = "realtime_pct_comparison.{png,svg} (generated by "
            .chars()
            .count();
        assert_eq!(dest(7, slash).as_deref(), Some(script));
        assert_eq!(dest(8, 4).as_deref(), Some(script));
        let generated = "realtime_pct_comparison.{png,svg} (".chars().count();
        assert!(
            dest(7, generated).is_none(),
            "the words between the two paths stay prose"
        );
    }

    #[test]
    fn indented_bullet_links_stop_at_the_next_bullet() {
        // A Markdown list wrapped at path separators into a 60-column pane:
        // each bullet's continuation is indented two columns past its dash.
        // The last row of each link ends within a few columns of the margin,
        // and the next bullet's dash must not join it.
        let rows = [
            "     - PNG: https://files.example.invalid/store_service/s11/",
            "       cluster/api/v1/fetch_file_from_store?path=/home/",
            "       localuser/project-perf/realtime_pct_comparison.png",
            "     - SVG: https://files.example.invalid/store_service/s11/",
            "       cluster/api/v1/fetch_file_from_store?path=/home/",
            "       localuser/project-perf/realtime_pct_comparison.svg",
            "     - Local files: /home/localuser/project-perf/",
            "       realtime_pct_comparison.{png,svg} (generated by /",
            "       home/localuser/project-perf/plot_realtime_bars.py).",
        ];
        let png = concat!(
            "https://files.example.invalid/store_service/s11/",
            "cluster/api/v1/fetch_file_from_store?path=/home/",
            "localuser/project-perf/realtime_pct_comparison.png",
        );
        let svg = concat!(
            "https://files.example.invalid/store_service/s11/",
            "cluster/api/v1/fetch_file_from_store?path=/home/",
            "localuser/project-perf/realtime_pct_comparison.svg",
        );
        let files = "/home/localuser/project-perf/realtime_pct_comparison.{png,svg}";
        let script = "/home/localuser/project-perf/plot_realtime_bars.py";
        for columns in [60, 62, 64, 80] {
            let mut terminal = Terminal::new(core::Size::new(columns, 12).unwrap(), 0);
            for row in rows {
                terminal.feed(row.as_bytes());
                terminal.feed(b"\r\n");
            }
            let dest = |line, column| {
                terminal
                    .link_destination(index::Point::new(index::Line(line), index::Column(column)))
            };
            let https = "     - PNG: ".chars().count();
            assert_eq!(dest(0, https).as_deref(), Some(png), "{columns} columns");
            assert_eq!(dest(1, 7).as_deref(), Some(png), "{columns} columns");
            assert_eq!(dest(2, 7).as_deref(), Some(png), "{columns} columns");
            assert_eq!(dest(3, https).as_deref(), Some(svg), "{columns} columns");
            assert_eq!(dest(4, 7).as_deref(), Some(svg), "{columns} columns");
            assert_eq!(dest(5, 7).as_deref(), Some(svg), "{columns} columns");
            assert!(
                dest(3, 5).is_none(),
                "the dash is a bullet, {columns} columns"
            );
            let path = "     - Local files: ".chars().count();
            assert_eq!(dest(6, path).as_deref(), Some(files), "{columns} columns");
            assert_eq!(dest(7, 7).as_deref(), Some(files), "{columns} columns");
            let slash = "       realtime_pct_comparison.{png,svg} (generated by "
                .chars()
                .count();
            assert_eq!(dest(7, slash).as_deref(), Some(script), "{columns} columns");
            assert_eq!(dest(8, 7).as_deref(), Some(script), "{columns} columns");
        }
    }

    #[test]
    fn a_continuation_ends_where_a_row_steps_back_out_of_its_indent() {
        // No bullet: only the indent tells the third row apart.
        let mut terminal = Terminal::new(core::Size::new(40, 4).unwrap(), 0);
        terminal.feed(
            concat!(
                "  see https://example.com/reports/\r\n",
                "      2026/q3/\r\n",
                "    archive/old.txt\r\n",
            )
            .as_bytes(),
        );
        let dest = |line, column| {
            terminal.link_destination(index::Point::new(index::Line(line), index::Column(column)))
        };
        let expected = "https://example.com/reports/2026/q3/";
        assert_eq!(dest(0, 6).as_deref(), Some(expected));
        assert_eq!(dest(1, 6).as_deref(), Some(expected));
        assert!(dest(2, 4).is_none(), "{:?}", dest(2, 4));
    }

    #[test]
    fn a_numbered_item_does_not_join_the_link_above() {
        // The second item is not indented less than the first, so only its
        // marker shows it starts a new block.
        let mut terminal = Terminal::new(core::Size::new(40, 4).unwrap(), 0);
        terminal.feed(b" 1. https://example.com/reports/\r\n 2. https://example.com/archive/\r\n");
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(4)))
                .as_deref(),
            Some("https://example.com/reports/")
        );
    }

    #[test]
    fn a_path_beside_a_description_stays_on_its_row() {
        // A two-column listing: only an `http(s)` URL joins across a gap.
        let mut terminal = Terminal::new(core::Size::new(60, 4).unwrap(), 0);
        terminal.feed(b"  /usr/lib/      shared libraries\r\n  bin/           programs\r\n");
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(2)))
                .as_deref(),
            Some("/usr/lib/")
        );
    }

    #[test]
    fn a_rule_line_does_not_join_a_link() {
        let mut terminal = Terminal::new(core::Size::new(40, 4).unwrap(), 0);
        terminal.feed(b"  https://example.com/a/very/long/path/\r\n  ---\r\n");
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(2)))
                .as_deref(),
            Some("https://example.com/a/very/long/path/")
        );
    }

    #[test]
    fn a_path_wrapped_at_the_first_column_still_joins() {
        let mut terminal = Terminal::new(core::Size::new(40, 4).unwrap(), 0);
        terminal.feed(b"/home/localuser/project-perf/\r\nresults/plot.png\r\n");
        let dest = |line, column| {
            terminal.link_destination(index::Point::new(index::Line(line), index::Column(column)))
        };
        let expected = "/home/localuser/project-perf/results/plot.png";
        assert_eq!(dest(0, 0).as_deref(), Some(expected));
        assert_eq!(dest(1, 0).as_deref(), Some(expected));
    }

    #[test]
    fn a_link_beside_a_sidebar_joins_its_next_row() {
        // A transcript with a cost sidebar printed to its right. The URL
        // stops on `/` at the transcript's margin and the sidebar's text
        // follows after a gap; the path continues on the next indented row.
        let mut terminal = Terminal::new(core::Size::new(120, 4).unwrap(), 0);
        terminal.feed(
            concat!(
                " Prototyped the dedicated \"sync worker\" thread inside https://git.example.invalid/      $41.31 spent\r\n",
                " projects/tools/pull/7348 (commit 2ecb2db2c1, touching only simulator/engines/\r\n",
                " sync_system.{hpp,cpp}):\r\n",
            )
            .as_bytes(),
        );
        let expected = "https://git.example.invalid/projects/tools/pull/7348";
        let https = " Prototyped the dedicated \"sync worker\" thread inside "
            .chars()
            .count();
        let dest = |line, column| {
            terminal.link_destination(index::Point::new(index::Line(line), index::Column(column)))
        };
        assert_eq!(dest(0, https).as_deref(), Some(expected));
        assert_eq!(dest(1, 3).as_deref(), Some(expected));
        let spent = " Prototyped the dedicated \"sync worker\" thread inside https://git.example.invalid/      $"
            .chars()
            .count();
        assert!(
            dest(0, spent).is_none(),
            "the sidebar is not part of the link"
        );
    }

    #[test]
    fn a_table_keeps_each_cell_to_itself() {
        let mut terminal = Terminal::new(core::Size::new(80, 6).unwrap(), 0);
        terminal.feed(
            concat!(
                "  src/      /home/user/src/      sources\r\n",
                "  build/    /home/user/build/    outputs\r\n",
                "  docs      https://example.com/docs/    reference\r\n",
                "  api       https://example.com/api/     endpoints\r\n",
            )
            .as_bytes(),
        );
        let dest = |line, column| {
            terminal.link_destination(index::Point::new(index::Line(line), index::Column(column)))
        };
        let cell = "  src/      ".chars().count();
        assert_eq!(dest(0, cell).as_deref(), Some("/home/user/src/"));
        assert_eq!(dest(2, cell).as_deref(), Some("https://example.com/docs/"));
    }

    #[test]
    fn a_finished_link_beside_other_text_stays_on_its_row() {
        // A gap alone is not a column: a link that does not end on an
        // unfinished marker keeps its own row.
        let mut terminal = Terminal::new(core::Size::new(80, 4).unwrap(), 0);
        terminal.feed(b" See https://example.com/docs      $1.00 spent\r\n and then run it.\r\n");
        let https = " See ".chars().count();
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(https)))
                .as_deref(),
            Some("https://example.com/docs")
        );
    }

    #[test]
    fn an_unindented_query_continues_on_the_next_row() {
        let mut terminal = Terminal::new(core::Size::new(80, 4).unwrap(), 0);
        terminal.feed(b"https://mlp.example/fetch?\r\nfile=realtime.png\r\n");
        let expected = "https://mlp.example/fetch?file=realtime.png";
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(0)))
                .as_deref(),
            Some(expected)
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(0)))
                .as_deref(),
            Some(expected),
            "the query value on the next row belongs to the URL"
        );
    }

    #[test]
    fn an_unindented_sentence_after_a_slash_stays_prose() {
        let mut terminal = Terminal::new(core::Size::new(80, 4).unwrap(), 0);
        terminal.feed(b"Docs live at https://example.com/docs/\r\nThen read the guide.\r\n");
        let https = "Docs live at ".chars().count();
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(https)))
                .as_deref(),
            Some("https://example.com/docs/")
        );
        assert!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(0)))
                .is_none()
        );
    }

    #[test]
    fn an_indented_continuation_keeps_every_url_character() {
        let cases = [
            (
                "  https://example.com/search?\r\n  t=12:30&q=x\r\n",
                "https://example.com/search?t=12:30&q=x",
            ),
            (
                "  https://www.google.com/maps/place/\r\n  @37.4,-122.0,17z/data=!3m1!4b1\r\n",
                "https://www.google.com/maps/place/@37.4,-122.0,17z/data=!3m1!4b1",
            ),
            (
                "  https://ru.wikipedia.org/wiki/\r\n  Москва\r\n",
                "https://ru.wikipedia.org/wiki/Москва",
            ),
        ];
        for (rows, expected) in cases {
            let mut terminal = Terminal::new(core::Size::new(50, 4).unwrap(), 0);
            terminal.feed(rows.as_bytes());
            assert_eq!(
                terminal
                    .link_destination(index::Point::new(index::Line(1), index::Column(3)))
                    .as_deref(),
                Some(expected),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn a_list_of_slash_terminated_links_stays_separate() {
        let cases = [
            ("/etc/apt/\r\n/etc/ssh/\r\n/etc/ufw/\r\n", 0, "/etc/apt/"),
            ("  /etc/apt/\r\n  /etc/ssh/\r\n", 2, "/etc/apt/"),
            (
                "https://a.example/x/\r\nhttps://b.example/y/\r\n",
                0,
                "https://a.example/x/",
            ),
        ];
        for (rows, column, expected) in cases {
            let mut terminal = Terminal::new(core::Size::new(80, 4).unwrap(), 0);
            terminal.feed(rows.as_bytes());
            assert_eq!(
                terminal
                    .link_destination(index::Point::new(index::Line(0), index::Column(column)))
                    .as_deref(),
                Some(expected),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn an_absolute_path_is_a_link_however_it_wraps() {
        let dest = |columns, rows: &str, line, column| {
            let mut terminal = Terminal::new(core::Size::new(columns, 4).unwrap(), 0);
            terminal.feed(rows.as_bytes());
            terminal.link_destination(index::Point::new(index::Line(line), index::Column(column)))
        };
        let path = "/home/user/out/plot.png";
        assert_eq!(
            dest(80, "Saved to /home/user/out/plot.png.\r\n", 0, 12).as_deref(),
            Some(path),
            "one row, without the sentence's period"
        );
        assert_eq!(
            dest(20, "Saved to /home/user/out/plot.png\r\n", 1, 2).as_deref(),
            Some(path),
            "soft-wrapped at the terminal margin"
        );
        assert_eq!(
            dest(
                80,
                "wrote `/home/user/out/plot.png` and '/home/user/b/c'\r\n",
                0,
                8
            )
            .as_deref(),
            Some(path),
            "a Markdown code span or quote is not part of the path"
        );
        assert!(dest(80, "  // see /tmp for logs\r\n", 0, 2).is_none());
        assert!(dest(80, "  // see /tmp for logs\r\n", 0, 10).is_none());
        assert!(
            dest(80, "src/main.rs and ./run/me\r\n", 0, 5).is_none(),
            "a relative path is not a link"
        );
    }

    #[test]
    fn grok_hard_wrapped_urls_copy_without_indentation() {
        let mut terminal = Terminal::new(core::Size::new(80, 6).unwrap(), 0);
        terminal.feed(
            concat!(
                "  \x1b[4mcompare\x1b[0m (https://tclips.ap.tesla.services/viz?id=part-\r\n",
                "  two&ids=three%2Cfour)\r\n",
            )
            .as_bytes(),
        );
        let expected = concat!(
            "https://tclips.ap.tesla.services/viz?id=part-",
            "two&ids=three%2Cfour",
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(20)))
                .as_deref(),
            Some(expected)
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(4)))
                .as_deref(),
            Some(expected),
            "the indented continuation belongs to the same URL"
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(4)))
                .as_deref(),
            Some(expected),
            "a short underlined affordance on the starting row uses the whole URL"
        );
    }

    #[test]
    fn grok_wraps_a_url_before_the_message_clock() {
        let mut terminal = Terminal::new(core::Size::new(160, 6).unwrap(), 0);
        let line1 = concat!(
            "     The PR 338 watcher exited because that cohort finished. ",
            "The writeup is already on PR 338 (https://github.com/kvark/meganeura/       12:23 AM",
        );
        terminal.feed(format!("{line1}\r\n     pull/338).\r\n").as_bytes());
        let expected = "https://github.com/kvark/meganeura/pull/338";
        let url_col = line1.find("https://").expect("url");
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(url_col)))
                .as_deref(),
            Some(expected)
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(5)))
                .as_deref(),
            Some(expected),
            "the indented continuation after the clock belongs to the same URL"
        );
    }

    #[test]
    fn grok_can_hard_wrap_after_the_query_marker() {
        let mut terminal = Terminal::new(core::Size::new(80, 6).unwrap(), 0);
        terminal.feed(
            concat!(
                "  \x1b[4mcompare\x1b[0m (https://tclips.ap.tesla.services/viz?\r\n",
                "  id=part-two&ids=three%2Cfour)\r\n",
            )
            .as_bytes(),
        );
        let expected = "https://tclips.ap.tesla.services/viz?id=part-two&ids=three%2Cfour";
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(20)))
                .as_deref(),
            Some(expected)
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(4)))
                .as_deref(),
            Some(expected),
            "the query continues on the next indented row"
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(4)))
                .as_deref(),
            Some(expected),
            "a short underlined affordance on the starting row uses the whole URL"
        );

        let mut sentence = Terminal::new(core::Size::new(80, 4).unwrap(), 0);
        sentence.feed(b"See https://example.com? Then continue.\r\n");
        assert_eq!(
            sentence
                .link_destination(index::Point::new(index::Line(0), index::Column(10)))
                .as_deref(),
            Some("https://example.com"),
            "a mid-line question mark is still sentence punctuation"
        );
    }

    #[test]
    fn grok_can_hard_wrap_immediately_after_the_scheme() {
        let mut terminal = Terminal::new(core::Size::new(80, 6).unwrap(), 0);
        terminal.feed(
            concat!(
                "  compare (https://\r\n",
                "  tclips.ap.tesla.services/viz?id=part-\r\n",
                "  two&ids=three%2Cfour)\r\n",
            )
            .as_bytes(),
        );
        let expected = concat!(
            "https://tclips.ap.tesla.services/viz?id=part-",
            "two&ids=three%2Cfour",
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(15)))
                .as_deref(),
            Some(expected)
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(2), index::Column(5)))
                .as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn a_url_wrapped_inside_a_tui_box_copies_in_one_piece() {
        let mut terminal = Terminal::new(core::Size::new(80, 8).unwrap(), 0);
        terminal.feed(
            concat!(
                "│   Checked just now: https://changelogs.ubuntu.com/meta-            │\r\n",
                "│   release still ends at 26.04.1, and in meta-release-              │\r\n",
                "│   development Stonking is still Supported: 0. The 26.10            │\r\n",
            )
            .as_bytes(),
        );
        let expected = "https://changelogs.ubuntu.com/meta-release";
        let https_col = "│   Checked just now: ".chars().count();
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(https_col)))
                .as_deref(),
            Some(expected)
        );
        let release_col = "│   ".chars().count();
        assert_eq!(
            terminal
                .link_destination(index::Point::new(
                    index::Line(1),
                    index::Column(release_col)
                ))
                .as_deref(),
            Some(expected),
            "the boxed continuation belongs to the same URL"
        );

        let mut padded = Terminal::new(core::Size::new(80, 6).unwrap(), 0);
        padded.feed(
            concat!(
                " │   Checked just now: https://changelogs.ubuntu.com/meta-           │\r\n",
                " │   release still ends at 26.04.1\r\n",
            )
            .as_bytes(),
        );
        assert_eq!(
            padded
                .link_destination(index::Point::new(
                    index::Line(0),
                    index::Column(" │   Checked just now: ".chars().count())
                ))
                .as_deref(),
            Some(expected),
            "a space before the box gutter still joins"
        );
    }

    #[test]
    fn an_indented_new_line_is_not_automatically_part_of_a_url() {
        let mut terminal = Terminal::new(core::Size::new(80, 4).unwrap(), 0);
        terminal.feed(b"https://example.com/complete\r\n     ordinary prose\r\n");
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(10)))
                .as_deref(),
            Some("https://example.com/complete")
        );
        assert!(
            terminal
                .link_destination(index::Point::new(index::Line(1), index::Column(8)))
                .is_none()
        );
    }

    #[test]
    fn synchronized_updates_are_not_shown_until_esu() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        terminal.feed(b"old");
        terminal.feed(b"\x1b[?2026h\x1b[2J\x1b[Hnew");
        assert_eq!(
            terminal.screen_lines()[0],
            "old",
            "a Grok/OpenTUI BSU must not paint the erase"
        );
        assert!(terminal.sync_pending());
        terminal.feed(b"\x1b[?2026l");
        assert!(!terminal.sync_pending());
        assert_eq!(terminal.screen_lines()[0], "new");
    }

    #[test]
    fn osc8_wins_over_a_nearby_visible_url() {
        let mut terminal = Terminal::new(core::Size::new(40, 4).unwrap(), 0);
        terminal.feed(
            b"\x1b]8;;https://copied.example/a\x07\x1b[4mhere\x1b]8;;\x07\x1b[0m\r\nhttps://other.example/b\r\n",
        );
        assert_eq!(
            terminal
                .link_destination(index::Point::new(index::Line(0), index::Column(0)))
                .as_deref(),
            Some("https://copied.example/a")
        );
    }

    #[test]
    fn mouse_reporting_owns_the_wheel_alternate_screen_does_not() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        assert!(!terminal.reports_mouse());
        assert!(!terminal.wants_wheel());
        terminal.feed(b"\x1b[?1000h\x1b[?1006h");
        assert!(terminal.reports_mouse());
        assert!(terminal.sgr_mouse());
        assert!(terminal.wants_wheel());
        terminal.feed(b"\x1b[?1000l\x1b[?1006l\x1b[?1049h");
        assert!(!terminal.reports_mouse());
        assert!(terminal.is_alternate_screen());
        assert!(
            !terminal.wants_wheel(),
            "alt screen without mouse must not synthesize keys for the wheel"
        );
        assert!(!terminal.app_keyboard());
        terminal.feed(b"\x1b[?1h\x1b=");
        assert!(terminal.app_keyboard());
    }

    #[test]
    fn unicode_survives_bytewise_input() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        for byte in "café 界 e\u{301}".as_bytes() {
            terminal.feed(std::slice::from_ref(byte));
        }
        assert_eq!(terminal.screen_lines()[0], "café 界 e\u{301}");
    }
    #[test]
    fn a_collapsed_drag_has_no_range_until_it_moves() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 0);
        terminal.feed(b"hello world");
        terminal.begin_selection(
            index::Point::new(index::Line(0), index::Column(0)),
            index::Side::Left,
            selection::SelectionType::Simple,
        );
        assert!(
            terminal.selection_range().is_none(),
            "a one-cell Simple selection is not a range; drag update must not wait for one"
        );
        terminal.update_selection(
            index::Point::new(index::Line(0), index::Column(4)),
            index::Side::Right,
        );
        assert!(terminal.selection_range().is_some());
        assert_eq!(terminal.selected_text().as_deref(), Some("hello"));
    }

    #[test]
    fn local_copy_preserves_soft_wraps_wide_and_combining_characters() {
        let mut terminal = Terminal::new(core::Size::new(8, 3).unwrap(), 20);
        terminal.feed("abcdefghij界e\u{301}".as_bytes());
        terminal.begin_selection(
            index::Point::new(index::Line(0), index::Column(0)),
            index::Side::Left,
            selection::SelectionType::Simple,
        );
        terminal.update_selection(
            index::Point::new(index::Line(1), index::Column(4)),
            index::Side::Right,
        );
        assert_eq!(
            terminal.selected_text().as_deref(),
            Some("abcdefghij界e\u{301}")
        );
    }

    #[test]
    fn selection_moves_with_incoming_scroll_without_copying_new_text() {
        let mut terminal = Terminal::new(core::Size::new(10, 2).unwrap(), 20);
        terminal.feed(b"alpha\r\nbeta");
        terminal.begin_selection(
            index::Point::new(index::Line(0), index::Column(0)),
            index::Side::Left,
            selection::SelectionType::Simple,
        );
        terminal.update_selection(
            index::Point::new(index::Line(0), index::Column(4)),
            index::Side::Right,
        );
        terminal.feed(b"\r\ngamma");
        assert_eq!(terminal.selected_text().as_deref(), Some("alpha"));
        assert_eq!(
            terminal.selection_range().unwrap().start.line,
            index::Line(-1)
        );
    }

    #[test]
    fn held_output_does_not_move_text_during_a_drag() {
        let mut terminal = Terminal::new(core::Size::new(20, 4).unwrap(), 20);
        terminal.feed(b"hello");
        terminal.hold_output(true);
        terminal.begin_selection(
            index::Point::new(index::Line(0), index::Column(0)),
            index::Side::Left,
            selection::SelectionType::Simple,
        );
        terminal.update_selection(
            index::Point::new(index::Line(0), index::Column(4)),
            index::Side::Right,
        );
        terminal.feed(b"\x1b[2J\x1b[Hxxxx");
        assert_eq!(terminal.screen_lines()[0], "hello");
        assert_eq!(terminal.selected_text().as_deref(), Some("hello"));
        terminal.hold_output(false);
        assert_eq!(terminal.screen_lines()[0], "xxxx");
        assert!(terminal.selected_text().is_none());
    }
}
