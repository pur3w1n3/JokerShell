// ── 独立顶层窗口（跨窗口会话转移）─────────────────────────────────────────

/// 一个独立顶层窗口：真实的第二个 Slint 窗口，拥有自己的控制器状态，
/// 但与应用主进程共享同一个 [`Backend`] 与业务服务。
struct DetachedWindowEntry {
    id: i32,
    ui: AppWindow,
    weak: slint::Weak<AppWindow>,
    inner: Rc<RefCell<Inner>>,
    events: VecDeque<UiEvent>,
    closing: bool,
}

thread_local! {
    /// 主窗口句柄与控制器（在 `main` 中 `wire_ui` 之后登记一次）。
    static MAIN_WINDOW: RefCell<Option<(slint::Weak<AppWindow>, Rc<RefCell<Inner>>)>> =
        const { RefCell::new(None) };
    static DETACHED_WINDOWS: RefCell<Vec<DetachedWindowEntry>> = const { RefCell::new(Vec::new()) };
    static NEXT_DETACHED_WINDOW_ID: Cell<i32> = const { Cell::new(1) };
    /// `--selftest` 无界面运行时不调用 `show()`，也不展示真实系统窗口。
    static HEADLESS_TEST: Cell<bool> = const { Cell::new(false) };
    /// 自测默认关闭真实系统剪贴板自动轮询（单独用注入快照验证逻辑）。
    static CLIPBOARD_POLL_DISABLED: Cell<bool> = const { Cell::new(false) };
    /// 自测默认关闭真实 OLE 拖拽（会阻塞等待用户放下）。
    static OLE_DRAG_DISABLED: Cell<bool> = const { Cell::new(false) };
    /// 跨窗口设置广播（任一窗口保存后更新；各窗口在泵中按版本号采用）。
    static SETTINGS_BROADCAST: RefCell<Option<SettingsBroadcast>> = const { RefCell::new(None) };
}

fn publish_settings_broadcast(st: &mut Inner) {
    let rev = SETTINGS_BROADCAST.with(|b| b.borrow().as_ref().map(|x| x.rev).unwrap_or(0) + 1);
    let snapshot = SettingsBroadcast {
        rev,
        settings: st.settings_saved.clone(),
        ai: st.ai_saved.clone(),
        extra: st.extra_saved.clone(),
    };
    SETTINGS_BROADCAST.with(|b| *b.borrow_mut() = Some(snapshot));
    st.settings_sync_rev = rev;
}

/// 应用其他窗口广播的已保存设置；打开中的设置草稿若有未保存修改则保留不被覆盖。
fn apply_settings_broadcast(ui: &AppWindow, st: &mut Inner) -> bool {
    let Some(b) = SETTINGS_BROADCAST.with(|b| b.borrow().clone()) else {
        return false;
    };
    if st.settings_sync_rev >= b.rev {
        return false;
    }
    st.settings_sync_rev = b.rev;
    if st.settings_saved == b.settings
        && st.ai_saved == b.ai
        && st.extra_saved == b.extra
    {
        return false;
    }
    let drafts_clean = st.settings_draft == st.settings_saved
        && st.ai_draft == st.ai_saved
        && st.extra_draft == st.extra_saved;
    st.settings_saved = b.settings;
    st.ai_saved = b.ai;
    st.extra_saved = b.extra;
    if drafts_clean || !st.settings_open {
        st.settings_draft = st.settings_saved.clone();
        st.ai_draft = st.ai_saved.clone();
        st.extra_draft = st.extra_saved.clone();
        st.scrollback_text = st.settings_saved.term_scrollback.to_string();
    }
    let active = st.active_settings().clone();
    apply_theme(ui, &active);
    terminal::apply_settings(st, &active);
    push_settings(ui, st);
    if st.settings_open {
        push_extra_ui(ui, st);
    }
    push_workspace(ui, st);
    true
}

/// 登记主窗口，供独立窗口把会话合并回来。
pub fn register_main_window(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    MAIN_WINDOW.with(|slot| {
        *slot.borrow_mut() = Some((ui.as_weak(), inner.clone()));
    });
}

/// 仅自测使用：独立窗口路径不弹出真实系统窗口。
pub fn set_headless_for_test(headless: bool) {
    HEADLESS_TEST.with(|h| h.set(headless));
}

/// 仅自测使用：关闭真实系统剪贴板轮询。
pub fn set_clipboard_poll_disabled_for_test(disabled: bool) {
    CLIPBOARD_POLL_DISABLED.with(|c| c.set(disabled));
}

/// 仅自测使用：关闭真实 OLE 拖拽（改用文件剪贴板回退）。
pub fn set_ole_drag_disabled_for_test(disabled: bool) {
    OLE_DRAG_DISABLED.with(|c| c.set(disabled));
}

fn next_detached_window_id() -> i32 {
    NEXT_DETACHED_WINDOW_ID.with(|c| {
        let id = c.get();
        c.set(id + 1);
        id
    })
}

fn with_main_window<R>(f: impl FnOnce(&AppWindow, &Rc<RefCell<Inner>>) -> R) -> Option<R> {
    let (weak, inner) = MAIN_WINDOW.with(|slot| slot.borrow().clone())?;
    let ui = weak.upgrade()?;
    Some(f(&ui, &inner))
}

/// 自测/诊断：当前打开的独立窗口数量。
pub fn detached_window_count() -> usize {
    DETACHED_WINDOWS.with(|reg| reg.borrow().iter().filter(|e| !e.closing).count())
}

/// 仅自测使用：按序号取得独立窗口的强句柄与控制器快照。
pub fn detached_test_handles(index: usize) -> Option<(AppWindow, Rc<RefCell<Inner>>)> {
    let weak = DETACHED_WINDOWS.with(|reg| {
        reg.borrow()
            .iter()
            .filter(|e| !e.closing)
            .nth(index)
            .map(|e| (e.weak.clone(), e.inner.clone()))
    })?;
    let ui = weak.0.upgrade()?;
    Some((ui, weak.1))
}

// ── command palette ───────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct CommandDef {
    id: &'static str,
    title: &'static str,
    subtitle: &'static str,
    icon: &'static str,
    shortcut: &'static str,
    category: &'static str,
    keywords: &'static str,
}

