//! 终端网格：喂入转义序列得到纯数据网格，不依赖 UI，可独立单测。
//! 覆盖 SGR 颜色、光标移动、擦除、滚动、OSC 7(cwd)/OSC 133(命令块)。

use std::collections::VecDeque;

use unicode_width::UnicodeWidthChar;

/// 前台/背景颜色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// 终端单元格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Color::Default,
            bg: Color::Default,
            bold: false,
            underline: false,
            reverse: false,
        }
    }
}

/// 命令块（来自 OSC 133）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandBlock {
    pub marker: String,
    pub prompt_row: usize,
}

/// 终端网格主体。
pub struct TerminalGrid {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    /// 延迟换行：光标停在最后一列且下一个可打印字符应换到下一行。
    pub wrap_pending: bool,
    pub scrollback: VecDeque<Vec<Cell>>,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub command_blocks: Vec<CommandBlock>,
    pub max_scrollback: usize,

    // SGR 当前属性
    fg: Color,
    bg: Color,
    bold: bool,
    underline: bool,
    reverse: bool,

    // vte 解析状态
    parser: vte::Parser,
}

impl TerminalGrid {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            cells: vec![Cell::default(); cols * rows],
            cursor_row: 0,
            cursor_col: 0,
            wrap_pending: false,
            scrollback: VecDeque::new(),
            cwd: None,
            title: None,
            command_blocks: Vec::new(),
            max_scrollback: 2000,
            fg: Color::Default,
            bg: Color::Default,
            bold: false,
            underline: false,
            reverse: false,
            parser: vte::Parser::new(),
        }
    }

    /// 喂入一段字节流（来自 PTY）。
    /// 用 mem::replace 暂时取出 parser，避免与 self(作为 Performer) 的双重可变借用。
    pub fn advance(&mut self, bytes: &[u8]) {
        let mut parser = std::mem::replace(&mut self.parser, vte::Parser::new());
        parser.advance(self, bytes);
        self.parser = parser;
    }

    fn idx(&self, row: usize, col: usize) -> usize {
        row * self.cols + col
    }

    fn current_cell_mut(&mut self) -> &mut Cell {
        let i = self.idx(self.cursor_row, self.cursor_col);
        &mut self.cells[i]
    }

    fn scroll_up_one(&mut self) {
        let removed = self.cells[..self.cols].to_vec();
        self.cells.rotate_left(self.cols);
        let n = self.cells.len();
        for cell in &mut self.cells[n - self.cols..] {
            *cell = Cell::default();
        }
        self.scrollback.push_back(removed);
        while self.scrollback.len() > self.max_scrollback {
            self.scrollback.pop_front();
        }
    }

    fn line_feed(&mut self) {
        self.wrap_pending = false;
        if self.cursor_row + 1 >= self.rows {
            self.scroll_up_one();
            self.cursor_row = self.rows - 1;
        } else {
            self.cursor_row += 1;
        }
    }

    fn put_char(&mut self, c: char) {
        let width = UnicodeWidthChar::width(c).unwrap_or(0).max(1);
        // 上一字符刚好写满行尾时留下的延迟换行，在这里兑现。
        if self.wrap_pending {
            self.line_feed();
            self.cursor_col = 0;
            self.wrap_pending = false;
        }
        // 宽字符在当前行放不下时也换行。
        if self.cursor_col + width > self.cols {
            self.line_feed();
            self.cursor_col = 0;
        }
        // 宽字符后续单元格置为占位空格
        for k in 1..width {
            let col = self.cursor_col + k;
            if col < self.cols {
                let i = self.idx(self.cursor_row, col);
                self.cells[i] = Cell::default();
            }
        }
        let fg = self.fg;
        let bg = self.bg;
        let bold = self.bold;
        let underline = self.underline;
        let reverse = self.reverse;
        let cell = self.current_cell_mut();
        cell.ch = c;
        cell.fg = fg;
        cell.bg = bg;
        cell.bold = bold;
        cell.underline = underline;
        cell.reverse = reverse;
        self.cursor_col += width;
        if self.cursor_col >= self.cols {
            // 不能把 cursor_col 夹回 cols-1 后什么都不做——那样下一个字符会
            // 覆盖最后一格，自动换行永远不会发生。记住“待换行”状态即可。
            self.wrap_pending = true;
            self.cursor_col = self.cols - 1;
        }
    }

    fn erase_line(&mut self, mode: u8) {
        let start = match mode {
            0 => self.cursor_col,
            1 => 0,
            2 => 0,
            _ => self.cursor_col,
        };
        let end = match mode {
            0 => self.cols,
            1 => self.cursor_col + 1,
            2 => self.cols,
            _ => self.cols,
        };
        for col in start..end.min(self.cols) {
            let i = self.idx(self.cursor_row, col);
            self.cells[i] = Cell::default();
        }
    }

    fn erase_display(&mut self, mode: u8) {
        match mode {
            0 => {
                self.erase_line(0);
                let cols = self.cols;
                for row in self.cursor_row + 1..self.rows {
                    for cell in &mut self.cells[row * cols..(row + 1) * cols] {
                        *cell = Cell::default();
                    }
                }
            }
            1 => {
                self.erase_line(1);
                let cols = self.cols;
                for row in 0..self.cursor_row {
                    for cell in &mut self.cells[row * cols..(row + 1) * cols] {
                        *cell = Cell::default();
                    }
                }
            }
            2 | 3 => {
                for cell in &mut self.cells {
                    *cell = Cell::default();
                }
                if mode == 3 {
                    self.scrollback.clear();
                }
                self.cursor_row = 0;
                self.cursor_col = 0;
            }
            _ => {}
        }
    }

    fn apply_sgr(&mut self, params: &[Vec<i64>]) {
        // 单趟解析：38;5;n / 38;2;r;g;b 中的成分是颜色数据，不能再被当成
        // 独立 SGR 码解释（旧实现里 38;5;1 会顺带置粗体、38;5;0 会清空
        // 已有属性、38;2;...;7 会置反显）。
        let flat: Vec<i64> = params.iter().flatten().copied().collect();
        let mut i = 0;
        while i < flat.len() {
            let p = flat[i];
            match p {
                38 if i + 2 < flat.len() && flat[i + 1] == 5 => {
                    self.fg = Color::Indexed(flat[i + 2].clamp(0, 255) as u8);
                    i += 3;
                }
                48 if i + 2 < flat.len() && flat[i + 1] == 5 => {
                    self.bg = Color::Indexed(flat[i + 2].clamp(0, 255) as u8);
                    i += 3;
                }
                38 if i + 4 < flat.len() && flat[i + 1] == 2 => {
                    self.fg = Color::Rgb(
                        flat[i + 2].clamp(0, 255) as u8,
                        flat[i + 3].clamp(0, 255) as u8,
                        flat[i + 4].clamp(0, 255) as u8,
                    );
                    i += 5;
                }
                48 if i + 4 < flat.len() && flat[i + 1] == 2 => {
                    self.bg = Color::Rgb(
                        flat[i + 2].clamp(0, 255) as u8,
                        flat[i + 3].clamp(0, 255) as u8,
                        flat[i + 4].clamp(0, 255) as u8,
                    );
                    i += 5;
                }
                38 | 48 => {
                    // 残缺的扩展色序列：仅丢弃引导码，后续参数仍按普通码处理。
                    i += 1;
                }
                0 => {
                    self.fg = Color::Default;
                    self.bg = Color::Default;
                    self.bold = false;
                    self.underline = false;
                    self.reverse = false;
                    i += 1;
                }
                1 => {
                    self.bold = true;
                    i += 1;
                }
                4 => {
                    self.underline = true;
                    i += 1;
                }
                7 => {
                    self.reverse = true;
                    i += 1;
                }
                22 => {
                    self.bold = false;
                    i += 1;
                }
                24 => {
                    self.underline = false;
                    i += 1;
                }
                27 => {
                    self.reverse = false;
                    i += 1;
                }
                30..=37 => {
                    self.fg = Color::Indexed((p - 30) as u8);
                    i += 1;
                }
                90..=97 => {
                    self.fg = Color::Indexed((p - 90 + 8) as u8);
                    i += 1;
                }
                40..=47 => {
                    self.bg = Color::Indexed((p - 40) as u8);
                    i += 1;
                }
                100..=107 => {
                    self.bg = Color::Indexed((p - 100 + 8) as u8);
                    i += 1;
                }
                39 => {
                    self.fg = Color::Default;
                    i += 1;
                }
                49 => {
                    self.bg = Color::Default;
                    i += 1;
                }
                _ => i += 1,
            }
        }
    }

    fn handle_osc(&mut self, params: &[&[u8]]) {
        if params.is_empty() {
            return;
        }
        let code = params[0];
        match code {
            b"0" | b"2" => {
                if let Some(title) = params.get(1) {
                    self.title = Some(String::from_utf8_lossy(title).into_owned());
                }
            }
            b"7" => {
                // OSC 7: file://host/path —— 提取 path 作为 cwd
                if let Some(uri) = params.get(1) {
                    let s = String::from_utf8_lossy(uri);
                    if let Some(path) = s.strip_prefix("file://") {
                        let path = path
                            .split_once('/')
                            .map(|(_, p)| format!("/{p}"))
                            .unwrap_or_else(|| "/".into());
                        self.cwd = Some(percent_decode(&path));
                    } else {
                        self.cwd = Some(s.into_owned());
                    }
                }
            }
            b"133" => {
                // OSC 133;A/B/C/D[;exit_code] —— 命令块边界
                // vte 会把 `D;0` 拆成多个参数，这里重新拼回以保留退出码。
                if params.len() > 1 {
                    let marker = params[1..]
                        .iter()
                        .map(|p| String::from_utf8_lossy(p))
                        .collect::<Vec<_>>()
                        .join(";");
                    let first = marker.chars().next().unwrap_or('?').to_string();
                    let stored = if first == "A" { first } else { marker };
                    self.command_blocks.push(CommandBlock {
                        marker: stored,
                        prompt_row: self.cursor_row,
                    });
                    if self.command_blocks.len() > 500 {
                        self.command_blocks.remove(0);
                    }
                }
            }
            _ => {}
        }
    }

    /// resize 后做简单 reflow：保留屏幕内容；行数收缩时被挤出的顶部行、
    /// 列数收缩时右侧超出的部分，都按新宽度切分后进入 scrollback。
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let old_cols = self.cols;
        let old_rows = self.rows;
        let keep_rows = rows.min(old_rows);
        let drop_top = old_rows - keep_rows;

        // 行数收缩：顶部被挤出的行进入 scrollback。
        for r in 0..drop_top {
            let row = self.cells[r * old_cols..(r + 1) * old_cols].to_vec();
            self.push_scrollback_cells(&row, cols);
        }

        let mut rebuilt = vec![Cell::default(); cols * rows];
        for r in 0..keep_rows {
            let src = drop_top + r;
            let base = src * old_cols;
            for c in 0..cols.min(old_cols) {
                rebuilt[r * cols + c] = self.cells[base + c];
            }
            // 列数收缩：右侧超出的部分也进入 scrollback。
            if cols < old_cols {
                let tail = self.cells[base + cols..base + old_cols].to_vec();
                if tail.iter().any(|cell| *cell != Cell::default()) {
                    self.push_scrollback_cells(&tail, cols);
                }
            }
        }

        self.cells = rebuilt;
        self.cols = cols;
        self.rows = rows;
        // 顶部行被挤出时光标也要相应上移。
        self.cursor_row = self.cursor_row.saturating_sub(drop_top).min(rows - 1);
        self.cursor_col = self.cursor_col.min(cols - 1);
        self.wrap_pending = false;
    }

    /// 把一段单元格按指定宽度切成若干行压入 scrollback，并遵守容量上限。
    fn push_scrollback_cells(&mut self, cells: &[Cell], width: usize) {
        let width = width.max(1);
        let mut rest = cells;
        while !rest.is_empty() {
            let n = rest.len().min(width);
            let mut row = rest[..n].to_vec();
            row.resize(width, Cell::default());
            self.scrollback.push_back(row);
            while self.scrollback.len() > self.max_scrollback {
                self.scrollback.pop_front();
            }
            rest = &rest[n..];
        }
    }

    /// 可见行（含 scrollback 的最后 rows 行 + 当前屏幕），供 UI 渲染。
    pub fn visible_lines(&self) -> Vec<&[Cell]> {
        let mut lines: Vec<&[Cell]> = Vec::new();
        let skip = self.scrollback.len().saturating_sub(self.rows);
        for row in self.scrollback.iter().skip(skip) {
            lines.push(&row[..]);
        }
        for r in 0..self.rows {
            lines.push(&self.cells[r * self.cols..(r + 1) * self.cols]);
        }
        lines
    }

    pub fn screen_line(&self, row: usize) -> &[Cell] {
        &self.cells[row * self.cols..(row + 1) * self.cols]
    }

    /// 以 DSR 应答格式（`\x1b[row;colR`，1-based）报告当前光标位置。
    /// 仅作「前端不应答时的兜底」，默认不启用；真实应答由前端 xterm.js 给出。
    pub fn dsr_cursor_report(&self) -> Vec<u8> {
        // 真实终端在写满一行后把光标报告为“下一行的第 1 列之前的虚拟列”，
        // 即 1-based 的 cols+1；这里用 0-based 的 cols 表示同一个位置。
        let col = if self.wrap_pending {
            self.cols
        } else {
            self.cursor_col
        };
        crate::dsr_response_at(self.cursor_row, col)
    }

    /// 把当前屏幕导出为纯文本（每行 trim 尾部空格），供 UI 显示。
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        for r in 0..self.rows {
            let line: String = self.screen_line(r).iter().map(|c| c.ch).collect();
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }
}

