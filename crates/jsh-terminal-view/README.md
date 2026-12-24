# jsh-terminal-view

独立可复用的 Slint 1.19.1 + `slint-term = "=0.1.0-alpha.3"` 终端视图 crate，供 JokerShell
原生桌面接入本地 / SSH 终端。本 crate 使用自己的 `[workspace]`，不会修改仓库根
`Cargo.toml` / `Cargo.lock` 或主工作区成员。

## 文件结构

```
crates/jsh-terminal-view/
  Cargo.toml              # 独立 workspace；slint 1.19.1 / slint-term alpha.3 / 可选 jsh-pty / serde
  Cargo.lock              # 本 crate 自己的锁文件（从 probe 锁文件起步）
  build.rs                # 导出 cargo:ui=...；编译 demo UI 并包含 slint-term 的 ui include path
  README.md
  ui/terminal_view.slint  # 公开组件 TerminalView + SearchHighlight（桌面 import 这个文件）
  ui/terminal_demo.slint  # 示例窗口 TerminalDemoWindow（imports terminal_view.slint）
  src/lib.rs              # include! 生成的 Slint 组件 + 公开导出
  src/session.rs          # TerminalSession / TerminalViewState、事件、输入、剪贴板、fit/主题/搜索呈现
  src/history.rs          # 历史池上限、>10000 宿主归档分段/预测、搜索匹配行辅助
  src/theme.rs            # TerminalTheme、Joker Dark、28 套产品主题、slint_term::Theme 映射
  src/themes_data.rs      # 由 ui/src/lib/termThemes.ts 生成的主题表
  src/pty.rs              # `pty` feature 的 jsh-pty HostEvent 适配
  src/tests.rs            # 18 个单元测试
  examples/demo.rs        # 简单 Slint Window 示例（中文/日志/搜索/状态/截图）
```

## 公开 Rust API（`jsh_terminal_view`）