const COMMANDS: &[CommandDef] = &[
    CommandDef {
        id: "new-connection",
        title: "新建连接",
        subtitle: "打开连接编辑器，新建 SSH/RDP/VNC 等连接",
        icon: "plus",
        shortcut: "",
        category: "连接",
        keywords: "new connection profile create editor 新建 连接",
    },
    CommandDef {
        id: "connect-local",
        title: "新建本地终端",
        subtitle: "新建本地终端标签并连接到本机 shell",
        icon: "terminal",
        shortcut: "Ctrl+T（终端外）",
        category: "会话",
        keywords: "local shell terminal new tab 本地 终端 标签 连接",
    },
    CommandDef {
        id: "back-home",
        title: "返回连接管理",
        subtitle: "离开工作区，回到连接列表首页",
        icon: "arrow-up",
        shortcut: "",
        category: "导航",
        keywords: "home back connections 返回 首页 连接管理",
    },
    CommandDef {
        id: "open-settings",
        title: "打开设置",
        subtitle: "外观、终端、图形、AI、MCP、安全与数据、关于",
        icon: "settings",
        shortcut: "Ctrl+,",
        category: "设置",
        keywords: "settings preferences config 设置 偏好",
    },
    CommandDef {
        id: "toggle-files",
        title: "切换文件面板",
        subtitle: "显示或隐藏工作区左侧文件面板",
        icon: "folder",
        shortcut: "Ctrl+B",
        category: "工作区",
        keywords: "files panel sidebar toggle 文件 面板 切换",
    },
    CommandDef {
        id: "terminal-search",
        title: "终端搜索",
        subtitle: "在当前焦点终端窗格中打开搜索条",
        icon: "search",
        shortcut: "Ctrl+F",
        category: "终端",
        keywords: "find search terminal 搜索 查找 终端",
    },
    CommandDef {
        id: "split-horizontal",
        title: "水平分屏（左右）",
        subtitle: "将当前终端标签切换为左右两窗格分屏",
        icon: "columns",
        shortcut: "",
        category: "分屏",
        keywords: "split horizontal columns pane 分屏 左右 水平",
    },
    CommandDef {
        id: "split-vertical",
        title: "垂直分屏（上下）",
        subtitle: "将当前终端标签切换为上下两窗格分屏",
        icon: "rows",
        shortcut: "",
        category: "分屏",
        keywords: "split vertical rows pane 分屏 上下 垂直",
    },
    CommandDef {
        id: "close-split",
        title: "关闭分屏窗格",
        subtitle: "关闭当前的分屏第二窗格，恢复单窗格",
        icon: "close",
        shortcut: "",
        category: "分屏",
        keywords: "close split pane collapse 关闭 分屏 窗格",
    },
    CommandDef {
        id: "detach-pane",
        title: "分离当前窗格到新窗口",
        subtitle: "把当前焦点终端窗格移到独立的原生窗口继续使用",
        icon: "expand",
        shortcut: "",
        category: "窗口",
        keywords: "detach window new pane 分离 独立窗口 新窗口 窗格",
    },
    CommandDef {
        id: "merge-window",
        title: "合并回主窗口",
        subtitle: "把独立窗口中的会话合并回主窗口标签",
        icon: "expand",
        shortcut: "",
        category: "窗口",
        keywords: "merge attach main window 合并 主窗口 独立窗口",
    },
    CommandDef {
        id: "save-workspace",
        title: "保存当前工作区",
        subtitle: "保存当前标签布局，方便以后加载",
        icon: "clock",
        shortcut: "",
        category: "工作区",
        keywords: "save workspace layout 保存 工作区",
    },
    CommandDef {
        id: "load-workspace",
        title: "加载工作区",
        subtitle: "按名称加载已保存的工作区布局",
        icon: "folder",
        shortcut: "",
        category: "工作区",
        keywords: "load workspace restore 加载 工作区",
    },
    CommandDef {
        id: "import-legacy-prefs",
        title: "导入旧版偏好文件",
        subtitle: "选择旧 WebView 偏好 JSON 并合并到 native-preferences.json",
        icon: "upload",
        shortcut: "",
        category: "偏好",
        keywords: "import legacy prefs preferences json 导入 旧版 偏好",
    },
    CommandDef {
        id: "open-local-folder",
        title: "选择本地文件夹并在文件面板打开",
        subtitle: "调用原生文件夹选择框，切换当前本地会话的文件面板目录",
        icon: "folder-search",
        shortcut: "",
        category: "文件",
        keywords: "folder open pick directory local files 文件夹 目录 本地 文件",
    },
    CommandDef {
        id: "open-data-dir",
        title: "打开数据目录",
        subtitle: "在系统文件管理器中打开应用数据目录",
        icon: "folder",
        shortcut: "",
        category: "系统",
        keywords: "open data dir explorer 数据目录 打开",
    },
    CommandDef {
        id: "open-log-dir",
        title: "打开日志目录",
        subtitle: "在系统文件管理器中打开 logs 审计日志目录",
        icon: "file",
        shortcut: "",
        category: "系统",
        keywords: "open log dir audit 日志目录 打开",
    },
    CommandDef {
        id: "toggle-theme",
        title: "切换浅色/深色主题",
        subtitle: "在现有预设之间切换明暗主题并保存",
        icon: "palette",
        shortcut: "",
        category: "外观",
        keywords: "theme dark light toggle palette 主题 浅色 深色 切换",
    },
    CommandDef {
        id: "quit",
        title: "退出应用",
        subtitle: "按当前关闭策略退出 JokerShell",
        icon: "power",
        shortcut: "Ctrl+Shift+Q",
        category: "应用",
        keywords: "quit exit close app 退出 关闭 应用",
    },
    // ── 与现版命令面板对齐的动态/导航命令（静态投影） ─────────────────────
    CommandDef {
        id: "close-tab",
        title: "关闭当前标签",
        subtitle: "关闭当前工作区标签及其全部窗格会话（8 秒内可撤销）",
        icon: "close",
        shortcut: "Ctrl+W（终端外）",
        category: "会话",
        keywords: "close tab workspace 关闭 标签",
    },
    CommandDef {
        id: "reconnect-session",
        title: "重新连接当前会话",
        subtitle: "重新发起当前标签所用连接的会话连接",
        icon: "refresh",
        shortcut: "",
        category: "会话",
        keywords: "reconnect retry session 重连 重新连接 当前会话",
    },
    CommandDef {
        id: "close-others",
        title: "关闭其它标签",
        subtitle: "保留当前标签，关闭其余工作区标签",
        icon: "close",
        shortcut: "",
        category: "会话",
        keywords: "close others tabs 关闭 其它 标签",
    },
    CommandDef {
        id: "undo-close",
        title: "撤销关闭标签",
        subtitle: "在 8 秒撤销窗口内恢复最近关闭的标签",
        icon: "restore",
        shortcut: "Ctrl+Shift+T",
        category: "会话",
        keywords: "undo close reopen tab 撤销 关闭 标签 恢复",
    },
    CommandDef {
        id: "switch-next",
        title: "切换到下一个会话",
        subtitle: "循环切换到下一个工作区标签",
        icon: "chevron-right",
        shortcut: "Ctrl+Tab",
        category: "切换会话",
        keywords: "next session tab switch 下一个 会话 标签",
    },
    CommandDef {
        id: "switch-prev",
        title: "切换到上一个会话",
        subtitle: "循环切换到上一个工作区标签",
        icon: "chevron-down",
        shortcut: "Ctrl+Shift+Tab",
        category: "切换会话",
        keywords: "prev previous session tab switch 上一个 会话 标签",
    },
    CommandDef {
        id: "go-workspace",
        title: "返回工作区",
        subtitle: "回到当前活动标签的终端工作区",
        icon: "terminal",
        shortcut: "",
        category: "导航",
        keywords: "workspace back terminal 返回 工作区",
    },
    CommandDef {
        id: "open-ai-settings",
        title: "打开 AI 助手设置",
        subtitle: "配置内置 AI 供应商、模型、提示词与访问控制",
        icon: "ai",
        shortcut: "",
        category: "导航",
        keywords: "ai settings assistant 打开 设置 AI 助手",
    },
    CommandDef {
        id: "open-vault-settings",
        title: "打开凭证保险库设置",
        subtitle: "初始化/解锁/锁定保险库，修改主口令或加密导出凭证",
        icon: "shield",
        shortcut: "",
        category: "导航",
        keywords: "vault credentials keyring 凭证 保险库 设置",
    },
    CommandDef {
        id: "open-terminal-settings",
        title: "打开终端设置（字体 / 行高 / 配色）",
        subtitle: "调整终端字号、字体、光标、回滚与配色主题",
        icon: "terminal",
        shortcut: "",
        category: "导航",
        keywords: "terminal font theme 终端 设置 字体 配色",
    },
    CommandDef {
        id: "open-appearance-settings",
        title: "打开外观设置（主题 / 界面缩放）",
        subtitle: "选择背景、强调色、界面缩放、字号与密度",
        icon: "palette",
        shortcut: "",
        category: "导航",
        keywords: "appearance theme background accent 外观 主题 缩放 设置",
    },
    CommandDef {
        id: "shortcuts-help",
        title: "快捷键总览",
        subtitle: "按范围查看全部全局/终端内/终端外快捷键",
        icon: "grid",
        shortcut: "Ctrl+Shift+/",
        category: "帮助",
        keywords: "shortcut keyboard help 快捷键 总览 帮助",
    },
    CommandDef {
        id: "panel-monitor",
        title: "打开监控面板",
        subtitle: "显示当前会话的系统监控指标（CPU/内存/磁盘/网络）",
        icon: "monitor",
        shortcut: "",
        category: "面板",
        keywords: "monitor metrics panel 监控 面板 打开",
    },
    CommandDef {
        id: "panel-ai",
        title: "打开 AI 助手",
        subtitle: "在右侧面板打开 AI 助手对话",
        icon: "ai",
        shortcut: "",
        category: "面板",
        keywords: "ai assistant panel 面板 打开 AI 助手",
    },
    CommandDef {
        id: "panel-forward",
        title: "打开端口转发面板",
        subtitle: "管理当前 SSH 会话的本地/远程/动态端口转发",
        icon: "forward",
        shortcut: "",
        category: "面板",
        keywords: "forward port panel 端口转发 面板 打开",
    },
    CommandDef {
        id: "panel-close",
        title: "收起右侧面板",
        subtitle: "关闭当前会话的右侧面板",
        icon: "close",
        shortcut: "",
        category: "面板",
        keywords: "close panel right 收起 右侧面板 关闭",
    },
    CommandDef {
        id: "pane-reset",
        title: "重置为单窗格",
        subtitle: "关闭当前标签中除活动窗格之外的其它分屏窗格",
        icon: "square",
        shortcut: "",
        category: "分屏",
        keywords: "reset panes single 重置 单窗格 分屏",
    },
];

