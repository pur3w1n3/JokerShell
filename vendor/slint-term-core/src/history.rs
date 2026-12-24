//! Shared scrollback accounting, independent of rendering and separate from process RSS.
use alacritty_terminal::{
    Grid,
    grid::{Cursor, Dimensions, GridCell, Scroll},
    index::{Column, Line, Point},
    term::cell::{Cell, CellExtra, Flags, ResetDiscriminant},
    vte::ansi::{Color, NamedColor},
};
use std::sync::{Arc, Mutex, OnceLock};
use std::{collections::VecDeque, mem::size_of};

fn extra_bytes(c: &Cell) -> usize {
    if c.extra.is_none() {
        return 0;
    }
    let mut bytes = size_of::<CellExtra>()
        + 2 * size_of::<usize>()
        + std::mem::size_of_val(c.zerowidth().unwrap_or_default());
    if let Some(link) = c.hyperlink() {
        bytes +=
            2 * size_of::<String>() + 2 * size_of::<usize>() + link.id().len() + link.uri().len();
    }
    bytes
}

/// Only layout and byte costs are retained. There is no second copy of terminal text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BudgetCell {
    extra: usize,
    flags: Flags,
    occupied: bool,
    origin: usize,
}
impl Default for BudgetCell {
    fn default() -> Self {
        Self {
            extra: 0,
            flags: Flags::empty(),
            occupied: false,
            origin: 0,
        }
    }
}
impl From<&Cell> for BudgetCell {
    fn from(c: &Cell) -> Self {
        Self {
            extra: extra_bytes(c),
            flags: c.flags,
            origin: 0,
            occupied: !matches!(c.c, ' ' | '\t')
                || c.fg != Color::Named(NamedColor::Foreground)
                || c.bg != Color::Named(NamedColor::Background)
                || c.zerowidth().is_some_and(|s| !s.is_empty()),
        }
    }
}
impl GridCell for BudgetCell {
    fn is_empty(&self) -> bool {
        !self.occupied
            && !self.flags.intersects(
                Flags::INVERSE
                    | Flags::ALL_UNDERLINES
                    | Flags::STRIKEOUT
                    | Flags::WRAPLINE
                    | Flags::WIDE_CHAR_SPACER
                    | Flags::LEADING_WIDE_CHAR_SPACER,
            )
    }
    fn flags(&self) -> &Flags {
        &self.flags
    }
    fn flags_mut(&mut self) -> &mut Flags {
        &mut self.flags
    }
    fn reset(&mut self, _: &Self) {
        *self = Self::default();
    }
}
impl ResetDiscriminant<()> for BudgetCell {
    fn discriminant(&self) {}
}
pub(crate) struct PrimaryLayout(Grid<BudgetCell>, bool);
impl PrimaryLayout {
    pub fn capture(source: &Grid<Cell>) -> Self {
        let mut grid = Grid::new(
            source.screen_lines(),
            source.columns(),
            source.history_size(),
        );
        grid.initialize_all();
        // 宿主补丁：影子主网格只用于装饰/预算统计，不再限制为 10_000 行，跟随宿主配置。
        grid.update_history(usize::MAX);
        for y in source.topmost_line().0..=source.bottommost_line().0 {
            for x in 0..source.columns() {
                let point = Point::new(Line(y), Column(x));
                grid[point] = BudgetCell::from(&source[point]);
                if x == 0 {
                    grid[point].origin = std::ptr::from_ref(&source[point]) as usize;
                }
            }
        }
        grid.cursor = Cursor {
            point: source.cursor.point,
            template: BudgetCell::from(&source.cursor.template),
            charsets: source.cursor.charsets,
            input_needs_wrap: source.cursor.input_needs_wrap,
        };
        // Term::swap_alt saves the primary cursor on entering the alternate screen.
        grid.saved_cursor = grid.cursor.clone();
        grid.scroll_display(Scroll::Delta(source.display_offset() as i32));
        Self(grid, true)
    }
    pub fn resize(&mut self, size: super::TerminalSize) {
        self.0.resize(true, size.screen_lines(), size.columns());
        self.1 = true;
    }
    pub fn capture_costs(&mut self, rows: &mut HistoryRows) {
        if !std::mem::take(&mut self.1) {
            return;
        }
        rows.trim(0);
        for y in self.0.topmost_line().0..0 {
            let bytes = (0..self.0.columns())
                .map(|x| {
                    size_of::<Cell>()
                        + size_of::<BudgetCell>()
                        + self.0[Point::new(Line(y), Column(x))].extra
                })
                .sum();
            rows.costs.push_back(bytes);
            rows.total += bytes;
        }
        rows.last = None;
        rows.columns = self.0.columns();
    }
    pub fn trim(&mut self, keep: usize) {
        self.0.update_history(keep);
        // 宿主补丁：裁剪后恢复上限（不截断已有行），与原生可配置上限保持一致。
        self.0.update_history(usize::MAX);
    }
    pub fn origins(&self) -> std::collections::HashMap<usize, Line> {
        let mut origins = std::collections::HashMap::new();
        for y in self.0.topmost_line().0..=self.0.bottommost_line().0 {
            for x in 0..self.0.columns() {
                let origin = self.0[Point::new(Line(y), Column(x))].origin;
                if origin != 0 {
                    origins.insert(origin, Line(y));
                }
            }
        }
        origins
    }
}

