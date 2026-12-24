//! Reusable Slint terminal view for JokerShell.
//!
//! - [`TerminalSession`] (alias [`TerminalViewState`]) wraps `slint_term::core::Terminal`
//!   and an optional `slint_term::TerminalBinding`.
//! - [`ui/terminal_view.slint`](../ui/terminal_view.slint) exports the `TerminalView`
//!   component (`rows`, `cell-width`, `cell-height`, history, IME preedit, cursor,
//!   search-highlight spans) that downstream desktop windows can import with the include
//!   directory advertised by `DEP_JSH_TERMINAL_VIEW_UI`.

include!(concat!(env!("OUT_DIR"), "/terminal_demo.rs"));

mod history;
#[cfg(feature = "pty")]
pub mod pty;
mod session;
mod theme;
mod themes_data;

pub use history::{
    DEFAULT_HISTORY_LINES, HistoryStatus, MAX_HISTORY_LINES, MIN_HISTORY_LINES, SearchMatch,
    SearchOptions, SearchResults, UPSTREAM_HISTORY_CAP, ViewHighlight,
};
pub use session::{
    CursorStyle, DEFAULT_FONT_SIZE, DEFAULT_HISTORY_LIMIT, DEFAULT_LINE_HEIGHT, FitOutcome,
    HostEvent, InputEvent, MAX_FONT_SIZE, MAX_LINE_HEIGHT, MIN_FONT_SIZE, MIN_LINE_HEIGHT,
    MemoryClipboard, TerminalSession, TerminalViewState, ViewSnapshot, install_window_input,
    needs_multiline_paste_confirm, paste_line_count,
};
pub use slint_term::core::{
    Button, Cursor, CursorKind, Ink, Key, Modifiers, MouseAction, Terminal, TerminalSize,
};
pub use slint_term::{Action, ClipboardProvider, Shortcut, TerminalBinding};
pub use slint_term::{HostInputEvent, InputDisposition, install_window_input_with_host};
pub use theme::TerminalTheme;

/// Re-export of the slint-term palette type for `TerminalTheme::to_slint_theme`.
pub use slint_term::Theme as SlintTermTheme;

#[cfg(test)]
mod tests;