fn command_matches(c: &CommandDef, token: &str) -> bool {
    let hay = format!(
        "{} {} {} {} {} {}",
        c.id, c.title, c.subtitle, c.category, c.shortcut, c.keywords
    )
    .to_lowercase();
    hay.contains(token)
}

#[derive(Clone, Copy)]
enum CommandRef {
    Static(usize),
    SwitchSession(i32),
}

#[derive(Clone)]
struct SessionCommandInfo {
    tab_id: i32,
    name: String,
    protocol: String,
    shortcut: String,
    position: usize,
}

fn session_command_infos(sessions: &[Session]) -> Vec<SessionCommandInfo> {
    sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        .enumerate()
        .map(|(i, s)| SessionCommandInfo {
            tab_id: s.id,
            name: s.name.clone(),
            protocol: s.protocol.as_str().to_string(),
            shortcut: if i < 9 {
                format!("Ctrl+{}", i + 1)
            } else {
                String::new()
            },
            position: i,
        })
        .collect()
}

fn filter_commands(query: &str, sessions: &[Session]) -> Vec<CommandRef> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut out: Vec<CommandRef> = COMMANDS
        .iter()
        .enumerate()
        .filter(|(_, c)| tokens.iter().all(|t| command_matches(c, t)))
        .map(|(i, _)| CommandRef::Static(i))
        .collect();
    // 逐会话动态命令：切换到会话：<name>，与旧版 App.tsx 一致。
    let dynamic: Vec<CommandRef> = session_command_infos(sessions)
        .into_iter()
        .filter(|sc| {
            let hay = format!(
                "切换到会话：{} {} 切换会话 switch session {}",
                sc.name, sc.protocol, sc.shortcut
            )
            .to_lowercase();
            tokens.iter().all(|t| hay.contains(t))
        })
        .map(|sc| CommandRef::SwitchSession(sc.tab_id))
        .collect();
    if !dynamic.is_empty() {
        // 插入到静态「切换会话」分组之后；若没有则插到「会话」分组之后。
        let mut insert_at = out.len();
        let mut last_switch: Option<usize> = None;
        let mut last_session: Option<usize> = None;
        for (i, r) in out.iter().enumerate() {
            if let CommandRef::Static(ci) = *r {
                match COMMANDS[ci].category {
                    "切换会话" => last_switch = Some(i + 1),
                    "会话" => last_session = Some(i + 1),
                    _ => {}
                }
            }
        }
        if let Some(i) = last_switch {
            insert_at = i;
        } else if let Some(i) = last_session {
            insert_at = i;
        }
        out.splice(insert_at..insert_at, dynamic);
    }
    out
}

fn command_ref_category(r: CommandRef) -> &'static str {
    match r {
        CommandRef::Static(ci) => COMMANDS.get(ci).map(|c| c.category).unwrap_or(""),
        CommandRef::SwitchSession(_) => "切换会话",
    }
}