- `TerminalSession`（别名 `TerminalViewState`）
  - `new(cols, rows, history_limit)` 无绑定；`new_with_binding` / `with_view` 同时创建绑定。
  - `attach()` / `detach()` / `is_view_attached()` / `active_binding()` / `binding()` / `refresh()`。
    同一核心只保留一个当前绑定：`attach()` 会释放旧绑定的行图并使旧 binding epoch 失效
    （旧 `refresh()` 返回 0、失去焦点、无法注入事件）；`detach()` 释放行图/渲染缓存并保留核心
    屏幕、历史、解析器状态，重新 `attach()` + `refresh()` 恢复。
  - `feed(&[u8])` / `feed_str(&str)`：直接喂给 `slint_term::core::Terminal::feed`（上游按字节流
    增量解析，已用逐字节拆分测试中文/UTF-8/转义序列）；历史上限 > 10000 时自动走归档分段。
  - `take_events() -> Vec<HostEvent>`：`HostEvent::Write`（DSR/DA/OSC 应答、键盘、粘贴、鼠标上报）、
    `Resize { cols, rows }`、`Shortcut`、`Zoom`、`ContextMenu`、`Title`、`Bell`、`ClipboardWrite`、
    `Osc`、`Directory`、`Command`、`HistoryTruncated`、`Error`。`HostEvent::as_write()` 取传输字节。
    同一次 drain 中 `TerminalEvent::Write` 与相同内容的 `Action::Write` 会去重（保留合法重复按键）。
  - `handle_key(Key, Modifiers) -> Vec<InputEvent>`：经绑定编码并返回 `InputEvent::Write` 等；
    `handle_action(slint_term::Action) -> Option<InputEvent>` 转换单个 Action。
    `InputEvent`: `Write(Vec<u8>)` / `Resize` / `Shortcut` / `Zoom(f32)` / `ContextMenu` / `Error`。
  - 历史：`history_limit()`、`set_history_limit(usize) -> usize`（钳制 100..=100000）、
    `history_lines()`（归档 + 上游，按 limit 封顶）、`upstream_history_lines()`、`archived_lines()`、
    `history_status() -> HistoryStatus`。常量：`DEFAULT_HISTORY_LINES = 5000`、
    `UPSTREAM_HISTORY_CAP = 10000`、`MIN_HISTORY_LINES = 100`、`MAX_HISTORY_LINES = 100000`。
  - 文本/搜索：`visible_text()`、`visible_lines()`、`size()`；
    `search(query, SearchOptions) -> SearchResults`、`next_match() -> Option<SearchMatch>`、
    `prev_match()`、`search_match_count()`、`active_match_index()`、`active_match()`、
    `search_highlights() -> Vec<ViewHighlight>`、`clear_search()`。
    `SearchOptions`: `case_sensitive`、`whole_word`、`include_screen`、`include_archive`、
    `max_results`。`SearchMatch`: `line`（`[归档][上游历史][屏幕行]` 全缓冲区 0 基行号）、
    `col`、`width`（cell 列/宽度）、`byte_start`/`byte_len`、`in_archive`、`in_scrollback`。
  - 主题：`theme()`、`set_theme(TerminalTheme)`、`set_theme_by_id(&str)`。
    `TerminalTheme::joker_dark()`、`from_id`、`get_or_default`、`resolve("auto", ui_light)`、
    `all()`、`ids()`、`parse_hex`、`resolved_selection()`（移植产品选区混合/透明度）、
    `to_slint_theme() -> slint_term::Theme`。完整 28 套产品主题来自 `ui/src/lib/termThemes.ts`。
  - 字体/缩放/DPI：`fit(width, height, scale) -> FitOutcome`（首次/DPI 变化重建行图；尺寸变化
    通过事件返回 `Resize`；同布局重复 fit 不重复发 Resize）、`set_scale_factor(scale)`、
    `font_size()`、`set_font_size(8..=28)`、`set_font_family(&str)`（空 = 内置 JetBrains Mono +
    系统 CJK fallback）、`zoom_in()`、`zoom_out()`、`reset_zoom()`。Ctrl+± / Ctrl+滚轮
    经绑定快捷键自动缩放并产生 `Zoom`/`Resize` 事件。
  - 焦点/IME：`focus(bool)`/`set_focused`、`window_focus(bool)`、`is_focused()`、
    `update_preedit(&str)`、`commit_ime(&str)`、`preedit()`、`position_ime(&slint::Window, origin)`。
  - 鼠标/剪贴板：`pointer(x, y, MouseAction, Button, Modifiers)`、`motion`、`wheel`、`scroll_to`、
    `on_pointer(&PointerEvent)`、`on_wheel(..., &KeyboardModifiers)`；`set_clipboard(provider)`
    （`slint_term::ClipboardProvider`，内置 `MemoryClipboard` 测试替身）、`selected_text()`、
    `select_all()`、`clear_selection()`、`copy_selection() -> Option<String>`（写绑定剪贴板并返回
    文本）、`encode_paste(&str)`、`paste_text(&str) -> Vec<InputEvent>`（多行粘贴确认后可调用）、
    `paste_from_clipboard()`；辅助 `paste_line_count`、`needs_multiline_paste_confirm`。
  - 其他：`clear()`（屏幕 + 上游历史 + 宿主归档 + 搜索一起清）、`terminal() -> Arc<Mutex<Terminal>>`、
    `snapshot() -> ViewSnapshot`（宿主自定义 Slint Window 用）、`present_demo(&TerminalDemoWindow)`
    （示例窗口用）。
- 自由函数 `install_window_input(window, Rc<RefCell<TerminalSession>>)`：安装 slint-term 的
  winit 键盘/IME/焦点桥；另导出 `install_window_input_with_host`、`HostInputEvent`、
  `InputDisposition`。
- `#[cfg(feature = "pty")] jsh_terminal_view::pty::{apply_host_event, apply_host_events}`：
  把 `HostEvent::Write/Resize` 写入 `jsh_pty::PtySession`。
- `serde` feature 为 `TerminalTheme`、`HistoryStatus`、`SearchOptions`、`SearchMatch`、
  `SearchResults` 派生 Serialize/Deserialize。

## Slint 组件与桌面集成

`ui/terminal_view.slint` 导出 `TerminalView`（封装上游同名组件，保留产品命名）：

| 属性/回调 | 说明 |
|---|---|
| `rows: [image]` | 行图模型（上游 `bands`） |
| `cell-width` / `cell-height` | 逻辑单元尺寸（`cell-height` 映射上游 `line-height`） |
| `history-lines` / `history-offset` | 上游可渲染回滚行数 / 当前偏移（滚动条） |
| `preedit` | IME 预编辑文本 |
| `cursor-col` / `cursor-row` | 当前光标单元位置 |
| `text-color` | 主题前景色 |
| `search-highlights: [SearchHighlight]` | `{ row, col, len, active }`，视口行坐标的搜索高亮 |
| `search-highlight-visible` | 高亮开关 |
| `callback pointer/motion/wheel/scroll-to/focus-changed` | 转发给 session 的 `on_pointer` / `motion` / `on_wheel` / `scroll_to` / `focus` |

