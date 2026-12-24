//! Decorations are display-only. Selection and terminal replies always read the underlying grid.
use super::*;
use alacritty_terminal::term::cell::Cell as RawCell;
use regex::Regex;
use std::{
    collections::VecDeque,
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    sync::LazyLock,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LineMarker(u64);
struct Record {
    id: LineMarker,
    identity: usize,
    line: Line,
    hash: u64,
    range: Range<usize>,
    ink: Ink,
    plain_only: bool,
}
#[derive(Default)]
pub(crate) struct Decorations {
    records: VecDeque<Record>,
    next: u64,
    kind: Directory,
    cr: bool,
    rewritten: bool,
    cmd_continuation: bool,
}
#[derive(Default, PartialEq, Eq)]
enum Directory {
    #[default]
    None,
    Cmd,
    PowerShellPath,
    PowerShell,
}
type Grid = alacritty_terminal::Grid<RawCell>;

fn first(grid: &Grid, mut line: Line) -> Line {
    while line > grid.topmost_line()
        && grid[Line(line.0 - 1)][grid.last_column()]
            .flags
            .contains(Flags::WRAPLINE)
    {
        line.0 -= 1;
    }
    line
}
fn identity(grid: &Grid, line: Line) -> usize {
    std::ptr::from_ref(&grid[line][Column(0)]) as usize
}
fn current_text(grid: &Grid, start: Line) -> Option<(String, bool)> {
    let mut text = String::new();
    let mut plain = true;
    for y in start.0..=grid.bottommost_line().0 {
        let row = &grid[Line(y)];
        for x in 0..grid.columns() {
            let c = &row[Column(x)];
            if c.flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            plain &= c.fg == Color::Named(NamedColor::Foreground)
                && c.bg == Color::Named(NamedColor::Background)
                && (c.flags - Flags::WRAPLINE - Flags::WIDE_CHAR).is_empty();
            text.push(c.c);
            if let Some(comb) = c.zerowidth() {
                text.extend(comb);
            }
        }
        if text.len() > 8192 {
            return None;
        }
        if !row[grid.last_column()].flags.contains(Flags::WRAPLINE) {
            break;
        }
    }
    text.truncate(text.trim_end_matches(' ').len());
    Some((text, plain))
}
fn hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}
static WARN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(WARN(?:ING)?|警告)\s*[:：\[]").unwrap());
static ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:ERROR|FATAL|错误)\s*[:：\[]|(?:access is denied\.|the system cannot find the (?:file|path) specified\.|file not found|the syntax of the command is incorrect\.|命令语法不正确。|拒绝访问。|系统找不到指定的(?:文件|路径)。|找不到文件|'.+' (?:is not recognized as an internal or external command,|不是内部或外部命令，也不是可运行的程序))$)").unwrap()
});
static CMD_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:Directory of [A-Z]:\\|[A-Z]:\\.*的目录$)").unwrap());
static PS_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:Directory|目录)\s*[:：]\s*(?:[A-Z]:\\|\\\\[^\\]+\\)").unwrap()
});
static CMD_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\d{1,4}[/.-]\d{1,2}[/.-]\d{1,4}\s+\d{1,2}:\d{2}(?:\s*[AP]M)?\s+[\d,.]+\s+\S")
        .unwrap()
});
static PS_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[-a][rwahs\-l+]{4,6}\s+\d{1,4}[/.-]\d{1,2}[/.-]\d{1,4}\s+\d{1,2}:\d{2}(?:\s*[AP]M)?\s+\d+\s+\S").unwrap()
});
static CMD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*[\d./-]+\s+\d+:\d+(?:\s*[AP]M)?\s+<(?:DIR|JUNCTION|SYMLINKD)>\s+(.+?)\s*$")
        .unwrap()
});
static PS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*d[rwahs\-l+]{4,6}\s+[\d./-]+\s+\d+:\d+(?:\s*[AP]M)?\s+(.+?)\s*$").unwrap()
});
impl Decorations {
    pub fn mark(
        &mut self,
        grid: &Grid,
        y: Line,
        range: Range<usize>,
        ink: Ink,
    ) -> Option<LineMarker> {
        let start = first(grid, y);
        let (text, _) = current_text(grid, start)?;
        if range.is_empty() || text.get(range.clone()).is_none() {
            return None;
        }
        let id = LineMarker(self.next);
        self.next = self.next.wrapping_add(1);
        self.records.push_back(Record {
            id,
            identity: identity(grid, start),
            line: start,
            hash: hash(&text),
            range,
            ink,
            plain_only: false,
        });
        if self.records.len() > 2000 {
            self.records.pop_front();
        }
        Some(id)
    }
    pub fn remove(&mut self, id: LineMarker) {
        self.records.retain(|r| r.id != id);
    }
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
    /// A historical row moving toward the screen during ordinary output has been recycled.
    /// Reconcile between bounded parser batches, before a ring slot can make a full turn.
    pub fn reconcile(&mut self, grid: &Grid) {
        if self.records.is_empty() {
            return;
        }
        let positions: std::collections::HashMap<_, _> = (grid.topmost_line().0
            ..=grid.bottommost_line().0)
            .map(|y| (identity(grid, Line(y)), Line(y)))
            .collect();
        self.records.retain_mut(|record| {
            let Some(&line) = positions.get(&record.identity) else {
                return false;
            };
            if record.line < Line(0) && line > record.line {
                return false;
            }
            if line >= Line(0)
                && current_text(grid, line).is_none_or(|(text, _)| hash(&text) != record.hash)
            {
                return false;
            }
            record.line = line;
            true
        });
    }
    pub fn remap(&mut self, grid: &Grid, origins: &std::collections::HashMap<usize, Line>) {
        self.records.retain_mut(|r| {
            let Some(&line) = origins.get(&r.identity) else {
                return false;
            };
            if current_text(grid, line).is_none_or(|(s, _)| hash(&s) != r.hash) {
                return false;
            }
            r.identity = identity(grid, line);
            r.line = line;
            true
        });
    }
    pub fn clear(&mut self) {
        self.records.clear();
        self.begin();
    }
    pub fn begin(&mut self) {
        self.kind = Directory::None;
        self.cr = false;
        self.rewritten = false;
        self.cmd_continuation = false;
    }
    pub fn cr(&mut self) {
        self.cr = true;
    }
    pub fn text(&mut self) {
        if self.cr {
            self.rewritten = true;
        }
        self.cr = false;
    }
    pub fn overwrite(&mut self) {
        self.rewritten = true;
    }
    pub fn complete(&mut self, grid: &Grid, y: Line) {
        self.cr = false;
        if std::mem::take(&mut self.rewritten) {
            return;
        }
        let start = first(grid, y);
        let Some((text, true)) = current_text(grid, start) else {
            return;
        };
        let s = text.trim();
        let all = 0..text.len();
        let continuation = std::mem::take(&mut self.cmd_continuation);
        let span = if WARN.is_match(s) {
            self.kind = Directory::None;
            Some((all, 3))
        } else if ERROR.is_match(s)
            || continuation
                && (s.eq_ignore_ascii_case("operable program or batch file.")
                    || s == "或批处理文件。")
        {
            self.kind = Directory::None;
            self.cmd_continuation = s.starts_with('\'');
            Some((all, 1))
        } else if CMD_PATH.is_match(s) {
            self.kind = Directory::Cmd;
            None
        } else if PS_PATH.is_match(s) {
            self.kind = Directory::PowerShellPath;
            None
        } else if s
            .split_whitespace()
            .eq(["Mode", "LastWriteTime", "Length", "Name"])
        {
            self.kind = if self.kind == Directory::PowerShellPath {
                Directory::PowerShell
            } else {
                Directory::None
            };
            None
        } else {
            let regex = match self.kind {
                Directory::Cmd => Some(&*CMD),
                Directory::PowerShell => Some(&*PS),
                _ => None,
            };
            let span = regex
                .and_then(|r| r.captures(&text))
                .and_then(|caps| caps.get(1).map(|m| (m.range(), 4)));
            if span.is_none()
                && !s.chars().all(|c| c == '-' || c.is_whitespace())
                && !(self.kind == Directory::Cmd && CMD_FILE.is_match(s)
                    || self.kind == Directory::PowerShell && PS_FILE.is_match(s))
            {
                self.kind = Directory::None;
            }
            span
        };
        if let Some((range, color)) = span
            && self.mark(grid, y, range, Ink::Indexed(color)).is_some()
        {
            self.records.back_mut().unwrap().plain_only = true;
        }
    }
    pub fn paint(&self, grid: &Grid, line: Line, cells: &mut [Cell]) {
        if self.records.is_empty() {
            return;
        }
        let start = first(grid, line);
        let key = identity(grid, start);
        if !self.records.iter().any(|r| r.identity == key) {
            return;
        }
        let Some((text, plain)) = current_text(grid, start) else {
            return;
        };
        let digest = hash(&text);
        let offset = (start.0..line.0)
            .flat_map(|y| (0..grid.columns()).map(move |x| &grid[Point::new(Line(y), Column(x))]))
            .filter(|c| {
                !c.flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            })
            .map(|c| {
                c.c.len_utf8()
                    + c.zerowidth()
                        .unwrap_or_default()
                        .iter()
                        .map(|c| c.len_utf8())
                        .sum::<usize>()
            })
            .sum::<usize>();
        for r in self
            .records
            .iter()
            .filter(|r| r.identity == key && r.hash == digest && (!r.plain_only || plain))
        {
            let mut n = offset;
            for c in cells.iter_mut().filter(|c| c.width > 0) {
                if r.range.contains(&n) {
                    c.fg = r.ink;
                }
                n += c.text.len();
            }
        }
    }
    // Reflow may reallocate every row. Use logical-line order to distinguish duplicate strings.
    pub fn anchors(&self, grid: &Grid) -> Vec<(LineMarker, usize)> {
        if self.records.is_empty() {
            return Vec::new();
        }
        let mut result = Vec::new();
        let mut ordinal = 0;
        for y in grid.topmost_line().0..=grid.bottommost_line().0 {
            let line = Line(y);
            if first(grid, line) != line {
                continue;
            }
            let key = identity(grid, line);
            for record in self.records.iter().filter(|r| r.identity == key) {
                if current_text(grid, line).is_some_and(|(s, _)| hash(&s) == record.hash) {
                    result.push((record.id, ordinal));
                }
            }
            ordinal += 1;
        }
        result
    }
    pub fn reflow(&mut self, grid: &Grid, anchors: &[(LineMarker, usize)]) {
        if self.records.is_empty() {
            return;
        }
        let lines: Vec<_> = (grid.topmost_line().0..=grid.bottommost_line().0)
            .map(Line)
            .filter(|y| first(grid, *y) == *y)
            .collect();
        self.records.retain_mut(|r| {
            let Some(line) = anchors
                .iter()
                .find(|(id, _)| *id == r.id)
                .and_then(|(_, n)| lines.get(*n))
            else {
                return false;
            };
            if current_text(grid, *line).is_none_or(|(s, _)| hash(&s) != r.hash) {
                return false;
            }
            r.identity = identity(grid, *line);
            r.line = *line;
            true
        });
    }
}