/// 简单的 URL 百分号解码（OSC 7 路径）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl vte::Perform for TerminalGrid {
    fn print(&mut self, c: char) {
        self.put_char(c);
    }

    fn execute(&mut self, byte: u8) {
        // 任何控制字符都会打断“行尾待换行”状态（光标位置被显式改变）。
        self.wrap_pending = false;
        match byte {
            b'\n' | 0x0b | 0x0c => self.line_feed(),
            b'\r' => self.cursor_col = 0,
            0x08 => self.cursor_col = self.cursor_col.saturating_sub(1),
            b'\t' => {
                let next = ((self.cursor_col / 8) + 1) * 8;
                self.cursor_col = next.min(self.cols - 1);
            }
            0x07 => {} // BEL
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        _intermediates: &[u8],
        _ignore: bool,
        c: char,
    ) {
        // CSI 光标移动/编辑会取消待换行状态。
        self.wrap_pending = false;
        let groups: Vec<Vec<i64>> = params
            .iter()
            .map(|g| g.iter().map(|&x| x as i64).collect())
            .collect();
        let flat: Vec<i64> = groups.iter().flatten().copied().collect();
        let p0 = flat.first().copied().unwrap_or(0).max(0) as usize;
        match c {
            'A' => self.cursor_row = self.cursor_row.saturating_sub(p0.max(1)),
            'B' => self.cursor_row = (self.cursor_row + p0.max(1)).min(self.rows - 1),
            'C' => self.cursor_col = (self.cursor_col + p0.max(1)).min(self.cols - 1),
            'D' => self.cursor_col = self.cursor_col.saturating_sub(p0.max(1)),
            'E' => {
                self.cursor_row = (self.cursor_row + p0.max(1)).min(self.rows - 1);
                self.cursor_col = 0;
            }
            'F' => {
                self.cursor_row = self.cursor_row.saturating_sub(p0.max(1));
                self.cursor_col = 0;
            }
            'G' | '`' => self.cursor_col = p0.saturating_sub(1).min(self.cols - 1),
            'H' | 'f' => {
                let row = flat.first().copied().unwrap_or(1).max(1) as usize;
                let col = flat.get(1).copied().unwrap_or(1).max(1) as usize;
                self.cursor_row = row.saturating_sub(1).min(self.rows - 1);
                self.cursor_col = col.saturating_sub(1).min(self.cols - 1);
            }
            'J' => self.erase_display(p0 as u8),
            'K' => self.erase_line(p0 as u8),
            'P' => {
                // 删除字符：一次最多删除本行剩余列数，批量搬移避免超大参数循环卡死。
                let n = p0.max(1).min(self.cols - self.cursor_col);
                let row_start = self.idx(self.cursor_row, 0);
                let col = self.cursor_col;
                self.cells
                    .copy_within(row_start + col + n..row_start + self.cols, row_start + col);
                for cell in &mut self.cells[row_start + self.cols - n..row_start + self.cols] {
                    *cell = Cell::default();
                }
            }
            'm' => self.apply_sgr(&groups),
            'S' => {
                // 向上滚动：参数裁剪到 rows 并批量搬运，每个旧顶行最多进一次回滚缓冲。
                let n = p0.max(1).min(self.rows);
                for row in 0..n {
                    let start = self.idx(row, 0);
                    let removed = self.cells[start..start + self.cols].to_vec();
                    self.scrollback.push_back(removed);
                    while self.scrollback.len() > self.max_scrollback {
                        self.scrollback.pop_front();
                    }
                }
                let shift = n * self.cols;
                self.cells.copy_within(shift.., 0);
                let len = self.cells.len();
                for cell in &mut self.cells[len - shift..] {
                    *cell = Cell::default();
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {}

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.handle_osc(params);
    }

    fn hook(&mut self, _params: &vte::Params, _intermediates: &[u8], _ignore: bool, _action: char) {
    }
    fn put(&mut self, _byte: u8) {}
    fn unhook(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_and_newline() {
        let mut g = TerminalGrid::new(10, 3);
        g.advance(b"hi\r\nworld");
        assert_eq!(g.cursor_row, 1);
        let line: String = g.screen_line(1)[..5].iter().map(|c| c.ch).collect();
        assert_eq!(line, "world");
    }

    #[test]
    fn sgr_colors() {
        let mut g = TerminalGrid::new(10, 2);
        g.advance(b"\x1b[31;44mX");
        let cell = g.screen_line(0)[0];
        assert_eq!(cell.fg, Color::Indexed(1));
        assert_eq!(cell.bg, Color::Indexed(4));
    }

    #[test]
    fn osc7_cwd() {
        let mut g = TerminalGrid::new(20, 2);
        g.advance(b"\x1b]7;file://host/home/user%20dir\x1b\\");
        assert_eq!(g.cwd.as_deref(), Some("/home/user dir"));
    }

    #[test]
    fn osc133_command_blocks() {
        let mut g = TerminalGrid::new(20, 4);
        g.advance(b"\x1b]133;A\x07prompt\x1b]133;B\x07cmd\x1b]133;C\x07\x1b]133;D;0\x07");
        assert_eq!(g.command_blocks.len(), 4);
        assert_eq!(g.command_blocks[0].marker, "A");
        assert_eq!(g.command_blocks[3].marker, "D;0");
    }

    #[test]
    fn scrollback_overflow() {
        let mut g = TerminalGrid::new(5, 2);
        for i in 0..5 {
            g.advance(format!("L{i}\r\n").as_bytes());
        }
        assert!(!g.scrollback.is_empty());
    }

    #[test]
    fn cursor_move_and_erase() {
        let mut g = TerminalGrid::new(5, 2);
        g.advance(b"abcdef");
        // col 停在 4, 上下移动后擦行
        g.advance(b"\x1b[1A\x1b[2K");
        let line: String = g.screen_line(0).iter().map(|c| c.ch).collect();
        assert!(line.chars().all(|c| c == ' '));
    }

    #[test]
    fn dsr_report_follows_real_cursor_position() {
        let mut g = TerminalGrid::new(20, 10);
        // 光标移动到 (row 3, col 7)（0-based），CSIP 为 1-based 参数。
        g.advance(b"\x1b[4H\x1b[7C");
        assert_eq!(g.cursor_row, 3);
        assert_eq!(g.cursor_col, 7);
        assert_eq!(g.dsr_cursor_report(), b"\x1b[4;8R");
    }

    #[test]
    fn resize_reflow_keeps_content() {
        let mut g = TerminalGrid::new(10, 3);
        g.advance(b"hello");
        g.resize(5, 5);
        assert_eq!(g.cols, 5);
        let line: String = g.screen_line(0).iter().map(|c| c.ch).collect();
        assert!(line.starts_with("hello"));
    }

    #[test]
    fn auto_wrap_on_full_line() {
        let mut g = TerminalGrid::new(5, 2);
        g.advance(b"abcdefgh");
        let l0: String = g.screen_line(0).iter().map(|c| c.ch).collect();
        let l1: String = g.screen_line(1).iter().map(|c| c.ch).collect();
        assert_eq!(l0, "abcde");
        assert_eq!(l1, "fgh  ");
        assert_eq!((g.cursor_row, g.cursor_col), (1, 3));
        assert!(!g.wrap_pending);
    }

    #[test]
    fn wrap_pending_is_reported_and_cancelled_by_controls() {
        let mut g = TerminalGrid::new(5, 2);
        g.advance(b"abcde");
        assert!(g.wrap_pending);
        assert_eq!(g.dsr_cursor_report(), b"\x1b[1;6R");
        // 回车取消待换行，下一个字符覆盖本行首列而不是触发换行。
        g.advance(b"\rX");
        assert!(!g.wrap_pending);
        assert_eq!(g.screen_line(0)[0].ch, 'X');
    }

    #[test]
    fn sgr_extended_index_color_does_not_leak_into_attributes() {
        let mut g = TerminalGrid::new(10, 2);
        g.advance(b"\x1b[38;5;1mX");
        let c = g.screen_line(0)[0];
        assert_eq!(c.fg, Color::Indexed(1));
        assert!(!c.bold);
        assert!(!c.underline);
        assert!(!c.reverse);
    }

    #[test]
    fn sgr_extended_rgb_does_not_leak_into_attributes() {
        let mut g = TerminalGrid::new(10, 2);
        g.advance(b"\x1b[38;2;255;0;7mX");
        let c = g.screen_line(0)[0];
        assert_eq!(c.fg, Color::Rgb(255, 0, 7));
        assert!(!c.bold);
        assert!(!c.reverse);
    }

    #[test]
    fn sgr_index_zero_does_not_reset_existing_attributes() {
        let mut g = TerminalGrid::new(10, 2);
        g.advance(b"\x1b[1m\x1b[48;5;0mX");
        let c = g.screen_line(0)[0];
        assert!(c.bold);
        assert_eq!(c.bg, Color::Indexed(0));
    }

    #[test]
    fn resize_shrink_rows_pushes_top_into_scrollback() {
        let mut g = TerminalGrid::new(5, 3);
        g.advance(b"11111\r\n22222\r\n33333");
        g.resize(5, 2);
        assert_eq!(g.scrollback.len(), 1);
        let sb: String = g.scrollback[0].iter().map(|c| c.ch).collect();
        assert_eq!(sb, "11111");
        let l0: String = g.screen_line(0).iter().map(|c| c.ch).collect();
        let l1: String = g.screen_line(1).iter().map(|c| c.ch).collect();
        assert_eq!(l0, "22222");
        assert_eq!(l1, "33333");
    }

    #[test]
    fn resize_shrink_cols_pushes_overflow_into_scrollback() {
        let mut g = TerminalGrid::new(6, 1);
        g.advance(b"ABCDEF");
        g.resize(3, 1);
        let l0: String = g.screen_line(0).iter().map(|c| c.ch).collect();
        assert_eq!(l0, "ABC");
        assert_eq!(g.scrollback.len(), 1);
        let sb: String = g.scrollback[0].iter().map(|c| c.ch).collect();
        assert_eq!(sb, "DEF");
    }

    #[test]
    fn csi_delete_chars_clamps_huge_param() {
        let mut g = TerminalGrid::new(6, 2);
        g.advance(b"abcdef\r\n123456\x1b[1;2H");
        // 从列 1 删除超多字符（65535）：应清掉 col1..end，保留首列。
        g.advance(b"\x1b[65535P");
        let l0: String = g.screen_line(0).iter().map(|c| c.ch).collect();
        assert_eq!(l0, "a     ");
        // 第二行不受影响。
        let l1: String = g.screen_line(1).iter().map(|c| c.ch).collect();
        assert_eq!(l1, "123456");
    }

    #[test]
    fn csi_scroll_up_clamps_huge_param_and_keeps_scrollback_bounded() {
        let mut g = TerminalGrid::new(4, 3);
        g.advance(b"1111\r\n2222\r\n3333");
        g.advance(b"\x1b[65535S");
        // 全部旧行进入回滚缓冲（最多 max_scrollback 行），屏幕清空且不长时间卡死。
        assert_eq!(g.scrollback.len(), 3);
        for row in 0..3 {
            let line: String = g.screen_line(row).iter().map(|c| c.ch).collect();
            assert_eq!(line, "    ");
        }
        assert_eq!(g.scrollback.len(), g.max_scrollback.min(3));
    }
}