`build.rs` 打印 `cargo:ui=<crate>/ui`，由于 `links = "jsh_terminal_view"`，直接依赖本 crate 的
桌面 build script 可读取 `DEP_JSH_TERMINAL_VIEW_UI`。桌面同时直接依赖 `slint-term`（通常已需要
`install_window_input`）即可读取 `DEP_SLINT_TERM_UI_UI`，两者都加入 Slint include paths：

```rust
// desktop/build.rs
fn main() {
    let ours = std::env::var_os("DEP_JSH_TERMINAL_VIEW_UI").expect("DEP_JSH_TERMINAL_VIEW_UI");
    let upstream = std::env::var_os("DEP_SLINT_TERM_UI_UI").expect("DEP_SLINT_TERM_UI_UI");
    let cfg = slint_build::CompilerConfiguration::new().with_include_paths(vec![
        std::path::PathBuf::from(ours),
        std::path::PathBuf::from(upstream),
    ]);
    slint_build::compile_with_config("ui/main.slint", cfg).unwrap();
}
```

```slint
// desktop/ui/main.slint
import { TerminalView, SearchHighlight } from "terminal_view.slint";
export component MainWindow inherits Window {
    in property <[image]> rows;
    // ... cell-width, cell-height, history-lines/offset, preedit, cursor-col/row,
    // search-highlights ...
    TerminalView {
        rows: root.rows;
        // ...
        pointer(x, y, e) => { root.term-pointer(x, y, e); }
        motion(x, y) => { root.term-motion(x, y); }
        wheel(x, y, dx, m) => { root.term-wheel(x, y, dx, m); }
        scroll-to(f) => { root.term-scroll-to(f); }
        focus-changed(f) => { root.term-focus-changed(f); }
    }
}
```

Rust 侧接入模式（完整可运行版本见 `examples/demo.rs` 与 `ui/terminal_demo.slint`）：

```rust
let session = Rc::new(RefCell::new(TerminalSession::new_with_binding(80, 24, 5000)));
install_window_input(ui.window(), session.clone());
// callbacks: s.borrow_mut().on_pointer(x, y, &e) / motion / on_wheel / scroll_to / focus
// present: let snap = s.snapshot(); 把 snap.rows / cell_width / cell_height / history_lines /
//          history_offset / preedit / cursor_* / highlights / text_color 写入自己的窗口属性；
//          s.position_ime(ui.window(), (term_x, term_y)); 每次布局/DPI 变化调用 s.fit(w, h, scale)。
// events: for event in s.take_events() { match event { HostEvent::Write(b) => transport.write(&b),
//          HostEvent::Resize { cols, rows } => transport.resize(cols, rows), ... } }
```

桌面也可以直接复制 `ui/terminal_demo.slint` / `examples/demo.rs` 的窗口布局与回调接线作为起点。
本 crate 已用临时消费方 crate 实测：设置两个 `DEP_*` include path 后，
`import { TerminalView, SearchHighlight } from "terminal_view.slint";` 可正常编译。

## 上游限制与处理

`slint-term-core 0.1.0-alpha.3` 的 `Terminal::new` 与历史预算协调都硬编码
`scrolling_history: 10_000`，且没有公开的 setter；`HistoryPool` 只能按字节预算裁剪。处理方案：

1. **limit ≤ 10000**（默认 5000）：通过 `Terminal::set_history_pool(HistoryPool::new(budget, budget))`
   按字节预算裁剪上游历史。行成本为 `cols * size_of::<alacritty_terminal::...::Cell>()`（0.26 为
   24 字节；带额外元数据的行略多），budget = `limit * cols * 24`，实测普通行精确到
   `limit` 行（测试 `history_limit_pool_truncation_and_clamping`：1500 行写入后历史 = 1000）。
   拉伸/扩列前先放宽 pool 避免 reflow 误裁，fit 后再按新列数收紧。