fn build_command_items(st: &Inner) -> Vec<CommandItem> {
    let infos = session_command_infos(&st.sessions);
    let mut prev_category: Option<&'static str> = None;
    let mut out = Vec::with_capacity(st.command_filtered.len());
    for (index, &cref) in st.command_filtered.iter().enumerate() {
        let category = command_ref_category(cref);
        let show_group = prev_category != Some(category);
        prev_category = Some(category);
        match cref {
            CommandRef::Static(ci) => {
                let Some(c) = COMMANDS.get(ci) else {
                    continue;
                };
                out.push(CommandItem {
                    index: index as i32,
                    id: c.id.into(),
                    title: c.title.into(),
                    subtitle: c.subtitle.into(),
                    icon: c.icon.into(),
                    shortcut: c.shortcut.into(),
                    category: c.category.into(),
                    show_group,
                });
            }
            CommandRef::SwitchSession(tab_id) => {
                let Some(sc) = infos.iter().find(|x| x.tab_id == tab_id) else {
                    continue;
                };
                let subtitle = if sc.shortcut.is_empty() {
                    format!("{} · 标签 #{}", sc.protocol, sc.position + 1)
                } else {
                    format!("{} · {}", sc.protocol, sc.shortcut)
                };
                out.push(CommandItem {
                    index: index as i32,
                    id: format!("switch-session:{}", tab_id).into(),
                    title: format!("切换到会话：{}", sc.name).into(),
                    subtitle: subtitle.into(),
                    icon: "terminal".into(),
                    shortcut: sc.shortcut.clone().into(),
                    category: "切换会话".into(),
                    show_group,
                });
            }
        }
    }
    out
}

fn refresh_command_filter(st: &mut Inner) {
    st.command_filtered = filter_commands(&st.command_query, &st.sessions);
    if st.command_filtered.is_empty() {
        st.command_selected = 0;
    } else if st.command_selected >= st.command_filtered.len() {
        st.command_selected = st.command_filtered.len() - 1;
    }
}

/// 计算选中项在列表内容中的位置，并仅在超出可视区域时滚动（滚动入视野）。
fn update_command_scroll(ui: &AppWindow, st: &mut Inner) {
    const VIEW_H: f32 = 348.0;
    let mut y = 6.0f32;
    let mut prev: Option<&'static str> = None;
    let mut selected_top: Option<f32> = None;
    for (idx, &cref) in st.command_filtered.iter().enumerate() {
        let cat = command_ref_category(cref);
        if prev != Some(cat) {
            y += 26.0;
            prev = Some(cat);
        }
        if idx == st.command_selected {
            selected_top = Some(y);
            break;
        }
        y += 48.0;
    }
    if let Some(top) = selected_top {
        let cur = st.command_scroll;
        let mut next = cur;
        if top < cur {
            next = top;
        } else if top + 46.0 > cur + VIEW_H {
            next = top + 46.0 - VIEW_H;
        }
        st.command_scroll = next.max(0.0);
        ui.set_command_scroll_y(st.command_scroll);
    }
}

fn push_command_palette(ui: &AppWindow, st: &mut Inner) {
    ui.set_command_open(st.command_open);
    ui.set_command_query(st.command_query.clone().into());
    ui.set_command_selected(st.command_selected as i32);
    ui.set_command_items(model(build_command_items(st)));
    ui.set_command_focus_request(st.command_focus_seq);
    update_command_scroll(ui, st);
}

pub(crate) fn open_command_palette(ui: &AppWindow, st: &mut Inner) {
    if st.command_open {
        return;
    }
    if st.settings_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
        || st.picker_open
        || st.shortcuts_help_open
        || st.server_mod_open
        || st.update_modal_open
        || st.vault_mode_is_uninitialized()
    {
        return;
    }
    close_ctx_menu(ui, st);
    st.command_open = true;
    st.command_query.clear();
    st.command_selected = 0;
    st.command_scroll = 0.0;
    refresh_command_filter(st);
    st.command_focus_seq = st.command_focus_seq.wrapping_add(1);
    st.right_panel_input_focused = false;
    terminal::clear_focus(st);
    push_command_palette(ui, st);
    terminal::tick(ui, st);
}

pub(crate) fn close_command_palette(ui: &AppWindow, st: &mut Inner, restore_focus: bool) {
    if !st.command_open {
        return;
    }
    st.command_open = false;
    st.command_query.clear();
    st.command_filtered.clear();
    st.command_selected = 0;
    st.command_scroll = 0.0;
    ui.set_command_open(false);
    ui.set_command_query("".into());
    ui.set_command_items(model(Vec::new()));
    ui.set_command_selected(0);
    ui.set_command_scroll_y(0.0);
    if restore_focus {
        restore_focus_if_workspace(st);
    }
    terminal::tick(ui, st);
}

fn command_query_changed(ui: &AppWindow, st: &mut Inner, text: String) {
    if !st.command_open {
        return;
    }
    st.command_query = text;
    st.command_selected = 0;
    st.command_scroll = 0.0;
    refresh_command_filter(st);
    ui.set_command_query(st.command_query.clone().into());
    ui.set_command_selected(0);
    ui.set_command_items(model(build_command_items(st)));
    update_command_scroll(ui, st);
}

pub(crate) fn move_command_selection(ui: &AppWindow, st: &mut Inner, delta: i32) {
    if !st.command_open || st.command_filtered.is_empty() {
        return;
    }
    let len = st.command_filtered.len() as i32;
    let cur = st.command_selected as i32;
    let next = (cur + delta).rem_euclid(len);
    st.command_selected = next as usize;
    ui.set_command_selected(next);
    update_command_scroll(ui, st);
}

/// 鼠标悬停选中（不重建列表，仅移动高亮与必要时滚动）。
pub(crate) fn set_command_selection(ui: &AppWindow, st: &mut Inner, index: i32) {
    if !st.command_open || index < 0 {
        return;
    }
    let idx = index as usize;
    if idx >= st.command_filtered.len() || st.command_selected == idx {
        return;
    }
    st.command_selected = idx;
    ui.set_command_selected(index);
    update_command_scroll(ui, st);
}

// ── Connection picker ("+" button) ─────────────────────────────────────────

fn filter_picker_connections(query: &str, connections: &[crate::model::Connection]) -> Vec<i32> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    connections
        .iter()
        .filter(|c| {
            if tokens.is_empty() {
                return true;
            }
            let fav_tag = if c.fav { "收藏 fav favorite" } else { "" };
            let hay = format!(
                "{} {} {} {} {} {} {} {} {}",
                c.name,
                c.protocol.as_str(),
                c.protocol.label(),
                c.address(),
                c.login(),
                c.auth_label(),
                c.group_name(),
                c.os.as_str(),
                fav_tag
            )
            .to_lowercase();
            tokens.iter().all(|t| hay.contains(t))
        })
        .map(|c| c.id)
        .collect()
}

fn build_picker_items(st: &Inner) -> Vec<PickerRow> {
    let mut out = Vec::with_capacity(st.picker_filtered.len());
    for id in &st.picker_filtered {
        let Some(c) = st.model.find(*id) else {
            continue;
        };
        out.push(PickerRow {
            index: out.len() as i32,
            id: c.id,
            name: c.name.clone().into(),
            protocol: c.protocol.as_str().into(),
            address: c.address().into(),
            login: c.login().into(),
            auth: c.auth_label().into(),
            group: c.group_name().into(),
            os: c.os.as_str().into(),
            fav: c.fav,
        });
    }
    out
}

