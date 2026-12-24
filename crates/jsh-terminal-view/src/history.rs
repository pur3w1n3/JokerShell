//! Host-side scrollback helpers: feed splitting, eviction prediction, search matching.
//!
//! 上游 `slint-term-core 0.1.0-alpha.3` 把原生回滚上限硬编码为 10_000 行；本仓库通过
//! `vendor/slint-term-core`（`Terminal::new_with_history` / `set_scrolling_history`）将其
//! 提升为可配置上限 100_000 行。`TerminalSession` 以 `MAX_HISTORY_LINES` 创建原生终端，
//! 由 `HistoryPool` 字节预算把实际行数约束到用户设置的 `history_limit`，因此
//! >10000 行历史现在由原生终端直接滚动渲染，宿主归档路径保留但容量为 0。

use slint_term::core::Terminal;

pub const UPSTREAM_HISTORY_CAP: usize = MAX_HISTORY_LINES;
pub const MIN_HISTORY_LINES: usize = 100;
pub const MAX_HISTORY_LINES: usize = 100_000;
pub const DEFAULT_HISTORY_LINES: usize = 5_000;
/// `alacritty_terminal 0.26` `Cell` size (char + fg + bg + flags + Option<Arc<CellExtra>>).
pub(crate) const ALACRITTY_CELL_BYTES: usize = 24;

/// Raw eviction shift detection window used for escape-heavy segments.
pub(crate) const FALLBACK_TOP_LINES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HistoryStatus {
    /// Configured limit (clamped to 100..=100_000).
    pub requested_limit: usize,
    /// Maximum lines retained by slint-term-core upstream.
    pub upstream_capacity: usize,
    /// Lines currently in upstream scrollback.
    pub upstream_lines: usize,
    /// Extra lines mirrored by the host after upstream eviction.
    pub archived_lines: usize,
    /// Maximum host archive lines for the configured limit.
    pub archive_capacity: usize,
    /// Effective total scrollback lines (archive + upstream, capped by limit).
    pub total_lines: usize,
    /// True when the configured limit is larger than the upstream capacity.
    pub beyond_upstream: bool,
    /// True if at least one eviction could not be captured exactly in the host archive.
    pub archive_gap: bool,
    /// Number of feed segments where archive capture could not determine the evicted lines.
    pub lost_segments: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    /// Include the live viewport rows after the scrollback.
    pub include_screen: bool,
    /// Include host-archived lines older than upstream's 10_000-line window.
    pub include_archive: bool,
    /// Optional cap on collected matches; `SearchResults::truncated` is set when hit.
    pub max_results: Option<usize>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            case_sensitive: false,
            whole_word: false,
            include_screen: true,
            include_archive: true,
            max_results: None,
        }
    }
}

/// One match in the host buffer. `line` is a 0-based index in
/// `[archive lines][upstream history lines][screen lines]`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SearchMatch {
    pub line: usize,
    /// 0-based cell column of the match start.
    pub col: usize,
    /// Width of the match in terminal cells.
    pub width: usize,
    /// Byte offsets in the trimmed physical line text.
    pub byte_start: usize,
    pub byte_len: usize,
    /// Match resides only in the host archive (older than upstream's 10_000 lines);
    /// upstream rendering cannot scroll to it.
    pub in_archive: bool,
    /// Match is in scrollback history (as opposed to the visible screen rows).
    pub in_scrollback: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SearchResults {
    pub query: String,
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
    pub history_lines: usize,
    pub archived_lines: usize,
    pub screen_rows: usize,
}

/// Highlight span relative to the currently visible viewport rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewHighlight {
    pub row: usize,
    pub col: usize,
    pub width: usize,
    pub active: bool,
}

pub(crate) fn row_text(terminal: &Terminal, row: usize) -> String {
    let cells = terminal.row(row);
    let mut line = String::new();
    for cell in cells {
        if cell.width == 0 {
            continue;
        }
        line.push_str(&cell.text);
    }
    line.trim_end().to_owned()
}

/// Heuristic terminal cell width for search column mapping / feed splitting.
/// Mirrors the widths that matter in terminal output: CJK/emoji wide, combining zero.
pub(crate) fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if ch.is_control() {
        return 0;
    }
    if matches!(
        cp,
        0x0300..=0x036f
            | 0x1ab0..=0x1aff
            | 0x1dc0..=0x1dff
            | 0x200b..=0x200f
            | 0x20d0..=0x20ff
            | 0xfe00..=0xfe0f
            | 0xfe20..=0xfe2f
    ) {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115f
            | 0x2e80..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe30..=0xfe4f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1faff
            | 0x20000..=0x3fffd
    ) {
        return 2;
    }
    1
}