2. **limit > 10000（最多 100000）**：宿主维护额外历史镜像（`archive: VecDeque<String>`）。
   `feed` 按持久化分段器切成「行内文本段（显示宽度 ≤ cols-1）+ 独立换行段 + 复杂转义段」：
   - 普通文本/SGR 段：由光标位置/宽度模拟预测滚动行数，发生淘汰前读取上游最旧历史行并追加到
     归档（只读时临时滚到顶再恢复偏移；不改变终端内容）。
   - 含非 SGR 转义（光标移动/OSC 等）的段：在接近/处于 10000 上限时读取顶部 8 行快照前后对比，
     检测移位数并归档旧行；无法确定时设置 `HistoryStatus::archive_gap = true` 并累计
     `lost_segments`，不会静默截断。
   - 归档容量 = `limit - 10000`（100000 时最多 90000 行）；超出按配置上限丢弃最旧行
     （`set_history_limit` 收紧时同样裁剪；降到 ≤10000 时清空归档并裁剪上游）。
   - 实测：20 列 4 行喂 12000 行普通/带色日志，上游 10000 行、归档约 1996 行、
     `history_lines = 10000 + archive`、`archive_gap = false`；`search("L00000")` 命中归档且
     `in_archive = true`。
   - **未完成/边界**：上游 `TerminalBinding`/Slint 组件只能渲染与滚动其自身 10000 行，宿主归档
     行目前参与 `history_lines()`、`history_status()`、搜索/上下跳转定位（返回 `in_archive=true`，
     无法滚动显示）但**不能**被上游渲染出来；要渲染第 10001+ 行需要换用可配置历史上限的
     上游核心或自建渲染/回滚层。复杂 TUI 转义（滚动区域、DECSTBM 等）在超 10000 归档时依赖
     8 行快照回退，可能标记 gap；普通日志/彩色日志/SGR 输出为无损路径。
3. **搜索**：对 `[归档][上游历史][屏幕行]` 的物理行（trim 尾部空格）做子串匹配；大小写不敏感
   （小写化；极端 Unicode 大小写改变字节长度时列号按原行钳制）、整词、可选包含屏幕/归档、
   `max_results` 与 `truncated`；`next_match`/`prev_match` 循环跳转并把上游命中行滚到视口顶部，
   归档命中仅返回不滚动；`search_highlights()` 生成当前视口高亮（归档命中不产生高亮）。
   搜索会临时滚动上游以读取历史后恢复偏移，并使上游全屏重绘一次；feed/resize/clear/改 limit
   会使搜索结果失效。不支持正则、跨换行/软换行的多行匹配（按物理行搜索）。
4. 历史限制 UI 声明 100–100000 行已覆盖；默认 5000 由 `set_history_pool` 实际裁剪落实。

## 测试与示例验证

```powershell
cargo test --offline --manifest-path crates/jsh-terminal-view/Cargo.toml `
  --target-dir C:/Users/user/AppData/Local/Temp/opencode/jsh-terminal-view-target
cargo build --offline --release --manifest-path crates/jsh-terminal-view/Cargo.toml `
  --example demo --target-dir C:/Users/user/AppData/Local/Temp/opencode/jsh-terminal-view-target
```

18 个测试覆盖：UTF-8 逐字节拆分与中文双宽/组合字符、RGB/ANSI 颜色与渲染像素、DSR 应答与
Write 去重、备用屏幕恢复、搜索上下跳/循环/高亮/选项、历史池截断与钳制、>10000 宿主归档与
搜索、fit/resize/DPI 行图重建/字体缩放、焦点/IME 预编辑/提交/失焦清空、唯一绑定/旧绑定失效/
detach 释放行图/attach 恢复、鼠标选择/剪贴板复制粘贴/括号粘贴/中文渲染非背景像素、主题映射、
demo 属性快照。

示例 `examples/demo.rs` 默认使用 `skia-software`（可用 `JSH_TERMINAL_RENDERER=software` 切换），
展示中文、彩色日志、Joker Dark 主题、搜索框与高亮、滚动回滚与状态栏。支持无头截图验证：

```powershell
$env:SLINT_SCALE_FACTOR='1'
<target>/release/examples/demo.exe --screenshot demo.png --quit-after 1200
```

实测 1206×720 截图成功生成，中文/日志/搜索框/状态栏正常，搜索高亮（活动匹配亮黄、其他匹配
淡黄）与中文双宽渲染通过像素检查。