fn refresh_picker_filter(st: &mut Inner) {
    st.picker_filtered = filter_picker_connections(&st.picker_query, &st.model.connections);
    if st.picker_filtered.is_empty() {
        st.picker_selected = 0;
    } else if st.picker_selected >= st.picker_filtered.len() {
        st.picker_selected = st.picker_filtered.len() - 1;
    }
}

fn update_picker_scroll(ui: &AppWindow, st: &mut Inner) {
    const VIEW_H: f32 = 400.0;
    let top = 6.0 + st.picker_selected as f32 * 59.0;
    let cur = st.picker_scroll;
    let mut next = cur;
    if top < cur {
        next = top;
    } else if top + 56.0 > cur + VIEW_H {
        next = top + 56.0 - VIEW_H;
    }
    st.picker_scroll = next.max(0.0);
    ui.set_picker_scroll_y(st.picker_scroll);
}

fn push_connection_picker(ui: &AppWindow, st: &mut Inner) {
    ui.set_picker_open(st.picker_open);
    ui.set_picker_query(st.picker_query.clone().into());
    ui.set_picker_selected(st.picker_selected as i32);
    ui.set_picker_items(model(build_picker_items(st)));
    ui.set_picker_focus_request(st.picker_focus_seq);
    update_picker_scroll(ui, st);
}

pub(crate) fn open_connection_picker(ui: &AppWindow, st: &mut Inner) {
    if st.picker_open {
        return;
    }
    if st.command_open
        || st.settings_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
        || st.shortcuts_help_open
        || st.vault_mode_is_uninitialized()
    {
        return;
    }
    close_ctx_menu(ui, st);
    st.picker_open = true;
    st.picker_query.clear();
    st.picker_selected = 0;
    st.picker_scroll = 0.0;
    refresh_picker_filter(st);
    st.picker_focus_seq = st.picker_focus_seq.wrapping_add(1);
    st.right_panel_input_focused = false;
    terminal::clear_focus(st);
    push_connection_picker(ui, st);
    terminal::tick(ui, st);
}

pub(crate) fn close_connection_picker(ui: &AppWindow, st: &mut Inner, restore_focus: bool) {
    if !st.picker_open {
        return;
    }
    st.picker_open = false;
    st.picker_query.clear();
    st.picker_filtered.clear();
    st.picker_selected = 0;
    st.picker_scroll = 0.0;
    ui.set_picker_open(false);
    ui.set_picker_query("".into());
    ui.set_picker_items(model(Vec::new()));
    ui.set_picker_selected(0);
    ui.set_picker_scroll_y(0.0);
    if restore_focus {
        restore_focus_if_workspace(st);
    }
    terminal::tick(ui, st);
}

fn connection_picker_query_changed(ui: &AppWindow, st: &mut Inner, text: String) {
    if !st.picker_open {
        return;
    }
    st.picker_query = text;
    st.picker_selected = 0;
    st.picker_scroll = 0.0;
    refresh_picker_filter(st);
    ui.set_picker_query(st.picker_query.clone().into());
    ui.set_picker_selected(0);
    ui.set_picker_items(model(build_picker_items(st)));
    update_picker_scroll(ui, st);
}

pub(crate) fn move_picker_selection(ui: &AppWindow, st: &mut Inner, delta: i32) {
    if !st.picker_open || st.picker_filtered.is_empty() {
        return;
    }
    let len = st.picker_filtered.len() as i32;
    let cur = st.picker_selected as i32;
    let next = (cur + delta).rem_euclid(len);
    st.picker_selected = next as usize;
    ui.set_picker_selected(next);
    update_picker_scroll(ui, st);
}

fn set_picker_selection(ui: &AppWindow, st: &mut Inner, index: i32) {
    if !st.picker_open || index < 0 {
        return;
    }
    let idx = index as usize;
    if idx >= st.picker_filtered.len() || st.picker_selected == idx {
        return;
    }
    st.picker_selected = idx;
    ui.set_picker_selected(index);
    update_picker_scroll(ui, st);
}

pub(crate) fn connect_picker_at(ui: &AppWindow, st: &mut Inner, index: i32) {
    if !st.picker_open || index < 0 {
        return;
    }
    let Some(&profile_id) = st.picker_filtered.get(index as usize) else {
        return;
    };
    close_connection_picker(ui, st, false);
    if !open_profile_session(ui, st, profile_id) {
        notify(ui, &st.toast_gen, "无法打开所选连接，请确认该连接仍然存在");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabDropDecision {
    Reorder,
    Detach,
    MergeToMain,
}

#[cfg(target_os = "windows")]
fn win32_cursor_pos() -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut pt) } != 0 {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
fn win32_window_rect(window: &slint::Window) -> Option<(i32, i32, i32, i32)> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let hwnd = window
        .with_winit_window(|w| {
            let handle = w.window_handle().ok()?;
            match handle.as_raw() {
                RawWindowHandle::Win32(h) => Some(h.hwnd.get() as *mut std::ffi::c_void),
                _ => None,
            }
        })
        .flatten()?;
    if hwnd.is_null() {
        return None;
    }
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetWindowRect(hwnd, &mut rc) } != 0 {
        Some((rc.left, rc.top, rc.right, rc.bottom))
    } else {
        None
    }
}

fn point_in_rect(pt: (i32, i32), rc: (i32, i32, i32, i32)) -> bool {
    pt.0 >= rc.0 && pt.0 <= rc.2 && pt.1 >= rc.1 && pt.1 <= rc.3
}

/// 根据屏幕落点与窗口外框判断标签拖拽结束动作：
/// - 主窗口：拖出主窗口外框才分离（在本窗内释放不误拆窗）；
/// - 独立窗口：落在主窗口外框内合并回主窗口；
/// - 无真实窗口/headless 模式下回退位移阈值（保持自动化测试可用）。
fn evaluate_tab_drop_target(ui: &AppWindow, st: &Inner, dy: f32) -> TabDropDecision {
    let is_detached = st.detached_window_id.is_some();
    #[cfg(target_os = "windows")]
    if !HEADLESS_TEST.with(|h| h.get()) {
        if let (Some(cursor), Some(self_rc)) = (win32_cursor_pos(), win32_window_rect(ui.window())) {
            if is_detached {
                let main_rc = MAIN_WINDOW.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .and_then(|(w, _)| w.upgrade())
                        .and_then(|mui| win32_window_rect(mui.window()))
                });
                if let Some(mrc) = main_rc {
                    if point_in_rect(cursor, mrc) {
                        return TabDropDecision::MergeToMain;
                    }
                }
                return TabDropDecision::Reorder;
            } else {
                if !point_in_rect(cursor, self_rc) {
                    return TabDropDecision::Detach;
                }
                return TabDropDecision::Reorder;
            }
        }
    }
    if dy > 26.0 || dy < -26.0 {
        if is_detached {
            TabDropDecision::MergeToMain
        } else {
            TabDropDecision::Detach
        }
    } else {
        TabDropDecision::Reorder
    }
}