/// Costs are in terminal order and include the payload of shared metadata conservatively per cell.
#[derive(Default)]
pub(crate) struct HistoryRows {
    costs: VecDeque<usize>,
    last: Option<usize>,
    columns: usize,
    total: usize,
}
impl HistoryRows {
    fn identity(grid: &Grid<Cell>, y: i32) -> usize {
        std::ptr::from_ref(&grid[Line(y)][Column(0)]) as usize
    }
    pub fn capture(&mut self, grid: &Grid<Cell>, max_new: Option<usize>) {
        let rows = grid.history_size();
        let columns = grid.columns();
        // Without escape commands each input byte can scroll at most one additional row.
        // This bound also prevents identifying a fully recycled ring slot as the previous tail.
        let new = max_new
            .filter(|n| columns == self.columns && *n < self.costs.len())
            .and_then(|n| {
                (0..rows.min(n + 1))
                    .find(|i| Some(Self::identity(grid, -1 - *i as i32)) == self.last)
            })
            .filter(|n| rows - n <= self.costs.len());
        let new = new.unwrap_or(rows);
        self.trim(rows - new);
        for y in -(new as i32)..0 {
            let mut cost = columns * size_of::<Cell>();
            for i in 0..columns {
                let c = &grid[Line(y)][Column(i)];
                cost += extra_bytes(c);
            }
            self.costs.push_back(cost);
            self.total += cost;
        }
        self.columns = columns;
        self.last = (rows > 0).then(|| Self::identity(grid, -1));
    }
    fn trim(&mut self, keep: usize) {
        while self.costs.len() > keep {
            self.total -= self.costs.pop_front().unwrap();
        }
    }
    pub fn len(&self) -> usize {
        self.costs.len()
    }
}
#[derive(Clone)]
pub struct HistoryPool {
    used: Arc<Mutex<usize>>,
    per_session: usize,
    total: usize,
}
impl HistoryPool {
    pub fn new(per_session: usize, total: usize) -> Self {
        Self {
            used: Arc::default(),
            per_session,
            total,
        }
    }
    pub fn shared() -> Self {
        static POOL: OnceLock<HistoryPool> = OnceLock::new();
        POOL.get_or_init(|| Self::new(32 << 20, 128 << 20)).clone()
    }
    pub fn reserved_bytes(&self) -> usize {
        *self.used.lock().unwrap()
    }
}
pub(crate) struct Lease {
    pool: HistoryPool,
    bytes: usize,
}
impl Lease {
    pub fn new(pool: HistoryPool) -> Self {
        Self { pool, bytes: 0 }
    }
    pub fn reserved_bytes(&self) -> usize {
        self.bytes
    }
    pub fn reserve_rows(&mut self, rows: &mut HistoryRows) -> usize {
        let mut used = self.pool.used.lock().unwrap();
        let other = *used - self.bytes;
        let max = self.pool.per_session.min(self.pool.total - other);
        while rows.total > max {
            rows.total -= rows.costs.pop_front().unwrap();
        }
        self.bytes = rows.total;
        *used = other + self.bytes;
        rows.len()
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        *self.pool.used.lock().unwrap() -= self.bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::{
        event::{Event, EventListener},
        term::{Config, Term},
        vte::ansi::Processor,
    };
    struct Ignore;
    impl EventListener for Ignore {
        fn send_event(&self, _: Event) {}
    }
    #[test]
    fn metadata_reflow_matches_the_hidden_primary_grid() {
        let size = super::super::TerminalSize::new(19, 5);
        let mut term = Term::new(Config::default(), &size, Ignore);
        let mut parser: Processor = Processor::new();
        for i in 0..40 {
            parser.advance(
                &mut term,
                format!("{i:03} 中e\u{301} wrapped contents\r\n").as_bytes(),
            );
        }
        let mut metadata = PrimaryLayout::capture(term.grid());
        // Exactly mirror the saved-cursor update performed on alternate-screen entry.
        term.grid_mut().saved_cursor = term.grid().cursor.clone();
        for (cols, rows) in [(8, 3), (43, 9), (11, 4), (19, 5)] {
            let size = super::super::TerminalSize::new(cols, rows);
            term.grid_mut()
                .resize(true, size.screen_lines(), size.columns());
            metadata.resize(size);
            assert_eq!(metadata.0.history_size(), term.grid().history_size());
            assert_eq!(metadata.0.cursor.point, term.grid().cursor.point);
            assert_eq!(
                metadata.0.saved_cursor.point,
                term.grid().saved_cursor.point
            );
            for y in term.grid().topmost_line().0..=term.grid().bottommost_line().0 {
                for x in 0..size.columns() {
                    let p = Point::new(Line(y), Column(x));
                    let mut expected = BudgetCell::from(&term.grid()[p]);
                    expected.origin = metadata.0[p].origin;
                    assert_eq!(metadata.0[p], expected, "cell {p:?}");
                }
            }
        }
    }
}