pub(crate) fn cell_col_for_byte(line: &str, byte_idx: usize) -> usize {
    let mut col = 0;
    for (idx, ch) in line.char_indices() {
        if idx >= byte_idx {
            break;
        }
        col += char_display_width(ch);
    }
    col
}

/// Feed chunk classification used by the archive path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FeedSegment<'a> {
    pub bytes: &'a [u8],
    /// Contains an escape sequence other than SGR (cursor movement, OSC, etc.); use the
    /// conservative snapshot fallback instead of plain-text scroll prediction.
    pub complex: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscapeState {
    None,
    Esc,
    EscIntermediate,
    Csi { is_sgr: bool },
    Osc,
    OscEsc,
    String,
    StringEsc,
}

/// Persistent byte-stream splitter. Boundaries never split a UTF-8 scalar, and escape
/// state is carried across `feed()` calls so PTY chunk boundaries do not confuse the
/// archive prediction.
pub(crate) struct FeedSegmenter {
    state: EscapeState,
}

impl FeedSegmenter {
    pub(crate) fn new() -> Self {
        Self {
            state: EscapeState::None,
        }
    }

    pub(crate) fn split<'a>(&mut self, bytes: &'a [u8], cols: usize) -> Vec<FeedSegment<'a>> {
        let max_width = cols.saturating_sub(1).max(1);
        let mut out: Vec<FeedSegment<'a>> = Vec::new();
        let mut esc = self.state;
        let mut start = 0usize;
        let mut width = 0usize;
        // Continuation of an escape sequence from a previous feed chunk is never simple.
        let mut complex = esc != EscapeState::None;
        let mut i = 0usize;

        while i < bytes.len() {
            match esc {
                EscapeState::None => {
                    let b = bytes[i];
                    if b == b'\n' {
                        if i > start {
                            out.push(FeedSegment {
                                bytes: &bytes[start..i],
                                complex,
                            });
                        }
                        out.push(FeedSegment {
                            bytes: &bytes[i..i + 1],
                            complex: false,
                        });
                        i += 1;
                        start = i;
                        width = 0;
                        complex = false;
                        continue;
                    }
                    if b == 0x1b {
                        esc = EscapeState::Esc;
                        i += 1;
                        continue;
                    }
                    if b < 0x20 || b == 0x7f {
                        if b == b'\t' {
                            if width > 0 && width + 8 > max_width {
                                out.push(FeedSegment {
                                    bytes: &bytes[start..i],
                                    complex,
                                });
                                start = i;
                                width = 0;
                                complex = false;
                            }
                            width += 8;
                        }
                        i += 1;
                        continue;
                    }
                    let (ch, len) = decode_char(bytes, i);
                    let w = char_display_width(ch);
                    if w == 0 {
                        i += len;
                        continue;
                    }
                    if width > 0 && width + w > max_width {
                        out.push(FeedSegment {
                            bytes: &bytes[start..i],
                            complex,
                        });
                        start = i;
                        width = 0;
                        complex = false;
                    }
                    width += w;
                    i += len;
                }
                EscapeState::Esc => {
                    let b = bytes[i];
                    match b {
                        b'[' => {
                            esc = EscapeState::Csi { is_sgr: true };
                            i += 1;
                        }
                        b']' => {
                            esc = EscapeState::Osc;
                            complex = true;
                            i += 1;
                        }
                        b'P' | b'_' | b'^' | b'X' => {
                            esc = EscapeState::String;
                            complex = true;
                            i += 1;
                        }
                        0x20..=0x2f => {
                            esc = EscapeState::EscIntermediate;
                            complex = true;
                            i += 1;
                        }
                        0x30..=0x7e => {
                            esc = EscapeState::None;
                            complex = true;
                            i += 1;
                        }
                        _ => {
                            esc = EscapeState::None;
                            complex = true;
                            i += 1;
                        }
                    }
                }
                EscapeState::EscIntermediate => {
                    let b = bytes[i];
                    if (0x20..=0x2f).contains(&b) {
                        i += 1;
                    } else if (0x30..=0x7e).contains(&b) {
                        esc = EscapeState::None;
                        i += 1;
                    } else {
                        esc = EscapeState::None;
                        complex = true;
                        i += 1;
                    }
                }
                EscapeState::Csi { mut is_sgr } => {
                    let b = bytes[i];
                    if (0x40..=0x7e).contains(&b) {
                        if !(b == b'm' && is_sgr) {
                            complex = true;
                        }
                        esc = EscapeState::None;
                        i += 1;
                    } else {
                        if !(b.is_ascii_digit() || b == b';' || b == b':') {
                            is_sgr = false;
                        }
                        esc = EscapeState::Csi { is_sgr };
                        i += 1;
                    }
                }
                EscapeState::Osc => {
                    let b = bytes[i];
                    if b == 0x07 {
                        esc = EscapeState::None;
                        i += 1;
                    } else if b == 0x1b {
                        esc = EscapeState::OscEsc;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                EscapeState::OscEsc => {
                    let b = bytes[i];
                    if b == b'\\' {
                        esc = EscapeState::None;
                    } else if b != 0x1b {
                        esc = EscapeState::Osc;
                    }
                    i += 1;
                }
                EscapeState::String => {
                    let b = bytes[i];
                    if b == 0x07 {
                        esc = EscapeState::None;
                        i += 1;
                    } else if b == 0x1b {
                        esc = EscapeState::StringEsc;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                EscapeState::StringEsc => {
                    let b = bytes[i];
                    if b == b'\\' {
                        esc = EscapeState::None;
                    } else if b != 0x1b {
                        esc = EscapeState::String;
                    }
                    i += 1;
                }
            }

            // Bound pathological escape/control runs; the byte stream itself can always be
            // fed in pieces because slint-term-core keeps parser state across feed calls.
            if i - start >= 8192 {
                out.push(FeedSegment {
                    bytes: &bytes[start..i],
                    complex: complex || esc != EscapeState::None,
                });
                start = i;
                width = 0;
                complex = esc != EscapeState::None;
            }
        }

        if i > start {
            out.push(FeedSegment {
                bytes: &bytes[start..i],
                complex,
            });
        }
        self.state = esc;
        out
    }
}

impl Default for FeedSegmenter {
    fn default() -> Self {
        Self::new()
    }
}

fn decode_char(bytes: &[u8], i: usize) -> (char, usize) {
    let b = bytes[i];
    let len = if b < 0x80 {
        1
    } else if b & 0xe0 == 0xc0 {
        2
    } else if b & 0xf0 == 0xe0 {
        3
    } else if b & 0xf8 == 0xf0 {
        4
    } else {
        1
    };
    if len > 1 && i + len <= bytes.len() {
        if let Ok(s) = std::str::from_utf8(&bytes[i..i + len]) {
            if let Some(ch) = s.chars().next() {
                return (ch, len);
            }
        }
    }
    (b as char, 1)
}

/// Predict how many lines a simple (text/control/SGR) segment scrolls the primary screen.
/// The splitter bounds printable width to `cols - 1`, so normal output scrolls at most once.
pub(crate) fn predict_plain_scroll(
    bytes: &[u8],
    cols: usize,
    rows: usize,
    cursor_col: usize,
    cursor_row: usize,
) -> usize {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let mut row = cursor_row.min(rows - 1);
    let mut col = cursor_col;
    let mut scrolls = 0usize;
    let mut i = 0usize;
    let wrap = |row: &mut usize, scrolls: &mut usize| {
        if *row >= rows - 1 {
            *scrolls += 1;
        } else {
            *row += 1;
        }
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            // Skip CSI/SGR (simple segments only contain SGR; skip other short escapes too).
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        match b {
            b'\r' => {
                col = 0;
                i += 1;
            }
            b'\n' => {
                wrap(&mut row, &mut scrolls);
                i += 1;
            }
            b'\x08' => {
                col = col.saturating_sub(1);
                i += 1;
            }
            b'\t' => {
                let next = ((col / 8) + 1) * 8;
                col = next.min(cols.saturating_sub(1));
                i += 1;
            }
            0x00..=0x1f | 0x7f => {
                i += 1;
            }
            _ => {
                let (ch, len) = decode_char(bytes, i);
                let w = char_display_width(ch).max(1);
                // Pending wrap at the right margin: the next printable char wraps first.
                if col >= cols {
                    wrap(&mut row, &mut scrolls);
                    col = 0;
                }
                if col + w > cols {
                    wrap(&mut row, &mut scrolls);
                    col = 0;
                }
                col += w;
                i += len;
            }
        }
    }
    scrolls
}

/// Find query matches in one physical line. Returns `(byte_start, byte_len, col, width)`.
pub(crate) fn find_matches_in_line(
    line: &str,
    query: &str,
    opts: &SearchOptions,
) -> Vec<(usize, usize, usize, usize)> {
    if query.is_empty() {
        return Vec::new();
    }
    let (hay, needle) = if opts.case_sensitive {
        (line.to_owned(), query.to_owned())
    } else {
        (line.to_lowercase(), query.to_lowercase())
    };
    if needle.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut from = 0usize;
    while from <= hay.len() {
        let Some(rel) = hay[from..].find(&needle) else {
            break;
        };
        let start = from + rel;
        let end = start + needle.len();
        let mut ok = true;
        if opts.whole_word {
            let before = hay[..start].chars().next_back();
            let after = hay[end..].chars().next();
            let wordish = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
            if wordish(before) || wordish(after) {
                ok = false;
            }
        }
        if ok {
            // Lowercasing rarely changes byte lengths for terminal text; clamp into the
            // original line to keep column mapping safe.
            let b_start = start.min(line.len());
            let b_end = end.min(line.len());
            let col = cell_col_for_byte(line, b_start);
            let width = cell_col_for_byte(line, b_end).saturating_sub(col).max(1);
            out.push((b_start, b_end - b_start, col, width));
        }
        from = start + needle.len().max(1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_matches_hyphenated_query() {
        let line = "2026-12-22T10:00:00Z INFO colorize-probe 10.1.2.3";
        let opts = SearchOptions::default();
        assert_eq!(find_matches_in_line(line, "colorize", &opts).len(), 1);
        assert_eq!(find_matches_in_line(line, "colorize-probe", &opts).len(), 1);
    }

    #[test]
    fn splitter_keeps_utf8_scalars_and_sgr_simple() {
        let mut seg = FeedSegmenter::new();
        let text = "中文A\x1b[32mB\x1b[0m\r\nnext".as_bytes();
        let parts = seg.split(text, 80);
        assert!(parts.iter().all(|p| !p.complex));
        let rebuilt: Vec<u8> = parts.iter().flat_map(|p| p.bytes.to_vec()).collect();
        assert_eq!(rebuilt, text);
        // No segment boundary splits a UTF-8 scalar.
        for p in &parts {
            assert!(std::str::from_utf8(p.bytes).is_ok(), "{:?}", p.bytes);
        }
        // Newline is its own segment.
        assert!(parts.iter().any(|p| p.bytes == b"\n"));
    }

    #[test]
    fn splitter_tracks_escape_state_across_feeds() {
        let mut seg = FeedSegmenter::new();
        let first = seg.split(b"\x1b[3", 80);
        assert_eq!(first.len(), 1);
        let second = seg.split(b"2mok\r", 80);
        assert!(
            second[0].complex,
            "continuation segment must be conservative"
        );
        let rebuilt: Vec<u8> = first
            .iter()
            .chain(second.iter())
            .flat_map(|p| p.bytes.to_vec())
            .collect();
        assert_eq!(rebuilt, b"\x1b[32mok\r");
    }

    #[test]
    fn scroll_prediction_handles_newline_wrap_and_sgr() {
        // 4 columns, 2 rows. Cursor at bottom-left, one newline -> one scroll.
        assert_eq!(predict_plain_scroll(b"\n", 4, 2, 0, 1), 1);
        // Cursor on first row, newline -> no scroll.
        assert_eq!(predict_plain_scroll(b"\n", 4, 2, 0, 0), 0);
        // Bottom row, 3 printable cells on a 4-col screen from col 2 -> wrap -> scroll.
        assert_eq!(predict_plain_scroll(b"abc", 4, 2, 2, 1), 1);
        // SGR is zero width: no wrap.
        assert_eq!(predict_plain_scroll(b"\x1b[32mab\x1b[0m", 4, 2, 0, 1), 0);
        // Writing all 4 columns leaves a pending wrap (no scroll yet); the 5th wraps.
        assert_eq!(predict_plain_scroll(b"abcd", 4, 2, 0, 1), 0);
        assert_eq!(predict_plain_scroll(b"abcde", 4, 2, 0, 1), 1);
    }
}