/// 在顶层标签顺序中前后移动一个标签（只交换主会话项，次级窗格会话不受影响）。
fn move_tab_order(st: &mut Inner, tab_id: i32, delta: i32) {
    if delta == 0 {
        return;
    }
    let tops: Vec<usize> = st
        .sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.pane_secondary && s.detached_window.is_none())
        .map(|(i, _)| i)
        .collect();
    let Some(pos) = tops.iter().position(|&i| st.sessions[i].id == tab_id) else {
        return;
    };
    let target = pos as i32 + delta;
    if target < 0 || target as usize >= tops.len() {
        return;
    }
    let (from, to) = (tops[pos], tops[target as usize]);
    st.sessions.swap(from, to);
}

fn switch_to_tab(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    let Some(idx) = st
        .sessions
        .iter()
        .position(|s| s.id == tab_id && !s.pane_secondary && s.detached_window.is_none())
    else {
        return;
    };
    let same = st.active_sid == tab_id;
    st.active_sid = tab_id;
    st.sessions[idx].has_output = false;
    st.page = 1;
    st.right_panel_input_focused = false;
    st.forwards_dirty = true;
    if !same {
        terminal::on_active_pane_switched(st);
    }
    terminal::request_focus(st);
    let _ = idx;
    sync_service_active_session(st);
    push_workspace(ui, st);
}

fn execute_command_ref(ui: &AppWindow, st: &mut Inner, cref: CommandRef) {
    match cref {
        CommandRef::Static(ci) => {
            if let Some(c) = COMMANDS.get(ci) {
                let id = c.id;
                close_command_palette(ui, st, true);
                run_command(ui, st, id);
            }
        }
        CommandRef::SwitchSession(tab_id) => {
            close_command_palette(ui, st, true);
            switch_to_tab(ui, st, tab_id);
            terminal::tick(ui, st);
        }
    }
}

pub(crate) fn execute_selected_command(ui: &AppWindow, st: &mut Inner) {
    if !st.command_open {
        return;
    }
    let Some(&cref) = st.command_filtered.get(st.command_selected) else {
        return;
    };
    execute_command_ref(ui, st, cref);
}

fn execute_command_at(ui: &AppWindow, st: &mut Inner, index: i32) {
    if !st.command_open || index < 0 {
        return;
    }
    let Some(&cref) = st.command_filtered.get(index as usize) else {
        return;
    };
    execute_command_ref(ui, st, cref);
}

pub(crate) fn toggle_files_active(ui: &AppWindow, st: &mut Inner) {
    if st.page == 1 {
        if let Some(idx) = st.active_index() {
            if st.sessions[idx].can_files() {
                st.sessions[idx].files_open = !st.sessions[idx].files_open;
            }
        }
        push_workspace(ui, st);
    }
}

fn persist_toggled_visual_settings(st: &mut Inner) -> Result<(), String> {
    let latest = st.backend.service().get_settings();
    let updated = backend::apply_settings_to_app(&latest, &st.settings_saved);
    st.backend.service().save_settings(updated.clone())?;
    st.app_settings = updated;
    publish_settings_broadcast(st);
    Ok(())
}

/// 明确设置右侧面板（0 关闭 / 1 监控 / 2 AI / 3 转发 / 4 传输），命令面板使用。
fn set_right_panel(ui: &AppWindow, st: &mut Inner, panel: i32) {
    st.right_panel_input_focused = false;
    if let Some(idx) = st.active_index() {
        let allowed = match panel {
            0 | 2 | 4 => true,
            1 => st.sessions[idx].can_monitor(),
            3 => st.sessions[idx].can_forward(),
            _ => false,
        };
        if allowed {
            st.sessions[idx].right_panel = panel;
        } else if panel == 3 {
            notify(ui, &st.toast_gen, "当前会话不支持端口转发面板");
        } else if panel == 1 {
            notify(ui, &st.toast_gen, "当前会话不支持监控面板");
        }
    }
    let open4 = st
        .active_index()
        .is_some_and(|i| st.sessions[i].right_panel == 4);
    if open4 {
        refresh_transfers(st);
    }
    let open3 = st
        .active_index()
        .is_some_and(|i| st.sessions[i].right_panel == 3);
    if open3 {
        st.forwards_dirty = true;
    }
    push_workspace(ui, st);
}

