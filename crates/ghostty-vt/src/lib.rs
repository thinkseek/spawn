//! Pure-Rust VT100/xterm/OSC-7501 terminal emulator (`#![forbid(unsafe_code)]`).

mod keys;
mod parser;
mod width;

use std::collections::BTreeSet;
use std::io::Write as _;

use serde::{Deserialize, Serialize};

use parser::{ActiveScreen, BufferState, ParseState, SNAPSHOT_VERSION};

const DEFAULT_CELL: (u32, u32) = (10, 20);
const DEFAULT_FG: Rgb = [0xff, 0xff, 0xff];
const DEFAULT_BG: Rgb = [0x28, 0x2c, 0x34];

pub type Rgb = [u8; 3];

/// One OSC 7501 report as sent by the program (strings decoded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusReport {
    pub state: &'static str,
    pub kind: Option<&'static str>,
    pub progress: Option<u8>,
    pub id: String,
    pub app: String,
    pub title: String,
    pub message: String,
}

/// VT100/xterm terminal emulator with primary/alternate screens, scrollback, and OSC 7501.
#[derive(Serialize, Deserialize)]
pub struct Terminal {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    #[serde(flatten)]
    pub(crate) active_screen: ActiveScreen,
    pub(crate) primary: BufferState,
    pub(crate) alternate: BufferState,
    pub(crate) dec_modes: BTreeSet<u16>,
    pub(crate) title: String,
    pub(crate) xtversion: String,
    pub(crate) fg: Rgb,
    pub(crate) bg: Rgb,
    pub(crate) cursor_color: Rgb,
    pub(crate) cell: (u32, u32),
    pub(crate) parse_state: ParseState,
    pub(crate) raw_seq: Vec<u8>,
    pub(crate) utf8_buf: Vec<u8>,
    pub(crate) pending_bytes: Vec<u8>,
    pub(crate) continuation_overflowed: bool,
    #[serde(skip)]
    pub(crate) title_changed: bool,
    #[serde(skip)]
    pub(crate) responses: Vec<u8>,
    #[serde(skip)]
    pub(crate) statuses: Vec<StatusReport>,
}

#[derive(Serialize)]
struct SnapRef<'a> {
    version: u32,
    #[serde(flatten)]
    term: &'a Terminal,
}

#[derive(Deserialize)]
struct SnapOwned {
    version: u32,
    #[serde(flatten)]
    term: Terminal,
}

