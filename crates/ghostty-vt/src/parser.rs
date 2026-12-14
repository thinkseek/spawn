//! VT100/xterm screen buffer, ANSI/OSC/CSI/DCS parser, and OSC 7501 status decoder.

use std::collections::{BTreeSet, VecDeque};
use std::io::Write as _;

use serde::{Deserialize, Serialize};

use crate::width::char_width;
use crate::{StatusReport, Terminal};

pub(crate) const CONTINUATION_MAX_BYTES: usize = 64 * 1024;
pub(crate) const SNAPSHOT_VERSION: u32 = 1;
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_CSI_PARAMS: usize = 32;
const SGR_CODES: [u16; 8] = [1, 2, 3, 4, 5, 7, 8, 9];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct Style {
    pub attrs: u16,
    pub fg: Color,
    pub bg: Color,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cell {
    pub text: String,
    pub width: u8,
    pub style: Style,
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank(Style::default())
    }
}

impl Cell {
    fn blank(style: Style) -> Self {
        Self {
            text: " ".into(),
            width: 1,
            style,
        }
    }

    fn as_str(&self) -> &str {
        if self.text.is_empty() {
            " "
        } else {
            &self.text
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Row {
    pub cells: Vec<Cell>,
    pub soft_wrapped: bool,
}

impl Row {
    fn blank(cols: usize, style: Style) -> Self {
        Self {
            cells: vec![Cell::blank(style); cols],
            soft_wrapped: false,
        }
    }

    fn plain_trimmed(&self) -> String {
        let mut s = String::with_capacity(self.cells.len());
        for cell in self.cells.iter().filter(|c| c.width > 0) {
            s.push_str(cell.as_str());
        }
        s.trim_end_matches(' ').to_string()
    }

    fn padded_text(&self, cols: usize) -> String {
        let (mut s, mut used) = (String::with_capacity(cols), 0usize);
        for cell in self.cells.iter().filter(|c| c.width > 0) {
            let w = usize::from(cell.width);
            if used + w > cols {
                break;
            }
            s.push_str(cell.as_str());
            used += w;
        }
        s.extend(std::iter::repeat_n(' ', cols.saturating_sub(used)));
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum G0Charset {
    #[default]
    Ascii,
    LineDrawing,
}

impl Serialize for G0Charset {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bool(*self == Self::LineDrawing)
    }
}

impl<'de> Deserialize<'de> for G0Charset {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(if bool::deserialize(d)? {
            Self::LineDrawing
        } else {
            Self::Ascii
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct CursorState {
    pub col: usize,
    pub row: usize,
    pub style: Style,
    pub origin_mode: bool,
    pub wrap_next: bool,
    #[serde(rename = "g0_line_drawing")]
    pub g0_charset: G0Charset,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BufferState {
    pub cols: usize,
    pub rows: usize,
    pub lines: Vec<Row>,
    pub scrollback: VecDeque<Row>,
    pub max_scrollback_bytes: usize,
    pub scrollback_bytes: usize,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    pub cursor: CursorState,
    pub saved_cursor: Option<CursorState>,
    pub kitty_stack: Vec<u8>,
}

fn last_non_empty_row(rows: &[&Row]) -> usize {
    rows.iter()
        .rposition(|r| !r.plain_trimmed().is_empty())
        .map_or(0, |i| i + 1)
}

impl BufferState {
    pub(crate) fn new(cols: u16, rows: u16, max_scrollback_bytes: usize) -> Self {
        let (cols, rows) = (usize::from(cols.max(1)), usize::from(rows.max(1)));
        Self {
            cols,
            rows,
            lines: (0..rows)
                .map(|_| Row::blank(cols, Style::default()))
                .collect(),
            scrollback: VecDeque::new(),
            max_scrollback_bytes,
            scrollback_bytes: 0,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            cursor: CursorState::default(),
            saved_cursor: None,
            kitty_stack: Vec::new(),
        }
    }

    fn push_scrollback(&mut self, row: Row) {
        if self.max_scrollback_bytes == 0 {
            return;
        }
        self.scrollback_bytes = self.scrollback_bytes.saturating_add(row.cells.len() * 8);
        self.scrollback.push_back(row);
        while self.scrollback_bytes > self.max_scrollback_bytes && self.scrollback.len() > 1 {
            if let Some(dropped) = self.scrollback.pop_front() {
                self.scrollback_bytes = self
                    .scrollback_bytes
                    .saturating_sub(dropped.cells.len() * 8);
            }
        }
    }

    fn reset_margins(&mut self) {
        (self.scroll_top, self.scroll_bottom) = (0, self.rows.saturating_sub(1));
    }

    fn restore_cursor(&mut self) {
        if let Some(saved) = self.saved_cursor {
            self.cursor = saved;
            self.cursor.col = self.cursor.col.min(self.cols.saturating_sub(1));
            self.cursor.row = self.cursor.row.min(self.rows.saturating_sub(1));
        }
    }

    pub(crate) fn resize(&mut self, new_cols: u16, new_rows: u16) {
        let (new_cols, new_rows) = (usize::from(new_cols.max(1)), usize::from(new_rows.max(1)));
        for row in &mut self.lines {
            row.cells.resize(new_cols, Cell::default());
        }
        while self.max_scrollback_bytes > 0 && self.lines.len() < new_rows {
            let Some(mut row) = self.scrollback.pop_back() else {
                break;
            };
            self.scrollback_bytes = self.scrollback_bytes.saturating_sub(row.cells.len() * 8);
            row.cells.resize(new_cols, Cell::default());
            self.lines.insert(0, row);
            for cur in std::iter::once(&mut self.cursor).chain(&mut self.saved_cursor) {
                cur.row = cur.row.saturating_add(1);
            }
        }
        while self.lines.len() < new_rows {
            self.lines.push(Row::blank(new_cols, Style::default()));
        }
        while self.lines.len() > new_rows
            && self.lines.len() - 1 > self.cursor.row
            && self
                .lines
                .last()
                .is_some_and(|r| r.plain_trimmed().is_empty())
        {
            self.lines.pop();
        }
        while self.lines.len() > new_rows {
            if self.max_scrollback_bytes == 0 {
                self.lines.pop();
                continue;
            }
            let excess = self.lines.remove(0);
            self.push_scrollback(excess);
            for cur in std::iter::once(&mut self.cursor).chain(&mut self.saved_cursor) {
                cur.row = cur.row.saturating_sub(1);
            }
        }
        (self.cols, self.rows) = (new_cols, new_rows);
        self.reset_margins();
        for cur in std::iter::once(&mut self.cursor).chain(&mut self.saved_cursor) {
            cur.col = cur.col.min(new_cols - 1);
            cur.row = cur.row.min(new_rows - 1);
        }
        self.cursor.wrap_next = false;
    }

    fn scroll_region(&mut self, top: usize, bottom: usize, n: usize, up: bool, scrollback: bool) {
        if top >= self.rows || bottom >= self.rows || top > bottom || n == 0 {
            return;
        }
        let fill = Style {
            bg: self.cursor.style.bg,
            ..Style::default()
        };
        for _ in 0..n.min(bottom - top + 1) {
            if up {
                let evicted = self.lines.remove(top);
                if scrollback && top == 0 {
                    self.push_scrollback(evicted);
                }
                self.lines.insert(bottom, Row::blank(self.cols, fill));
            } else {
                self.lines.remove(bottom);
                self.lines.insert(top, Row::blank(self.cols, fill));
            }
        }
    }

    fn newline(&mut self, record_scrollback: bool) {
        self.cursor.wrap_next = false;
        if self.cursor.row == self.scroll_bottom {
            self.scroll_region(
                self.scroll_top,
                self.scroll_bottom,
                1,
                true,
                record_scrollback,
            );
        } else if self.cursor.row + 1 < self.rows {
            self.cursor.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.cursor.wrap_next = false;
        if self.cursor.row == self.scroll_top {
            self.scroll_region(self.scroll_top, self.scroll_bottom, 1, false, false);
        } else if self.cursor.row > 0 {
            self.cursor.row -= 1;
        }
    }

    fn put_grapheme(&mut self, ch: char, auto_wrap: bool, record_scrollback: bool) {
        let ch = if self.cursor.g0_charset == G0Charset::LineDrawing {
            map_dec_special_graphics(ch)
        } else {
            ch
        };
        let w = char_width(ch);
        if w == 0 {
            if ch == '\u{fe0f}' || crate::width::is_combining(ch) {
                self.append_combining(ch);
            }
            return;
        }
        if self.cursor.wrap_next && auto_wrap {
            if let Some(row) = self.lines.get_mut(self.cursor.row) {
                row.soft_wrapped = true;
            }
            self.cursor.col = 0;
            self.newline(record_scrollback);
        }
        if w == 2 && self.cols > 1 && self.cursor.col == self.cols - 1 {
            if let Some(row) = self.lines.get_mut(self.cursor.row) {
                row.cells[self.cursor.col] = Cell::blank(self.cursor.style);
                row.soft_wrapped |= auto_wrap;
            }
            if !auto_wrap {
                return;
            }
            self.cursor.col = 0;
            self.newline(record_scrollback);
        }
        let (col, style) = (self.cursor.col.min(self.cols - 1), self.cursor.style);
        let row = &mut self.lines[self.cursor.row];
        clear_wide_overlap(row, col);
        let width = u8::try_from(w.min(self.cols - col)).unwrap_or(1);
        row.cells[col] = Cell {
            text: ch.to_string(),
            width,
            style,
        };
        if width == 2 && col + 1 < self.cols {
            clear_wide_overlap(row, col + 1);
            row.cells[col + 1] = Cell {
                text: String::new(),
                width: 0,
                style,
            };
        }
        let advance = usize::from(width);
        if col + advance >= self.cols {
            self.cursor.col = self.cols - 1;
            self.cursor.wrap_next |= auto_wrap;
        } else {
            self.cursor.col = col + advance;
            self.cursor.wrap_next = false;
        }
    }

    fn append_combining(&mut self, ch: char) {
        let target_col = if self.cursor.wrap_next {
            self.cursor.col
        } else if self.cursor.col > 0 {
            self.cursor.col - 1
        } else {
            return;
        };
        let Some(row) = self.lines.get_mut(self.cursor.row) else {
            return;
        };
        let mut idx = target_col.min(row.cells.len().saturating_sub(1));
        if row.cells[idx].width == 0 && idx > 0 {
            idx -= 1;
        }
        row.cells[idx].text.push(ch);
    }

    pub(crate) fn screen_rows(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|r| r.padded_text(self.cols))
            .collect()
    }

    pub(crate) fn plain_text(&self, include_scrollback: bool) -> String {
        let mut combined: Vec<&Row> = Vec::new();
        if include_scrollback {
            combined.extend(self.scrollback.iter());
        }
        combined.extend(self.lines.iter());
        let (end, mut out, mut i) = (last_non_empty_row(&combined), String::new(), 0);
        while i < end {
            let mut line = combined[i].plain_trimmed();
            while combined[i].soft_wrapped && i + 1 < end {
                i += 1;
                line.push_str(&combined[i].plain_trimmed());
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line.trim_end_matches(' '));
            i += 1;
        }
        out
    }

    pub(crate) fn render_vt(&self, history_lines: usize, kitty: u8) -> Vec<u8> {
        let mut out = Vec::new();
        if history_lines > 0 && !self.scrollback.is_empty() {
            let start = self.scrollback.len().saturating_sub(history_lines);
            let style = emit_styled_rows(&mut out, self.scrollback.iter().skip(start), true);
            if style != Style::default() {
                out.extend_from_slice(b"\x1b[0m");
            }
            out.extend_from_slice(b"\r\n");
            out.extend(std::iter::repeat_n(b'\n', self.rows));
            out.extend_from_slice(b"\x1b[H\x1b[2J");
        }
        let style = emit_styled_rows(&mut out, self.lines.iter(), false);
        if self.scroll_top != 0 || self.scroll_bottom + 1 != self.rows {
            let _ = write!(
                out,
                "\x1b[{};{}r",
                self.scroll_top + 1,
                self.scroll_bottom + 1
            );
        }
        out.extend_from_slice(if self.cursor.g0_charset == G0Charset::LineDrawing {
            b"\x1b(0"
        } else {
            b"\x1b(B"
        });
        if kitty > 0 {
            let _ = write!(out, "\x1b[>{kitty}u");
        }
        emit_sgr_transition(&mut out, &style, &self.cursor.style);
        let _ = write!(out, "\x1b[{};{}H", self.cursor.row + 1, self.cursor.col + 1);
        out
    }

    pub(crate) fn replay_vt(&self) -> Vec<u8> {
        let rows: Vec<&Row> = self.scrollback.iter().chain(&self.lines).collect();
        let mut out = Vec::new();
        let style = emit_styled_rows(
            &mut out,
            rows.iter().take(last_non_empty_row(&rows)).copied(),
            false,
        );
        if style != Style::default() {
            out.extend_from_slice(b"\x1b[0m");
        }
        out
    }
}

fn emit_styled_rows<'a>(
    out: &mut Vec<u8>,
    rows: impl IntoIterator<Item = &'a Row>,
    trailing_crlf: bool,
) -> Style {
    let mut style = Style::default();
    for (idx, row) in rows.into_iter().enumerate() {
        if !trailing_crlf && idx > 0 {
            out.extend_from_slice(b"\r\n");
        }
        append_styled_row(out, row, &mut style);
        if trailing_crlf {
            out.extend_from_slice(b"\r\n");
        }
    }
    style
}

fn append_styled_row(out: &mut Vec<u8>, row: &Row, active: &mut Style) {
    let last = row
        .cells
        .iter()
        .rposition(|c| {
            (c.width > 0 && c.text != " " && !c.text.is_empty()) || c.style != Style::default()
        })
        .map_or(0, |i| i + 1);
    for cell in row.cells.iter().take(last).filter(|c| c.width > 0) {
        if cell.style != *active {
            emit_sgr_transition(out, active, &cell.style);
            *active = cell.style;
        }
        out.extend_from_slice(cell.as_str().as_bytes());
    }
    if *active != Style::default() && active.bg != Color::Default {
        out.extend_from_slice(b"\x1b[0m");
        *active = Style::default();
    }
}

fn emit_sgr_transition(out: &mut Vec<u8>, from: &Style, to: &Style) {
    if from == to {
        return;
    }
    if *to == Style::default() {
        out.extend_from_slice(b"\x1b[0m");
        return;
    }
    out.extend_from_slice(b"\x1b[0");
    for (idx, &code) in SGR_CODES.iter().enumerate() {
        if to.attrs & (1u16 << idx) != 0 {
            let _ = write!(out, ";{code}");
        }
    }
    emit_sgr_color(out, true, to.fg);
    emit_sgr_color(out, false, to.bg);
    out.push(b'm');
}

fn emit_sgr_color(out: &mut Vec<u8>, is_fg: bool, color: Color) {
    let prefix = if is_fg { 38 } else { 48 };
    match color {
        Color::Default => {}
        Color::Indexed(n) if n < 8 => {
            let _ = write!(out, ";{}", if is_fg { 30 + n } else { 40 + n });
        }
        Color::Indexed(n) if n < 16 => {
            let _ = write!(out, ";{}", if is_fg { 82 + n } else { 92 + n });
        }
        Color::Indexed(n) => {
            let _ = write!(out, ";{prefix};5;{n}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";{prefix};2;{r};{g};{b}");
        }
    }
}

fn clear_wide_overlap(row: &mut Row, col: usize) {
    if col >= row.cells.len() {
        return;
    }
    if row.cells[col].width == 2 && col + 1 < row.cells.len() {
        row.cells[col + 1] = Cell::blank(row.cells[col + 1].style);
    } else if row.cells[col].width == 0 && col > 0 {
        row.cells[col - 1] = Cell::blank(row.cells[col - 1].style);
    }
}

fn map_dec_special_graphics(ch: char) -> char {
    const SRC: &str = "`afgjklmnqtuvwxyz{|}~";
    const DST: &str = "◆▒°±┘┐┌└┼─├┤┴┬│≤≥π≠£·";
    SRC.as_bytes()
        .iter()
        .position(|&b| u32::from(b) == u32::from(ch))
        .and_then(|idx| DST.chars().nth(idx))
        .unwrap_or(ch)
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) enum ParseState {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate(u8),
    Csi,
    Osc,
    OscEsc,
    StringBody,
    StringEsc,
}

#[derive(Serialize, Deserialize)]
struct AltWire {
    alt_active: bool,
    alt_mode: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "AltWire", into = "AltWire")]
pub(crate) enum ActiveScreen {
    Primary {},
    Alternate { mode: u16 },
}

impl From<AltWire> for ActiveScreen {
    fn from(w: AltWire) -> Self {
        if w.alt_active {
            Self::Alternate { mode: w.alt_mode }
        } else {
            Self::Primary {}
        }
    }
}

impl From<ActiveScreen> for AltWire {
    fn from(s: ActiveScreen) -> Self {
        match s {
            ActiveScreen::Primary {} => Self {
                alt_active: false,
                alt_mode: 0,
            },
            ActiveScreen::Alternate { mode } => Self {
                alt_active: true,
                alt_mode: mode,
            },
        }
    }
}

impl Terminal {
    pub(crate) fn active(&self) -> &BufferState {
        if self.alt_screen() {
            &self.alternate
        } else {
            &self.primary
        }
    }

    pub(crate) fn active_mut(&mut self) -> &mut BufferState {
        if self.alt_screen() {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    pub(crate) fn dark(&self) -> bool {
        let [r, g, b] = self.bg;
        (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000 < 128
    }

    pub(crate) fn kitty_flags(&self) -> u8 {
        self.active().kitty_stack.last().copied().unwrap_or(0)
    }

    pub fn continuation(&self) -> Option<Vec<u8>> {
        (!self.continuation_overflowed).then(|| self.pending_bytes.clone())
    }

    pub fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push_byte(b);
        }
    }

    pub fn write_until_ground(&mut self, bytes: &[u8]) -> Option<usize> {
        for (idx, &b) in bytes.iter().enumerate() {
            self.push_byte(b);
            if matches!(self.parse_state, ParseState::Ground) && self.utf8_buf.is_empty() {
                return Some(idx + 1);
            }
        }
        None
    }

    fn record_pending(&mut self, b: u8) {
        if self.continuation_overflowed {
            return;
        }
        if self.pending_bytes.len() >= CONTINUATION_MAX_BYTES {
            self.continuation_overflowed = true;
            self.pending_bytes.clear();
        } else {
            self.pending_bytes.push(b);
        }
    }

    fn clear_pending(&mut self) {
        self.pending_bytes.clear();
        self.continuation_overflowed = false;
    }

    fn cancel_escape_to_ground(&mut self) {
        self.parse_state = ParseState::Ground;
        self.raw_seq.clear();
        self.clear_pending();
    }

    fn push_byte(&mut self, b: u8) {
        match self.parse_state {
            ParseState::Ground => self.push_ground_byte(b),
            ParseState::Escape => self.push_escape_byte(b),
            ParseState::EscapeIntermediate(inter) => {
                self.record_pending(b);
                if inter == b'(' {
                    self.active_mut().cursor.g0_charset = if b == b'0' {
                        G0Charset::LineDrawing
                    } else {
                        G0Charset::Ascii
                    };
                }
                self.cancel_escape_to_ground();
            }
            ParseState::Csi => self.push_csi_byte(b),
            ParseState::Osc | ParseState::OscEsc => self.push_osc_byte(b),
            ParseState::StringBody => {
                if matches!(b, 0x18 | 0x1a) {
                    self.cancel_escape_to_ground();
                    return;
                }
                self.record_pending(b);
                if b == 0x1b {
                    self.parse_state = ParseState::StringEsc;
                }
            }
            ParseState::StringEsc => {
                self.record_pending(b);
                if matches!(b, b'\\' | 0x18 | 0x1a) {
                    self.cancel_escape_to_ground();
                } else if b != 0x1b {
                    self.parse_state = ParseState::StringBody;
                }
            }
        }
    }

    fn push_ground_byte(&mut self, b: u8) {
        if matches!(b, 0x1b | 0x18 | 0x1a) {
            self.utf8_buf.clear();
            self.cancel_escape_to_ground();
            if b == 0x1b {
                self.parse_state = ParseState::Escape;
                self.record_pending(b);
            }
            return;
        }
        if !self.utf8_buf.is_empty() {
            if (b & 0xc0) == 0x80 {
                self.utf8_buf.push(b);
                self.record_pending(b);
                if let Ok(s) = std::str::from_utf8(&self.utf8_buf) {
                    let chars: Vec<char> = s.chars().collect();
                    self.utf8_buf.clear();
                    self.clear_pending();
                    for ch in chars {
                        self.emit_ground_char(ch);
                    }
                } else if self.utf8_buf.len() >= 4 {
                    self.utf8_buf.clear();
                    self.clear_pending();
                }
                return;
            }
            self.utf8_buf.clear();
            self.clear_pending();
        }
        if b < 0x80 {
            self.emit_ground_char(char::from(b));
        } else if (b & 0xc0) != 0x80 && (b & 0xe0 == 0xc0 || b & 0xf0 == 0xe0 || b & 0xf8 == 0xf0) {
            self.utf8_buf.clear();
            self.utf8_buf.push(b);
            self.clear_pending();
            self.record_pending(b);
        }
    }

    fn emit_ground_char(&mut self, ch: char) {
        let (auto_wrap, alt) = (self.dec_mode(7), self.alt_screen());
        let buf = self.active_mut();
        match ch {
            '\x00' | '\x07' => {}
            '\x08' => {
                buf.cursor.wrap_next = false;
                buf.cursor.col = buf.cursor.col.saturating_sub(1);
            }
            '\t' => {
                buf.cursor.wrap_next = false;
                buf.cursor.col = (((buf.cursor.col / 8) + 1) * 8).min(buf.cols - 1);
            }
            '\n' | '\x0b' | '\x0c' => buf.newline(!alt),
            '\r' => {
                buf.cursor.wrap_next = false;
                buf.cursor.col = 0;
            }
            c if c.is_control() => {}
            c => buf.put_grapheme(c, auto_wrap, !alt),
        }
    }

    fn push_escape_byte(&mut self, b: u8) {
        self.record_pending(b);
        match b {
            b'[' => (self.parse_state, self.raw_seq) = (ParseState::Csi, Vec::new()),
            b']' => (self.parse_state, self.raw_seq) = (ParseState::Osc, Vec::new()),
            b'P' | b'_' | b'^' | b'X' => {
                (self.parse_state, self.raw_seq) = (ParseState::StringBody, Vec::new());
            }
            b'(' | b')' | b'*' | b'+' | b'#' => {
                self.parse_state = ParseState::EscapeIntermediate(b);
            }
            0x1b => {
                self.clear_pending();
                self.record_pending(0x1b);
            }
            _ => {
                let alt = self.alt_screen();
                match b {
                    b'7' => {
                        let buf = self.active_mut();
                        buf.saved_cursor = Some(buf.cursor);
                    }
                    b'8' => self.active_mut().restore_cursor(),
                    b'D' => self.active_mut().newline(!alt),
                    b'E' => {
                        let buf = self.active_mut();
                        buf.cursor.col = 0;
                        buf.newline(!alt);
                    }
                    b'M' => self.active_mut().reverse_index(),
                    b'c' => self.hard_reset(),
                    _ => {}
                }
                self.cancel_escape_to_ground();
            }
        }
    }

    fn push_csi_byte(&mut self, b: u8) {
        if matches!(b, 0x18 | 0x1a | 0x1b) {
            self.cancel_escape_to_ground();
            if b == 0x1b {
                self.parse_state = ParseState::Escape;
                self.record_pending(b);
            }
            return;
        }
        self.record_pending(b);
        if (0x40..=0x7e).contains(&b) {
            let seq = std::mem::take(&mut self.raw_seq);
            self.dispatch_csi(&seq, b);
            self.cancel_escape_to_ground();
        } else if self.raw_seq.len() < 256 {
            self.raw_seq.push(b);
        }
    }

    fn push_osc_byte(&mut self, b: u8) {
        if matches!(b, 0x18 | 0x1a) {
            if self.parse_state == ParseState::OscEsc {
                self.record_pending(b);
            }
            self.cancel_escape_to_ground();
            return;
        }
        if (self.parse_state == ParseState::Osc && b == 0x07)
            || (self.parse_state == ParseState::OscEsc && b == b'\\')
        {
            if b == b'\\' {
                self.record_pending(b);
            }
            let raw = std::mem::take(&mut self.raw_seq);
            self.dispatch_osc(&raw);
            self.cancel_escape_to_ground();
            return;
        }
        self.record_pending(b);
        if self.parse_state == ParseState::Osc && b == 0x1b {
            self.parse_state = ParseState::OscEsc;
        } else {
            self.parse_state = ParseState::Osc;
            if self.raw_seq.len() < MAX_LINE_BYTES {
                self.raw_seq.push(b);
            }
        }
    }

    fn hard_reset(&mut self) {
        let keep_2027 = self.dec_mode(2027);
        self.primary = BufferState::new(self.cols, self.rows, self.primary.max_scrollback_bytes);
        self.alternate = BufferState::new(self.cols, self.rows, 0);
        self.active_screen = ActiveScreen::Primary {};
        self.dec_modes = BTreeSet::from([7, 25]);
        if keep_2027 {
            self.dec_modes.insert(2027);
        }
        self.title.clear();
        self.title_changed = false;
    }

    fn soft_reset(&mut self) {
        let alt = self.alt_screen();
        let buf = self.active_mut();
        buf.cursor.style = Style::default();
        buf.cursor.origin_mode = false;
        buf.cursor.wrap_next = false;
        buf.cursor.g0_charset = G0Charset::Ascii;
        buf.saved_cursor = None;
        buf.reset_margins();
        self.dec_modes.extend([7, 25]);
        if !alt {
            self.primary.reset_margins();
        }
    }

    fn set_dec_modes(&mut self, params: &[u16], enable: bool) {
        for &m in params {
            if matches!(m, 47 | 1047 | 1049) {
                if enable {
                    if m == 1049 {
                        self.primary.saved_cursor = Some(self.primary.cursor);
                    }
                    let was_primary = !self.alt_screen();
                    self.active_screen = ActiveScreen::Alternate { mode: m };
                    if was_primary && matches!(m, 1047 | 1049) {
                        self.alternate = BufferState::new(self.cols, self.rows, 0);
                    }
                    self.dec_modes.insert(m);
                } else {
                    for alt_m in [47, 1047, 1049] {
                        self.dec_modes.remove(&alt_m);
                    }
                    if self.alt_screen() {
                        self.active_screen = ActiveScreen::Primary {};
                        if m == 1049 {
                            self.primary.restore_cursor();
                        }
                    }
                }
            } else if m == 6 {
                self.active_mut().cursor.origin_mode = enable;
                self.move_cursor_home();
            } else if enable {
                self.dec_modes.insert(m);
            } else {
                self.dec_modes.remove(&m);
            }
        }
    }

    fn dispatch_csi(&mut self, raw: &[u8], final_byte: u8) {
        let s = String::from_utf8_lossy(raw);
        let (prefix, body) = match s.as_bytes().first().copied() {
            Some(p @ (b'?' | b'>' | b'=' | b'<')) => (Some(p), &s[1..]),
            _ => (None, s.as_ref()),
        };
        let (body, inter) = match body.as_bytes().last().copied() {
            Some(i @ (b'!' | b'$' | b' ')) => (&body[..body.len() - 1], Some(i)),
            _ => (body, None),
        };
        let params: Vec<u16> = if body.is_empty() {
            Vec::new()
        } else {
            body.split(';')
                .take(MAX_CSI_PARAMS)
                .map(|p| p.split(':').next().unwrap_or("").parse().unwrap_or(0))
                .collect()
        };
        let (p0, p1) = (
            params.first().copied().unwrap_or(0),
            params.get(1).copied().unwrap_or(0),
        );
        match (prefix, inter, final_byte) {
            (None, Some(b'!'), b'p') => self.soft_reset(),
            (Some(b'?'), Some(b'$'), b'p') => {
                let _ = write!(
                    self.responses,
                    "\x1b[?{p0};{}$y",
                    if self.dec_mode(p0) { 1 } else { 2 }
                );
            }
            (Some(b'?'), None, b'h' | b'l') => self.set_dec_modes(&params, final_byte == b'h'),
            (Some(b'?' | b'>' | b'<' | b'='), None, b'u' | b'n' | b'c' | b'q') => {
                self.dispatch_private_query_or_kitty(prefix, p0, p1, final_byte);
            }
            (None, None, b'c' | b'n' | b't') => self.dispatch_device_query(p0, final_byte),
            (None, None, _) => self.dispatch_standard_csi(&params, p0, p1, final_byte),
            _ => {}
        }
    }

    fn dispatch_private_query_or_kitty(
        &mut self,
        prefix: Option<u8>,
        p0: u16,
        p1: u16,
        final_byte: u8,
    ) {
        match (prefix, final_byte) {
            (Some(b'?'), b'n') if p0 == 996 => {
                let _ = write!(
                    self.responses,
                    "\x1b[?997;{}n",
                    if self.dark() { 1 } else { 2 }
                );
            }
            (Some(b'?'), b'u') => {
                let _ = write!(self.responses, "\x1b[?{}u", self.kitty_flags());
            }
            (Some(b'>'), b'u') => {
                let stack = &mut self.active_mut().kitty_stack;
                if stack.len() >= 16 {
                    stack.remove(0);
                }
                stack.push(u8::try_from(p0 & 0x1f).unwrap_or(0));
            }
            (Some(b'<'), b'u') => {
                let stack = &mut self.active_mut().kitty_stack;
                stack.truncate(stack.len().saturating_sub(usize::from(p0.max(1))));
            }
            (Some(b'='), b'u') => {
                let flags = u8::try_from(p0 & 0x1f).unwrap_or(0);
                let stack = &mut self.active_mut().kitty_stack;
                let cur = stack.pop().unwrap_or(0);
                let next = match p1.max(1) {
                    2 => cur | flags,
                    3 => cur & !flags,
                    _ => flags,
                };
                if next != 0 {
                    stack.push(next);
                }
            }
            (Some(b'>'), b'c') if p0 == 0 => self.responses.extend_from_slice(b"\x1b[>1;10;0c"),
            (Some(b'>'), b'q') if p0 == 0 => {
                let _ = write!(self.responses, "\x1bP>|{}\x1b\\", self.xtversion);
            }
            _ => {}
        }
    }

    fn dispatch_device_query(&mut self, p0: u16, final_byte: u8) {
        match (final_byte, p0) {
            (b'c', 0) => self.responses.extend_from_slice(b"\x1b[?62;22c"),
            (b'n', 5) => self.responses.extend_from_slice(b"\x1b[0n"),
            (b'n', 6) => {
                let cur = self.active().cursor;
                let _ = write!(self.responses, "\x1b[{};{}R", cur.row + 1, cur.col + 1);
            }
            (b't', 16) => {
                let _ = write!(self.responses, "\x1b[6;{};{}t", self.cell.1, self.cell.0);
            }
            (b't', 18) => {
                let _ = write!(self.responses, "\x1b[8;{};{}t", self.rows, self.cols);
            }
            _ => {}
        }
    }

    fn move_cursor_home(&mut self) {
        let buf = self.active_mut();
        buf.cursor.wrap_next = false;
        buf.cursor.col = 0;
        buf.cursor.row = if buf.cursor.origin_mode {
            buf.scroll_top
        } else {
            0
        };
    }

    fn dispatch_standard_csi(&mut self, params: &[u16], p0: u16, p1: u16, final_byte: u8) {
        let alt = self.alt_screen();
        let buf = self.active_mut();
        match final_byte {
            b'J' | b'K' | b'L' | b'M' | b'S' | b'T' | b'P' | b'@' | b'X' => {
                dispatch_edit_csi(buf, p0, final_byte, alt);
            }
            b'r' => {
                let top = if p0 == 0 { 0 } else { usize::from(p0 - 1) };
                let bottom = if p1 == 0 {
                    buf.rows - 1
                } else {
                    usize::from(p1 - 1).min(buf.rows - 1)
                };
                if top < bottom {
                    (buf.scroll_top, buf.scroll_bottom) = (top, bottom);
                } else {
                    buf.reset_margins();
                }
                self.move_cursor_home();
            }
            b's' => buf.saved_cursor = Some(buf.cursor),
            b'u' => buf.restore_cursor(),
            b'm' => apply_sgr(&mut buf.cursor.style, params),
            _ => dispatch_cursor_csi(buf, p0, p1, final_byte),
        }
    }

    fn dispatch_osc(&mut self, raw: &[u8]) {
        let text = String::from_utf8_lossy(raw);
        let Some((code, body)) = text.split_once(';') else {
            return;
        };
        let push_rgb = |out: &mut Vec<u8>, c: u8, [r, g, b]: [u8; 3]| {
            let _ = write!(
                out,
                "\x1b]{c};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x07"
            );
        };
        match code {
            "0" | "2" if self.title != body => {
                self.title = body.to_string();
                self.title_changed = true;
            }
            "10" if body == "?" => push_rgb(&mut self.responses, 10, self.fg),
            "11" if body == "?" => push_rgb(&mut self.responses, 11, self.bg),
            "12" if body == "?" => push_rgb(&mut self.responses, 12, self.cursor_color),
            "7501" if body == "?" => self.responses.extend_from_slice(b"\x1b]7501;?1\x1b\\"),
            "7501" => {
                if let Some(report) = parse_osc_7501(body) {
                    self.statuses.push(report);
                }
            }
            _ => {}
        }
    }
}

fn dispatch_edit_csi(buf: &mut BufferState, p0: u16, final_byte: u8, alt: bool) {
    let fill = Style {
        bg: buf.cursor.style.bg,
        ..Style::default()
    };
    let n = usize::from(p0.max(1));
    let (r, col, top, bottom) = (
        buf.cursor.row,
        buf.cursor.col,
        buf.scroll_top,
        buf.scroll_bottom,
    );
    match final_byte {
        b'J' => match p0 {
            0 => {
                buf.lines[r].cells[col..].fill(Cell::blank(fill));
                buf.lines[r + 1..].fill(Row::blank(buf.cols, fill));
            }
            1 => {
                buf.lines[..r].fill(Row::blank(buf.cols, fill));
                buf.lines[r].cells[..=col.min(buf.cols - 1)].fill(Cell::blank(fill));
            }
            2 => buf.lines.fill(Row::blank(buf.cols, fill)),
            3 => {
                buf.scrollback.clear();
                buf.scrollback_bytes = 0;
            }
            _ => {}
        },
        b'K' => {
            let c = col.min(buf.cols - 1);
            match p0 {
                0 => buf.lines[r].cells[c..].fill(Cell::blank(fill)),
                1 => buf.lines[r].cells[..=c].fill(Cell::blank(fill)),
                2 => buf.lines[r] = Row::blank(buf.cols, fill),
                _ => {}
            }
        }
        b'L' if r >= top && r <= bottom => buf.scroll_region(r, bottom, n, false, false),
        b'M' if r >= top && r <= bottom => buf.scroll_region(r, bottom, n, true, false),
        b'S' => buf.scroll_region(top, bottom, n, true, !alt),
        b'T' => buf.scroll_region(top, bottom, n, false, false),
        b'P' => {
            let del = n.min(buf.cols - col);
            buf.lines[r].cells.drain(col..col + del);
            buf.lines[r].cells.resize(buf.cols, Cell::blank(fill));
        }
        b'@' => {
            let ins = n.min(buf.cols - col);
            buf.lines[r]
                .cells
                .splice(col..col, std::iter::repeat_n(Cell::blank(fill), ins));
            buf.lines[r].cells.truncate(buf.cols);
        }
        b'X' => buf.lines[r].cells[col..(col + n).min(buf.cols)].fill(Cell::blank(fill)),
        _ => {}
    }
}

fn dispatch_cursor_csi(buf: &mut BufferState, p0: u16, p1: u16, final_byte: u8) {
    let n = usize::from(p0.max(1));
    match final_byte {
        b'A' => {
            let floor = if buf.cursor.row >= buf.scroll_top {
                buf.scroll_top
            } else {
                0
            };
            buf.cursor.row = buf.cursor.row.saturating_sub(n).max(floor);
        }
        b'B' | b'e' => {
            let ceil = if buf.cursor.row <= buf.scroll_bottom {
                buf.scroll_bottom
            } else {
                buf.rows - 1
            };
            buf.cursor.row = (buf.cursor.row + n).min(ceil);
        }
        b'C' | b'a' => buf.cursor.col = (buf.cursor.col + n).min(buf.cols - 1),
        b'D' => buf.cursor.col = buf.cursor.col.saturating_sub(n),
        b'E' => {
            buf.cursor.col = 0;
            buf.cursor.row = (buf.cursor.row + n).min(buf.rows - 1);
        }
        b'F' => {
            buf.cursor.col = 0;
            buf.cursor.row = buf.cursor.row.saturating_sub(n);
        }
        b'G' | b'`' => buf.cursor.col = (n - 1).min(buf.cols - 1),
        b'H' | b'f' => {
            let (base, max_r) = if buf.cursor.origin_mode {
                (buf.scroll_top, buf.scroll_bottom)
            } else {
                (0, buf.rows - 1)
            };
            buf.cursor.row = (base + n - 1).min(max_r);
            buf.cursor.col = (usize::from(p1.max(1)) - 1).min(buf.cols - 1);
        }
        b'd' => buf.cursor.row = (n - 1).min(buf.rows - 1),
        _ => return,
    }
    buf.cursor.wrap_next = false;
}

fn apply_sgr(style: &mut Style, params: &[u16]) {
    if params.is_empty() {
        *style = Style::default();
        return;
    }
    let byte = |v: u16| u8::try_from(v.min(255)).unwrap_or(0);
    let mut idx = 0;
    while idx < params.len() {
        match params[idx] {
            0 => *style = Style::default(),
            22 => style.attrs &= !0b11,
            code @ 1..=9 => {
                if let Some(pos) = SGR_CODES.iter().position(|&k| k == code) {
                    style.attrs |= 1u16 << pos;
                }
            }
            code @ 23..=29 => {
                if let Some(pos) = SGR_CODES.iter().position(|&k| k + 20 == code) {
                    style.attrs &= !(1u16 << pos);
                }
            }
            code @ 30..=37 => style.fg = Color::Indexed(byte(code - 30)),
            39 => style.fg = Color::Default,
            code @ 40..=47 => style.bg = Color::Indexed(byte(code - 40)),
            49 => style.bg = Color::Default,
            code @ 90..=97 => style.fg = Color::Indexed(byte(code - 82)),
            code @ 100..=107 => style.bg = Color::Indexed(byte(code - 92)),
            code @ (38 | 48) => {
                let (color, consumed) = match &params[idx + 1..] {
                    [5, n, ..] => (Some(Color::Indexed(byte(*n))), 2),
                    [2, r, g, b, ..] => (Some(Color::Rgb(byte(*r), byte(*g), byte(*b))), 4),
                    _ => (None, 0),
                };
                if let Some(col) = color {
                    if code == 38 {
                        style.fg = col;
                    } else {
                        style.bg = col;
                    }
                }
                idx += consumed;
            }
            _ => {}
        }
        idx += 1;
    }
}

fn parse_osc_7501(body: &str) -> Option<StatusReport> {
    const STATES: &[&str] = &["idle", "working", "done", "blocked", "error", "clear"];
    const KINDS: &[&str] = &["permission", "question", "auth"];
    let (mut state, mut kind, mut progress) = (None, None, None);
    let (mut id, mut app, mut title, mut message) =
        (String::new(), String::new(), String::new(), String::new());
    for (k, v) in body.split(':').filter_map(|f| f.split_once('=')) {
        match k {
            "state" => state = Some(*STATES.iter().find(|&&s| s == v)?),
            "kind" => kind = KINDS.iter().copied().find(|&s| s == v),
            "progress" => {
                if let Ok(p) = v.parse::<u8>()
                    && p <= 100
                {
                    progress = Some(p);
                }
            }
            "id" => id = v.to_string(),
            "app" => app = v.to_string(),
            "title" => title = decode_base64_utf8(v),
            "msg" => message = decode_base64_utf8(v),
            _ => {}
        }
    }
    let state = state?;
    Some(StatusReport {
        state,
        kind: (state == "blocked").then_some(kind).flatten(),
        progress: matches!(state, "working" | "blocked")
            .then_some(progress)
            .flatten(),
        id,
        app,
        title,
        message,
    })
}

fn decode_base64_utf8(raw: &str) -> String {
    decode_standard_base64(raw.as_bytes()).map_or_else(
        || raw.to_string(),
        |bytes| String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn decode_standard_base64(input: &[u8]) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(4) {
        return None;
    }
    let pad = match input {
        [.., b'=', b'='] => 2,
        [.., b'='] => 1,
        _ => 0,
    };
    let mut out = Vec::with_capacity((input.len() / 4) * 3 - pad);
    for (idx, chunk) in input.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == input.len();
        let mut vals = [0_u8; 4];
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                if !is_last || i < 4 - pad {
                    return None;
                }
            } else {
                vals[i] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return None,
                };
            }
        }
        let keep = if is_last { 3 - pad } else { 3 };
        let tri = [
            (vals[0] << 2) | (vals[1] >> 4),
            (vals[1] << 4) | (vals[2] >> 2),
            (vals[2] << 6) | vals[3],
        ];
        out.extend_from_slice(&tri[..keep]);
    }
    Some(out)
}