fn run_command(ui: &AppWindow, st: &mut Inner, id: &str) {
    match id {
        "new-connection" => open_editor_new(ui, st),
        "connect-local" => {
            open_local_tab(ui, st);
        }
        "back-home" => {
            if st.container_window {
                notify(ui, &st.toast_gen, "容器浮窗不支持返回连接管理");
            } else if st.page == 1 {
                st.page = 0;
                st.right_panel_input_focused = false;
                terminal::clear_focus(st);
                push_home(ui, st);
                push_workspace(ui, st);
            }
        }
        "open-settings" => open_settings(ui, st, 0),
        "open-ai-settings" => open_settings(ui, st, 4),
        "open-vault-settings" => open_settings(ui, st, 6),
        "open-terminal-settings" => open_settings(ui, st, 2),
        "open-appearance-settings" => open_settings(ui, st, 0),
        "go-workspace" => {
            if st.top_level_session_count() > 0 {
                st.page = 1;
                st.right_panel_input_focused = false;
                terminal::request_focus(st);
                push_workspace(ui, st);
                push_home(ui, st);
            } else {
                notify(ui, &st.toast_gen, "没有可返回的工作区会话");
            }
        }
        "shortcuts-help" => open_shortcut_help(ui, st),
        "undo-close" => undo_closed_tab(ui, st),
        "switch-next" => cycle_top_tab(ui, st, 1),
        "switch-prev" => cycle_top_tab(ui, st, -1),
        "close-others" => {
            let keep = st.active_sid;
            let others: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none() && s.id != keep)
                .map(|s| s.id)
                .collect();
            for id in others {
                close_tab(ui, st, id);
            }
        }
        "reconnect-session" => reconnect_active_session(ui, st),
        "panel-monitor" => set_right_panel(ui, st, 1),
        "panel-ai" => set_right_panel(ui, st, 2),
        "panel-forward" => set_right_panel(ui, st, 3),
        "panel-close" => set_right_panel(ui, st, 0),
        "pane-reset" => {
            let Some(idx) = st.active_index() else {
                notify(ui, &st.toast_gen, "请先进入工作区标签再重置窗格");
                return;
            };
            let mut guard = 0;
            loop {
                guard += 1;
                if guard > 8 {
                    break;
                }
                let active_leaf = st.sessions[idx]
                    .panes
                    .as_ref()
                    .map(|p| p.active_leaf)
                    .unwrap_or(0);
                let other = st.sessions[idx].panes.as_ref().and_then(|p| {
                    let leaves = p.root.leaf_ids();
                    if leaves.len() <= 1 {
                        None
                    } else {
                        leaves.into_iter().find(|id| *id != active_leaf)
                    }
                });
                match other {
                    Some(leaf_id) => close_leaf_and_cleanup(ui, st, leaf_id),
                    None => break,
                }
            }
        }
        "toggle-files" => {
            if st.page == 1 {
                toggle_files_active(ui, st);
            } else {
                notify(ui, &st.toast_gen, "请先进入工作区标签");
            }
        }
        "terminal-search" => {
            let ok = st.page == 1
                && st.active_pane_index().is_some_and(|idx| {
                    let s = &st.sessions[idx];
                    s.phase == Phase::Ready && !s.graphics() && s.terminal.is_some()
                });
            if ok {
                terminal::open_search(ui, st);
            } else {
                notify(ui, &st.toast_gen, "当前焦点窗格没有可搜索的终端");
            }
        }
        "split-horizontal" | "split-vertical" => {
            if st.page == 1 && st.active_index().is_some() {
                let dir = if id == "split-vertical" { 1 } else { 0 };
                split_active_leaf(ui, st, dir);
            } else {
                notify(ui, &st.toast_gen, "请先进入工作区标签再分屏");
            }
        }
        "close-split" => {
            let has_split = st.page == 1
                && st.active_index().is_some_and(|idx| {
                    st.sessions[idx]
                        .panes
                        .as_ref()
                        .is_some_and(|p| p.root.leaf_count() > 1)
                });
            if has_split {
                close_secondary_leaf_for_command(ui, st);
            } else {
                notify(ui, &st.toast_gen, "当前标签没有分屏窗格");
            }
        }
        "detach-pane" => {
            if st.page == 1 && st.active_index().is_some() {
                detach_leaf_to_window(ui, st, None);
            } else {
                notify(ui, &st.toast_gen, "请先进入工作区标签再分离窗格");
            }
        }
        "merge-window" => {
            if st.container_window {
                notify(ui, &st.toast_gen, "容器浮窗不支持合并到主窗口");
            } else if st.detached_window_id.is_some() {
                merge_detached_to_main(ui, st);
            } else {
                notify(ui, &st.toast_gen, "当前窗口已是主窗口，无需合并");
            }
        }
        "close-tab" => {
            if st.page == 1 && st.active_sid >= 0 {
                close_tab(ui, st, st.active_sid);
            } else {
                notify(ui, &st.toast_gen, "没有可关闭的工作区标签");
            }
        }
        "save-workspace" => {
            show_prompt(
                ui,
                st,
                PromptMode::SaveWorkspace,
                "保存工作区",
                "保存当前标签布局，之后可从「更多 → 工作区」或命令面板加载。",
                "例如：开发环境",
                "保存",
                "",
            );
        }
        "load-workspace" => {
            if st.workspaces.is_empty() {
                notify(ui, &st.toast_gen, "尚无已保存工作区");
            } else {
                let names = st.workspaces.join(" / ");
                let msg = format!("输入要加载的工作区名称（已保存：{names}）。");
                show_prompt(
                    ui,
                    st,
                    PromptMode::LoadWorkspace,
                    "加载工作区",
                    &msg,
                    "工作区名称",
                    "加载",
                    "",
                );
            }
        }
        "import-legacy-prefs" => {
            if let Some(path) = native_pick_file(
                ui,
                st,
                "导入旧版偏好文件",
                &[FileFilter::new("旧版偏好 JSON", &["*.json"])],
            ) {
                if let Err(e) = import_legacy_preferences_into(ui, st, &path) {
                    notify(ui, &st.toast_gen, format!("导入旧版偏好失败：{e}"));
                }
            }
        }
        "open-local-folder" => {
            if let Some(path) = native_pick_folder(ui, st, "选择本地文件夹并在文件面板打开")
            {
                let eligible = st.page == 1
                    && st.active_index().is_some_and(|idx| {
                        let s = &st.sessions[idx];
                        s.protocol == Protocol::Local && s.can_files()
                    });
                if eligible {
                    if let Some(idx) = st.active_index() {
                        let p = path.to_string_lossy().to_string();
                        {
                            let s = &mut st.sessions[idx];
                            s.file_path = p.clone();
                            s.tree_selected = -1;
                            s.files.clear();
                            s.file_error = None;
                        }
                        load_active_dir(ui, st, None);
                        push_workspace(ui, st);
                        notify(ui, &st.toast_gen, format!("已在文件面板打开：{p}"));
                    }
                } else {
                    notify(ui, &st.toast_gen, "请先进入本地会话工作区再选择文件夹");
                }
            }
        }
        "open-data-dir" => {
            let dir = st.backend.data_dir().to_path_buf();
            match open_dir_in_os(&dir) {
                Ok(()) => notify(
                    ui,
                    &st.toast_gen,
                    format!("已打开数据目录：{}", dir.display()),
                ),
                Err(e) => notify(ui, &st.toast_gen, e),
            }
        }
        "open-log-dir" => {
            let dir = st.backend.data_dir().join("logs");
            match open_dir_in_os(&dir) {
                Ok(()) => notify(
                    ui,
                    &st.toast_gen,
                    format!("已打开日志目录：{}", dir.display()),
                ),
                Err(e) => notify(ui, &st.toast_gen, e),
            }
        }
        "toggle-theme" => {
            let light = get_background(&st.settings_saved.background).light;
            let target = if light { "joker" } else { "lightwarm" };
            if apply_theme_preset_into(ui, st, target) {
                match persist_toggled_visual_settings(st) {
                    Ok(()) => {
                        let label = get_background(target).name;
                        notify(ui, &st.toast_gen, format!("已切换主题预设：{label}"));
                    }
                    Err(e) => notify(ui, &st.toast_gen, format!("保存主题预设失败：{e}")),
                }
            }
        }
        "quit" => {
            if st.detached_window_id.is_some() {
                // 独立窗口的“退出”命令作用于整个应用：转交主窗口统一执行。
                let routed = with_main_window(|main_ui, main_inner| {
                    if let Ok(mut main_st) = main_inner.try_borrow_mut() {
                        request_quit(main_ui, &mut main_st);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
                if !routed {
                    request_quit(ui, st);
                }
            } else {
                request_quit(ui, st);
            }
        }
        _ => {}
    }
}

fn perform_quit(ui: &AppWindow, st: &mut Inner) {
    save_window_geometry_on_exit(ui, st);
    if let Some(e) = persist_prefs_now(st) {
        eprintln!("[close] {e}");
    }
    let mut sids = collect_sids(st);
    crate::tray::shutdown();
    terminal::shutdown(st);
    sids.extend(shutdown_detached_sessions());
    st.backend.shutdown(&sids);
    let _ = ui.hide();
    let _ = slint::quit_event_loop();
}

fn file_editor_dirty(ed: &FileEditorState) -> bool {
    ed.kind == "text"
        && ed.editable
        && ed.content != ed.saved_content
        && !ed.binary
        && !ed.loading
}

fn any_detached_dirty_editor() -> bool {
    DETACHED_WINDOWS.with(|reg| {
        reg.borrow().iter().filter(|e| !e.closing).any(|e| {
            e.inner
                .try_borrow()
                .ok()
                .and_then(|st| st.file_editor.as_ref().map(file_editor_dirty))
                .unwrap_or(false)
        })
    })
}

fn open_quit_discard_confirm(ui: &AppWindow, st: &mut Inner) {
    let name = st
        .file_editor
        .as_ref()
        .filter(|ed| file_editor_dirty(ed))
        .map(|ed| ed.name.clone())
        .unwrap_or_else(|| "独立窗口中的文件".to_string());
    terminal::clear_focus(st);
    st.confirm_action = Some(ConfirmAction::QuitDiscardFileEdit);
    st.confirm_open = true;
    ui.set_confirm_third_label("".into());
    ui.set_confirm_third_primary(false);
    ui.set_confirm_check_label("".into());
    ui.set_confirm_checked(false);
    ui.set_confirm_danger(true);
    ui.set_confirm_title("放弃未保存的修改并退出".into());
    ui.set_confirm_message(format!("文件「{name}」有未保存的修改，退出应用后将丢失。").into());
    ui.set_confirm_label("放弃修改并退出".into());
    ui.set_confirm_open(true);
}

fn request_quit(ui: &AppWindow, st: &mut Inner) {
    if st.quit_suppressed_for_test {
        st.quit_requested_for_test = true;
        notify(ui, &st.toast_gen, "已请求退出应用（测试已拦截）");
        return;
    }
    if st.file_editor.as_ref().is_some_and(file_editor_dirty) || any_detached_dirty_editor() {
        open_quit_discard_confirm(ui, st);
        return;
    }
    perform_quit(ui, st);
}

fn open_close_confirm(ui: &AppWindow, st: &mut Inner, has_tray: bool) {
    terminal::clear_focus(st);
    st.confirm_action = Some(ConfirmAction::CloseWindow);
    st.confirm_open = true;
    ui.set_confirm_title("关闭 JokerShell".into());
    ui.set_confirm_message(
        if has_tray {
            "选择将窗口最小化到系统托盘（保持后台 SSH / RDP / SMB 会话不断开），或直接退出整个应用。"
        } else {
            "当前平台没有可用的系统托盘；关闭窗口将直接退出应用并关闭所有会话。"
        }
        .into(),
    );
    ui.set_confirm_label(
        if has_tray {
            "直接退出"
        } else {
            "退出应用"
        }
        .into(),
    );
    ui.set_confirm_third_label(if has_tray { "最小化到托盘" } else { "" }.into());
    ui.set_confirm_third_primary(has_tray);
    ui.set_confirm_check_label(
        if has_tray {
            "记住我的选择（可在「设置 → 界面 → 快捷键总览」随时修改）"
        } else {
            ""
        }
        .into(),
    );
    ui.set_confirm_checked(false);
    ui.set_confirm_open(true);
}

/// 把关闭行为写入原生偏好并刷新 UI（关闭询问的「记住我的选择」/设置页共用）。
fn save_close_action(ui: &AppWindow, st: &mut Inner, action: CloseAction) {
    st.prefs.mark_scalar_explicit(ScalarField::CloseAction);
    st.prefs.close_action = action;
    if let Some(e) = persist_prefs_now(st) {
        notify(ui, &st.toast_gen, format!("保存关闭行为失败：{e}"));
    }
    push_extra_ui(ui, st);
}

fn hide_window_to_tray(ui: &AppWindow, st: &mut Inner) -> bool {
    if crate::tray::ensure_started() {
        let _ = ui.hide();
        true
    } else {
        notify(ui, &st.toast_gen, "系统托盘初始化失败，已回退为询问关闭");
        open_close_confirm(ui, st, false);
        false
    }
}

/// Unified window-close policy used by both the custom title-bar close button
/// and the OS window close request. `ask` opens ConfirmDialog; `tray` hides to
/// the real Windows tray (falls back to `ask` if tray startup fails);
/// `quit` performs the real shutdown path.
pub(crate) fn handle_window_close_requested(
    ui: &AppWindow,
    st: &mut Inner,
) -> slint::CloseRequestResponse {
    // 独立窗口关闭默认把会话交还主窗口（与旧版一致），不走主窗口的托盘/询问策略。
    if let Some(window_id) = st.detached_window_id {
        if st.file_editor.as_ref().is_some_and(file_editor_dirty) {
            let name = st
                .file_editor
                .as_ref()
                .map(|ed| ed.name.clone())
                .unwrap_or_default();
            terminal::clear_focus(st);
            st.confirm_action = Some(ConfirmAction::DetachedWindowDiscard { window_id });
            st.confirm_open = true;
            ui.set_confirm_third_label("".into());
            ui.set_confirm_third_primary(false);
            ui.set_confirm_check_label("".into());
            ui.set_confirm_checked(false);
            ui.set_confirm_danger(true);
            ui.set_confirm_title("放弃未保存的修改并关闭窗口".into());
            ui.set_confirm_message(
                format!("文件「{name}」有未保存的修改，关闭独立窗口后将丢失。").into(),
            );
            ui.set_confirm_label("放弃修改并关闭".into());
            ui.set_confirm_open(true);
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        if st.container_window {
            close_detached_window(ui, st, window_id);
            return slint::CloseRequestResponse::HideWindow;
        }
        if !merge_detached_to_main(ui, st) {
            // 主窗口不可用时才退回关闭该窗口自己的会话。
            close_detached_window(ui, st, window_id);
        }
        return slint::CloseRequestResponse::HideWindow;
    }
    let has_tray = crate::tray::is_supported();
    if let Err(e) = save_window_geometry_now(ui, st) {
        eprintln!("[window-state] 关闭前{e}");
    }
    match st.prefs.effective_close_action(has_tray) {
        CloseAction::Quit => {
            if st.file_editor.as_ref().is_some_and(file_editor_dirty)
                || any_detached_dirty_editor()
            {
                open_quit_discard_confirm(ui, st);
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            request_quit(ui, st);
            slint::CloseRequestResponse::HideWindow
        }
        CloseAction::Tray => {
            if hide_window_to_tray(ui, st) {
                slint::CloseRequestResponse::HideWindow
            } else {
                slint::CloseRequestResponse::KeepWindowShown
            }
        }
        CloseAction::Ask => {
            open_close_confirm(ui, st, has_tray);
            slint::CloseRequestResponse::KeepWindowShown
        }
    }
}