impl Terminal {
    pub fn new(cols: u16, rows: u16, scrollback_bytes: usize) -> Self {
        let (cols, rows) = (cols.max(1), rows.max(1));
        Self {
            cols,
            rows,
            active_screen: ActiveScreen::Primary {},
            primary: BufferState::new(cols, rows, scrollback_bytes),
            alternate: BufferState::new(cols, rows, 0),
            dec_modes: BTreeSet::from([7, 25, 2027]),
            title: String::new(),
            xtversion: String::new(),
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            cursor_color: DEFAULT_FG,
            cell: DEFAULT_CELL,
            parse_state: ParseState::Ground,
            raw_seq: Vec::new(),
            utf8_buf: Vec::new(),
            pending_bytes: Vec::new(),
            continuation_overflowed: false,
            title_changed: false,
            responses: Vec::new(),
            statuses: Vec::new(),
        }
    }

    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.responses)
    }

    pub fn drop_responses_after(&mut self, keep: usize) {
        self.responses.truncate(keep);
    }

    pub fn take_status_reports(&mut self) -> Vec<StatusReport> {
        std::mem::take(&mut self.statuses)
    }

    pub fn take_title_changed(&mut self) -> bool {
        std::mem::take(&mut self.title_changed)
    }

    pub fn encode_key(&self, key: i32, mods: u16, text: &str, unshifted: u32) -> Vec<u8> {
        keys::encode_key(
            key,
            mods,
            text,
            unshifted,
            self.dec_mode(1),
            self.kitty_flags(),
        )
    }

    pub fn wheel(&self, up: bool) -> Vec<u8> {
        let active = self.dec_mode(1000) || self.dec_mode(1002) || self.dec_mode(1003);
        keys::encode_wheel(up, self.cols, self.rows, active, self.dec_mode(1006))
    }

    pub fn screen_rows(&self) -> Vec<String> {
        self.active().screen_rows()
    }

    pub fn pending_responses(&self) -> usize {
        self.responses.len()
    }

    pub fn set_xtversion(&mut self, version: &str) {
        self.xtversion = version.to_string();
    }

    pub fn set_display(
        &mut self,
        fg: Option<Rgb>,
        bg: Option<Rgb>,
        cursor: Option<Rgb>,
        cell: Option<(u32, u32)>,
    ) {
        let mut changed = false;
        for (dst, src) in [
            (&mut self.fg, fg),
            (&mut self.bg, bg),
            (&mut self.cursor_color, cursor),
        ] {
            if let Some(c) = src {
                changed |= *dst != c;
                *dst = c;
            }
        }
        if let Some(sz) = cell {
            self.cell = sz;
        }
        if changed && self.dec_mode(2031) {
            let _ = write!(
                self.responses,
                "\x1b[?997;{}n",
                if self.dark() { 1 } else { 2 }
            );
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        (self.cols, self.rows) = (cols, rows);
        self.primary.resize(cols, rows);
        self.alternate.resize(cols, rows);
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    pub fn alt_screen(&self) -> bool {
        matches!(self.active_screen, ActiveScreen::Alternate { .. })
    }

    pub fn dec_mode(&self, mode: u16) -> bool {
        self.dec_modes.contains(&(mode & 0x7fff))
    }

    pub fn title(&self) -> String {
        self.title.clone()
    }

    pub fn plain_text(&self) -> String {
        self.active().plain_text(!self.alt_screen())
    }

    pub fn paint(&self, history: usize) -> Vec<u8> {
        let mut out = b"\x1b[!p\x1b[?2026l\x1b[?9l\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l\x1b[?1004l\
\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?2004l\x1b[?1l\x1b[?66l\x1b[?2031l\x1b[?2048l\x1b[=0;1u\
\x1b[?1049l\x1b[?1047l\x1b[?47l\x1b[H\x1b[2J"
            .to_vec();
        let primary_kitty = self.primary.kitty_stack.last().copied().unwrap_or(0);
        out.extend_from_slice(&self.primary.render_vt(
            history,
            if self.alt_screen() {
                primary_kitty
            } else {
                self.kitty_flags()
            },
        ));
        if self.alt_screen() {
            out.extend_from_slice(b"\x1b[?1049h\x1b[!p");
            out.extend_from_slice(&self.alternate.render_vt(0, self.kitty_flags()));
        }
        for &mode in &self.dec_modes {
            if matches!(mode, 1 | 6 | 1000 | 1002 | 1003 | 1004 | 1006 | 2004 | 2031) {
                let _ = write!(out, "\x1b[?{mode}h");
            }
        }
        for mode in [7, 25] {
            if !self.dec_mode(mode) {
                let _ = write!(out, "\x1b[?{mode}l");
            }
        }
        if !self.title.is_empty() {
            let _ = write!(out, "\x1b]2;{}\x1b\\", self.title);
        }
        out
    }

    pub fn replay(&self) -> Vec<u8> {
        let mut out = self.primary.replay_vt();
        if self.alt_screen() {
            if !out.is_empty() {
                out.extend_from_slice(b"\x1b[0m\r\n");
            }
            out.extend_from_slice(&self.alternate.replay_vt());
        }
        while out.last().is_some_and(|b| b" \r\n".contains(b)) {
            out.pop();
        }
        out
    }

    pub fn snapshot(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(&SnapRef {
            version: SNAPSHOT_VERSION,
            term: self,
        })
        .ok()
    }

    pub fn restore(bytes: &[u8], scrollback_bytes: usize) -> Option<Self> {
        let mut snap: SnapOwned = serde_json::from_slice(bytes).ok()?;
        (snap.version == SNAPSHOT_VERSION).then(|| {
            snap.term.primary.max_scrollback_bytes = scrollback_bytes;
            snap.term
        })
    }
}

#[cfg(test)]
mod tests;
