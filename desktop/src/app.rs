//! Slint <-> Rust controller backed by the shared `jsh-app-service`.
//!
//! Threading model:
//! - UI thread (Slint/Winit): callbacks mutate `Inner` and call synchronous
//!   service APIs (`list_profiles`, CRUD, settings, vault status) directly.
//! - Tokio runtime (`Backend`): runs the service tasks, async operations
//!   (`connect`, `close_session`, `set_active_session`, `list_dir`, vault
//!   Argon2 work) and the event pump. Results never touch Slint directly: they
//!   are pushed as `UiEvent` into a thread-safe queue.
//! - A 20 ms Slint `Timer` (or `--selftest` / screenshot helpers) calls
//!   [`process_backend_events`] on the UI thread to drain that queue.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use jsh_app_service::preview::ArchiveEntryDto;
use jsh_app_service::{
    AgentIdentityDto, AppSettings, JumpHostInput, McpResourceScope, McpServerConfig, NewConnection,
    PrivateKeyInput, ProxyInput, SerialConfigJson, TestConnectionInput, ToolRisk, TransferRecord,
    VaultStatusDto,
};
use jsh_prefs::{
    clamp_dialog_size, CloseAction, DialogSize, GroupSelection, ListDensity, NativePreferences,
    PaneTemplate, ScalarField,
};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use slint::winit_030::WinitWindowAccessor;

use crate::backend::{
    self, AiProbeKind, Backend, DirEntryItem, ExtraFormState, FileContentData, FileJob,
    McpHttpStatusView, SettingsAsync, TransferAction, UiEvent, VaultOp,
};
use crate::file_dialog::{self, FileFilter};
use crate::model::{
    parse_port, validate_group_name, AuthMethod, Connection, ConnectionModel, OsKind, Protocol,
};
use crate::pane::{
    clamp_tree_ratio, DividerLayout, PaneNode, PaneState, SplitDirection, MAX_PANES,
};
use crate::presets::{
    clamp_scrollback, clamp_term_font_size, clamp_term_line_height, clamp_ui_font, clamp_ui_scale,
    get_accent, get_background, resolve_term_theme, suggested_term_theme, Settings, TermTheme,
    AUTO_TERM_THEME_ID, BACKGROUNDS, QUICK_COMBOS, TERM_THEMES,
};
use crate::terminal::{self, TerminalManager};
use crate::window_state::{geometry_for_save, resolve_geometry, MonitorRect, WindowGeometry, WindowState};
use crate::{
    AboutFormView, AccentItem, ActivityItem, AgentIdentityRow, AiFormView, AiImageRow, AiItemRow,
    AppWindow, ArchiveEntryRow, BgItem, ComboItem, CommandItem, CsvCellRow, ExtraKeyRow, FileRow,
    ForwardRow, GraphicsFormView, GroupItem, HexRow, JsonTreeRow, JumpCandidateRow, JumpHostRow,
    ListRow, MarkdownPreviewRow, MarkdownSpan, McpFormView, McpRow, McpScopeProfile, McpScopeTag,
    MenuItem, MetricsView, PaneChoice, PaneDivider, PaneProfileChoice, PathCrumb, SecurityFormView,
    SettingsDraft, ShortcutRow, SyntaxLineRow, TabItem, TermLine, TermThemeItem, Theme, ToastItem,
    TransferRow, UpdateView,
};

// 界面字体与原版 --font-sans 的 Windows 主字体一致（Segoe UI，中文由系统字体回退）。
pub(crate) const UI_FONT_FAMILY: &str = "Segoe UI";
// 终端默认等宽字体与原版 --font-mono 一致（Cascadia Code 优先，中文走系统回退）。
pub(crate) const DEFAULT_TERM_FONT: &str = "Cascadia Code";
const QUICK_TERM_IDS: [&str; 6] = [
    "joker-dark",
    "soft-slate",
    "forest-night",
    "tokyo-night",
    "dracula",
    "warm-paper",
];
const OUTPUT_TAIL_LIMIT: usize = 64 * 1024;
const TOAST_ACTION_UNDO_CLOSE: i32 = 1;
/// Per-tab undo toast action kinds are encoded as `BASE + tab_id` so clicking a
/// specific close notification restores that exact tab.
const TOAST_ACTION_UNDO_CLOSE_BASE: i32 = 10_000;
const PREFS_DEBOUNCE: Duration = Duration::from_millis(300);
// Legacy two-pane callback clamp (kept for the old pane-ratio-changed API and
// pre-existing selftests); new tree dividers use pane::TREE_RATIO_MIN/MAX.
pub(crate) const SPLIT_RATIO_MIN: f32 = 0.05;
pub(crate) const SPLIT_RATIO_MAX: f32 = 0.95;
pub(crate) const SPLIT_RATIO_DEFAULT: f32 = 0.5;

fn clamp_split_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(SPLIT_RATIO_MIN, SPLIT_RATIO_MAX)
    } else {
        SPLIT_RATIO_DEFAULT
    }
}

// ── color helpers ─────────────────────────────────────────────────────────

pub fn parse_hex(hex: &str) -> Color {
    let h = hex.trim().trim_start_matches('#');
    if h.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        ) {
            return Color::from_rgb_u8(r, g, b);
        }
    }
    Color::from_rgb_u8(255, 0, 255)
}

fn with_alpha(c: Color, alpha: f32) -> Color {
    Color::from_argb_u8(
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
        c.red(),
        c.green(),
        c.blue(),
    )
}

fn mix_white(c: Color, t: f32) -> Color {
    let mix = |v: u8| {
        (v as f32 + (255.0 - v as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color::from_rgb_u8(mix(c.red()), mix(c.green()), mix(c.blue()))
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

// ── session state ─────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phase {
    Connecting,
    Ready,
    Failed,
    Disconnected,
}

impl Phase {
    fn code(self) -> i32 {
        match self {
            Phase::Connecting => 0,
            Phase::Ready => 1,
            Phase::Failed => 2,
            Phase::Disconnected => 3,
        }
    }
}

#[derive(Clone)]
struct FileItem {
    name: String,
    path: String,
    is_dir: bool,
    size: u64,
}

#[derive(Clone)]
struct CancelledPending {
    profile_id: Option<String>,
    protocol: Protocol,
}

#[derive(Clone)]
struct MetricsData {
    host: String,
    os: String,
    kernel: String,
    uptime: String,
    timezone: String,
    cpu_text: String,
    /// CPU usage percent (0..100).
    cpu_pct: f32,
    cpu_core_count: i32,
    cores: Vec<f32>,
    mem_ratio: f32,
    mem_text: String,
    mem_used: String,
    mem_cached: String,
    mem_free: String,
    disk_ratio: f32,
    disk_text: String,
    disk_read: String,
    disk_write: String,
    disk_fs: String,
    net_up: String,
    net_down: String,
    net_up_total: String,
    net_down_total: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AiItemKind {
    User,
    Assistant,
    Thinking,
    Tool,
    Error,
}

#[derive(Clone)]
struct AiItem {
    kind: AiItemKind,
    request_id: u64,
    text: String,
    expanded: bool,
    call_id: String,
    server: String,
    tool: String,
    args_summary: String,
    risk: String,
    status: String,
    result_summary: String,
    result_expanded: bool,
}

impl AiItem {
    fn new(kind: AiItemKind) -> Self {
        AiItem {
            kind,
            request_id: 0,
            text: String::new(),
            expanded: false,
            call_id: String::new(),
            server: String::new(),
            tool: String::new(),
            args_summary: String::new(),
            risk: String::new(),
            status: String::new(),
            result_summary: String::new(),
            result_expanded: false,
        }
    }
}

#[derive(Clone)]
struct AiAttachmentState {
    mime: String,
    base64: String,
    name: String,
}

#[derive(Clone, Default)]
struct AiChatState {
    items: Vec<AiItem>,
    input: String,
    images: Vec<AiAttachmentState>,
    in_flight: bool,
    streaming_request: Option<u64>,
    /// Requests below this id are late events from stopped/cleared rounds.
    min_request_id: u64,
    max_request_id: u64,
    scroll_tick: i32,
}

#[derive(Clone)]
struct ForwardData {
    id: u64,
    kind: String,
    desc: String,
}

#[derive(Clone, Default)]
struct ExtraKeyDraft {
    content: String,
    passphrase: String,
    certificate: String,
}

#[derive(Clone, Default)]
struct JumpHostDraft {
    profile_ref: String,
    host: String,
    port: String,
    username: String,
    auth: String,
    secret: String,
}

pub(crate) struct Session {
    /// Slice-local tab id (Slint row id / callbacks).
    pub(crate) id: i32,
    /// Real `jsh-core` session id once `SessionReady` arrived.
    pub(crate) service_sid: Option<String>,
    /// `ProfileDto.id` used to correlate pending connects.
    service_profile_id: String,
    /// Token of the in-flight connect request while `phase == Connecting`.
    pending_token: Option<u64>,
    /// SSH 断线自动重连：已尝试次数、下次退避到期时间、在途 token。
    reconnect_attempts: u8,
    reconnect_due: Option<Instant>,
    reconnect_token: u64,
    /// 用户忽略当前错误横幅（不清除 error 本身）。
    error_dismissed: bool,
    /// 后台有新输出（非活动标签显示圆点，切回后清除）。
    pub(crate) has_output: bool,
    /// OSC 133/633 提示符处于等待输入状态（133;B）。
    pub(crate) waiting_input: bool,
    /// Zmodem / trzsz 输出检测器（只提示，不改写字节流）。
    pub(crate) zmodem: terminal::ZmodemDetector,
    /// 纯文本行的智能护眼着色（保守：ANSI/TUI/未完成行透传）。
    pub(crate) colorizer: crate::colorize::SmartColorizer,

    /// True when this live session is hosted in another tab's split pane and
    /// therefore hidden from the top-level tab strip.
    pub(crate) pane_secondary: bool,
    /// Recursive pane tree for this top-level tab (None on secondary/hidden sessions).
    pub(crate) panes: Option<PaneState>,
    /// Guards one-time PaneTemplate restoration per top-level session.
    pane_template_checked: bool,
    /// Detached window id when this session lives in a separate top-level window.
    pub(crate) detached_window: Option<i32>,
    pub(crate) name: String,
    pub(crate) protocol: Protocol,
    host: String,
    port: Option<u16>,
    username: String,
    auth: AuthMethod,
    domain: Option<String>,
    os: OsKind,
    pub(crate) phase: Phase,
    pub(crate) error: Option<String>,
    files_open: bool,
    /// 0 none, 1 monitor, 2 ai, 3 forward, 4 transfers.
    right_panel: i32,
    file_path: String,
    file_filter: String,
    file_show_hidden: bool,
    /// 是否跟随终端当前工作目录（ShellCwd 变更时自动同步文件面板）。
    file_follow_cwd: bool,
    last_synced_cwd: String,
    file_sort_mode: i32,
    file_view_tree: bool,
    tree_selected: i32,
    /// 目录树视图：按绝对路径缓存的子项、展开集合、加载中目录/错误、待回包 token→路径。
    tree_children: HashMap<String, Vec<FileItem>>,
    tree_expanded: HashSet<String>,
    tree_loading: HashSet<String>,
    tree_errors: HashMap<String, String>,
    tree_depths: HashMap<String, usize>,
    tree_pending: HashMap<u64, String>,
    cwd: String,
    /// Recent terminal output tail for legacy status checks / placeholder snapshots.
    pub(crate) output: Vec<u8>,
    /// Real Slint terminal state (UI thread only), created on `SessionReady`.
    pub(crate) terminal: Option<Rc<RefCell<jsh_terminal_view::TerminalSession>>>,
    files: Vec<FileItem>,
    files_loading: bool,
    file_error: Option<String>,
    /// Client token of the latest remote directory request (drops stale listings).
    dir_request_token: u64,
    /// SFTP SUDO state reported by the service (`Event::SudoStateChanged`).
    sudo_enabled: bool,
    /// 0 未探测 / 1 已启用 / 2 未启用 / 3 探测中或未知
    sudo_state: i32,
    /// 脱敏后的会话认证报告摘要（由 Event::AuthReport 更新，关闭标签即清除）。
    auth_report: String,
    /// SMB 连接是否启用 WMI 终端（来自 profile options.extra["smb_wmi"]）。
    pub(crate) smb_wmi: bool,
    /// Latest metrics sample for this session (monitor panel).
    metrics: Option<MetricsData>,
    metrics_error: Option<String>,
    /// Per-session AI conversation timeline / draft / in-flight state.
    ai: AiChatState,
    /// SSH port-forwarding rules (from `service.list_forwards`).
    forwards: Vec<ForwardData>,
    forwards_loaded: bool,
    forward_kind: i32,
    forward_listen: String,
    forward_target: String,
}

fn default_session_panels() -> (AiChatState, Vec<ForwardData>, bool, i32, String, String) {
    (
        AiChatState::default(),
        Vec::new(),
        false,
        2,
        "0.0.0.0:1080".to_string(),
        String::new(),
    )
}

impl Session {
    fn address(&self) -> String {
        match (self.protocol, self.port) {
            (Protocol::Local, _) | (Protocol::Serial, _) => self.host.clone(),
            (_, Some(port)) => format!("{}:{}", self.host, port),
            (_, None) => self.host.clone(),
        }
    }

    fn user_host(&self) -> String {
        let user = if self.username.is_empty() {
            "—"
        } else {
            self.username.as_str()
        };
        format!("{user}@{}", self.address())
    }

    fn file_mode(&self) -> (&'static str, &'static str) {
        match self.protocol {
            Protocol::Ssh => ("sftp", "SFTP"),
            Protocol::Ftp => ("ftp", "FTP"),
            Protocol::Smb => ("smb", "SMB"),
            Protocol::Local => ("local", "本地"),
            _ => ("sftp", "SFTP"),
        }
    }

    fn can_files(&self) -> bool {
        matches!(
            self.protocol,
            Protocol::Ssh | Protocol::Ftp | Protocol::Smb | Protocol::Local
        )
    }
    fn can_monitor(&self) -> bool {
        matches!(self.protocol, Protocol::Ssh | Protocol::Local)
    }
    fn can_forward(&self) -> bool {
        self.protocol == Protocol::Ssh
    }
    pub(crate) fn graphics(&self) -> bool {
        matches!(self.protocol, Protocol::Rdp | Protocol::Vnc)
    }
    /// 纯文件视图：FTP 全部，SMB 仅在未启用 WMI 终端时。
    fn file_only(&self) -> bool {
        self.protocol == Protocol::Ftp || (self.protocol == Protocol::Smb && !self.smb_wmi)
    }
}

fn profile_smb_wmi(backend: &Backend, service_id: &str) -> bool {
    if service_id.is_empty() {
        return false;
    }
    backend
        .service()
        .list_profiles()
        .iter()
        .find(|p| p.id == service_id)
        .map(|p| p.smb_wmi)
        .unwrap_or(false)
}

pub(crate) fn append_output(buf: &mut Vec<u8>, chunk: &[u8]) {
    buf.extend_from_slice(chunk);
    if buf.len() > OUTPUT_TAIL_LIMIT {
        let drop_n = buf.len() - OUTPUT_TAIL_LIMIT;
        buf.drain(..drop_n);
    }
}

fn new_session_from_conn(tab_id: i32, token: u64, c: &Connection) -> Session {
    let file_path = match c.protocol {
        Protocol::Local => "@drives".to_string(),
        _ => "/".to_string(),
    };
    let (ai, forwards, forwards_loaded, forward_kind, forward_listen, forward_target) =
        default_session_panels();
    Session {
        id: tab_id,
        service_sid: None,
        service_profile_id: c.service_id.clone(),
        pending_token: Some(token),
        reconnect_attempts: 0,
        reconnect_due: None,
        reconnect_token: 0,
        error_dismissed: false,
        has_output: false,
        waiting_input: false,
        zmodem: terminal::ZmodemDetector::default(),
        colorizer: crate::colorize::SmartColorizer::default(),
        pane_secondary: false,
        panes: None,
        pane_template_checked: false,
        detached_window: None,
        name: c.name.clone(),
        protocol: c.protocol,
        host: c.host.clone(),
        port: c.port,
        username: c.username.clone(),
        auth: c.auth,
        domain: c.domain.clone(),
        os: c.os,
        phase: Phase::Connecting,
        error: None,
        files_open: true,
        right_panel: 0,
        file_path,
        file_filter: String::new(),
        file_show_hidden: true,
        file_follow_cwd: true,
        last_synced_cwd: String::new(),
        file_sort_mode: 0,
        file_view_tree: true,
        tree_selected: -1,
        tree_children: HashMap::new(),
        tree_expanded: HashSet::new(),
        tree_loading: HashSet::new(),
        tree_errors: HashMap::new(),
        tree_depths: HashMap::new(),
        tree_pending: HashMap::new(),
        cwd: "~".into(),
        output: Vec::new(),
        terminal: None,
        files: Vec::new(),
        files_loading: false,
        file_error: None,
        dir_request_token: 0,
        sudo_enabled: false,
        sudo_state: 0,
        auth_report: String::new(),
        smb_wmi: false,
        metrics: None,
        metrics_error: None,
        ai,
        forwards,
        forwards_loaded,
        forward_kind,
        forward_listen,
        forward_target,
    }
}

fn new_local_pending(tab_id: i32, token: u64, local: Option<&Connection>) -> Session {
    let name = local
        .map(|c| c.name.clone())
        .unwrap_or_else(|| "Local Shell".into());
    let service_profile_id = local.map(|c| c.service_id.clone()).unwrap_or_default();
    let host = local
        .map(|c| c.host.clone())
        .unwrap_or_else(|| "127.0.0.1".into());
    let username = local
        .map(|c| c.username.clone())
        .unwrap_or_else(|| "local".into());
    let (ai, forwards, forwards_loaded, forward_kind, forward_listen, forward_target) =
        default_session_panels();
    Session {
        id: tab_id,
        service_sid: None,
        service_profile_id,
        pending_token: Some(token),
        reconnect_attempts: 0,
        reconnect_due: None,
        reconnect_token: 0,
        error_dismissed: false,
        has_output: false,
        waiting_input: false,
        zmodem: terminal::ZmodemDetector::default(),
        colorizer: crate::colorize::SmartColorizer::default(),
        pane_secondary: false,
        panes: None,
        pane_template_checked: false,
        detached_window: None,
        name,
        protocol: Protocol::Local,
        host,
        port: None,
        username,
        auth: AuthMethod::Password,
        domain: None,
        os: OsKind::Local,
        phase: Phase::Connecting,
        error: None,
        files_open: true,
        right_panel: 0,
        file_path: "@drives".into(),
        file_filter: String::new(),
        file_show_hidden: true,
        file_follow_cwd: true,
        last_synced_cwd: String::new(),
        file_sort_mode: 0,
        file_view_tree: true,
        tree_selected: -1,
        tree_children: HashMap::new(),
        tree_expanded: HashSet::new(),
        tree_loading: HashSet::new(),
        tree_errors: HashMap::new(),
        tree_depths: HashMap::new(),
        tree_pending: HashMap::new(),
        cwd: "~".into(),
        output: Vec::new(),
        terminal: None,
        files: Vec::new(),
        files_loading: false,
        file_error: None,
        dir_request_token: 0,
        sudo_enabled: false,
        sudo_state: 0,
        auth_report: String::new(),
        smb_wmi: false,
        metrics: None,
        metrics_error: None,
        ai,
        forwards,
        forwards_loaded,
        forward_kind,
        forward_listen,
        forward_target,
    }
}

/// 一条 Toast 提示（堆叠最多 5 条，从最旧开始淘汰）。
#[derive(Clone)]
struct ToastEntry {
    id: u64,
    kind: i32,
    text: String,
    action_label: String,
    action_kind: i32,
    expires_at: Instant,
}

/// 活动中心记录（错误/信息，最多保留 200 条，最新在前）。
#[derive(Clone)]
struct ActivityRecord {
    id: u64,
    kind: i32,
    text: String,
    time: String,
    stamp: String,
    sid: Option<String>,
}

#[derive(Default)]
struct ToastCenter {
    next_toast: u64,
    items: Vec<ToastEntry>,
    next_activity: u64,
    activities: Vec<ActivityRecord>,
}

/// Toast 与活动中心共享状态：`notify` 只需持有它的 Rc 即可推送/定时消失。
struct ToastBus {
    center: RefCell<ToastCenter>,
}

impl ToastBus {
    fn new() -> Self {
        Self {
            center: RefCell::new(ToastCenter::default()),
        }
    }

    fn sync_ui(&self, ui: &AppWindow) {
        let (items_model, latest, activities_model, has_error) = {
            let c = self.center.borrow();
            let items_model: Vec<ToastItem> = c
                .items
                .iter()
                .map(|t| ToastItem {
                    id: t.id as i32,
                    kind: t.kind,
                    text: t.text.clone().into(),
                    action_label: t.action_label.clone().into(),
                })
                .collect();
            let latest = c.items.last().cloned();
            let activities_model: Vec<ActivityItem> = c
                .activities
                .iter()
                .map(|a| ActivityItem {
                    id: a.id as i32,
                    kind: a.kind,
                    time: a.time.clone().into(),
                    sid: a.sid.clone().unwrap_or_default().into(),
                    text: a.text.clone().into(),
                })
                .collect();
            let has_error = c.activities.iter().any(|a| a.kind == 1);
            (items_model, latest, activities_model, has_error)
        };
        ui.set_toast_items(model(items_model));
        ui.set_toast_visible(latest.is_some());
        if let Some(t) = latest {
            ui.set_toast_text(t.text.into());
            ui.set_toast_kind(t.kind);
            ui.set_toast_action_label(t.action_label.into());
        } else {
            ui.set_toast_text("".into());
            ui.set_toast_kind(0);
            ui.set_toast_action_label("".into());
        }
        ui.set_activity_items(model(activities_model));
        ui.set_activity_has_error(has_error);
    }

    /// 推送一条 Toast；错误（kind == 1）自动写入活动中心。
    fn push(
        &self,
        ui: &AppWindow,
        text: String,
        kind: i32,
        action_label: String,
        action_kind: i32,
        ttl_ms: u64,
    ) {
        {
            let mut c = self.center.borrow_mut();
            c.next_toast += 1;
            let id = c.next_toast;
            c.items.push(ToastEntry {
                id,
                kind,
                text: text.clone(),
                action_label,
                action_kind,
                expires_at: Instant::now() + Duration::from_millis(ttl_ms),
            });
            while c.items.len() > 5 {
                c.items.remove(0);
            }
            if kind == 1 {
                c.next_activity += 1;
                let activity_id = c.next_activity;
                let now = chrono::Local::now();
                c.activities.insert(
                    0,
                    ActivityRecord {
                        id: activity_id,
                        kind,
                        text,
                        time: now.format("%H:%M:%S").to_string(),
                        stamp: now.format("%Y-%m-%d %H:%M:%S").to_string(),
                        sid: None,
                    },
                );
                c.activities.truncate(200);
            }
        }
        self.sync_ui(ui);
    }

    /// 清理已到期的 Toast（由 UI 事件泵每帧调用，不依赖 Slint Timer）。
    fn expire(&self, ui: &AppWindow) {
        let removed = {
            let mut c = self.center.borrow_mut();
            let before = c.items.len();
            let now = Instant::now();
            c.items.retain(|t| t.expires_at > now);
            c.items.len() != before
        };
        if removed {
            self.sync_ui(ui);
        }
    }

    /// 显式写入活动中心（信息类记录，可带会话号）。
    fn push_activity(&self, ui: &AppWindow, kind: i32, text: String, sid: Option<String>) {
        {
            let mut c = self.center.borrow_mut();
            c.next_activity += 1;
            let activity_id = c.next_activity;
            let now = chrono::Local::now();
            c.activities.insert(
                0,
                ActivityRecord {
                    id: activity_id,
                    kind,
                    text,
                    time: now.format("%H:%M:%S").to_string(),
                    stamp: now.format("%Y-%m-%d %H:%M:%S").to_string(),
                    sid,
                },
            );
            c.activities.truncate(200);
        }
        self.sync_ui(ui);
    }

    fn remove(&self, ui: &AppWindow, id: Option<u64>) {
        {
            let mut c = self.center.borrow_mut();
            match id {
                Some(id) => c.items.retain(|t| t.id != id),
                None => {
                    c.items.pop();
                }
            }
        }
        self.sync_ui(ui);
    }

    /// 点击 Toast 动作：移除该条并返回动作类型（无动作返回 0）。
    fn take_action(&self, ui: &AppWindow, id: Option<u64>) -> i32 {
        let action_kind = {
            let mut c = self.center.borrow_mut();
            let idx = match id {
                Some(id) => c.items.iter().position(|t| t.id == id),
                None => c.items.len().checked_sub(1),
            };
            match idx {
                Some(i) if !c.items[i].action_label.is_empty() => {
                    let kind = c.items[i].action_kind;
                    c.items.remove(i);
                    kind
                }
                Some(i) => {
                    c.items.remove(i);
                    0
                }
                None => 0,
            }
        };
        self.sync_ui(ui);
        action_kind
    }

    fn clear_activities(&self, ui: &AppWindow) {
        self.center.borrow_mut().activities.clear();
        self.sync_ui(ui);
    }

    fn activity_count(&self) -> usize {
        self.center.borrow().activities.len()
    }

    fn toast_count(&self) -> usize {
        self.center.borrow().items.len()
    }

    fn activity_line(a: &ActivityRecord) -> String {
        format!(
            "[{}] {}{} {}",
            a.stamp,
            if a.kind == 1 { "ERROR" } else { "INFO" },
            a.sid
                .as_deref()
                .map(|s| format!(" sid={s}"))
                .unwrap_or_default(),
            a.text
        )
    }

    fn activities_text(&self) -> String {
        let c = self.center.borrow();
        c.activities
            .iter()
            .map(Self::activity_line)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn activity_text_by_id(&self, id: u64) -> Option<String> {
        let c = self.center.borrow();
        c.activities
            .iter()
            .find(|a| a.id == id)
            .map(Self::activity_line)
    }
}

#[derive(Clone)]
pub(crate) struct FileEditorState {
    tab_id: Option<i32>,
    proto: Protocol,
    sid: Option<String>,
    path: String,
    name: String,
    content: String,
    saved_content: String,
    /// 非 text 查看类型为 true：隐藏文本保存/已保存徽标。
    binary: bool,
    size: u64,
    loading: bool,
    saving: bool,
    load_token: u64,
    save_token: u64,
    error: Option<String>,
    // ── 多模态查看状态（service.preview::inspect_file）──────────────────
    kind: String,
    mime: String,
    editable: bool,
    preview_image: Option<slint::Image>,
    archive_format: String,
    archive_entries: Vec<ArchiveEntryDto>,
    archive_dir: String,
    nested_path: Vec<String>,
    view_mode: i32,
    render_content: String,
    highlight_content: String,
    preview_markdown: bool,
    find_open: bool,
    find_text: String,
    find_result: String,
    find_matches: Vec<usize>,
    find_index: usize,
    // 彩色高亮的 JSON 树 / 图片查看器 / 压缩包检索状态
    json_tree: bool,
    json_expanded: HashSet<String>,
    json_query: String,
    image_zoom: f32,
    image_rotation: i32,
    image_bg: i32,
    image_one_to_one: bool,
    image_natural: (u32, u32),
    image_pan: (f32, f32),
    archive_query: String,
    csv_preview: bool,
    hex_truncated: bool,
    /// 当前活动文件（含嵌套条目）的扩展名与语言标签。
    lang: String,
    /// 可编辑/只读 SVG 同时保留源码与可渲染预览。
    svg_preview: bool,
    /// 压缩包条目列表被截断（前 2000 项）。
    archive_truncated: bool,
    /// 文本内容被截断（大文件只读预览）。
    text_truncated: bool,
}

#[derive(Clone)]
struct McpInfoState {
    version: String,
    exe_path: String,
    transport: String,
    running: bool,
    tools_count: i32,
    tools_text: String,
    auth_note: String,
    allow_flags: String,
    audit_log_path: String,
}

#[derive(Clone)]
struct McpEditorState {
    original_id: Option<String>,
    id: String,
    name: String,
    command: String,
    args: String,
    env: String,
    enabled: bool,
    auto_start: bool,
    /// 资源范围编辑（对应 McpServerConfig.scope）。
    limit_scope: bool,
    scope_hosts: String,
    scope_tools: String,
    scope_denied: String,
    scope_max_risk: i32,
}

#[derive(Clone, Default)]
struct ExtraUiState {
    gfx_error: String,
    rdp_share_confirm: String,
    mcp_editor: Option<McpEditorState>,
    mcp_editor_error: String,
    mcp_error: String,
    mcp_status: HashMap<String, String>,
    mcp_tools: HashMap<String, Vec<(String, String)>>,
    mcp_tools_expanded: HashSet<String>,
    mcp_busy: HashSet<String>,
    mcp_client_kind: i32,
    /// 客户端配置模板模式：0 = 内置 HTTP，1 = 独立 stdio。
    mcp_config_mode: i32,
    /// 手动调用工具表单与结果。
    mcp_call_server: String,
    mcp_call_tool: String,
    mcp_call_args: String,
    mcp_call_result: String,
    mcp_calling: bool,
    mcp_call_token: u64,
    /// 当前手动调用解析后的参数（等待确认后重放）。
    mcp_call_pending_args: Option<serde_json::Value>,
    mcp_info: Option<McpInfoState>,
    http_status: Option<McpHttpStatusView>,
    http_busy: bool,
    http_error: String,
    http_visible_token: Option<String>,
    audit_tail: Vec<String>,
    /// MCP 授权范围“已有连接”筛选词。
    mcp_scope_query: String,
    known_hosts_text: String,
    known_hosts_summary: String,
    known_hosts_conflicts: String,
    known_hosts_has_result: bool,
    known_hosts_has_conflicts: bool,
    known_hosts_error: String,
    known_hosts_source: Option<(Option<String>, Option<String>)>,
    vault_old_pass: String,
    vault_new_pass: String,
    vault_new_confirm: String,
    vault_export_pass: String,
    vault_change_error: String,
    vault_export_status: String,
    vault_aux_busy: bool,
    cleanup_confirm: String,
    about_update_status: String,
}

#[derive(Clone)]
struct PendingFileOp {
    tab_id: Option<i32>,
    refresh_dir: bool,
}

#[derive(Clone)]
struct PendingActionToast {
    text: String,
    action_label: String,
    action_kind: i32,
    ttl_ms: u64,
}

#[derive(Clone)]
enum PromptMode {
    NewGroup,
    RenameGroup(String),
    SetGroup {
        service_id: String,
        profile_name: String,
    },
    MoveToGroup {
        service_id: String,
        profile_name: String,
    },
    CopyToGroup {
        service_id: String,
    },
    SaveWorkspace,
    LoadWorkspace,
    FileMkdir {
        tab_id: i32,
        proto: Protocol,
        sid: Option<String>,
        dir: String,
    },
    FileNew {
        tab_id: i32,
        proto: Protocol,
        sid: Option<String>,
        dir: String,
    },
    FileRename {
        tab_id: i32,
        proto: Protocol,
        sid: Option<String>,
        from: String,
        dir: String,
        old_name: String,
    },
    EnableSudo {
        tab_id: i32,
        sid: String,
    },
    McpRevealToken,
}

/// 右键菜单项（内部状态，投影到 Slint MenuItem）。
#[derive(Clone)]
struct CtxEntry {
    id: String,
    label: String,
    hint: String,
    icon: &'static str,
    danger: bool,
    disabled: bool,
    reason: String,
    separator: bool,
}

impl CtxEntry {
    fn item(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            hint: String::new(),
            icon: "",
            danger: false,
            disabled: false,
            reason: String::new(),
            separator: false,
        }
    }
    fn hint(mut self, hint: &str) -> Self {
        self.hint = hint.into();
        self
    }
    fn icon(mut self, icon: &'static str) -> Self {
        self.icon = icon;
        self
    }
    fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
    fn disabled(mut self, reason: &str) -> Self {
        self.disabled = true;
        self.reason = reason.into();
        self
    }
    fn sep() -> Self {
        let mut e = Self::item("", "");
        e.separator = true;
        e
    }
}

struct CtxMenuState {
    entries: Vec<CtxEntry>,
    selected: Option<usize>,
    x: f32,
    y: f32,
    header_title: String,
    header_subtitle: String,
    header_icon: &'static str,
}

/// 处于撤销窗口内的已关闭标签（保留 Session/终端绑定，到期后真正关闭）。
struct ClosedTab {
    primary: Session,
    secondary: Vec<Session>,
    removed_keys: Vec<String>,
    restore_index: usize,
    deadline: Instant,
    /// Pending (pre-SessionReady) cancellation entries were already registered
    /// when the tab closed, so finalize must not register duplicates.
    pending_cancelled: bool,
}

#[derive(Clone)]
enum ConfirmAction {
    DeleteGroup(String),
    DeleteFile {
        tab_id: i32,
        proto: Protocol,
        sid: Option<String>,
        path: String,
        is_dir: bool,
    },
    DiscardFileEdit,
    CloseTabDiscardFileEdit {
        tab_id: i32,
    },
    QuitDiscardFileEdit,
    DetachedWindowDiscard {
        window_id: i32,
    },
    FtpDownloadResume {
        tab_id: i32,
        proto: Protocol,
        sid: Option<String>,
        remote_path: String,
        local_path: String,
    },
    CloseWindow,
    ImportProfiles {
        text: String,
    },
    DeleteConnection {
        service_id: String,
        name: String,
    },
    PasteMultiline {
        text: String,
    },
    McpCallTool {
        server: String,
        tool: String,
        args: serde_json::Value,
    },
    SmbEnableRam {
        sid: String,
    },
    /// 用户确认后：备份受保护的偏好原文件并显式重置为默认偏好。
    BackupResetPrefs,
}

pub struct Inner {
    pub(crate) backend: Arc<Backend>,
    toast_gen: Rc<ToastBus>,
    /// 活动中心面板是否展开。
    activity_open: bool,
    // home / service-backed model
    model: ConnectionModel,
    prefs: NativePreferences,
    prefs_dirty_since: Option<Instant>,
    /// A previous save attempt failed: keep the prefs dirty and do not auto-spam retries.
    prefs_save_failed: bool,
    /// Last native-preferences save error (shown in settings with a retry action).
    prefs_save_error: String,
    /// Main-window geometry persistence (window-state.json in data_dir).
    window_state: WindowState,
    /// Last known normal (non-maximized) window geometry in physical pixels.
    window_geom: Option<WindowGeometry>,
    /// Debounced window-state save timestamp.
    window_state_dirty_since: Option<Instant>,
    app_settings: AppSettings,
    workspaces: Vec<String>,
    // vault
    vault: VaultStatusDto,
    vault_busy: bool,
    /// In-flight async vault operation token (0 = none).
    vault_token: u64,
    // workspace
    pub(crate) sessions: Vec<Session>,
    pub(crate) active_sid: i32,
    next_tab_id: i32,
    next_pane_id: i32,
    pub(crate) page: i32,
    cancelled_pending: Vec<CancelledPending>,
    pub(crate) orphan_output: HashMap<String, Vec<u8>>,
    pub(crate) terminal_dirty: bool,
    pub(crate) terminal_mgr: TerminalManager,
    /// Native RDP/VNC frame surfaces, focus/input/clipboard state.
    pub(crate) graphics: crate::graphics::GraphicsManager,
    // settings dialog
    pub(crate) settings_saved: Settings,
    pub(crate) settings_draft: Settings,
    bg_filter: i32,
    /// 终端配色主题搜索词与明暗筛选（0 全部 / 1 深色 / 2 浅色）。
    term_theme_query: String,
    term_theme_filter: i32,
    pub(crate) settings_open: bool,
    settings_page: i32,
    scrollback_text: String,
    dialog_w: f32,
    dialog_h: f32,
    // editor
    pub(crate) editor_open: bool,
    editor_service_id: Option<String>,
    editor_original_fav: bool,
    editor_original_auth: String,
    /// 连接编辑器草稿：附加私钥 / 跳板机链（UI 模型双向同步，保存时落库）。
    editor_extra_keys: Vec<ExtraKeyDraft>,
    editor_jump_hosts: Vec<JumpHostDraft>,
    /// SSH 服务端修改对话框状态。
    server_mod_open: bool,
    server_mod_sid: Option<String>,
    server_mod_token: u64,
    server_mod_busy: bool,
    server_mod_confirming: Option<(String, Instant)>,
    server_mod_loaded: bool,
    server_mod_last: Option<(String, bool)>,
    /// 连接编辑器 Agent 身份列表加载状态。
    editor_agent_ids: Vec<AgentIdentityDto>,
    editor_agent_loading: bool,
    editor_agent_error: String,
    editor_agent_token: u64,
    /// 当前连接编辑器的测试连接 token（0 = 无进行中请求）。
    editor_test_token: u64,
    /// 发起测试时的表单关键字段指纹；完成时不一致则忽略迟到结果。
    editor_test_sig: String,
    // prompt / confirm
    pub(crate) prompt_open: bool,
    prompt_mode: Option<PromptMode>,
    pub(crate) confirm_open: bool,
    confirm_action: Option<ConfirmAction>,
    // file operations / editor / transfers
    pending_file_ops: HashMap<u64, PendingFileOp>,
    pub(crate) file_editor: Option<FileEditorState>,
    pub(crate) file_editor_open: bool,
    transfers: Vec<TransferRecord>,
    transfers_dirty: bool,
    transfers_last_poll: Instant,
    /// 上次把传输进度投影到文件行/底栏的时间（节流，避免进度风暴卡顿）。
    transfers_last_ui: Instant,
    /// Service sid currently watched for metrics (`set_metrics_watch`).
    metrics_watched: Option<String>,
    /// True while an AI input / forward form field in the right panel has focus.
    pub(crate) right_panel_input_focused: bool,
    /// Agent forwarding switch (persisted in service store; applies to new SSH sessions).
    agent_forwarding: bool,
    /// 全局会话录像开关与状态文本（服务持久化，默认关闭）。
    recording_enabled: bool,
    recording_status: String,
    recording_status_at: Option<Instant>,
    forwards_dirty: bool,
    forwards_last_poll: Instant,
    // AI settings dialog form + async test state
    ai_saved: backend::AiFormState,
    ai_draft: backend::AiFormState,
    ai_test_busy: bool,
    ai_test_status: String,
    ai_probe_token: u64,
    /// 最近一次「获取模型」返回的模型列表（切换供应商时清空）。
    ai_fetched_models: Vec<String>,
    // Graphics / logging / cleanup / MCP / MCP HTTP settings draft + runtime UI state
    extra_saved: ExtraFormState,
    extra_draft: ExtraFormState,
    extra_ui: ExtraUiState,
    // 在线更新状态
    update_result: Option<crate::updater::UpdateCheckResult>,
    update_progress: Option<crate::updater::UpdateProgressEvent>,
    update_checking: bool,
    update_check_silent: bool,
    update_updating: bool,
    update_error: String,
    update_modal_open: bool,
    update_banner_dismissed: bool,
    update_download_token: u64,
    smb_ram_busy: bool,
    smb_ram_label: String,
    /// 终端 Zmodem/trzsz 检测提示（由 process_backend_events 转成 Toast）。
    pub(crate) pending_zmodem_notices: Vec<String>,

    /// 标签圆点（后台输出/等待输入）变化，需要刷新 TabItem 模型。
    pub(crate) tabs_dirty: bool,
    /// 截图视图用：文件查看完成后自动展开 JSON 树（仅 --view 设置）。
    auto_json_tree: bool,
    /// 最近一次 JSON 树复制的文本（自测断言）。
    last_json_copy: Option<String>,
    os_drag_active: bool,
    os_drop_pos: Option<(f32, f32)>,
    pending_os_drop: Vec<std::path::PathBuf>,
    /// 系统拖入命中的文件行索引（-2 无 / -1 根 / >=0 文件项索引）。
    os_drop_target_row: i32,
    /// 系统拖入将在松开时写入的目标目录（由行命中/当前目录确定）。
    os_drop_target_dir: String,
    /// 悬停展开状态：当前悬停目录行及开始时间（约 550ms 后展开）。
    os_drop_hover_row: i32,
    os_drop_hover_since: Option<Instant>,
    os_drop_hover_done_row: i32,
    /// 上次系统拖入命中文件面板（面板外松开应取消）。
    os_drop_in_panel: bool,
    /// SessionReady 之前到达的认证报告（按 service sid 暂存，绑定后应用）。
    pending_auth_reports: HashMap<String, String>,
    /// 带动作标签的待显示 Toast（例如 RDP 接收文件后“打开目录”）。
    pending_action_toasts: Vec<PendingActionToast>,
    // cleanup 确认 / 快捷键 / 活动中心状态
    pub(crate) recording_shortcut: Option<&'static str>,
    pub(crate) shortcuts_help_open: bool,
    /// 通用右键上下文菜单状态。
    ctx_menu: Option<CtxMenuState>,
    /// 终端视图上报的右键位置（待下一轮 tick 打开菜单）。
    pub(crate) pending_term_ctx_menu: Option<(f32, f32)>,
    /// 右键菜单动作延后到借出结束后通过 Slint 回调重放（避免 RefCell 重入借用）。
    pending_ui_action: Option<Box<dyn FnOnce(&AppWindow)>>,
    /// 当前 Toast 附带动作（0 无 / 1 撤销关闭标签）。
    toast_action_kind: i32,
    /// 首页键盘导航焦点连接 id（-1 无焦点）。
    home_focus_id: i32,
    /// 最近一次标签点击（用于跨模型重建稳定识别双击标签返回连接管理）。
    last_tab_click: Option<(Instant, i32)>,
    /// 文件面板是否持有键盘焦点（点击文件行/路径过滤框后置位，点终端/其它区域清除）。
    pub(crate) file_panel_focused: bool,
    /// 应用内文件剪贴板（记录远端项目或本机回退项；本机项目同时写入系统 CF_HDROP）。
    pub(crate) file_clip: Option<FileClipboardItem>,
    /// Slint 输入框焦点标记（首页搜索 / 文件面板路径与过滤框），用于快捷键分档。
    home_search_focused: bool,
    pub(crate) file_panel_input_focused: bool,
    file_path_input_focused: bool,
    /// 自测用：关闭「新建保存后立即连接」以单独覆盖 CRUD 流程（默认 false = 真实行为）。
    suppress_save_connect_for_test: bool,
    /// 关闭标签的 8 秒撤销窗口（保留 Session/终端绑定，到期才真正关闭服务会话）。
    closed_tabs: VecDeque<ClosedTab>,
    // command palette / close policy test hooks
    pub(crate) command_open: bool,
    command_query: String,
    command_selected: usize,
    command_filtered: Vec<CommandRef>,
    /// 命令面板当前滚动偏移（用于选中项滚动入视野的可见性判断）。
    command_scroll: f32,
    command_focus_seq: i32,
    quit_suppressed_for_test: bool,
    quit_requested_for_test: bool,
    // startup notice (e.g. preference import result)
    startup_notice: Option<String>,
    /// Non-zero when this controller belongs to a detached top-level window.
    pub(crate) detached_window_id: Option<i32>,
    /// 最近一次应用的跨窗口设置广播版本号。
    settings_sync_rev: u64,
}

#[derive(Clone)]
struct SettingsBroadcast {
    rev: u64,
    settings: Settings,
    ai: backend::AiFormState,
    extra: ExtraFormState,
}

impl Inner {
    pub(crate) fn active_index(&self) -> Option<usize> {
        self.sessions.iter().position(|s| {
            s.id == self.active_sid && !s.pane_secondary && s.detached_window.is_none()
        })
    }

    pub(crate) fn top_level_session_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| !s.pane_secondary && s.detached_window.is_none())
            .count()
    }

    /// 首次启动强制主口令弹窗是否仍显示（mode=vault 且未初始化）。
    pub(crate) fn vault_mode_is_uninitialized(&self) -> bool {
        self.vault.mode == "vault" && !self.vault.initialized
    }

    pub(crate) fn active_leaf_id(&self) -> Option<i32> {
        let idx = self.active_index()?;
        self.sessions[idx].panes.as_ref().map(|p| p.active_leaf)
    }

    /// Ordered visible leaves of the active tab as (leaf_id, session_index).
    pub(crate) fn visible_leaf_bindings(&self) -> Vec<(i32, Option<usize>)> {
        let Some(idx) = self.active_index() else {
            return Vec::new();
        };
        let Some(panes) = self.sessions[idx].panes.as_ref() else {
            return Vec::new();
        };
        panes
            .root
            .ordered_leaves()
            .into_iter()
            .map(|(leaf_id, sid)| {
                let session_idx = sid.and_then(|id| self.sessions.iter().position(|s| s.id == id));
                (leaf_id, session_idx)
            })
            .collect()
    }

    pub(crate) fn active_leaf_binding(&self) -> Option<(i32, Option<usize>)> {
        let leaf_id = self.active_leaf_id()?;
        self.visible_leaf_bindings()
            .into_iter()
            .find(|(id, _)| *id == leaf_id)
    }

    pub(crate) fn leaf_binding_by_id(&self, leaf_id: i32) -> Option<(i32, Option<usize>)> {
        self.visible_leaf_bindings()
            .into_iter()
            .find(|(id, _)| *id == leaf_id)
    }

    /// Legacy slot index (ordered leaf index) owning keyboard focus.
    pub(crate) fn active_pane_slot(&self) -> usize {
        let Some(leaf_id) = self.active_leaf_id() else {
            return 0;
        };
        self.visible_leaf_bindings()
            .iter()
            .position(|(id, _)| *id == leaf_id)
            .unwrap_or(0)
    }

    /// Live session index focused in the active tab. Returns `None` when the
    /// focused leaf is empty or no tab is active.
    pub(crate) fn active_pane_index(&self) -> Option<usize> {
        self.active_leaf_binding().and_then(|(_, idx)| idx)
    }

    /// True when `idx` is the focused visible leaf session of the active tab.
    pub(crate) fn is_focused_visible_session(&self, idx: usize) -> bool {
        self.page == 1 && self.active_pane_index() == Some(idx)
    }

    /// Settings currently driving the visuals (draft while the dialog previews).
    fn active_settings(&self) -> &Settings {
        if self.settings_open {
            &self.settings_draft
        } else {
            &self.settings_saved
        }
    }

    fn is_dirty(&self) -> bool {
        self.settings_draft != self.settings_saved
            || self.ai_draft != self.ai_saved
            || self.extra_draft != self.extra_saved
    }
}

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
            if st.page == 1 {
                st.page = 0;
                st.right_panel_input_focused = false;
                terminal::clear_focus(st);
                push_home(ui, st);
                push_workspace(ui, st);
            }
        }
        "open-settings" => open_settings(ui, st, 4),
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
            if st.detached_window_id.is_some() {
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

// ── theme application (Slint global `Theme`) ──────────────────────────────

fn apply_theme(ui: &AppWindow, settings: &Settings) {
    let bg = get_background(&settings.background);
    let accent = get_accent(&settings.accent);
    let term = resolve_term_theme(&settings.term_theme, bg.light);
    let theme = ui.global::<Theme>();

    theme.set_bg(parse_hex(bg.bg));
    theme.set_panel(parse_hex(bg.panel));
    theme.set_raised(parse_hex(bg.raised));
    theme.set_input(parse_hex(bg.input));
    theme.set_line(parse_hex(bg.line));
    theme.set_linehi(parse_hex(bg.linehi));
    theme.set_txt1(parse_hex(bg.txt1));
    theme.set_txt2(parse_hex(bg.txt2));
    theme.set_txt3(parse_hex(bg.txt3));
    theme.set_ok(parse_hex(bg.ok));
    theme.set_warn(parse_hex(bg.warn));
    theme.set_danger(parse_hex(bg.danger));
    theme.set_onterm(parse_hex(bg.onterm));

    let ac = parse_hex(accent.accent);
    theme.set_accent(ac);
    theme.set_accent_bright(mix_white(ac, 0.12));
    theme.set_accent_dim(with_alpha(ac, if bg.light { 0.12 } else { 0.14 }));
    theme.set_on_accent(parse_hex(accent.on_accent));
    theme.set_light(bg.light);

    if bg.light {
        theme.set_icon_blue(parse_hex("#1d4ed8"));
        theme.set_icon_orange(parse_hex("#c2410c"));
        theme.set_icon_purple(parse_hex("#6d28d9"));
        theme.set_icon_pink(parse_hex("#be185d"));
    } else {
        theme.set_icon_blue(parse_hex("#6cb2f0"));
        theme.set_icon_orange(parse_hex("#fb923c"));
        theme.set_icon_purple(parse_hex("#c39be8"));
        theme.set_icon_pink(parse_hex("#f472b6"));
    }

    theme.set_term_bg(parse_hex(term.bg));
    theme.set_term_fg(parse_hex(term.fg));
    theme.set_term_cursor(parse_hex(term.cursor));
    theme.set_term_dark(term.dark);

    let font_scale = settings.ui_font as f32 / 13.0;
    let zoom = settings.ui_scale as f32 / 100.0;
    theme.set_font_scale(font_scale);
    theme.set_zoom(zoom);
    theme.set_text_scale((font_scale * zoom).clamp(0.72, 1.9));
    theme.set_layout_scale(zoom.clamp(0.75, 1.5));
    theme.set_compact(settings.compact);

    theme.set_term_font_size(settings.term_font_size as f32);
    theme.set_term_line_height(settings.term_line_height as f32 / 100.0);
    let family = if settings.term_font.trim().is_empty() {
        DEFAULT_TERM_FONT.to_string()
    } else {
        settings.term_font.trim().to_string()
    };
    theme.set_term_font_family(family.into());
    theme.set_cursor_style(settings.term_cursor.clone().into());
    theme.set_ui_font_family(UI_FONT_FAMILY.into());
    // 原版 .jsh-overlay：color-mix(#03070b 66%, transparent) + blur(8px) saturate(1.1)
    theme.set_scrim(Color::from_argb_u8(168, 3, 7, 11));
    theme.set_theme_name(format!("{} · {}", bg.name, accent.name).into());
}

// ── projection: home ──────────────────────────────────────────────────────

fn to_list_row(r: &crate::model::Row, privacy: bool) -> ListRow {
    ListRow {
        kind: if r.kind == crate::model::RowKind::Section {
            0
        } else {
            1
        },
        id: r.id,
        name: r.name.clone().into(),
        protocol: r.protocol.as_str().into(),
        address: r.address.clone().into(),
        username: r.username.clone().into(),
        auth: r.auth.clone().into(),
        group: r.group.clone().into(),
        domain: r.domain.clone().into(),
        os: r.os.as_str().into(),
        fav: r.fav,
        privacy,
        section_count: r.section_count,
    }
}

fn push_home(ui: &AppWindow, st: &Inner) {
    ui.set_home_focused_id(st.home_focus_id);
    let privacy_map: std::collections::HashMap<String, bool> = st
        .backend
        .service()
        .list_profiles()
        .into_iter()
        .map(|p| (p.id, p.privacy))
        .collect();
    let rows: Vec<ListRow> = st
        .model
        .rows()
        .iter()
        .map(|r| {
            let privacy = if r.kind == crate::model::RowKind::Card {
                st.model
                    .find(r.id)
                    .and_then(|c| privacy_map.get(&c.service_id).copied())
                    .unwrap_or(false)
            } else {
                false
            };
            to_list_row(r, privacy)
        })
        .collect();
    ui.set_rows(model(rows));

    let group_rows = st.model.group_rows();
    let builtin_groups: Vec<GroupItem> = group_rows
        .iter()
        .filter(|g| g.builtin)
        .map(|g| GroupItem {
            key: g.key.clone().into(),
            name: g.name.clone().into(),
            count: g.count as i32,
            builtin: true,
            active: g.active,
        })
        .collect();
    let custom_groups: Vec<GroupItem> = group_rows
        .iter()
        .filter(|g| !g.builtin)
        .map(|g| GroupItem {
            key: g.key.clone().into(),
            name: g.name.clone().into(),
            count: g.count as i32,
            builtin: false,
            active: g.active,
        })
        .collect();
    ui.set_groups(model(builtin_groups));
    ui.set_custom_groups(model(custom_groups));
    ui.set_workspaces(model(
        st.workspaces
            .iter()
            .map(|w| SharedString::from(w.as_str()))
            .collect(),
    ));

    let counts: Vec<i32> = st.model.proto_counts().iter().map(|c| *c as i32).collect();
    ui.set_proto_counts(model(counts));
    ui.set_proto_tab(st.model.proto_tab as i32);
    ui.set_sort_mode(match st.model.sort_mode {
        crate::model::SortMode::Protocol => 0,
        crate::model::SortMode::Name => 1,
        crate::model::SortMode::Recent => 2,
    });
    ui.set_list_compact(st.model.list_compact);
    ui.set_current_group_name(st.model.current_group_name().into());
    ui.set_result_count(st.model.filtered().len() as i32);
    ui.set_has_any(!st.model.connections.is_empty());
    ui.set_page(st.page);
    ui.set_session_count(st.top_level_session_count() as i32);
    ui.set_status_left(compute_status_left(st).into());
}

/// 计算底栏左侧真实状态文案（不再硬编码"已连接"）：
/// 区分当前活动会话的真实阶段，并在有后台连接中会话时附带连接中数量。
fn compute_status_left(st: &Inner) -> String {
    let connecting_count = st
        .sessions
        .iter()
        .filter(|s| s.phase == Phase::Connecting)
        .count();
    let active_phase = if st.page == 1 {
        st.active_index().map(|i| st.sessions[i].phase)
    } else {
        None
    };
    let base = match active_phase {
        Some(Phase::Connecting) => "连接中",
        Some(Phase::Ready) => "已连接",
        Some(Phase::Failed) => "连接失败",
        Some(Phase::Disconnected) => "已断开",
        None => "就绪",
    };
    if connecting_count > 0 {
        if active_phase == Some(Phase::Connecting) {
            if connecting_count > 1 {
                format!("{base} · 共 {connecting_count} 个连接中")
            } else {
                base.to_string()
            }
        } else {
            format!("{base} · {connecting_count} 个连接中")
        }
    } else {
        base.to_string()
    }
}

/// Reload connections + groups from the shared service and refresh the home page.
fn reload_home(ui: &AppWindow, st: &mut Inner) {
    let backend = st.backend.clone();
    let service = backend.service();
    let profiles = service.list_profiles();
    let conns: Vec<Connection> = profiles
        .iter()
        .map(backend::connection_from_profile)
        .collect();
    let service_groups = service.list_groups();
    let combined = backend::combined_groups(&st.prefs, &service_groups);
    st.model.replace_from_service(conns, combined);
    push_home(ui, st);
}

// ── projection: workspace ─────────────────────────────────────────────────

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

fn local_entries(backend: &Backend, path: &str) -> Result<Vec<FileItem>, String> {
    let service = backend.service();
    let raw = if path == "@drives" || path.is_empty() {
        service.list_local_drives()?
    } else {
        service.read_local_dir(path)?
    };
    let mut items = Vec::with_capacity(raw.len());
    for v in raw {
        let name = v
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let is_dir = v.get("isDir").and_then(|x| x.as_bool()).unwrap_or(false);
        let size = v.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
        let item_path = v
            .get("path")
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| join_path(path, &name));
        items.push(FileItem {
            name,
            path: item_path,
            is_dir,
            size,
        });
    }
    Ok(items)
}

fn join_path(dir: &str, name: &str) -> String {
    if dir == "@drives" {
        return name.to_string();
    }
    if dir.ends_with('\\') || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn dir_entry_to_item(e: DirEntryItem) -> FileItem {
    FileItem {
        name: e.name,
        path: e.path,
        is_dir: e.is_dir,
        size: e.size,
    }
}

/// 把目录树缓存按当前展开集合压平成可索引的行列表（索引与回调/选中一致）。
/// 目录排序/隐藏文件过滤（目录恒置顶；0 名称升序 / 1 名称降序 / 2 大小降序 / 3 大小升序）。
fn sort_file_items(items: &mut Vec<FileItem>, show_hidden: bool, sort_mode: i32) {
    if !show_hidden {
        items.retain(|f| !f.name.starts_with('.'));
    }
    items.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            let name_cmp = a.name.to_lowercase().cmp(&b.name.to_lowercase());
            match sort_mode {
                1 => name_cmp.reverse(),
                2 => b.size.cmp(&a.size).then_with(|| name_cmp),
                3 => a.size.cmp(&b.size).then_with(|| name_cmp),
                _ => name_cmp,
            }
        })
    });
}

fn sorted_children(s: &Session, dir: &str) -> Vec<FileItem> {
    let mut items = s.tree_children.get(dir).cloned().unwrap_or_default();
    sort_file_items(&mut items, s.file_show_hidden, s.file_sort_mode);
    items
}

fn flatten_tree_files(s: &mut Session) {
    let expanded = &s.tree_expanded;
    let show_hidden = s.file_show_hidden;
    let sort_mode = s.file_sort_mode;
    let root = s.file_path.clone();
    let mut flat = Vec::new();
    let mut depths = HashMap::new();
    fn walk(
        s: &Session,
        dir: &str,
        depth: usize,
        expanded: &HashSet<String>,
        show_hidden: bool,
        sort_mode: i32,
        flat: &mut Vec<FileItem>,
        depths: &mut HashMap<String, usize>,
    ) {
        let mut items = sorted_children(s, dir);
        let _ = show_hidden;
        let _ = sort_mode;
        for item in items.drain(..) {
            depths.insert(item.path.clone(), depth);
            let is_dir = item.is_dir;
            let path = item.path.clone();
            flat.push(item);
            if is_dir && expanded.contains(&path) {
                walk(
                    s,
                    &path,
                    depth + 1,
                    expanded,
                    show_hidden,
                    sort_mode,
                    flat,
                    depths,
                );
            }
        }
    }
    walk(
        s,
        &root,
        1,
        expanded,
        show_hidden,
        sort_mode,
        &mut flat,
        &mut depths,
    );
    s.files = flat;
    s.tree_depths = depths;
}

/// 按当前视图模式（树 / 扁平）从目录缓存重建 `s.files`。
fn rebuild_tree_files(s: &mut Session) {
    if s.file_view_tree {
        flatten_tree_files(s);
    } else {
        let root = s.file_path.clone();
        s.files = sorted_children(s, &root);
        s.tree_depths.clear();
    }
}

/// 目录树过滤：把包含匹配项的祖先目录自动展开，使扁平索引仍覆盖所有命中行。
fn expand_ancestors_for_filter(s: &mut Session) {
    if !s.file_view_tree {
        return;
    }
    let filter = s.file_filter.trim().to_lowercase();
    if filter.is_empty() {
        return;
    }
    let all: Vec<FileItem> = s.tree_children.values().flatten().cloned().collect();
    let root = s.file_path.clone();
    for item in all {
        if !item.name.to_lowercase().contains(&filter) {
            continue;
        }
        let mut p = item.path.clone();
        for _ in 0..64 {
            if p == root || p.is_empty() {
                break;
            }
            let parent = parent_path(s.protocol, &p);
            if parent == p {
                break;
            }
            if s.tree_children.contains_key(&parent) {
                s.tree_expanded.insert(parent.clone());
            }
            p = parent;
        }
    }
}

/// 展开/折叠目录树中的一个目录节点；未缓存时懒加载子项（Local 同步，远端异步）。
fn toggle_tree_expand(ui: &AppWindow, st: &mut Inner, idx: usize, path: &str) {
    let expanded = st.sessions[idx].tree_expanded.contains(path);
    if expanded {
        st.sessions[idx].tree_expanded.remove(path);
        rebuild_tree_files(&mut st.sessions[idx]);
        push_file_panel(ui, st);
        return;
    }
    st.sessions[idx].tree_expanded.insert(path.to_string());
    st.sessions[idx].tree_errors.remove(path);
    if st.sessions[idx].tree_children.contains_key(path) {
        rebuild_tree_files(&mut st.sessions[idx]);
        push_file_panel(ui, st);
        return;
    }
    let proto = st.sessions[idx].protocol;
    let backend = st.backend.clone();
    if proto == Protocol::Local {
        match local_entries(&backend, path) {
            Ok(items) => {
                st.sessions[idx]
                    .tree_children
                    .insert(path.to_string(), items);
                rebuild_tree_files(&mut st.sessions[idx]);
                push_file_panel(ui, st);
            }
            Err(e) => {
                st.sessions[idx].tree_expanded.remove(path);
                st.sessions[idx]
                    .tree_errors
                    .insert(path.to_string(), e.clone());
                st.sessions[idx]
                    .tree_children
                    .insert(path.to_string(), Vec::new());
                rebuild_tree_files(&mut st.sessions[idx]);
                push_file_panel(ui, st);
                notify(ui, &st.toast_gen, format!("展开目录失败：{e}"));
            }
        }
        return;
    }
    if st.sessions[idx].tree_loading.contains(path) {
        return;
    }
    let Some(sid) = st.sessions[idx].service_sid.clone() else {
        st.sessions[idx].tree_expanded.remove(path);
        notify(ui, &st.toast_gen, "会话尚未就绪，无法列出目录");
        return;
    };
    let token = backend.next_token();
    st.sessions[idx]
        .tree_pending
        .insert(token, path.to_string());
    st.sessions[idx].tree_loading.insert(path.to_string());
    backend.spawn_list_dir(sid, path.to_string(), token, proto);
    push_file_panel(ui, st);
}

fn path_basename(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
}

/// 文件行关联的传输任务摘要：优先进行中/排队/暂停/失败，其次最近完成。
fn file_transfer_badge(name: &str, transfers: &[TransferRecord]) -> Option<(String, f32, i32)> {
    let rank = |state: &str| match state {
        "running" => 0,
        "queued" => 1,
        "paused" => 2,
        "failed" => 3,
        "cancelled" => 4,
        "completed" => 5,
        _ => 6,
    };
    let mut best: Option<&TransferRecord> = None;
    for r in transfers {
        let matched = r.name == name
            || path_basename(&r.local) == name
            || path_basename(&r.remote) == name;
        if !matched {
            continue;
        }
        match best {
            None => best = Some(r),
            Some(cur) => {
                let (nr, cr) = (rank(&r.state), rank(&cur.state));
                if nr < cr || (nr == cr && r.updated_at >= cur.updated_at) {
                    best = Some(r);
                }
            }
        }
    }
    let r = best?;
    let kind = transfer_state_kind(&r.state);
    let percent = if r.total > 0 {
        ((r.done.min(r.total) as f64) / (r.total as f64) * 100.0) as f32
    } else if kind == 3 {
        100.0
    } else {
        0.0
    };
    let dir = if r.direction == "upload" { "↑" } else { "↓" };
    Some((
        format!("{dir} {}", transfer_state_label(kind)),
        percent,
        kind,
    ))
}

/// 底栏传输摘要：最多 3 项 + 其余数量；没有任务时返回空串。
fn build_transfer_bar(transfers: &[TransferRecord]) -> String {
    if transfers.is_empty() {
        return String::new();
    }
    let rank = |state: &str| match state {
        "running" => 0,
        "queued" => 1,
        "paused" => 2,
        "failed" => 3,
        "cancelled" => 4,
        "completed" => 5,
        _ => 6,
    };
    let mut recs: Vec<&TransferRecord> = transfers.iter().collect();
    recs.sort_by_key(|r| (rank(&r.state), std::cmp::Reverse(r.updated_at)));
    let total = recs.len();
    let parts: Vec<String> = recs
        .into_iter()
        .take(3)
        .map(|r| {
            let kind = transfer_state_kind(&r.state);
            let pct = if r.total > 0 {
                ((r.done.min(r.total) as f64) / (r.total as f64) * 100.0) as f32
            } else if kind == 3 {
                100.0
            } else {
                0.0
            };
            if kind == 1 || kind == 2 || kind == 0 {
                format!("{} {} {}%", r.name, transfer_state_label(kind), pct.round() as i32)
            } else {
                format!("{} {}", r.name, transfer_state_label(kind))
            }
        })
        .collect();
    let mut out = parts.join(" · ");
    if total > 3 {
        out.push_str(&format!(" +{}", total - 3));
    }
    out
}

fn build_files(s: &Session, transfers: &[TransferRecord]) -> (Vec<FileRow>, String) {
    let filter = s.file_filter.trim().to_lowercase();
    let busy = s.files_loading && s.files.is_empty();
    let failed = s.file_error.is_some();
    if busy || failed {
        return (
            Vec::new(),
            if s.file_view_tree {
                "目录树 · 0 项".to_string()
            } else {
                "列表 · 0 项".to_string()
            },
        );
    }
    // 树视图的过滤集合：命中项 + 其祖先目录（祖先已由 expand_ancestors_for_filter 展开）。
    let keep: Option<HashSet<String>> = if filter.is_empty() {
        None
    } else if s.file_view_tree {
        let mut set = HashSet::new();
        let root = s.file_path.clone();
        for f in &s.files {
            if f.name.to_lowercase().contains(&filter) {
                let mut p = f.path.clone();
                for _ in 0..64 {
                    set.insert(p.clone());
                    if p == root {
                        break;
                    }
                    let parent = parent_path(s.protocol, &p);
                    if parent == p || parent.is_empty() {
                        break;
                    }
                    p = parent;
                }
            }
        }
        Some(set)
    } else {
        None
    };
    let mut rows = Vec::new();
    let mut count = 0usize;
    if s.file_view_tree {
        let root_label = if s.file_path == "@drives" || s.file_path.is_empty() {
            "此电脑".to_string()
        } else {
            s.file_path.clone()
        };
        let (root_icon, root_tone) = if s.file_path == "@drives" || s.file_path.is_empty() {
            ("hard-drive", 2)
        } else {
            classify_file_icon(&root_label, true, true)
        };
        rows.push(FileRow {
            index: -1,
            name: root_label.into(),
            is_dir: true,
            size: "".into(),
            depth: 0,
            selected: s.tree_selected == -1,
            expanded: true,
            icon: root_icon.into(),
            icon_tone: root_tone,
            has_task: false,
            task_label: "".into(),
            task_percent: 0.0,
            task_kind: 0,
        });
        count += 1;
    }
    for (idx, f) in s.files.iter().enumerate() {
        let matches = if let Some(set) = &keep {
            set.contains(&f.path)
        } else if filter.is_empty() {
            true
        } else {
            f.name.to_lowercase().contains(&filter)
        };
        if !matches {
            continue;
        }
        let task = file_transfer_badge(&f.name, transfers);
        let (has_task, task_label, task_percent, task_kind) = match task {
            Some((label, percent, kind)) => (true, label, percent, kind),
            None => (false, String::new(), 0.0, 0),
        };
        let expanded = s.file_view_tree && f.is_dir && s.tree_expanded.contains(&f.path);
        let (icon, icon_tone) = classify_file_icon(&f.name, f.is_dir, expanded);
        rows.push(FileRow {
            index: idx as i32,
            name: f.name.clone().into(),
            is_dir: f.is_dir,
            size: if f.is_dir {
                "".into()
            } else {
                format_size(f.size).into()
            },
            depth: if s.file_view_tree {
                s.tree_depths.get(&f.path).copied().unwrap_or(1) as i32
            } else {
                0
            },
            selected: s.tree_selected == idx as i32,
            expanded,
            icon: icon.into(),
            icon_tone,
            has_task,
            task_label: task_label.into(),
            task_percent,
            task_kind,
        });
        count += 1;
    }
    let label = if s.file_view_tree {
        format!("目录树 · {count} 项")
    } else {
        format!("列表 · {count} 项")
    };
    (rows, label)
}

/// 原地更新文件列表的选中高亮与底部提示，不替换 VecModel，确保 Slint 行的 TouchArea 不被重建，
/// 从而保证双击文件（SFTP / 本地 / FTP / SMB）能稳定触发 `double-clicked` 打开内置编辑器。
fn update_file_selection_in_place(
    ui: &AppWindow,
    st: &Inner,
    old_sel: i32,
    new_sel: i32,
) -> bool {
    let model_rc = ui.get_ws_files();
    let Some(vec_model) = model_rc.as_any().downcast_ref::<VecModel<FileRow>>() else {
        return false;
    };
    let len = vec_model.row_count();
    for pos in 0..len {
        if let Some(mut row) = vec_model.row_data(pos) {
            let want = row.index == new_sel;
            if row.selected != want && (row.index == old_sel || row.index == new_sel || row.selected) {
                row.selected = want;
                vec_model.set_row_data(pos, row);
            }
        }
    }
    if let Some(s) = st.active_index().map(|i| &st.sessions[i]) {
        ui.set_ws_file_hint(file_hint(s).into());
    }
    true
}

/// Project only the file-panel props (keeps the path/filter input bindings stable).
fn push_file_panel(ui: &AppWindow, st: &Inner) {
    let (rows, label, tree, loading, error, hint) = match st.active_index().map(|i| &st.sessions[i])
    {
        Some(s) => {
            let (rows, label) = build_files(s, &st.transfers);
            (
                rows,
                label,
                s.file_view_tree,
                s.files_loading,
                s.file_error.clone().unwrap_or_default(),
                file_hint(s),
            )
        }
        None => (
            Vec::new(),
            "目录树 · 0 项".to_string(),
            true,
            false,
            String::new(),
            "双击文件打开编辑器".to_string(),
        ),
    };
    ui.set_ws_files(model(rows));
    ui.set_ws_file_count_label(label.into());
    ui.set_ws_file_tree(tree);
    ui.set_ws_files_loading(loading);
    ui.set_ws_file_error(error.into());
    ui.set_ws_file_hint(hint.into());
    let (show_hidden, follow_cwd, sort_mode, crumbs) = match st.active_index().map(|i| &st.sessions[i]) {
        Some(s) => (s.file_show_hidden, s.file_follow_cwd, s.file_sort_mode, path_crumbs(s)),
        None => (true, true, 0, Vec::new()),
    };
    ui.set_ws_file_show_hidden(show_hidden);
    ui.set_ws_file_follow_cwd(follow_cwd);
    ui.set_ws_file_sort_mode(sort_mode);
    ui.set_ws_path_crumbs(model(crumbs));
    if let Some(s) = st.active_index().map(|i| &st.sessions[i]) {
        ui.set_ws_file_path(file_operation_target_dir(s).into());
    }
}

/// 生成路径面包屑（每段包含标签与跳转目标）。
fn path_crumbs(s: &Session) -> Vec<PathCrumb> {
    let mut out: Vec<PathCrumb> = Vec::new();
    let display = file_operation_target_dir(s);
    let path = display.trim();
    if path.is_empty() || path == "@drives" {
        return out;
    }
    if s.protocol == Protocol::Local {
        out.push(PathCrumb {
            label: "此电脑".into(),
            target: "@drives".into(),
        });
        let norm = path.replace('/', "\\");
        let trimmed = norm.trim_end_matches('\\');
        let mut acc = String::new();
        let chars: Vec<char> = trimmed.chars().collect();
        let mut start = 0usize;
        if chars.len() >= 2 && chars[1] == ':' {
            acc.push_str(&chars[0..2].iter().collect::<String>());
            out.push(PathCrumb {
                label: acc.clone().into(),
                target: format!("{acc}\\").into(),
            });
            start = 2;
        }
        for seg in trimmed[start..].split('\\').filter(|x| !x.is_empty()) {
            if !acc.ends_with('\\') {
                acc.push('\\');
            }
            acc.push_str(seg);
            out.push(PathCrumb {
                label: seg.to_string().into(),
                target: acc.clone().into(),
            });
        }
    } else {
        out.push(PathCrumb {
            label: "/".into(),
            target: "/".into(),
        });
        let mut acc = String::new();
        for seg in path.split('/').filter(|x| !x.is_empty()) {
            acc.push('/');
            acc.push_str(seg);
            out.push(PathCrumb {
                label: seg.to_string().into(),
                target: acc.clone().into(),
            });
        }
    }
    out
}

/// 打开当前选中文件/目录的属性弹框。
fn open_file_props(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    let Some(item) = selected_file(s) else {
        notify(ui, &st.toast_gen, "请先选择文件或目录");
        return;
    };
    let proto_label = match s.protocol {
        Protocol::Local => "本地文件系统",
        Protocol::Ftp => "FTP",
        Protocol::Smb => "SMB",
        Protocol::Ssh => "SFTP",
        other => other.as_str(),
    };
    ui.set_file_props_name(item.name.clone().into());
    ui.set_file_props_path(item.path.clone().into());
    ui.set_file_props_kind(if item.is_dir { "文件夹" } else { "文件" }.into());
    ui.set_file_props_size(
        if item.is_dir {
            String::new()
        } else {
            format!("{} ({} 字节)", format_size(item.size), item.size)
        }
        .into(),
    );
    ui.set_file_props_protocol(proto_label.into());
    ui.set_file_props_can_chmod(s.protocol == Protocol::Ssh);
    ui.set_file_props_perms(if item.is_dir { "0755" } else { "0644" }.into());
    ui.set_file_props_open(true);
}

// ── file panel / editor / transfer helpers ────────────────────────────────

fn line_count(content: &str) -> usize {
    content.split('\n').count().max(1)
}

fn gutter_for(content: &str) -> String {
    (1..=line_count(content))
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn selected_file(s: &Session) -> Option<&FileItem> {
    if s.tree_selected >= 0 {
        s.files.get(s.tree_selected as usize)
    } else {
        None
    }
}

/// 文件操作的「此处」目标目录（与旧版一致）：
/// 选中目录 → 该目录自身；选中文件 → 该文件父目录；空白/无选择 → 当前目录。
fn file_operation_target_dir(s: &Session) -> String {
    match selected_file(s) {
        Some(item) if item.is_dir => item.path.clone(),
        Some(item) => parent_path(s.protocol, &item.path),
        None => s.file_path.clone(),
    }
}

fn file_hint(s: &Session) -> String {
    if let Some(f) = selected_file(s) {
        format!("已选：{}", f.name)
    } else {
        "双击文件打开编辑器".to_string()
    }
}

fn join_service_entry(proto: Protocol, dir: &str, name: &str) -> String {
    match proto {
        Protocol::Local => {
            if dir.is_empty() || dir == "@drives" {
                name.to_string()
            } else {
                std::path::Path::new(dir)
                    .join(name)
                    .to_string_lossy()
                    .to_string()
            }
        }
        Protocol::Smb => {
            let d = dir.trim_matches('/');
            if d.is_empty() {
                name.to_string()
            } else {
                format!("{d}/{name}")
            }
        }
        _ => {
            let d = dir.trim_end_matches('/');
            if d.is_empty() {
                format!("/{name}")
            } else {
                format!("{d}/{name}")
            }
        }
    }
}

fn parent_path(proto: Protocol, path: &str) -> String {
    match proto {
        Protocol::Local => {
            if path.is_empty() || path == "@drives" {
                return "@drives".into();
            }
            let p = std::path::Path::new(path);
            match p.parent() {
                Some(par) if !par.as_os_str().is_empty() => par.to_string_lossy().to_string(),
                _ => "@drives".into(),
            }
        }
        Protocol::Smb => {
            let raw = path.trim_matches('/');
            if raw.is_empty() {
                return "/".into();
            }
            match raw.rsplit_once('/') {
                Some((parent, _)) if !parent.is_empty() => parent.to_string(),
                _ => "/".into(),
            }
        }
        _ => {
            let raw = path.trim_end_matches('/');
            if raw.is_empty() {
                return "/".into();
            }
            match raw.rsplit_once('/') {
                Some((parent, _)) if !parent.is_empty() => parent.to_string(),
                _ => "/".into(),
            }
        }
    }
}

fn validate_entry_name(raw: &str, label: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if name == "." || name == ".." {
        return Err("名称不能为 . 或 ..".into());
    }
    if name.contains('/') || name.contains('\\') || name.chars().any(|c| c.is_control()) {
        return Err("名称不能包含路径分隔符或控制字符".into());
    }
    Ok(name.to_string())
}

/// 将文本写入系统剪贴板（直接使用原生 Win32 / macOS / Linux 实现，零子进程闪烁）。
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    jsh_clipboard::write_text(text)
}

fn transfer_state_kind(state: &str) -> i32 {
    match state {
        "queued" => 0,
        "running" => 1,
        "paused" => 2,
        "completed" => 3,
        "failed" => 4,
        "cancelled" => 5,
        _ => 0,
    }
}

fn transfer_state_label(kind: i32) -> &'static str {
    match kind {
        0 => "排队中",
        1 => "传输中",
        2 => "已暂停",
        3 => "已完成",
        4 => "失败",
        5 => "已取消",
        _ => "未知",
    }
}

fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("剩余 {secs} 秒")
    } else if secs < 3600 {
        format!("剩余 {} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("剩余 {} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    }
}

fn transfer_group_of(state: &str) -> i32 {
    match state {
        "queued" | "running" => 0,
        "paused" => 1,
        _ => 2,
    }
}

fn transfer_group_label(group: i32) -> &'static str {
    match group {
        0 => "进行中",
        1 => "已暂停",
        _ => "历史",
    }
}

fn build_transfer_rows(transfers: &[TransferRecord]) -> (Vec<TransferRow>, String, bool) {
    let mut recs: Vec<&TransferRecord> = transfers.iter().collect();
    // 先按分组（进行中 / 已暂停 / 历史），组内按更新时间倒序。
    recs.sort_by_key(|r| {
        (
            transfer_group_of(&r.state),
            std::cmp::Reverse(r.updated_at),
            std::cmp::Reverse(r.id),
        )
    });
    let active = transfers
        .iter()
        .filter(|r| matches!(r.state.as_str(), "queued" | "running" | "paused"))
        .count();
    let finished = transfers.len().saturating_sub(active);
    let has_terminal = transfers
        .iter()
        .any(|r| matches!(r.state.as_str(), "completed" | "failed" | "cancelled"));
    let group_counts = [0usize, 0, 0];
    let mut counts = [0usize; 3];
    for r in transfers {
        counts[transfer_group_of(&r.state) as usize] += 1;
    }
    let _ = group_counts;
    let summary = format!("活跃 {active} · 已结束 {finished}");
    let mut prev_group: Option<i32> = None;
    let rows: Vec<TransferRow> = recs
        .into_iter()
        .map(|rec| {
            let kind = transfer_state_kind(&rec.state);
            let terminal = kind >= 3;
            let group = transfer_group_of(&rec.state);
            let show_group = prev_group != Some(group);
            prev_group = Some(group);
            let group_label = format!(
                "{}（{}）",
                transfer_group_label(group),
                counts[group as usize]
            );
            let proto_label = match rec.protocol.as_str() {
                "local" => "本地",
                "sftp" => "SFTP",
                "ftp" => "FTP",
                "smb" => "SMB",
                other => other,
            };
            let direction_label = match (rec.protocol.as_str(), rec.direction.as_str()) {
                ("local", _) => "本地复制",
                (_, "upload") => "上传",
                _ => "下载",
            };
            let mut subtitle = format!("{proto_label} · {direction_label}");
            if rec.resumable {
                subtitle.push_str(" · 可续传");
            } else if rec.protocol == "smb" {
                subtitle.push_str(" · 不可续传");
            }
            let percent = if rec.total > 0 {
                ((rec.done.min(rec.total) as f64) / (rec.total as f64) * 100.0) as f32
            } else if kind == 3 {
                100.0
            } else {
                0.0
            };
            let percent_label = format!("{:.0}%", percent);
            let done_label = format!(
                "{} / {}",
                format_size(rec.done.min(rec.total.max(rec.done))),
                format_size(rec.total)
            );
            let speed_label = if rec.speed > 0 {
                format!("{}/s", format_size(rec.speed))
            } else {
                "".to_string()
            };
            let eta_label = if !terminal {
                rec.eta.map(format_eta).unwrap_or_default()
            } else {
                String::new()
            };
            let paths_label = if rec.direction == "download" && rec.protocol != "local" {
                format!("{} → {}", rec.remote, rec.local)
            } else {
                format!("{} → {}", rec.local, rec.remote)
            };
            TransferRow {
                id: rec.id.min(i32::MAX as u64) as i32,
                name: rec.name.clone().into(),
                protocol: rec.protocol.clone().into(),
                direction: rec.direction.clone().into(),
                state_kind: kind,
                state_label: transfer_state_label(kind).into(),
                subtitle: subtitle.into(),
                percent,
                percent_label: percent_label.into(),
                done_label: done_label.into(),
                speed_label: speed_label.into(),
                eta_label: eta_label.into(),
                paths_label: paths_label.into(),
                error: rec.error.clone().unwrap_or_default().into(),
                resumable: rec.resumable,
                can_pause: !terminal && (rec.state == "running" || rec.state == "queued"),
                can_resume: rec.state == "paused",
                can_cancel: !terminal,
                can_retry: rec.state == "failed" || rec.state == "cancelled",
                terminal,
                group,
                group_label: group_label.into(),
                show_group,
            }
        })
        .collect();
    (rows, summary, has_terminal)
}

fn refresh_transfers(st: &mut Inner) {
    st.transfers = st.backend.service().list_transfers();
    st.transfers_dirty = false;
    st.transfers_last_poll = Instant::now();
}

fn push_transfers_ui(ui: &AppWindow, st: &Inner) {
    let (rows, summary, has_terminal) = build_transfer_rows(&st.transfers);
    ui.set_ws_transfers(model(rows));
    ui.set_ws_transfer_summary(summary.into());
    ui.set_ws_transfer_bar(build_transfer_bar(&st.transfers).into());
    ui.set_ws_transfer_has_terminal(has_terminal);
}

fn refresh_transfers_ui(ui: &AppWindow, st: &mut Inner) {
    refresh_transfers(st);
    push_transfers_ui(ui, st);
}

/// 解析服务返回的十六进制文本（偏移  hex  |ascii|）。
fn build_hex_rows(content: &str) -> Vec<HexRow> {
    content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|row| {
            let offset = row.chars().take(8).collect::<String>();
            let chars: Vec<char> = row.chars().collect();
            let pipe = row.find('|').map(|b| row[..b].chars().count());
            let hex_end = pipe.unwrap_or(chars.len());
            let hex = if chars.len() > 10 {
                chars[10..hex_end.max(10)].iter().collect()
            } else {
                String::new()
            };
            let ascii: String = pipe
                .map(|p| chars[p..].iter().collect())
                .unwrap_or_default();
            HexRow {
                offset: offset.trim_end().into(),
                hex: hex.trim_end().into(),
                ascii: ascii.into(),
            }
        })
        .collect()
}

fn push_file_editor(ui: &AppWindow, st: &Inner) {
    match &st.file_editor {
        Some(ed) => {
            let lines = line_count(&ed.content);
            let is_text = ed.kind == "text";
            let dirty = is_text && ed.editable && ed.content != ed.saved_content && !ed.loading;
            let readonly = ed.loading
                || !is_text
                || !ed.editable
                || (ed.error.is_some() && ed.content.is_empty() && ed.saved_content.is_empty());
            let size_label = if ed.kind == "svg" {
                format!("{} · SVG", format_size(ed.size))
            } else if ed.kind == "image" {
                format!("{} · 图片", format_size(ed.size))
            } else if ed.kind == "archive" {
                format!("{} · 压缩包", format_size(ed.size))
            } else if ed.kind == "hex" {
                format!("{} · 十六进制", format_size(ed.size))
            } else {
                format!("{} · {} 行", format_size(ed.size), lines)
            };
            let archive_label = {
                let mut parts: Vec<String> = ed.nested_path.clone();
                if !ed.archive_dir.is_empty() {
                    parts.push(ed.archive_dir.trim_matches('/').to_string());
                }
                parts.join(" / ")
            };
            let archive_rows: Vec<ArchiveEntryRow> = archive_visible_entries(ed)
                .into_iter()
                .enumerate()
                .map(|(i, (entry, path))| {
                    let name = path
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or(&entry.name)
                        .to_string();
                    ArchiveEntryRow {
                        index: i as i32,
                        name: name.into(),
                        path: path.into(),
                        size: if entry.is_dir {
                            "".into()
                        } else {
                            format_size(entry.size).into()
                        },
                        compressed: if entry.is_dir || entry.compressed_size == 0 {
                            "".into()
                        } else {
                            format_size(entry.compressed_size).into()
                        },
                        ratio: archive_ratio(entry.size, entry.compressed_size).into(),
                        is_dir: entry.is_dir,
                        is_archive: entry.is_archive,
                    }
                })
                .collect();
            ui.set_fe_open(true);
            ui.set_fe_title(ed.path.clone().into());
            ui.set_fe_name(ed.name.clone().into());
            ui.set_fe_content(ed.content.clone().into());
            ui.set_fe_gutter(gutter_for(&ed.content).into());
            ui.set_fe_lines(lines as i32);
            ui.set_fe_dirty(dirty);
            ui.set_fe_binary(ed.binary || !is_text);
            ui.set_fe_loading(ed.loading);
            ui.set_fe_saving(ed.saving);
            ui.set_fe_readonly(readonly);
            ui.set_fe_error(ed.error.clone().unwrap_or_default().into());
            ui.set_fe_size_label(size_label.into());
            ui.set_fe_save_label(if ed.saving { "保存中…" } else { "保存" }.into());
            ui.set_fe_kind(ed.kind.clone().into());
            ui.set_fe_mime(ed.mime.clone().into());
            ui.set_fe_view_mode(ed.view_mode);
            ui.set_fe_render_content(ed.render_content.clone().into());
            ui.set_fe_highlight_content(ed.highlight_content.clone().into());
            ui.set_fe_highlight_lines(model(if is_text {
                build_syntax_lines(&ed.content)
            } else {
                Vec::new()
            }));
            ui.set_fe_preview_markdown(ed.preview_markdown);
            ui.set_fe_md_rows(model(if ed.preview_markdown {
                build_markdown_rows(&ed.content)
            } else {
                Vec::new()
            }));
            ui.set_fe_editable(ed.editable && is_text);
            ui.set_fe_has_preview_image(ed.preview_image.is_some());
            if let Some(img) = &ed.preview_image {
                ui.set_fe_preview_image(img.clone());
            }
            ui.set_fe_archive_format(ed.archive_format.clone().into());
            ui.set_fe_archive_path_label(archive_label.into());
            ui.set_fe_archive_entries(model(archive_rows));
            ui.set_fe_archive_truncated(ed.archive_truncated);
            ui.set_fe_svg_preview(ed.svg_preview);
            ui.set_fe_lang_label(editor_lang_label(&ed.lang).into());
            ui.set_fe_can_beautify(can_beautify_lang(&ed.lang));
            ui.set_fe_can_minify(ed.lang == "json");
            ui.set_fe_find_open(ed.find_open);
            ui.set_fe_find_text(ed.find_text.clone().into());
            ui.set_fe_find_result(ed.find_result.clone().into());
            ui.set_fe_json_available(is_text && parse_json_lenient(&ed.content).is_some());
            ui.set_fe_json_tree(ed.json_tree);
            ui.set_fe_json_query(ed.json_query.clone().into());
            ui.set_fe_json_rows(model(if ed.json_tree && is_text {
                build_json_rows(&ed.content, &ed.json_expanded, &ed.json_query)
            } else {
                Vec::new()
            }));
            ui.set_fe_image_zoom(ed.image_zoom);
            ui.set_fe_image_rotation(ed.image_rotation);
            ui.set_fe_image_bg(ed.image_bg);
            ui.set_fe_image_one_to_one(ed.image_one_to_one);
            ui.set_fe_image_natural_w(ed.image_natural.0 as i32);
            ui.set_fe_image_natural_h(ed.image_natural.1 as i32);
            ui.set_fe_image_pan_x(ed.image_pan.0);
            ui.set_fe_image_pan_y(ed.image_pan.1);
            ui.set_fe_archive_query(ed.archive_query.clone().into());
            ui.set_fe_csv_preview(ed.csv_preview);
            ui.set_fe_hex_truncated(ed.hex_truncated);
            ui.set_fe_hex_rows(model(if ed.kind == "hex" {
                build_hex_rows(&ed.content)
            } else {
                Vec::new()
            }));
            if ed.csv_preview {
                let delim = if ed.lang == "tsv" { '\t' } else { ',' };
                let (cells, w, h, trunc) = build_csv_cells(&ed.content, delim);
                ui.set_fe_csv_cells(model(cells));
                ui.set_fe_csv_width(w);
                ui.set_fe_csv_height(h);
                ui.set_fe_csv_truncated_label(trunc.into());
            } else {
                ui.set_fe_csv_cells(model(Vec::<CsvCellRow>::new()));
                ui.set_fe_csv_width(0.0);
                ui.set_fe_csv_height(0.0);
                ui.set_fe_csv_truncated_label("".into());
            }
        }
        None => {
            ui.set_fe_open(false);
            ui.set_fe_loading(false);
            ui.set_fe_saving(false);
            ui.set_fe_dirty(false);
            ui.set_fe_binary(false);
            ui.set_fe_readonly(false);
            ui.set_fe_error("".into());
            ui.set_fe_content("".into());
            ui.set_fe_gutter("1".into());
            ui.set_fe_lines(1);
            ui.set_fe_title("".into());
            ui.set_fe_name("".into());
            ui.set_fe_size_label("".into());
            ui.set_fe_save_label("保存".into());
            ui.set_fe_kind("text".into());
            ui.set_fe_mime("".into());
            ui.set_fe_view_mode(0);
            ui.set_fe_render_content("".into());
            ui.set_fe_highlight_content("".into());
            ui.set_fe_highlight_lines(model(Vec::<SyntaxLineRow>::new()));
            ui.set_fe_preview_markdown(false);
            ui.set_fe_md_rows(model(Vec::<MarkdownPreviewRow>::new()));
            ui.set_fe_editable(true);
            ui.set_fe_has_preview_image(false);
            ui.set_fe_archive_format("".into());
            ui.set_fe_archive_path_label("".into());
            ui.set_fe_archive_entries(model(Vec::<ArchiveEntryRow>::new()));
            ui.set_fe_archive_truncated(false);
            ui.set_fe_lang_label("".into());
            ui.set_fe_can_beautify(false);
            ui.set_fe_can_minify(false);
            ui.set_fe_svg_preview(false);
            ui.set_fe_csv_truncated_label("".into());
            ui.set_fe_find_open(false);
            ui.set_fe_find_text("".into());
            ui.set_fe_find_result("".into());
            ui.set_fe_find_preview("".into());
            ui.set_fe_json_available(false);
            ui.set_fe_json_tree(false);
            ui.set_fe_json_rows(model(Vec::<JsonTreeRow>::new()));
            ui.set_fe_image_zoom(1.0);
            ui.set_fe_image_rotation(0);
            ui.set_fe_image_bg(0);
            ui.set_fe_image_one_to_one(false);
            ui.set_fe_image_natural_w(0);
            ui.set_fe_image_natural_h(0);
            ui.set_fe_image_pan_x(0.0);
            ui.set_fe_image_pan_y(0.0);
            ui.set_fe_archive_query("".into());
            ui.set_fe_csv_preview(false);
            ui.set_fe_hex_truncated(false);
            ui.set_fe_hex_rows(model(Vec::<HexRow>::new()));
            ui.set_fe_csv_cells(model(Vec::<CsvCellRow>::new()));
            ui.set_fe_csv_width(0.0);
            ui.set_fe_csv_height(0.0);
        }
    }
}

fn restore_focus_if_workspace(st: &mut Inner) {
    if st.page == 1
        && !st.settings_open
        && !st.editor_open
        && !st.prompt_open
        && !st.confirm_open
        && !st.file_editor_open
        && !st.command_open
    {
        terminal::request_focus(st);
    }
}

fn close_file_editor(ui: &AppWindow, st: &mut Inner) {
    st.file_editor = None;
    st.file_editor_open = false;
    push_file_editor(ui, st);
    restore_focus_if_workspace(st);
    terminal::tick(ui, st);
}

/// 关闭文件编辑器前的未保存确认（关闭按钮 / Esc 共用）。
fn request_close_file_editor(ui: &AppWindow, st: &mut Inner) {
    let Some(ed) = st.file_editor.as_ref() else {
        return;
    };
    if ed.kind == "text"
        && ed.editable
        && ed.content != ed.saved_content
        && !ed.binary
        && !ed.loading
    {
        let name = ed.name.clone();
        terminal::clear_focus(st);
        st.confirm_action = Some(ConfirmAction::DiscardFileEdit);
        st.confirm_open = true;
        ui.set_confirm_third_label("".into());
        ui.set_confirm_third_primary(false);
        ui.set_confirm_check_label("".into());
        ui.set_confirm_checked(false);
        ui.set_confirm_title("放弃未保存的修改".into());
        ui.set_confirm_message(format!("文件「{name}」有未保存的修改，关闭后将丢失。").into());
        ui.set_confirm_label("放弃修改".into());
        ui.set_confirm_open(true);
    } else {
        close_file_editor(ui, st);
    }
}

/// 保存文件编辑器内容（保存按钮 / Ctrl+S 共用）。
fn request_save_file_editor(ui: &AppWindow, st: &mut Inner) {
    let token = st.backend.next_token();
    let mut job_opt = None;
    if let Some(ed) = st.file_editor.as_mut() {
        if ed.loading || ed.binary || ed.saving || ed.kind != "text" || !ed.editable {
            return;
        }
        if ed.error.is_some() && ed.content.is_empty() && ed.saved_content.is_empty() {
            return;
        }
        ed.saving = true;
        ed.save_token = token;
        ed.error = None;
        job_opt = Some(FileJob::WriteFile {
            proto: ed.proto,
            sid: ed.sid.clone(),
            path: ed.path.clone(),
            content: ed.content.clone(),
        });
    }
    if let Some(job) = job_opt {
        push_file_editor(ui, st);
        st.backend.spawn_file_job(token, job);
    }
}

fn open_file_editor_path(
    ui: &AppWindow,
    st: &mut Inner,
    tab_id: Option<i32>,
    proto: Protocol,
    sid: Option<String>,
    path: String,
    name: String,
) {
    terminal::clear_focus(st);
    let token = st.backend.next_token();
    let ed = FileEditorState {
        tab_id,
        proto,
        sid: sid.clone(),
        path: path.clone(),
        name,
        content: String::new(),
        saved_content: String::new(),
        binary: false,
        size: 0,
        loading: true,
        saving: false,
        load_token: token,
        save_token: 0,
        error: None,
        kind: "text".into(),
        mime: String::new(),
        editable: true,
        preview_image: None,
        archive_format: String::new(),
        archive_entries: Vec::new(),
        archive_dir: String::new(),
        nested_path: Vec::new(),
        view_mode: 0,
        render_content: String::new(),
        highlight_content: String::new(),
        preview_markdown: false,
        find_open: false,
        find_text: String::new(),
        find_result: String::new(),
        find_matches: Vec::new(),
        find_index: 0,
        json_tree: false,
        json_expanded: HashSet::new(),
        json_query: String::new(),
        image_zoom: 1.0,
        image_rotation: 0,
        image_bg: 0,
        image_one_to_one: false,
        image_natural: (0, 0),
        image_pan: (0.0, 0.0),
        archive_query: String::new(),
        csv_preview: false,
        hex_truncated: false,
        lang: "text".into(),
        svg_preview: false,
        archive_truncated: false,
        text_truncated: false,
    };
    st.file_editor = Some(ed);
    st.file_editor_open = true;
    st.backend.spawn_file_job(
        token,
        FileJob::Inspect {
            proto,
            sid,
            path,
            nested: None,
        },
    );
    push_file_editor(ui, st);
}

/// 重新向服务请求查看当前文件（进入/退出压缩包层级时共用）。
fn reinspect_file_editor(ui: &AppWindow, st: &mut Inner) {
    let Some(ed) = st.file_editor.as_mut() else {
        return;
    };
    let token = st.backend.next_token();
    ed.loading = true;
    ed.error = None;
    ed.load_token = token;
    let job = FileJob::Inspect {
        proto: ed.proto,
        sid: ed.sid.clone(),
        path: ed.path.clone(),
        nested: if ed.nested_path.is_empty() {
            None
        } else {
            Some(ed.nested_path.clone())
        },
    };
    st.backend.spawn_file_job(token, job);
    push_file_editor(ui, st);
}

/// 文本预览渲染内容：合法 JSON/JSONC 自动格式化，其余保持原文。
fn render_editor_content(content: &str) -> String {
    let trimmed = content.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Some(value) = parse_json_lenient(trimmed) {
            return serde_json::to_string_pretty(&value).unwrap_or_else(|_| content.to_string());
        }
    }
    content.to_string()
}

/// 去除 JSONC 注释（// 与 /* */）及尾随逗号，保留字符串内容。
fn strip_json_comments_trailing_commas(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escape = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        out.push(c);
        i += 1;
    }
    // 第二轮移除对象/数组尾随逗号（跳过字符串）。
    let vals: Vec<char> = out.chars().collect();
    let mut cleaned = String::with_capacity(out.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escape = false;
    while i < vals.len() {
        let c = vals[i];
        if in_string {
            cleaned.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            cleaned.push(c);
            i += 1;
            continue;
        }
        if c == ',' {
            let mut j = i + 1;
            while j < vals.len() && vals[j].is_whitespace() {
                j += 1;
            }
            if j < vals.len() && (vals[j] == '}' || vals[j] == ']') {
                i += 1;
                continue;
            }
        }
        cleaned.push(c);
        i += 1;
    }
    cleaned
}

/// 尝试解析 JSON；失败时按 JSONC（去注释/尾随逗号）再试一次。
fn parse_json_lenient(src: &str) -> Option<serde_json::Value> {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(src.trim()) {
        return Some(v);
    }
    let stripped = strip_json_comments_trailing_commas(src);
    serde_json::from_str::<serde_json::Value>(stripped.trim()).ok()
}

/// 编辑/预览语言（按扩展名）。
fn detect_editor_lang(name: &str) -> &'static str {
    match editor_ext(name).as_str() {
        "json" | "jsonc" | "geojson" | "webmanifest" => "json",
        "js" | "mjs" | "cjs" | "jsx" => "js",
        "ts" | "tsx" | "mts" | "cts" => "ts",
        "css" | "scss" | "less" => "css",
        "html" | "htm" | "xhtml" => "html",
        "xml" | "xsd" | "xsl" => "xml",
        "svg" => "svg",
        "sql" => "sql",
        "md" | "markdown" => "md",
        "csv" => "csv",
        "tsv" => "tsv",
        _ => "text",
    }
}

fn editor_lang_label(lang: &str) -> &'static str {
    match lang {
        "json" => "JSON",
        "js" => "JavaScript",
        "ts" => "TypeScript",
        "css" => "CSS",
        "html" => "HTML",
        "xml" => "XML",
        "svg" => "SVG",
        "sql" => "SQL",
        "md" => "Markdown",
        "csv" => "CSV",
        "tsv" => "TSV",
        _ => "文本",
    }
}

fn can_beautify_lang(lang: &str) -> bool {
    matches!(
        lang,
        "json" | "js" | "ts" | "css" | "html" | "xml" | "svg" | "sql"
    )
}

fn beautify_js(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut indent: usize = 0;
    let mut paren_depth: usize = 0;
    let mut i = 0usize;
    let n = chars.len();
    let trim_spaces = |s: &mut String| {
        while s.ends_with(' ') || s.ends_with('\t') {
            s.pop();
        }
    };
    let nl = |out: &mut String, indent: usize| {
        while out.ends_with(' ') || out.ends_with('\t') {
            out.pop();
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for _ in 0..indent {
            out.push_str("  ");
        }
    };
    while i < n {
        let ch = chars[i];
        let next = if i + 1 < n { chars[i + 1] } else { '\0' };
        if ch == '/' && next == '/' {
            let start = i;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            out.extend(&chars[start..i]);
            if i < n && chars[i] == '\n' {
                i += 1;
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == '/' && next == '*' {
            let start = i;
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            out.extend(&chars[start..i]);
            continue;
        }
        if ch == '\'' || ch == '"' || ch == '`' {
            let quote = ch;
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.extend(&chars[start..i.min(n)]);
            continue;
        }
        if ch == '(' {
            paren_depth += 1;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ')' {
            paren_depth = paren_depth.saturating_sub(1);
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '{' {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if j < n && chars[j] == '}' {
                if !out.is_empty()
                    && !out
                        .chars()
                        .last()
                        .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{'))
                {
                    out.push(' ');
                }
                out.push_str("{}");
                i = j + 1;
                continue;
            }
            if !out.is_empty()
                && !out
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{'))
            {
                out.push(' ');
            }
            out.push('{');
            indent += 1;
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            nl(&mut out, indent);
            continue;
        }
        if ch == '}' {
            indent = indent.saturating_sub(1);
            nl(&mut out, indent);
            out.push('}');
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            let peek = if i < n { chars[i] } else { '\0' };
            if peek != '\0' && !matches!(peek, ';' | ',' | ')' | ']' | '.') {
                let rest: String = chars[i..(i + 7).min(n)].iter().collect();
                let is_kw = ["else", "catch", "finally", "while"]
                    .iter()
                    .any(|k| rest.starts_with(k));
                if is_kw {
                    out.push(' ');
                } else {
                    nl(&mut out, indent);
                }
            }
            continue;
        }
        if ch == ';' && paren_depth == 0 {
            out.push(';');
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            if i < n && chars[i] != '}' {
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == '\r' || ch == '\n' {
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            let indent_now = format!("\n{}", "  ".repeat(indent));
            if i < n
                && chars[i] != '}'
                && !out.trim().is_empty()
                && !out.ends_with(&indent_now)
            {
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == ' ' || ch == '\t' {
            if !out.is_empty()
                && !out
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '['))
            {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    trim_spaces(&mut out);
    format!("{}\n", out.trim())
}

fn beautify_css(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::new();
    let mut indent: usize = 0;
    let mut i = 0usize;
    let n = chars.len();
    let nl = |out: &mut String, indent: usize| {
        while out.ends_with(' ') || out.ends_with('\t') {
            out.pop();
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for _ in 0..indent {
            out.push_str("  ");
        }
    };
    while i < n {
        let ch = chars[i];
        if ch == '/' && i + 1 < n && chars[i + 1] == '*' {
            let start = i;
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            out.extend(&chars[start..i]);
            nl(&mut out, indent);
            continue;
        }
        if ch == '\'' || ch == '"' {
            let q = ch;
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.extend(&chars[start..i.min(n)]);
            continue;
        }
        if ch == '{' {
            while out.ends_with(' ') || out.ends_with('\t') {
                out.pop();
            }
            out.push_str(" {");
            indent += 1;
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            nl(&mut out, indent);
            continue;
        }
        if ch == '}' {
            indent = indent.saturating_sub(1);
            nl(&mut out, indent);
            out.push('}');
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            if i < n {
                out.push('\n');
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == ';' {
            out.push(';');
            i += 1;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            if i < n && chars[i] != '}' {
                nl(&mut out, indent);
            }
            continue;
        }
        if ch == ':' && indent > 0 {
            out.push_str(": ");
            i += 1;
            while i < n && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty()
                && !out
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '{' | ';' | ':'))
            {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    format!("{}\n", out.trim())
}

fn beautify_xml_html(src: &str) -> String {
    let mut normalized = String::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    let n = chars.len();
    while i < n {
        let ch = chars[i];
        normalized.push(ch);
        if ch == '>' {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if j < n && chars[j] == '<' {
                normalized.push('\n');
                i = j;
                continue;
            }
        }
        i += 1;
    }
    // 拆分标签与文本（保持 <tag> 内的 > 处理简单场景）。
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_tag = false;
    for ch in normalized.chars() {
        if ch == '<' {
            if !cur.trim().is_empty() {
                tokens.push(cur.trim().to_string());
            }
            cur.clear();
            in_tag = true;
            cur.push(ch);
        } else if ch == '>' && in_tag {
            cur.push(ch);
            tokens.push(cur.clone());
            cur.clear();
            in_tag = false;
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        tokens.push(cur.trim().to_string());
    }
    let void_tags = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    let mut lines: Vec<String> = Vec::new();
    let mut indent: usize = 0;
    for tok in tokens {
        if tok.is_empty() {
            continue;
        }
        let pad = "  ".repeat(indent);
        if tok.starts_with("</") {
            indent = indent.saturating_sub(1);
            let pad = "  ".repeat(indent);
            lines.push(format!("{pad}{tok}"));
        } else if tok.starts_with("<?") || tok.starts_with("<!") || tok.ends_with("/>") {
            lines.push(format!("{pad}{tok}"));
        } else if tok.starts_with('<') {
            lines.push(format!("{pad}{tok}"));
            let inner = tok.trim_start_matches('<');
            let tag_end = inner
                .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
                .unwrap_or(inner.len());
            let tag_name = inner[..tag_end].to_ascii_lowercase();
            if !void_tags.contains(&tag_name.as_str()) {
                indent += 1;
            }
        } else {
            lines.push(format!("{pad}{tok}"));
        }
    }
    format!("{}\n", lines.join("\n"))
}

fn beautify_sql(src: &str) -> String {
    let collapsed: Vec<&str> = src.split_whitespace().collect();
    let collapsed = collapsed.join(" ");
    let keywords: &[&str] = &[
        "SELECT",
        "FROM",
        "WHERE",
        "INNER JOIN",
        "LEFT JOIN",
        "RIGHT JOIN",
        "FULL JOIN",
        "JOIN",
        "ON",
        "GROUP BY",
        "HAVING",
        "ORDER BY",
        "LIMIT",
        "OFFSET",
        "UNION ALL",
        "UNION",
        "INSERT INTO",
        "VALUES",
        "UPDATE",
        "SET",
        "DELETE FROM",
        "AND",
        "OR",
    ];
    // 词法扫描：保留字符串，遇到关键字前后换行。
    let chars: Vec<char> = collapsed.chars().collect();
    let mut tokens: Vec<(String, bool)> = Vec::new(); // (text, is_space)
    let mut i = 0usize;
    let n = chars.len();
    while i < n {
        let ch = chars[i];
        if ch == '\'' || ch == '"' {
            let q = ch;
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push((chars[start..i.min(n)].iter().collect(), false));
        } else if ch.is_whitespace() {
            let start = i;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            let _ = start;
            tokens.push((" ".to_string(), true));
        } else if ch.is_alphanumeric() || ch == '_' {
            let start = i;
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push((chars[start..i].iter().collect(), false));
        } else {
            tokens.push((ch.to_string(), false));
            i += 1;
        }
    }
    let upper = |s: &str| s.to_ascii_uppercase();
    let mut out = String::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let (text, is_space) = &tokens[idx];
        if *is_space {
            if !out.ends_with('\n') && !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            idx += 1;
            continue;
        }
        // 匹配多词关键字（需后续空格+词）
        let mut matched: Option<(&str, usize)> = None;
        if text.chars().all(|c| c.is_ascii_alphabetic() || c == '_') {
            for kw in keywords {
                let parts: Vec<&str> = kw.split(' ').collect();
                if upper(text) != parts[0] {
                    continue;
                }
                let mut tpos = idx;
                let mut ok = true;
                for part in parts.iter().skip(1) {
                    let mut p = tpos + 1;
                    if p < tokens.len() && tokens[p].1 {
                        p += 1;
                    }
                    if p < tokens.len()
                        && !tokens[p].1
                        && upper(&tokens[p].0) == *part
                    {
                        tpos = p;
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    matched = Some((kw, tpos));
                    break;
                }
            }
        }
        if let Some((kw, end)) = matched {
            let prefix = if matches!(kw, "AND" | "OR" | "ON") {
                "\n  "
            } else {
                "\n"
            };
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(prefix);
            } else if out.is_empty() {
                // 首个关键字不加前导换行
            } else {
                out.push_str(prefix.trim_start_matches('\n'));
            }
            out.push_str(kw);
            idx = end + 1;
            continue;
        }
        let t = text.clone();
        if t == ";" {
            out.push_str(";\n\n");
            idx += 1;
            continue;
        }
        out.push_str(&t);
        idx += 1;
    }
    let cleaned: Vec<String> = out
        .lines()
        .map(|l| l.trim_end().to_string())
        .collect();
    format!("{}\n", cleaned.join("\n").trim())
}

fn beautify_code(src: &str, lang: &str) -> Result<String, String> {
    match lang {
        "json" => {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(src.trim()) {
                let pretty = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
                return Ok(format!("{pretty}\n"));
            }
            let stripped = strip_json_comments_trailing_commas(src);
            let v = serde_json::from_str::<serde_json::Value>(stripped.trim())
                .map_err(|e| format!("JSON 解析失败：{e}"))?;
            let pretty = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
            // JSONC：注释会被移除，保留格式化结果。
            Ok(format!("{pretty}\n"))
        }
        "js" | "ts" => Ok(beautify_js(src)),
        "css" => Ok(beautify_css(src)),
        "html" | "xml" | "svg" => Ok(beautify_xml_html(src)),
        "sql" => Ok(beautify_sql(src)),
        _ => Err("当前文件类型不支持美化".into()),
    }
}

/// 将 base64 图片附件解码为 Slint 预览图。
fn decode_attachment_preview(mime: &str, base64_data: &str) -> Option<slint::Image> {
    let data_url = format!("data:{mime};base64,{base64_data}");
    decode_data_url_image(&data_url)
}

fn decode_data_url_image(data_url: &str) -> Option<slint::Image> {
    decode_data_url_image_dims(data_url).map(|(img, _, _)| img)
}

/// 解码 data URL 图片，同时返回原始像素尺寸（图片查看器 1:1 显示用）。
fn decode_data_url_image_dims(data_url: &str) -> Option<(slint::Image, u32, u32)> {
    let (_, b64) = data_url.split_once(',')?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    let decoded = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let (w, h) = decoded.dimensions();
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
    buf.make_mut_bytes().copy_from_slice(decoded.as_raw());
    Some((slint::Image::from_rgba8(buf), w, h))
}

/// 解析 Markdown 行内标记为带样式片段（不静默删除标记）：
/// kind: 0 普通 / 1 行内代码 / 2 粗体 / 3 斜体 / 4 链接。
fn parse_markdown_spans(line: &str) -> Vec<MarkdownSpan> {
    let chars: Vec<char> = line.chars().collect();
    let mut spans: Vec<MarkdownSpan> = Vec::new();
    let mut plain = String::new();
    let push_plain = |spans: &mut Vec<MarkdownSpan>, plain: &mut String| {
        if !plain.is_empty() {
            spans.push(MarkdownSpan {
                text: std::mem::take(plain).into(),
                kind: 0,
            });
        }
    };
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(end) = (i + 1..chars.len()).find(|&k| chars[k] == '`') {
                push_plain(&mut spans, &mut plain);
                spans.push(MarkdownSpan {
                    text: chars[i + 1..end].iter().collect::<String>().into(),
                    kind: 1,
                });
                i = end + 1;
                continue;
            }
        }
        if (chars[i] == '*' || chars[i] == '_')
            && i + 1 < chars.len()
            && chars[i + 1] == chars[i]
        {
            let m = chars[i];
            if let Some(end) =
                (i + 2..chars.len().saturating_sub(1)).find(|&k| chars[k] == m && chars[k + 1] == m)
            {
                push_plain(&mut spans, &mut plain);
                spans.push(MarkdownSpan {
                    text: chars[i + 2..end].iter().collect::<String>().into(),
                    kind: 2,
                });
                i = end + 2;
                continue;
            }
        }
        if chars[i] == '*' || chars[i] == '_' {
            let m = chars[i];
            if let Some(end) = (i + 1..chars.len()).find(|&k| chars[k] == m) {
                if end > i + 1 {
                    push_plain(&mut spans, &mut plain);
                    spans.push(MarkdownSpan {
                        text: chars[i + 1..end].iter().collect::<String>().into(),
                        kind: 3,
                    });
                    i = end + 1;
                    continue;
                }
            }
        }
        if chars[i] == '[' {
            if let Some(close) = (i + 1..chars.len()).find(|&k| chars[k] == ']') {
                if chars.get(close + 1) == Some(&'(') {
                    if let Some(end) = (close + 2..chars.len()).find(|&k| chars[k] == ')') {
                        let text: String = chars[i + 1..close].iter().collect();
                        let url: String = chars[close + 2..end].iter().collect();
                        let label = if text.is_empty() { url } else { text };
                        push_plain(&mut spans, &mut plain);
                        spans.push(MarkdownSpan {
                            text: label.into(),
                            kind: 4,
                        });
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        plain.push(chars[i]);
        i += 1;
    }
    push_plain(&mut spans, &mut plain);
    if spans.is_empty() {
        spans.push(MarkdownSpan {
            text: "".into(),
            kind: 0,
        });
    }
    spans
}

fn markdown_row(kind: i32, line: &str, inline: bool) -> MarkdownPreviewRow {
    if !inline {
        return MarkdownPreviewRow {
            kind,
            text: line.to_string().into(),
            spans: model(vec![MarkdownSpan {
                text: line.to_string().into(),
                kind: 0,
            }]),
        };
    }
    let spans = parse_markdown_spans(line);
    let text: String = spans
        .iter()
        .map(|s| s.text.to_string())
        .collect::<Vec<_>>()
        .join("");
    MarkdownPreviewRow {
        kind,
        text: text.into(),
        spans: model(spans),
    }
}

/// 把 Markdown 解析成带样式的预览行（供 Slint 逐行渲染）。
fn build_markdown_rows(source: &str) -> Vec<MarkdownPreviewRow> {
    let mut rows = Vec::new();
    let mut in_code = false;
    for line in source.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            rows.push(markdown_row(6, line, false));
            continue;
        }
        let t = trimmed.trim_start();
        if t.is_empty() {
            rows.push(markdown_row(9, "", false));
        } else if let Some(rest) = t.strip_prefix("### ") {
            rows.push(markdown_row(3, rest, true));
        } else if let Some(rest) = t.strip_prefix("## ") {
            rows.push(markdown_row(2, rest, true));
        } else if let Some(rest) = t.strip_prefix("# ") {
            rows.push(markdown_row(1, rest, true));
        } else if matches!(t, "---" | "***" | "___") {
            rows.push(markdown_row(8, "", false));
        } else if let Some(rest) = t.strip_prefix("> ") {
            rows.push(markdown_row(7, rest, true));
        } else if let Some(rest) = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| t.strip_prefix("+ "))
        {
            rows.push(markdown_row(4, rest, true));
        } else if let Some(dot) = t.find(". ") {
            if dot > 0 && t[..dot].chars().all(|c| c.is_ascii_digit()) {
                let mut spans = vec![MarkdownSpan {
                    text: format!("{} ", &t[..=dot]).into(),
                    kind: 0,
                }];
                spans.extend(parse_markdown_spans(&t[dot + 2..]));
                let text: String = spans
                    .iter()
                    .map(|s| s.text.to_string())
                    .collect::<Vec<_>>()
                    .join("");
                rows.push(MarkdownPreviewRow {
                    kind: 5,
                    text: text.into(),
                    spans: model(spans),
                });
            } else {
                rows.push(markdown_row(0, t, true));
            }
        } else {
            rows.push(markdown_row(0, t, true));
        }
    }
    rows
}

fn editor_ext(name: &str) -> String {
    name.rsplit('.')
        .next()
        .filter(|e| *e != name)
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 解析 CSV/TSV 行（RFC 4180 风格：引号字段可跨行、"" 转义；跳过全空行）。
fn parse_csv_rows(content: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let chars: Vec<char> = content.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if in_quotes {
            if ch == '"' {
                if i + 1 < chars.len() && chars[i + 1] == '"' {
                    field.push('"');
                    i += 2;
                    continue;
                }
                in_quotes = false;
                i += 1;
                continue;
            }
            field.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && field.is_empty() {
            in_quotes = true;
            i += 1;
            continue;
        }
        if ch == delimiter {
            row.push(std::mem::take(&mut field));
            i += 1;
            continue;
        }
        if ch == '\r' || ch == '\n' {
            if ch == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                i += 1;
            }
            row.push(std::mem::take(&mut field));
            if row.iter().any(|c| !c.trim().is_empty()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
            i += 1;
            continue;
        }
        field.push(ch);
        i += 1;
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        if row.iter().any(|c| !c.trim().is_empty()) {
            rows.push(row);
        }
    }
    rows
}

/// 把 CSV 转成绝对定位的表格单元格（限行/限列，支持横向滚动；返回截断提示）。
fn build_csv_cells(content: &str, delimiter: char) -> (Vec<CsvCellRow>, f32, f32, String) {
    const MAX_ROWS: usize = 2000;
    const MAX_COLS: usize = 100;
    const ROW_H: f32 = 24.0;
    let all_rows = parse_csv_rows(content, delimiter);
    let total_rows = all_rows.len();
    let total_cols = all_rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut rows = all_rows;
    rows.truncate(MAX_ROWS);
    let cols = total_cols.min(MAX_COLS);
    let mut widths = vec![60.0f32; cols];
    for row in &rows {
        for (c, cell) in row.iter().take(cols).enumerate() {
            let w = (cell.chars().count() as f32 * 7.0 + 18.0).clamp(60.0, 320.0);
            widths[c] = widths[c].max(w);
        }
    }
    let mut xs = Vec::with_capacity(cols);
    let mut acc = 0.0f32;
    for w in &widths {
        xs.push(acc);
        acc += *w;
    }
    let mut cells = Vec::new();
    for (r, row) in rows.iter().enumerate() {
        for c in 0..cols {
            cells.push(CsvCellRow {
                x: xs[c],
                y: r as f32 * ROW_H,
                w: widths[c],
                h: ROW_H,
                text: row.get(c).cloned().unwrap_or_default().into(),
                header: r == 0,
                zebra: r % 2 == 1,
            });
        }
    }
    let mut trunc = String::new();
    if total_rows > MAX_ROWS || total_cols > MAX_COLS {
        let mut parts: Vec<String> = Vec::new();
        if total_rows > MAX_ROWS {
            parts.push(format!(
                "共 {total_rows} 行，表格仅显示前 {MAX_ROWS} 行（其余 {} 行未显示）",
                total_rows - MAX_ROWS
            ));
        }
        if total_cols > MAX_COLS {
            parts.push(format!(
                "共 {total_cols} 列，表格仅显示前 {MAX_COLS} 列（其余 {} 列未显示）",
                total_cols - MAX_COLS
            ));
        }
        trunc = parts.join("；") + "，可切换查看全文";
    }
    (cells, acc, rows.len() as f32 * ROW_H, trunc)
}

/// 简单 CSV/TSV 表格排版（支持双引号字段与转义引号），用于表格预览。
fn render_csv_table(content: &str, delimiter: char) -> String {
    fn parse_line(line: &str, delim: char) -> Vec<String> {
        let mut cells = Vec::new();
        let mut cur = String::new();
        let mut chars = line.chars().peekable();
        let mut in_quotes = false;
        while let Some(c) = chars.next() {
            if in_quotes {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        cur.push('"');
                        chars.next();
                    } else {
                        in_quotes = false;
                    }
                } else {
                    cur.push(c);
                }
            } else if c == '"' && cur.is_empty() {
                in_quotes = true;
            } else if c == delim {
                cells.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        }
        cells.push(cur);
        cells
    }
    let rows: Vec<Vec<String>> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            parse_line(l, delimiter)
                .into_iter()
                .map(|c| c.trim().to_string())
                .collect()
        })
        .collect();
    if rows.is_empty() {
        return content.to_string();
    }
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in &rows {
        let mut line = String::new();
        for (i, width) in widths.iter().enumerate() {
            let cell = row.get(i).map(String::as_str).unwrap_or("");
            line.push_str(cell);
            if i + 1 < cols {
                let pad = width.saturating_sub(cell.chars().count()) + 2;
                line.push_str(&" ".repeat(pad));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Markdown 预览转纯文本：标题分隔、列表圆点、行内强调/代码/链接清理，保留结构。
fn render_markdown_preview(content: &str) -> String {
    fn strip_inline(s: &str) -> String {
        let mut out = String::new();
        let chars: Vec<char> = s.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            if chars[i] == '[' {
                if let Some(close) = chars[i + 1..].iter().position(|c| *c == ']') {
                    let text_end = i + 1 + close;
                    if chars.get(text_end + 1) == Some(&'(') {
                        if let Some(paren) = chars[text_end + 2..].iter().position(|c| *c == ')') {
                            let url_end = text_end + 2 + paren;
                            let label: String = chars[i + 1..text_end].iter().collect();
                            let url: String = chars[text_end + 2..url_end].iter().collect();
                            out.push_str(&label);
                            if !url.is_empty() {
                                out.push_str(&format!(" ({url})"));
                            }
                            i = url_end + 1;
                            continue;
                        }
                    }
                }
            }
            if chars[i] == '*' || chars[i] == '`' || chars[i] == '_' {
                i += 1;
                continue;
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }
    let mut out = String::new();
    let mut in_code = false;
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            out.push_str("───── 代码块 ─────\n");
            continue;
        }
        if in_code {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            out.push_str("▸ ");
            out.push_str(&strip_inline(rest));
            out.push('\n');
        } else if let Some(rest) = trimmed.strip_prefix("## ") {
            out.push_str("■ ");
            out.push_str(&strip_inline(rest));
            out.push('\n');
            out.push_str("────────────────────────────\n");
        } else if let Some(rest) = trimmed.strip_prefix("# ") {
            out.push_str("█ ");
            out.push_str(&strip_inline(rest).to_uppercase());
            out.push('\n');
            out.push_str("════════════════════════════\n");
        } else if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            out.push_str("  • ");
            out.push_str(&strip_inline(rest));
            out.push('\n');
        } else if let Some(rest) = trimmed.strip_prefix("> ") {
            out.push_str("  │ ");
            out.push_str(&strip_inline(rest));
            out.push('\n');
        } else {
            out.push_str(&strip_inline(line));
            out.push('\n');
        }
    }
    out
}

/// 高亮/源码预览：带行号的等宽文本（便于逐行阅读，保留原文）。
fn render_code_numbered(content: &str) -> String {
    let mut out = String::new();
    for (i, line) in content.lines().enumerate() {
        out.push_str(&format!("{:>4} │ {}\n", i + 1, line));
    }
    out
}

/// 彩色词法高亮：按行生成最多 8 个 token 段（关键字/字符串/注释/数字/标点/普通）。
fn build_syntax_lines(source: &str) -> Vec<SyntaxLineRow> {
    const KEYWORDS: &[&str] = &[
        "fn",
        "let",
        "mut",
        "const",
        "var",
        "function",
        "def",
        "return",
        "if",
        "else",
        "for",
        "while",
        "loop",
        "break",
        "continue",
        "import",
        "export",
        "from",
        "class",
        "struct",
        "impl",
        "pub",
        "use",
        "mod",
        "async",
        "await",
        "match",
        "true",
        "false",
        "null",
        "nil",
        "None",
        "True",
        "False",
        "select",
        "where",
        "insert",
        "update",
        "delete",
        "echo",
        "set",
        "local",
        "then",
        "fi",
        "do",
        "done",
        "end",
        "try",
        "catch",
        "throw",
        "new",
        "this",
        "self",
        "in",
        "is",
        "not",
        "and",
        "or",
        "as",
        "type",
        "interface",
        "enum",
        "static",
        "sudo",
        "cd",
        "ls",
        "cat",
        "grep",
        "ssh",
    ];
    fn push_span(spans: &mut Vec<(String, i32)>, text: String, kind: i32) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = spans.last_mut() {
            if last.1 == kind {
                last.0.push_str(&text);
                return;
            }
        }
        if spans.len() >= 8 {
            if let Some(last) = spans.last_mut() {
                last.0.push_str(&text);
            }
            return;
        }
        spans.push((text, kind));
    }
    let mut out = Vec::new();
    // 跨行状态：块注释 /* ... */ 与三引号字符串（单/双引号各三个）。
    let mut block_comment = false;
    let mut triple: Option<char> = None;
    for (line_idx, line) in source.lines().enumerate() {
        let chars: Vec<char> = line.chars().collect();
        let mut spans: Vec<(String, i32)> = Vec::new();
        let mut i = 0usize;
        while i < chars.len() {
            // 延续上一行的块注释
            if block_comment {
                let start = i;
                while i < chars.len() {
                    if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                        i += 2;
                        block_comment = false;
                        break;
                    }
                    i += 1;
                }
                push_span(&mut spans, chars[start..i].iter().collect(), 3);
                continue;
            }
            // 延续上一行的三引号字符串
            if let Some(q) = triple {
                let start = i;
                while i < chars.len() {
                    if chars[i] == q
                        && i + 2 < chars.len()
                        && chars[i + 1] == q
                        && chars[i + 2] == q
                    {
                        i += 3;
                        triple = None;
                        break;
                    }
                    i += 1;
                }
                push_span(&mut spans, chars[start..i].iter().collect(), 2);
                continue;
            }
            let c = chars[i];
            // 块注释开始
            if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
                let start = i;
                i += 2;
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                block_comment = !closed;
                push_span(&mut spans, chars[start..i].iter().collect(), 3);
                continue;
            }
            if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                let rest: String = chars[i..].iter().collect();
                push_span(&mut spans, rest, 3);
                break;
            }
            if c == '#' && chars[..i].iter().all(|ch| ch.is_whitespace()) {
                let rest: String = chars[i..].iter().collect();
                push_span(&mut spans, rest, 3);
                break;
            }
            if c == '"' || c == '\'' || c == '`' {
                let quote = c;
                let start = i;
                // 三引号字符串：本行未闭合时延续到后续行。
                if i + 2 < chars.len() && chars[i + 1] == quote && chars[i + 2] == quote {
                    i += 3;
                    let mut closed = false;
                    while i < chars.len() {
                        if chars[i] == quote
                            && i + 2 < chars.len()
                            && chars[i + 1] == quote
                            && chars[i + 2] == quote
                        {
                            i += 3;
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    triple = if closed { None } else { Some(quote) };
                    push_span(&mut spans, chars[start..i].iter().collect(), 2);
                    continue;
                }
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 2;
                        continue;
                    }
                    if chars[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let lit: String = chars[start..i].iter().collect();
                push_span(&mut spans, lit, 2);
                continue;
            }
            if c.is_ascii_alphabetic() || c == '_' {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                let kind = if KEYWORDS.contains(&word.as_str()) {
                    1
                } else {
                    0
                };
                push_span(&mut spans, word, kind);
                continue;
            }
            if c.is_ascii_digit() {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
                {
                    i += 1;
                }
                let num: String = chars[start..i].iter().collect();
                push_span(&mut spans, num, 4);
                continue;
            }
            if c == ' ' || c == '\t' {
                let start = i;
                while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                    i += 1;
                }
                let ws = chars[start..i]
                    .iter()
                    .map(|ch| {
                        if *ch == '\t' {
                            "\u{00A0}\u{00A0}\u{00A0}\u{00A0}"
                        } else {
                            "\u{00A0}"
                        }
                    })
                    .collect::<String>();
                if let Some(last) = spans.last_mut() {
                    last.0.push_str(&ws);
                } else {
                    push_span(&mut spans, ws, 0);
                }
                continue;
            }
            let start = i;
            while i < chars.len()
                && !chars[i].is_ascii_alphanumeric()
                && chars[i] != '_'
                && !chars[i].is_whitespace()
                && !matches!(chars[i], '"' | '\'' | '`')
            {
                if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    break;
                }
                i += 1;
            }
            if i == start {
                i += 1;
            }
            let punct: String = chars[start..i].iter().collect();
            push_span(&mut spans, punct, 5);
        }
        let mut row = SyntaxLineRow {
            number: (line_idx + 1) as i32,
            t0: String::new().into(),
            k0: 0,
            t1: String::new().into(),
            k1: 0,
            t2: String::new().into(),
            k2: 0,
            t3: String::new().into(),
            k3: 0,
            t4: String::new().into(),
            k4: 0,
            t5: String::new().into(),
            k5: 0,
            t6: String::new().into(),
            k6: 0,
            t7: String::new().into(),
            k7: 0,
        };
        for (si, (text, kind)) in spans.into_iter().enumerate() {
            match si {
                0 => {
                    row.t0 = text.into();
                    row.k0 = kind;
                }
                1 => {
                    row.t1 = text.into();
                    row.k1 = kind;
                }
                2 => {
                    row.t2 = text.into();
                    row.k2 = kind;
                }
                3 => {
                    row.t3 = text.into();
                    row.k3 = kind;
                }
                4 => {
                    row.t4 = text.into();
                    row.k4 = kind;
                }
                5 => {
                    row.t5 = text.into();
                    row.k5 = kind;
                }
                6 => {
                    row.t6 = text.into();
                    row.k6 = kind;
                }
                _ => {
                    row.t7 = text.into();
                    row.k7 = kind;
                }
            }
        }
        out.push(row);
    }
    out
}

/// 应用服务返回的文件查看结果（text / image / archive / hex）。
fn apply_inspect_result(ed: &mut FileEditorState, dto: jsh_app_service::FileInspectDto) {
    ed.kind = dto.kind.clone();
    ed.mime = dto.mime.clone();
    ed.size = dto.size;
    ed.editable = dto.editable;
    ed.error = None;
    ed.view_mode = 0;
    ed.preview_image = None;
    ed.preview_markdown = false;
    ed.highlight_content.clear();
    ed.json_tree = false;
    ed.json_expanded.clear();
    ed.json_query.clear();
    ed.image_zoom = 1.0;
    ed.image_rotation = 0;
    ed.image_bg = 0;
    ed.image_one_to_one = false;
    ed.image_natural = (0, 0);
    ed.image_pan = (0.0, 0.0);
    ed.archive_query.clear();
    ed.csv_preview = false;
    ed.hex_truncated = false;
    ed.svg_preview = false;
    ed.archive_truncated = false;
    ed.text_truncated = dto.truncated;
    // 嵌套压缩包条目按当前条目扩展名（而非外层压缩包文件名）判断预览类型。
    let active_name = if let Some(last) = ed.nested_path.last() {
        path_basename(last).to_string()
    } else if !ed.name.is_empty() {
        ed.name.clone()
    } else {
        path_basename(&ed.path).to_string()
    };
    let ext = editor_ext(&active_name);
    let lang = detect_editor_lang(&active_name);
    ed.lang = lang.to_string();
    match dto.kind.as_str() {
        "image" => {
            ed.binary = true;
            ed.content.clear();
            ed.saved_content.clear();
            ed.render_content.clear();
            ed.archive_entries.clear();
            ed.archive_format.clear();
            if let Some((img, w, h)) = dto.data_url.as_deref().and_then(decode_data_url_image_dims)
            {
                ed.preview_image = Some(img);
                ed.image_natural = (w, h);
            }
            if ed.preview_image.is_none() {
                ed.error = Some("图片解码失败或格式不受支持".into());
            }
        }
        "archive" => {
            ed.binary = true;
            ed.content.clear();
            ed.saved_content.clear();
            ed.render_content.clear();
            ed.archive_format = dto.archive_format.unwrap_or_default();
            ed.archive_entries = dto.entries;
            ed.archive_truncated = dto.truncated;
            ed.archive_dir.clear();
        }
        "hex" => {
            ed.binary = true;
            ed.editable = false;
            ed.hex_truncated = dto.truncated;
            ed.content = dto.content.clone();
            ed.saved_content = dto.content.clone();
            ed.render_content = dto.content;
            ed.archive_entries.clear();
            ed.archive_format.clear();
        }
        _ => {
            ed.binary = false;
            ed.editable = dto.editable;
            ed.content = dto.content.clone();
            ed.saved_content = dto.content.clone();
            ed.archive_entries.clear();
            ed.archive_format.clear();
            if ext == "svg" {
                // SVG 保留文本源码（可编辑时支持编辑/高亮/预览来回切换），不再强制只读图片。
                ed.render_content = render_editor_content(&dto.content);
                ed.highlight_content = render_code_numbered(&dto.content);
                if let Ok(img) = slint::Image::load_from_svg_data(dto.content.as_bytes()) {
                    ed.preview_image = Some(img);
                    ed.svg_preview = true;
                    ed.view_mode = 1;
                }
            } else if lang == "md" {
                ed.render_content = render_markdown_preview(&dto.content);
                ed.preview_markdown = true;
                ed.highlight_content = render_code_numbered(&dto.content);
                ed.view_mode = 1;
            } else if lang == "csv" || lang == "tsv" {
                ed.render_content =
                    render_csv_table(&dto.content, if lang == "tsv" { '\t' } else { ',' });
                ed.csv_preview = true;
                ed.highlight_content = render_code_numbered(&dto.content);
                ed.view_mode = 1;
            } else {
                ed.render_content = render_editor_content(&dto.content);
                ed.highlight_content = render_code_numbered(&dto.content);
            }
        }
    }
    // 重新应用文件内查找（若查找条打开）。
    if ed.find_open && !ed.find_text.trim().is_empty() {
        refresh_editor_find(ed);
    } else {
        ed.find_matches.clear();
        ed.find_index = 0;
        ed.find_result.clear();
    }
}

/// 更新文件内查找命中（按行匹配，大小写不敏感）。
fn refresh_editor_find(ed: &mut FileEditorState) {
    let needle = ed.find_text.trim().to_lowercase();
    ed.find_matches.clear();
    if needle.is_empty() {
        ed.find_index = 0;
        ed.find_result.clear();
        return;
    }
    if ed.kind == "text" || ed.kind == "hex" {
        for (i, line) in ed.content.lines().enumerate() {
            if line.to_lowercase().contains(&needle) {
                ed.find_matches.push(i + 1);
            }
        }
    }
    if ed.find_matches.is_empty() {
        ed.find_index = 0;
        ed.find_result = "无匹配".into();
    } else {
        if ed.find_index >= ed.find_matches.len() {
            ed.find_index = 0;
        }
        ed.find_result = format!(
            "{} / {} 处（第 {} 行）",
            ed.find_index + 1,
            ed.find_matches.len(),
            ed.find_matches[ed.find_index]
        );
    }
}

/// 压缩包当前层按 archive_dir 过滤后的可见条目（目录项按层级前缀直接子项显示）。
fn json_kind(v: &serde_json::Value) -> i32 {
    match v {
        serde_json::Value::Object(_) => 0,
        serde_json::Value::Array(_) => 1,
        serde_json::Value::String(_) => 2,
        serde_json::Value::Number(_) => 3,
        serde_json::Value::Bool(_) => 4,
        serde_json::Value::Null => 5,
    }
}

fn json_preview(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(m) => format!("{{… {} 个字段}}", m.len()),
        serde_json::Value::Array(a) => format!("[… {} 项]", a.len()),
        serde_json::Value::String(t) => {
            let mut t = t.clone();
            if t.chars().count() > 80 {
                t = t.chars().take(80).collect::<String>() + "…";
            }
            format!("\"{t}\"")
        }
        other => other.to_string(),
    }
}

fn json_has_children(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(m) => !m.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        _ => false,
    }
}

/// 子树中是否有节点（键名或值预览）包含检索词。
fn json_subtree_matches(v: &serde_json::Value, key: &str, query: &str) -> bool {
    if key.to_lowercase().contains(query) || json_preview(v).to_lowercase().contains(query) {
        return true;
    }
    match v {
        serde_json::Value::Object(m) => m
            .iter()
            .any(|(k, child)| json_subtree_matches(child, k, query)),
        serde_json::Value::Array(a) => a
            .iter()
            .enumerate()
            .any(|(i, child)| json_subtree_matches(child, &format!("[{i}]"), query)),
        _ => false,
    }
}

fn walk_json(
    v: &serde_json::Value,
    key: String,
    path: String,
    depth: i32,
    expanded: &HashSet<String>,
    query: &str,
    out: &mut Vec<JsonTreeRow>,
) {
    if out.len() >= 500 {
        return;
    }
    let has_children = json_has_children(v);
    let searching = !query.is_empty();
    if searching && !json_subtree_matches(v, &key, query) {
        return;
    }
    // 检索时自动展开命中路径；否则按用户展开状态（初始根节点已在展开集合中）。
    let is_expanded = expanded.contains(&path) || (searching && has_children);
    out.push(JsonTreeRow {
        path: path.clone().into(),
        key: key.into(),
        preview: json_preview(v).into(),
        depth,
        kind: json_kind(v),
        has_children,
        expanded: has_children && is_expanded,
    });
    if !has_children || !is_expanded {
        return;
    }
    match v {
        serde_json::Value::Object(m) => {
            for (k, child) in m {
                walk_json(
                    child,
                    k.clone(),
                    format!("{path}.{k}"),
                    depth + 1,
                    expanded,
                    query,
                    out,
                );
            }
        }
        serde_json::Value::Array(a) => {
            for (i, child) in a.iter().enumerate() {
                walk_json(
                    child,
                    format!("[{i}]"),
                    format!("{path}[{i}]"),
                    depth + 1,
                    expanded,
                    query,
                    out,
                );
            }
        }
        _ => {}
    }
}

/// 按 JSON 树路径（$ / $.a / $.a[0]）取值。
fn json_value_at<'a>(root: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut cur = root;
    let mut rest = path.strip_prefix('$')?;
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('.') {
            let end = stripped.find(['.', '[']).unwrap_or(stripped.len());
            cur = cur.get(&stripped[..end])?;
            rest = &stripped[end..];
        } else {
            let stripped = rest.strip_prefix('[')?;
            let end = stripped.find(']')?;
            cur = cur.get(stripped[..end].parse::<usize>().ok()?)?;
            rest = &stripped[end + 1..];
        }
    }
    Some(cur)
}

/// 自检：最近一次 JSON 树复制的文本。
pub(crate) fn last_json_copy_for_test(inner: &Rc<RefCell<Inner>>) -> Option<String> {
    inner.borrow().last_json_copy.clone()
}

fn build_json_rows(source: &str, expanded: &HashSet<String>, query: &str) -> Vec<JsonTreeRow> {
    let Some(v) = parse_json_lenient(source) else {
        return Vec::new();
    };
    let q = query.trim().to_lowercase();
    let mut out = Vec::new();
    walk_json(&v, "$".into(), "$".into(), 0, expanded, &q, &mut out);
    out
}

/// 默认展开前两层容器节点（对应旧版 JSON 树 depth < 2 默认展开）。
fn json_collect_default_expanded(
    v: &serde_json::Value,
    path: &str,
    depth: i32,
    out: &mut HashSet<String>,
) {
    if depth >= 2 || !json_has_children(v) {
        return;
    }
    out.insert(path.to_string());
    match v {
        serde_json::Value::Object(m) => {
            for (k, child) in m {
                json_collect_default_expanded(child, &format!("{path}.{k}"), depth + 1, out);
            }
        }
        serde_json::Value::Array(a) => {
            for (i, child) in a.iter().enumerate() {
                json_collect_default_expanded(child, &format!("{path}[{i}]"), depth + 1, out);
            }
        }
        _ => {}
    }
}

fn json_collect_paths(v: &serde_json::Value, path: &str, out: &mut HashSet<String>) {
    if !json_has_children(v) {
        return;
    }
    out.insert(path.to_string());
    match v {
        serde_json::Value::Object(m) => {
            for (k, child) in m {
                json_collect_paths(child, &format!("{path}.{k}"), out);
            }
        }
        serde_json::Value::Array(a) => {
            for (i, child) in a.iter().enumerate() {
                json_collect_paths(child, &format!("{path}[{i}]"), out);
            }
        }
        _ => {}
    }
}

/// 压缩率（压缩后/原始）；目录或未知压缩大小时留空。
fn archive_ratio(size: u64, compressed: u64) -> String {
    if size == 0 || compressed == 0 {
        return String::new();
    }
    format!("{:.0}%", compressed as f64 * 100.0 / size as f64)
}

/// 自检：压缩率格式化。
pub(crate) fn archive_ratio_for_test(size: u64, compressed: u64) -> String {
    archive_ratio(size, compressed)
}

/// 按文件名与目录语义映射图标与色调（对齐原版 `ui/src/lib/fileKind.ts` + `fileIcon.tsx`）。
/// 色调：0=灰 1=琥珀 2=主题青绿 3=绿 4=蓝 5=橙 6=紫 7=红。
fn classify_file_icon(name: &str, is_dir: bool, expanded: bool) -> (&'static str, i32) {
    let trimmed = name.trim_matches(['/', '\\']);
    let lower = trimmed.to_ascii_lowercase();
    if is_dir {
        if trimmed.len() == 2 && trimmed.ends_with(':') {
            return ("hard-drive", 2);
        }
        return match lower.as_str() {
            "home" | "root" | "users" => ("home", 4),
            "etc" | ".config" | "config" | "conf" | ".vscode" | ".idea" => ("folder-cog", 0),
            ".ssh" | "ssh" | "keys" | "certs" | "ssl" | "tls" => ("folder-key", 1),
            ".git" | ".github" | ".gitlab" => ("folder-git", 2),
            "boot" | "dev" | "proc" | "sys" | "run" | "srv" | "usr" | "opt" | "var" | "mnt"
            | "snap" | "lib" | "lib32" | "lib64" | "libx32" => ("server", 4),
            "bin" | "sbin" => ("terminal", 3),
            "media" | "images" | "img" | "assets" | "pictures" => ("file-image", 3),
            "tmp" | "temp" | "cache" | ".cache" => ("clock", 0),
            "node_modules" | "packages" | "vendor" | "dist" | "build" | "target" => {
                ("package", 1)
            }
            "data" | "db" | "database" | "mysql" | "postgres" | "redis" => ("database", 4),
            "logs" | "log" => ("file-text", 1),
            _ => (if expanded { "folder-open" } else { "folder" }, 1),
        };
    }
    match lower.as_str() {
        ".bashrc" | ".zshrc" | ".profile" | ".bash_profile" | ".zprofile" | ".zshenv"
        | "makefile" | "cmakelists.txt" | "justfile" | "jenkinsfile" => return ("terminal", 3),
        "dockerfile" | "containerfile" | "docker-compose.yml" | "docker-compose.yaml"
        | "compose.yml" | "compose.yaml" => return ("package", 4),
        "cargo.toml" | "package.json" | "go.mod" | "pom.xml" | "requirements.txt" => {
            return ("package", 1)
        }
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitconfig" => {
            return ("folder-git", 5)
        }
        ".env" | ".env.local" | ".env.example" | ".env.production" => return ("shield-check", 3),
        _ => {}
    }
    if lower.ends_with(".tar.gz")
        || lower.ends_with(".tar.bz2")
        || lower.ends_with(".tar.xz")
        || lower.ends_with(".tar.zst")
    {
        return ("file-archive", 1);
    }
    let ext = lower.rsplit('.').next().unwrap_or("");
    match ext {
        "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" => ("terminal", 3),
        "json" | "jsonc" | "json5" | "jsonl" | "yaml" | "yml" | "toml" | "ini" | "conf"
        | "cfg" | "properties" | "xml" => ("braces", 1),
        "zip" | "jar" | "war" | "ear" | "apk" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2"
        | "xz" | "zst" | "cab" | "whl" | "nupkg" | "vsix" => ("file-archive", 1),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" | "tif" | "tiff"
        | "avif" | "heic" => ("file-image", 3),
        "rs" => ("file-code", 7),
        "html" | "htm" | "css" | "scss" | "less" | "vue" | "svelte" | "jsx" | "tsx" | "js"
        | "mjs" | "cjs" | "java" => ("file-code", 5),
        "ts" | "mts" | "py" | "go" | "rb" | "php" | "cs" | "swift" | "kt" | "c" | "h" | "cc"
        | "cpp" | "hpp" | "lua" | "pl" | "dart" | "zig" | "slint" => ("file-code", 4),
        "md" | "markdown" | "txt" | "log" | "out" | "err" | "csv" | "tsv" | "diff" | "patch" => {
            ("file-text", 0)
        }
        "pdf" => ("file-text", 7),
        "doc" | "docx" | "rtf" => ("file-text", 4),
        "xls" | "xlsx" | "ods" => ("file-text", 3),
        "ppt" | "pptx" => ("file-text", 5),
        "db" | "sqlite" | "sqlite3" | "sql" | "dump" | "duckdb" => ("database", 4),
        "key" | "pem" | "ppk" | "pub" | "p12" | "pfx" => ("key", 1),
        "crt" | "cer" | "der" | "csr" => ("shield", 3),
        "gpg" | "asc" | "kdbx" => ("lock", 7),
        "exe" | "msi" | "dll" | "so" | "dylib" | "bin" | "elf" | "class" | "dat" | "iso"
        | "img" | "deb" | "rpm" => ("binary", 5),
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "mp3" | "wav" | "flac" | "ogg" => {
            ("file-image", 6)
        }
        _ => ("file", 0),
    }
}

fn archive_visible_entries(ed: &FileEditorState) -> Vec<(ArchiveEntryDto, String)> {
    let dir = ed.archive_dir.trim_matches('/');
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let query = ed.archive_query.trim().to_lowercase();
    if !query.is_empty() {
        // 有检索词时跨层级过滤全部条目。
        return ed
            .archive_entries
            .iter()
            .filter(|e| e.path.to_lowercase().contains(&query))
            .map(|e| (e.clone(), e.path.trim_matches('/').to_string()))
            .collect();
    }
    let mut dirs: std::collections::BTreeMap<String, (ArchiveEntryDto, String)> =
        std::collections::BTreeMap::new();
    let mut files: Vec<(ArchiveEntryDto, String)> = Vec::new();
    for e in &ed.archive_entries {
        let norm = e.path.trim_matches('/');
        if norm.is_empty() {
            continue;
        }
        let rel = if prefix.is_empty() {
            norm
        } else if let Some(rest) = norm.strip_prefix(&prefix) {
            rest
        } else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        if let Some((first, _)) = rel.split_once('/') {
            // ZIP/JAR 常省略显式目录项（仅含 io/netty/Foo.class）：自动合成直接子目录节点以便逐层展开。
            let dir_path = if prefix.is_empty() {
                first.to_string()
            } else {
                format!("{prefix}{first}")
            };
            dirs.entry(dir_path.clone()).or_insert_with(|| {
                (
                    ArchiveEntryDto {
                        path: dir_path.clone(),
                        name: first.to_string(),
                        is_dir: true,
                        size: 0,
                        compressed_size: 0,
                        is_archive: false,
                    },
                    dir_path,
                )
            });
        } else if e.is_dir {
            let dir_path = norm.to_string();
            dirs.insert(dir_path.clone(), (e.clone(), dir_path));
        } else {
            files.push((e.clone(), norm.to_string()));
        }
    }
    files.sort_by(|a, b| a.0.name.to_lowercase().cmp(&b.0.name.to_lowercase()));
    let mut out: Vec<(ArchiveEntryDto, String)> = dirs.into_values().collect();
    out.extend(files);
    out
}

fn open_file_editor_for_item(ui: &AppWindow, st: &mut Inner, idx: usize, item: FileItem) {
    let (tab_id, proto, sid) = {
        let s = &st.sessions[idx];
        (s.id, s.protocol, s.service_sid.clone())
    };
    open_file_editor_path(ui, st, Some(tab_id), proto, sid, item.path, item.name);
}

/// `--view workspace-transfers` preview: generate a small real local-copy task
/// (completed) plus a real failing local-copy (failed) through the service.
fn seed_preview_transfers(st: &Inner) {
    let dir = st.backend.data_dir().join("preview-transfer");
    let _ = std::fs::create_dir_all(&dir);
    let src = dir.join("deploy-bundle.bin");
    if !src.is_file() {
        let block = vec![b'J'; 1024 * 1024];
        let _ = std::fs::write(&src, &block);
    }
    let dst = dir.join("deploy-bundle-copy.bin");
    let bad = dir.join("missing-dir").join("broken-copy.bin");
    let from = src.to_string_lossy().to_string();
    let to = dst.to_string_lossy().to_string();
    let bad_to = bad.to_string_lossy().to_string();
    let service = st.backend.service().clone();
    st.backend.handle().spawn(async move {
        let _ = service.local_copy(&from, &to).await;
        let _ = service.local_copy(&from, &bad_to).await;
    });
}

fn spawn_file_job_ui(st: &mut Inner, job: FileJob, tab_id: Option<i32>, refresh_dir: bool) -> u64 {
    let is_remote_transfer = matches!(
        &job,
        FileJob::Upload { proto, .. }
            | FileJob::Download { proto, .. }
            | FileJob::UploadDir { proto, .. }
            | FileJob::DownloadDir { proto, .. }
            | FileJob::UploadCompressed { proto, .. }
            | FileJob::DownloadCompressed { proto, .. }
            if *proto != Protocol::Local
    );
    if is_remote_transfer {
        // 发起远端上传/下载时自动展开右侧「传输」侧边栏，便于实时查看进度与断点暂停/继续/重试。
        if let Some(idx) = tab_id
            .and_then(|tid| st.sessions.iter().position(|s| s.id == tid))
            .or_else(|| st.active_index())
        {
            if st.sessions[idx].right_panel != 4 {
                st.sessions[idx].right_panel = 4;
                st.transfers_dirty = true;
                defer_ui_action(st, |ui| ui.set_ws_right_panel(4));
            }
        }
    }
    let token = st.backend.next_token();
    if tab_id.is_some() {
        st.pending_file_ops.insert(
            token,
            PendingFileOp {
                tab_id,
                refresh_dir,
            },
        );
    }
    st.backend.spawn_file_job(token, job);
    token
}

// ── metrics / AI panel / forwarding helpers ───────────────────────────────

fn metrics_str(payload: &serde_json::Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn metrics_f64(payload: &serde_json::Value, key: &str) -> f64 {
    payload.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

fn parse_metrics_payload(payload: &serde_json::Value) -> Option<MetricsData> {
    if !payload.is_object() {
        return None;
    }
    let host = metrics_str(payload, "sysHost");
    if host.is_empty() && payload.get("cpuText").is_none() && payload.get("memText").is_none() {
        return None;
    }
    let cores: Vec<f32> = payload
        .get("cpuCores")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| {
                    x.as_f64()
                        .or_else(|| {
                            x.as_str()
                                .and_then(|s| s.trim().trim_end_matches('%').parse::<f64>().ok())
                        })
                        .or_else(|| x.as_u64().map(|u| u as f64))
                })
                .map(|v| v.clamp(0.0, 100.0) as f32)
                .collect()
        })
        .unwrap_or_default();
    let cpu_raw = metrics_f64(payload, "cpuPct");
    // Service payload: cpuPct = sysinfo global_cpu_usage()/100 (0..1).
    // Accept 0..100 percentage too for synthetic payloads.
    let cpu_pct = if cpu_raw <= 1.5 {
        (cpu_raw * 100.0) as f32
    } else {
        cpu_raw as f32
    }
    .clamp(0.0, 100.0);
    let core_count = payload
        .get("cpuCoreCount")
        .and_then(|v| v.as_u64())
        .map(|v| v as i32)
        .unwrap_or(cores.len() as i32);
    Some(MetricsData {
        host,
        os: metrics_str(payload, "sysOs"),
        kernel: metrics_str(payload, "sysKernel"),
        uptime: metrics_str(payload, "sysUptime"),
        timezone: metrics_str(payload, "timezone"),
        cpu_text: metrics_str(payload, "cpuText"),
        cpu_pct,
        cpu_core_count: core_count,
        cores,
        mem_ratio: metrics_f64(payload, "memRatio").clamp(0.0, 1.0) as f32,
        mem_text: metrics_str(payload, "memText"),
        mem_used: metrics_str(payload, "memUsed"),
        mem_cached: metrics_str(payload, "memCached"),
        mem_free: metrics_str(payload, "memFree"),
        disk_ratio: metrics_f64(payload, "diskRatio").clamp(0.0, 1.0) as f32,
        disk_text: metrics_str(payload, "diskText"),
        disk_read: metrics_str(payload, "diskRead"),
        disk_write: metrics_str(payload, "diskWrite"),
        disk_fs: metrics_str(payload, "diskFs"),
        net_up: metrics_str(payload, "netUp"),
        net_down: metrics_str(payload, "netDown"),
        net_up_total: metrics_str(payload, "netUpTotal"),
        net_down_total: metrics_str(payload, "netDownTotal"),
    })
}

fn metrics_updated_label() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 86400;
    format!(
        "更新于 {:02}:{:02}:{:02} UTC",
        s / 3600,
        (s % 3600) / 60,
        s % 60
    )
}

fn empty_metrics_view(proto: &str, source: &str) -> MetricsView {
    MetricsView {
        has_data: false,
        loading: false,
        error: "".into(),
        source_label: source.into(),
        proto: proto.into(),
        host: "".into(),
        os: "".into(),
        kernel: "".into(),
        uptime: "".into(),
        timezone: "".into(),
        cpu_text: "—".into(),
        cpu_pct: 0.0,
        cpu_core_count: 0,
        mem_pct_label: "0%".into(),
        mem_ratio: 0.0,
        mem_text: "—".into(),
        mem_used: "—".into(),
        mem_cached: "—".into(),
        mem_free: "—".into(),
        disk_pct_label: "0%".into(),
        disk_ratio: 0.0,
        disk_text: "—".into(),
        disk_read: "—".into(),
        disk_write: "—".into(),
        disk_fs: "".into(),
        net_up: "—".into(),
        net_down: "—".into(),
        net_up_total: "—".into(),
        net_down_total: "—".into(),
        updated_label: "".into(),
    }
}

fn push_metrics_ui(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    let source = match s.protocol {
        Protocol::Local => "本机",
        Protocol::Ssh => "远端",
        _ => "来源",
    };
    let mut view = empty_metrics_view(s.protocol.as_str(), source);
    let mut cores: Vec<f32> = Vec::new();
    if !s.can_monitor() {
        view.error = "仅 SSH / Local 会话支持监控".into();
    } else if s.phase != Phase::Ready {
        view.error = "会话尚未就绪，监控将在连接建立后开始".into();
    } else if let Some(err) = &s.metrics_error {
        view.error = err.clone().into();
    } else if let Some(m) = &s.metrics {
        view.has_data = true;
        view.host = m.host.clone().into();
        view.os = m.os.clone().into();
        view.kernel = m.kernel.clone().into();
        view.uptime = m.uptime.clone().into();
        view.timezone = m.timezone.clone().into();
        view.cpu_text = if m.cpu_text.is_empty() {
            format!("{:.0}%", m.cpu_pct).into()
        } else {
            m.cpu_text.clone().into()
        };
        view.cpu_pct = m.cpu_pct;
        view.cpu_core_count = m.cpu_core_count;
        view.mem_pct_label = format!("{:.0}%", m.mem_ratio * 100.0).into();
        view.mem_ratio = m.mem_ratio;
        view.mem_text = m.mem_text.clone().into();
        view.mem_used = m.mem_used.clone().into();
        view.mem_cached = m.mem_cached.clone().into();
        view.mem_free = m.mem_free.clone().into();
        view.disk_pct_label = format!("{:.0}%", m.disk_ratio * 100.0).into();
        view.disk_ratio = m.disk_ratio;
        view.disk_text = m.disk_text.clone().into();
        view.disk_read = m.disk_read.clone().into();
        view.disk_write = m.disk_write.clone().into();
        view.disk_fs = m.disk_fs.clone().into();
        view.net_up = m.net_up.clone().into();
        view.net_down = m.net_down.clone().into();
        view.net_up_total = m.net_up_total.clone().into();
        view.net_down_total = m.net_down_total.clone().into();
        view.updated_label = metrics_updated_label().into();
        cores = m.cores.clone();
    } else {
        view.loading = true;
    }
    ui.set_ws_metrics(view);
    ui.set_ws_metrics_cores(model(cores));
}

/// Enable metrics collection only for the visible active monitorable session.
fn sync_metrics_watch(st: &mut Inner) {
    let desired: Option<String> = if st.page == 1 {
        st.active_index().and_then(|idx| {
            let s = &st.sessions[idx];
            if s.phase == Phase::Ready && s.right_panel == 1 && s.can_monitor() && !s.graphics() {
                s.service_sid.clone()
            } else {
                None
            }
        })
    } else {
        None
    };
    if st.metrics_watched == desired {
        return;
    }
    if let Some(old) = st.metrics_watched.take() {
        let _ = st.backend.service().set_metrics_watch(&old, false);
    }
    if let Some(new) = desired {
        // Entering the monitor panel starts in the loading state until the
        // service pushes its first sample for the watched session.
        if let Some(idx) = session_index_by_sid(st, &new) {
            st.sessions[idx].metrics = None;
            st.sessions[idx].metrics_error = None;
        }
        match st.backend.service().set_metrics_watch(&new, true) {
            Ok(()) => st.metrics_watched = Some(new),
            Err(e) => {
                if let Some(idx) = session_index_by_sid(st, &new) {
                    st.sessions[idx].metrics_error = Some(format!("无法启动监控：{e}"));
                }
            }
        }
    }
}

fn ai_has_pending_confirm(chat: &AiChatState) -> bool {
    chat.items
        .iter()
        .any(|i| i.kind == AiItemKind::Tool && i.status == "pending-confirm")
}

fn ai_can_send(chat: &AiChatState) -> bool {
    !chat.in_flight
        && !ai_has_pending_confirm(chat)
        && (!chat.input.trim().is_empty() || !chat.images.is_empty())
}

fn ai_risk_kind(risk: &str) -> i32 {
    match risk.trim().to_ascii_lowercase().as_str() {
        "readonly" => 0,
        "write" => 1,
        "dangerous" => 2,
        _ => 3,
    }
}

fn ai_status_kind(status: &str) -> i32 {
    match status {
        "pending-confirm" => 0,
        "running" => 1,
        "success" => 2,
        "failed" => 3,
        "denied" => 4,
        "cancelled" => 5,
        _ => 6,
    }
}

fn build_ai_rows(chat: &AiChatState) -> Vec<AiItemRow> {
    let streaming_idx = if chat.in_flight {
        chat.items.iter().rposition(|i| {
            i.kind == AiItemKind::Assistant
                && (i.request_id == 0 || Some(i.request_id) == chat.streaming_request)
        })
    } else {
        None
    };
    chat.items
        .iter()
        .enumerate()
        .map(|(index, item)| AiItemRow {
            index: index as i32,
            kind: match item.kind {
                AiItemKind::User => 0,
                AiItemKind::Assistant => 1,
                AiItemKind::Thinking => 2,
                AiItemKind::Tool => 3,
                AiItemKind::Error => 4,
            },
            text: item.text.clone().into(),
            streaming: streaming_idx == Some(index),
            thinking_expanded: item.expanded,
            thinking_chars: item.text.chars().count().min(i32::MAX as usize) as i32,
            request_id: item.request_id.min(i32::MAX as u64) as i32,
            call_id: item.call_id.clone().into(),
            tool_server: item.server.clone().into(),
            tool_name: item.tool.clone().into(),
            tool_risk: item.risk.clone().into(),
            risk_kind: ai_risk_kind(&item.risk),
            tool_status: item.status.clone().into(),
            status_kind: ai_status_kind(&item.status),
            args_summary: item.args_summary.clone().into(),
            result_summary: item.result_summary.clone().into(),
            pending_confirm: item.kind == AiItemKind::Tool && item.status == "pending-confirm",
            result_expanded: item.result_expanded,
        })
        .collect()
}

fn push_ai_ui(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    ui.set_ws_ai_items(model(build_ai_rows(&s.ai)));
    let image_rows: Vec<AiImageRow> =
        s.ai.images
            .iter()
            .enumerate()
            .map(|(index, img)| AiImageRow {
                index: index as i32,
                name: img.name.clone().into(),
                preview: decode_attachment_preview(&img.mime, &img.base64).unwrap_or_default(),
            })
            .collect();
    ui.set_ws_ai_images(model(image_rows));
    ui.set_ws_ai_in_flight(s.ai.in_flight);
    ui.set_ws_ai_input(s.ai.input.clone().into());
    ui.set_ws_ai_can_send(ai_can_send(&s.ai));
    ui.set_ws_ai_status(backend::ai_status_label(&st.app_settings.ai).into());
    ui.set_ws_ai_scroll_request(s.ai.scroll_tick);
}

fn ai_target_session_idx(st: &Inner, session_id: Option<&str>, request_id: u64) -> Option<usize> {
    if let Some(sid) = session_id {
        return session_index_by_sid(st, sid);
    }
    if let Some(idx) = st
        .sessions
        .iter()
        .position(|s| s.ai.streaming_request == Some(request_id))
    {
        return Some(idx);
    }
    st.active_index()
}

/// Returns false for a late/out-of-order event from a stopped/cleared round.
fn ai_accept_request(s: &mut Session, request_id: u64) -> bool {
    if request_id != 0 && request_id < s.ai.min_request_id {
        return false;
    }
    if request_id > s.ai.max_request_id {
        s.ai.max_request_id = request_id;
    }
    true
}

fn ai_begin_request(s: &mut Session, request_id: u64) {
    if s.ai.streaming_request.is_none() {
        s.ai.streaming_request = Some(request_id);
    }
    s.ai.in_flight = true;
    for it in s.ai.items.iter_mut() {
        if it.kind == AiItemKind::Assistant && it.request_id == 0 {
            it.request_id = request_id;
        }
    }
}

thread_local! {
    static TEST_CLIPBOARD_IMAGE: RefCell<Option<Result<Option<String>, String>>> =
        const { RefCell::new(None) };
}

/// 自检专用：注入剪贴板图片读取结果（None 表示无图片，Some(base64) 为 PNG）。
pub(crate) fn set_clipboard_image_for_test(value: Option<Result<Option<String>, String>>) {
    TEST_CLIPBOARD_IMAGE.with(|cell| *cell.borrow_mut() = value);
}

/// 读取系统剪贴板中的图片（Windows 通过 STA PowerShell 导出 PNG base64；其它平台明确不支持）。
fn read_clipboard_image_base64() -> Result<Option<String>, String> {
    if let Some(v) = TEST_CLIPBOARD_IMAGE.with(|cell| cell.borrow_mut().take()) {
        return v;
    }
    #[cfg(windows)]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; $img=[System.Windows.Forms.Clipboard]::GetImage(); if ($null -eq $img) { exit 2 }; $ms=New-Object System.IO.MemoryStream; $img.Save($ms,[System.Drawing.Imaging.ImageFormat]::Png); [Console]::Out.Write([Convert]::ToBase64String($ms.ToArray()))";
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-STA", "-NonInteractive", "-Command", script])
            .output()
            .map_err(|e| format!("调用 PowerShell 读取剪贴板失败：{e}"))?;
        if out.status.code() == Some(2) {
            return Ok(None);
        }
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("PowerShell 剪贴板读取失败：{}", err.trim()));
        }
        let b64 = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if b64.is_empty() {
            Ok(None)
        } else {
            Ok(Some(b64))
        }
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

/// 校验并追加一张图片附件（上限 4 张、≤4MB）。
fn append_ai_attachment(
    s: &mut Session,
    mime: &str,
    base64: String,
    name: &str,
) -> Result<(), String> {
    if s.ai.images.len() >= 4 {
        return Err("单次最多附加 4 张图片".into());
    }
    let raw_len = base64::engine::general_purpose::STANDARD
        .decode(&base64)
        .map(|v| v.len())
        .unwrap_or_else(|_| base64.len() * 3 / 4);
    if raw_len > 4 * 1024 * 1024 {
        return Err(format!("图片 {name} 超过 4MB 限制，已跳过"));
    }
    s.ai.images.push(AiAttachmentState {
        mime: mime.to_string(),
        base64,
        name: name.to_string(),
    });
    Ok(())
}

fn ai_read_image_file(path: &std::path::Path) -> Result<AiAttachmentState, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("读取图片信息失败：{e}"))?;
    if meta.len() > 4 * 1024 * 1024 {
        return Err("超过 4MB 限制".into());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => return Err("仅支持 PNG / JPEG / WebP / GIF 图片".into()),
    };
    let bytes = std::fs::read(path).map_err(|e| format!("读取图片失败：{e}"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();
    Ok(AiAttachmentState {
        mime: mime.to_string(),
        base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        name,
    })
}

/// 尝试把剪贴板图片附加到当前 AI 输入框；返回 true 表示已处理/已消费该粘贴动作。
fn paste_clipboard_image_into_ai(ui: &AppWindow, st: &mut Inner) -> bool {
    let Some(idx) = st.active_index() else {
        return false;
    };
    if st.sessions[idx].right_panel != 2 {
        return false;
    }
    if st.sessions[idx].ai.in_flight {
        notify(ui, &st.toast_gen, "AI 正在处理中，请先停止后再粘贴图片");
        return true;
    }
    if st.sessions[idx].ai.images.len() >= 4 {
        notify(ui, &st.toast_gen, "单次最多附加 4 张图片");
        return true;
    }
    match read_clipboard_image_base64() {
        Ok(Some(b64)) => {
            let session = &mut st.sessions[idx];
            match append_ai_attachment(session, "image/png", b64, "截图.png") {
                Ok(()) => {
                    push_workspace(ui, st);
                    notify(ui, &st.toast_gen, "已从剪贴板粘贴截图");
                }
                Err(e) => notify(ui, &st.toast_gen, e),
            }
            true
        }
        Ok(None) => false,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("读取剪贴板图片失败：{e}"));
            false
        }
    }
}

fn ai_send_text(ui: &AppWindow, st: &mut Inner, text: &str) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let trimmed = text.trim().to_string();
    let attached_count = st.sessions[idx].ai.images.len();
    if trimmed.is_empty() && attached_count == 0 {
        return;
    }
    if st.sessions[idx].ai.in_flight {
        notify(ui, &st.toast_gen, "AI 正在处理中，请先停止或等待完成");
        return;
    }
    if ai_has_pending_confirm(&st.sessions[idx].ai) {
        notify(ui, &st.toast_gen, "请先处理等待中的工具确认");
        return;
    }
    let ai_cfg = st.backend.service().get_settings().ai;
    if let Err(msg) = backend::ai_ready_check(&ai_cfg) {
        {
            let s = &mut st.sessions[idx];
            let mut item = AiItem::new(AiItemKind::Error);
            item.text = msg;
            s.ai.items.push(item);
            s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
        }
        push_workspace(ui, st);
        notify(ui, &st.toast_gen, "AI 未就绪：请检查 设置 → AI 助手");
        return;
    }
    let prompt_text = if trimmed.is_empty() {
        "请分析附带的图片内容并给出建议。".to_string()
    } else {
        trimmed
    };
    let images: Vec<jsh_protocol::AiImageAttachment> = st.sessions[idx]
        .ai
        .images
        .iter()
        .map(|a| jsh_protocol::AiImageAttachment {
            mime_type: a.mime.clone(),
            base64: a.base64.clone(),
        })
        .collect();
    let images_arg = if images.is_empty() {
        None
    } else {
        Some(images)
    };
    let sid = st.sessions[idx].service_sid.clone();
    match st
        .backend
        .service()
        .ai_prompt(&prompt_text, sid.as_deref(), images_arg)
    {
        Ok(()) => {
            {
                let s = &mut st.sessions[idx];
                let mut user = AiItem::new(AiItemKind::User);
                user.text = prompt_text;
                s.ai.items.push(user);
                let assistant = AiItem::new(AiItemKind::Assistant);
                s.ai.items.push(assistant);
                s.ai.input.clear();
                s.ai.images.clear();
                s.ai.in_flight = true;
                s.ai.streaming_request = None;
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
            }
            ui.set_ws_ai_input("".into());
            push_workspace(ui, st);
        }
        Err(e) => {
            {
                let s = &mut st.sessions[idx];
                let mut item = AiItem::new(AiItemKind::Error);
                item.text = format!("发送失败：{e}");
                s.ai.items.push(item);
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
            }
            push_workspace(ui, st);
            notify(ui, &st.toast_gen, format!("AI 请求失败：{e}"));
        }
    }
}

fn parse_forward_rows(values: Vec<serde_json::Value>) -> Vec<ForwardData> {
    values
        .into_iter()
        .filter_map(|v| {
            let id = v
                .get("id")
                .and_then(|x| x.as_u64())
                .or_else(|| v.get("id").and_then(|x| x.as_i64()).map(|i| i as u64))?;
            let kind = v
                .get("kind")
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| "转发".to_string());
            let desc = v
                .get("desc")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            Some(ForwardData { id, kind, desc })
        })
        .collect()
}

fn refresh_forwards_for_session(st: &mut Inner, idx: usize) {
    let sid = st.sessions[idx].service_sid.clone();
    let rows = if st.sessions[idx].protocol == Protocol::Ssh {
        match sid {
            Some(sid) => parse_forward_rows(st.backend.service().list_forwards(&sid)),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    st.sessions[idx].forwards = rows;
    st.sessions[idx].forwards_loaded = true;
}

fn push_forwards_ui(ui: &AppWindow, st: &Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let s = &st.sessions[idx];
    let rows: Vec<ForwardRow> = s
        .forwards
        .iter()
        .map(|f| ForwardRow {
            id: f.id.min(i32::MAX as u64) as i32,
            kind: f.kind.clone().into(),
            desc: f.desc.clone().into(),
        })
        .collect();
    ui.set_ws_forwards(model(rows));
    ui.set_ws_forward_kind(s.forward_kind);
    ui.set_ws_forward_listen(s.forward_listen.clone().into());
    ui.set_ws_forward_target(s.forward_target.clone().into());
    let ready = s.protocol == Protocol::Ssh && s.phase == Phase::Ready && s.service_sid.is_some();
    ui.set_ws_forward_session_ready(ready);
    ui.set_ws_agent_forwarding(st.agent_forwarding);
}

fn validate_forward_host_port(raw: &str, label: &str) -> Result<(), String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    let (host, port) = t
        .rsplit_once(':')
        .ok_or_else(|| format!("{label}格式应为 host:port"))?;
    let host = host.trim().trim_matches(|c| c == '[' || c == ']');
    if host.is_empty() {
        return Err(format!("{label}缺少主机名"));
    }
    let port_num: u16 = port
        .trim()
        .parse()
        .map_err(|_| format!("{label}端口无效（应为 1-65535）"))?;
    if port_num == 0 {
        return Err(format!("{label}端口必须在 1-65535"));
    }
    Ok(())
}

/// Validate the port-forward form; returns normalized `(listen, target)`.
pub(crate) fn validate_forward_form(
    kind: i32,
    listen: &str,
    target: &str,
) -> Result<(String, String), String> {
    if !matches!(kind, 0..=2) {
        return Err("无效的转发类型".to_string());
    }
    let listen = listen.trim().to_string();
    validate_forward_host_port(&listen, "监听地址")?;
    if kind == 2 {
        Ok((listen, String::new()))
    } else {
        let target = target.trim().to_string();
        validate_forward_host_port(&target, "目标地址")?;
        Ok((listen, target))
    }
}

fn provider_defaults(provider: &str) -> (&'static str, &'static str, &'static str) {
    match provider {
        "Anthropic" => (
            "https://api.anthropic.com/v1",
            "claude-3-5-sonnet-latest",
            "4096",
        ),
        "Ollama" => ("http://localhost:11434", "llama3.2", "4096"),
        "Echo" => ("", "", "4096"),
        _ => ("https://api.openai.com/v1", "gpt-4o-mini", "4096"),
    }
}

fn build_ai_form_view(st: &Inner) -> AiFormView {
    let f = &st.ai_draft;
    let need_key = matches!(f.provider.as_str(), "OpenAI" | "Anthropic");
    let show_text_fields = f.provider != "Echo";
    let key_status = if !f.key_input.trim().is_empty() {
        "将保存新密钥（不回显）".to_string()
    } else if f.key_clear {
        "保存后将清除已保存密钥".to_string()
    } else if f.has_key {
        "已保存密钥（留空保留原 Key）".to_string()
    } else {
        "未设置密钥（仅保存在本机，不写入日志）".to_string()
    };
    let key_placeholder = if f.has_key && !f.key_clear {
        "已保存（留空保留原 Key）"
    } else if need_key {
        "sk-…"
    } else {
        "无需密钥"
    };
    AiFormView {
        enabled: f.enabled,
        provider: f.provider.clone().into(),
        base_url: f.base_url.clone().into(),
        model: f.model.clone().into(),
        key_input: f.key_input.clone().into(),
        key_placeholder: key_placeholder.into(),
        key_status: key_status.into(),
        key_clear_pending: f.key_clear,
        key_can_clear: f.has_key || !f.key_input.is_empty() || f.key_clear,
        show_base_url: show_text_fields,
        show_key: need_key,
        show_model: show_text_fields,
        show_max_tokens: f.provider == "Anthropic",
        max_tokens: f.max_tokens.clone().into(),
        system_prompt: f.system_prompt.clone().into(),
        prompt_preset: f.prompt_preset.clone().into(),
        thinking: f.thinking.clone().into(),
        allowed_hosts: f.allowed_hosts.clone().into(),
        allow_read_terminal: f.allow_read_terminal,
        allow_write_terminal: f.allow_write_terminal,
        allow_list_sessions: f.allow_list_sessions,
        allow_file_list: f.allow_file_list,
        allow_file_read: f.allow_file_read,
        require_confirm_write: f.require_confirm_write,
        auto_tools: f.auto_tools_enabled,
        max_rounds: f.max_rounds.clone().into(),
        max_calls: f.max_calls.clone().into(),
        test_busy: st.ai_test_busy,
        test_status: st.ai_test_status.clone().into(),
        status_text: backend::ai_status_label(&st.app_settings.ai).into(),
        fetched_models: model(
            st.ai_fetched_models
                .iter()
                .map(|m| m.clone().into())
                .collect::<Vec<SharedString>>(),
        ),
    }
}

fn push_ai_settings_ui(ui: &AppWindow, st: &Inner) {
    ui.set_ai_form(build_ai_form_view(st));
    ui.set_settings_dirty(st.is_dirty());
}

// ── projection: graphics / MCP / security / about settings ────────────────

fn mcp_info_from(info: &jsh_app_service::commands::McpServerInfoDto) -> McpInfoState {
    let tools_text = info
        .tools
        .iter()
        .map(|t| format!("[{}] {} — {}", t.risk, t.name, t.description))
        .collect::<Vec<_>>()
        .join("\n");
    McpInfoState {
        version: info.version.clone(),
        exe_path: info.exe_path.clone(),
        transport: info.transport.clone(),
        running: info.running_as_server,
        tools_count: info.tools.len() as i32,
        tools_text,
        auth_note: info.auth_note.clone(),
        allow_flags: info.allow_flags.join(" · "),
        audit_log_path: info.audit_log_path.clone(),
    }
}

fn mcp_scope_label(s: &McpServerConfig) -> String {
    match &s.scope {
        None => "全量（仅受全局 ToolPolicy 授权约束）".to_string(),
        Some(sc) => {
            let hosts = if sc.allowed_hosts.is_empty() {
                "不限".to_string()
            } else {
                sc.allowed_hosts.join(",")
            };
            let tools = if sc.allowed_tools.is_empty() {
                "不限".to_string()
            } else {
                sc.allowed_tools.join(",")
            };
            let denied = if sc.denied_tools.is_empty() {
                "无".to_string()
            } else {
                sc.denied_tools.join(",")
            };
            format!(
                "主机 {} · 允许工具 {} · 拒绝 {} · 风险上限 {:?}",
                hosts, tools, denied, sc.max_risk
            )
        }
    }
}

fn build_mcp_config_json(st: &Inner) -> (String, String) {
    let kind = st.extra_ui.mcp_client_kind.clamp(0, 4);
    let http_mode = st.extra_ui.mcp_config_mode == 0;
    let exe = st
        .extra_ui
        .mcp_info
        .as_ref()
        .map(|i| i.exe_path.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "jokershell-desktop".into())
        });
    let mut allow: Vec<String> = Vec::new();
    let grant = st
        .extra_draft
        .mcp_http_grant_level
        .trim()
        .to_ascii_lowercase();
    if grant == "write" || grant == "dangerous" {
        allow.push(grant);
    }
    if st.extra_draft.mcp_http_allow_local_fs {
        allow.push("local-fs".into());
    }
    for t in backend::parse_list_text(&st.extra_draft.mcp_allowed_tags) {
        allow.push(format!("tag:{t}"));
    }
    for h in backend::parse_list_text(&st.extra_draft.mcp_allowed_hosts) {
        allow.push(format!("host:{h}"));
    }
    let mut args = vec!["--mcp-server".to_string()];
    if !allow.is_empty() {
        args.push("--mcp-allow".into());
        args.push(allow.join(","));
    }
    // 内置 HTTP 端点：0.0.0.0 / :: 对外展示回环地址，端口夹在 1024..=65535。
    let raw_host = st.extra_draft.mcp_http_host.trim();
    let host = if raw_host.is_empty() || raw_host == "0.0.0.0" || raw_host == "::" {
        "127.0.0.1"
    } else {
        raw_host
    };
    let port = st
        .extra_draft
        .mcp_http_port
        .trim()
        .parse::<u32>()
        .ok()
        .map(|p| p.clamp(1024, 65535))
        .unwrap_or(18923);
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let url = format!("http://{host_part}:{port}/mcp");
    let token = st
        .extra_ui
        .http_visible_token
        .clone()
        .unwrap_or_else(|| "<请点击上方查看历史 Token 或复制首次生成的 Token>".into());
    let vscode = kind == 3;
    let server = if http_mode {
        if vscode {
            serde_json::json!({
                "type": "http",
                "url": url,
                "headers": { "Authorization": format!("Bearer {token}") }
            })
        } else {
            serde_json::json!({
                "url": url,
                "headers": { "Authorization": format!("Bearer {token}") }
            })
        }
    } else if vscode {
        serde_json::json!({
            "type": "stdio",
            "command": exe,
            "args": args
        })
    } else {
        serde_json::json!({
            "command": exe,
            "args": args
        })
    };
    let root_key = if vscode { "servers" } else { "mcpServers" };
    let cfg = serde_json::json!({ root_key: { "jokershell": server } });
    let json = serde_json::to_string_pretty(&cfg).unwrap_or_else(|_| "{}".into());
    let path = match kind {
        0 => "Windows: %APPDATA%\\Claude\\claude_desktop_config.json · macOS: ~/Library/Application Support/Claude/claude_desktop_config.json",
        1 => "全局 ~/.cursor/mcp.json，或项目内 .cursor/mcp.json",
        2 => "%APPDATA%\\Code\\User\\globalStorage\\saoudrizwan.claude-dev\\settings\\cline_mcp_settings.json",
        3 => "工作区 .vscode/mcp.json，或用户级 mcp.json",
        _ => "任何支持 stdio 传输的 MCP 客户端（Continue / Codex / OpenCode 等按各自文档放置）",
    };
    (json, path.to_string())
}

fn build_graphics_form(st: &Inner) -> GraphicsFormView {
    let spec = st.backend.service().runtime().gfx_spec();
    let decode_label = match st.extra_draft.gfx_decode.as_str() {
        "gpu" => "优先 GPU 硬解（失败回退 CPU）",
        "cpu" => "强制 CPU 软件路径",
        _ => "自动（优先 GPU，回退 CPU）",
    };
    let effective = format!(
        "当前服务端图形规格：{}×{} @ {} fps（上限）· 解码偏好：{} · 保存设置后热更新",
        spec.width, spec.height, spec.fps, decode_label
    );
    GraphicsFormView {
        resolution: st.extra_draft.gfx_resolution.clone().into(),
        fps: st.extra_draft.gfx_fps.clone().into(),
        decode: st.extra_draft.gfx_decode.clone().into(),
        effective: effective.into(),
        rdp_share_enabled: st.extra_draft.rdp_share_enabled,
        rdp_share_directory: st.extra_draft.rdp_share_directory.clone().into(),
        rdp_share_read_only: st.extra_draft.rdp_share_read_only,
        rdp_share_confirm: st.extra_ui.rdp_share_confirm.clone().into(),
        gfx_error: st.extra_ui.gfx_error.clone().into(),
    }
}

fn build_mcp_form(st: &Inner) -> McpFormView {
    let rows: Vec<McpRow> = st
        .extra_draft
        .mcp_servers
        .iter()
        .map(|s| {
            let connected = st.extra_ui.mcp_status.contains_key(&s.id);
            let tools = st.extra_ui.mcp_tools.get(&s.id);
            let tools_count = tools.map(|v| v.len() as i32).unwrap_or(0);
            let tools_text = tools
                .map(|list| {
                    list.iter()
                        .map(|(n, d)| format!("• {n} — {d}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            McpRow {
                id: s.id.clone().into(),
                name: s.name.clone().into(),
                command: s.command.clone().into(),
                args_label: backend::args_to_text(&s.args).into(),
                enabled: s.enabled,
                auto_start: s.auto_start,
                connected,
                status: st
                    .extra_ui
                    .mcp_status
                    .get(&s.id)
                    .cloned()
                    .unwrap_or_default()
                    .into(),
                busy: st.extra_ui.mcp_busy.contains(&s.id),
                tools_count,
                tools_expanded: st.extra_ui.mcp_tools_expanded.contains(&s.id),
                tools_text: tools_text.into(),
                scope_label: mcp_scope_label(s).into(),
            }
        })
        .collect();
    let call_servers: Vec<McpRow> = st
        .extra_draft
        .mcp_servers
        .iter()
        .filter(|s| st.extra_ui.mcp_status.contains_key(&s.id))
        .map(|s| McpRow {
            id: s.id.clone().into(),
            name: s.name.clone().into(),
            command: "".into(),
            args_label: "".into(),
            enabled: s.enabled,
            auto_start: s.auto_start,
            connected: true,
            status: "".into(),
            busy: false,
            tools_count: 0,
            tools_expanded: false,
            tools_text: "".into(),
            scope_label: "".into(),
        })
        .collect();
    let ed = st.extra_ui.mcp_editor.as_ref();
    let editor_title = match ed {
        Some(e) if e.original_id.is_some() => "编辑 MCP 服务器",
        Some(_) => "新增 MCP 服务器",
        None => "",
    };
    let (config_json, client_config_path) = build_mcp_config_json(st);
    let (
        server_version,
        server_exe,
        server_transport,
        server_running,
        server_tools_count,
        server_tools_text,
        server_auth_note,
        server_allow_flags,
        server_audit_path,
    ) = match st.extra_ui.mcp_info.as_ref() {
        Some(i) => (
            i.version.clone(),
            i.exe_path.clone(),
            i.transport.clone(),
            i.running,
            i.tools_count,
            i.tools_text.clone(),
            i.auth_note.clone(),
            i.allow_flags.clone(),
            i.audit_log_path.clone(),
        ),
        None => (
            env!("CARGO_PKG_VERSION").to_string(),
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            "stdio".into(),
            false,
            0,
            String::new(),
            String::new(),
            String::new(),
            st.backend
                .data_dir()
                .join("logs")
                .join("mcp-audit.log")
                .display()
                .to_string(),
        ),
    };
    let hs = st.extra_ui.http_status.as_ref();
    let http_status_label = match hs {
        Some(s) if s.running => format!("运行中 · {} · {}", s.bind_addr, s.url),
        Some(s) => format!(
            "已停止 · 配置 {}:{} · 权限 {}",
            s.host, s.port, s.grant_level
        ),
        None => "状态未知（打开设置后自动刷新）".to_string(),
    };
    let http_error = if !st.extra_ui.http_error.is_empty() {
        st.extra_ui.http_error.clone()
    } else {
        hs.and_then(|s| s.last_error.clone()).unwrap_or_default()
    };
    let scope_query = st.extra_ui.mcp_scope_query.trim().to_lowercase();
    let allowed_hosts = backend::parse_list_text(&st.extra_draft.mcp_allowed_hosts);
    let allowed_tags = backend::parse_list_text(&st.extra_draft.mcp_allowed_tags);
    let scope_profiles: Vec<McpScopeProfile> = st
        .model
        .connections
        .iter()
        .filter(|c| {
            scope_query.is_empty()
                || c.name.to_lowercase().contains(&scope_query)
                || c.host.to_lowercase().contains(&scope_query)
                || c.address().to_lowercase().contains(&scope_query)
        })
        .map(|c| {
            let token = if c.name.trim().is_empty() {
                c.address()
            } else {
                c.name.trim().to_string()
            };
            let selected = allowed_hosts
                .iter()
                .any(|h| h == &token || h == &c.host || h == &c.address());
            McpScopeProfile {
                id: c.id,
                name: c.name.clone().into(),
                address: c.address().into(),
                protocol: c.protocol.as_str().into(),
                group: c.group.clone().unwrap_or_default().into(),
                selected,
            }
        })
        .collect();
    let mut tag_names: Vec<String> = Vec::new();
    for c in &st.model.connections {
        if let Some(g) = c.group.as_ref().filter(|g| !g.trim().is_empty()) {
            if !tag_names.contains(g) {
                tag_names.push(g.clone());
            }
        }
    }
    for g in &st.model.groups {
        if !g.trim().is_empty() && !tag_names.contains(g) {
            tag_names.push(g.clone());
        }
    }
    let scope_tags: Vec<McpScopeTag> = tag_names
        .into_iter()
        .map(|t| McpScopeTag {
            selected: allowed_tags.contains(&t),
            name: t.into(),
        })
        .collect();
    McpFormView {
        rows: model(rows),
        editor_open: ed.is_some(),
        editor_title: editor_title.into(),
        edit_id: ed.map(|e| e.id.clone()).unwrap_or_default().into(),
        edit_name: ed.map(|e| e.name.clone()).unwrap_or_default().into(),
        edit_command: ed.map(|e| e.command.clone()).unwrap_or_default().into(),
        edit_args: ed.map(|e| e.args.clone()).unwrap_or_default().into(),
        edit_env: ed.map(|e| e.env.clone()).unwrap_or_default().into(),
        edit_enabled: ed.map(|e| e.enabled).unwrap_or(true),
        edit_auto_start: ed.map(|e| e.auto_start).unwrap_or(false),
        editor_error: st.extra_ui.mcp_editor_error.clone().into(),
        server_version: server_version.into(),
        server_exe: server_exe.into(),
        server_transport: server_transport.into(),
        server_running,
        server_tools_count,
        server_tools_text: server_tools_text.into(),
        server_auth_note: server_auth_note.into(),
        server_allow_flags: server_allow_flags.into(),
        client_kind: st.extra_ui.mcp_client_kind,
        config_mode: st.extra_ui.mcp_config_mode,
        client_config_path: client_config_path.into(),
        config_json: config_json.into(),
        call_servers: model(call_servers),
        call_server: st.extra_ui.mcp_call_server.clone().into(),
        call_tool: st.extra_ui.mcp_call_tool.clone().into(),
        call_args: if st.extra_ui.mcp_call_args.is_empty() {
            "{}".into()
        } else {
            st.extra_ui.mcp_call_args.clone().into()
        },
        call_result: st.extra_ui.mcp_call_result.clone().into(),
        calling: st.extra_ui.mcp_calling,
        edit_limit_scope: ed.map(|e| e.limit_scope).unwrap_or(false),
        edit_scope_hosts: ed.map(|e| e.scope_hosts.clone()).unwrap_or_default().into(),
        edit_scope_tools: ed.map(|e| e.scope_tools.clone()).unwrap_or_default().into(),
        edit_scope_denied: ed
            .map(|e| e.scope_denied.clone())
            .unwrap_or_default()
            .into(),
        edit_scope_risk: ed.map(|e| e.scope_max_risk).unwrap_or(2),
        http_running: hs.map(|s| s.running).unwrap_or(false),
        http_enabled: st.extra_draft.mcp_http_enabled,
        http_host: st.extra_draft.mcp_http_host.clone().into(),
        http_port: st.extra_draft.mcp_http_port.clone().into(),
        http_grant_level: st.extra_draft.mcp_http_grant_level.clone().into(),
        http_allow_local_fs: st.extra_draft.mcp_http_allow_local_fs,
        http_allowed_tags: st.extra_draft.mcp_allowed_tags.clone().into(),
        http_allowed_hosts: st.extra_draft.mcp_allowed_hosts.clone().into(),
        http_busy: st.extra_ui.http_busy,
        http_error: http_error.into(),
        http_status_label: http_status_label.into(),
        http_bind_addr: hs.map(|s| s.bind_addr.clone()).unwrap_or_default().into(),
        http_url: hs.map(|s| s.url.clone()).unwrap_or_default().into(),
        http_has_token: hs.map(|s| s.has_token).unwrap_or(false),
        http_token_mask: hs.map(|s| s.token_mask.clone()).unwrap_or_default().into(),
        http_auth_requires_pass: hs.map(|s| s.auth_requires_vault_passphrase).unwrap_or(true),
        http_visible_token: st
            .extra_ui
            .http_visible_token
            .clone()
            .unwrap_or_default()
            .into(),
        audit_tail: st.extra_ui.audit_tail.join("\n").into(),
        audit_path: server_audit_path.into(),
        mcp_error: st.extra_ui.mcp_error.clone().into(),
        scope_query: st.extra_ui.mcp_scope_query.clone().into(),
        scope_profiles: model(scope_profiles),
        scope_tags: model(scope_tags),
    }
}

fn build_security_form(st: &Inner) -> SecurityFormView {
    SecurityFormView {
        vault_old_pass: st.extra_ui.vault_old_pass.clone().into(),
        vault_new_pass: st.extra_ui.vault_new_pass.clone().into(),
        vault_new_confirm: st.extra_ui.vault_new_confirm.clone().into(),
        vault_export_pass: st.extra_ui.vault_export_pass.clone().into(),
        vault_change_error: st.extra_ui.vault_change_error.clone().into(),
        vault_export_status: st.extra_ui.vault_export_status.clone().into(),
        vault_aux_busy: st.extra_ui.vault_aux_busy,
        known_hosts_text: st.extra_ui.known_hosts_text.clone().into(),
        known_hosts_summary: st.extra_ui.known_hosts_summary.clone().into(),
        known_hosts_conflicts: st.extra_ui.known_hosts_conflicts.clone().into(),
        known_hosts_has_result: st.extra_ui.known_hosts_has_result,
        known_hosts_has_conflicts: st.extra_ui.known_hosts_has_conflicts,
        known_hosts_error: st.extra_ui.known_hosts_error.clone().into(),
        logging_enabled: st.extra_draft.logging_enabled,
        logging_transfer: st.extra_draft.logging_transfer,
        logging_command: st.extra_draft.logging_command,
        cleanup_enabled: st.extra_draft.cleanup_enabled,
        cleanup_purge_audit: st.extra_draft.cleanup_purge_audit,
        cleanup_server: st.extra_draft.cleanup_server,
        cleanup_confirm: st.extra_ui.cleanup_confirm.clone().into(),
    }
}

fn build_about_form(st: &Inner) -> AboutFormView {
    let tray_supported = crate::tray::is_supported();
    let close_action = match st.prefs.close_action {
        CloseAction::Ask => "ask",
        CloseAction::Tray => "tray",
        CloseAction::Quit => "quit",
    };
    let close_action_note = match st.prefs.close_action {
        CloseAction::Ask => "关闭窗口时弹出确认框（询问）；取消则保持窗口。",
        CloseAction::Tray if tray_supported => {
            "关闭窗口时隐藏到系统托盘（双击托盘图标或右键菜单可恢复/退出）。"
        }
        CloseAction::Tray => "当前平台暂未实现系统托盘，实际关闭时按「询问」回退处理。",
        CloseAction::Quit => "关闭窗口时直接退出应用并关闭会话/后台服务。",
    };
    let (update_channel, update_channel_note) = match crate::updater::current_channel() {
        Ok(crate::updater::ReleaseChannel::Stable) => (
            "stable",
            "正式渠道：启动与手动检查仅使用 GitHub Release 正式安装包，不接收预览资产。"
                .to_string(),
        ),
        Ok(crate::updater::ReleaseChannel::Preview) => (
            "preview",
            crate::updater::preview_channel_message(env!("CARGO_PKG_VERSION")),
        ),
        Err(e) => (
            "invalid",
            format!("更新渠道配置无效，已禁用自动更新检查：{e}"),
        ),
    };
    let prefs_protected_reason = st.backend.prefs_protection();
    let prefs_protected = prefs_protected_reason.is_some();
    let prefs_attention =
        prefs_protected || !st.prefs_save_error.is_empty() || st.prefs_save_failed;
    let prefs_can_retry =
        st.prefs_dirty_since.is_some() || st.prefs_save_failed || !st.prefs_save_error.is_empty();
    let prefs_status = if let Some(err) = &prefs_protected_reason {
        format!(
            "原生偏好文件受保护（启动时读取失败，原文件字节未被改动）：{err}。请使用「备份原文件并重置默认偏好」或修复/移走原文件后再保存。"
        )
    } else if !st.prefs_save_error.is_empty() {
        format!(
            "原生偏好保存失败，待保存更改已保留：{}。可点击「立即重新保存」重试。",
            st.prefs_save_error
        )
    } else if st.prefs_dirty_since.is_some() {
        "原生偏好有尚未写入磁盘的更改（即将自动重试保存）。".to_string()
    } else {
        format!("原生偏好已同步：{}", st.backend.prefs_path().display())
    };
    AboutFormView {
        version: format!("v{}", env!("CARGO_PKG_VERSION")).into(),
        build_info: "Rust + Slint 原生桌面（原生预览）· Slint 1.19.1 + Winit + Skia CPU".into(),
        data_dir: st.backend.data_dir().display().to_string().into(),
        licenses: "russh · IronRDP · rmcp · portable-pty · sysinfo · slint-term · Slint（及传递依赖，遵循 MIT / Apache-2.0 等开源许可）".into(),
        update_status: st.extra_ui.about_update_status.clone().into(),
        update_channel: update_channel.into(),
        update_channel_note: update_channel_note.into(),
        close_action: close_action.into(),
        close_action_note: close_action_note.into(),
        prefs_status: prefs_status.into(),
        prefs_protected,
        prefs_can_retry,
        prefs_attention,
        data_migration_note: "旧版数据迁移：普通启动不会自动复制旧数据目录；如需迁移，请显式传入 `--legacy-data-dir <旧数据目录>`，失败会中止启动且保留源数据。".into(),
    }
}

fn build_update_view(st: &Inner) -> UpdateView {
    let info = st.update_result.as_ref();
    let progress = st.update_progress.as_ref();
    let asset_size_label = info
        .filter(|i| i.asset_size > 0)
        .map(|i| format_size(i.asset_size))
        .unwrap_or_default();
    let progress_size_label = progress
        .map(|p| {
            if p.total > 0 {
                format!("{} / {}", format_size(p.downloaded), format_size(p.total))
            } else if p.downloaded > 0 {
                format_size(p.downloaded)
            } else {
                String::new()
            }
        })
        .unwrap_or_default();
    let progress_active = st.update_updating && progress.is_some();
    UpdateView {
        has_result: info.is_some(),
        current_version: info
            .map(|i| i.current_version.clone())
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
            .into(),
        latest_version: info
            .map(|i| i.latest_version.clone())
            .unwrap_or_default()
            .into(),
        has_update: info.is_some_and(|i| i.has_update),
        release_notes: info
            .map(|i| i.release_notes.clone())
            .unwrap_or_default()
            .into(),
        published_at: info
            .map(|i| i.published_at.clone())
            .unwrap_or_default()
            .into(),
        release_url: info
            .map(|i| i.release_url.clone())
            .unwrap_or_default()
            .into(),
        asset_name: info
            .map(|i| i.asset_name.clone().unwrap_or_default())
            .unwrap_or_default()
            .into(),
        asset_size_label: asset_size_label.into(),
        install_mode: info
            .map(|i| i.install_mode.clone())
            .unwrap_or_else(|| crate::updater::detect_install_mode().to_string())
            .into(),
        can_auto_update: info.is_some_and(|i| i.can_auto_update),
        checking: st.update_checking,
        updating: st.update_updating,
        error: st.update_error.clone().into(),
        progress_active,
        progress_percent: progress.map(|p| p.percent as f32).unwrap_or(0.0),
        progress_message: progress
            .map(|p| p.message.clone())
            .unwrap_or_default()
            .into(),
        progress_size_label: progress_size_label.into(),
        banner_dismissed: st.update_banner_dismissed,
        repo: info.map(|i| i.repo.clone()).unwrap_or_default().into(),
    }
}

fn push_update_ui(ui: &AppWindow, st: &Inner) {
    ui.set_update_view(build_update_view(st));
    ui.set_update_modal_open(st.update_modal_open);
}

/// 发起更新检查；silent 用于启动后后台静默检查（失败不打扰用户）。
pub(crate) fn start_update_check(ui: &AppWindow, st: &mut Inner, silent: bool) {
    if st.update_checking || st.update_updating {
        return;
    }
    match crate::updater::current_channel() {
        Ok(crate::updater::ReleaseChannel::Stable) => {}
        Ok(crate::updater::ReleaseChannel::Preview) => {
            let msg = crate::updater::preview_channel_message(env!("CARGO_PKG_VERSION"));
            st.update_checking = false;
            st.update_check_silent = false;
            st.update_result = None;
            st.update_error.clear();
            st.extra_ui.about_update_status = msg.clone();
            push_update_ui(ui, st);
            if st.settings_open {
                push_extra_ui(ui, st);
            }
            if !silent {
                notify(ui, &st.toast_gen, msg);
            }
            return;
        }
        Err(e) => {
            let msg = format!("更新渠道配置无效，已跳过更新检查：{e}");
            st.update_checking = false;
            st.update_check_silent = false;
            st.update_result = None;
            st.update_error = if silent { String::new() } else { msg.clone() };
            st.extra_ui.about_update_status = msg.clone();
            push_update_ui(ui, st);
            if st.settings_open {
                push_extra_ui(ui, st);
            }
            if !silent {
                notify(ui, &st.toast_gen, msg);
            }
            return;
        }
    }
    st.update_checking = true;
    st.update_check_silent = silent;
    st.update_error.clear();
    push_update_ui(ui, st);
    st.backend.spawn_update_check();
}

fn start_update_download(ui: &AppWindow, st: &mut Inner) {
    if st.update_updating || st.update_checking {
        return;
    }
    let Some(info) = st.update_result.clone() else {
        return;
    };
    if !info.has_update || !info.can_auto_update {
        return;
    }
    let (Some(url), Some(name)) = (info.asset_url.clone(), info.asset_name.clone()) else {
        st.update_error = "当前 Release 缺少适配平台的安装包".into();
        push_update_ui(ui, st);
        return;
    };
    let token = st.backend.next_token();
    st.update_download_token = token;
    st.update_updating = true;
    st.update_error.clear();
    st.update_progress = Some(crate::updater::UpdateProgressEvent::new(
        "downloading",
        0,
        info.asset_size,
        "正在准备下载更新包…",
    ));
    push_update_ui(ui, st);
    st.backend
        .spawn_update_download(token, url, name, info.checksums_url.clone());
}

/// 交互模式启动 1.5 秒后后台静默检查更新（不阻塞首屏，不自动弹窗）。
/// Preview/未标记渠道直接跳过，避免预览包拉取稳定旧资产或触发跨渠道提示。
pub fn start_startup_update_check(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    if !matches!(
        crate::updater::current_channel(),
        Ok(crate::updater::ReleaseChannel::Stable)
    ) {
        return;
    }
    let weak = ui.as_weak();
    let inner = inner.clone();
    slint::Timer::single_shot(Duration::from_millis(1500), move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if let Ok(mut st) = inner.try_borrow_mut() {
            start_update_check(&ui, &mut st, true);
        }
    });
}

fn push_extra_ui(ui: &AppWindow, st: &Inner) {
    ui.set_graphics_form(build_graphics_form(st));
    ui.set_mcp_form(build_mcp_form(st));
    ui.set_security_form(build_security_form(st));
    ui.set_about_form(build_about_form(st));
    ui.set_settings_dirty(st.is_dirty());
}

fn reset_extra_ui_transient(st: &mut Inner) {
    let client_kind = st.extra_ui.mcp_client_kind;
    let config_mode = st.extra_ui.mcp_config_mode;
    st.extra_ui = ExtraUiState {
        mcp_client_kind: client_kind,
        mcp_config_mode: config_mode,
        mcp_call_args: "{}".into(),
        ..ExtraUiState::default()
    };
}

fn refresh_mcp_runtime_on_open(st: &mut Inner) {
    let (info, http, audit) = {
        let svc = st.backend.service();
        (
            svc.mcp_server_info(),
            svc.mcp_http_status(),
            svc.mcp_audit_tail(Some(100)),
        )
    };
    st.extra_ui.mcp_info = Some(mcp_info_from(&info));
    st.extra_ui.http_status = Some(McpHttpStatusView::from(&http));
    st.extra_ui.audit_tail = audit;
    st.backend.spawn_mcp_status();
}

fn refresh_audit_tail(st: &mut Inner) {
    st.extra_ui.audit_tail = st.backend.service().mcp_audit_tail(Some(100));
    if let Some(i) = st.extra_ui.mcp_info.as_mut() {
        i.audit_log_path = st.backend.service().mcp_server_info().audit_log_path;
    }
}

fn set_extra_validation_error(st: &mut Inner, msg: &str) {
    st.extra_ui.gfx_error.clear();
    st.extra_ui.mcp_error.clear();
    st.extra_ui.http_error.clear();
    if msg.starts_with("图形") || msg.starts_with("RDP 共享") {
        st.extra_ui.gfx_error = msg.to_string();
    } else if msg.starts_with("MCP HTTP") {
        st.extra_ui.http_error = msg.to_string();
    } else {
        st.extra_ui.mcp_error = msg.to_string();
    }
}

fn next_mcp_id(servers: &[McpServerConfig]) -> String {
    for n in 1..10_000 {
        let candidate = format!("mcp-{n}");
        if !servers
            .iter()
            .any(|s| s.id.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    format!(
        "mcp-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    )
}

fn commit_mcp_editor(st: &mut Inner) -> Result<(), String> {
    let Some(ed) = st.extra_ui.mcp_editor.clone() else {
        return Ok(());
    };
    let id = ed.id.trim().to_string();
    let name = ed.name.trim().to_string();
    let command = ed.command.trim().to_string();
    backend::validate_mcp_server_config(&id, &name, &command)?;
    let args = backend::split_args_text(&ed.args);
    let env = backend::parse_env_text(&ed.env)?;
    let orig_idx = ed
        .original_id
        .as_ref()
        .and_then(|oid| st.extra_draft.mcp_servers.iter().position(|s| &s.id == oid));
    for (i, s) in st.extra_draft.mcp_servers.iter().enumerate() {
        if Some(i) == orig_idx {
            continue;
        }
        if s.id.eq_ignore_ascii_case(&id) {
            return Err(format!("MCP 服务器 ID 重复：{id}"));
        }
        if s.name.eq_ignore_ascii_case(&name) {
            return Err(format!("MCP 服务器名称重复：{name}"));
        }
    }
    let max_risk = match ed.scope_max_risk {
        0 => ToolRisk::ReadOnly,
        1 => ToolRisk::Write,
        _ => ToolRisk::Dangerous,
    };
    let scope = if ed.limit_scope {
        Some(McpResourceScope {
            allowed_hosts: backend::parse_list_text(&ed.scope_hosts),
            allowed_tools: backend::parse_list_text(&ed.scope_tools),
            denied_tools: backend::parse_list_text(&ed.scope_denied),
            max_risk,
        })
    } else {
        None
    };
    let old_id = orig_idx.map(|i| st.extra_draft.mcp_servers[i].id.clone());
    let cfg = McpServerConfig {
        id: id.clone(),
        name,
        command,
        args,
        env,
        enabled: ed.enabled,
        auto_start: ed.auto_start,
        scope,
    };
    if let Some(i) = orig_idx {
        st.extra_draft.mcp_servers[i] = cfg;
    } else {
        st.extra_draft.mcp_servers.push(cfg);
    }
    if let Some(old) = old_id {
        if old != id {
            st.extra_ui.mcp_status.remove(&old);
            st.extra_ui.mcp_tools.remove(&old);
            st.extra_ui.mcp_tools_expanded.remove(&old);
        }
    }
    st.extra_ui.mcp_editor = None;
    st.extra_ui.mcp_editor_error.clear();
    st.extra_ui.mcp_error.clear();
    Ok(())
}

fn sync_http_baseline(st: &mut Inner, status: &McpHttpStatusView) {
    let tags = status.allowed_tags.join(", ");
    let hosts = status.allowed_hosts.join(", ");
    let apply = |f: &mut ExtraFormState| {
        f.mcp_http_enabled = status.enabled;
        f.mcp_http_host = status.host.clone();
        f.mcp_http_port = status.port.to_string();
        f.mcp_http_grant_level = status.grant_level.clone();
        f.mcp_http_allow_local_fs = status.allow_local_fs;
        f.mcp_allowed_tags = tags.clone();
        f.mcp_allowed_hosts = hosts.clone();
    };
    apply(&mut st.extra_draft);
    apply(&mut st.extra_saved);
    st.extra_ui.http_status = Some(status.clone());
    st.extra_ui.http_error.clear();
    st.app_settings = st.backend.service().get_settings();
}

fn update_known_hosts_result(
    st: &mut Inner,
    res: jsh_app_service::KnownHostsImportDto,
    source: Option<(Option<String>, Option<String>)>,
) {
    let mut details = String::new();
    for (i, c) in res.conflict_details.iter().enumerate() {
        if i > 0 {
            details.push('\n');
        }
        let alg = c
            .algorithm
            .as_ref()
            .map(|a| format!(" [{a}]"))
            .unwrap_or_default();
        details.push_str(&format!(
            "{}{}\n  新指纹：{}\n  现有：{}\n",
            c.host,
            alg,
            c.incoming,
            if c.existing.is_empty() {
                "(无)".to_string()
            } else {
                c.existing.join(", ")
            }
        ));
    }
    st.extra_ui.known_hosts_summary = format!(
        "成功导入 {} 条 · 已存在跳过 {} 条 · 冲突 {} 条 · 无效 {} 条",
        res.imported, res.skipped, res.conflicts, res.invalid
    );
    st.extra_ui.known_hosts_conflicts = details;
    st.extra_ui.known_hosts_has_result = true;
    st.extra_ui.known_hosts_has_conflicts = res.conflicts > 0;
    st.extra_ui.known_hosts_error.clear();
    st.extra_ui.known_hosts_source = source;
}

fn native_pick_file(
    ui: &AppWindow,
    st: &Inner,
    title: &str,
    filters: &[FileFilter],
) -> Option<std::path::PathBuf> {
    match file_dialog::pick_file(title, filters) {
        Ok(p) => p,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("打开文件对话框失败：{e}"));
            None
        }
    }
}

fn native_save_file(
    ui: &AppWindow,
    st: &Inner,
    title: &str,
    default_name: &str,
    filters: &[FileFilter],
) -> Option<std::path::PathBuf> {
    match file_dialog::save_file(title, default_name, filters) {
        Ok(p) => p,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("打开保存对话框失败：{e}"));
            None
        }
    }
}

fn native_pick_folder(ui: &AppWindow, st: &Inner, title: &str) -> Option<std::path::PathBuf> {
    match file_dialog::pick_folder(title) {
        Ok(p) => p,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("打开文件夹选择框失败：{e}"));
            None
        }
    }
}

fn import_profiles_json_file(ui: &AppWindow, st: &mut Inner, path: &std::path::Path) {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("读取文件失败：{e}"));
            return;
        }
    };
    // 与现版一致：先让用户选择「替换现有 / 合并到现有」，再执行导入。
    terminal::clear_focus(st);
    st.confirm_action = Some(ConfirmAction::ImportProfiles { text });
    st.confirm_open = true;
    ui.set_confirm_title("导入连接".into());
    ui.set_confirm_message(
        "请选择导入方式：\n\n替换现有：清空后导入，原有连接不可恢复。\n合并到现有：保留现有连接，仅导入 ID 不冲突的连接。"
            .into(),
    );
    ui.set_confirm_label("替换现有".into());
    ui.set_confirm_third_label("合并到现有".into());
    ui.set_confirm_third_primary(true);
    ui.set_confirm_check_label("".into());
    ui.set_confirm_checked(false);
    ui.set_confirm_open(true);
}

/// 执行连接导入（replace = 替换现有；merge = 合并到现有）。
fn run_import_profiles(ui: &AppWindow, st: &mut Inner, text: String, mode: &str) {
    match st.backend.service().import_profiles(&text, mode) {
        Ok(n) => {
            reload_home(ui, st);
            notify(ui, &st.toast_gen, format!("已导入 {n} 条连接"));
        }
        Err(e) => notify(ui, &st.toast_gen, format!("导入连接失败：{e}")),
    }
}

fn import_known_hosts_file(ui: &AppWindow, st: &mut Inner, path: &std::path::Path) {
    let path_str = path.to_string_lossy().to_string();
    match st
        .backend
        .service()
        .import_known_hosts(Some(&path_str), None, None)
    {
        Ok(res) => {
            let imported = res.imported;
            let conflicts = res.conflicts;
            update_known_hosts_result(st, res, Some((Some(path_str), None)));
            st.extra_ui.known_hosts_error.clear();
            push_extra_ui(ui, st);
            notify(
                ui,
                &st.toast_gen,
                if conflicts > 0 {
                    format!(
                        "known_hosts：已导入 {imported} 条，{conflicts} 条冲突指纹默认未覆盖，请二次确认"
                    )
                } else {
                    format!("known_hosts 导入完成：写入 {imported} 条")
                },
            );
        }
        Err(e) => {
            st.extra_ui.known_hosts_error = format!("导入失败：{e}");
            push_extra_ui(ui, st);
            notify(ui, &st.toast_gen, format!("导入 known_hosts 失败：{e}"));
        }
    }
}

fn start_vault_export_to_path(
    ui: &AppWindow,
    st: &mut Inner,
    passphrase: String,
    path: std::path::PathBuf,
) {
    if st.extra_ui.vault_aux_busy {
        notify(ui, &st.toast_gen, "已有导出或改口令操作正在进行，请稍候");
        return;
    }
    st.extra_ui.vault_aux_busy = true;
    st.extra_ui.vault_export_status.clear();
    st.backend.spawn_vault_export(passphrase, path);
    push_extra_ui(ui, st);
}

fn open_dir_in_os(path: &std::path::Path) -> Result<(), String> {
    let _ = std::fs::create_dir_all(path);
    #[cfg(windows)]
    let res = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let res = std::process::Command::new("xdg-open").arg(path).spawn();
    res.map(|_| ())
        .map_err(|e| format!("打开目录失败 ({}): {e}", path.display()))
}

/// 手动调用 MCP 工具：先做表单校验并异步发起（疑似需确认的工具由服务返回 RequiresConfirmation 后弹确认框）。
fn start_mcp_manual_call(ui: &AppWindow, st: &mut Inner) {
    if st.extra_ui.mcp_calling {
        return;
    }
    let server = st.extra_ui.mcp_call_server.trim().to_string();
    let tool = st.extra_ui.mcp_call_tool.trim().to_string();
    if server.is_empty() || tool.is_empty() {
        notify(ui, &st.toast_gen, "请选择服务器与工具");
        return;
    }
    let raw = st.extra_ui.mcp_call_args.trim();
    let raw = if raw.is_empty() { "{}" } else { raw };
    let parsed: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("参数不是合法 JSON：{e}"));
            return;
        }
    };
    if !parsed.is_object() {
        notify(ui, &st.toast_gen, "参数必须是 JSON 对象");
        return;
    }
    let token = st.backend.next_token();
    st.extra_ui.mcp_call_token = token;
    st.extra_ui.mcp_calling = true;
    st.extra_ui.mcp_call_result.clear();
    st.extra_ui.mcp_call_pending_args = Some(parsed.clone());
    st.backend
        .spawn_mcp_call_tool(token, server, tool, parsed, false);
    push_extra_ui(ui, st);
}

fn settings_extra_edit(ui: &AppWindow, st: &mut Inner, field: &str, value: &str) {
    match field {
        "gfx:fps" => {
            st.extra_draft.gfx_fps = value.to_string();
            st.extra_ui.gfx_error.clear();
        }
        "gfx:rdp-share-dir" => {
            st.extra_draft.rdp_share_directory = value.to_string();
            st.extra_ui.gfx_error.clear();
        }
        "mcp:edit-id" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.id = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-name" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.name = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-command" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.command = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-args" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.args = value.to_string();
            }
        }
        "mcp:edit-env" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.env = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-scope-hosts" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.scope_hosts = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-scope-tools" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.scope_tools = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:edit-scope-denied" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.scope_denied = value.to_string();
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:call-tool" => {
            st.extra_ui.mcp_call_tool = value.to_string();
        }
        "mcp:call-args" => {
            st.extra_ui.mcp_call_args = value.to_string();
        }
        "mcp-http:host" => {
            st.extra_draft.mcp_http_host = value.to_string();
            st.extra_ui.http_error.clear();
        }
        "mcp-http:port" => {
            st.extra_draft.mcp_http_port = value.to_string();
            st.extra_ui.http_error.clear();
        }
        "mcp-http:tags" => {
            st.extra_draft.mcp_allowed_tags = value.to_string();
        }
        "mcp-http:hosts" => {
            st.extra_draft.mcp_allowed_hosts = value.to_string();
        }
        "mcp-scope:query" => {
            st.extra_ui.mcp_scope_query = value.to_string();
        }
        "vault:old" => {
            st.extra_ui.vault_old_pass = value.to_string();
            st.extra_ui.vault_change_error.clear();
        }
        "vault:new" => {
            st.extra_ui.vault_new_pass = value.to_string();
            st.extra_ui.vault_change_error.clear();
        }
        "vault:new-confirm" => {
            st.extra_ui.vault_new_confirm = value.to_string();
            st.extra_ui.vault_change_error.clear();
        }
        "vault:export-pass" => {
            st.extra_ui.vault_export_pass = value.to_string();
            st.extra_ui.vault_export_status.clear();
        }
        "known_hosts:text" => {
            st.extra_ui.known_hosts_text = value.to_string();
            st.extra_ui.known_hosts_error.clear();
        }
        _ => {}
    }
    push_extra_ui(ui, st);
}

fn start_mcp_http_apply(ui: &AppWindow, st: &mut Inner, enabled_override: Option<bool>) {
    if st.extra_ui.http_busy {
        return;
    }
    let host = st.extra_draft.mcp_http_host.trim().to_string();
    let bad = |st: &mut Inner, msg: &str| {
        st.extra_ui.http_error = msg.to_string();
        push_extra_ui(ui, st);
        notify(ui, &st.toast_gen, msg);
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bad(st, "MCP HTTP：监听地址不能为空且不能包含空白或控制字符");
        return;
    }
    let port: u16 = match st.extra_draft.mcp_http_port.trim().parse::<u16>() {
        Ok(p) if p >= 1024 => p,
        _ => {
            bad(st, "MCP HTTP：监听端口必须为 1024–65535 的整数");
            return;
        }
    };
    let grant = match st
        .extra_draft
        .mcp_http_grant_level
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "write" => "write",
        "dangerous" => "dangerous",
        _ => "read",
    }
    .to_string();
    let enabled = enabled_override.unwrap_or(st.extra_draft.mcp_http_enabled);
    let allow_local_fs = st.extra_draft.mcp_http_allow_local_fs;
    let tags = backend::parse_list_text(&st.extra_draft.mcp_allowed_tags);
    let hosts = backend::parse_list_text(&st.extra_draft.mcp_allowed_hosts);
    st.extra_ui.http_busy = true;
    st.extra_ui.http_error.clear();
    st.backend
        .spawn_mcp_http_apply(enabled, host, port, grant, allow_local_fs, tags, hosts);
    push_extra_ui(ui, st);
}

fn settings_extra_action(ui: &AppWindow, st: &mut Inner, action: &str, arg: &str) {
    match action {
        // ── graphics ─────────────────────────────────────────────────────
        "gfx:resolution" => {
            if matches!(arg, "1280x720" | "1600x900" | "1920x1080" | "window") {
                st.extra_draft.gfx_resolution = arg.to_string();
                st.extra_ui.gfx_error.clear();
            }
        }
        "gfx:fps" => {
            st.extra_draft.gfx_fps = arg.to_string();
            st.extra_ui.gfx_error.clear();
        }
        "gfx:decode" => {
            if matches!(arg, "auto" | "gpu" | "cpu") {
                st.extra_draft.gfx_decode = arg.to_string();
                st.extra_ui.gfx_error.clear();
            }
        }
        "gfx:rdp-share-toggle" => {
            if st.extra_draft.rdp_share_enabled {
                st.extra_draft.rdp_share_enabled = false;
                st.extra_ui.rdp_share_confirm.clear();
            } else {
                st.extra_ui.rdp_share_confirm = "enable".into();
            }
            st.extra_ui.gfx_error.clear();
        }
        "gfx:rdp-confirm" => {
            match arg {
                "enable" => {
                    st.extra_draft.rdp_share_enabled = true;
                    st.extra_ui.rdp_share_confirm.clear();
                }
                "write" => {
                    st.extra_draft.rdp_share_read_only = false;
                    st.extra_ui.rdp_share_confirm.clear();
                }
                _ => {}
            }
            st.extra_ui.gfx_error.clear();
        }
        "gfx:rdp-confirm-cancel" => {
            st.extra_ui.rdp_share_confirm.clear();
        }
        "gfx:rdp-share-mode" => {
            if arg == "rw" {
                if st.extra_draft.rdp_share_read_only {
                    st.extra_ui.rdp_share_confirm = "write".into();
                } else {
                    st.extra_ui.rdp_share_confirm.clear();
                }
            } else {
                st.extra_draft.rdp_share_read_only = true;
                st.extra_ui.rdp_share_confirm.clear();
            }
        }
        // ── external MCP servers ─────────────────────────────────────────
        "mcp:new" => {
            let id = next_mcp_id(&st.extra_draft.mcp_servers);
            st.extra_ui.mcp_editor = Some(McpEditorState {
                original_id: None,
                id,
                name: "新 MCP 服务器".into(),
                command: String::new(),
                args: String::new(),
                env: String::new(),
                enabled: true,
                auto_start: false,
                limit_scope: false,
                scope_hosts: String::new(),
                scope_tools: String::new(),
                scope_denied: String::new(),
                scope_max_risk: 2,
            });
            st.extra_ui.mcp_editor_error.clear();
        }
        "mcp:edit" => {
            if let Some(s) = st
                .extra_draft
                .mcp_servers
                .iter()
                .find(|s| s.id == arg)
                .cloned()
            {
                st.extra_ui.mcp_editor = Some(McpEditorState {
                    original_id: Some(s.id.clone()),
                    id: s.id,
                    name: s.name,
                    command: s.command,
                    args: backend::args_to_text(&s.args),
                    env: backend::env_to_text(&s.env),
                    enabled: s.enabled,
                    auto_start: s.auto_start,
                    limit_scope: s.scope.is_some(),
                    scope_hosts: s
                        .scope
                        .as_ref()
                        .map(|sc| sc.allowed_hosts.join(", "))
                        .unwrap_or_default(),
                    scope_tools: s
                        .scope
                        .as_ref()
                        .map(|sc| sc.allowed_tools.join(", "))
                        .unwrap_or_default(),
                    scope_denied: s
                        .scope
                        .as_ref()
                        .map(|sc| sc.denied_tools.join(", "))
                        .unwrap_or_default(),
                    scope_max_risk: match s.scope.as_ref().map(|sc| &sc.max_risk) {
                        Some(ToolRisk::ReadOnly) => 0,
                        Some(ToolRisk::Write) => 1,
                        _ => 2,
                    },
                });
                st.extra_ui.mcp_editor_error.clear();
            }
        }
        "mcp:scope-risk" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                ed.scope_max_risk = arg.parse::<i32>().unwrap_or(2).clamp(0, 2);
            }
        }
        "mcp:save-edit" => {
            if let Err(e) = commit_mcp_editor(st) {
                st.extra_ui.mcp_editor_error = e;
            }
        }
        "mcp:cancel-edit" => {
            st.extra_ui.mcp_editor = None;
            st.extra_ui.mcp_editor_error.clear();
        }
        "mcp:edit-toggle" => {
            if let Some(ed) = st.extra_ui.mcp_editor.as_mut() {
                match arg {
                    "enabled" => ed.enabled = !ed.enabled,
                    "auto_start" => ed.auto_start = !ed.auto_start,
                    "limit_scope" => ed.limit_scope = !ed.limit_scope,
                    _ => {}
                }
            }
        }
        "mcp:delete" => {
            let id = arg.to_string();
            let was_connected = st.extra_ui.mcp_status.contains_key(&id);
            st.extra_draft.mcp_servers.retain(|s| s.id != id);
            st.extra_ui.mcp_status.remove(&id);
            st.extra_ui.mcp_tools.remove(&id);
            st.extra_ui.mcp_tools_expanded.remove(&id);
            if st
                .extra_ui
                .mcp_editor
                .as_ref()
                .and_then(|e| e.original_id.as_deref())
                == Some(id.as_str())
            {
                st.extra_ui.mcp_editor = None;
                st.extra_ui.mcp_editor_error.clear();
            }
            if was_connected {
                st.backend.spawn_mcp_disconnect(id);
            }
        }
        "mcp:connect" => {
            let id = arg.to_string();
            let draft_srv = st
                .extra_draft
                .mcp_servers
                .iter()
                .find(|s| s.id == id)
                .cloned();
            let Some(draft_srv) = draft_srv else {
                return;
            };
            if let Err(e) = backend::validate_mcp_server_config(
                &draft_srv.id,
                &draft_srv.name,
                &draft_srv.command,
            ) {
                st.extra_ui.mcp_error = e;
                push_extra_ui(ui, st);
                return;
            }
            if !draft_srv.enabled {
                notify(
                    ui,
                    &st.toast_gen,
                    "MCP 服务器未启用：请启用并保存设置后再连接",
                );
                return;
            }
            let saved = st.backend.service().get_settings().mcp_servers;
            let Some(saved_srv) = saved.iter().find(|s| s.id == id) else {
                notify(
                    ui,
                    &st.toast_gen,
                    "请先保存设置，再连接该 MCP 服务器（服务端仅使用已保存配置）",
                );
                return;
            };
            if !saved_srv.enabled
                || saved_srv.command != draft_srv.command
                || saved_srv.args != draft_srv.args
                || saved_srv.env != draft_srv.env
            {
                notify(
                    ui,
                    &st.toast_gen,
                    "请先保存设置，再连接该 MCP 服务器（启动配置已变化或未启用）",
                );
                return;
            }
            if !st.extra_ui.mcp_busy.insert(id.clone()) {
                return;
            }
            st.extra_ui.mcp_error.clear();
            st.backend.spawn_mcp_connect(id);
        }
        "mcp:disconnect" => {
            let id = arg.to_string();
            if !st.extra_ui.mcp_busy.insert(id.clone()) {
                return;
            }
            st.backend.spawn_mcp_disconnect(id);
        }
        "mcp:toggle-tools" => {
            let id = arg.to_string();
            let expanded = if st.extra_ui.mcp_tools_expanded.contains(&id) {
                st.extra_ui.mcp_tools_expanded.remove(&id);
                false
            } else {
                st.extra_ui.mcp_tools_expanded.insert(id.clone());
                true
            };
            if expanded
                && !st.extra_ui.mcp_tools.contains_key(&id)
                && st.extra_ui.mcp_status.contains_key(&id)
            {
                st.backend.spawn_mcp_tools(id);
            }
        }
        "mcp:refresh-status" => {
            st.backend.spawn_mcp_status();
        }
        "mcp:refresh-audit" => {
            refresh_audit_tail(st);
        }
        "mcp:client-kind" => {
            if let Ok(k) = arg.parse::<i32>() {
                st.extra_ui.mcp_client_kind = k.clamp(0, 4);
            }
        }
        "mcp:config-mode" => {
            if let Ok(k) = arg.parse::<i32>() {
                st.extra_ui.mcp_config_mode = k.clamp(0, 1);
            }
        }
        "mcp:call-server" => {
            if st.extra_ui.mcp_status.contains_key(arg) {
                st.extra_ui.mcp_call_server = arg.to_string();
            }
        }
        "mcp:call" => {
            start_mcp_manual_call(ui, st);
        }
        "mcp:copy-config" => {
            let (json, _) = build_mcp_config_json(st);
            match copy_to_clipboard(&json) {
                Ok(()) => notify(ui, &st.toast_gen, "已复制 MCP 客户端配置 JSON"),
                Err(e) => notify(ui, &st.toast_gen, format!("复制配置失败：{e}")),
            }
        }
        // ── built-in MCP HTTP service ────────────────────────────────────
        "mcp-http:toggle-enabled" => {
            st.extra_draft.mcp_http_enabled = !st.extra_draft.mcp_http_enabled;
            st.extra_ui.http_error.clear();
        }
        "mcp-http:grant" => {
            st.extra_draft.mcp_http_grant_level = match arg {
                "write" | "dangerous" => arg.to_string(),
                _ => "read".to_string(),
            };
            st.extra_ui.http_error.clear();
        }
        "mcp-http:toggle-local-fs" => {
            st.extra_draft.mcp_http_allow_local_fs = !st.extra_draft.mcp_http_allow_local_fs;
            st.extra_ui.http_error.clear();
        }
        "mcp-http:toggle-profile" => {
            if let Ok(pid) = arg.parse::<i32>() {
                if let Some(c) = st.model.find(pid).cloned() {
                    let token = if c.name.trim().is_empty() {
                        c.address()
                    } else {
                        c.name.trim().to_string()
                    };
                    let mut hosts = backend::parse_list_text(&st.extra_draft.mcp_allowed_hosts);
                    let selected = hosts
                        .iter()
                        .any(|h| h == &token || h == &c.host || h == &c.address());
                    if selected {
                        hosts.retain(|h| h != &token && h != &c.host && h != &c.address());
                    } else {
                        hosts.push(token);
                    }
                    st.extra_draft.mcp_allowed_hosts = hosts.join(", ");
                    st.extra_ui.http_error.clear();
                }
            }
        }
        "mcp-http:toggle-tag" => {
            let tag = arg.trim().to_string();
            if !tag.is_empty() {
                let mut tags = backend::parse_list_text(&st.extra_draft.mcp_allowed_tags);
                if let Some(pos) = tags.iter().position(|t| t == &tag) {
                    tags.remove(pos);
                } else {
                    tags.push(tag);
                }
                st.extra_draft.mcp_allowed_tags = tags.join(", ");
                st.extra_ui.http_error.clear();
            }
        }
        "mcp-http:apply" => {
            start_mcp_http_apply(ui, st, None);
        }
        "mcp-http:stop" => {
            start_mcp_http_apply(ui, st, Some(false));
        }
        "mcp-http:rotate" => {
            if !st.extra_ui.http_busy {
                st.extra_ui.http_busy = true;
                st.extra_ui.http_error.clear();
                st.backend.spawn_mcp_http_rotate_token();
            }
        }
        "mcp-http:reveal" => {
            let needs_pass = st
                .extra_ui
                .http_status
                .as_ref()
                .map(|s| s.auth_requires_vault_passphrase)
                .unwrap_or(true);
            if needs_pass {
                show_prompt(
                    ui,
                    st,
                    PromptMode::McpRevealToken,
                    "查看历史 MCP Auth Token",
                    "输入凭证保险库主口令（仅本次校验，不保存、不写入日志）。",
                    "主口令",
                    "校验并查看",
                    "",
                );
                ui.set_prompt_password(true);
            } else {
                match st.backend.service().mcp_http_reveal_token(None) {
                    Ok(tok) => {
                        st.extra_ui.http_visible_token = Some(tok);
                        st.extra_ui.http_error.clear();
                        notify(
                            ui,
                            &st.toast_gen,
                            "已显示历史 MCP Auth Token（仅本次显示，请妥善保管）",
                        );
                    }
                    Err(e) => {
                        st.extra_ui.http_error = format!("查看 Token 失败：{e}");
                        notify(ui, &st.toast_gen, format!("查看 MCP Auth Token 失败：{e}"));
                    }
                }
            }
        }
        "mcp-http:hide-token" => {
            st.extra_ui.http_visible_token = None;
        }
        "mcp-http:copy-token" => {
            if let Some(tok) = st.extra_ui.http_visible_token.clone() {
                match copy_to_clipboard(&tok) {
                    Ok(()) => notify(ui, &st.toast_gen, "已复制 MCP Auth Token 到剪贴板"),
                    Err(e) => notify(ui, &st.toast_gen, format!("复制 Token 失败：{e}")),
                }
            }
        }
        // ── known_hosts ──────────────────────────────────────────────────
        "known-hosts:pick-path" => {
            if let Some(path) = native_pick_file(
                ui,
                st,
                "导入 known_hosts 文件",
                &[FileFilter::new(
                    "known_hosts / 文本文件",
                    &["known_hosts", "*.txt", "*.*"],
                )],
            ) {
                import_known_hosts_file(ui, st, &path);
            }
        }
        "known-hosts:import-text" => {
            let text = st.extra_ui.known_hosts_text.trim().to_string();
            if text.is_empty() {
                st.extra_ui.known_hosts_error = "请粘贴 known_hosts 文本".into();
            } else {
                let source = (None, Some(text.clone()));
                match st
                    .backend
                    .service()
                    .import_known_hosts(None, Some(&text), None)
                {
                    Ok(res) => {
                        let imported = res.imported;
                        let conflicts = res.conflicts;
                        update_known_hosts_result(st, res, Some(source));
                        notify(
                            ui,
                            &st.toast_gen,
                            if conflicts > 0 {
                                format!("known_hosts：导入 {imported} 条，{conflicts} 条冲突指纹默认未覆盖，需二次确认")
                            } else {
                                format!("known_hosts 导入完成：写入 {imported} 条")
                            },
                        );
                    }
                    Err(e) => {
                        st.extra_ui.known_hosts_error = format!("导入失败：{e}");
                        notify(ui, &st.toast_gen, format!("known_hosts 导入失败：{e}"));
                    }
                }
            }
        }
        "known-hosts:append-conflicts" => {
            if let Some((path, text)) = st.extra_ui.known_hosts_source.clone() {
                match st.backend.service().import_known_hosts(
                    path.as_deref(),
                    text.as_deref(),
                    Some(true),
                ) {
                    Ok(res) => {
                        let imported = res.imported;
                        update_known_hosts_result(st, res, Some((path, text)));
                        st.extra_ui.known_hosts_has_conflicts = false;
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已确认追加冲突指纹：新增导入 {imported} 条"),
                        );
                    }
                    Err(e) => {
                        st.extra_ui.known_hosts_error = format!("追加冲突失败：{e}");
                        notify(ui, &st.toast_gen, format!("known_hosts 追加冲突失败：{e}"));
                    }
                }
            }
        }
        "known-hosts:clear" => {
            st.extra_ui.known_hosts_summary.clear();
            st.extra_ui.known_hosts_conflicts.clear();
            st.extra_ui.known_hosts_has_result = false;
            st.extra_ui.known_hosts_has_conflicts = false;
            st.extra_ui.known_hosts_error.clear();
            st.extra_ui.known_hosts_source = None;
        }
        // ── vault extra ops ──────────────────────────────────────────────
        "vault:change-pass" => {
            let old = st.extra_ui.vault_old_pass.clone();
            let new = st.extra_ui.vault_new_pass.clone();
            let confirm = st.extra_ui.vault_new_confirm.clone();
            st.extra_ui.vault_old_pass.clear();
            st.extra_ui.vault_new_pass.clear();
            st.extra_ui.vault_new_confirm.clear();
            if st.extra_ui.vault_aux_busy {
                return;
            }
            let err = if old.is_empty() {
                Some("请输入当前主口令".to_string())
            } else if new.chars().count() < 8 {
                Some("新主口令至少需要 8 个字符".to_string())
            } else if new != confirm {
                Some("两次输入的新主口令不一致".to_string())
            } else {
                None
            };
            if let Some(e) = err {
                st.extra_ui.vault_change_error = e;
            } else {
                st.extra_ui.vault_change_error.clear();
                st.extra_ui.vault_aux_busy = true;
                st.backend.spawn_vault_change_passphrase(old, new);
            }
        }
        "vault:export" => {
            let pass = st.extra_ui.vault_export_pass.clone();
            st.extra_ui.vault_export_pass.clear();
            if st.extra_ui.vault_aux_busy {
                return;
            }
            if pass.trim().is_empty() {
                st.extra_ui.vault_export_status = "导出失败：请先输入当前主口令验证".into();
            } else if let Some(path) = native_save_file(
                ui,
                st,
                "加密导出凭证",
                "jokershell-vault-export.json",
                &[FileFilter::new("JSON 文件", &["*.json"])],
            ) {
                start_vault_export_to_path(ui, st, pass, path);
            }
        }
        // ── logging / cleanup ────────────────────────────────────────────
        "logging:toggle" => match arg {
            "enabled" => st.extra_draft.logging_enabled = !st.extra_draft.logging_enabled,
            "transfer" => st.extra_draft.logging_transfer = !st.extra_draft.logging_transfer,
            "command" => st.extra_draft.logging_command = !st.extra_draft.logging_command,
            _ => {}
        },
        "cleanup:toggle" => match arg {
            "enabled" => {
                if st.extra_draft.cleanup_enabled {
                    st.extra_draft.cleanup_enabled = false;
                    if st.extra_ui.cleanup_confirm == "enabled" {
                        st.extra_ui.cleanup_confirm.clear();
                    }
                } else {
                    st.extra_ui.cleanup_confirm = "enabled".into();
                }
            }
            "purge_audit" => {
                st.extra_draft.cleanup_purge_audit = !st.extra_draft.cleanup_purge_audit;
            }
            "server" => {
                if st.extra_draft.cleanup_server {
                    st.extra_draft.cleanup_server = false;
                    if st.extra_ui.cleanup_confirm == "server" {
                        st.extra_ui.cleanup_confirm.clear();
                    }
                } else {
                    st.extra_ui.cleanup_confirm = "server".into();
                }
            }
            _ => {}
        },
        "cleanup:confirm" => {
            match arg {
                "enabled" => st.extra_draft.cleanup_enabled = true,
                "server" => st.extra_draft.cleanup_server = true,
                _ => {}
            }
            st.extra_ui.cleanup_confirm.clear();
        }
        "cleanup:confirm-cancel" => {
            st.extra_ui.cleanup_confirm.clear();
        }
        "audit:open-log-dir" => {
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
        // ── about ────────────────────────────────────────────────────────
        "about:check-update" => {
            if !st.update_checking && !st.update_updating {
                st.update_result = None;
                start_update_check(ui, st, false);
            }
        }
        "about:open-update" => {
            st.update_modal_open = true;
            push_update_ui(ui, st);
        }
        "about:copy-data-dir" => {
            let dir = st.backend.data_dir().display().to_string();
            match copy_to_clipboard(&dir) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制数据目录路径：{dir}")),
                Err(e) => notify(ui, &st.toast_gen, format!("复制数据目录失败：{e}")),
            }
        }
        "about:open-data-dir" => {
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
        "about:import-legacy-prefs" => {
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
        "about:prefs-retry-save" => {
            retry_save_prefs_now(ui, st);
        }
        "about:prefs-backup-reset" => {
            if st.backend.prefs_protection().is_none() {
                notify(
                    ui,
                    &st.toast_gen,
                    "当前原生偏好文件未处于受保护状态，无需备份重置",
                );
            } else {
                terminal::clear_focus(st);
                st.confirm_action = Some(ConfirmAction::BackupResetPrefs);
                st.confirm_open = true;
                ui.set_confirm_third_label("".into());
                ui.set_confirm_third_primary(false);
                ui.set_confirm_check_label("".into());
                ui.set_confirm_checked(false);
                ui.set_confirm_danger(true);
                ui.set_confirm_title("备份原文件并重置默认偏好".into());
                ui.set_confirm_message(
                    format!(
                        "将先把 {} 的原字节复制为同目录 .bak 备份，然后把偏好重置为默认值；此操作不会删除备份。",
                        st.backend.prefs_path().display()
                    )
                    .into(),
                );
                ui.set_confirm_label("备份并重置".into());
                ui.set_confirm_open(true);
            }
        }
        "close:action" => {
            let action = match arg {
                "tray" => CloseAction::Tray,
                "quit" => CloseAction::Quit,
                _ => CloseAction::Ask,
            };
            let changed = st.prefs.close_action != action;
            st.prefs.mark_scalar_explicit(ScalarField::CloseAction);
            st.prefs.close_action = action;
            let tray_supported = crate::tray::is_supported();
            if let Some(e) = persist_prefs_now(st) {
                notify(ui, &st.toast_gen, format!("保存关闭行为失败：{e}"));
            } else if changed {
                let label = match action {
                    CloseAction::Ask => "询问",
                    CloseAction::Tray if tray_supported => "最小化到托盘",
                    CloseAction::Tray => "最小化到托盘（当前平台不支持，实际按询问回退）",
                    CloseAction::Quit => "直接退出",
                };
                notify(ui, &st.toast_gen, format!("关闭窗口行为已保存：{label}"));
            }
        }
        _ => {}
    }
    push_extra_ui(ui, st);
}

fn strip_ansi_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters/intermediates until final byte 0x40..=0x7E
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: until BEL or ST (ESC \)
                    while let Some(c) = chars.next() {
                        if c == '\u{07}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\n' => {
                lines.push(std::mem::take(&mut cur));
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    lines.push(std::mem::take(&mut cur));
                } else {
                    // Carriage return: the line is rewritten from the start.
                    cur.clear();
                }
            }
            '\u{08}' => {
                cur.pop();
            }
            '\t' => cur.push(' '),
            c if c.is_control() => {}
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .collect()
}

fn term_line(text: impl Into<SharedString>, color: Color, bold: bool) -> TermLine {
    TermLine {
        text: text.into(),
        color,
        bold,
    }
}

/// Build placeholder terminal lines for a real session:
/// connecting / failed / disconnected notices and, once ready, the recent
/// output tail (the next round replaces this view with slint-term).
fn build_terminal(s: &Session, settings: &Settings) -> (Vec<TermLine>, String, bool) {
    let bg = get_background(&settings.background);
    let tt: &TermTheme = resolve_term_theme(&settings.term_theme, bg.light);
    let fg = parse_hex(tt.fg);
    let accent = parse_hex(tt.cursor);
    let dim = with_alpha(fg, 0.55);
    let (ok_hex, warn_hex, danger_hex) = if tt.dark {
        ("#4ade80", "#fbbf24", "#f87171")
    } else {
        ("#15803d", "#b45309", "#dc2626")
    };
    let _ = (parse_hex(ok_hex), parse_hex(warn_hex));
    let warn = parse_hex(warn_hex);
    let danger = parse_hex(danger_hex);
    let ok = parse_hex(ok_hex);

    if s.graphics() {
        return (Vec::new(), String::new(), false);
    }

    let mut lines = Vec::new();
    match s.phase {
        Phase::Connecting => {
            lines.push(term_line(
                format!("正在连接 {}（{}）…", s.name, s.user_host()),
                warn,
                false,
            ));
            lines.push(term_line(
                "等待共享服务建立会话（SessionReady）…",
                dim,
                false,
            ));
        }
        Phase::Failed => {
            lines.push(term_line(format!("连接失败：{}", s.name), danger, true));
            let err = s.error.clone().unwrap_or_else(|| "未知错误".into());
            for l in err.lines() {
                lines.push(term_line(l.to_string(), fg, false));
            }
            lines.push(term_line(
                "可关闭此标签后重试，或编辑连接检查地址与凭证（设置 → 凭证保险库可解锁/初始化保险库）。",
                dim,
                false,
            ));
        }
        Phase::Disconnected => {
            lines.push(term_line(format!("会话「{}」已断开", s.name), warn, true));
            lines.push(term_line(
                "连接已由远端或本机终止；可关闭此标签后重新连接。",
                dim,
                false,
            ));
        }
        Phase::Ready => {
            let sid = s.service_sid.clone().unwrap_or_default();
            lines.push(term_line(
                format!(
                    "● 真实会话已就绪 · {} 会话（sid {}）· 下一轮由 slint-term 渲染真实终端，以下为最近输出：",
                    s.protocol.as_str(),
                    sid
                ),
                ok,
                false,
            ));
            let out_lines = strip_ansi_lines(&s.output);
            let start = out_lines.len().saturating_sub(16);
            let mut added = 0usize;
            for l in out_lines[start..].iter() {
                if l.is_empty() && added == 0 && out_lines.len() == 1 {
                    continue;
                }
                lines.push(term_line(l.clone(), fg, false));
                added += 1;
            }
            if added == 0 {
                lines.push(term_line("（会话已连接，等待终端输出…）", dim, false));
            }
        }
    }
    let _ = accent;
    (lines, String::new(), matches!(s.phase, Phase::Ready))
}

/// 切换会话录像（工具栏 / 标签右键菜单共用）。
fn toggle_session_recording(ui: &AppWindow, st: &mut Inner) {
    let next = !st.recording_enabled;
    match st.backend.service().set_session_recording(next) {
        Ok(()) => {
            st.recording_enabled = next;
            st.recording_status_at = Some(Instant::now());
            refresh_recording_ui(ui, st);
            let msg = if next {
                "会话录像已开启（文件保存在用户数据目录 sessions/）"
            } else {
                "会话录像已关闭"
            };
            notify(ui, &st.toast_gen, msg);
        }
        Err(e) => notify(ui, &st.toast_gen, format!("切换会话录像失败：{e}")),
    }
}

/// 同步会话录像开关与当前活动会话的 REC 状态文本。
fn refresh_recording_ui(ui: &AppWindow, st: &mut Inner) {
    if ui.get_ws_recording_enabled() != st.recording_enabled {
        ui.set_ws_recording_enabled(st.recording_enabled);
    }
    let label = if st.recording_enabled {
        st.active_index()
            .and_then(|idx| st.sessions[idx].service_sid.clone())
            .and_then(|sid| st.backend.service().get_session_recording(&sid).ok())
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| {
                let active = v.get("active").and_then(|x| x.as_bool()).unwrap_or(false);
                let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("");
                if active && !path.is_empty() {
                    let bytes = v.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                    Some(format!("REC {path} · {bytes} B"))
                } else {
                    None
                }
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    if ui.get_ws_recording_status() != label {
        ui.set_ws_recording_status(label.clone().into());
    }
    st.recording_status = label;
}

fn push_workspace(ui: &AppWindow, st: &mut Inner) {
    sync_metrics_watch(st);
    ui.set_detached_window(st.detached_window_id.is_some());
    let tabs: Vec<TabItem> = st
        .sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        .map(|s| TabItem {
            id: s.id,
            name: s.name.clone().into(),
            protocol: s.protocol.as_str().into(),
            active: s.id == st.active_sid,
            state: s.phase.code(),
            os: s.os.as_str().into(),
            has_output: s.has_output,
            waiting: s.waiting_input,
        })
        .collect();
    ui.set_tabs(model(tabs));
    ui.set_session_count(st.top_level_session_count() as i32);
    ui.set_page(st.page);
    ui.set_status_left(compute_status_left(st).into());

    let Some(idx) = st.active_index() else {
        ui.set_ws_file_only(false);
        ui.set_ws_auth_report("".into());
        ui.set_ws_session_error("".into());
        ui.set_ws_waiting_input(false);
        ui.set_active_tab(-1);
        ui.set_split_open(false);
        ui.set_split_direction(0);
        ui.set_split_ratio(SPLIT_RATIO_DEFAULT);
        ui.set_active_pane(0);
        ui.set_pane2_empty(true);
        ui.set_pane_choices(model(Vec::new()));
        ui.set_pane_profile_choices(model(Vec::new()));
        ui.set_pane_count(0);
        ui.set_active_leaf_id(-1);
        ui.set_pane_dividers(model(Vec::new()));
        ui.set_pane1_empty(true);
        ui.set_pane1_leaf_id(-1);
        ui.set_pane3_empty(true);
        ui.set_pane3_leaf_id(-1);
        ui.set_pane4_empty(true);
        ui.set_pane4_leaf_id(-1);
        push_transfers_ui(ui, st);
        refresh_recording_ui(ui, st);
        terminal::tick(ui, st);
        return;
    };
    let settings = st.active_settings().clone();
    let backend_sid_for_active = st.sessions[idx].service_sid.clone();
    ensure_primary_pane_tree(st, idx);

    // Capability flags + panel constraints.
    let (can_files, can_monitor, can_forward) = {
        let s = &mut st.sessions[idx];
        let cf = s.can_files();
        let cm = s.can_monitor();
        let cw = s.can_forward();
        let rp = match s.right_panel {
            1 if cm => 1,
            3 if cw => 3,
            2 => 2,
            4 => 4,
            _ => 0,
        };
        s.right_panel = rp;
        (cf, cm, cw)
    };
    if st.sessions[idx].right_panel == 4
        && (st.transfers_dirty || st.transfers_last_poll.elapsed() >= Duration::from_millis(300))
    {
        refresh_transfers(st);
    }
    if st.sessions[idx].right_panel == 3
        && st.sessions[idx].protocol == Protocol::Ssh
        && (!st.sessions[idx].forwards_loaded || st.forwards_dirty)
    {
        refresh_forwards_for_session(st, idx);
        st.forwards_dirty = false;
        st.forwards_last_poll = Instant::now();
    }

    let (lines, prompt, show_cursor) = build_terminal(&st.sessions[idx], &settings);
    let (file_rows, count_label) = build_files(&st.sessions[idx], &st.transfers);

    {
        let s = &st.sessions[idx];
        let (mode, badge) = s.file_mode();
        ui.set_active_tab(s.id);
        ui.set_ws_name(s.name.clone().into());
        ui.set_ws_protocol(s.protocol.as_str().into());
        ui.set_ws_user_host(s.user_host().into());
        ui.set_ws_file_only(s.file_only());
        ui.set_ws_auth_report(s.auth_report.clone().into());
        ui.set_ws_files_open(s.files_open && can_files);
        ui.set_ws_can_files(can_files);
        ui.set_ws_can_monitor(can_monitor);
        ui.set_ws_can_forward(can_forward);
        ui.set_ws_right_panel(s.right_panel);
        ui.set_ws_file_mode(mode.into());
        ui.set_ws_file_badge(badge.into());
        ui.set_ws_file_path(file_operation_target_dir(s).into());
        ui.set_ws_file_filter(s.file_filter.clone().into());
        ui.set_ws_file_tree(s.file_view_tree);
        ui.set_ws_files_loading(s.files_loading);
        ui.set_ws_file_error(s.file_error.clone().unwrap_or_default().into());
        ui.set_ws_file_count_label(count_label.into());
        ui.set_ws_files(model(file_rows));
        ui.set_ws_graphics(s.graphics());
        ui.set_ws_cwd(s.cwd.clone().into());
        ui.set_ws_state(s.phase.code());
        ui.set_ws_waiting_input(s.waiting_input);
        ui.set_ws_session_error(
            if s.error_dismissed {
                String::new()
            } else {
                s.error.clone().unwrap_or_default()
            }
            .into(),
        );
        ui.set_ws_term_cursor(show_cursor);
        ui.set_ws_sudo_enabled(s.sudo_enabled);
        ui.set_ws_sudo_state(s.sudo_state);
        ui.set_ws_smb_ram_busy(st.smb_ram_busy);
        ui.set_ws_smb_ram_label(st.smb_ram_label.clone().into());
        ui.set_ws_file_hint(file_hint(s).into());
        let term_active = st.settings_saved.term_theme.clone();
        let term_light = get_background(&st.settings_saved.background).light;
        ui.set_ws_term_theme_label(resolve_term_theme(&term_active, term_light).name.into());
        let quick: Vec<TermThemeItem> = QUICK_COMBOS
            .iter()
            .filter_map(|c| {
                TERM_THEMES
                    .iter()
                    .find(|t| t.id == c.term)
                    .map(|t| TermThemeItem {
                        id: t.id.into(),
                        name: format!("{} · {}", c.name, t.name).into(),
                        bg: parse_hex(t.bg),
                        fg: parse_hex(t.fg),
                        cursor: parse_hex(t.cursor),
                        dark: t.dark,
                        active: term_active == t.id,
                        section: "".into(),
                    })
            })
            .collect();
        ui.set_ws_term_quick(model(quick));
        ui.set_ws_term_auto(term_active == AUTO_TERM_THEME_ID);
        ui.set_ws_term_themes(model(build_workspace_term_items(&term_active)));
    }
    ui.set_term_lines(model(lines));
    ui.set_term_prompt(prompt.into());
    let accent = parse_hex(
        resolve_term_theme(
            &settings.term_theme,
            get_background(&settings.background).light,
        )
        .cursor,
    );
    ui.set_term_prompt_color(accent);

    // ── recursive pane tree projection ────────────────────────────────────
    push_pane_tree_data(ui, st, idx, accent, &settings);

    let _ = backend_sid_for_active;
    push_transfers_ui(ui, st);
    push_metrics_ui(ui, st);
    push_ai_ui(ui, st);
    push_forwards_ui(ui, st);
    refresh_recording_ui(ui, st);
    terminal::tick(ui, st);
    crate::graphics::sync(ui, st);
}

// ── projection: settings ──────────────────────────────────────────────────

fn build_draft(st: &Inner) -> SettingsDraft {
    let d = &st.settings_draft;
    let bg = get_background(&d.background);
    let acc = get_accent(&d.accent);
    let tt = resolve_term_theme(&d.term_theme, bg.light);
    let tt_name = if d.term_theme == AUTO_TERM_THEME_ID {
        format!("跟随界面主题（当前：{}）", tt.name)
    } else {
        tt.name.to_string()
    };
    SettingsDraft {
        background: d.background.clone().into(),
        background_name: bg.name.into(),
        accent: d.accent.clone().into(),
        accent_name: acc.name.into(),
        accent_hex: acc.accent.into(),
        accent_light: acc.light,
        bg_filter: st.bg_filter,
        term_theme: d.term_theme.clone().into(),
        term_theme_name: tt_name.into(),
        ui_scale: d.ui_scale as i32,
        ui_font: d.ui_font as i32,
        compact: d.compact,
        term_font_size: d.term_font_size as i32,
        term_line_height: d.term_line_height as i32,
        line_height_label: format!("{:.2}", d.term_line_height as f32 / 100.0).into(),
        term_cursor: d.term_cursor.clone().into(),
        term_scrollback: d.term_scrollback.to_string().into(),
        term_font: d.term_font.clone().into(),
        confirm_multiline: d.confirm_multiline_paste,
        term_font_bytes: d.term_font.len() as i32,
    }
}

fn build_combos(draft: &Settings) -> Vec<ComboItem> {
    QUICK_COMBOS
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let bg = get_background(c.bg);
            let acc = get_accent(c.accent);
            ComboItem {
                index: i as i32,
                name: c.name.into(),
                tag: c.tag.into(),
                bg: parse_hex(bg.bg),
                accent: parse_hex(acc.accent),
                active: draft.background == c.bg && draft.accent == c.accent,
            }
        })
        .collect()
}

fn build_bg_items(st: &Inner) -> Vec<BgItem> {
    let draft = &st.settings_draft;
    BACKGROUNDS
        .iter()
        .filter(|b| match st.bg_filter {
            1 => !b.light,
            2 => b.light,
            _ => true,
        })
        .map(|b| BgItem {
            id: b.id.into(),
            name: b.name.into(),
            light: b.light,
            bg: parse_hex(b.bg),
            panel: parse_hex(b.panel),
            raised: parse_hex(b.raised),
            line: parse_hex(b.line),
            linehi: parse_hex(b.linehi),
            txt1: parse_hex(b.txt1),
            dot: parse_hex(get_accent(b.accent).accent),
            active: draft.background == b.id,
        })
        .collect()
}

fn build_accent_items(st: &Inner) -> Vec<AccentItem> {
    let draft = &st.settings_draft;
    let light = get_background(&draft.background).light;
    crate::presets::ACCENTS
        .iter()
        .filter(|a| a.light == light)
        .map(|a| AccentItem {
            id: a.id.into(),
            name: a.name.into(),
            accent: parse_hex(a.accent),
            on_accent: parse_hex(a.on_accent),
            active: draft.accent == a.id,
        })
        .collect()
}

fn build_term_items(active_id: &str, ids: Option<&[&str]>) -> Vec<TermThemeItem> {
    TERM_THEMES
        .iter()
        .filter(|t| match ids {
            Some(list) => list.contains(&t.id),
            None => true,
        })
        .map(|t| TermThemeItem {
            id: t.id.into(),
            name: t.name.into(),
            bg: parse_hex(t.bg),
            fg: parse_hex(t.fg),
            cursor: parse_hex(t.cursor),
            dark: t.dark,
            active: active_id == t.id,
            section: "".into(),
        })
        .collect()
}

/// 工作区配色面板：按旧版分组（护眼柔和 / 深色 / 浅色 / 高对比），组前插入标题行。
fn build_workspace_term_items(active_id: &str) -> Vec<TermThemeItem> {
    let all = build_term_items(active_id, None);
    let soft = [
        "soft-slate",
        "forest-night",
        "warm-espresso",
        "twilight-blue",
        "warm-paper",
        "sage-light",
        "soft-daylight",
    ];
    let hi = ["high-contrast-dark", "high-contrast-light", "cyber-vivid"];
    let is_soft = |id: &str| soft.contains(&id);
    let is_hi = |id: &str| hi.contains(&id);
    let mut out = Vec::new();
    let mut push_group = |title: &str, items: Vec<TermThemeItem>| {
        if items.is_empty() {
            return;
        }
        out.push(TermThemeItem {
            id: "".into(),
            name: title.into(),
            bg: transparent_color(),
            fg: transparent_color(),
            cursor: transparent_color(),
            dark: false,
            active: false,
            section: title.into(),
        });
        out.extend(items);
    };
    push_group(
        "护眼柔和",
        all.iter()
            .filter(|t| is_soft(t.id.as_str()))
            .cloned()
            .collect(),
    );
    push_group(
        "深色",
        all.iter()
            .filter(|t| t.dark && !is_soft(t.id.as_str()) && !is_hi(t.id.as_str()))
            .cloned()
            .collect(),
    );
    push_group(
        "浅色",
        all.iter()
            .filter(|t| !t.dark && !is_soft(t.id.as_str()) && !is_hi(t.id.as_str()))
            .cloned()
            .collect(),
    );
    push_group(
        "高对比 / 鲜艳",
        all.iter()
            .filter(|t| is_hi(t.id.as_str()))
            .cloned()
            .collect(),
    );
    out
}

fn transparent_color() -> Color {
    Color::from_argb_f32(0.0, 0.0, 0.0, 0.0)
}

fn split_cols<T: Clone>(items: Vec<T>, cols: usize) -> Vec<Vec<T>> {
    let mut out = vec![Vec::new(); cols];
    for (i, item) in items.into_iter().enumerate() {
        out[i % cols].push(item);
    }
    out
}

fn push_settings(ui: &AppWindow, st: &Inner) {
    let draft = build_draft(st);
    let term_theme_id = st.settings_draft.term_theme.clone();
    ui.set_draft(draft);
    ui.set_tt_query(st.term_theme_query.clone().into());
    ui.set_tt_filter(st.term_theme_filter);
    let q = st.term_theme_query.trim().to_lowercase();
    let dark_n = TERM_THEMES.iter().filter(|t| t.dark).count();
    let filtered: Vec<TermThemeItem> = build_term_items(&term_theme_id, None)
        .into_iter()
        .filter(|t| {
            let name = t.name.to_string();
            (q.is_empty() || name.to_lowercase().contains(&q) || t.id.contains(q.as_str()))
                && match st.term_theme_filter {
                    1 => t.dark,
                    2 => !t.dark,
                    _ => true,
                }
        })
        .collect();
    ui.set_tt_count_label(
        format!(
            "显示 {} / {} 套 · 深色 {} · 浅色 {}",
            filtered.len(),
            TERM_THEMES.len(),
            dark_n,
            TERM_THEMES.len() - dark_n
        )
        .into(),
    );

    let combos = split_cols(build_combos(&st.settings_draft), 3);
    ui.set_combo_a(model(combos[0].clone()));
    ui.set_combo_b(model(combos[1].clone()));
    ui.set_combo_c(model(combos[2].clone()));

    let bgs = split_cols(build_bg_items(st), 3);
    ui.set_bg_a(model(bgs[0].clone()));
    ui.set_bg_b(model(bgs[1].clone()));
    ui.set_bg_c(model(bgs[2].clone()));

    let accs = split_cols(build_accent_items(st), 5);
    ui.set_acc_a(model(accs[0].clone()));
    ui.set_acc_b(model(accs[1].clone()));
    ui.set_acc_c(model(accs[2].clone()));
    ui.set_acc_d(model(accs[3].clone()));
    ui.set_acc_e(model(accs[4].clone()));

    let tq = split_cols(build_term_items(&term_theme_id, Some(&QUICK_TERM_IDS)), 3);
    ui.set_tq_a(model(tq[0].clone()));
    ui.set_tq_b(model(tq[1].clone()));
    ui.set_tq_c(model(tq[2].clone()));

    let tt = split_cols(filtered, 3);
    ui.set_tt_a(model(tt[0].clone()));
    ui.set_tt_b(model(tt[1].clone()));
    ui.set_tt_c(model(tt[2].clone()));

    ui.set_settings_dirty(st.is_dirty());
    ui.set_settings_page(st.settings_page);
    ui.set_settings_dialog_w(st.dialog_w);
    ui.set_settings_dialog_h(st.dialog_h);
    ui.set_settings_font_text(st.settings_draft.term_font.clone().into());
    ui.set_settings_scrollback_text(st.scrollback_text.clone().into());
    ui.set_ai_form(build_ai_form_view(st));
    push_extra_ui(ui, st);
}

// ── shortcuts / shortcut help ─────────────────────────────────────────────

/// 构建某个范围（全局 / 终端内 / 终端外）的快捷键行。
/// `show_custom = true` 用于设置页（显示自定义绑定）；`false` 用于快捷键总览（显示默认目录）。
fn shortcut_rows_for_scope(
    custom: Option<&BTreeMap<String, String>>,
    scope: &str,
    recording: Option<&str>,
) -> Vec<ShortcutRow> {
    crate::shortcuts::SHORTCUT_CATALOG
        .iter()
        .filter(|c| c.scope == scope)
        .map(|c| {
            let action_id = c.id.unwrap_or("");
            let is_recording = !action_id.is_empty() && recording == Some(action_id);
            let keys = match (c.id, custom) {
                (Some(id), Some(map)) => crate::shortcuts::display_keys(map, id),
                _ => c.keys.to_string(),
            };
            ShortcutRow {
                scope: c.scope.into(),
                keys: keys.into(),
                label: c.label.into(),
                action_id: action_id.into(),
                editable: c.id.is_some(),
                recording: is_recording,
            }
        })
        .collect()
}

/// 把快捷键行模型同步到设置页（含自定义/录制态）与快捷键总览（默认目录）。
pub(crate) fn push_shortcut_ui(ui: &AppWindow, st: &Inner) {
    let custom = &st.prefs.shortcuts.custom;
    let rec = st.recording_shortcut;
    let sched = |scope: &str, custom: Option<&BTreeMap<String, String>>| {
        model(shortcut_rows_for_scope(custom, scope, custom.and(rec)))
    };
    ui.set_settings_shortcut_rows_global(sched("全局", Some(custom)));
    ui.set_settings_shortcut_rows_terminal(sched("终端内", Some(custom)));
    ui.set_settings_shortcut_rows_outside(sched("终端外", Some(custom)));
    ui.set_help_shortcut_rows_global(sched("全局", None));
    ui.set_help_shortcut_rows_terminal(sched("终端内", None));
    ui.set_help_shortcut_rows_outside(sched("终端外", None));
}

/// 点击设置页「修改 / 取消」：进入或退出快捷键录制。
pub(crate) fn toggle_shortcut_recording(ui: &AppWindow, st: &mut Inner, action_id: &str) {
    if !st.settings_open {
        return;
    }
    let Some(&static_id) = crate::shortcuts::EDITABLE_ACTIONS
        .iter()
        .find(|candidate| **candidate == action_id)
    else {
        return;
    };
    if st.recording_shortcut == Some(static_id) {
        st.recording_shortcut = None;
    } else {
        st.recording_shortcut = Some(static_id);
    }
    push_shortcut_ui(ui, st);
}

/// 录制快捷键期间独占全部按键：Esc 取消，合法组合保存并提示冲突。
fn record_shortcut_key(
    ui: &AppWindow,
    st: &mut Inner,
    key: &jsh_terminal_view::Key,
    mods: &jsh_terminal_view::Modifiers,
    meta: bool,
) -> bool {
    let Some(action_id) = st.recording_shortcut else {
        return false;
    };
    if matches!(key, jsh_terminal_view::Key::Escape) {
        st.recording_shortcut = None;
        push_shortcut_ui(ui, st);
        return true;
    }
    let Some(combo) = crate::shortcuts::combo_from_event(key, mods, meta, mods.shift) else {
        // 不构成组合键（如单独字母/修饰键）：留在录制态等下一个按键，不触发其它快捷键。
        return true;
    };
    let mut custom = st.prefs.shortcuts.custom.clone();
    match crate::shortcuts::bind_recorded_combo(&mut custom, action_id, &combo) {
        Ok(normalized) => {
            st.prefs.shortcuts.custom = custom;
            st.recording_shortcut = None;
            if let Some(err) = persist_prefs_now(st) {
                notify(ui, &st.toast_gen, format!("保存快捷键失败：{err}"));
            }
            push_shortcut_ui(ui, st);
            notify(ui, &st.toast_gen, format!("快捷键已更新为 {normalized}"));
        }
        Err(msg) => {
            // 冲突/非法：保持录制状态，与现版一致只提示错误。
            notify(ui, &st.toast_gen, msg);
        }
    }
    true
}

/// 设置页「恢复默认」：清空全部自定义快捷键并持久化。
pub(crate) fn reset_custom_shortcuts(ui: &AppWindow, st: &mut Inner) {
    st.recording_shortcut = None;
    let had_custom = !st.prefs.shortcuts.custom.is_empty();
    st.prefs.shortcuts.custom.clear();
    if had_custom {
        if let Some(err) = persist_prefs_now(st) {
            notify(ui, &st.toast_gen, format!("保存快捷键失败：{err}"));
            push_shortcut_ui(ui, st);
            return;
        }
    }
    push_shortcut_ui(ui, st);
    notify(ui, &st.toast_gen, "已恢复全部默认快捷键");
}

/// 全局快捷键总览弹层（Ctrl+Shift+/）。
pub(crate) fn open_shortcut_help(ui: &AppWindow, st: &mut Inner) {
    if st.command_open
        || st.settings_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
        || st.shortcuts_help_open
    {
        return;
    }
    if st.vault_mode_is_uninitialized() {
        return;
    }
    close_ctx_menu(ui, st);
    st.shortcuts_help_open = true;
    st.right_panel_input_focused = false;
    terminal::clear_focus(st);
    push_shortcut_ui(ui, st);
    ui.set_shortcut_help_open(true);
}

pub(crate) fn close_shortcut_help(ui: &AppWindow, st: &mut Inner, restore: bool) {
    if !st.shortcuts_help_open {
        return;
    }
    st.shortcuts_help_open = false;
    ui.set_shortcut_help_open(false);
    if restore {
        restore_focus_if_workspace(st);
    }
    terminal::tick(ui, st);
}

/// 弹层/对话框是否占用键盘（对应原版 overlayOpen 与模态框）。
fn shortcut_overlay_open(st: &Inner) -> bool {
    st.command_open
        || st.settings_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
        || st.shortcuts_help_open
        || st.vault_mode_is_uninitialized()
}

/// 切换顶层标签（循环：+1 下一个 / -1 上一个），对应原版 `cycleTab`。
fn cycle_top_tab(ui: &AppWindow, st: &mut Inner, delta: i32) {
    let ids: Vec<i32> = st
        .sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        .map(|s| s.id)
        .collect();
    if ids.is_empty() {
        return;
    }
    let cur = ids.iter().position(|id| *id == st.active_sid);
    let next_idx = match cur {
        Some(i) => (i as i32 + delta).rem_euclid(ids.len() as i32) as usize,
        None if delta < 0 => ids.len() - 1,
        None => 0,
    };
    activate_top_tab(ui, st, ids[next_idx]);
}

/// 跳到第 N 个顶层标签（1..=9），对应原版 `gotoTab`。
fn goto_top_tab(ui: &AppWindow, st: &mut Inner, n: i32) {
    if n < 1 {
        return;
    }
    let id = st
        .sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        .nth((n - 1) as usize)
        .map(|s| s.id);
    if let Some(id) = id {
        activate_top_tab(ui, st, id);
    }
}

fn activate_top_tab(ui: &AppWindow, st: &mut Inner, id: i32) {
    let same = st.active_sid == id;
    st.active_sid = id;
    st.page = 1;
    st.right_panel_input_focused = false;
    st.forwards_dirty = true;
    if !same {
        terminal::on_active_pane_switched(st);
    }
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    push_home(ui, st);
}

/// 按几何方向在分屏窗格间移动焦点（对应原版 `focusPaneDirection`）。
fn focus_pane_direction(ui: &AppWindow, st: &mut Inner, dir: &str) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let Some(panes) = st.sessions[idx].panes.clone() else {
        return;
    };
    let (leaves, _) = panes.root.layout();
    let cur_id = panes.active_leaf;
    let Some(cur) = leaves.iter().find(|l| l.leaf_id == cur_id) else {
        return;
    };
    let ccx = cur.rect.x + cur.rect.w / 2.0;
    let ccy = cur.rect.y + cur.rect.h / 2.0;
    let mut best: Option<(i32, f32)> = None;
    for l in &leaves {
        if l.leaf_id == cur_id {
            continue;
        }
        let lcx = l.rect.x + l.rect.w / 2.0;
        let lcy = l.rect.y + l.rect.h / 2.0;
        let delta: f32;
        let in_span: bool;
        match dir {
            "left" => {
                in_span = l.rect.x + l.rect.w <= cur.rect.x + 0.001;
                delta = ccx - lcx;
            }
            "right" => {
                in_span = l.rect.x >= cur.rect.x + cur.rect.w - 0.001;
                delta = lcx - ccx;
            }
            "up" => {
                in_span = l.rect.y + l.rect.h <= cur.rect.y + 0.001;
                delta = ccy - lcy;
            }
            _ => {
                in_span = l.rect.y >= cur.rect.y + cur.rect.h - 0.001;
                delta = lcy - ccy;
            }
        }
        if !in_span || delta <= 0.0 {
            continue;
        }
        // 优先同一行/列上有重叠的窗格，其次取最近中心距离。
        let ortho = match dir {
            "left" | "right" => (lcy - ccy).abs(),
            _ => (lcx - ccx).abs(),
        };
        let score = delta + ortho * 2.0;
        if best.is_none_or(|(_, s)| score < s) {
            best = Some((l.leaf_id, score));
        }
    }
    if let Some((leaf_id, _)) = best {
        focus_leaf_callback(ui, st, leaf_id);
    }
}

/// 删除连接前的确认框（右键菜单 / Delete 键共用）。
fn open_delete_connection_confirm(ui: &AppWindow, st: &mut Inner, cid: i32) {
    let Some(c) = st.model.find(cid).cloned() else {
        return;
    };
    terminal::clear_focus(st);
    st.confirm_action = Some(ConfirmAction::DeleteConnection {
        service_id: c.service_id.clone(),
        name: c.name.clone(),
    });
    st.confirm_open = true;
    ui.set_confirm_title("删除连接".into());
    ui.set_confirm_message(
        format!(
            "删除连接「{}」（{} {}）？\n\n该操作不可恢复，保存的凭证也会一并删除。",
            c.name,
            c.protocol.as_str(),
            c.address()
        )
        .into(),
    );
    ui.set_confirm_label("删除连接".into());
    ui.set_confirm_third_label("".into());
    ui.set_confirm_third_primary(false);
    ui.set_confirm_check_label("".into());
    ui.set_confirm_checked(false);
    ui.set_confirm_open(true);
}

/// 首页键盘导航（对应现版 ConnectionsPage：↑↓ 选择、Enter 连接、F2 编辑、Delete 删除、Esc 取消焦点）。
fn handle_home_nav_key(
    ui: &AppWindow,
    st: &mut Inner,
    key: &jsh_terminal_view::Key,
) -> Option<bool> {
    let ids: Vec<i32> = {
        let rows = ui.get_rows();
        (0..rows.row_count())
            .filter_map(|i| rows.row_data(i))
            .filter(|r| r.kind == 1)
            .map(|r| r.id)
            .collect()
    };
    match key {
        jsh_terminal_view::Key::Up | jsh_terminal_view::Key::Down => {
            if ids.is_empty() {
                return Some(true);
            }
            let up = matches!(key, jsh_terminal_view::Key::Up);
            let cur = ids.iter().position(|id| *id == st.home_focus_id);
            let next = match (cur, up) {
                (Some(i), true) => i.saturating_sub(1),
                (Some(i), false) => (i + 1).min(ids.len() - 1),
                (None, true) => ids.len() - 1,
                (None, false) => 0,
            };
            st.home_focus_id = ids[next];
            ui.set_home_focused_id(st.home_focus_id);
            ensure_home_focus_visible(ui, st);
            Some(true)
        }
        jsh_terminal_view::Key::Enter => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                open_profile_session(ui, st, st.home_focus_id);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Function(2) => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                let id = st.home_focus_id;
                open_editor_edit(ui, st, id);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Delete => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                let id = st.home_focus_id;
                open_delete_connection_confirm(ui, st, id);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Escape => {
            if st.home_focus_id >= 0 {
                st.home_focus_id = -1;
                ui.set_home_focused_id(-1);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Text(t) if t == " " => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                open_profile_session(ui, st, st.home_focus_id);
                Some(true)
            } else {
                Some(false)
            }
        }
        jsh_terminal_view::Key::Function(10) => {
            if st.home_focus_id >= 0 && ids.contains(&st.home_focus_id) {
                let id = st.home_focus_id;
                open_home_card_ctx(ui, st, id, 420.0, 260.0);
                Some(true)
            } else {
                Some(false)
            }
        }
        _ => None,
    }
}

/// 计算首页焦点卡片所在行 y，滚动使其进入视口（最多 3 行上下文）。
fn ensure_home_focus_visible(ui: &AppWindow, st: &Inner) {
    if st.home_focus_id < 0 {
        return;
    }
    let rows = ui.get_rows();
    let compact = st.model.list_compact;
    let theme_compact = st.settings_saved.compact;
    let scale = (st.settings_saved.ui_scale as f32 / 100.0).clamp(0.75, 1.5);
    let card_h = (if compact {
        52.0
    } else if theme_compact {
        56.0
    } else {
        64.0
    }) * scale;
    let mut y = 0.0f32;
    let mut found = false;
    for i in 0..rows.row_count() {
        let Some(r) = rows.row_data(i) else { continue };
        let h = if r.kind == 0 {
            if i == 0 {
                22.0
            } else {
                30.0
            }
        } else {
            card_h
        };
        if r.kind == 1 && r.id == st.home_focus_id {
            found = true;
            break;
        }
        y += h + 8.0;
    }
    if !found {
        return;
    }
    // 让焦点卡片位于视口上方约 1.2 张卡片处（避免边缘遮挡）；至少 0。
    let scroll = (y - card_h * 1.2).max(0.0);
    ui.set_home_scroll_y(scroll);
}

/// 窗口宿主键的全局层：录制快捷键、Alt+F4、退出、Ctrl+F 路由、弹层 Esc、应用快捷键。
/// 返回 `true` 表示按键已被应用消费（不再交给终端/图形编码）。
pub(crate) fn handle_global_host_key(
    ui: &AppWindow,
    st: &mut Inner,
    key: &jsh_terminal_view::Key,
    mods: &jsh_terminal_view::Modifiers,
    meta: bool,
) -> bool {
    // 1) 录制快捷键优先独占全部按键。
    if st.recording_shortcut.is_some() {
        return record_shortcut_key(ui, st, key, mods, meta);
    }
    // 1b) 右键菜单打开时独占导航键（↑/↓/Home/End/Enter/Esc），其它键吞掉避免误触终端。
    if st.ctx_menu.is_some() {
        return handle_ctx_menu_key(ui, st, key);
    }

    // 2) Alt+F4：独立窗口按默认关闭策略把标签交还主窗口，主窗口按应用级退出处理。
    if mods.alt
        && !mods.ctrl
        && !mods.shift
        && !meta
        && matches!(key, jsh_terminal_view::Key::Function(4))
    {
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
            } else {
                merge_detached_to_main(ui, st);
            }
        } else {
            request_quit(ui, st);
        }
        return true;
    }

    let matched = crate::shortcuts::match_shortcut(&st.prefs.shortcuts.custom, key, mods, meta);

    // 3) 退出是最高优先级（弹层、输入框、终端内都生效）。
    if matched.as_ref().is_some_and(|m| m.id == "quit-app") {
        request_quit(ui, st);
        return true;
    }

    // 3b) 活动中心是轻量浮层：Esc 优先收起它，不影响终端/其它弹层。
    if st.activity_open && matches!(key, jsh_terminal_view::Key::Escape) {
        st.activity_open = false;
        ui.set_activity_open(false);
        return true;
    }

    // 4) Ctrl+F 全局路由（与原版 resolveCtrlFRoute 对齐）。
    if let jsh_terminal_view::Key::Text(text) = key {
        let lower = text.to_ascii_lowercase();
        if mods.ctrl && !mods.shift && !mods.alt && !meta && lower == "f" {
            // 文件编辑器：Ctrl+F 打开/关闭文件内查找条（不触发终端查找）。
            if st.file_editor_open {
                if let Some(ed) = st.file_editor.as_mut() {
                    if ed.kind == "text" || ed.kind == "hex" {
                        ed.find_open = !ed.find_open;
                        if !ed.find_open {
                            ed.find_result.clear();
                        } else {
                            refresh_editor_find(ed);
                        }
                    }
                }
                push_file_editor(ui, st);
                return true;
            }
            return route_ctrl_f(ui, st);
        }
    }

    // 5) 弹层打开时：Esc 关闭对应弹层，其余快捷键不生效（Slint 输入框继续处理文本）。
    if st.command_open {
        return false;
    }
    if st.settings_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_settings(ui, st, false);
            return true;
        }
        return false;
    }
    if st.shortcuts_help_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_shortcut_help(ui, st, true);
            return true;
        }
        return false;
    }
    if st.editor_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_editor(ui, st);
            return true;
        }
        return false;
    }
    if st.prompt_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_prompt(ui, st);
            return true;
        }
        return false;
    }
    if st.confirm_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            close_confirm(ui, st);
            return true;
        }
        if matches!(key, jsh_terminal_view::Key::Enter) && !ui.get_confirm_danger() {
            defer_ui_action(st, |ui| ui.invoke_confirm_accept());
            return true;
        }
        return false;
    }
    if st.file_editor_open {
        if matches!(key, jsh_terminal_view::Key::Escape) {
            // Esc：先关闭查找条，再关闭编辑器（脏文件弹确认）。
            let find_open = st.file_editor.as_ref().is_some_and(|ed| ed.find_open);
            if find_open {
                if let Some(ed) = st.file_editor.as_mut() {
                    ed.find_open = false;
                }
                push_file_editor(ui, st);
            } else {
                request_close_file_editor(ui, st);
            }
            return true;
        }
        if let jsh_terminal_view::Key::Text(text) = key {
            let lower = text.to_ascii_lowercase();
            if mods.ctrl && !mods.alt && !meta && lower == "s" {
                request_save_file_editor(ui, st);
                return true;
            }
            if mods.ctrl && !mods.shift && !mods.alt && !meta && lower == "f" {
                // Ctrl+F：打开/关闭文件内查找条（只对文本/HEX 视图有效）。
                if let Some(ed) = st.file_editor.as_mut() {
                    let can_find = ed.kind == "text" || ed.kind == "hex";
                    if can_find {
                        ed.find_open = !ed.find_open;
                        if !ed.find_open {
                            ed.find_result.clear();
                        } else {
                            refresh_editor_find(ed);
                        }
                    }
                }
                push_file_editor(ui, st);
                return true;
            }
        }
        return false;
    }
    if st.vault_mode_is_uninitialized() {
        return false;
    }
    if st.right_panel_input_focused {
        // AI 输入框内 Ctrl+V / Cmd+V：剪贴板包含图片时转为附件（纯文本粘贴仍交给输入框）。
        let in_ai_input = st.page == 1
            && st
                .active_index()
                .is_some_and(|i| st.sessions[i].right_panel == 2);
        if in_ai_input
            && !mods.alt
            && (mods.ctrl || meta)
            && matches!(key, jsh_terminal_view::Key::Text(t) if t.eq_ignore_ascii_case("v"))
            && paste_clipboard_image_into_ai(ui, st)
        {
            return true;
        }
        return false;
    }

    // 5b) 文件面板获得焦点时的面板级快捷键：Ctrl+F（在更早路由）、Esc、F2、Delete、F5。
    if st.page == 1 && (st.file_panel_focused || st.file_panel_input_focused) {
        if st.file_panel_input_focused || st.file_path_input_focused {
            if matches!(key, jsh_terminal_view::Key::Escape) {
                if st.file_path_input_focused {
                    // Esc 放弃路径草稿：UI 收到递增 tick 后恢复为当前已加载路径，不触发目录加载。
                    ui.set_file_path_reset_tick(ui.get_file_path_reset_tick() + 1);
                    st.file_path_input_focused = false;
                    return true;
                }
                let mut cleared = false;
                if let Some(idx) = st.active_index() {
                    if !st.sessions[idx].file_filter.is_empty() {
                        st.sessions[idx].file_filter.clear();
                        expand_ancestors_for_filter(&mut st.sessions[idx]);
                        rebuild_tree_files(&mut st.sessions[idx]);
                        cleared = true;
                    }
                }
                if cleared {
                    ui.set_ws_file_filter("".into());
                    push_file_panel(ui, st);
                } else {
                    st.file_panel_input_focused = false;
                    st.file_panel_focused = false;
                }
                return true;
            }
        } else {
            // 文件面板 Ctrl+C / Ctrl+V：支持本地 ↔ 资源管理器 ↔ 远端（SFTP/FTP/SMB）复制粘贴。
            if let jsh_terminal_view::Key::Text(t) = key {
                if (mods.ctrl || meta) && !mods.alt && !mods.shift {
                    let lower = t.to_ascii_lowercase();
                    if lower == "c" {
                        copy_selected_file_item(ui, st);
                        return true;
                    }
                    if lower == "v" {
                        paste_files_into_active(ui, st);
                        return true;
                    }
                }
            }
            match key {
                jsh_terminal_view::Key::Escape => {
                    let mut cleared = false;
                    if let Some(idx) = st.active_index() {
                        if !st.sessions[idx].file_filter.is_empty() {
                            st.sessions[idx].file_filter.clear();
                            expand_ancestors_for_filter(&mut st.sessions[idx]);
                            rebuild_tree_files(&mut st.sessions[idx]);
                            cleared = true;
                        }
                    }
                    if cleared {
                        ui.set_ws_file_filter("".into());
                        push_file_panel(ui, st);
                    } else {
                        st.file_panel_focused = false;
                    }
                    return true;
                }
                jsh_terminal_view::Key::Function(2) => {
                    let has_selection = st
                        .active_index()
                        .is_some_and(|idx| selected_file(&st.sessions[idx]).is_some());
                    if has_selection {
                        defer_ui_action(st, |ui| ui.invoke_file_rename());
                    } else {
                        notify(ui, &st.toast_gen, "请先选择要重命名的文件或文件夹");
                    }
                    return true;
                }
                jsh_terminal_view::Key::Delete => {
                    let has_selection = st
                        .active_index()
                        .is_some_and(|idx| selected_file(&st.sessions[idx]).is_some());
                    if has_selection {
                        defer_ui_action(st, |ui| ui.invoke_file_delete());
                    } else {
                        notify(ui, &st.toast_gen, "请先选择要删除的文件或文件夹");
                    }
                    return true;
                }
                jsh_terminal_view::Key::Function(5) => {
                    load_active_dir(ui, st, None);
                    return true;
                }
                _ => {}
            }
        }
    }

    // 6) 输入控件/终端搜索框聚焦时快捷键不生效（保留输入语义）。
    let search_input_focused = st.page == 1 && terminal_search_input_focused(st);
    if search_input_focused {
        return false;
    }
    if st.home_search_focused {
        return false;
    }

    // 首页键盘导航（不依赖快捷键匹配表，也不影响全局快捷键）。
    if st.page == 0 {
        if let Some(handled) = handle_home_nav_key(ui, st, key) {
            return handled;
        }
    }

    // 终端多行粘贴确认：粘贴包含换行且设置开启时先弹确认框（对应现版 confirmMultilinePaste）。
    if st.page == 1
        && st.settings_saved.confirm_multiline_paste
        && terminal::has_terminal_focus(st)
        && terminal::active_session_terminal(st).is_some()
    {
        let is_paste = match key {
            jsh_terminal_view::Key::Text(t) => {
                let lower = t.to_ascii_lowercase();
                lower == "v" && mods.ctrl && !mods.alt && !meta
            }
            jsh_terminal_view::Key::Insert => mods.shift && !mods.ctrl && !mods.alt && !meta,
            _ => false,
        };
        if is_paste {
            let text = terminal::clipboard_read_text(st);
            if jsh_terminal_view::needs_multiline_paste_confirm(&text) {
                let lines = jsh_terminal_view::paste_line_count(&text);
                let mut preview: String = text.chars().take(400).collect();
                if text.chars().count() > 400 {
                    preview.push('…');
                }
                terminal::clear_focus(st);
                st.confirm_action = Some(ConfirmAction::PasteMultiline { text });
                st.confirm_open = true;
                ui.set_confirm_title("确认粘贴多行内容".into());
                ui.set_confirm_message(
                    format!("将粘贴 {lines} 行文本到终端：\n\n{preview}").into(),
                );
                ui.set_confirm_label("确认粘贴".into());
                ui.set_confirm_third_label("".into());
                ui.set_confirm_third_primary(false);
                ui.set_confirm_danger(false);
                ui.set_confirm_check_label(
                    "以后不再提示（静默粘贴多行内容，可在 设置 → 终端 中重新开启）".into(),
                );
                ui.set_confirm_checked(false);
                ui.set_confirm_open(true);
                return true;
            }
        }
    }

    // 原生附加的常用快捷键：Ctrl+, 打开设置、Ctrl+B 切文件面板、Ctrl+Shift+P 兼容旧原生键位。
    if let jsh_terminal_view::Key::Text(text) = key {
        let lower = text.to_ascii_lowercase();
        if mods.ctrl && !mods.alt && !meta {
            if lower == "," || (lower == "<" && mods.shift) {
                open_settings(ui, st, 0);
                return true;
            }
            if lower == "b" && !mods.shift && st.page == 1 {
                toggle_files_active(ui, st);
                return true;
            }
            if lower == "p" && mods.shift {
                open_command_palette(ui, st);
                return true;
            }
        }
    }

    let Some(m) = matched else {
        return false;
    };

    // 7) 终端/图形焦点下：仅 inTerminal 档拦截，其余交给终端/远端。
    let terminal_like = st.page == 1
        && st
            .active_index()
            .is_some_and(|idx| st.sessions[idx].graphics() || terminal::has_terminal_focus(st));
    if terminal_like && !m.in_terminal {
        return false;
    }

    match m.id {
        "new-terminal" => {
            open_local_tab(ui, st);
            true
        }
        "close-tab" => {
            if st.page == 1 && st.active_sid >= 0 {
                close_tab(ui, st, st.active_sid);
            }
            true
        }
        "undo-close" => {
            undo_closed_tab(ui, st);
            true
        }
        "cycle-tab" => {
            cycle_top_tab(ui, st, m.num.unwrap_or(1));
            true
        }
        "goto-tab" => {
            goto_top_tab(ui, st, m.num.unwrap_or(1));
            true
        }
        "command-palette" => {
            open_command_palette(ui, st);
            true
        }
        "shortcuts-help" => {
            open_shortcut_help(ui, st);
            true
        }
        "focus-pane" => {
            focus_pane_direction(ui, st, m.arg.unwrap_or("left"));
            true
        }
        "split-pane" => {
            let dir = if m.arg == Some("vertical") { 1 } else { 0 };
            split_active_leaf(ui, st, dir);
            true
        }
        _ => false,
    }
}

/// Ctrl+F 路由：文件编辑器放行；弹层抑制；文件面板→聚焦过滤框；图形放行；终端→打开搜索；
/// 纯文件会话（FTP / 非 WMI SMB）→聚焦文件过滤框；首页/无会话→抑制。
fn route_ctrl_f(ui: &AppWindow, st: &mut Inner) -> bool {
    if st.right_panel_input_focused {
        return false;
    }
    if st.file_editor_open {
        return false;
    }
    if shortcut_overlay_open(st) {
        return true;
    }
    if st.page != 1 || st.active_index().is_none() {
        return true;
    }
    if st.file_panel_input_focused
        || (st.file_panel_focused
            && st
                .active_index()
                .is_some_and(|idx| st.sessions[idx].files_open))
    {
        ui.set_file_filter_focus_request(ui.get_file_filter_focus_request() + 1);
        return true;
    }
    let Some(idx) = st.active_index() else {
        return true;
    };
    if st.sessions[idx].graphics() {
        // 图形画布焦点：Ctrl+F 交给远端（与现版 passthrough 一致）。
        return false;
    }
    if st.sessions[idx].file_only() {
        ui.set_file_filter_focus_request(ui.get_file_filter_focus_request() + 1);
        return true;
    }
    if st.sessions[idx].terminal.is_some() && st.sessions[idx].phase == Phase::Ready {
        let slot = st.active_pane_slot();
        terminal::open_search_in_slot(ui, st, slot);
        return true;
    }
    true
}

fn terminal_search_input_focused(st: &Inner) -> bool {
    terminal::active_search_open(st)
}

// ── generic context menu (right click) ───────────────────────────────────

fn ctx_proto_icon(proto: Protocol) -> &'static str {
    match proto {
        Protocol::Ssh => "terminal",
        Protocol::Rdp => "monitor",
        Protocol::Vnc => "eye",
        Protocol::Telnet => "telnet",
        Protocol::Ftp | Protocol::Smb => "folder-search",
        Protocol::Serial => "cable",
        Protocol::Local => "laptop",
    }
}

fn push_ctx_menu_ui(ui: &AppWindow, st: &Inner) {
    let Some(menu) = &st.ctx_menu else {
        ui.set_ctx_open(false);
        ui.set_ctx_items(model(Vec::<MenuItem>::new()));
        ui.set_ctx_selected(-1);
        return;
    };
    let items: Vec<MenuItem> = menu
        .entries
        .iter()
        .map(|e| MenuItem {
            id: e.id.clone().into(),
            label: e.label.clone().into(),
            hint: e.hint.clone().into(),
            icon: e.icon.into(),
            danger: e.danger,
            disabled: e.disabled,
            reason: e.reason.clone().into(),
            separator: e.separator,
        })
        .collect();
    ui.set_ctx_items(model(items));
    ui.set_ctx_open(true);
    ui.set_ctx_selected(menu.selected.map(|i| i as i32).unwrap_or(-1));
    ui.set_ctx_x(menu.x);
    ui.set_ctx_y(menu.y);
    ui.set_ctx_header_title(menu.header_title.clone().into());
    ui.set_ctx_header_subtitle(menu.header_subtitle.clone().into());
    ui.set_ctx_header_icon(menu.header_icon.into());
}

fn open_ctx_menu(
    ui: &AppWindow,
    st: &mut Inner,
    x: f32,
    y: f32,
    header: (&str, String, &'static str),
    entries: Vec<CtxEntry>,
) {
    let selected = entries
        .iter()
        .position(|e| !e.separator && !e.disabled && !e.id.is_empty());
    st.ctx_menu = Some(CtxMenuState {
        entries,
        selected,
        x: x.max(0.0),
        y: y.max(0.0),
        header_title: header.0.to_string(),
        header_subtitle: header.1,
        header_icon: header.2,
    });
    push_ctx_menu_ui(ui, st);
}

pub(crate) fn close_ctx_menu(ui: &AppWindow, st: &mut Inner) {
    if st.ctx_menu.take().is_some() {
        push_ctx_menu_ui(ui, st);
    }
}

pub(crate) fn ctx_hover(ui: &AppWindow, st: &mut Inner, index: i32) {
    let Some(menu) = st.ctx_menu.as_mut() else {
        return;
    };
    let idx = index.max(0) as usize;
    if menu
        .entries
        .get(idx)
        .is_some_and(|e| !e.separator && !e.disabled && !e.id.is_empty())
    {
        menu.selected = Some(idx);
        ui.set_ctx_selected(idx as i32);
    }
}

fn ctx_move_selection(ui: &AppWindow, st: &mut Inner, delta: i32) {
    let Some(menu) = st.ctx_menu.as_mut() else {
        return;
    };
    let n = menu.entries.len();
    if n == 0 {
        return;
    }
    let start = menu.selected.unwrap_or(0) as i32;
    let mut cur = start;
    for _ in 0..n {
        cur = (cur + delta).rem_euclid(n as i32);
        let e = &menu.entries[cur as usize];
        if !e.separator && !e.disabled && !e.id.is_empty() {
            menu.selected = Some(cur as usize);
            ui.set_ctx_selected(cur);
            return;
        }
    }
}

fn handle_ctx_menu_key(ui: &AppWindow, st: &mut Inner, key: &jsh_terminal_view::Key) -> bool {
    let Some(menu) = &st.ctx_menu else {
        return false;
    };
    if matches!(key, jsh_terminal_view::Key::Escape) {
        close_ctx_menu(ui, st);
        restore_focus_if_workspace(st);
        return true;
    }
    if matches!(key, jsh_terminal_view::Key::Up) {
        ctx_move_selection(ui, st, -1);
        return true;
    }
    if matches!(key, jsh_terminal_view::Key::Down) {
        ctx_move_selection(ui, st, 1);
        return true;
    }
    if matches!(key, jsh_terminal_view::Key::Enter)
        || matches!(key, jsh_terminal_view::Key::Text(t) if t == " ")
    {
        if let Some(idx) = menu.selected {
            if let Some(e) = menu.entries.get(idx).cloned() {
                if !e.disabled {
                    close_ctx_menu(ui, st);
                    handle_ctx_pick(ui, st, &e.id);
                }
            }
        }
        return true;
    }
    // 菜单打开期间吞掉其它按键，不让终端/全局快捷键误触。
    true
}

pub(crate) fn ctx_pick(ui: &AppWindow, st: &mut Inner, id: String, _index: i32) {
    // 鼠标点击可能发生在任意菜单项上：先关闭菜单再分发动作。
    close_ctx_menu(ui, st);
    handle_ctx_pick(ui, st, &id);
}

fn open_home_card_ctx(ui: &AppWindow, st: &mut Inner, id: i32, x: f32, y: f32) {
    let Some(c) = st.model.find(id).cloned() else {
        return;
    };
    let entries = vec![
        CtxEntry::item(format!("conn-connect:{id}"), "连接")
            .hint("Enter")
            .icon("connect"),
        CtxEntry::item(format!("conn-edit:{id}"), "编辑")
            .hint("F2")
            .icon("pencil"),
        CtxEntry::item(format!("conn-dup:{id}"), "复制连接").icon("copy"),
        CtxEntry::item(
            format!("conn-fav:{id}"),
            if c.fav { "取消收藏" } else { "收藏" },
        )
        .icon("star"),
        CtxEntry::sep(),
        CtxEntry::item(format!("conn-move:{id}"), "移动到分组").icon("folder"),
        CtxEntry::item(format!("conn-copy-group:{id}"), "复制到分组").icon("folder-plus"),
        CtxEntry::sep(),
        CtxEntry::item(format!("conn-delete:{id}"), "删除连接")
            .icon("trash")
            .danger(),
    ];
    open_ctx_menu(
        ui,
        st,
        x,
        y,
        (
            &c.name,
            format!("{} · {}", c.protocol.as_str(), c.address()),
            ctx_proto_icon(c.protocol),
        ),
        entries,
    );
}

fn open_group_pick_ctx(ui: &AppWindow, st: &mut Inner, conn_id: i32, for_copy: bool) {
    let Some(c) = st.model.find(conn_id).cloned() else {
        return;
    };
    let groups = st.model.custom_group_names();
    let mut entries: Vec<CtxEntry> = Vec::new();
    if for_copy {
        for g in &groups {
            let mut e =
                CtxEntry::item(format!("gp-copy:{conn_id}\u{1f}{g}"), g.clone()).icon("folder");
            if c.group.as_deref() == Some(g.as_str()) {
                e = e.hint("当前");
            }
            entries.push(e);
        }
        if c.group.is_some() {
            entries.push(
                CtxEntry::item(format!("gp-copy-ungroup:{conn_id}"), "复制到未分组").icon("folder"),
            );
        }
        entries.push(
            CtxEntry::item(format!("gp-copy-custom:{conn_id}"), "复制到分组…").icon("folder-plus"),
        );
        open_ctx_menu(
            ui,
            st,
            st.ctx_menu.as_ref().map_or(120.0, |m| m.x + 16.0),
            st.ctx_menu.as_ref().map_or(120.0, |m| m.y + 16.0),
            (
                "复制到分组",
                format!(
                    "{} · 当前分组：{}",
                    c.name,
                    c.group.as_deref().unwrap_or("不分组")
                ),
                "copy",
            ),
            entries,
        );
    } else {
        for g in &groups {
            let mut e =
                CtxEntry::item(format!("gp-move:{conn_id}\u{1f}{g}"), g.clone()).icon("folder");
            if c.group.as_deref() == Some(g.as_str()) {
                e = e.disabled("已在其中");
            }
            entries.push(e);
        }
        if c.group.is_some() {
            entries.push(
                CtxEntry::item(format!("gp-move-ungroup:{conn_id}"), "移出分组").icon("folder"),
            );
        }
        entries.push(
            CtxEntry::item(format!("gp-move-custom:{conn_id}"), "输入分组名…").icon("folder-plus"),
        );
        open_ctx_menu(
            ui,
            st,
            st.ctx_menu.as_ref().map_or(120.0, |m| m.x + 16.0),
            st.ctx_menu.as_ref().map_or(120.0, |m| m.y + 16.0),
            (
                "移动到分组",
                format!(
                    "{} · 当前分组：{}",
                    c.name,
                    c.group.as_deref().unwrap_or("不分组")
                ),
                "folder",
            ),
            entries,
        );
    }
}

fn open_home_group_ctx(ui: &AppWindow, st: &mut Inner, name: &str, x: f32, y: f32) {
    if !st.model.custom_group_names().iter().any(|g| g == name) {
        return;
    }
    let entries = vec![
        CtxEntry::item(format!("grp-new:{name}"), "在此分组新建连接").icon("plus"),
        CtxEntry::item(format!("grp-rename:{name}"), "重命名分组").icon("pencil"),
        CtxEntry::item(format!("grp-delete:{name}"), "删除分组")
            .icon("trash")
            .danger(),
    ];
    open_ctx_menu(ui, st, x, y, (name, "自定义分组".into(), "folder"), entries);
}

fn open_home_blank_ctx(ui: &AppWindow, st: &mut Inner, x: f32, y: f32) {
    if st.model.connections.is_empty() && st.model.custom_group_names().is_empty() {
        // 空库：仅保留新建/导入
    }
    let entries = vec![
        CtxEntry::item("home-new", "新建连接").icon("plus"),
        CtxEntry::item("home-import", "导入连接…").icon("upload"),
        CtxEntry::sep(),
        CtxEntry::item("home-refresh", "刷新").icon("refresh"),
    ];
    open_ctx_menu(ui, st, x, y, ("", String::new(), ""), entries);
}

/// 终端右键菜单（宿主事件 ContextMenu 触发；坐标为终端视图内相对坐标，此处按窗口偏移近似）。
pub(crate) fn open_terminal_ctx_menu(ui: &AppWindow, st: &mut Inner, x: f32, y: f32) {
    if st.ctx_menu.is_some()
        || st.settings_open
        || st.command_open
        || st.editor_open
        || st.prompt_open
        || st.confirm_open
        || st.file_editor_open
    {
        return;
    }
    let Some(idx) = st.active_index() else {
        return;
    };
    let has_selection = terminal::active_session_terminal(st)
        .map(|t| t.borrow().selected_text().is_some_and(|s| !s.is_empty()))
        .unwrap_or(false);
    let is_ssh = st.sessions[idx].protocol == Protocol::Ssh;
    let has_terminal = terminal::active_session_terminal(st).is_some();
    let mut entries = vec![
        if has_selection {
            CtxEntry::item("term-copy", "复制选中")
                .hint("Ctrl+C")
                .icon("copy")
        } else {
            CtxEntry::item("term-copy", "复制选中")
                .hint("Ctrl+C")
                .icon("copy")
                .disabled("没有选中内容")
        },
        CtxEntry::item("term-paste", "粘贴")
            .hint("Ctrl+V")
            .icon("upload"),
        CtxEntry::item("term-select-all", "全选").icon("grid"),
        CtxEntry::item("term-clear", "清屏").icon("trash"),
        CtxEntry::item(
            "term-toggle-copy-on-select",
            if st.terminal_mgr.copy_on_select {
                "选中自动复制：开"
            } else {
                "选中自动复制：关"
            },
        )
        .icon("copy"),
        CtxEntry::item("term-export-log", "导出终端输出…").icon("download"),
        CtxEntry::sep(),
        CtxEntry::item("term-search", "搜索终端内容")
            .hint("Ctrl+F")
            .icon("search"),
        CtxEntry::item("term-reset-zoom", "重置字号")
            .hint("Ctrl+0")
            .icon("refresh"),
    ];
    if is_ssh && has_terminal {
        entries.push(CtxEntry::sep());
        entries
            .push(CtxEntry::item("term-server-modify", "服务端修改（登录审计面）…").icon("shield"));
    }
    // 优先使用当前活跃终端窗格的真实逻辑原点（分屏下也能精确落到鼠标位置）。
    let (menu_x, menu_y) = if let Some((ox, oy)) = terminal::active_pane_origin(st) {
        (ox + x, oy + y)
    } else {
        let offset_x = if st.sessions[idx].files_open {
            st.prefs.file_panel_width.clamp(220, 640) as f32 + 52.0
        } else {
            52.0
        };
        (x + offset_x, y + 120.0)
    };
    open_ctx_menu(
        ui,
        st,
        menu_x,
        menu_y,
        (
            "终端",
            format!(
                "{} · {}",
                st.sessions[idx].name,
                st.sessions[idx].user_host()
            ),
            "terminal",
        ),
        entries,
    );
}

fn defer_ui_action(st: &mut Inner, action: impl FnOnce(&AppWindow) + 'static) {
    st.pending_ui_action = Some(Box::new(action));
}

fn open_tab_ctx(ui: &AppWindow, st: &mut Inner, id: i32, x: f32, y: f32) {
    let Some(sess) = st
        .sessions
        .iter()
        .find(|s| s.id == id && !s.pane_secondary && s.detached_window.is_none())
    else {
        return;
    };
    let name = sess.name.clone();
    let proto = sess.protocol;
    let subtitle = format!("{} · {}", proto.as_str(), sess.user_host());
    let addr = sess.address();
    let top_count = st.top_level_session_count();
    let graphics = sess.graphics();
    let mut entries = vec![CtxEntry::item(format!("tab-close:{id}"), "关闭")
        .hint("Ctrl+W")
        .icon("close")];
    if top_count > 1 {
        entries.push(CtxEntry::item(format!("tab-close-others:{id}"), "关闭其它").icon("close"));
        entries.push(CtxEntry::item(format!("tab-close-right:{id}"), "关闭右侧标签").icon("close"));
    }
    if graphics {
        entries.push(
            CtxEntry::item(format!("tab-detach:{id}"), "在新窗口中打开")
                .icon("expand")
                .disabled("图形会话仅支持单窗格"),
        );
    } else {
        entries.push(CtxEntry::item(format!("tab-detach:{id}"), "在新窗口中打开").icon("expand"));
    }
    entries.push(
        CtxEntry::item("tab-close-all", "关闭全部")
            .icon("trash")
            .danger(),
    );
    entries.push(CtxEntry::sep());
    entries.push(
        CtxEntry::item(format!("tab-copy-ip:{id}"), format!("复制IP地址（{addr}）")).icon("copy"),
    );
    entries.push(
        CtxEntry::item(
            "tab-toggle-recording",
            if st.recording_enabled {
                "关闭会话录像"
            } else {
                "开启会话录像（默认关闭）"
            },
        )
        .icon("record"),
    );
    entries.push(
        CtxEntry::item(
            format!("tab-recording-status:{id}"),
            if st.recording_enabled {
                "查看该标签会话录像状态"
            } else {
                "查看该标签会话录像状态（录像未开启）"
            },
        )
        .icon("info"),
    );
    entries.push(
        CtxEntry::item(format!("tab-new:{id}"), "新建标签页")
            .hint("同连接新标签")
            .icon("plus"),
    );
    open_ctx_menu(
        ui,
        st,
        x,
        y,
        (&name, subtitle, ctx_proto_icon(proto)),
        entries,
    );
}

fn open_file_ctx(ui: &AppWindow, st: &mut Inner, index: i32, x: f32, y: f32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let Some(item) = st.sessions[idx].files.get(index.max(0) as usize).cloned() else {
        return;
    };
    // 右键对象同时成为当前选中项，保证右键菜单的“到此处”/新建/上传目标
    // 与工具栏操作和列表视觉高亮完全一致。
    if index >= 0 && st.sessions[idx].tree_selected != index {
        st.sessions[idx].tree_selected = index;
        push_file_panel(ui, st);
    }
    let proto = st.sessions[idx].protocol;
    let is_local = proto == Protocol::Local;
    let is_remote = !is_local;
    let header_subtitle = if item.is_dir {
        "文件夹".to_string()
    } else {
        format!("{} 字节", item.size)
    };
    let icon = if item.is_dir { "folder" } else { "file" };
    let mut entries: Vec<CtxEntry> = Vec::new();
    if item.is_dir {
        entries.push(CtxEntry::item(format!("file-enter:{index}"), "进入目录").icon("folder"));
        if is_local {
            entries.push(
                CtxEntry::item(format!("file-open-folder:{index}"), "在文件管理器中打开")
                    .icon("folder-search"),
            );
        }
    } else {
        entries.push(CtxEntry::item(format!("file-open:{index}"), "在内置编辑器打开").icon("file"));
        if is_local {
            entries.push(
                CtxEntry::item(format!("file-open-system:{index}"), "用系统程序打开")
                    .icon("laptop"),
            );
        }
    }
    if item.is_dir && (is_local || proto == Protocol::Ssh) {
        entries
            .push(CtxEntry::item(format!("file-cd:{index}"), "在终端进入此目录").icon("terminal"));
    }
    if is_local || proto == Protocol::Ssh {
        entries.push(
            CtxEntry::item(format!("file-send-path:{index}"), "发送路径到终端").icon("terminal"),
        );
    }
    entries.push(CtxEntry::sep());
    entries.push(CtxEntry::item("file-new-folder", "新建目录").icon("folder-plus"));
    entries.push(CtxEntry::item("file-new-file", "新建文件").icon("file"));
    if is_remote {
        entries.push(CtxEntry::item("file-upload", "上传文件到此处…").icon("upload"));
    }
    if matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
        entries.push(CtxEntry::item("file-upload-dir", "上传目录到此处…（递归）").icon("upload"));
    }
    if item.is_dir {
        let mut entry =
            CtxEntry::item(format!("file-download:{index}"), "下载目录到本地…").icon("download");
        if !matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
            entry = entry.disabled("当前协议不支持目录递归下载");
        }
        entries.push(entry);
    } else {
        entries.push(
            CtxEntry::item(format!("file-download:{index}"), "下载/另存为…").icon("download"),
        );
    }
    if proto == Protocol::Ssh {
        entries.push(
            CtxEntry::item("file-compress-upload", "压缩上传到此处（tar.gz）").icon("upload"),
        );
        entries.push(
            CtxEntry::item(
                format!("file-compress-download:{index}"),
                "压缩下载（tar.gz）",
            )
            .icon("download"),
        );
    }
    entries.push(CtxEntry::sep());
    entries.push(
        CtxEntry::item(
            format!("file-copy-item:{index}"),
            if item.is_dir { "复制目录" } else { "复制文件" },
        )
        .hint("Ctrl+C")
        .icon("copy"),
    );
    entries.push(
        CtxEntry::item("file-paste-here", "粘贴到此处")
            .hint("Ctrl+V")
            .icon("upload"),
    );
    entries.push(CtxEntry::item(format!("file-copy-name:{index}"), "复制文件名").icon("copy"));
    let mut copy_path_entry =
        CtxEntry::item(format!("file-copy-path:{index}"), "复制路径").icon("copy");
    if item.path.is_empty() {
        copy_path_entry = copy_path_entry.disabled("无可用路径");
    }
    entries.push(copy_path_entry);
    entries.push(
        CtxEntry::item(format!("file-rename:{index}"), "重命名")
            .hint("F2")
            .icon("pencil"),
    );
    entries.push(CtxEntry::item(format!("file-props:{index}"), "查看属性").icon("info"));
    entries.push(
        CtxEntry::item(
            format!("file-delete:{index}"),
            if item.is_dir {
                "删除目录"
            } else {
                "删除文件"
            },
        )
        .hint("Del")
        .icon("trash")
        .danger(),
    );
    entries.push(CtxEntry::sep());
    entries.push(
        CtxEntry::item("file-refresh", "刷新")
            .hint("F5")
            .icon("refresh"),
    );
    open_ctx_menu(ui, st, x, y, (&item.name, header_subtitle, icon), entries);
}

/// 文件列表空白处右键：目标固定为当前目录（同时清除行选中，避免误用旧目标）。
fn open_file_blank_ctx(ui: &AppWindow, st: &mut Inner, x: f32, y: f32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    if st.sessions[idx].tree_selected != -1 {
        st.sessions[idx].tree_selected = -1;
        push_file_panel(ui, st);
    }
    let proto = st.sessions[idx].protocol;
    let dir = st.sessions[idx].file_path.clone();
    let subtitle = if dir.is_empty() { "当前目录".to_string() } else { dir.clone() };
    let mut entries: Vec<CtxEntry> = Vec::new();
    entries.push(CtxEntry::item("file-new-folder", "新建目录").icon("folder-plus"));
    entries.push(CtxEntry::item("file-new-file", "新建文件").icon("file"));
    entries.push(CtxEntry::item(
        "file-upload",
        if proto == Protocol::Local {
            "本地复制文件到此处…"
        } else {
            "上传文件到此处…"
        },
    )
    .icon("upload"));
    if matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
        entries.push(CtxEntry::item("file-upload-dir", "上传目录到此处…（递归）").icon("upload"));
    }
    if proto == Protocol::Ssh {
        entries.push(CtxEntry::item("file-compress-upload", "压缩上传到此处（tar.gz）").icon("upload"));
    }
    entries.push(CtxEntry::sep());
    entries.push(
        CtxEntry::item("file-paste-here", "粘贴到此处")
            .hint("Ctrl+V")
            .icon("upload"),
    );
    entries.push(
        CtxEntry::item("file-refresh", "刷新")
            .hint("F5")
            .icon("refresh"),
    );
    open_ctx_menu(ui, st, x, y, ("当前目录", subtitle, "folder"), entries);
}

/// 统一下载入口（下载按钮 / 远端行拖出 / 本地目录拖出）：
/// 目录：FTP/SMB 递归下载，SFTP 压缩下载；文件：另存为，FTP 已存在同名本地文件时询问断点续传。
fn begin_item_download(ui: &AppWindow, st: &mut Inner, idx: usize, item: &FileItem) {
    let (tab_id, proto, sid) = {
        let s = &st.sessions[idx];
        (s.id, s.protocol, s.service_sid.clone())
    };
    if item.is_dir {
        match proto {
            Protocol::Ssh | Protocol::Ftp | Protocol::Smb => {
                let Some(sid) = sid else {
                    notify(ui, &st.toast_gen, "会话尚未就绪，无法下载目录");
                    return;
                };
                let Some(dir) = native_pick_folder(ui, st, "下载目录到本地：选择保存目录")
                else {
                    return;
                };
                spawn_file_job_ui(
                    st,
                    FileJob::DownloadDir {
                        proto,
                        sid: Some(sid),
                        remote_path: item.path.clone(),
                        local_dir: dir.to_string_lossy().to_string(),
                    },
                    Some(tab_id),
                    false,
                );
            }
            _ => notify(
                ui,
                &st.toast_gen,
                "目录下载仅支持远端会话（本地目录请直接在文件管理器操作）",
            ),
        }
        return;
    }
    let title = if proto == Protocol::Local {
        "本地复制（下载）：另存为"
    } else {
        "下载文件：另存为"
    };
    let Some(path) = native_save_file(
        ui,
        st,
        title,
        &item.name,
        &[FileFilter::new("所有文件", &["*.*"])],
    ) else {
        return;
    };
    let local_path = path.to_string_lossy().to_string();
    if proto == Protocol::Ftp {
        let exists_size = std::fs::metadata(&path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        if exists_size > 0 {
            terminal::clear_focus(st);
            st.confirm_action = Some(ConfirmAction::FtpDownloadResume {
                tab_id,
                proto,
                sid,
                remote_path: item.path.clone(),
                local_path,
            });
            st.confirm_open = true;
            ui.set_confirm_third_label("从断点续传".into());
            ui.set_confirm_third_primary(true);
            ui.set_confirm_check_label("".into());
            ui.set_confirm_checked(false);
            ui.set_confirm_danger(true);
            ui.set_confirm_title("FTP 断点续传".into());
            ui.set_confirm_message(
                format!(
                    "本地已存在同名文件（{}），是否从断点续传？\n选择「从断点续传」将按已有长度续传（服务器不支持 REST 时回退全量）；选择「覆盖原文件」将重新全量下载。",
                    format_size(exists_size)
                )
                .into(),
            );
            ui.set_confirm_label("覆盖原文件".into());
            ui.set_confirm_open(true);
            return;
        }
    }
    spawn_file_job_ui(
        st,
        FileJob::Download {
            proto,
            sid,
            remote_path: item.path.clone(),
            local_path,
            resume: None,
        },
        Some(tab_id),
        true,
    );
}

fn handle_tab_file_ctx(ui: &AppWindow, st: &mut Inner, kind: &str, rest: &str, id: &str) {
    match kind {
        // ── 标签菜单 ─────────────────────────────────────────────────
        "tab-close" => {
            if let Ok(tid) = rest.parse::<i32>() {
                close_tab(ui, st, tid);
            }
        }
        "tab-close-others" => {
            let Ok(tid) = rest.parse::<i32>() else { return };
            let others: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none() && s.id != tid)
                .map(|s| s.id)
                .collect();
            for other in others {
                close_tab(ui, st, other);
            }
        }
        "tab-close-right" => {
            let Ok(tid) = rest.parse::<i32>() else { return };
            let ids: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none())
                .map(|s| s.id)
                .collect();
            if let Some(pos) = ids.iter().position(|x| *x == tid) {
                for other in ids.into_iter().skip(pos + 1) {
                    close_tab(ui, st, other);
                }
            }
        }
        "tab-close-all" => {
            let ids: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none())
                .map(|s| s.id)
                .collect();
            for tid in ids {
                close_tab(ui, st, tid);
            }
        }
        "tab-detach" => {
            let Ok(tid) = rest.parse::<i32>() else { return };
            if let Some(pos) = st
                .sessions
                .iter()
                .position(|s| s.id == tid && !s.pane_secondary && s.detached_window.is_none())
            {
                if st.sessions[pos].graphics() {
                    notify(ui, &st.toast_gen, "图形会话（RDP/VNC）不支持分离窗口");
                    return;
                }
                activate_top_tab(ui, st, tid);
                detach_leaf_to_window(ui, st, None);
            }
        }
        "tab-copy-ip" => {
            let Ok(tid) = rest.parse::<i32>() else { return };
            let Some(sess) = st.sessions.iter().find(|s| s.id == tid) else {
                return;
            };
            let addr = sess.address();
            match copy_to_clipboard(&addr) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制 IP 地址：{addr}")),
                Err(e) => notify(ui, &st.toast_gen, format!("复制 IP 地址失败：{e}")),
            }
        }
        "tab-toggle-recording" => toggle_session_recording(ui, st),
        "tab-recording-status" => {
            let tab_id = rest.parse::<i32>().ok();
            let sess = tab_id.and_then(|tid| {
                st.sessions
                    .iter()
                    .find(|s| s.id == tid)
                    .map(|s| (s.name.clone(), s.service_sid.clone()))
            });
            let Some((name, sid)) = sess else {
                notify(ui, &st.toast_gen, "该标签已关闭，无法查询录像状态");
                return;
            };
            if !st.recording_enabled {
                notify(
                    ui,
                    &st.toast_gen,
                    format!("标签「{name}」：全局会话录像未开启，当前没有录像"),
                );
                return;
            }
            match sid.and_then(|sid| st.backend.service().get_session_recording(&sid).ok()) {
                Some(raw) => {
                    let label = serde_json::from_str::<serde_json::Value>(&raw)
                        .ok()
                        .map(|v| {
                            let active = v.get("active").and_then(|x| x.as_bool()).unwrap_or(false);
                            let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("");
                            let bytes = v.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                            if active {
                                format!("标签「{name}」正在录像：{path}（{bytes} 字节）")
                            } else {
                                format!("标签「{name}」已开启录像选项，尚无录像文件")
                            }
                        })
                        .unwrap_or(raw);
                    notify(ui, &st.toast_gen, label);
                }
                None => notify(
                    ui,
                    &st.toast_gen,
                    format!("标签「{name}」没有可查询的录像状态（会话未就绪或已断开）"),
                ),
            }
        }
        "tab-new" => {
            if let Ok(tid) = rest.parse::<i32>() {
                duplicate_session_by_id(ui, st, tid);
            } else {
                open_local_tab(ui, st);
            }
        }
        // ── 文件列表菜单 ─────────────────────────────────────────────
        "file-open" => {
            if let Ok(i) = rest.parse::<i32>() {
                defer_ui_action(st, move |ui| ui.invoke_file_activated(i));
            }
        }
        "file-enter" => {
            if let Ok(i) = rest.parse::<i32>() {
                defer_ui_action(st, move |ui| ui.invoke_file_selected(i));
            }
        }
        "file-refresh" => {
            load_active_dir(ui, st, None);
        }
        "file-new-folder" => defer_ui_action(st, |ui| ui.invoke_file_new_folder()),
        "file-new-file" => defer_ui_action(st, |ui| ui.invoke_file_new_file()),
        "file-upload" => defer_ui_action(st, |ui| ui.invoke_file_upload()),
        "file-download" | "file-rename" | "file-delete" | "file-props" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            st.sessions[idx].tree_selected = i;
            push_file_panel(ui, st);
            match kind {
                "file-download" => defer_ui_action(st, |ui| ui.invoke_file_download()),
                "file-rename" => defer_ui_action(st, |ui| ui.invoke_file_rename()),
                "file-props" => defer_ui_action(st, |ui| ui.invoke_file_props()),
                _ => defer_ui_action(st, |ui| ui.invoke_file_delete()),
            }
        }
        "file-upload-dir" => {
            defer_ui_action(st, |ui| ui.invoke_file_upload_dir());
        }
        "file-compress-upload" => {
            defer_ui_action(st, |ui| ui.invoke_file_compress_upload());
        }
        "file-compress-download" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            st.sessions[idx].tree_selected = i;
            push_file_panel(ui, st);
            defer_ui_action(st, |ui| ui.invoke_file_compress_download());
        }
        "file-copy-name" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            let Some(item) = st.sessions[idx].files.get(i as usize).cloned() else {
                return;
            };
            match copy_to_clipboard(&item.name) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制文件名：{}", item.name)),
                Err(e) => notify(ui, &st.toast_gen, format!("复制文件名失败：{e}")),
            }
        }
        "file-copy-item" => {
            if let Ok(i) = rest.parse::<i32>() {
                if let Some(idx) = st.active_index() {
                    st.sessions[idx].tree_selected = i;
                    push_file_panel(ui, st);
                }
            }
            copy_selected_file_item(ui, st);
        }
        "file-paste-here" => {
            paste_files_into_active(ui, st);
        }
        "file-copy-path" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            let Some(item) = st.sessions[idx].files.get(i as usize).cloned() else {
                return;
            };
            match copy_to_clipboard(&item.path) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制路径：{}", item.path)),
                Err(e) => notify(ui, &st.toast_gen, format!("复制路径失败：{e}")),
            }
        }
        "file-cd" | "file-send-path" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            let Some(item) = st.sessions[idx].files.get(i as usize).cloned() else {
                return;
            };
            if terminal::active_session_terminal(st).is_none() {
                notify(ui, &st.toast_gen, "当前焦点窗格没有可用的终端");
                return;
            }
            let line = if kind == "file-cd" {
                if item.is_dir {
                    format!("cd '{}'", item.path.replace('\'', "'\\''"))
                } else {
                    format!(
                        "cd '{}'",
                        parent_path(st.sessions[idx].protocol, &item.path).replace('\'', "'\\''")
                    )
                }
            } else {
                format!("'{}' ", item.path.replace('\'', "'\\''"))
            };
            terminal::send_line_to_active(ui, st, &line);
            if kind == "file-cd" {
                restore_focus_if_workspace(st);
            }
        }
        "file-open-system" | "file-open-folder" => {
            let Ok(i) = rest.parse::<i32>() else { return };
            let Some(idx) = st.active_index() else { return };
            let Some(item) = st.sessions[idx].files.get(i as usize).cloned() else {
                return;
            };
            if let Err(e) = open_in_system(&item.path, kind == "file-open-folder") {
                notify(ui, &st.toast_gen, format!("打开失败：{e}"));
            }
        }
        _ => {
            let _ = id;
        }
    }
}

/// 用系统文件管理器/默认程序打开本地路径。
fn open_in_system(path: &str, reveal_in_folder: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer.exe");
        if reveal_in_folder {
            cmd.arg(format!("/select,{path}"));
        } else {
            cmd.arg(path);
        }
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if reveal_in_folder {
            cmd.arg("-R");
        }
        cmd.arg(path);
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if reveal_in_folder {
            std::path::Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string())
        } else {
            path.to_string()
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err("当前平台不支持".into())
}

#[derive(Clone, Debug)]
pub(crate) struct FileClipboardItem {
    pub(crate) proto: Protocol,
    pub(crate) sid: Option<String>,
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) is_dir: bool,
}

/// 复制文件面板当前选中文件/目录（Ctrl+C / 右键菜单共用）：
/// - 本地会话：同步写入系统文件剪贴板（CF_HDROP），可直接粘贴到资源管理器或任意远端会话；
/// - 远端会话（SFTP/FTP/SMB）：记录到应用内文件剪贴板，可在本地会话目录按 Ctrl+V 粘贴下载。
pub(crate) fn copy_selected_file_item(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
        notify(ui, &st.toast_gen, "请先选择要复制的文件或目录");
        return;
    };
    let proto = st.sessions[idx].protocol;
    let sid = st.sessions[idx].service_sid.clone();
    if item.path.is_empty() || item.path == "@drives" {
        notify(ui, &st.toast_gen, "当前选中项不可复制");
        return;
    }
    st.file_clip = Some(FileClipboardItem {
        proto,
        sid,
        path: item.path.clone(),
        name: item.name.clone(),
        is_dir: item.is_dir,
    });
    if proto == Protocol::Local {
        match jsh_clipboard::write_files(std::slice::from_ref(&item.path)) {
            Ok(_) => notify(
                ui,
                &st.toast_gen,
                format!("已复制「{}」（可按 Ctrl+V 粘贴到资源管理器或其它会话）", item.name),
            ),
            Err(_) => notify(
                ui,
                &st.toast_gen,
                format!("已复制「{}」（应用内剪贴板，可按 Ctrl+V 粘贴）", item.name),
            ),
        }
    } else {
        notify(
            ui,
            &st.toast_gen,
            format!("已复制远端项目「{}」（可切换到本地目录按 Ctrl+V 粘贴下载）", item.name),
        );
    }
}

/// 粘贴文件到当前文件面板目标目录（Ctrl+V / 右键菜单共用）：
/// 1. 优先读取系统文件剪贴板（资源管理器或本地会话 Ctrl+C 复制的本地文件/目录），
///    粘贴到本地目录执行本地复制（同目录自动生成副本名），粘贴到 SFTP/FTP/SMB 自动上传；
/// 2. 否则使用应用内文件剪贴板（远端 SFTP/FTP/SMB 项目粘贴到本地目录直接下载）。
pub(crate) fn paste_files_into_active(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let (tab_id, proto, sid, dir, ready) = {
        let s = &st.sessions[idx];
        (
            s.id,
            s.protocol,
            s.service_sid.clone(),
            file_operation_target_dir(s),
            s.phase == Phase::Ready,
        )
    };
    if !matches!(
        proto,
        Protocol::Local | Protocol::Ssh | Protocol::Ftp | Protocol::Smb
    ) {
        notify(ui, &st.toast_gen, "当前会话不支持粘贴文件");
        return;
    }
    if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
        notify(ui, &st.toast_gen, "请先进入目标目录再粘贴");
        return;
    }
    if proto != Protocol::Local && (!ready || sid.is_none()) {
        notify(ui, &st.toast_gen, "会话尚未就绪，无法粘贴上传");
        return;
    }

    // 1) 优先读取系统文件剪贴板（CF_HDROP / file-url / uri-list）
    let mut local_sources: Vec<std::path::PathBuf> = jsh_clipboard::read_files()
        .unwrap_or_default()
        .into_iter()
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
        .collect();

    // 若系统剪贴板无文件且应用内剪贴板记录的是本地路径，则回退使用应用内记录。
    if local_sources.is_empty() {
        if let Some(clip) = st.file_clip.as_ref().filter(|c| c.proto == Protocol::Local) {
            let p = std::path::PathBuf::from(&clip.path);
            if p.exists() {
                local_sources.push(p);
            }
        }
    }

    if !local_sources.is_empty() {
        let mut ok_files = 0usize;
        let mut ok_dirs = 0usize;
        for path in local_sources {
            if path.is_dir() {
                match proto {
                    Protocol::Ssh => {
                        spawn_file_job_ui(
                            st,
                            FileJob::UploadCompressed {
                                proto,
                                sid: sid.clone(),
                                local_path: path.to_string_lossy().to_string(),
                                remote_dir: dir.clone(),
                            },
                            Some(tab_id),
                            true,
                        );
                        ok_dirs += 1;
                    }
                    Protocol::Local | Protocol::Ftp | Protocol::Smb => {
                        spawn_file_job_ui(
                            st,
                            FileJob::UploadDir {
                                proto,
                                sid: sid.clone(),
                                local_path: path.to_string_lossy().to_string(),
                                remote_dir: dir.clone(),
                            },
                            Some(tab_id),
                            true,
                        );
                        ok_dirs += 1;
                    }
                    _ => {}
                }
            } else {
                spawn_file_job_ui(
                    st,
                    FileJob::Upload {
                        proto,
                        sid: sid.clone(),
                        remote_dir: dir.clone(),
                        local_path: path.to_string_lossy().to_string(),
                    },
                    Some(tab_id),
                    true,
                );
                ok_files += 1;
            }
        }
        let verb = if proto == Protocol::Local {
            "复制"
        } else {
            "上传"
        };
        notify(
            ui,
            &st.toast_gen,
            format!("已开始粘贴{verb}：{ok_files} 个文件、{ok_dirs} 个目录 → {dir}"),
        );
        return;
    }

    // 2) 应用内远端文件剪贴板 → 粘贴到本地目录（直接下载）
    if let Some(clip) = st.file_clip.clone() {
        if proto == Protocol::Local && clip.proto != Protocol::Local {
            if clip.is_dir {
                match clip.proto {
                    Protocol::Ftp | Protocol::Smb => {
                        spawn_file_job_ui(
                            st,
                            FileJob::DownloadDir {
                                proto: clip.proto,
                                sid: clip.sid,
                                remote_path: clip.path,
                                local_dir: dir.clone(),
                            },
                            Some(tab_id),
                            true,
                        );
                        notify(ui, &st.toast_gen, format!("已开始粘贴下载目录「{}」→ {dir}", clip.name));
                    }
                    Protocol::Ssh => {
                        spawn_file_job_ui(
                            st,
                            FileJob::DownloadCompressed {
                                proto: clip.proto,
                                sid: clip.sid,
                                remote_path: clip.path,
                                local_dir: dir.clone(),
                            },
                            Some(tab_id),
                            true,
                        );
                        notify(ui, &st.toast_gen, format!("已开始粘贴压缩下载目录「{}」→ {dir}", clip.name));
                    }
                    _ => {}
                }
            } else {
                let local_dest = std::path::Path::new(&dir)
                    .join(&clip.name)
                    .to_string_lossy()
                    .to_string();
                spawn_file_job_ui(
                    st,
                    FileJob::Download {
                        proto: clip.proto,
                        sid: clip.sid,
                        remote_path: clip.path,
                        local_path: local_dest,
                        resume: Some(false),
                    },
                    Some(tab_id),
                    true,
                );
                notify(ui, &st.toast_gen, format!("已开始粘贴下载「{}」→ {dir}", clip.name));
            }
            return;
        }
        if proto != Protocol::Local && clip.proto != Protocol::Local {
            notify(ui, &st.toast_gen, "远端之间暂不支持直连粘贴，请先粘贴到本地目录再上传");
            return;
        }
    }

    notify(ui, &st.toast_gen, "剪贴板中没有可粘贴的文件");
}

/// 复制终端选区（Ctrl+C / Ctrl+Shift+C / 右键菜单共用）。
pub(crate) fn copy_terminal_selection(ui: &AppWindow, st: &mut Inner) {
    if let Some(term) = terminal::active_session_terminal(st) {
        let text = term.borrow().selected_text().unwrap_or_default();
        if !text.is_empty() {
            match copy_to_clipboard(&text) {
                Ok(()) => {
                    term.borrow_mut().clear_selection();
                    notify(ui, &st.toast_gen, "已复制选中内容");
                }
                Err(e) => notify(ui, &st.toast_gen, format!("复制失败：{e}")),
            }
        }
        terminal::request_focus(st);
        terminal::tick(ui, st);
    }
}

/// 取消终端选区并恢复终端焦点（选区浮条「取消」按钮）。
pub(crate) fn clear_terminal_selection(ui: &AppWindow, st: &mut Inner) {
    if let Some(term) = terminal::active_session_terminal(st) {
        term.borrow_mut().clear_selection();
    }
    terminal::request_focus(st);
    st.terminal_mgr.dirty = true;
    terminal::tick(ui, st);
}

/// 粘贴系统剪贴板到终端（Ctrl+V / Ctrl+Shift+V / 右键菜单共用，统一尊重多行粘贴确认设置）。
pub(crate) fn paste_into_terminal(ui: &AppWindow, st: &mut Inner) {
    if terminal::active_session_terminal(st).is_some() {
        let text = terminal::clipboard_read_text(st);
        if text.is_empty() {
            notify(ui, &st.toast_gen, "剪贴板为空");
        } else if st.settings_saved.confirm_multiline_paste
            && jsh_terminal_view::needs_multiline_paste_confirm(&text)
        {
            let lines = jsh_terminal_view::paste_line_count(&text);
            let mut preview: String = text.chars().take(400).collect();
            if text.chars().count() > 400 {
                preview.push('…');
            }
            terminal::clear_focus(st);
            st.confirm_action = Some(ConfirmAction::PasteMultiline { text });
            st.confirm_open = true;
            ui.set_confirm_title("确认粘贴多行内容".into());
            ui.set_confirm_message(format!("将粘贴 {lines} 行文本到终端：\n\n{preview}").into());
            ui.set_confirm_label("确认粘贴".into());
            ui.set_confirm_third_label("".into());
            ui.set_confirm_third_primary(false);
            ui.set_confirm_danger(false);
            ui.set_confirm_check_label(
                "以后不再提示（静默粘贴多行内容，可在 设置 → 终端 中重新开启）".into(),
            );
            ui.set_confirm_checked(false);
            ui.set_confirm_open(true);
        } else {
            terminal::paste_text_into_active(ui, st, &text);
        }
    }
}

fn handle_ctx_pick(ui: &AppWindow, st: &mut Inner, id: &str) {
    let (kind, rest) = id.split_once(':').unwrap_or((id, ""));
    // 文件列表右键动作：优先处理（部分通过延后重放既有回调实现）。
    if kind.starts_with("file-") || kind.starts_with("tab-") {
        handle_tab_file_ctx(ui, st, kind, rest, id);
        return;
    }
    match kind {
        "conn-connect" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_profile_session(ui, st, cid);
            }
        }
        "conn-edit" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_editor_edit(ui, st, cid);
            }
        }
        "conn-dup" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st.backend.service().duplicate_profile(&c.service_id, None) {
                Ok(p) => {
                    reload_home(ui, st);
                    notify(ui, &st.toast_gen, format!("已复制连接：{}", p.name));
                }
                Err(e) => notify(ui, &st.toast_gen, format!("复制连接失败：{e}")),
            }
        }
        "conn-fav" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st.backend.service().toggle_fav(&c.service_id) {
                Ok(fav) => {
                    reload_home(ui, st);
                    notify(
                        ui,
                        &st.toast_gen,
                        if fav {
                            format!("已收藏「{}」", c.name)
                        } else {
                            format!("已取消收藏「{}」", c.name)
                        },
                    );
                }
                Err(e) => notify(ui, &st.toast_gen, format!("切换收藏失败：{e}")),
            }
        }
        "conn-move" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_group_pick_ctx(ui, st, cid, false);
            }
        }
        "conn-copy-group" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_group_pick_ctx(ui, st, cid, true);
            }
        }
        "conn-delete" => {
            if let Ok(cid) = rest.parse::<i32>() {
                open_delete_connection_confirm(ui, st, cid);
            }
        }
        "gp-move" => {
            let Some((cid, group)) = rest.split_once('\u{1f}') else {
                return;
            };
            let Ok(cid) = cid.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st
                .backend
                .service()
                .set_profile_group(&c.service_id, Some(group))
            {
                Ok(_) => {
                    if !st.model.groups.iter().any(|g| g == group) {
                        st.model.groups.push(group.to_string());
                    }
                    let _ = persist_prefs_now(st);
                    reload_home(ui, st);
                    notify(
                        ui,
                        &st.toast_gen,
                        format!("已将「{}」移入分组：{group}", c.name),
                    );
                }
                Err(e) => notify(ui, &st.toast_gen, format!("设置分组失败：{e}")),
            }
        }
        "gp-move-ungroup" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st.backend.service().set_profile_group(&c.service_id, None) {
                Ok(_) => {
                    reload_home(ui, st);
                    notify(ui, &st.toast_gen, format!("已清除「{}」的分组", c.name));
                }
                Err(e) => notify(ui, &st.toast_gen, format!("清除分组失败：{e}")),
            }
        }
        "gp-copy" => {
            let Some((cid, group)) = rest.split_once('\u{1f}') else {
                return;
            };
            let Ok(cid) = cid.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st
                .backend
                .service()
                .duplicate_profile(&c.service_id, Some(group))
            {
                Ok(p) => {
                    reload_home(ui, st);
                    notify(ui, &st.toast_gen, format!("已复制连接：{}", p.name));
                }
                Err(e) => notify(ui, &st.toast_gen, format!("复制连接失败：{e}")),
            }
        }
        "gp-copy-ungroup" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            match st
                .backend
                .service()
                .duplicate_profile(&c.service_id, Some(""))
            {
                Ok(p) => {
                    reload_home(ui, st);
                    notify(ui, &st.toast_gen, format!("已复制连接：{}", p.name));
                }
                Err(e) => notify(ui, &st.toast_gen, format!("复制连接失败：{e}")),
            }
        }
        "gp-move-custom" | "gp-copy-custom" => {
            let Ok(cid) = rest.parse::<i32>() else { return };
            let Some(c) = st.model.find(cid).cloned() else {
                return;
            };
            let (mode, title) = if kind == "gp-move-custom" {
                (
                    PromptMode::MoveToGroup {
                        service_id: c.service_id.clone(),
                        profile_name: c.name.clone(),
                    },
                    "移动到分组",
                )
            } else {
                (
                    PromptMode::CopyToGroup {
                        service_id: c.service_id.clone(),
                    },
                    "复制到分组",
                )
            };
            show_prompt(
                ui,
                st,
                mode,
                title,
                "输入分组名（1-40 字符）或已有分组序号。",
                "输入分组名或序号",
                if kind == "gp-move-custom" {
                    "移动"
                } else {
                    "复制"
                },
                "",
            );
        }
        "grp-new" => {
            open_editor_new(ui, st);
            ui.set_ed_group(rest.to_string().into());
        }
        "grp-rename" => {
            let name = rest.to_string();
            show_prompt(
                ui,
                st,
                PromptMode::RenameGroup(name.clone()),
                "重命名分组",
                "该分组下的连接会同步移动到新分组。",
                "输入新的分组名称",
                "重命名",
                &name,
            );
        }
        "grp-delete" => {
            let name = rest.to_string();
            terminal::clear_focus(st);
            st.confirm_action = Some(ConfirmAction::DeleteGroup(name.clone()));
            st.confirm_open = true;
            ui.set_confirm_title("删除分组".into());
            ui.set_confirm_message(
                format!("删除分组「{name}」？该分组下的连接会保留，但会被清除分组标记。").into(),
            );
            ui.set_confirm_label("删除分组".into());
            ui.set_confirm_third_label("".into());
            ui.set_confirm_third_primary(false);
            ui.set_confirm_check_label("".into());
            ui.set_confirm_checked(false);
            ui.set_confirm_open(true);
        }
        "home-new" => open_editor_new(ui, st),
        "home-import" => {
            if let Some(path) = native_pick_file(
                ui,
                st,
                "导入连接（JSON / ~/.ssh/config）",
                &[FileFilter::new("连接配置 (JSON / SSH config)", &["*.json", "config", "*.*"])],
            ) {
                import_profiles_json_file(ui, st, &path);
            }
        }
        "home-refresh" => {
            reload_home(ui, st);
            st.workspaces = st.backend.service().list_workspaces();
            push_home(ui, st);
        }
        "term-copy" => copy_terminal_selection(ui, st),
        "term-toggle-copy-on-select" => {
            st.terminal_mgr.copy_on_select = !st.terminal_mgr.copy_on_select;
            notify(
                ui,
                &st.toast_gen,
                if st.terminal_mgr.copy_on_select {
                    "已开启：终端鼠标选中后自动复制到剪贴板"
                } else {
                    "已关闭：终端选中自动复制（按 Ctrl+C 复制）"
                },
            );
        }
        "term-export-log" => {
            let Some(term) = terminal::active_session_terminal(st) else {
                notify(ui, &st.toast_gen, "当前会话没有可导出的终端内容");
                return;
            };
            let text = term.borrow_mut().export_full_text();
            if text.is_empty() {
                notify(ui, &st.toast_gen, "终端输出为空");
                return;
            }
            let base = st
                .active_index()
                .map(|i| st.sessions[i].name.clone())
                .unwrap_or_else(|| "terminal".into());
            let safe_base: String = base
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let default_name = format!("{safe_base}.log");
            let filters = [
                crate::file_dialog::FileFilter::new("日志文件", &["*.log", "*.txt"]),
                crate::file_dialog::FileFilter::new("全部文件", &["*.*"]),
            ];
            match crate::file_dialog::save_file("导出终端输出", &default_name, &filters) {
                Ok(Some(path)) => match std::fs::write(&path, text.as_bytes()) {
                    Ok(()) => notify(
                        ui,
                        &st.toast_gen,
                        format!("已导出终端输出到：{}", path.display()),
                    ),
                    Err(e) => notify(ui, &st.toast_gen, format!("写入日志文件失败：{e}")),
                },
                Ok(None) => {}
                Err(e) => notify(ui, &st.toast_gen, format!("打开保存对话框失败：{e}")),
            }
        }
        "term-paste" => paste_into_terminal(ui, st),
        "term-select-all" => {
            if let Some(term) = terminal::active_session_terminal(st) {
                term.borrow_mut().select_all();
                terminal::request_focus(st);
                terminal::tick(ui, st);
            }
        }
        "term-clear" => {
            if let Some(term) = terminal::active_session_terminal(st) {
                term.borrow_mut().clear();
                terminal::request_focus(st);
                terminal::tick(ui, st);
            }
        }
        "term-search" => {
            terminal::open_search(ui, st);
            terminal::tick(ui, st);
        }
        "term-reset-zoom" => {
            terminal::reset_active_zoom(ui, st);
        }
        "term-server-modify" => {
            open_server_mod(ui, st);
        }
        _ => {}
    }
}

fn server_mod_action_label(action: &str) -> &'static str {
    match action {
        "disable_lastlog" => "注释 pam_lastlog",
        "audit_exclude_self" => "auditd 排除当前账号",
        "restore" => "回滚审计面修改",
        _ => "服务端修改",
    }
}

/// 打开服务端修改对话框：仅 SSH 已就绪会话可用。
fn open_server_mod(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先打开 SSH 会话");
        return;
    };
    let s = &st.sessions[idx];
    if s.protocol != Protocol::Ssh {
        notify(ui, &st.toast_gen, "服务端修改仅支持 SSH 会话");
        return;
    }
    if s.phase != Phase::Ready {
        notify(ui, &st.toast_gen, "SSH 会话尚未就绪，无法查询服务端审计面");
        return;
    }
    let Some(sid) = s.service_sid.clone() else {
        notify(ui, &st.toast_gen, "SSH 会话缺少服务端 id");
        return;
    };
    st.server_mod_open = true;
    st.server_mod_sid = Some(sid);
    st.server_mod_loaded = false;
    st.server_mod_busy = false;
    st.server_mod_confirming = None;
    ui.set_sm_open(true);
    ui.set_sm_result("".into());
    ui.set_sm_confirming("".into());
    request_server_audit(ui, st);
}

/// 查询审计面状态（新 token 丢弃过期结果）。
fn request_server_audit(ui: &AppWindow, st: &mut Inner) {
    let Some(sid) = st.server_mod_sid.clone() else {
        return;
    };
    let token = st.backend.next_token();
    st.server_mod_token = token;
    ui.set_sm_loading(true);
    ui.set_sm_error("".into());
    st.backend.spawn_server_audit_status(token, sid);
}

fn close_server_mod(ui: &AppWindow, st: &mut Inner) {
    st.server_mod_open = false;
    st.server_mod_sid = None;
    st.server_mod_token = 0;
    st.server_mod_busy = false;
    st.server_mod_confirming = None;
    st.server_mod_loaded = false;
    ui.set_sm_open(false);
    ui.set_sm_confirming("".into());
}

/// 两段式确认：第一次点击进入确认（3 秒后自动失效），再次点击执行。
fn server_mod_action(ui: &AppWindow, st: &mut Inner, action: &str) {
    if st.server_mod_busy {
        return;
    }
    match &st.server_mod_confirming {
        Some((pending, at)) if pending == action && at.elapsed() < Duration::from_secs(3) => {
            st.server_mod_confirming = None;
            ui.set_sm_confirming("".into());
            let Some(sid) = st.server_mod_sid.clone() else {
                return;
            };
            st.server_mod_busy = true;
            ui.set_sm_busy(true);
            ui.set_sm_result("".into());
            let token = st.backend.next_token();
            st.server_mod_token = token;
            st.backend
                .spawn_server_modify(token, sid, action.to_string());
        }
        _ => {
            st.server_mod_confirming = Some((action.to_string(), Instant::now()));
            ui.set_sm_confirming(action.into());
        }
    }
}

fn push_server_audit_ui(
    ui: &AppWindow,
    st: &Inner,
    dto: &jsh_app_service::server_mod::SshAuditStatusDto,
) {
    let _ = st;
    ui.set_sm_uid(dto.uid.map(|v| v.to_string()).unwrap_or_default().into());
    ui.set_sm_username(dto.username.clone().into());
    ui.set_sm_sudo(dto.sudo);
    ui.set_sm_pam_present(dto.pam_sshd_present);
    ui.set_sm_lastlog_active(dto.lastlog_active);
    ui.set_sm_auditctl(dto.auditctl);
    ui.set_sm_audit_exclude_self(dto.audit_exclude_self);
}

fn push_vault(ui: &AppWindow, st: &Inner) {
    ui.set_vault_mode(st.vault.mode.clone().into());
    ui.set_vault_initialized(st.vault.initialized);
    ui.set_vault_unlocked(st.vault.unlocked);
    ui.set_vault_busy(st.vault_busy);
}

/// 设置侧栏搜索匹配（与旧版 SettingsDialog NAV 的 name+keywords 过滤一致）。
/// 返回 (可见页面位掩码 0..10, 可见分组位掩码 0..4)。
fn settings_nav_mask(query: &str) -> (i32, i32) {
    const GROUPS: &[(&str, &[(i32, &str, &str)])] = &[
        (
            "外观与交互",
            &[
                (
                    0,
                    "外观与主题",
                    "主题 强调色 背景 界面缩放 界面字号 密度 配色",
                ),
                (1, "快捷键", "键盘 组合键 hotkey 快捷方式 关闭 托盘"),
            ],
        ),
        (
            "终端与图形",
            &[
                (2, "终端设置", "字体 字号 行高 光标 回滚 配色 xterm 粘贴"),
                (
                    3,
                    "图形远程",
                    "分辨率 帧率 rdp vnc 画质 webgl 显示 跟随窗口 fps",
                ),
            ],
        ),
        (
            "AI 与 MCP",
            &[
                (4, "AI 助手", "供应商 模型 端点 key 提示词 访问控制"),
                (
                    5,
                    "MCP 服务",
                    "mcp 工具 客户端 服务端 授权 ip 别名 连接 claude cursor cline vscode 审计",
                ),
            ],
        ),
        (
            "安全与数据",
            &[
                (6, "凭证保险库", "主口令 密码 加密 keyring 凭证"),
                (
                    7,
                    "主机密钥",
                    "known_hosts 导入 主机密钥 指纹 fingerprint ssh 信任",
                ),
                (8, "审计日志", "日志 commands.log transfers.log 记录 留档"),
                (9, "会话清理", "清理 痕迹 wtmp lastlog 登录记录 服务端"),
            ],
        ),
    ];
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return (0x7ff, 0x1f);
    }
    let mut pages = 0i32;
    let mut groups = 0i32;
    for (gi, (gname, children)) in GROUPS.iter().enumerate() {
        let group_match = gname.to_lowercase().contains(&q);
        let mut matched: Vec<i32> = Vec::new();
        for (page, name, keywords) in children.iter() {
            let hay = format!("{name} {keywords}").to_lowercase();
            if hay.contains(&q) {
                matched.push(*page);
            }
        }
        // 子项命中按子项过滤；仅大区名命中且无子项命中时显示整个大区（原版点击大区标题）。
        let visible = if !matched.is_empty() {
            matched
        } else if group_match {
            children.iter().map(|(page, _, _)| *page).collect()
        } else {
            Vec::new()
        };
        for page in &visible {
            pages |= 1 << *page;
        }
        if !visible.is_empty() || group_match {
            groups |= 1 << gi;
        }
    }
    // 关于与更新：无子项，仅分组标题命中时显示。
    if "关于与更新".contains(&q) {
        groups |= 1 << 4;
        pages |= 1 << 10;
    }
    (pages, groups)
}

/// 将搜索匹配结果写入 Slint 可见性属性；无结果时显示空状态提示。
fn apply_settings_search(ui: &AppWindow, query: &str) {
    let (pages, groups) = settings_nav_mask(query);
    ui.set_settings_search_empty(pages == 0);
    ui.set_settings_show_page_0(pages & 1 != 0);
    ui.set_settings_show_page_1(pages & (1 << 1) != 0);
    ui.set_settings_show_page_2(pages & (1 << 2) != 0);
    ui.set_settings_show_page_3(pages & (1 << 3) != 0);
    ui.set_settings_show_page_4(pages & (1 << 4) != 0);
    ui.set_settings_show_page_5(pages & (1 << 5) != 0);
    ui.set_settings_show_page_6(pages & (1 << 6) != 0);
    ui.set_settings_show_page_7(pages & (1 << 7) != 0);
    ui.set_settings_show_page_8(pages & (1 << 8) != 0);
    ui.set_settings_show_page_9(pages & (1 << 9) != 0);
    ui.set_settings_show_page_10(pages & (1 << 10) != 0);
    ui.set_settings_show_group_0(groups & 1 != 0);
    ui.set_settings_show_group_1(groups & (1 << 1) != 0);
    ui.set_settings_show_group_2(groups & (1 << 2) != 0);
    ui.set_settings_show_group_3(groups & (1 << 3) != 0);
    ui.set_settings_show_group_4(groups & (1 << 4) != 0);
}

pub(crate) fn open_settings(ui: &AppWindow, st: &mut Inner, page: i32) {
    close_ctx_menu(ui, st);
    st.settings_draft = st.settings_saved.clone();
    st.ai_draft = st.ai_saved.clone();
    st.extra_draft = st.extra_saved.clone();
    st.ai_test_busy = false;
    st.ai_test_status.clear();
    reset_extra_ui_transient(st);
    st.bg_filter = 0;
    // 每次打开设置重置侧栏搜索。
    ui.set_settings_search_text("".into());
    apply_settings_search(ui, "");
    st.settings_page = page;
    st.settings_open = true;
    st.scrollback_text = st.settings_draft.term_scrollback.to_string();
    st.vault = backend::vault_snapshot(st.backend.service());
    st.right_panel_input_focused = false;
    terminal::clear_focus(st);
    refresh_mcp_runtime_on_open(st);
    apply_theme(ui, &st.settings_draft);
    push_settings(ui, st);
    push_vault(ui, st);
    ui.set_vault_pass("".into());
    push_workspace(ui, st);
    ui.set_settings_open(true);
}

fn close_settings(ui: &AppWindow, st: &mut Inner, save: bool) {
    if save {
        st.settings_saved = st.settings_draft.clone();
        st.ai_saved = st.ai_draft.clone();
        st.extra_saved = st.extra_draft.clone();
    } else {
        st.settings_draft = st.settings_saved.clone();
        st.ai_draft = st.ai_saved.clone();
        st.extra_draft = st.extra_saved.clone();
    }
    st.ai_test_busy = false;
    reset_extra_ui_transient(st);
    st.settings_open = false;
    apply_theme(ui, &st.settings_saved);
    let saved = st.settings_saved.clone();
    terminal::apply_settings(st, &saved);
    if st.page == 1
        && !st.editor_open
        && !st.prompt_open
        && !st.confirm_open
        && !st.file_editor_open
    {
        terminal::request_focus(st);
    }
    push_settings(ui, st);
    ui.set_settings_open(false);
    push_workspace(ui, st);
    push_home(ui, st);
}

fn preview_settings(ui: &AppWindow, st: &mut Inner) {
    apply_theme(ui, &st.settings_draft);
    let draft = st.settings_draft.clone();
    terminal::apply_settings(st, &draft);
    push_settings(ui, st);
}

// ── preferences persistence ───────────────────────────────────────────────

fn sync_prefs_fields(st: &mut Inner) {
    st.prefs.groups = st.model.groups.clone();
    st.prefs.connections.group_sel =
        GroupSelection::parse(&st.model.group_sel.key()).unwrap_or(GroupSelection::All);
    st.prefs.connections.density = if st.model.list_compact {
        ListDensity::Compact
    } else {
        ListDensity::Comfortable
    };
}

fn persist_prefs_now(st: &mut Inner) -> Option<String> {
    sync_prefs_fields(st);
    match st.backend.save_prefs(&st.prefs) {
        Ok(()) => {
            st.prefs_dirty_since = None;
            st.prefs_save_failed = false;
            st.prefs_save_error.clear();
            None
        }
        Err(e) => {
            // Keep the pending state so a later change / explicit retry / shutdown
            // can save once the cause is fixed; surface the error in settings.
            st.prefs_dirty_since = Some(Instant::now());
            st.prefs_save_failed = true;
            st.prefs_save_error = e.clone();
            Some(e)
        }
    }
}

fn mark_prefs_dirty(st: &mut Inner) {
    if st.prefs_dirty_since.is_none() {
        st.prefs_dirty_since = Some(Instant::now());
    }
    // A new user change is a fresh retry opportunity after a failed save.
    st.prefs_save_failed = false;
}

fn flush_due_prefs(st: &mut Inner) -> Option<String> {
    if st.prefs_save_failed {
        return None;
    }
    if let Some(since) = st.prefs_dirty_since {
        if since.elapsed() >= PREFS_DEBOUNCE {
            return persist_prefs_now(st);
        }
    }
    None
}

fn retry_save_prefs_now(ui: &AppWindow, st: &mut Inner) {
    st.prefs_save_failed = false;
    if let Some(e) = persist_prefs_now(st) {
        push_extra_ui(ui, st);
        notify(ui, &st.toast_gen, format!("重新保存偏好失败：{e}"));
    } else {
        push_extra_ui(ui, st);
        if st.settings_open {
            push_settings(ui, st);
        }
        notify(ui, &st.toast_gen, "原生偏好已重新保存");
    }
}

/// Explicit user-confirmed recovery after backing up the protected file.
fn backup_and_reset_prefs(ui: &AppWindow, st: &mut Inner) {
    match st.backend.backup_and_reset_prefs_explicitly() {
        Ok((backup, defaults)) => {
            st.prefs = defaults;
            st.prefs_dirty_since = None;
            st.prefs_save_failed = false;
            st.prefs_save_error.clear();
            apply_prefs_to_ui(ui, st);
            reload_home(ui, st);
            push_settings(ui, st);
            push_extra_ui(ui, st);
            let msg = match backup {
                Some(path) => format!(
                    "已备份原偏好文件到 {}，并显式重置为默认偏好",
                    path.display()
                ),
                None => "偏好文件不存在，已显式重置为默认偏好".to_string(),
            };
            notify(ui, &st.toast_gen, msg);
        }
        Err(e) => {
            push_extra_ui(ui, st);
            notify(ui, &st.toast_gen, format!("备份并重置偏好失败：{e}"));
        }
    }
}

/// Flush any debounced preference write immediately (tests / shutdown).
pub fn flush_prefs_now(inner: &Rc<RefCell<Inner>>) -> Option<String> {
    let mut st = inner.borrow_mut();
    if st.prefs_dirty_since.is_some() {
        persist_prefs_now(&mut st)
    } else {
        None
    }
}

/// Selftest helper: inject/remove a pane template in the live preference model.
pub fn set_pane_template_for_test(
    inner: &Rc<RefCell<Inner>>,
    key: String,
    template: Option<PaneTemplate>,
) {
    let mut st = inner.borrow_mut();
    match template {
        Some(tpl) => {
            st.prefs.pane_layout.by_profile.insert(key, tpl);
        }
        None => {
            st.prefs.pane_layout.by_profile.remove(&key);
        }
    }
}

/// Selftest helper: reload native preferences from disk (simulates app restart).
pub fn reload_prefs_from_disk_for_test(inner: &Rc<RefCell<Inner>>) {
    let mut st = inner.borrow_mut();
    st.prefs = st.backend.load_prefs();
}

/// 查询当前持久化的设置窗口尺寸（selftest 断言）。
pub(crate) fn settings_dialog_size_for_test(inner: &Rc<RefCell<Inner>>) -> (f32, f32) {
    let st = inner.borrow();
    (st.dialog_w, st.dialog_h)
}

/// 构造样例传输记录并返回分组投影（selftest 断言分组/排序/标签）。
pub(crate) fn transfer_groups_for_test() -> Vec<(i32, String, bool, String, bool)> {
    let mk = |id: u64, proto: &str, state: &str, resumable: bool, updated_at: u64| TransferRecord {
        id,
        session_id: 1,
        protocol: proto.to_string(),
        direction: "download".to_string(),
        name: format!("task-{id}"),
        local: "C:\\tmp\\f".to_string(),
        remote: "/tmp/f".to_string(),
        state: state.to_string(),
        done: 10,
        total: 100,
        offset: 0,
        resumable,
        error: if state == "failed" {
            Some("network down".to_string())
        } else {
            None
        },
        speed: if state == "running" { 1024 } else { 0 },
        eta: if state == "running" { Some(12) } else { None },
        started_at: 1,
        updated_at,
    };
    let records = vec![
        mk(1, "sftp", "completed", true, 10),
        mk(2, "smb", "running", false, 20),
        mk(3, "smb", "paused", false, 30),
        mk(4, "sftp", "failed", true, 40),
    ];
    let (rows, _, _) = build_transfer_rows(&records);
    rows.into_iter()
        .map(|r| {
            (
                r.group,
                r.group_label.to_string(),
                r.show_group,
                r.subtitle.to_string(),
                r.resumable,
            )
        })
        .collect()
}

/// 测试用：强制设置手动调用所选服务器（跳过连接状态校验，仅用于参数校验路径测试）。
pub(crate) fn set_mcp_call_server_for_test(inner: &Rc<RefCell<Inner>>, server: &str) {
    inner.borrow_mut().extra_ui.mcp_call_server = server.to_string();
}

/// 清空 Toast 队列与活动中心（selftest 隔离用）。
pub(crate) fn clear_toast_center_for_test(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    let bus = inner.borrow().toast_gen.clone();
    {
        let mut c = bus.center.borrow_mut();
        c.items.clear();
        c.activities.clear();
    }
    bus.sync_ui(ui);
    let mut st = inner.borrow_mut();
    st.activity_open = false;
    st.toast_action_kind = 0;
    ui.set_activity_open(false);
}

/// 查询当前 Toast 条数（selftest 断言）。
pub(crate) fn toast_count_for_test(inner: &Rc<RefCell<Inner>>) -> usize {
    inner.borrow().toast_gen.toast_count()
}

/// 查询活动中心条数（selftest 断言）。
pub(crate) fn activity_count_for_test(inner: &Rc<RefCell<Inner>>) -> usize {
    inner.borrow().toast_gen.activity_count()
}

/// 推送一条 Toast（selftest 断言堆叠/过期/动作）。
pub(crate) fn push_toast_for_test(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    kind: i32,
    text: &str,
    action_label: &str,
    action_kind: i32,
    ttl_ms: u64,
) {
    let bus = inner.borrow().toast_gen.clone();
    bus.push(
        ui,
        text.to_string(),
        kind,
        action_label.to_string(),
        action_kind,
        ttl_ms,
    );
}

/// 写入一条带会话号的活动记录（selftest / 后续信息类事件用）。
pub(crate) fn push_activity_for_test(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    kind: i32,
    text: &str,
    sid: Option<&str>,
) {
    let bus = inner.borrow().toast_gen.clone();
    bus.push_activity(ui, kind, text.to_string(), sid.map(|s| s.to_string()));
}

// ── toast helper ──────────────────────────────────────────────────────────

fn notify(ui: &AppWindow, toast_gen: &Rc<ToastBus>, text: impl Into<SharedString>) {
    toast_gen.push(ui, text.into().to_string(), 0, String::new(), 0, 3000);
}

/// 带样式/动作/自定义时长的 Toast（kind: 0 信息 / 1 错误；action_kind 由 toast-action 回调消费）。
fn notify_styled(
    ui: &AppWindow,
    toast_gen: &Rc<ToastBus>,
    text: impl Into<SharedString>,
    kind: i32,
    action_label: &str,
    action_kind: i32,
    ttl_ms: u64,
) {
    toast_gen.push(
        ui,
        text.into().to_string(),
        kind,
        action_label.to_string(),
        action_kind,
        ttl_ms,
    );
}
// ── async / event handling ────────────────────────────────────────────────

/// 带「撤销」动作的 Toast：设置 Inner.toast_action_kind，由 toast-action 回调执行。
fn notify_action(
    ui: &AppWindow,
    st: &mut Inner,
    text: impl Into<SharedString>,
    action_label: &str,
    action_kind: i32,
    ttl_ms: u64,
) {
    st.toast_action_kind = action_kind;
    let gen = st.toast_gen.clone();
    notify_styled(ui, &gen, text, 0, action_label, action_kind, ttl_ms);
}

fn session_index_by_sid(st: &Inner, sid: &str) -> Option<usize> {
    st.sessions
        .iter()
        .position(|s| s.service_sid.as_deref() == Some(sid))
}

fn session_index_by_token(st: &Inner, token: u64) -> Option<usize> {
    st.sessions
        .iter()
        .position(|s| s.pending_token == Some(token) && s.phase == Phase::Connecting)
}

fn sid_owned_by_detached(sid: &str) -> bool {
    DETACHED_WINDOWS.with(|reg| {
        reg.borrow().iter().filter(|e| !e.closing).any(|e| {
            e.inner.try_borrow().ok().is_some_and(|st| {
                st.sessions
                    .iter()
                    .any(|s| s.service_sid.as_deref() == Some(sid))
            })
        })
    })
}

fn closed_tabs_contain_sid(st: &Inner, sid: &str) -> bool {
    st.closed_tabs.iter().any(|tab| {
        tab.primary.service_sid.as_deref() == Some(sid)
            || tab
                .secondary
                .iter()
                .any(|s| s.service_sid.as_deref() == Some(sid))
    })
}

/// Keep feeding output of tabs inside the 8s undo window so a restored tab has
/// every byte (instead of losing output into the unbound orphan cache).
fn feed_closed_tab_output(st: &mut Inner, sid: &str, bytes: &[u8]) -> bool {
    for tab in st.closed_tabs.iter_mut() {
        let sess = if tab.primary.service_sid.as_deref() == Some(sid) {
            Some(&mut tab.primary)
        } else {
            tab.secondary
                .iter_mut()
                .find(|s| s.service_sid.as_deref() == Some(sid))
        };
        if let Some(sess) = sess {
            append_output(&mut sess.output, bytes);
            let display = sess.colorizer.feed(bytes);
            if let Some(term) = &sess.terminal {
                term.borrow_mut().feed(&display);
            }
            sess.has_output = true;
            return true;
        }
    }
    false
}

/// Initialize the file panel contents once a session becomes ready.
fn init_session_files(st: &mut Inner, idx: usize) {
    let backend = st.backend.clone();
    let protocol = st.sessions[idx].protocol;
    let sid = st.sessions[idx].service_sid.clone();
    {
        let s = &mut st.sessions[idx];
        s.tree_children.clear();
        s.tree_expanded.clear();
        s.tree_loading.clear();
        s.tree_errors.clear();
        s.tree_depths.clear();
        s.tree_pending.clear();
    }
    match protocol {
        Protocol::Local => {
            let path = st.sessions[idx].file_path.clone();
            let (items, err) = match local_entries(&backend, &path) {
                Ok(items) => (items, None),
                Err(e) => (Vec::new(), Some(e)),
            };
            let s = &mut st.sessions[idx];
            s.files_loading = false;
            s.file_error = err;
            s.tree_selected = -1;
            s.dir_request_token = 0;
            s.tree_children.insert(path, items);
            rebuild_tree_files(s);
        }
        Protocol::Ssh | Protocol::Ftp | Protocol::Smb => {
            let path = {
                let s = &mut st.sessions[idx];
                s.files_loading = true;
                s.file_error = None;
                s.tree_selected = -1;
                if s.file_path.is_empty() {
                    s.file_path = "/".into();
                }
                s.file_path.clone()
            };
            match sid {
                Some(sid) => {
                    let token = st.backend.next_token();
                    st.sessions[idx].dir_request_token = token;
                    st.backend.spawn_list_dir(sid, path, token, protocol);
                }
                None => {
                    let s = &mut st.sessions[idx];
                    s.files_loading = false;
                    s.file_error = Some("会话尚未就绪，无法列出目录".into());
                }
            }
        }
        _ => {}
    }
}

/// 将服务端认证报告压缩为脱敏摘要（去除控制字符、常见密钥/密码片段与超长内容）。
fn sanitize_auth_report(method: &str, detail: &str) -> String {
    let clean_method: String = method
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(24)
        .collect();
    let mut tokens: Vec<String> = Vec::new();
    for raw in detail.split_whitespace() {
        let token: String = raw.chars().filter(|c| !c.is_control()).collect();
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        let sensitive = lower.contains("password")
            || lower.contains("passwd")
            || lower.contains("passphrase")
            || lower.contains("secret")
            || lower.contains("token")
            || lower.contains("privatekey")
            || lower.contains("private_key")
            || (lower.contains("pass=") || lower.contains("pwd=") || lower.contains("key="));
        let shown = if sensitive {
            let key = token
                .split(['=', ':'])
                .next()
                .unwrap_or("secret")
                .chars()
                .take(24)
                .collect::<String>();
            format!("{key}=***")
        } else {
            token
        };
        tokens.push(shown);
    }
    let mut joined = tokens.join(" ");
    if joined.chars().count() > 72 {
        joined = joined.chars().take(72).collect::<String>() + "…";
    }
    if clean_method.is_empty() && joined.is_empty() {
        "认证成功".to_string()
    } else if joined.is_empty() {
        format!("认证 · {clean_method}")
    } else if clean_method.is_empty() {
        format!("认证 · {joined}")
    } else {
        format!("认证 · {clean_method} · {joined}")
    }
}

fn handle_ui_event(
    ui: &AppWindow,
    st: &mut Inner,
    ev: UiEvent,
    toasts: &mut Vec<String>,
    need_home: &mut bool,
    need_ws: &mut bool,
) {
    match ev {
        UiEvent::ProfilesChanged => {
            *need_home = true;
        }
        UiEvent::SessionSnapshot { mut sessions } => {
            // 事件总线滞后后的对账：先用运行时快照补齐 SessionReady/SessionState，
            // 再把「已就绪但快照中不存在」的会话标记为断开（连接中不打断）。
            // 每个窗口只处理自己的会话：主窗口忽略独立窗口/已关闭标签的 sid，
            // 独立窗口只对账自己已持有的 sid（不能凭快照新建标签）。
            if st.detached_window_id.is_some() {
                sessions.retain(|e| session_index_by_sid(st, &e.session_id).is_some());
            } else {
                sessions.retain(|e| {
                    !sid_owned_by_detached(&e.session_id)
                        && !closed_tabs_contain_sid(st, &e.session_id)
                });
            }
            let known: HashSet<String> = sessions.iter().map(|e| e.session_id.clone()).collect();
            let missing: Vec<String> = st
                .sessions
                .iter()
                .filter(|s| s.phase == Phase::Ready)
                .filter_map(|s| s.service_sid.clone())
                .filter(|sid| !known.contains(sid))
                .collect();
            for sid in missing {
                handle_ui_event(
                    ui,
                    st,
                    UiEvent::SessionState {
                        session_id: sid,
                        state: "disconnected".into(),
                    },
                    toasts,
                    need_home,
                    need_ws,
                );
            }
            for entry in sessions {
                handle_ui_event(
                    ui,
                    st,
                    UiEvent::SessionReady {
                        session_id: entry.session_id.clone(),
                        profile_id: Some(entry.profile_id),
                        service_tab_id: None,
                    },
                    toasts,
                    need_home,
                    need_ws,
                );
                handle_ui_event(
                    ui,
                    st,
                    UiEvent::SessionState {
                        session_id: entry.session_id,
                        state: entry.state,
                    },
                    toasts,
                    need_home,
                    need_ws,
                );
            }
        }
        UiEvent::ServerAudit { token, result } => {
            if token == st.server_mod_token && st.server_mod_open {
                st.server_mod_token = 0;
                ui.set_sm_loading(false);
                match result {
                    Ok(dto) => {
                        st.server_mod_loaded = true;
                        push_server_audit_ui(ui, st, &dto);
                    }
                    Err(e) => {
                        st.server_mod_loaded = false;
                        ui.set_sm_error(format!("查询失败：{e}").into());
                    }
                }
            }
        }
        UiEvent::ServerModifyDone {
            token,
            action,
            result,
        } => {
            if token == st.server_mod_token && st.server_mod_open {
                st.server_mod_token = 0;
                st.server_mod_busy = false;
                st.server_mod_last = Some((action.clone(), result.is_ok()));
                ui.set_sm_busy(false);
                match result {
                    Ok(detail) => {
                        ui.set_sm_result(
                            format!("{} 完成：{detail}", server_mod_action_label(&action)).into(),
                        );
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("{}：{detail}", server_mod_action_label(&action)),
                        );
                    }
                    Err(e) => {
                        ui.set_sm_error(
                            format!("{} 失败：{e}", server_mod_action_label(&action)).into(),
                        );
                    }
                }
                request_server_audit(ui, st);
            }
        }
        UiEvent::AgentIdentities { token, result } => {
            if token == st.editor_agent_token {
                st.editor_agent_token = 0;
                st.editor_agent_loading = false;
                match result {
                    Ok(ids) => {
                        st.editor_agent_ids = ids;
                        st.editor_agent_error.clear();
                    }
                    Err(e) => {
                        st.editor_agent_ids.clear();
                        st.editor_agent_error = e;
                    }
                }
                push_editor_agent_ui(ui, st);
            }
        }
        UiEvent::ConnectionTestDone { token, result } => {
            if token != 0 && token == st.editor_test_token {
                let same_form = editor_test_signature(ui, st) == st.editor_test_sig;
                st.editor_test_token = 0;
                st.editor_test_sig.clear();
                ui.set_ed_test_busy(false);
                if !same_form {
                    // 表单关键字段已变化：忽略迟到结果并保持状态为空。
                    ui.set_ed_test_status("".into());
                    ui.set_ed_test_logs("".into());
                } else {
                    match result {
                        Ok(r) => {
                            let mark = if r.ok { "✓" } else { "✗" };
                            ui.set_ed_test_status(
                                format!("{mark} {}（{} ms）", r.message, r.latency_ms).into(),
                            );
                            ui.set_ed_test_logs(r.logs.join("\n").into());
                        }
                        Err(e) => {
                            ui.set_ed_test_status(format!("✗ 测试连接失败：{e}").into());
                            ui.set_ed_test_logs("".into());
                        }
                    }
                }
            }
        }
        UiEvent::ReconnectDone {
            token,
            tab_id,
            result,
        } => {
            if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
                if st.sessions[idx].reconnect_token == token && token != 0 {
                    st.sessions[idx].reconnect_token = 0;
                    match result {
                        Ok(sid) => {
                            let already_ready = st.sessions[idx].phase == Phase::Ready
                                && st.sessions[idx].service_sid.as_deref() == Some(sid.as_str());
                            if !already_ready {
                                // Reconnect succeeded; reuse the same SID/label/buffer.
                                // SessionReady will finalize the state/notification.
                                st.sessions[idx].phase = Phase::Connecting;
                                st.sessions[idx].service_sid = Some(sid.clone());
                            }
                            st.sessions[idx].error = None;
                            st.sessions[idx].error_dismissed = false;
                            st.sessions[idx].reconnect_attempts = 0;
                            st.sessions[idx].reconnect_due = None;
                            push_workspace(ui, st);
                        }
                        Err(e) => {
                            let attempt = st.sessions[idx].reconnect_attempts.max(1);
                            st.sessions[idx].phase = Phase::Connecting;
                            st.sessions[idx].error = Some(format!(
                                "第 {attempt}/{} 次自动重连失败：{e}",
                                SSH_RECONNECT_BACKOFF_MS.len()
                            ));
                            st.sessions[idx].error_dismissed = false;
                            if !schedule_ssh_auto_reconnect(ui, st, idx) {
                                push_workspace(ui, st);
                            }
                        }
                    }
                }
            }
        }
        UiEvent::SessionReady {
            session_id,
            profile_id,
            ..
        } => {
            let pid = profile_id.clone();
            // 1) In-place reconnect/reattach: the service reuses the same SID.
            //    Match by SID first so a reconnect never creates a second tab and
            //    never splits output between two labels.
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                let already_ready = st.sessions[idx].phase == Phase::Ready
                    && st.sessions[idx].pending_token.is_none()
                    && st.sessions[idx].reconnect_token == 0;
                if !already_ready {
                    let orphan = st.orphan_output.remove(&session_id).unwrap_or_default();
                    let was_auto = st.sessions[idx].reconnect_attempts > 0;
                    {
                        let s = &mut st.sessions[idx];
                        s.phase = Phase::Ready;
                        s.service_sid = Some(session_id.clone());
                        s.pending_token = None;
                        s.reconnect_due = None;
                        s.reconnect_attempts = 0;
                        s.reconnect_token = 0;
                        s.error = None;
                        s.error_dismissed = false;
                        s.has_output = false;
                        s.waiting_input = false;
                        // SSH 就地重连：重置可能残留的 TUI 备用屏幕/鼠标捕获/隐藏光标模式，
                        // 防止在 vim/htop/tmux 中断线重连后新 shell 无法正常交互。
                        if let Some(term) = &s.terminal {
                            term.borrow_mut().reset_stale_modes();
                        }
                        s.zmodem.reset();
                        s.cwd = "~".into();
                        s.metrics = None;
                        s.metrics_error = None;
                        s.forwards.clear();
                        s.forwards_loaded = false;
                        if !orphan.is_empty() {
                            append_output(&mut s.output, &orphan);
                        }
                        if let Some(p) = pid.as_deref() {
                            s.service_profile_id = p.to_string();
                        }
                    }
                    if let Some(p) = pid.as_deref() {
                        if let Some(conn) = st.model.find_by_service_id(p).cloned() {
                            let s = &mut st.sessions[idx];
                            s.name = conn.name;
                            s.protocol = conn.protocol;
                            s.host = conn.host;
                            s.port = conn.port;
                            s.username = conn.username;
                            s.auth = conn.auth;
                            s.domain = conn.domain;
                            s.os = conn.os;
                        }
                    }
                    // Keep the existing terminal buffer and pane tree; refit/resize
                    // the fresh PTY with the current view geometry.
                    terminal::ensure_terminal(st, idx, Some(orphan));
                    let tab_id = st.sessions[idx].id;
                    terminal::reset_session_pty_state(st, tab_id);
                    crate::graphics::on_session_ready(st, idx);
                    if st.is_focused_visible_session(idx) {
                        terminal::request_focus(st);
                        if let Some(sid) = st.sessions[idx].service_sid.clone() {
                            st.backend.spawn_set_active(Some(sid));
                        }
                    }
                    init_session_files(st, idx);
                    *need_home = true;
                    if let Some(p) = pid.as_deref() {
                        let _ = st.backend.service().mark_profile_used(p);
                    }
                    if st.sessions[idx].protocol == Protocol::Ssh {
                        let name = st.sessions[idx].name.clone();
                        notify(
                            ui,
                            &st.toast_gen,
                            format!(
                                "SSH 会话「{name}」{}",
                                if was_auto { "已自动重连" } else { "已重新连接" }
                            ),
                        );
                    }
                    *need_ws = true;
                }
            } else if closed_tabs_contain_sid(st, &session_id) || sid_owned_by_detached(&session_id) {
                // Late SessionReady for a closed tab / another window's detached
                // session: never resurrect a label or steal it into the main window.
            } else {
                let mut target = st.sessions.iter().position(|s| {
                    s.service_sid.is_none()
                        && s.pending_token.is_some()
                        && pid.as_deref().is_some_and(|p| s.service_profile_id == p)
                });
                if target.is_none() {
                    // `new_local_session` picks the first LOCAL profile itself; match
                    // any pending local tab if the resolved profile is LOCAL.
                    let resolved_local = pid
                        .as_deref()
                        .and_then(|p| st.model.find_by_service_id(p))
                        .is_some_and(|c| c.protocol == Protocol::Local);
                    if resolved_local {
                        target = st.sessions.iter().position(|s| {
                            s.service_sid.is_none()
                                && s.pending_token.is_some()
                                && s.protocol == Protocol::Local
                        });
                    }
                }
                if let Some(idx) = target {
                    let orphan = st.orphan_output.remove(&session_id).unwrap_or_default();
                    {
                        let s = &mut st.sessions[idx];
                        s.phase = Phase::Ready;
                        s.service_sid = Some(session_id.clone());
                        s.pending_token = None;
                        s.reconnect_due = None;
                        s.reconnect_attempts = 0;
                        s.reconnect_token = 0;
                        s.error = None;
                        s.error_dismissed = false;
                        s.has_output = false;
                        s.waiting_input = false;
                        // SSH 就地重连：重置可能残留的 TUI 备用屏幕/鼠标捕获/隐藏光标模式，
                        // 防止在 vim/htop/tmux 中断线重连后新 shell 无法正常交互。
                        if let Some(term) = &s.terminal {
                            term.borrow_mut().reset_stale_modes();
                        }
                        s.zmodem.reset();
                        s.cwd = "~".into();
                        s.metrics = None;
                        s.metrics_error = None;
                        s.forwards.clear();
                        s.forwards_loaded = false;
                        if !orphan.is_empty() {
                            append_output(&mut s.output, &orphan);
                        }
                        if let Some(p) = pid.as_deref() {
                            s.service_profile_id = p.to_string();
                        }
                    }
                    if let Some(p) = pid.as_deref() {
                        let w = profile_smb_wmi(&st.backend, p);
                        st.sessions[idx].smb_wmi = w;
                    }
                    if let Some(report) = st.pending_auth_reports.remove(&session_id) {
                        st.sessions[idx].auth_report = report;
                    }
                    // Refresh display fields from the authoritative profile (local
                    // sessions may have resolved a different LOCAL profile id).
                    if let Some(p) = pid.as_deref() {
                        if let Some(conn) = st.model.find_by_service_id(p).cloned() {
                            let s = &mut st.sessions[idx];
                            s.name = conn.name;
                            s.protocol = conn.protocol;
                            s.host = conn.host;
                            s.port = conn.port;
                            s.username = conn.username;
                            s.auth = conn.auth;
                            s.domain = conn.domain;
                            s.os = conn.os;
                        }
                    }
                    if !st.sessions[idx].pane_secondary {
                        apply_pane_template_for_new_session(st, idx);
                    }
                    terminal::ensure_terminal(st, idx, Some(orphan));
                    crate::graphics::on_session_ready(st, idx);
                    if st.is_focused_visible_session(idx) {
                        terminal::request_focus(st);
                        if let Some(sid) = st.sessions[idx].service_sid.clone() {
                            st.backend.spawn_set_active(Some(sid));
                        }
                    }
                    init_session_files(st, idx);
                    *need_home = true;
                    if let Some(p) = pid.as_deref() {
                        let _ = st.backend.service().mark_profile_used(p);
                    }
                    *need_ws = true;
                } else {
                    // A pending tab that was closed before SessionReady: close the
                    // orphaned session instead of opening a new tab.
                    let resolved_proto = pid
                        .as_deref()
                        .and_then(|p| st.model.find_by_service_id(p))
                        .map(|c| c.protocol);
                    let cancelled_idx = st.cancelled_pending.iter().position(|c| {
                        let by_id = match (&c.profile_id, pid.as_deref()) {
                            (Some(a), Some(b)) => !a.is_empty() && a == b,
                            _ => false,
                        };
                        by_id
                            || (c.protocol == Protocol::Local
                                && resolved_proto == Some(Protocol::Local))
                    });
                    if let Some(ci) = cancelled_idx {
                        st.cancelled_pending.remove(ci);
                        st.backend.spawn_close_session(session_id);
                    } else {
                        // Externally started / reattached session: open a real tab.
                        let smb_wmi = profile_smb_wmi(&st.backend, pid.as_deref().unwrap_or(""));
                        let conn = pid
                            .as_deref()
                            .and_then(|p| st.model.find_by_service_id(p))
                            .cloned();
                        st.next_tab_id += 1;
                        let tab_id = st.next_tab_id;
                        let mut s = match &conn {
                            Some(c) => new_session_from_conn(tab_id, 0, c),
                            None => new_local_pending(tab_id, 0, None),
                        };
                        s.phase = Phase::Ready;
                        s.service_sid = Some(session_id.clone());
                        s.pending_token = None;
                        s.service_profile_id = pid.clone().unwrap_or_default();
                        s.smb_wmi = smb_wmi;
                        if let Some(report) = st.pending_auth_reports.remove(&session_id) {
                            s.auth_report = report;
                        }
                        s.metrics = None;
                        s.metrics_error = None;
                        s.forwards_loaded = false;
                        let orphan = st.orphan_output.remove(&session_id).unwrap_or_default();
                        if !orphan.is_empty() {
                            append_output(&mut s.output, &orphan);
                        }
                        st.sessions.push(s);
                        let idx = st.sessions.len() - 1;
                        terminal::ensure_terminal(st, idx, Some(orphan));
                        crate::graphics::on_session_ready(st, idx);
                        init_session_files(st, idx);
                        st.active_sid = tab_id;
                        st.page = 1;
                        terminal::request_focus(st);
                        st.backend.spawn_set_active(Some(session_id));
                        *need_ws = true;
                        *need_home = true;
                    }
                }
            }
        }
        UiEvent::SessionState { session_id, state } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                let prev = st.sessions[idx].phase;
                match state.as_str() {
                    "failed" => {
                        if prev != Phase::Failed {
                            let s = &mut st.sessions[idx];
                            s.phase = Phase::Failed;
                            s.pending_token = None;
                            s.reconnect_token = 0;
                            s.reconnect_due = None;
                            s.error_dismissed = false;
                            if s.error.is_none() {
                                s.error = Some("连接失败（握手或认证未完成）".into());
                            }
                            toasts.push(format!("连接失败：{}", s.name));
                            *need_ws = true;
                        }
                    }
                    "disconnected" => {
                        // During an in-place reconnect the runtime closes the old
                        // session before reusing the SID; don't treat that transient
                        // disconnect as a network drop or schedule a second reconnect.
                        if st.sessions[idx].reconnect_token != 0 && prev != Phase::Ready {
                            crate::graphics::on_session_state(st, &session_id, &state);
                            return;
                        }
                        if prev != Phase::Disconnected {
                            let (name, auto_ssh, is_rdp) = {
                                let s = &mut st.sessions[idx];
                                s.phase = Phase::Disconnected;
                                s.pending_token = None;
                                s.error_dismissed = false;
                                s.error = Some(if s.protocol == Protocol::Rdp {
                                    "RDP 连接已断开，可点击「重连」按钮恢复会话".into()
                                } else {
                                    "会话已断开".into()
                                });
                                let auto_ssh = s.protocol == Protocol::Ssh
                                    && !s.service_profile_id.is_empty()
                                    && prev == Phase::Ready;
                                (s.name.clone(), auto_ssh, s.protocol == Protocol::Rdp)
                            };
                            if auto_ssh {
                                if !schedule_ssh_auto_reconnect(ui, st, idx) {
                                    toasts.push(format!("会话「{name}」已断开"));
                                } else {
                                    toasts.push(format!(
                                        "SSH 会话「{name}」因网络波动断开，正在自动重连…"
                                    ));
                                }
                            } else if is_rdp {
                                toasts
                                    .push(format!("RDP 会话「{name}」连接已断开，可点击重连恢复"));
                            } else {
                                toasts.push(format!("会话「{name}」已断开"));
                            }
                            *need_ws = true;
                        }
                    }
                    "active" | "ready" if prev == Phase::Connecting => {
                        // SessionReady is the authoritative signal that a service
                        // SID is bound; keep the tab Connecting until then so the
                        // SessionReady handler still finds this pending tab.
                        if st.sessions[idx].service_sid.is_some() {
                            st.sessions[idx].phase = Phase::Ready;
                            *need_ws = true;
                        }
                    }
                    _ => {}
                }
            }
            crate::graphics::on_session_state(st, &session_id, &state);
        }
        UiEvent::TerminalOutput { session_id, bytes } => {
            if session_index_by_sid(st, &session_id).is_some() {
                terminal::feed_output(st, &session_id, &bytes);
                st.terminal_dirty = true;
            } else if feed_closed_tab_output(st, &session_id, &bytes) {
                st.terminal_dirty = true;
            } else if !sid_owned_by_detached(&session_id) {
                // Preserve bytes (including split escape sequences) until the
                // matching SessionReady event arrives and replays this buffer in
                // order. Bounded per session and overall so a stale/unknown SID
                // cannot grow memory without limit.
                const ORPHAN_PER_SESSION_LIMIT: usize = 256 * 1024;
                const ORPHAN_MAX_SESSIONS: usize = 64;
                if st.orphan_output.len() >= ORPHAN_MAX_SESSIONS
                    && !st.orphan_output.contains_key(&session_id)
                {
                    if let Some(key) = st.orphan_output.keys().next().cloned() {
                        st.orphan_output.remove(&key);
                    }
                }
                let buf = st.orphan_output.entry(session_id).or_default();
                buf.extend_from_slice(&bytes);
                if buf.len() > ORPHAN_PER_SESSION_LIMIT {
                    let drop_n = buf.len() - ORPHAN_PER_SESSION_LIMIT;
                    buf.drain(..drop_n);
                }
            }
        }
        UiEvent::ShellCwd { session_id, path } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                st.sessions[idx].cwd = path.clone();
                let is_abs = path.starts_with('/')
                    || (path.len() >= 2 && path.as_bytes()[1] == b':');
                let should_sync = st.sessions[idx].file_follow_cwd
                    && is_abs
                    && matches!(st.sessions[idx].protocol, Protocol::Ssh | Protocol::Local)
                    && st.sessions[idx].last_synced_cwd != path
                    && file_operation_target_dir(&st.sessions[idx]) != path;
                if should_sync {
                    st.sessions[idx].last_synced_cwd = path.clone();
                    if Some(idx) == st.active_index() {
                        let target = path;
                        defer_ui_action(st, move |ui| ui.invoke_file_path_commit(target.into()));
                    } else if st.sessions[idx].protocol == Protocol::Ssh {
                        load_dir_for_index(ui, st, idx, Some(path));
                    }
                }
                if Some(idx) == st.active_index() {
                    *need_ws = true;
                }
            }
        }
        UiEvent::DirListing {
            session_id,
            request_id: _,
            client_token,
            path: _,
            entries,
        } => {
            let idx = session_id
                .as_deref()
                .and_then(|sid| session_index_by_sid(st, sid));
            if let Some(idx) = idx {
                let proto = st.sessions[idx].protocol;
                if matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
                    let is_root =
                        client_token != 0 && st.sessions[idx].dir_request_token == client_token;
                    if is_root {
                        let s = &mut st.sessions[idx];
                        let items: Vec<FileItem> =
                            entries.into_iter().map(dir_entry_to_item).collect();
                        let root = s.file_path.clone();
                        s.tree_children.insert(root, items);
                        s.files_loading = false;
                        s.file_error = None;
                        s.tree_selected = -1;
                        s.dir_request_token = 0;
                        rebuild_tree_files(s);
                        *need_ws = true;
                    } else if let Some(tree_path) =
                        st.sessions[idx].tree_pending.remove(&client_token)
                    {
                        let items: Vec<FileItem> =
                            entries.into_iter().map(dir_entry_to_item).collect();
                        let s = &mut st.sessions[idx];
                        s.tree_loading.remove(&tree_path);
                        s.tree_errors.remove(&tree_path);
                        s.tree_children.insert(tree_path, items);
                        rebuild_tree_files(s);
                        if s.file_view_tree && !s.last_synced_cwd.is_empty() {
                            let target = s.last_synced_cwd.clone();
                            if let Some(pos) = s.files.iter().position(|f| f.path == target) {
                                s.tree_selected = pos as i32;
                                if Some(idx) == st.active_index() {
                                    ui.set_ws_file_reveal_index(pos as i32);
                                    ui.set_ws_file_reveal_tick(
                                        ui.get_ws_file_reveal_tick().wrapping_add(1),
                                    );
                                }
                            }
                        }
                        *need_ws = true;
                    }
                }
            }
        }
        UiEvent::DirListFailed {
            session_id,
            client_token,
            path: _,
            message,
        } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                let is_root =
                    client_token != 0 && st.sessions[idx].dir_request_token == client_token;
                if is_root {
                    let s = &mut st.sessions[idx];
                    s.files_loading = false;
                    s.files.clear();
                    s.tree_selected = -1;
                    s.file_error = Some(message.clone());
                    s.dir_request_token = 0;
                    toasts.push(format!("列目录失败：{message}"));
                    *need_ws = true;
                } else if let Some(tree_path) = st.sessions[idx].tree_pending.remove(&client_token)
                {
                    let s = &mut st.sessions[idx];
                    s.tree_loading.remove(&tree_path);
                    s.tree_errors.insert(tree_path.clone(), message.clone());
                    s.tree_expanded.remove(&tree_path);
                    rebuild_tree_files(s);
                    toasts.push(format!("展开目录失败：{message}"));
                    *need_ws = true;
                }
            }
        }
        UiEvent::FileContent { token, job, result } => {
            let _ = job;
            let mut touched = false;
            if let Some(ed) = st.file_editor.as_mut() {
                if ed.load_token == token {
                    ed.loading = false;
                    match result {
                        Ok(FileContentData {
                            content,
                            binary,
                            size,
                        }) => {
                            ed.binary = binary;
                            ed.size = size;
                            ed.error = None;
                            if binary {
                                ed.content.clear();
                                ed.saved_content.clear();
                            } else {
                                ed.content = content;
                                ed.saved_content = ed.content.clone();
                            }
                        }
                        Err(e) => {
                            ed.error = Some(format!("读取失败：{e}"));
                            ed.content.clear();
                            ed.saved_content.clear();
                            toasts.push(format!("读取文件失败：{e}"));
                        }
                    }
                    touched = true;
                }
            }
            if touched {
                push_file_editor(ui, st);
            }
        }
        UiEvent::FileInspected { token, result } => {
            let auto_json = st.auto_json_tree;
            st.auto_json_tree = false;
            let mut touched = false;
            if let Some(ed) = st.file_editor.as_mut() {
                if ed.load_token == token {
                    ed.loading = false;
                    match result {
                        Ok(dto) => {
                            apply_inspect_result(ed, dto);
                            if auto_json && ed.kind == "text" {
                                if let Some(v) = parse_json_lenient(&ed.content) {
                                    ed.json_tree = true;
                                    ed.json_expanded.insert("$".into());
                                    json_collect_default_expanded(
                                        &v,
                                        "$",
                                        0,
                                        &mut ed.json_expanded,
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            ed.error = Some(format!("读取失败：{e}"));
                            ed.content.clear();
                            ed.saved_content.clear();
                            ed.kind = "text".into();
                            toasts.push(format!("读取文件失败：{e}"));
                        }
                    }
                    touched = true;
                }
            }
            if touched {
                push_file_editor(ui, st);
            }
        }
        UiEvent::FileDone { token, job, result } => {
            if matches!(job, FileJob::WriteFile { .. }) && !st.pending_file_ops.contains_key(&token)
            {
                let mut touched = false;
                if let Some(ed) = st.file_editor.as_mut() {
                    if ed.save_token == token {
                        ed.saving = false;
                        match &result {
                            Ok(_) => {
                                if let FileJob::WriteFile { content, .. } = &job {
                                    ed.saved_content = content.clone();
                                    ed.render_content = if ed.lang == "md" {
                                        render_markdown_preview(content)
                                    } else if ed.csv_preview {
                                        render_csv_table(
                                            content,
                                            if ed.lang == "tsv" { '\t' } else { ',' },
                                        )
                                    } else {
                                        render_editor_content(content)
                                    };
                                    ed.highlight_content = render_code_numbered(content);
                                    if ed.lang == "svg" {
                                        ed.preview_image =
                                            slint::Image::load_from_svg_data(content.as_bytes())
                                                .ok();
                                        ed.svg_preview = ed.preview_image.is_some();
                                    }
                                }
                                ed.error = None;
                                toasts.push(format!("已保存：{}", ed.name));
                            }
                            Err(e) => {
                                ed.error = Some(format!("保存失败：{e}"));
                                toasts.push(format!("保存失败：{e}"));
                            }
                        }
                        touched = true;
                    }
                }
                if touched {
                    push_file_editor(ui, st);
                }
            } else {
                let transfer_job = matches!(
                    job,
                    FileJob::Upload { .. }
                        | FileJob::Download { .. }
                        | FileJob::TransferAction { .. }
                        | FileJob::ClearTransfers
                );
                let label = job.label();
                let pending = st.pending_file_ops.remove(&token);
                match result {
                    Ok(msg) => {
                        let text = if msg.is_empty() {
                            format!("{label}成功")
                        } else {
                            format!("{label}：{msg}")
                        };
                        toasts.push(text);
                        if let Some(p) = pending {
                            if p.refresh_dir {
                                if let Some(tab_id) = p.tab_id {
                                    refresh_dir_for_tab(ui, st, tab_id, None);
                                    *need_ws = true;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        toasts.push(format!("{label}失败：{e}"));
                        if let Some(p) = pending {
                            if let Some(tab_id) = p.tab_id {
                                if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
                                    st.sessions[idx].file_error = Some(format!("{label}失败：{e}"));
                                    if st.sessions[idx].id == st.active_sid {
                                        push_file_panel(ui, st);
                                    }
                                    *need_ws = true;
                                }
                            }
                        }
                    }
                }
                if transfer_job {
                    st.transfers_dirty = true;
                    refresh_transfers_ui(ui, st);
                    st.transfers_last_ui = Instant::now();
                    if st.page == 1 {
                        *need_ws = true;
                    }
                }
            }
        }
        UiEvent::SudoState {
            session_id,
            state,
            detail,
        } => {
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                if st.sessions[idx].protocol == Protocol::Ssh {
                    let enabled = state.eq_ignore_ascii_case("enabled");
                    st.sessions[idx].sudo_enabled = enabled;
                    st.sessions[idx].sudo_state = if enabled {
                        1
                    } else if state.eq_ignore_ascii_case("disabled") {
                        2
                    } else {
                        3
                    };
                    if enabled {
                        toasts.push(if detail.is_empty() {
                            "SUDO 提权已开启".to_string()
                        } else {
                            format!("SUDO 提权已开启：{detail}")
                        });
                    } else {
                        toasts.push(if detail.is_empty() {
                            "SUDO 提权未开启".to_string()
                        } else {
                            format!("SUDO 提权未开启：{detail}")
                        });
                    }
                    *need_ws = true;
                }
            }
        }
        UiEvent::AuthReport {
            session_id,
            method,
            detail,
        } => {
            let summary = sanitize_auth_report(&method, &detail);
            if let Some(idx) = session_index_by_sid(st, &session_id) {
                st.sessions[idx].auth_report = summary;
                if Some(idx) == st.active_index() {
                    *need_ws = true;
                }
            } else {
                // 认证报告通常先于 SessionReady 发布：按 SID 暂存，会话绑定后回填。
                st.pending_auth_reports.insert(session_id, summary);
            }
        }
        UiEvent::Transfer { .. } => {
            st.transfers_dirty = true;
        }
        UiEvent::RdpClipboard { session_id, text } => {
            crate::graphics::on_remote_clipboard(st, &session_id, &text);
        }
        UiEvent::RdpFiles {
            session_id,
            dir,
            files,
            copied,
            error,
        } => {
            // Only report for a session this UI actually knows (avoid stale/cross-session toasts).
            if session_index_by_sid(st, &session_id).is_some() {
                let msg = crate::graphics::on_remote_files(
                    st,
                    &session_id,
                    &dir,
                    &files,
                    copied,
                    error.as_deref(),
                );
                let kind = crate::graphics::received_files_open_dir_action_kind(st);
                if kind != 0 {
                    st.pending_action_toasts.push(PendingActionToast {
                        text: msg,
                        action_label: "打开目录".into(),
                        action_kind: kind,
                        ttl_ms: 10_000,
                    });
                } else {
                    toasts.push(msg);
                }
            } else {
                eprintln!(
                    "[gfx] 忽略未知会话 {session_id} 的远端文件剪贴板事件（{} 项，目录 {dir}）",
                    files.len()
                );
            }
        }
        UiEvent::Metrics { sid, payload } => {
            if let Some(idx) = session_index_by_sid(st, &sid) {
                match parse_metrics_payload(&payload) {
                    Some(md) => {
                        st.sessions[idx].metrics = Some(md);
                        st.sessions[idx].metrics_error = None;
                    }
                    None => {
                        st.sessions[idx].metrics_error = Some("指标数据格式无效".into());
                    }
                }
                if st.sessions[idx].id == st.active_sid && st.sessions[idx].right_panel == 1 {
                    *need_ws = true;
                }
            }
        }
        UiEvent::AiThinking {
            request_id,
            session_id,
            text,
        } => {
            if let Some(idx) = ai_target_session_idx(st, session_id.as_deref(), request_id) {
                let s = &mut st.sessions[idx];
                if ai_accept_request(s, request_id) {
                ai_begin_request(s, request_id);
                if let Some(it) =
                    s.ai.items
                        .iter_mut()
                        .rev()
                        .find(|i| i.kind == AiItemKind::Thinking && i.request_id == request_id)
                {
                    it.text.push_str(&text);
                } else {
                    let mut item = AiItem::new(AiItemKind::Thinking);
                    item.request_id = request_id;
                    item.text = text;
                    let pos = s.ai.items.iter().position(|i| {
                        i.kind == AiItemKind::Assistant && i.request_id == request_id
                    });
                    if let Some(pos) = pos {
                        s.ai.items.insert(pos, item);
                    } else {
                        s.ai.items.push(item);
                    }
                }
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                *need_ws = true;
                }
            }
        }
        UiEvent::AiToken {
            request_id,
            session_id,
            token,
        } => {
            if let Some(idx) = ai_target_session_idx(st, session_id.as_deref(), request_id) {
                let s = &mut st.sessions[idx];
                if ai_accept_request(s, request_id) {
                ai_begin_request(s, request_id);
                if let Some(it) =
                    s.ai.items
                        .iter_mut()
                        .rev()
                        .find(|i| i.kind == AiItemKind::Assistant && i.request_id == request_id)
                {
                    it.text.push_str(&token);
                } else {
                    let mut item = AiItem::new(AiItemKind::Assistant);
                    item.request_id = request_id;
                    item.text = token;
                    s.ai.items.push(item);
                }
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                *need_ws = true;
                }
            }
        }
        UiEvent::AiToolCall {
            request_id,
            session_id,
            call_id,
            server,
            tool,
            args_summary,
            risk,
            status,
            result_summary,
        } => {
            if let Some(idx) = ai_target_session_idx(st, session_id.as_deref(), request_id) {
                let s = &mut st.sessions[idx];
                if ai_accept_request(s, request_id) {
                ai_begin_request(s, request_id);
                if let Some(it) = s.ai.items.iter_mut().find(|i| {
                    i.kind == AiItemKind::Tool
                        && i.request_id == request_id
                        && i.call_id == call_id
                }) {
                    it.server = server;
                    it.tool = tool;
                    it.args_summary = args_summary;
                    it.risk = risk;
                    it.status = status;
                    it.result_summary = result_summary;
                } else {
                    let mut item = AiItem::new(AiItemKind::Tool);
                    item.request_id = request_id;
                    item.call_id = call_id;
                    item.server = server;
                    item.tool = tool;
                    item.args_summary = args_summary;
                    item.risk = risk;
                    item.status = status;
                    item.result_summary = result_summary;
                    s.ai.items.push(item);
                }
                s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                *need_ws = true;
                }
            }
        }
        UiEvent::AiDone {
            request_id,
            session_id,
            reason,
        } => {
            if let Some(idx) = ai_target_session_idx(st, session_id.as_deref(), request_id) {
                let s = &mut st.sessions[idx];
                if ai_accept_request(s, request_id) {
                    if s.ai.streaming_request.is_none()
                        || s.ai.streaming_request == Some(request_id)
                    {
                        s.ai.in_flight = false;
                        if s.ai.streaming_request == Some(request_id) {
                            s.ai.streaming_request = None;
                        }
                    }
                    if reason != "completed" {
                        let msg = match reason.as_str() {
                            "cancelled" => "已停止本轮 AI 请求".to_string(),
                            "provider-error" => {
                                "AI 供应商请求失败：请检查 设置 → AI 助手 的端点、密钥与模型"
                                    .to_string()
                            }
                            "max-rounds" => "已达到最大工具调用轮数，AI 已停止".to_string(),
                            "max-calls" => "已达到最大工具调用次数，AI 已停止".to_string(),
                            other => format!("AI 未正常完成：{other}"),
                        };
                        let mut item = AiItem::new(AiItemKind::Error);
                        item.request_id = request_id;
                        item.text = msg;
                        s.ai.items.push(item);
                        for it in s.ai.items.iter_mut() {
                            if it.kind == AiItemKind::Tool
                                && it.request_id == request_id
                                && it.status == "pending-confirm"
                            {
                                it.status = if reason == "cancelled" {
                                    "cancelled".into()
                                } else {
                                    "failed".into()
                                };
                            }
                        }
                        s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                    }
                    *need_ws = true;
                }
            }
        }
        UiEvent::AiProbeDone {
            token,
            kind,
            result,
            models,
        } => {
            if token == 0 || token == st.ai_probe_token {
                st.ai_probe_token = 0;
                st.ai_test_busy = false;
                if kind == AiProbeKind::Models && !models.is_empty() {
                    st.ai_fetched_models = models;
                }
                st.ai_test_status = match result {
                    Ok(msg) => msg,
                    Err(e) => format!("失败：{e}"),
                };
                push_ai_settings_ui(ui, st);
            }
        }
        UiEvent::AiConfirmDone {
            request_id: _,
            call_id: _,
            allow: _,
            result,
        } => {
            if let Err(e) = result {
                toasts.push(format!("工具确认失败：{e}"));
            }
        }
        UiEvent::ConnectDone { token, result } => {
            if let Err(msg) = result {
                if let Some(idx) = session_index_by_token(st, token) {
                    {
                        let s = &mut st.sessions[idx];
                        s.phase = Phase::Failed;
                        s.pending_token = None;
                        s.error = Some(msg.clone());
                    }
                    toasts.push(format!("连接失败：{msg}"));
                    *need_ws = true;
                } else if !msg.is_empty() {
                    toasts.push(format!("连接失败：{msg}"));
                }
            }
        }
        UiEvent::SettingsAsync(ev) => match ev {
            SettingsAsync::McpStatus(result) => {
                match result {
                    Ok(list) => {
                        st.extra_ui.mcp_status = list.into_iter().collect();
                    }
                    Err(e) => {
                        toasts.push(format!("刷新 MCP 状态失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpConnect { id, result } => {
                st.extra_ui.mcp_busy.remove(&id);
                match result {
                    Ok(info) => {
                        st.extra_ui.mcp_status.insert(id.clone(), info.clone());
                        st.extra_ui.mcp_tools.remove(&id);
                        st.extra_ui.mcp_tools_expanded.remove(&id);
                        toasts.push(format!("已连接 MCP 服务器 {id}：{info}"));
                        st.backend.spawn_mcp_tools(id);
                    }
                    Err(e) => {
                        toasts.push(format!("连接 MCP 服务器失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpDisconnect { id, result } => {
                st.extra_ui.mcp_busy.remove(&id);
                match result {
                    Ok(()) => {
                        st.extra_ui.mcp_status.remove(&id);
                        st.extra_ui.mcp_tools.remove(&id);
                        st.extra_ui.mcp_tools_expanded.remove(&id);
                        toasts.push(format!("已断开 MCP 服务器 {id}"));
                    }
                    Err(e) => {
                        toasts.push(format!("断开 MCP 服务器失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpTools { id, result } => {
                match result {
                    Ok(list) => {
                        st.extra_ui.mcp_tools.insert(id, list);
                    }
                    Err(e) => {
                        toasts.push(format!("读取 MCP 工具列表失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpCall {
                token,
                server,
                tool,
                confirmed,
                result,
            } => {
                if st.extra_ui.mcp_call_token == token {
                    match result {
                        Ok(outcome) if outcome.decision == "RequiresConfirmation" && !confirmed => {
                            let args = st
                                .extra_ui
                                .mcp_call_pending_args
                                .clone()
                                .unwrap_or_else(|| serde_json::json!({}));
                            let risk = st.backend.service().mcp_tool_risk_label(&tool);
                            terminal::clear_focus(st);
                            st.confirm_action = Some(ConfirmAction::McpCallTool {
                                server: server.clone(),
                                tool: tool.clone(),
                                args,
                            });
                            st.confirm_open = true;
                            ui.set_confirm_title("MCP 工具调用确认".into());
                            ui.set_confirm_message(
                                format!(
                                    "服务器：{server}\n工具：{tool}\n风险：{risk}\n\n该工具可能产生副作用，确认调用吗？"
                                )
                                .into(),
                            );
                            ui.set_confirm_label("确认调用".into());
                            ui.set_confirm_third_label("".into());
                            ui.set_confirm_third_primary(false);
                            ui.set_confirm_check_label("".into());
                            ui.set_confirm_checked(false);
                            ui.set_confirm_danger(risk != "ReadOnly");
                            ui.set_confirm_open(true);
                        }
                        Ok(outcome) => {
                            st.extra_ui.mcp_calling = false;
                            st.extra_ui.mcp_call_pending_args = None;
                            let output = if outcome.output.is_empty() {
                                "（无输出）"
                            } else {
                                outcome.output.as_str()
                            };
                            st.extra_ui.mcp_call_result = format!(
                                "[{}] {} @ {}\n{}",
                                outcome.decision, outcome.tool, outcome.server, output
                            );
                        }
                        Err(e) => {
                            st.extra_ui.mcp_calling = false;
                            st.extra_ui.mcp_call_pending_args = None;
                            st.extra_ui.mcp_call_result = format!("调用失败：{e}");
                        }
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::SmbRamStatus(result) => {
                st.smb_ram_busy = false;
                match result {
                    Ok((status, label)) => {
                        st.smb_ram_label = status.clone();
                        if status == "Enabled" {
                            toasts.push(format!(
                                "受限管理员已启用：{label}（RDP NT hash 可直接登录）"
                            ));
                        } else {
                            let sid = st
                                .active_index()
                                .filter(|i| st.sessions[*i].protocol == Protocol::Smb)
                                .and_then(|i| st.sessions[i].service_sid.clone());
                            if let Some(sid) = sid {
                                terminal::clear_focus(st);
                                st.confirm_action = Some(ConfirmAction::SmbEnableRam { sid });
                                st.confirm_open = true;
                                ui.set_confirm_title(
                                    "启用 RDP 受限管理员（直接修改服务端）".into(),
                                );
                                ui.set_confirm_message(
                                    format!(
                                        "当前状态：{label}\n\n将通过 SMB \\PIPE\\winreg 写入 HKLM\\SYSTEM\\CurrentControlSet\\Control\\Lsa 的 DisableRestrictedAdmin=0（写入后回读验证，并记入 commands.log）。\n启用后 RDP 可使用 NT hash 登录受限管理员。"
                                    )
                                    .into(),
                                );
                                ui.set_confirm_label("写入并启用".into());
                                ui.set_confirm_third_label("".into());
                                ui.set_confirm_third_primary(false);
                                ui.set_confirm_check_label("".into());
                                ui.set_confirm_checked(false);
                                ui.set_confirm_danger(true);
                                ui.set_confirm_open(true);
                            }
                        }
                    }
                    Err(e) => {
                        st.smb_ram_label.clear();
                        toasts.push(format!("查询受限管理员状态失败：{e}"));
                    }
                }
                push_workspace(ui, st);
            }
            SettingsAsync::SmbRamEnable(result) => {
                st.smb_ram_busy = false;
                match result {
                    Ok((changed, before, after)) => {
                        st.smb_ram_label = "Enabled".into();
                        if changed {
                            toasts.push(format!(
                                "受限管理员已启用（{before} → {after}，回读验证通过）"
                            ));
                        } else {
                            toasts.push(format!("受限管理员已处于启用状态（零改动，{after}）"));
                        }
                    }
                    Err(e) => {
                        st.smb_ram_label.clear();
                        toasts.push(format!("启用受限管理员失败：{e}"));
                    }
                }
                push_workspace(ui, st);
            }
            SettingsAsync::McpHttpApply(result) => {
                st.extra_ui.http_busy = false;
                match result {
                    Ok((status, newly)) => {
                        let running = status.running;
                        let enabled = status.enabled;
                        let url = status.url.clone();
                        sync_http_baseline(st, &status);
                        if let Some(tok) = newly {
                            st.extra_ui.http_visible_token = Some(tok);
                            toasts.push(
                                "内置 MCP HTTP 服务已启动，已生成强制 Auth Token（仅显示一次，不写入日志/截图）"
                                    .into(),
                            );
                        } else if running {
                            toasts.push(format!("内置 MCP HTTP 服务已实时生效：{url}"));
                        } else if enabled {
                            toasts.push("内置 MCP HTTP 服务配置已生效（监听未运行）".into());
                        } else {
                            toasts.push("内置 MCP HTTP 服务已停止".into());
                        }
                    }
                    Err(e) => {
                        st.extra_ui.http_error = e.clone();
                        toasts.push(format!("MCP HTTP 应用失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::McpHttpRotate(result) => {
                st.extra_ui.http_busy = false;
                match result {
                    Ok((status, newly)) => {
                        st.extra_ui.http_status = Some(status);
                        if let Some(tok) = newly {
                            st.extra_ui.http_visible_token = Some(tok);
                        }
                        st.extra_ui.http_error.clear();
                        toasts.push("MCP Auth Token 已轮换并实时生效，旧 Token 立即失效".into());
                    }
                    Err(e) => {
                        st.extra_ui.http_error = e.clone();
                        toasts.push(format!("轮换 MCP Auth Token 失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::VaultChange(result) => {
                st.extra_ui.vault_aux_busy = false;
                st.vault = backend::vault_snapshot(st.backend.service());
                push_vault(ui, st);
                match result {
                    Ok(()) => {
                        st.extra_ui.vault_change_error.clear();
                        toasts.push("主口令已修改并写入本机自动解锁文件 vault.key".into());
                    }
                    Err(e) => {
                        st.extra_ui.vault_change_error = format!("修改失败：{e}");
                        toasts.push(format!("修改主口令失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
            SettingsAsync::VaultExport(result) => {
                st.extra_ui.vault_aux_busy = false;
                match result {
                    Ok((bytes, path)) => {
                        st.extra_ui.vault_export_status = format!(
                            "已导出 {bytes} 字节到 {path}。文件包含敏感凭证，请妥善保管并限制访问权限（Unix 已设为 0600），使用后建议删除原件。"
                        );
                        toasts.push("凭证已加密导出到文件（请妥善保管，限制访问权限）".into());
                    }
                    Err(e) => {
                        st.extra_ui.vault_export_status = format!("导出失败：{e}");
                        toasts.push(format!("导出凭证失败：{e}"));
                    }
                }
                push_extra_ui(ui, st);
            }
        },
        UiEvent::VaultDone {
            token,
            op,
            result,
        } => {
            if token != 0 && token != st.vault_token {
                return;
            }
            st.vault_token = 0;
            st.vault_busy = false;
            st.vault = backend::vault_snapshot(st.backend.service());
            push_vault(ui, st);
            match (&result, op) {
                (Ok(()), VaultOp::Initialize) => {
                    ui.set_vault_pass("".into());
                    // 首次启动强制设置弹窗完成后清空输入与校验状态（弹窗随 vault_initialized 自动关闭）
                    ui.set_vault_setup_pass("".into());
                    ui.set_vault_setup_confirm("".into());
                    ui.set_vault_setup_ack(false);
                    ui.set_vault_setup_error("".into());
                    toasts.push("凭证保险库已启用，请妥善保存主口令".into());
                }
                (Ok(()), VaultOp::Unlock) => {
                    ui.set_vault_pass("".into());
                    toasts.push("凭证保险库已解锁".into());
                }
                (Ok(()), VaultOp::Lock) => {
                    toasts.push("凭证保险库已锁定".into());
                }
                (Err(e), _) => {
                    // 强制设置弹窗保持打开：在弹窗内保留一条可见错误
                    if matches!(op, VaultOp::Initialize) && !st.vault.initialized {
                        ui.set_vault_setup_error(format!("初始化失败：{e}").into());
                    }
                    toasts.push(format!("凭证保险库{}失败：{e}", op.label()));
                }
            }
        }
        UiEvent::Error { message } => {
            st.forwards_dirty = true;
            st.transfers_dirty = true;
            if let Some(idx) = st
                .sessions
                .iter()
                .position(|s| s.phase == Phase::Connecting && s.pending_token.is_some())
            {
                {
                    let s = &mut st.sessions[idx];
                    s.phase = Phase::Failed;
                    s.pending_token = None;
                    s.error = Some(message.clone());
                }
                toasts.push(format!("连接失败：{message}"));
                *need_ws = true;
            } else {
                toasts.push(format!("服务错误：{message}"));
            }
        }
        UiEvent::UpdateCheck(result) => {
            st.update_checking = false;
            let silent = st.update_check_silent;
            st.update_check_silent = false;
            match result {
                Ok(info) => {
                    st.update_error.clear();
                    if info.has_update {
                        st.update_banner_dismissed = false;
                        st.extra_ui.about_update_status = format!(
                            "发现新版本 v{}（当前 v{}）；{}",
                            info.latest_version,
                            info.current_version,
                            if info.can_auto_update {
                                "可下载并一键安装更新。"
                            } else {
                                "可前往 GitHub Release 下载安装包。"
                            }
                        );
                        if !silent {
                            toasts.push(format!("发现新版本 v{}", info.latest_version));
                        }
                    } else {
                        st.extra_ui.about_update_status = format!(
                            "当前已是最新版本（v{}，检查仓库 {}）",
                            info.current_version, info.repo
                        );
                        if !silent {
                            toasts.push(format!("当前已是最新版本（v{}）", info.current_version));
                        }
                    }
                    st.update_result = Some(info);
                }
                Err(e) => {
                    st.extra_ui.about_update_status = format!("检查更新失败：{e}");
                    if !silent {
                        st.update_error = e.clone();
                        toasts.push(format!("检查更新失败：{e}"));
                    }
                }
            }
            push_update_ui(ui, st);
            if st.settings_open {
                push_extra_ui(ui, st);
            }
        }
        UiEvent::UpdateProgress(ev) => {
            if ev.phase == "error" && !ev.message.is_empty() {
                st.update_error = ev.message.clone();
            }
            st.update_progress = Some(ev);
            push_update_ui(ui, st);
        }
        UiEvent::UpdateDownloadDone { token, result } => {
            if token != st.update_download_token {
                return;
            }
            match result {
                Ok(path) => {
                    st.update_error.clear();
                    st.backend.spawn_update_install(path);
                }
                Err(e) => {
                    st.update_updating = false;
                    st.update_progress = None;
                    st.update_error = e.clone();
                    toasts.push(format!("下载更新包失败：{e}"));
                }
            }
            push_update_ui(ui, st);
        }
        UiEvent::UpdateInstallDone(result) => match result {
            Ok(()) => {
                st.update_updating = false;
                notify(
                    ui,
                    &st.toast_gen,
                    "更新安装程序已启动，应用即将退出完成更新",
                );
                request_quit(ui, st);
            }
            Err(e) => {
                st.update_updating = false;
                st.update_progress = None;
                st.update_error = format!("安装更新失败：{e}");
                toasts.push(format!("安装更新失败：{e}"));
                push_update_ui(ui, st);
            }
        },
        UiEvent::Info { message } => {
            eprintln!("[service] {message}");
            if message.contains("转发") {
                st.forwards_dirty = true;
                toasts.push(message);
            } else if message.contains("AI") {
                toasts.push(message);
            }
        }
    }
}

/// 拖放事件在统一窗口过滤器中的状态更新（由 `input::install_unified_window_events` 调用）。
fn on_window_drop_event(st: &mut Inner, event: crate::input::WindowDropEvent) {
    match event {
        crate::input::WindowDropEvent::CursorMoved { x, y } => {
            st.os_drop_pos = Some((x, y));
        }
        crate::input::WindowDropEvent::HoveredFile { pos } => {
            st.os_drag_active = true;
            if let Some(pos) = pos {
                st.os_drop_pos = Some(pos);
            }
        }
        crate::input::WindowDropEvent::HoveredFileCancelled => {
            st.os_drag_active = false;
        }
        crate::input::WindowDropEvent::DroppedFile { path, pos } => {
            st.os_drag_active = false;
            if let Some(pos) = pos {
                st.os_drop_pos = Some(pos);
            }
            st.pending_os_drop.push(path);
        }
    }
}

// ── main-window geometry persistence ──────────────────────────────────────

#[cfg(target_os = "windows")]
fn win32_monitors() -> Vec<MonitorRect> {
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateDCW, DeleteDC, EnumDisplayMonitors, GetDeviceCaps, GetMonitorInfoW, HDC, HMONITOR,
        LOGPIXELSX, MONITORINFO,
    };
    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> windows_sys::Win32::Foundation::BOOL {
        let list = &mut *(lparam as *mut Vec<MonitorRect>);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut info) == 0 {
            return 1;
        }
        let width = (info.rcWork.right - info.rcWork.left).max(1) as u32;
        let height = (info.rcWork.bottom - info.rcWork.top).max(1) as u32;
        list.push(MonitorRect::new(
            info.rcWork.left,
            info.rcWork.top,
            width,
            height,
            1.0,
        ));
        1
    }
    let mut list: Vec<MonitorRect> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            &mut list as *mut Vec<MonitorRect> as LPARAM,
        );
    }
    let scale = unsafe {
        let driver: Vec<u16> = "DISPLAY\0".encode_utf16().collect();
        let hdc = CreateDCW(
            driver.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        );
        if hdc.is_null() {
            1.0
        } else {
            let dpi = GetDeviceCaps(hdc, LOGPIXELSX as i32);
            DeleteDC(hdc);
            if dpi > 0 {
                dpi as f64 / 96.0
            } else {
                1.0
            }
        }
    };
    for m in &mut list {
        m.scale_factor = scale;
    }
    list
}

/// Collect monitor rectangles from winit when a window exists, falling back
/// to the Win32 work areas before the Slint event loop creates the window.
pub fn collect_available_monitors(window: &slint::Window) -> Vec<MonitorRect> {
    let scale_override = std::env::var("SLINT_SCALE_FACTOR")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0);
    #[cfg(target_os = "windows")]
    {
        // Prefer Win32 work areas (rcWork excludes taskbar), then refine each
        // monitor's DPI scale with winit's per-monitor scale when available.
        let mut out = win32_monitors();
        if let Some(list) = window.with_winit_window(|w| {
            w.available_monitors()
                .map(|m| {
                    let pos = m.position();
                    let size = m.size();
                    (pos.x, pos.y, size.width, size.height, m.scale_factor())
                })
                .collect::<Vec<_>>()
        }) {
            for m in &mut out {
                let found = list
                    .iter()
                    .find(|(x, y, ..)| *x == m.x && *y == m.y)
                    .or_else(|| {
                        list.iter().find(|(x, y, w, h, _)| {
                            let right = *x as i64 + *w as i64;
                            let bottom = *y as i64 + *h as i64;
                            let cx = m.x as i64 + m.width as i64 / 2;
                            let cy = m.y as i64 + m.height as i64 / 2;
                            cx >= *x as i64 && cx <= right && cy >= *y as i64 && cy <= bottom
                        })
                    });
                if let Some((_, _, _, _, scale)) = found {
                    if scale.is_finite() && *scale > 0.0 {
                        m.scale_factor = *scale;
                    }
                }
            }
        }
        if let Some(s) = scale_override {
            for m in &mut out {
                m.scale_factor = s;
            }
        }
        out
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut out: Vec<MonitorRect> = Vec::new();
        if let Some(list) = window.with_winit_window(|w| {
            w.available_monitors()
                .map(|m| {
                    let pos = m.position();
                    let size = m.size();
                    MonitorRect::new(
                        pos.x,
                        pos.y,
                        size.width.max(1),
                        size.height.max(1),
                        scale_override.unwrap_or_else(|| m.scale_factor()),
                    )
                })
                .collect::<Vec<_>>()
        }) {
            out = list;
        }
        out
    }
}

/// Read `data_dir/window-state.json` and apply validated geometry to the new
/// main window before it is shown. Uses physical pixels for set_position/size.
pub fn restore_window_geometry(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
) -> WindowGeometry {
    let monitors = collect_available_monitors(ui.window());
    let mut st = inner.borrow_mut();
    let saved = st.window_state.load();
    let g = resolve_geometry(saved, &monitors, 0);
    ui.window()
        .set_size(slint::PhysicalSize::new(g.width, g.height));
    ui.window()
        .set_position(slint::PhysicalPosition::new(g.x, g.y));
    ui.window().set_maximized(g.maximized);
    ui.set_win_maximized(g.maximized);
    st.window_geom = Some(WindowGeometry {
        maximized: false,
        ..g
    });
    st.window_state_dirty_since = None;
    g
}

/// Re-resolve once the winit event loop is active and `available_monitors()`
/// is available (matters on Wayland/macOS where pre-show enumeration is empty).
/// Only runs at startup for a fresh window; no-op when geometry already matches.
pub fn sync_window_geometry_with_winit(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> bool {
    let monitors = collect_available_monitors(ui.window());
    if monitors.is_empty() {
        return false;
    }
    let mut st = inner.borrow_mut();
    let saved = st.window_state.load();
    let g = resolve_geometry(saved, &monitors, 0);
    if let Some(cur) = st.window_geom {
        if cur.x == g.x && cur.y == g.y && cur.width == g.width && cur.height == g.height {
            if g.maximized != ui.get_win_maximized() {
                ui.set_win_maximized(g.maximized);
                ui.window().set_maximized(g.maximized);
            }
            return false;
        }
    }
    ui.window()
        .set_size(slint::PhysicalSize::new(g.width, g.height));
    ui.window()
        .set_position(slint::PhysicalPosition::new(g.x, g.y));
    ui.window().set_maximized(g.maximized);
    ui.set_win_maximized(g.maximized);
    st.window_geom = Some(WindowGeometry {
        maximized: false,
        ..g
    });
    st.window_state_dirty_since = None;
    true
}

fn on_window_geometry_event(
    _ui: &AppWindow,
    st: &mut Inner,
    event: crate::input::WindowGeometryEvent,
) {
    if st.detached_window_id.is_some() || HEADLESS_TEST.with(|h| h.get()) {
        return;
    }
    let ignorable = match event {
        crate::input::WindowGeometryEvent::Moved { x, y } => x <= -30000 || y <= -30000,
        crate::input::WindowGeometryEvent::Resized { width, height } => {
            width == 0 || height == 0
        }
    };
    if ignorable {
        return;
    }
    st.window_state_dirty_since = Some(Instant::now());
}

fn save_window_geometry_now(ui: &AppWindow, st: &mut Inner) -> Result<(), String> {
    let minimized = ui.window().is_minimized();
    let maximized = ui.window().is_maximized();
    let pos = ui.window().position();
    let size = ui.window().size();
    if !minimized
        && !maximized
        && size.width > 0
        && size.height > 0
        && pos.x > -30000
        && pos.y > -30000
    {
        st.window_geom = Some(WindowGeometry {
            x: pos.x,
            y: pos.y,
            width: size.width,
            height: size.height,
            maximized: false,
        });
    }
    let fallback = st
        .window_geom
        .unwrap_or_else(|| resolve_geometry(None, &[], 0));
    let Some(to_save) = geometry_for_save(st.window_geom, fallback, maximized) else {
        return Err("无效的窗口几何".into());
    };
    match st.window_state.save(&to_save) {
        Ok(()) => {
            st.window_state_dirty_since = None;
            Ok(())
        }
        Err(e) => Err(format!("保存窗口几何失败: {e}")),
    }
}

fn flush_due_window_state(ui: &AppWindow, st: &mut Inner) {
    if HEADLESS_TEST.with(|h| h.get()) || st.detached_window_id.is_some() {
        return;
    }
    let due = st
        .window_state_dirty_since
        .is_some_and(|t| t.elapsed() >= Duration::from_millis(250));
    if due {
        if let Err(e) = save_window_geometry_now(ui, st) {
            eprintln!("[window-state] {e}");
        }
    }
}

fn save_window_geometry_on_exit(ui: &AppWindow, st: &mut Inner) {
    if HEADLESS_TEST.with(|h| h.get()) || st.detached_window_id.is_some() {
        return;
    }
    if let Err(e) = save_window_geometry_now(ui, st) {
        eprintln!("[window-state] 退出时{e}");
    }
}

/// 处理系统拖入的文件/目录：本地/远端文件面板上传，或 RDP 图形会话发送文件剪贴板。
pub(crate) fn handle_os_dropped_paths(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    paths: Vec<std::path::PathBuf>,
) {
    if paths.is_empty() {
        return;
    }
    let mut st = inner.borrow_mut();
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先打开会话");
        return;
    };
    let (tab_id, proto, sid, mut dir, files_open, file_only, ready, mut drop_in_panel) = {
        let s = &st.sessions[idx];
        (
            s.id,
            s.protocol,
            s.service_sid.clone(),
            st.os_drop_target_dir.clone(),
            s.files_open,
            s.file_only(),
            s.phase == Phase::Ready,
            st.os_drop_in_panel,
        )
    };
    // 真实 Windows OLE 拖放不会持续触发 CursorMoved，且 DroppedFile 已把 os_drag_active 置 false；
    // 松开瞬间必须用最新落点坐标重新做一次文件面板/行命中计算，避免沿用刚进窗口时的过期状态。
    if matches!(
        proto,
        Protocol::Local | Protocol::Ssh | Protocol::Ftp | Protocol::Smb
    ) && (files_open || file_only)
    {
        if let Some((px, py)) = crate::input::query_cursor_pos_logical(ui.window())
            .or(st.os_drop_pos)
        {
            let win = ui.window().size();
            let sf = ui.window().scale_factor().max(0.1);
            let win_w = win.width as f32 / sf;
            let win_h = win.height as f32 / sf;
            let scale = (st.settings_saved.ui_scale as f32 / 100.0).clamp(0.75, 1.5);
            let compact = st.settings_saved.compact;
            let tabbar_h = if compact { 36.0 } else { 44.0 } * scale;
            let banner_h = if ui.get_ws_session_error().is_empty() {
                0.0
            } else {
                58.0
            };
            let body_y = 36.0 + tabbar_h + banner_h;
            let body_h = (win_h - body_y - 28.0).max(0.0);
            let right_panel_w = if st.sessions[idx].right_panel > 0 {
                320.0
            } else {
                0.0
            };
            let panel_w = if file_only {
                (win_w - 52.0 - right_panel_w).max(0.0)
            } else {
                st.prefs.file_panel_width.clamp(220, 640) as f32
            };
            let row_h = if compact { 24.0 } else { 28.0 } * scale;
            let file_scroll_y = ui.get_ws_file_scroll_y().max(0.0);
            if px >= 52.0 && px <= 52.0 + panel_w && py >= body_y && py <= body_y + body_h {
                drop_in_panel = true;
                let s = &st.sessions[idx];
                let rows = build_files(s, &st.transfers).0;
                let hit_idx = hit_test_file_rows(
                    &rows,
                    px,
                    py,
                    win_w,
                    win_h,
                    body_y,
                    body_h,
                    panel_w,
                    row_h,
                    file_scroll_y,
                );
                let hit_row = hit_idx.and_then(|i| rows.get(i));
                let (resolved_dir, _) = os_drop_target_for_row(s, hit_row);
                dir = if resolved_dir.is_empty() || resolved_dir == "@drives" {
                    file_operation_target_dir(s)
                } else {
                    resolved_dir
                };
            }
        }
    }
    // 非 UI 悬停触发的直接投递（自动化/旧接口）没有坐标时按当前有效目标目录处理；
    let direct_without_hover = dir.is_empty() && !drop_in_panel && st.os_drop_pos.is_none();
    if direct_without_hover {
        dir = file_operation_target_dir(&st.sessions[idx]);
    }
    // RDP 图形会话：松开瞬间同步最新光标位置，仅当落点在图形视口内时发送到远端剪贴板。
    if proto == Protocol::Rdp {
        if let Some(live_pos) = crate::input::query_cursor_pos_logical(ui.window()) {
            st.os_drop_pos = Some(live_pos);
        }
        let inside = st
            .os_drop_pos
            .is_some_and(|pos| crate::graphics::point_in_viewport(&st, pos));
        if !inside {
            notify(ui, &st.toast_gen, "请把文件拖到 RDP 图形区域再松开");
            return;
        }
        if !ready || sid.is_none() {
            notify(ui, &st.toast_gen, "RDP 会话尚未就绪，无法发送拖入文件");
            return;
        }
        let valid: Vec<String> = paths
            .iter()
            .filter(|p| {
                // 防止将本机刚从 RDP 接收暂存到 rdp-drop 目录的文件误拖回自身 RDP 窗口导致死循环。
                let s = p.to_string_lossy();
                let is_rdp_staging = s.contains("rdp-drop\\") || s.contains("rdp-drop/");
                p.exists() && !is_rdp_staging
            })
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        if valid.is_empty() {
            return;
        }
        if let Some(sid) = sid {
            let n = valid.len();
            // 若已知最近光标位置且落在图形视口内，先发送鼠标移动 + 左键点击聚焦目标窗口。
            let mut focused = false;
            if let Some((fx, fy)) = st
                .os_drop_pos
                .and_then(|pos| crate::graphics::drop_focus_point(&st, &sid, pos))
            {
                for ev in [
                    jsh_core::InputEvent::MouseMove { x: fx, y: fy },
                    jsh_core::InputEvent::MouseButton {
                        button: 1,
                        pressed: true,
                        x: fx,
                        y: fy,
                    },
                    jsh_core::InputEvent::MouseButton {
                        button: 1,
                        pressed: false,
                        x: fx,
                        y: fy,
                    },
                ] {
                    st.backend
                        .spawn_gfx_input(sid.clone(), "rdp".to_string(), ev);
                }
                focused = true;
            }
            st.backend.spawn_gfx_input(
                sid.clone(),
                "rdp".to_string(),
                jsh_core::InputEvent::ClipboardFiles(valid),
            );
            // 发送 Ctrl+V 触发远端粘贴（Ctrl 按下/抬起 + V 扫描码 0x2f，modifiers Ctrl 位 0x02）
            for ev in [
                jsh_core::InputEvent::KeyDown {
                    code: 0x1d,
                    modifiers: 0x02,
                    extended: false,
                },
                jsh_core::InputEvent::KeyDown {
                    code: 0x2f,
                    modifiers: 0x02,
                    extended: false,
                },
                jsh_core::InputEvent::KeyUp {
                    code: 0x2f,
                    modifiers: 0x02,
                    extended: false,
                },
                jsh_core::InputEvent::KeyUp {
                    code: 0x1d,
                    modifiers: 0,
                    extended: false,
                },
            ] {
                st.backend
                    .spawn_gfx_input(sid.clone(), "rdp".to_string(), ev);
            }
            notify(
                ui,
                &st.toast_gen,
                format!(
                    "已发送 {n} 个项目到远端剪贴板并触发 Ctrl+V 粘贴{}",
                    if focused { "（落点聚焦）" } else { "" }
                ),
            );
        }
        return;
    }
    if !matches!(
        proto,
        Protocol::Local | Protocol::Ssh | Protocol::Ftp | Protocol::Smb
    ) {
        notify(ui, &st.toast_gen, "当前会话不支持拖入文件");
        return;
    }
    if !direct_without_hover && (!drop_in_panel || dir.is_empty() || (!files_open && !file_only)) {
        st.os_drop_target_dir.clear();
        st.os_drop_in_panel = false;
        notify(
            ui,
            &st.toast_gen,
            "松开位置不在文件面板内，已取消拖入；请拖到文件面板的目标目录/行后再松开",
        );
        return;
    }
    if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
        notify(ui, &st.toast_gen, "请先进入目标目录再拖入文件");
        return;
    }
    if proto != Protocol::Local && (!ready || sid.is_none()) {
        notify(ui, &st.toast_gen, "会话尚未就绪，无法上传拖入文件");
        return;
    }
    let mut ok_files = 0usize;
    let mut ok_dirs = 0usize;
    let mut skipped = 0usize;
    for path in paths {
        if !path.exists() {
            skipped += 1;
            continue;
        }
        let is_dir = path.is_dir();
        if is_dir {
            match proto {
                Protocol::Ssh => {
                    spawn_file_job_ui(
                        &mut st,
                        FileJob::UploadCompressed {
                            proto,
                            sid: sid.clone(),
                            local_path: path.to_string_lossy().to_string(),
                            remote_dir: dir.clone(),
                        },
                        Some(tab_id),
                        true,
                    );
                    ok_dirs += 1;
                }
                Protocol::Local | Protocol::Ftp | Protocol::Smb => {
                    spawn_file_job_ui(
                        &mut st,
                        FileJob::UploadDir {
                            proto,
                            sid: sid.clone(),
                            local_path: path.to_string_lossy().to_string(),
                            remote_dir: dir.clone(),
                        },
                        Some(tab_id),
                        true,
                    );
                    ok_dirs += 1;
                }
                _ => skipped += 1,
            }
        } else {
            spawn_file_job_ui(
                &mut st,
                FileJob::Upload {
                    proto,
                    sid: sid.clone(),
                    remote_dir: dir.clone(),
                    local_path: path.to_string_lossy().to_string(),
                },
                Some(tab_id),
                true,
            );
            ok_files += 1;
        }
    }
    if ok_files + ok_dirs > 0 {
        notify(
            ui,
            &st.toast_gen,
            format!(
                "已开始处理拖入项目：{ok_files} 个文件、{ok_dirs} 个目录{}",
                if skipped > 0 {
                    format!("（跳过 {skipped} 项）")
                } else {
                    String::new()
                }
            ),
        );
    } else {
        notify(ui, &st.toast_gen, "拖入的路径中没有可用文件或目录");
    }
}

/// 自检：AI 会话状态（是否在途、条目 (kind, text)；kind 0 用户/1 助手/2 思考/3 工具/4 错误）。
pub(crate) fn ai_state_for_test(
    inner: &Rc<RefCell<Inner>>,
    tab_id: i32,
) -> Option<(bool, Vec<(i32, String)>)> {
    let st = inner.borrow();
    let s = st.sessions.iter().find(|s| s.id == tab_id)?;
    let items =
        s.ai.items
            .iter()
            .map(|i| {
                let k = match i.kind {
                    AiItemKind::User => 0,
                    AiItemKind::Assistant => 1,
                    AiItemKind::Thinking => 2,
                    AiItemKind::Tool => 3,
                    AiItemKind::Error => 4,
                };
                (k, i.text.clone())
            })
            .collect();
    Some((s.ai.in_flight, items))
}

/// 自检：AI 工具条目（工具名、状态、结果摘要）。
pub(crate) fn ai_tool_items_for_test(
    inner: &Rc<RefCell<Inner>>,
    tab_id: i32,
) -> Vec<(String, String, String)> {
    let st = inner.borrow();
    let Some(s) = st.sessions.iter().find(|s| s.id == tab_id) else {
        return Vec::new();
    };
    s.ai.items
        .iter()
        .filter(|i| matches!(i.kind, AiItemKind::Tool))
        .map(|i| (i.tool.clone(), i.status.clone(), i.result_summary.clone()))
        .collect()
}

/// 自检：某标签已检测到的 Zmodem 信号数。
/// 自检：最近一次服务端修改动作与是否成功。
pub(crate) fn server_mod_last_for_test(inner: &Rc<RefCell<Inner>>) -> Option<(String, bool)> {
    inner.borrow().server_mod_last.clone()
}

/// 自检：注入 ssh-agent 身份列表（避免依赖本机 agent）。
pub(crate) fn set_editor_agent_ids_for_test(
    inner: &Rc<RefCell<Inner>>,
    ui: &AppWindow,
    items: &[(&str, &str)],
) {
    let mut st = inner.borrow_mut();
    st.editor_agent_ids = items
        .iter()
        .map(|(fp, alg)| AgentIdentityDto {
            fingerprint: (*fp).to_string(),
            comment: String::new(),
            algorithm: (*alg).to_string(),
            certificate: false,
        })
        .collect();
    st.editor_agent_loading = false;
    st.editor_agent_error.clear();
    st.editor_agent_token = 0;
    push_editor_agent_ui(ui, &st);
}

/// 自检：为合成 SSH 会话写入 profile id，用于验证断联自动重连排期。
pub(crate) fn set_session_profile_for_test(
    inner: &Rc<RefCell<Inner>>,
    service_sid: &str,
    profile_id: &str,
) -> bool {
    let mut st = inner.borrow_mut();
    if let Some(s) = st
        .sessions
        .iter_mut()
        .find(|s| s.service_sid.as_deref() == Some(service_sid))
    {
        s.service_profile_id = profile_id.to_string();
        true
    } else {
        false
    }
}

/// 自检：模拟最近一次光标位置（拖入目标命中判断）。
pub(crate) fn set_os_drop_pos_for_test(inner: &Rc<RefCell<Inner>>, pos: Option<(f32, f32)>) {
    inner.borrow_mut().os_drop_pos = pos;
}

/// 自检：模拟 Winit 拖入悬停状态（HoveredFile / HoveredFileCancelled）。
pub(crate) fn set_os_drag_active_for_test(inner: &Rc<RefCell<Inner>>, active: bool) {
    inner.borrow_mut().os_drag_active = active;
}

/// 自检：直接投递一组拖入路径（等价于 Winit DroppedFile 排队后的事件泵处理）。
pub(crate) fn handle_os_drop_for_test(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    paths: Vec<std::path::PathBuf>,
) {
    handle_os_dropped_paths(ui, inner, paths);
}

/// 系统拖入命中的目标目录：选中目录取自身，文件取父目录，空白/根取当前目录。
fn os_drop_target_for_row(s: &Session, row: Option<&FileRow>) -> (String, Option<String>) {
    let Some(row) = row else {
        return (s.file_path.clone(), None);
    };
    if row.index < 0 {
        return (s.file_path.clone(), None);
    }
    let Some(item) = s.files.get(row.index as usize) else {
        return (s.file_path.clone(), None);
    };
    if item.is_dir {
        (item.path.clone(), Some(item.path.clone()))
    } else {
        (parent_path(s.protocol, &item.path), None)
    }
}

/// 文件面板行命中测试（返回显示行下标）。纯函数便于单测。
fn hit_test_file_rows(
    rows: &[FileRow],
    x: f32,
    y: f32,
    win_w: f32,
    win_h: f32,
    body_y: f32,
    body_h: f32,
    panel_w: f32,
    row_h: f32,
    scroll_y: f32,
) -> Option<usize> {
    if x < 52.0 || x > 52.0 + panel_w || y < body_y || y > body_y + body_h {
        return None;
    }
    let list_y0 = body_y + 156.0;
    let list_h = (body_h - 156.0 - 28.0).max(0.0);
    if y < list_y0 || y > list_y0 + list_h {
        return None;
    }
    // Rows are shifted up by the ScrollView content-y offset (scroll_y >= 0).
    let rel = y - (list_y0 + 2.0) + scroll_y.max(0.0);
    if rel < 0.0 {
        return None;
    }
    let step = row_h + 2.0;
    let idx = (rel / step).floor() as usize;
    if idx < rows.len() {
        Some(idx)
    } else {
        let _ = win_w;
        let _ = win_h;
        None
    }
}

/// 同步拖入遮罩状态并取出待处理路径。
fn sync_os_drag_state(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Vec<std::path::PathBuf> {
    let (active, target, hint, drag_row, pending) = {
        let mut st = inner.borrow_mut();
        let mut target = 0;
        let mut hint = String::new();
        let mut drag_row = -2;
        let mut expand_action: Option<(usize, String, bool)> = None;
        if st.os_drag_active {
            // Windows OLE 拖放悬停期间 winit 不会重复触发 CursorMoved，每帧主动轮询真实光标位置以实时更新命中行与目标目录。
            if let Some(live_pos) = crate::input::query_cursor_pos_logical(ui.window()) {
                st.os_drop_pos = Some(live_pos);
            }
            match st.active_index() {
                None => hint = "请先打开会话再拖入文件".to_string(),
                Some(idx) if st.sessions[idx].graphics() && st.sessions[idx].protocol == Protocol::Rdp => {
                    let inside = st
                        .os_drop_pos
                        .is_some_and(|pos| crate::graphics::point_in_viewport(&st, pos));
                    if inside {
                        target = 2;
                        hint =
                            "松开以发送到 RDP 远端剪贴板并触发 Ctrl+V 粘贴（图形区域）".to_string();
                    } else {
                        hint = "把文件拖到图形区域以发送到 RDP 远端".to_string();
                    }
                }
                Some(idx)
                    if matches!(
                        st.sessions[idx].protocol,
                        Protocol::Local | Protocol::Ssh | Protocol::Ftp | Protocol::Smb
                    ) =>
                {
                    let win = ui.window().size();
                    let sf = ui.window().scale_factor().max(0.1);
                    let win_w = win.width as f32 / sf;
                    let win_h = win.height as f32 / sf;
                    let scale = (st.settings_saved.ui_scale as f32 / 100.0).clamp(0.75, 1.5);
                    let compact = st.settings_saved.compact;
                    let tabbar_h = if compact { 36.0 } else { 44.0 } * scale;
                    let banner_h = if ui.get_ws_session_error().is_empty() {
                        0.0
                    } else {
                        58.0
                    };
                    let body_y = 36.0 + tabbar_h + banner_h;
                    let body_h = (win_h - body_y - 28.0).max(0.0);
                    let file_only = st.sessions[idx].file_only();
                    let right_panel_w = if st.sessions[idx].right_panel > 0 {
                        320.0
                    } else {
                        0.0
                    };
                    let panel_w = if file_only {
                        (win_w - 52.0 - right_panel_w).max(0.0)
                    } else {
                        st.prefs.file_panel_width.clamp(220, 640) as f32
                    };
                    let row_h = if compact { 24.0 } else { 28.0 } * scale;
                    let pos = st.os_drop_pos;
                    let file_scroll_y = ui.get_ws_file_scroll_y().max(0.0);

                    let computed = {
                        let s = &st.sessions[idx];
                        if !s.files_open && !file_only {
                            Err("文件面板未打开，拖入已取消；请先打开文件面板".to_string())
                        } else {
                            let in_panel = pos.is_some_and(|(px, py)| {
                                px >= 52.0
                                    && px <= 52.0 + panel_w
                                    && py >= body_y
                                    && py <= body_y + body_h
                            });
                            let rows = if in_panel {
                                build_files(s, &st.transfers).0
                            } else {
                                Vec::new()
                            };
                            let hit_idx = pos.and_then(|(px, py)| {
                                hit_test_file_rows(
                                    &rows, px, py, win_w, win_h, body_y, body_h, panel_w,
                                    row_h, file_scroll_y,
                                )
                            });
                            if !in_panel {
                                Err("松开位置不在文件面板内：将取消拖入".to_string())
                            } else {
                                let hit_row = hit_idx.and_then(|i| rows.get(i));
                                let (dir, hover_dir) = os_drop_target_for_row(s, hit_row);
                                let row_id = hit_row.map(|r| r.index).unwrap_or(-2);
                                let expanded = hit_row.is_some_and(|r| r.expanded);
                                if s.protocol == Protocol::Local
                                    && (dir.is_empty() || dir == "@drives")
                                {
                                    Err("请先进入目标目录再拖入文件".to_string())
                                } else if s.protocol != Protocol::Local
                                    && (s.phase != Phase::Ready || s.service_sid.is_none())
                                {
                                    Err("会话尚未就绪，无法上传拖入文件".to_string())
                                } else {
                                    Ok((dir, hover_dir, row_id, expanded))
                                }
                            }
                        }
                    };
                    match computed {
                        Ok((dir, hover_dir, row_id, expanded)) => {
                            target = 1;
                            drag_row = row_id;
                            st.os_drop_target_dir = dir.clone();
                            st.os_drop_in_panel = true;
                            hint = match st.sessions[idx].protocol {
                                Protocol::Local => {
                                    format!("松开以复制到当前本地目录：{dir}")
                                }
                                Protocol::Ssh => format!(
                                    "松开以 SFTP 上传到：{dir}（目录自动压缩上传）"
                                ),
                                Protocol::Ftp => format!("松开以 FTP 上传到：{dir}"),
                                Protocol::Smb => format!("松开以 SMB 上传到：{dir}"),
                                _ => format!("松开以上传到：{dir}"),
                            };
                            if let Some(hd) = hover_dir {
                                let same = st.os_drop_hover_row == row_id;
                                if !same {
                                    st.os_drop_hover_row = row_id;
                                    st.os_drop_hover_since = Some(Instant::now());
                                    st.os_drop_hover_done_row = -2;
                                } else if st.os_drop_hover_done_row != row_id {
                                    if let Some(since) = st.os_drop_hover_since {
                                        if since.elapsed() >= Duration::from_millis(550) {
                                            st.os_drop_hover_done_row = row_id;
                                            if !expanded {
                                                let flat = !st.sessions[idx].file_view_tree;
                                                expand_action = Some((idx, hd.clone(), flat));
                                            }
                                        }
                                    }
                                }
                                let done = st.os_drop_hover_done_row == row_id;
                                hint.push_str(if done {
                                    "（目录已展开）"
                                } else {
                                    "（悬停约 550ms 展开目录）"
                                });
                            } else {
                                st.os_drop_hover_row = -2;
                                st.os_drop_hover_since = None;
                                st.os_drop_hover_done_row = -2;
                            }
                        }
                        Err(reason) => {
                            hint = reason;
                            st.os_drop_target_dir.clear();
                            st.os_drop_in_panel = false;
                            st.os_drop_hover_row = -2;
                            st.os_drop_hover_since = None;
                            st.os_drop_hover_done_row = -2;
                        }
                    }
                }
                Some(_) => hint = "当前会话不支持拖入文件".to_string(),
            }
        } else {
            // 保留刚落下的目标信息供 handle_os_dropped_paths 使用；处理完后下一轮再清空。
            if st.pending_os_drop.is_empty() {
                st.os_drop_target_row = -2;
                st.os_drop_target_dir.clear();
                st.os_drop_hover_row = -2;
                st.os_drop_hover_since = None;
                st.os_drop_hover_done_row = -2;
                st.os_drop_in_panel = false;
            }
        }
        st.os_drop_target_row = drag_row;
        if let Some((idx, path, flat)) = expand_action {
            if flat {
                load_dir_for_index(ui, &mut st, idx, Some(path));
            } else {
                toggle_tree_expand(ui, &mut st, idx, &path);
            }
        }
        (
            st.os_drag_active,
            target,
            hint,
            drag_row,
            std::mem::take(&mut st.pending_os_drop),
        )
    };
    if ui.get_os_drag_active() != active {
        ui.set_os_drag_active(active);
    }
    if ui.get_os_drag_target() != target {
        ui.set_os_drag_target(target);
    }
    if ui.get_os_drag_row() != drag_row {
        ui.set_os_drag_row(drag_row);
    }
    if ui.get_os_drag_hint() != hint {
        ui.set_os_drag_hint(hint.into());
    }
    pending
}
/// Drain backend events on the UI thread and update the Slint projections.
/// Returns true when at least one event was processed.
pub fn process_backend_events(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> bool {
    let pending_drop = sync_os_drag_state(ui, inner);
    if !pending_drop.is_empty() {
        handle_os_dropped_paths(ui, inner, pending_drop);
    }
    {
        let due = {
            let st = inner.borrow();
            st.recording_enabled
                && st
                    .recording_status_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        };
        if due {
            let mut st = inner.borrow_mut();
            refresh_recording_ui(ui, &mut st);
            st.recording_status_at = Some(Instant::now());
        }
    }
    if !CLIPBOARD_POLL_DISABLED.with(|c| c.get()) {
        let mut st = inner.borrow_mut();
        crate::graphics::maybe_poll_rdp_clipboard(&mut st);
    }
    {
        let mut st = inner.borrow_mut();
        if let Some((_, at)) = st.server_mod_confirming {
            if at.elapsed() >= Duration::from_secs(3) {
                st.server_mod_confirming = None;
                ui.set_sm_confirming("".into());
            }
        }
    }
    let toast_bus = inner.borrow().toast_gen.clone();
    toast_bus.expire(ui);
    let events = {
        let st = inner.borrow();
        st.backend.drain_events()
    };
    let mut errors: Vec<String> = Vec::new();
    let mut toasts: Vec<String> = Vec::new();
    let tray_events = crate::tray::take_events();

    // 独立窗口拥有自己的会话：把属于它们的 UI 事件转投到各自队列，主窗口只处理剩余事件。
    let mut main_events: Vec<UiEvent> = Vec::with_capacity(events.len());
    for ev in events {
        if !route_event_to_detached(&ev, inner) {
            main_events.push(ev);
        }
    }

    let toast_gen_ref;
    let processed = !main_events.is_empty() || !tray_events.is_empty();
    let gfx_changed;
    let mut action_toasts: Vec<PendingActionToast> = Vec::new();
    {
        let mut st = inner.borrow_mut();
        toast_gen_ref = st.toast_gen.clone();
        let mut need_home = false;
        let mut need_ws = false;
        for ev in main_events {
            handle_ui_event(ui, &mut st, ev, &mut toasts, &mut need_home, &mut need_ws);
        }
        action_toasts.append(&mut st.pending_action_toasts);
        let now = Instant::now();
        let due_tabs: Vec<i32> = st
            .sessions
            .iter()
            .filter(|s| {
                s.reconnect_token == 0
                    && s.phase != Phase::Ready
                    && s.reconnect_due.is_some_and(|due| due <= now)
            })
            .map(|s| s.id)
            .collect();
        for tab_id in due_tabs {
            if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
                st.sessions[idx].reconnect_due = None;
                start_reconnect_attempt(ui, &mut st, idx);
                need_ws = true;
            }
        }
        toasts.append(&mut st.pending_zmodem_notices);
        if st.terminal_dirty {
            st.terminal_dirty = false;
        }
        if need_home {
            reload_home(ui, &mut st);
        }
        // Transfer center polling (~350 ms) while visible; file row/status bar
        // progress refreshes on a 200 ms throttle so progress storms don't stall UI.
        let panel4 = st.page == 1
            && st
                .active_index()
                .is_some_and(|i| st.sessions[i].right_panel == 4);
        let should_poll_transfers = (panel4
            && (st.transfers_dirty
                || st.transfers_last_poll.elapsed() >= Duration::from_millis(350)))
            || (st.page == 1
                && st.transfers_dirty
                && st.transfers_last_ui.elapsed() >= Duration::from_millis(200));
        if should_poll_transfers {
            refresh_transfers(&mut st);
            push_transfers_ui(ui, &st);
            st.transfers_last_ui = Instant::now();
            need_ws = true;
        }
        if need_ws {
            push_workspace(ui, &mut st);
        }
        let panel3 = st.page == 1
            && st.active_index().is_some_and(|i| {
                st.sessions[i].right_panel == 3 && st.sessions[i].protocol == Protocol::Ssh
            });
        if panel3
            && (st.forwards_dirty || st.forwards_last_poll.elapsed() >= Duration::from_millis(500))
        {
            if let Some(idx) = st.active_index() {
                refresh_forwards_for_session(&mut st, idx);
            }
            st.forwards_dirty = false;
            st.forwards_last_poll = Instant::now();
            push_forwards_ui(ui, &st);
        }
        // Always tick the terminal state: feeds are already applied, this refreshes the
        // active view once, drains DSR/resize/key events to the service and presents
        // only when something changed.
        terminal::tick(ui, &mut st);
        if st.tabs_dirty {
            st.tabs_dirty = false;
            push_workspace(ui, &mut st);
        }
        // Graphics frame inbox → FrameSurface → Slint Image (active visible session only).
        gfx_changed = crate::graphics::pump_packets(&mut st);
        crate::graphics::sync(ui, &mut st);
        if let Some(e) = flush_due_prefs(&mut st) {
            errors.push(e);
        }
        flush_due_window_state(ui, &mut st);
        // 关闭标签的 8 秒撤销窗口到期后真正关闭服务会话。
        expire_closed_tabs(&mut st);
    }
    // 右键菜单等延后动作：在释放 Inner 借用后通过既有 Slint 回调重放。
    let pending_action = inner.borrow_mut().pending_ui_action.take();
    if let Some(action) = pending_action {
        action(ui);
    }
    // 独立窗口也按同一 20 ms 节奏消费自己的事件队列并刷新终端/图形。
    let applied_broadcast = {
        let mut st = inner.borrow_mut();
        apply_settings_broadcast(ui, &mut st)
    };
    let detached_changed = pump_detached_windows() || applied_broadcast;
    let processed = processed || gfx_changed || detached_changed;
    let toast_gen = toast_gen_ref;
    for t in toasts {
        notify(ui, &toast_gen, t);
    }
    for a in action_toasts {
        toast_gen.push(
            ui,
            a.text,
            0,
            a.action_label,
            a.action_kind,
            a.ttl_ms,
        );
    }
    for e in errors {
        notify(ui, &toast_gen, e);
    }
    let mut tray_show = false;
    let mut tray_quit = false;
    for ev in tray_events {
        match ev {
            crate::tray::TrayEvent::Show => tray_show = true,
            crate::tray::TrayEvent::Quit => tray_quit = true,
        }
    }
    if tray_show {
        let _ = ui.show();
        ui.window().set_minimized(false);
    }
    if tray_quit {
        let mut st = inner.borrow_mut();
        request_quit(ui, &mut st);
    }
    processed
}

/// Start the 20 ms UI pump timer (returns the timer; keep it alive in `main`).
pub fn start_ui_pump(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> Timer {
    let timer = Timer::default();
    let weak = ui.as_weak();
    let inner = inner.clone();
    timer.start(TimerMode::Repeated, Duration::from_millis(20), move || {
        if let Some(ui) = weak.upgrade() {
            process_backend_events(&ui, &inner);
        }
    });
    timer
}

// ── sessions ──────────────────────────────────────────────────────────────

// ── split panes / pane layout persistence ────────────────────────────────

fn pane_profile_key(s: &Session) -> String {
    let raw = s.service_profile_id.trim();
    if !raw.is_empty() {
        raw.to_string()
    } else if s.protocol == Protocol::Local {
        "local".to_string()
    } else {
        String::new()
    }
}

fn alloc_pane_id(st: &mut Inner) -> i32 {
    st.next_pane_id += 1;
    st.next_pane_id
}

fn ensure_primary_pane_tree(st: &mut Inner, idx: usize) {
    let Some(s) = st.sessions.get(idx) else {
        return;
    };
    if s.pane_secondary || s.panes.is_some() {
        return;
    }
    let sid = s.id;
    let leaf = alloc_pane_id(st);
    st.sessions[idx].panes = Some(PaneState {
        root: PaneNode::leaf(leaf, Some(sid)),
        active_leaf: leaf,
    });
}

fn leaf_at_slot(st: &Inner, slot: usize) -> Option<i32> {
    st.visible_leaf_bindings().get(slot).map(|(id, _)| *id)
}

fn leaf_session_protocol(st: &Inner, leaf_id: i32) -> Option<Protocol> {
    let (_, sess_idx) = st.leaf_binding_by_id(leaf_id)?;
    let idx = sess_idx?;
    st.sessions.get(idx).map(|s| s.protocol)
}

fn leaf_is_graphics(st: &Inner, leaf_id: i32) -> bool {
    leaf_session_protocol(st, leaf_id).is_some_and(|p| matches!(p, Protocol::Rdp | Protocol::Vnc))
}

fn remove_pane_template_key(st: &mut Inner, key: &str) {
    if key.is_empty() {
        return;
    }
    if st.prefs.pane_layout.by_profile.remove(key).is_some() {
        mark_prefs_dirty(st);
    }
}

fn sync_pane_template_prefs(st: &mut Inner, idx: usize) {
    let Some(s) = st.sessions.get(idx) else {
        return;
    };
    if s.pane_secondary || s.detached_window.is_some() {
        return;
    }
    let key = pane_profile_key(s);
    if key.is_empty() {
        return;
    }
    let desired = s
        .panes
        .as_ref()
        .and_then(|p| p.root.is_split().then(|| p.root.to_template()));
    let changed = match (&desired, st.prefs.pane_layout.by_profile.get(&key)) {
        (Some(t), Some(cur)) => cur != t,
        (Some(_), None) | (None, Some(_)) => true,
        (None, None) => false,
    };
    if !changed {
        return;
    }
    match desired {
        Some(tpl) => {
            st.prefs.pane_layout.by_profile.insert(key, tpl);
        }
        None => {
            st.prefs.pane_layout.by_profile.remove(&key);
        }
    }
    mark_prefs_dirty(st);
}

/// Restore a persisted recursive `PaneTemplate` for a newly opened top-level
/// tab: first leaf binds the primary session, all other leaves start empty;
/// invalid / too-deep templates are discarded; >4 leaves are capped safely.
fn apply_pane_template_for_new_session(st: &mut Inner, idx: usize) {
    let Some(s) = st.sessions.get(idx) else {
        return;
    };
    if s.pane_secondary || s.detached_window.is_some() || s.pane_template_checked {
        return;
    }
    st.sessions[idx].pane_template_checked = true;
    ensure_primary_pane_tree(st, idx);
    let key = pane_profile_key(&st.sessions[idx]);
    if key.is_empty() {
        return;
    }
    let has_other = st.sessions.iter().enumerate().any(|(i, other)| {
        i != idx
            && !other.pane_secondary
            && other.detached_window.is_none()
            && pane_profile_key(other) == key
    });
    if has_other {
        return;
    }
    let Some(tpl) = st.prefs.pane_layout.by_profile.get(&key).cloned() else {
        return;
    };
    if tpl.validate().is_err() {
        remove_pane_template_key(st, &key);
        return;
    }
    match tpl {
        PaneTemplate::Leaf => {
            remove_pane_template_key(st, &key);
        }
        PaneTemplate::Split { .. } => {
            let primary_sid = st.sessions[idx].id;
            let mut next = st.next_pane_id;
            let root = PaneNode::from_template(&tpl, primary_sid, &mut next);
            st.next_pane_id = next;
            let active_leaf = root.first_leaf_id();
            st.sessions[idx].panes = Some(PaneState { root, active_leaf });
        }
    }
}

fn sync_service_active_session(st: &mut Inner) {
    let sid = st
        .active_pane_index()
        .and_then(|i| st.sessions[i].service_sid.clone());
    st.backend.spawn_set_active(sid);
}

/// Update the focused leaf of the active tab. Returns true when changed.
fn set_active_leaf_state(st: &mut Inner, leaf_id: i32) -> bool {
    let Some(idx) = st.active_index() else {
        return false;
    };
    let Some(panes) = st.sessions[idx].panes.as_mut() else {
        return false;
    };
    if !panes.root.contains_leaf(leaf_id) || panes.active_leaf == leaf_id {
        return false;
    }
    panes.active_leaf = leaf_id;
    terminal::on_active_pane_switched(st);
    sync_service_active_session(st);
    true
}

fn register_cancelled_pending(st: &mut Inner, s: &Session) {
    if s.service_sid.is_some() || s.pending_token.is_none() {
        return;
    }
    let profile_id = Some(s.service_profile_id.clone());
    if st
        .cancelled_pending
        .iter()
        .any(|c| c.profile_id == profile_id && c.protocol == s.protocol)
    {
        return;
    }
    st.cancelled_pending.push(CancelledPending {
        profile_id,
        protocol: s.protocol,
    });
}

fn detach_and_close_session(st: &mut Inner, s: &Session) {
    detach_and_close_session_with(st, s, true);
}

fn detach_and_close_session_with(st: &mut Inner, s: &Session, register_pending: bool) {
    if let Some(term) = &s.terminal {
        term.borrow_mut().detach();
    }
    crate::graphics::on_tab_closed(st, s.service_sid.as_deref());
    if let Some(sid) = &s.service_sid {
        st.backend.spawn_close_session(sid.clone());
    } else if register_pending && s.phase == Phase::Connecting {
        register_cancelled_pending(st, s);
    }
    terminal::on_session_removed(st, s.id);
}

/// Split the currently focused leaf (new recursive UI / command palette).
fn split_active_leaf(ui: &AppWindow, st: &mut Inner, direction_code: i32) -> bool {
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再分屏");
        return false;
    };
    ensure_primary_pane_tree(st, idx);
    if st.sessions[idx].graphics() {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）仅支持单窗格；终端会话可分屏",
        );
        return false;
    }
    let Some(panes) = st.sessions[idx].panes.clone() else {
        return false;
    };
    let leaf_id = if panes.root.contains_leaf(panes.active_leaf) {
        panes.active_leaf
    } else {
        panes.root.first_leaf_id()
    };
    split_leaf_by_id(ui, st, leaf_id, direction_code)
}

fn split_leaf_by_id(ui: &AppWindow, st: &mut Inner, leaf_id: i32, direction_code: i32) -> bool {
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再分屏");
        return false;
    };
    ensure_primary_pane_tree(st, idx);
    if st.sessions[idx].graphics() {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）仅支持单窗格；终端会话可分屏",
        );
        return false;
    }
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return false;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return false;
    }
    if leaf_is_graphics(st, leaf_id) {
        notify(
            ui,
            &st.toast_gen,
            "图形会话窗格（RDP/VNC）不可再拆分，仅终端窗格可分屏",
        );
        return false;
    }
    let count = panes.root.leaf_count();
    if count >= MAX_PANES {
        notify(
            ui,
            &st.toast_gen,
            format!("最多支持 {MAX_PANES} 个终端窗格，请先关闭一个窗格"),
        );
        return false;
    }
    let dir = SplitDirection::from_code(direction_code);
    let new_leaf = alloc_pane_id(st);
    let new_split = alloc_pane_id(st);
    let res = {
        let p = st.sessions[idx].panes.as_mut().unwrap();
        p.root.split_leaf(leaf_id, dir, new_leaf, new_split, 0.5)
    };
    if let Err(e) = res {
        notify(ui, &st.toast_gen, e);
        return false;
    }
    let active_changed = {
        let p = st.sessions[idx].panes.as_mut().unwrap();
        let old = p.active_leaf;
        p.active_leaf = leaf_id;
        old != leaf_id
    };
    st.sessions[idx].pane_template_checked = true;
    if active_changed {
        terminal::on_active_pane_switched(st);
        sync_service_active_session(st);
    }
    sync_pane_template_prefs(st, idx);
    terminal::request_focus(st);
    push_workspace(ui, st);
    notify(
        ui,
        &st.toast_gen,
        format!(
            "已拆分{}：新窗格为空，请选择已打开会话或新建终端",
            dir.label()
        ),
    );
    true
}

/// Legacy `pane-split(direction)` callback: single leaf splits; root 2-leaf
/// split changes direction while preserving bindings/ratio (old selftest API).
fn split_active_pane(ui: &AppWindow, st: &mut Inner, direction_code: i32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, idx);
    if st.sessions[idx].graphics() {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）仅支持单窗格；终端会话可分屏",
        );
        return;
    }
    let Some(panes) = st.sessions[idx].panes.clone() else {
        return;
    };
    let count = panes.root.leaf_count();
    if count == 1 {
        let leaf = panes.root.first_leaf_id();
        split_leaf_by_id(ui, st, leaf, direction_code);
        return;
    }
    let dir = SplitDirection::from_code(direction_code);
    if count == 2 && panes.root.is_split() {
        let mut changed = false;
        if let Some(p) = st.sessions[idx].panes.as_mut() {
            if let PaneNode::Split { direction, .. } = &mut p.root {
                if *direction != dir {
                    *direction = dir;
                    changed = true;
                }
            }
        }
        if changed {
            st.sessions[idx].pane_template_checked = true;
            sync_pane_template_prefs(st, idx);
            terminal::request_focus(st);
            push_workspace(ui, st);
            notify(ui, &st.toast_gen, format!("已切换为{}", dir.label()));
        }
        return;
    }
    let leaf = if panes.root.contains_leaf(panes.active_leaf) {
        panes.active_leaf
    } else {
        panes.root.first_leaf_id()
    };
    split_leaf_by_id(ui, st, leaf, direction_code);
}

fn focus_leaf_callback(ui: &AppWindow, st: &mut Inner, leaf_id: i32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let exists = st.sessions[idx]
        .panes
        .as_ref()
        .is_some_and(|p| p.root.contains_leaf(leaf_id));
    if !exists {
        return;
    }
    let changed = set_active_leaf_state(st, leaf_id);
    terminal::request_focus(st);
    if changed {
        push_workspace(ui, st);
    } else {
        terminal::tick(ui, st);
    }
}

fn focus_pane_callback(ui: &AppWindow, st: &mut Inner, pane: i32) {
    let slot = pane.max(0) as usize;
    if let Some(leaf_id) = leaf_at_slot(st, slot) {
        focus_leaf_callback(ui, st, leaf_id);
    }
}

fn new_local_in_leaf(ui: &AppWindow, st: &mut Inner, leaf_id: i32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, idx);
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return;
    }
    if panes.root.leaf_binding(leaf_id).flatten().is_some() {
        notify(ui, &st.toast_gen, "该窗格已有会话，请先移出或关闭");
        return;
    }
    let local = st
        .model
        .connections
        .iter()
        .find(|c| c.protocol == Protocol::Local)
        .cloned();
    st.next_tab_id += 1;
    let sec_id = st.next_tab_id;
    let token = st.backend.next_token();
    let mut s = new_local_pending(sec_id, token, local.as_ref());
    s.pane_secondary = true;
    s.panes = None;
    s.pane_template_checked = true;
    st.sessions.push(s);
    if let Some(p) = st.sessions[idx].panes.as_mut() {
        p.root.set_leaf_binding(leaf_id, Some(sec_id));
        p.active_leaf = leaf_id;
    }
    st.sessions[idx].pane_template_checked = true;
    sync_pane_template_prefs(st, idx);
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    st.backend.spawn_new_local(token);
}

fn new_local_in_secondary_pane(ui: &AppWindow, st: &mut Inner) {
    if let Some(leaf_id) = leaf_at_slot(st, 1) {
        new_local_in_leaf(ui, st, leaf_id);
    }
}

fn connect_profile_in_leaf(ui: &AppWindow, st: &mut Inner, leaf_id: i32, profile_ui_id: i32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, idx);
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return;
    }
    if panes.root.leaf_binding(leaf_id).flatten().is_some() {
        notify(ui, &st.toast_gen, "该窗格已有会话，请先移出或关闭");
        return;
    }
    let Some(conn) = st.model.find(profile_ui_id).cloned() else {
        notify(ui, &st.toast_gen, "找不到所选连接配置");
        return;
    };
    if matches!(conn.protocol, Protocol::Rdp | Protocol::Vnc) {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）仅支持单窗格，请从首页在新标签中打开",
        );
        return;
    }
    st.next_tab_id += 1;
    let sid = st.next_tab_id;
    let token = st.backend.next_token();
    let service_id = conn.service_id.clone();
    let mut s = new_session_from_conn(sid, token, &conn);
    s.smb_wmi = profile_smb_wmi(&st.backend, &conn.service_id);
    s.pane_secondary = true;
    s.panes = None;
    s.pane_template_checked = true;
    st.sessions.push(s);
    if let Some(p) = st.sessions[idx].panes.as_mut() {
        p.root.set_leaf_binding(leaf_id, Some(sid));
        p.active_leaf = leaf_id;
    }
    st.sessions[idx].pane_template_checked = true;
    sync_pane_template_prefs(st, idx);
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    st.backend.spawn_connect(token, service_id);
}

fn move_session_into_leaf(ui: &AppWindow, st: &mut Inner, leaf_id: i32, source_id: i32) {
    let primary_id = st.active_sid;
    if primary_id < 0 {
        return;
    }
    let Some(primary_idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, primary_idx);
    let Some(panes) = st.sessions[primary_idx].panes.as_ref() else {
        return;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return;
    }
    if panes.root.leaf_binding(leaf_id).flatten().is_some() {
        notify(ui, &st.toast_gen, "该窗格已有会话，请先移出或关闭");
        return;
    }
    if source_id == primary_id {
        return;
    }
    let Some(src_idx) = st
        .sessions
        .iter()
        .position(|s| s.id == source_id && !s.pane_secondary && s.detached_window.is_none())
    else {
        return;
    };
    if st.sessions[src_idx].graphics() {
        notify(
            ui,
            &st.toast_gen,
            "图形会话（RDP/VNC）暂不支持移入分屏窗格，仅终端会话可分屏",
        );
        return;
    }
    let src_leaf_count = st.sessions[src_idx]
        .panes
        .as_ref()
        .map(|p| p.root.leaf_count())
        .unwrap_or(1);
    if src_leaf_count > 1 {
        notify(
            ui,
            &st.toast_gen,
            "仅支持移入单叶标签会话，请先关闭该标签的分屏窗格",
        );
        return;
    }
    let source_name = st.sessions[src_idx].name.clone();
    let source_key = pane_profile_key(&st.sessions[src_idx]);
    let target_key = pane_profile_key(&st.sessions[primary_idx]);
    st.sessions[src_idx].panes = None;
    st.sessions[src_idx].pane_secondary = true;
    st.sessions[src_idx].pane_template_checked = true;
    if let Some(p) = st.sessions[primary_idx].panes.as_mut() {
        p.root.set_leaf_binding(leaf_id, Some(source_id));
        p.active_leaf = leaf_id;
    }
    st.sessions[primary_idx].pane_template_checked = true;
    if !source_key.is_empty() && source_key != target_key {
        remove_pane_template_key(st, &source_key);
    }
    sync_pane_template_prefs(st, primary_idx);
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    push_home(ui, st);
    notify(
        ui,
        &st.toast_gen,
        format!("已将标签「{source_name}」移入窗格"),
    );
}

fn close_leaf_and_cleanup(ui: &AppWindow, st: &mut Inner, leaf_id: i32) {
    let Some(top_idx) = st.active_index() else {
        return;
    };
    let top_id = st.sessions[top_idx].id;
    ensure_primary_pane_tree(st, top_idx);
    let Some(panes) = st.sessions[top_idx].panes.clone() else {
        return;
    };
    if !panes.root.contains_leaf(leaf_id) {
        return;
    }
    if panes.root.leaf_count() <= 1 {
        close_tab(ui, st, top_id);
        return;
    }
    let mut probe = panes.root.clone();
    let removal = probe.remove_leaf(leaf_id);
    if !removal.removed {
        return;
    }
    let Some(new_root) = removal.node else {
        close_tab(ui, st, top_id);
        return;
    };
    let new_active = if panes.active_leaf != leaf_id && new_root.contains_leaf(panes.active_leaf) {
        panes.active_leaf
    } else {
        removal
            .neighbor_leaf
            .filter(|id| new_root.contains_leaf(*id))
            .unwrap_or_else(|| new_root.first_leaf_id())
    };
    let old_key = pane_profile_key(&st.sessions[top_idx]);
    terminal::on_leaf_removed(st, leaf_id);

    if removal.removed_sid == Some(top_id) {
        let promote_leaf = if matches!(new_root.leaf_binding(new_active), Some(Some(_))) {
            Some(new_active)
        } else {
            new_root
                .ordered_leaves()
                .into_iter()
                .find(|(_, sid)| sid.is_some())
                .map(|(id, _)| id)
        };
        let Some(promote_leaf) = promote_leaf else {
            close_tab(ui, st, top_id);
            return;
        };
        let Some(promote_id) = new_root.leaf_binding(promote_leaf).flatten() else {
            close_tab(ui, st, top_id);
            return;
        };
        if let Some(pos) = st
            .sessions
            .iter()
            .position(|s| s.id == top_id && !s.pane_secondary)
        {
            let old = st.sessions.remove(pos);
            if st.file_editor.as_ref().and_then(|e| e.tab_id) == Some(old.id) {
                st.file_editor = None;
                st.file_editor_open = false;
                push_file_editor(ui, st);
            }
            detach_and_close_session(st, &old);
        }
        let Some(new_pos) = st.sessions.iter().position(|s| s.id == promote_id) else {
            return;
        };
        let promoted_key = pane_profile_key(&st.sessions[new_pos]);
        st.sessions[new_pos].pane_secondary = false;
        st.sessions[new_pos].panes = Some(PaneState {
            root: new_root,
            active_leaf: new_active,
        });
        st.sessions[new_pos].pane_template_checked = true;
        st.active_sid = promote_id;
        remove_pane_template_key(st, &old_key);
        if promoted_key != old_key {
            remove_pane_template_key(st, &promoted_key);
        }
        sync_pane_template_prefs(st, new_pos);
        terminal::on_active_pane_switched(st);
        terminal::request_focus(st);
        sync_service_active_session(st);
        push_workspace(ui, st);
        notify(ui, &st.toast_gen, "已关闭主窗格，剩余窗格提升为主窗格");
        return;
    }

    if let Some(rid) = removal.removed_sid {
        if let Some(pos) = st.sessions.iter().position(|s| s.id == rid) {
            let removed = st.sessions.remove(pos);
            if st.file_editor.as_ref().and_then(|e| e.tab_id) == Some(rid) {
                st.file_editor = None;
                st.file_editor_open = false;
                push_file_editor(ui, st);
            }
            let removed_key = pane_profile_key(&removed);
            detach_and_close_session(st, &removed);
            if !removed_key.is_empty() && removed_key != old_key {
                remove_pane_template_key(st, &removed_key);
            }
        }
    }
    if let Some(ti) = st
        .sessions
        .iter()
        .position(|s| s.id == top_id && !s.pane_secondary)
    {
        if let Some(p) = st.sessions[ti].panes.as_mut() {
            p.root = new_root;
            p.active_leaf = new_active;
        }
        st.sessions[ti].pane_template_checked = true;
        sync_pane_template_prefs(st, ti);
    }
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    notify(ui, &st.toast_gen, "已关闭窗格");
}

fn pick_next_top_tab(st: &Inner, after: i32) -> Option<i32> {
    st.sessions
        .iter()
        .filter(|s| !s.pane_secondary && s.detached_window.is_none() && s.id != after)
        .map(|s| s.id)
        .next_back()
}

/// 把绑定到 `leaf_id` 的终端会话从当前标签窗格树和 `st.sessions` 中取出，
/// 交给独立窗口接管；**不会关闭**真实的服务会话。
/// 成功返回被移出的会话，窗格不存在时返回 `None`。
fn extract_leaf_session_for_detach(
    ui: &AppWindow,
    st: &mut Inner,
    top_idx: usize,
    leaf_id: i32,
) -> Option<Session> {
    let top_id = st.sessions.get(top_idx)?.id;
    let panes = st.sessions[top_idx].panes.clone()?;

    // ── 单叶标签：整标签一起移出 ───────────────────────────────────────────
    if panes.root.leaf_count() <= 1 {
        let idx = st
            .sessions
            .iter()
            .position(|s| s.id == top_id && !s.pane_secondary)?;
        let moved = st.sessions.remove(idx);
        let key = pane_profile_key(&moved);
        if !key.is_empty() {
            remove_pane_template_key(st, &key);
        }
        handoff_moved_session(ui, st, &moved);
        terminal::on_leaf_removed(st, leaf_id);
        let was_active = st.active_sid == top_id;
        if was_active {
            let next = pick_next_top_tab(st, top_id);
            st.active_sid = next.unwrap_or(-1);
            if st.top_level_session_count() == 0 {
                st.page = 0;
                terminal::clear_focus(st);
            } else {
                terminal::on_active_pane_switched(st);
                terminal::request_focus(st);
                sync_service_active_session(st);
            }
        }
        if st.top_level_session_count() == 0 {
            st.backend.spawn_set_active(None);
        }
        push_workspace(ui, st);
        push_home(ui, st);
        return Some(moved);
    }

    // ── 多叶窗格树：移除目标叶并塌缩父节点 ────────────────────────────────
    let mut probe = panes.root.clone();
    let removal = probe.remove_leaf(leaf_id);
    if !removal.removed {
        return None;
    }
    let new_root = removal.node?;
    let new_active = if panes.active_leaf != leaf_id && new_root.contains_leaf(panes.active_leaf) {
        panes.active_leaf
    } else {
        removal
            .neighbor_leaf
            .filter(|id| new_root.contains_leaf(*id))
            .unwrap_or_else(|| new_root.first_leaf_id())
    };
    let old_key = pane_profile_key(&st.sessions[top_idx]);
    terminal::on_leaf_removed(st, leaf_id);

    // ── 被移出的是标签主会话：提升相邻已绑定窗格为新主标签 ────────────────
    if removal.removed_sid == Some(top_id) {
        let promote_leaf = if matches!(new_root.leaf_binding(new_active), Some(Some(_))) {
            Some(new_active)
        } else {
            new_root
                .ordered_leaves()
                .into_iter()
                .find(|(_, sid)| sid.is_some())
                .map(|(id, _)| id)
        };
        let promote_sid = promote_leaf.and_then(|lid| new_root.leaf_binding(lid).flatten());
        let moved_pos = st
            .sessions
            .iter()
            .position(|s| s.id == top_id && !s.pane_secondary)?;
        let moved = st.sessions.remove(moved_pos);
        handoff_moved_session(ui, st, &moved);
        let was_active = st.active_sid == top_id;
        remove_pane_template_key(st, &old_key);

        if let Some(promote_sid) = promote_sid {
            let pos = st.sessions.iter().position(|s| s.id == promote_sid)?;
            let promoted_key = pane_profile_key(&st.sessions[pos]);
            st.sessions[pos].pane_secondary = false;
            st.sessions[pos].panes = Some(PaneState {
                root: new_root,
                active_leaf: new_active,
            });
            st.sessions[pos].pane_template_checked = true;
            if promoted_key != old_key {
                remove_pane_template_key(st, &promoted_key);
            }
            sync_pane_template_prefs(st, pos);
            if was_active {
                st.active_sid = promote_sid;
                terminal::on_active_pane_switched(st);
                terminal::request_focus(st);
                sync_service_active_session(st);
            }
        } else {
            // 树上已没有任何已绑定会话：丢弃只剩空叶的标签壳。
            if was_active {
                let next = pick_next_top_tab(st, top_id);
                st.active_sid = next.unwrap_or(-1);
                if st.top_level_session_count() == 0 {
                    st.page = 0;
                    terminal::clear_focus(st);
                    st.backend.spawn_set_active(None);
                } else {
                    terminal::on_active_pane_switched(st);
                    terminal::request_focus(st);
                    sync_service_active_session(st);
                }
            }
        }
        push_workspace(ui, st);
        push_home(ui, st);
        return Some(moved);
    }

    // ── 被移出的是次级窗格会话：原标签主会话保留 ──────────────────────────
    let removed_sid = removal.removed_sid?;
    let removed_pos = st
        .sessions
        .iter()
        .position(|s| s.id == removed_sid && s.pane_secondary)
        .or_else(|| st.sessions.iter().position(|s| s.id == removed_sid))?;
    let moved = st.sessions.remove(removed_pos);
    handoff_moved_session(ui, st, &moved);
    let removed_key = pane_profile_key(&moved);
    if !removed_key.is_empty() && removed_key != old_key {
        remove_pane_template_key(st, &removed_key);
    }
    let ti = st
        .sessions
        .iter()
        .position(|s| s.id == top_id && !s.pane_secondary)?;
    if let Some(p) = st.sessions[ti].panes.as_mut() {
        p.root = new_root;
        p.active_leaf = new_active;
    }
    st.sessions[ti].pane_template_checked = true;
    sync_pane_template_prefs(st, ti);
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    push_home(ui, st);
    Some(moved)
}

/// 释放会话离开本窗口时的界面侧终端绑定与缓存，但**不关闭**服务会话。
fn handoff_moved_session(ui: &AppWindow, st: &mut Inner, s: &Session) {
    if let Some(term) = &s.terminal {
        term.borrow_mut().detach();
    }
    if let Some(sid) = &s.service_sid {
        if st.metrics_watched.as_deref() == Some(sid.as_str()) {
            let _ = st.backend.service().set_metrics_watch(sid, false);
            st.metrics_watched = None;
        }
    }
    if st.file_editor.as_ref().and_then(|e| e.tab_id) == Some(s.id) {
        st.file_editor = None;
        st.file_editor_open = false;
        push_file_editor(ui, st);
    }
    terminal::on_session_removed(st, s.id);
}

/// 把当前焦点（或指定）的真实终端窗格分离到新的顶层窗口。
fn detach_leaf_to_window(ui: &AppWindow, st: &mut Inner, leaf_id: Option<i32>) -> bool {
    let Some(top_idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再分离窗口");
        return false;
    };
    ensure_primary_pane_tree(st, top_idx);
    let Some(panes) = st.sessions[top_idx].panes.clone() else {
        return false;
    };
    let target_leaf = leaf_id.unwrap_or(panes.active_leaf);
    if !panes.root.contains_leaf(target_leaf) {
        return false;
    }
    let Some(Some(bound_sid)) = panes.root.leaf_binding(target_leaf) else {
        notify(ui, &st.toast_gen, "空窗格不能分离到新窗口");
        return false;
    };
    let Some(sess_pos) = st.sessions.iter().position(|s| s.id == bound_sid) else {
        return false;
    };
    if st.sessions[sess_pos].graphics() {
        notify(ui, &st.toast_gen, "图形会话（RDP/VNC）暂不支持分离到新窗口");
        return false;
    }
    if st.sessions[sess_pos].phase != Phase::Ready || st.sessions[sess_pos].service_sid.is_none() {
        notify(ui, &st.toast_gen, "请等待会话就绪后再分离窗口");
        return false;
    }

    // 先创建第二个 Slint 窗口再修改主窗口状态：创建失败时原标签保持不动。
    let ui2 = match AppWindow::new() {
        Ok(w) => w,
        Err(e) => {
            notify(ui, &st.toast_gen, format!("创建独立窗口失败：{e}"));
            return false;
        }
    };
    let inner2 = wire_ui(&ui2, st.backend.clone());
    let window_id = next_detached_window_id();
    ui2.window()
        .set_size(slint::LogicalSize::new(1120.0, 760.0));
    // 系统关闭请求：独立窗口默认把会话交还主窗口（合并），而不是终止会话。
    {
        let weak_close = ui2.as_weak();
        let inner_close = inner2.clone();
        ui2.window().on_close_requested(move || {
            if let Some(ui_close) = weak_close.upgrade() {
                if let Ok(mut st_close) = inner_close.try_borrow_mut() {
                    return handle_window_close_requested(&ui_close, &mut st_close);
                }
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    // Show the new window before mutating main state so a show failure leaves
    // the original pane/session untouched.
    if !HEADLESS_TEST.with(|h| h.get()) {
        if let Err(e) = ui2.show() {
            let _ = ui2.hide();
            notify(ui, &st.toast_gen, format!("显示独立窗口失败：{e}"));
            return false;
        }
    }

    let Some(moved) = extract_leaf_session_for_detach(ui, st, top_idx, target_leaf) else {
        let _ = ui2.hide();
        notify(ui, &st.toast_gen, "分离窗格失败：目标窗格已不存在");
        return false;
    };
    let moved_id = moved.id;
    let moved_name = moved.name.clone();

    {
        let mut st2 = inner2.borrow_mut();
        st2.detached_window_id = Some(window_id);
        st2.next_tab_id = st2.next_tab_id.max(moved_id + 1);
        st2.sessions.push(moved);
        let idx = st2.sessions.len() - 1;
        st2.sessions[idx].panes = None;
        st2.sessions[idx].pane_secondary = false;
        st2.sessions[idx].pane_template_checked = true;
        st2.sessions[idx].detached_window = None;
        st2.active_sid = moved_id;
        st2.page = 1;
        ensure_primary_pane_tree(&mut st2, idx);
        if let Some(term) = st2.sessions[idx].terminal.clone() {
            terminal::adopt_session_clipboard(&st2, &term);
        }
        push_home(&ui2, &st2);
        push_workspace(&ui2, &mut st2);
    }

    let weak = ui2.as_weak();
    DETACHED_WINDOWS.with(|reg| {
        reg.borrow_mut().push(DetachedWindowEntry {
            id: window_id,
            ui: ui2,
            weak,
            inner: inner2,
            events: VecDeque::new(),
            closing: false,
        });
    });
    notify(
        ui,
        &st.toast_gen,
        format!("已将「{moved_name}」分离到新窗口"),
    );
    true
}

/// 关闭单个独立顶层窗口，并回收它持有的服务会话。
fn close_detached_window(ui: &AppWindow, st: &mut Inner, window_id: i32) {
    let sids = collect_sids(st);
    for session in &st.sessions {
        if let Some(term) = &session.terminal {
            term.borrow_mut().detach();
        }
    }
    terminal::shutdown(st);
    for sid in sids {
        st.backend.spawn_close_session(sid);
    }
    st.sessions.clear();
    st.active_sid = -1;
    st.page = 0;
    st.detached_window_id = None;
    let _ = ui.hide();
    DETACHED_WINDOWS.with(|reg| {
        if let Some(entry) = reg.borrow_mut().iter_mut().find(|e| e.id == window_id) {
            entry.closing = true;
            entry.events.clear();
        }
    });
}

/// 退出应用时关闭并隐藏所有独立窗口，返回它们仍需由服务关闭的会话 sid。
fn shutdown_detached_sessions() -> Vec<String> {
    let mut sids = Vec::new();
    DETACHED_WINDOWS.with(|reg| {
        let mut reg = reg.borrow_mut();
        for entry in reg.iter_mut().filter(|e| !e.closing) {
            if let Ok(mut dst) = entry.inner.try_borrow_mut() {
                sids.extend(collect_sids(&dst));
                terminal::shutdown(&mut dst);
                dst.sessions.clear();
                dst.active_sid = -1;
                dst.page = 0;
                dst.detached_window_id = None;
            }
            entry.closing = true;
            entry.events.clear();
            let _ = entry.ui.hide();
        }
    });
    sids
}

/// 截图预览专用：把当前标签焦点窗格分离到独立窗口。
pub fn detach_preview_leaf(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> bool {
    let mut st = inner.borrow_mut();
    detach_leaf_to_window(ui, &mut st, None)
}

/// 把独立窗口里的全部标签/会话合并回主窗口，作为新的顶层标签；
/// 合并时重映射本地会话 id，避免与主窗口后来新建的会话冲突。
fn merge_detached_to_main(ui2: &AppWindow, st2: &mut Inner) -> bool {
    let Some(window_id) = st2.detached_window_id else {
        return false;
    };
    let Some((main_ui, main_inner)) = with_main_window(|ui, inner| (ui.as_weak(), inner.clone()))
    else {
        return false;
    };
    let Some(main_ui) = main_ui.upgrade() else {
        return false;
    };

    let mut main_st = main_inner.borrow_mut();
    let mut imported_active: Option<i32> = None;
    let mut moved_count = 0usize;

    let top_ids: Vec<i32> = st2
        .sessions
        .iter()
        .filter(|s| !s.pane_secondary)
        .map(|s| s.id)
        .collect();
    for old_top in top_ids {
        let Some(pos) = st2
            .sessions
            .iter()
            .position(|s| s.id == old_top && !s.pane_secondary)
        else {
            continue;
        };
        let mut old_ids = vec![old_top];
        if let Some(p) = st2.sessions[pos].panes.as_ref() {
            for sid in p.root.session_ids() {
                if !old_ids.contains(&sid) {
                    old_ids.push(sid);
                }
            }
        }
        // 在主窗口分配新的本地会话 id，防止与独立窗口自增 id 撞号。
        let mut map: HashMap<i32, i32> = HashMap::new();
        for old in &old_ids {
            main_st.next_tab_id += 1;
            map.insert(*old, main_st.next_tab_id);
        }
        for old in &old_ids {
            let Some(spos) = st2.sessions.iter().position(|s| s.id == *old) else {
                continue;
            };
            let mut sess = st2.sessions.remove(spos);
            let new_id = map[old];
            sess.id = new_id;
            sess.pane_secondary = *old != old_top;
            sess.detached_window = None;
            if let Some(p) = sess.panes.as_mut() {
                p.root.remap_sessions(&map);
                main_st.next_pane_id = main_st.next_pane_id.max(p.root.max_node_id());
            }
            if let Some(term) = &sess.terminal {
                term.borrow_mut().detach();
                terminal::adopt_session_clipboard(&main_st, term);
            }
            terminal::on_session_removed(st2, *old);
            if *old == old_top {
                imported_active = Some(new_id);
            }
            main_st.sessions.push(sess);
            moved_count += 1;
        }
    }

    st2.sessions.clear();
    st2.active_sid = -1;
    st2.page = 0;
    st2.detached_window_id = None;
    let _ = ui2.hide();
    DETACHED_WINDOWS.with(|reg| {
        if let Some(entry) = reg.borrow_mut().iter_mut().find(|e| e.id == window_id) {
            entry.closing = true;
            entry.events.clear();
        }
    });

    if moved_count > 0 {
        if let Some(active) = imported_active {
            main_st.active_sid = active;
            main_st.page = 1;
        }
        terminal::on_active_pane_switched(&mut main_st);
        terminal::request_focus(&mut main_st);
        sync_service_active_session(&mut main_st);
        push_home(&main_ui, &main_st);
        push_workspace(&main_ui, &mut main_st);
    }
    if !HEADLESS_TEST.with(|h| h.get()) {
        let _ = main_ui.show();
        main_ui.window().set_minimized(false);
    }
    true
}

/// 把属于独立窗口会话的 UI 事件转投到对应窗口队列。
/// 返回 `true` 表示该事件已由独立窗口消费，主窗口不再处理；
/// `ProfilesChanged / Error / Info` 属于广播事件，主窗口与独立窗口都会收到。
fn route_event_to_detached(ev: &UiEvent, main: &Rc<RefCell<Inner>>) -> bool {
    let broadcast = matches!(
        ev,
        UiEvent::ProfilesChanged
            | UiEvent::SessionSnapshot { .. }
            | UiEvent::Error { .. }
            | UiEvent::Info { .. }
            | UiEvent::Transfer { .. }
    );
    let owned_sid = event_primary_sid(ev);
    DETACHED_WINDOWS.with(|reg| {
        let mut reg = reg.borrow_mut();
        if broadcast {
            for det in reg.iter_mut().filter(|e| !e.closing) {
                det.events.push_back(ev.clone());
            }
            return false;
        }
        // 按服务会话 id 归属（终端输出、会话状态、指标、AI、剪贴板等）。
        if let Some(sid) = owned_sid {
            for det in reg.iter_mut().filter(|e| !e.closing) {
                let owned = det
                    .inner
                    .borrow()
                    .sessions
                    .iter()
                    .any(|s| s.service_sid.as_deref() == Some(sid.as_str()))
                    || dir_request_token_matches(&det.inner.borrow(), ev, sid.as_str());
                if owned {
                    det.events.push_back(ev.clone());
                    return true;
                }
            }
            if let UiEvent::SessionReady { profile_id, .. } = ev {
                let main_pending = main
                    .try_borrow()
                    .ok()
                    .is_some_and(|st| session_ready_pending_matches(&st, profile_id.as_deref()));
                if !main_pending {
                    for det in reg.iter_mut().filter(|e| !e.closing) {
                        let owned = det.inner.try_borrow().ok().is_some_and(|st| {
                            session_ready_pending_matches(&st, profile_id.as_deref())
                                || session_ready_cancelled_matches(&st, profile_id.as_deref())
                        });
                        if owned {
                            det.events.push_back(ev.clone());
                            return true;
                        }
                    }
                }
            }
            return false;
        }
        // 无会话 id 的事件按 token 归属：连接完成 / 异步文件任务。
        match ev {
            UiEvent::ConnectDone { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .borrow()
                        .sessions
                        .iter()
                        .any(|s| s.pending_token == Some(*token));
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::ConnectionTestDone { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| *token != 0 && st.editor_test_token == *token);
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::AgentIdentities { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| *token != 0 && st.editor_agent_token == *token);
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::AiProbeDone { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| *token != 0 && st.ai_probe_token == *token);
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::VaultDone { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let owned = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| *token != 0 && st.vault_token == *token);
                    if owned {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::SettingsAsync(inner_ev) => {
                let owned = |st: &Inner| match inner_ev {
                    SettingsAsync::McpCall { token, .. } => {
                        *token != 0 && st.extra_ui.mcp_call_token == *token
                    }
                    SettingsAsync::McpConnect { id, .. }
                    | SettingsAsync::McpDisconnect { id, .. } => st.extra_ui.mcp_busy.contains(id),
                    SettingsAsync::McpTools { id, .. } => st.extra_ui.mcp_status.contains_key(id),
                    SettingsAsync::SmbRamStatus(_) | SettingsAsync::SmbRamEnable(_) => {
                        st.smb_ram_busy
                    }
                    SettingsAsync::McpHttpApply(_) | SettingsAsync::McpHttpRotate(_) => {
                        st.extra_ui.http_busy
                    }
                    SettingsAsync::VaultChange(_) | SettingsAsync::VaultExport(_) => {
                        st.extra_ui.vault_aux_busy
                    }
                    SettingsAsync::McpStatus(_) => false,
                };
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let hit = det
                        .inner
                        .try_borrow()
                        .ok()
                        .is_some_and(|st| owned(&st));
                    if hit {
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::FileDone { token, job, .. } | UiEvent::FileContent { token, job, .. } => {
                let job_sid = file_job_service_sid(job);
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let inner = det.inner.borrow();
                    let owned = inner.pending_file_ops.contains_key(token)
                        || job_sid.as_deref().is_some_and(|sid| {
                            inner
                                .sessions
                                .iter()
                                .any(|s| s.service_sid.as_deref() == Some(sid))
                        });
                    if owned {
                        drop(inner);
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::FileInspected { token, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let inner = det.inner.borrow();
                    let owned = inner
                        .file_editor
                        .as_ref()
                        .is_some_and(|ed| ed.load_token == *token);
                    if owned {
                        drop(inner);
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            UiEvent::ReconnectDone { token, tab_id, .. } => {
                for det in reg.iter_mut().filter(|e| !e.closing) {
                    let inner = det.inner.borrow();
                    let owned = inner.sessions.iter().any(|s| {
                        s.id == *tab_id && s.reconnect_token == *token && *token != 0
                    });
                    if owned {
                        drop(inner);
                        det.events.push_back(ev.clone());
                        return true;
                    }
                }
            }
            _ => {}
        }
        false
    })
}

/// Pending-connect match used when SessionReady has no bound service_sid yet.
fn session_ready_pending_matches(st: &Inner, profile_id: Option<&str>) -> bool {
    let Some(pid) = profile_id else {
        return false;
    };
    if st.sessions.iter().any(|s| {
        s.service_sid.is_none() && s.pending_token.is_some() && s.service_profile_id == pid
    }) {
        return true;
    }
    let resolved_local = st
        .model
        .find_by_service_id(pid)
        .is_some_and(|c| c.protocol == Protocol::Local);
    resolved_local
        && st.sessions.iter().any(|s| {
            s.service_sid.is_none() && s.pending_token.is_some() && s.protocol == Protocol::Local
        })
}

/// Match a SessionReady that belongs to a pending tab already closed in this
/// window (registered cancellation), so the owning window closes it instead of
/// letting the main window resurrect it as a new tab.
fn session_ready_cancelled_matches(st: &Inner, profile_id: Option<&str>) -> bool {
    let Some(pid) = profile_id else {
        return false;
    };
    let resolved_proto = st.model.find_by_service_id(pid).map(|c| c.protocol);
    st.cancelled_pending.iter().any(|c| {
        let by_id = c
            .profile_id
            .as_deref()
            .is_some_and(|a| !a.is_empty() && a == pid);
        by_id || (c.protocol == Protocol::Local && resolved_proto == Some(Protocol::Local))
    })
}

fn event_primary_sid(ev: &UiEvent) -> Option<String> {
    match ev {
        UiEvent::SessionReady { session_id, .. }
        | UiEvent::SessionState { session_id, .. }
        | UiEvent::AuthReport { session_id, .. }
        | UiEvent::TerminalOutput { session_id, .. }
        | UiEvent::ShellCwd { session_id, .. }
        | UiEvent::DirListFailed { session_id, .. }
        | UiEvent::SudoState { session_id, .. }
        | UiEvent::RdpClipboard { session_id, .. }
        | UiEvent::RdpFiles { session_id, .. } => Some(session_id.clone()),
        UiEvent::DirListing { session_id, .. } => session_id.clone(),
        UiEvent::Metrics { sid, .. } => Some(sid.clone()),
        UiEvent::AiThinking {
            session_id: Some(sid),
            ..
        }
        | UiEvent::AiToken {
            session_id: Some(sid),
            ..
        }
        | UiEvent::AiToolCall {
            session_id: Some(sid),
            ..
        }
        | UiEvent::AiDone {
            session_id: Some(sid),
            ..
        } => Some(sid.clone()),
        _ => None,
    }
}

fn file_job_service_sid(job: &FileJob) -> Option<String> {
    match job {
        FileJob::Mkdir { sid, .. }
        | FileJob::Rename { sid, .. }
        | FileJob::Remove { sid, .. }
        | FileJob::Chmod { sid, .. }
        | FileJob::Upload { sid, .. }
        | FileJob::Download { sid, .. }
        | FileJob::ReadFile { sid, .. }
        | FileJob::Inspect { sid, .. }
        | FileJob::WriteFile { sid, .. } => sid.clone(),
        _ => None,
    }
}

/// 目录事件未带 session_id（如 SMB）时，按会话请求 token 归属。
fn dir_request_token_matches(st: &Inner, ev: &UiEvent, sid: &str) -> bool {
    let UiEvent::DirListing {
        client_token,
        session_id: None,
        ..
    } = ev
    else {
        return false;
    };
    st.sessions
        .iter()
        .any(|s| s.service_sid.as_deref() == Some(sid) && s.dir_request_token == *client_token)
}

/// 每次界面泵（约 20 ms）为所有独立窗口分发排队事件并刷新一次终端/图形状态。
fn pump_detached_windows() -> bool {
    // 在回调之外回收上一轮已关闭/合并的窗口强句柄，避免在回调内销毁自身。
    DETACHED_WINDOWS.with(|reg| reg.borrow_mut().retain(|e| !e.closing));
    let count = DETACHED_WINDOWS.with(|reg| reg.borrow().len());
    if count == 0 {
        return false;
    }
    let mut any = false;
    for i in 0..count {
        let item = DETACHED_WINDOWS.with(|reg| {
            let mut reg = reg.borrow_mut();
            let entry = reg.get_mut(i)?;
            let weak = entry.weak.clone();
            let inner = entry.inner.clone();
            let events: Vec<UiEvent> = entry.events.drain(..).collect();
            Some((weak, inner, events))
        });
        let Some((weak, inner, events)) = item else {
            continue;
        };
        let Some(ui) = weak.upgrade() else {
            continue;
        };
        let pending_drop = sync_os_drag_state(&ui, &inner);
        if !pending_drop.is_empty() {
            handle_os_dropped_paths(&ui, &inner, pending_drop);
            any = true;
        }
        let mut st = inner.borrow_mut();
        // 双向同步：任一窗口保存设置后广播；独立窗口打开中的未保存草稿不被覆盖。
        if apply_settings_broadcast(&ui, &mut st) {
            any = true;
        }
        if !events.is_empty() {
            any = true;
            let mut toasts: Vec<String> = Vec::new();
            let mut need_home = false;
            let mut need_ws = false;
            for ev in events {
                if st.detached_window_id.is_none() {
                    break;
                }
                handle_ui_event(&ui, &mut st, ev, &mut toasts, &mut need_home, &mut need_ws);
            }
            if st.detached_window_id.is_some() {
                if need_home {
                    reload_home(&ui, &mut st);
                }
                if need_ws {
                    push_workspace(&ui, &mut st);
                }
                terminal::tick(&ui, &mut st);
                crate::graphics::sync(&ui, &mut st);
                expire_closed_tabs(&mut st);
                for t in toasts {
                    notify(&ui, &st.toast_gen, t);
                }
                let ats = std::mem::take(&mut st.pending_action_toasts);
                for a in ats {
                    notify_styled(
                        &ui,
                        &st.toast_gen,
                        a.text,
                        0,
                        &a.action_label,
                        a.action_kind,
                        a.ttl_ms,
                    );
                }
                if st.page == 1
                    && st.transfers_dirty
                    && st.transfers_last_ui.elapsed() >= Duration::from_millis(200)
                {
                    refresh_transfers(&mut st);
                    push_transfers_ui(&ui, &st);
                    st.transfers_last_ui = Instant::now();
                    push_workspace(&ui, &mut st);
                    any = true;
                }
            }
        } else if !st.sessions.is_empty() {
            terminal::tick(&ui, &mut st);
            crate::graphics::sync(&ui, &mut st);
            expire_closed_tabs(&mut st);
        }
        if st.detached_window_id.is_some() {
            let now = Instant::now();
            let due_tabs: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| {
                    s.reconnect_token == 0
                        && s.phase != Phase::Ready
                        && s.reconnect_due.is_some_and(|due| due <= now)
                })
                .map(|s| s.id)
                .collect();
            for tab_id in due_tabs {
                if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
                    st.sessions[idx].reconnect_due = None;
                    if start_reconnect_attempt(&ui, &mut st, idx) {
                        any = true;
                    }
                }
            }
            if let Some(e) = flush_due_prefs(&mut st) {
                let tg = st.toast_gen.clone();
                notify(&ui, &tg, format!("保存偏好失败：{e}"));
                any = true;
            }
            expire_closed_tabs(&mut st);
        }
    }
    any
}

fn close_leaf_by_id(ui: &AppWindow, st: &mut Inner, leaf_id: i32) {
    close_leaf_and_cleanup(ui, st, leaf_id);
}

/// Close a non-focused leaf first (command palette `close-split`).
fn close_secondary_leaf_for_command(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return;
    };
    let leaves = panes.root.leaf_ids();
    if leaves.len() <= 1 {
        return;
    }
    let target = leaves
        .iter()
        .copied()
        .rev()
        .find(|id| *id != panes.active_leaf)
        .or_else(|| leaves.last().copied());
    if let Some(leaf_id) = target {
        close_leaf_and_cleanup(ui, st, leaf_id);
    }
}

fn close_pane_callback(ui: &AppWindow, st: &mut Inner, pane: i32) {
    let slot = pane.max(0) as usize;
    if let Some(leaf_id) = leaf_at_slot(st, slot) {
        close_leaf_and_cleanup(ui, st, leaf_id);
    }
}

fn divider_ratio_changed(ui: &AppWindow, st: &mut Inner, split_id: i32, ratio: f32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let clamped = clamp_tree_ratio(ratio);
    let changed = {
        let Some(p) = st.sessions[idx].panes.as_mut() else {
            return;
        };
        p.root.update_split_ratio(split_id, clamped)
    };
    if changed {
        sync_pane_template_prefs(st, idx);
        push_pane_view_props(ui, st);
    }
}

fn ratio_changed_callback(ui: &AppWindow, st: &mut Inner, ratio: f32) {
    let Some(idx) = st.active_index() else {
        return;
    };
    let clamped = clamp_split_ratio(ratio);
    let changed = {
        let Some(p) = st.sessions[idx].panes.as_mut() else {
            return;
        };
        if let PaneNode::Split { ratio: current, .. } = &mut p.root {
            if (*current - clamped).abs() <= 0.0001 {
                false
            } else {
                *current = clamped;
                true
            }
        } else {
            false
        }
    };
    if !changed {
        return;
    }
    sync_pane_template_prefs(st, idx);
    push_pane_view_props(ui, st);
    if (ui.get_split_ratio() - clamped).abs() > 0.0001 {
        ui.set_split_ratio(clamped);
    }
}

// ── recursive tree projection to Slint ─────────────────────────────────────

fn push_pane_view_props(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        return;
    };
    ensure_primary_pane_tree(st, idx);
    let Some(panes) = st.sessions[idx].panes.as_ref() else {
        return;
    };
    let (leaves, dividers) = panes.root.layout();
    ui.set_pane_count(leaves.len() as i32);
    ui.set_active_leaf_id(panes.active_leaf);
    let padded = |slot: usize| -> (f32, f32, f32, f32) {
        leaves
            .get(slot)
            .map(|l| (l.rect.x, l.rect.y, l.rect.w, l.rect.h))
            .unwrap_or((0.0, 0.0, 1.0, 1.0))
    };
    let leaf_id_at = |slot: usize| -> i32 { leaves.get(slot).map(|l| l.leaf_id).unwrap_or(-1) };
    let active_at = |slot: usize| -> bool {
        leaves
            .get(slot)
            .is_some_and(|l| l.leaf_id == panes.active_leaf)
    };
    {
        let (x, y, w, h) = padded(0);
        ui.set_pane1_leaf_id(leaf_id_at(0));
        ui.set_pane1_x(x);
        ui.set_pane1_y(y);
        ui.set_pane1_w(w);
        ui.set_pane1_h(h);
        ui.set_pane1_active(active_at(0));
    }
    {
        let (x, y, w, h) = padded(1);
        ui.set_pane2_leaf_id(leaf_id_at(1));
        ui.set_pane2_x(x);
        ui.set_pane2_y(y);
        ui.set_pane2_w(w);
        ui.set_pane2_h(h);
        ui.set_pane2_active(active_at(1));
    }
    {
        let (x, y, w, h) = padded(2);
        ui.set_pane3_leaf_id(leaf_id_at(2));
        ui.set_pane3_x(x);
        ui.set_pane3_y(y);
        ui.set_pane3_w(w);
        ui.set_pane3_h(h);
        ui.set_pane3_active(active_at(2));
    }
    {
        let (x, y, w, h) = padded(3);
        ui.set_pane4_leaf_id(leaf_id_at(3));
        ui.set_pane4_x(x);
        ui.set_pane4_y(y);
        ui.set_pane4_w(w);
        ui.set_pane4_h(h);
        ui.set_pane4_active(active_at(3));
    }
    let div_models: Vec<PaneDivider> = dividers
        .into_iter()
        .map(|d: DividerLayout| PaneDivider {
            split_id: d.split_id,
            direction: d.direction,
            x: d.x,
            y: d.y,
            w: d.w,
            h: d.h,
            ratio: d.ratio,
        })
        .collect();
    ui.set_pane_dividers(model(div_models));
}

#[derive(Clone)]
struct PaneSlotData {
    empty: bool,
    name: String,
    protocol: String,
    user_host: String,
    state: i32,
    cursor: bool,
    lines: Vec<TermLine>,
    prompt: String,
}

fn empty_slot_data(accent: Color) -> PaneSlotData {
    let _ = accent;
    PaneSlotData {
        empty: true,
        name: "空窗格".into(),
        protocol: String::new(),
        user_host: String::new(),
        state: 1,
        cursor: false,
        lines: Vec::new(),
        prompt: String::new(),
    }
}

fn push_pane_tree_data(
    ui: &AppWindow,
    st: &mut Inner,
    top_idx: usize,
    accent: Color,
    settings: &Settings,
) {
    ensure_primary_pane_tree(st, top_idx);
    let Some(panes) = st.sessions[top_idx].panes.clone() else {
        return;
    };
    let top_id = st.sessions[top_idx].id;
    let root_is_split = panes.root.is_split();
    let root_direction = match &panes.root {
        PaneNode::Split { direction, .. } => direction.code(),
        PaneNode::Leaf { .. } => 0,
    };
    let root_ratio = match &panes.root {
        PaneNode::Split { ratio, .. } => clamp_split_ratio(*ratio),
        PaneNode::Leaf { .. } => SPLIT_RATIO_DEFAULT,
    };
    let (leaves, _dividers) = panes.root.layout();
    let split_open = root_is_split && leaves.len() > 1;
    let active_pane = leaves
        .iter()
        .position(|l| l.leaf_id == panes.active_leaf)
        .unwrap_or(0) as i32;

    let mut slot_data: Vec<PaneSlotData> = Vec::new();
    for slot in 0..4usize {
        let sess_idx = leaves.get(slot).and_then(|l| {
            l.session_id
                .and_then(|sid| st.sessions.iter().position(|s| s.id == sid))
        });
        let Some(sess_idx) = sess_idx else {
            slot_data.push(empty_slot_data(accent));
            continue;
        };
        let data = {
            let s = &st.sessions[sess_idx];
            let (lines, prompt, cursor) = build_terminal(s, settings);
            PaneSlotData {
                empty: false,
                name: s.name.clone(),
                protocol: s.protocol.as_str().to_string(),
                user_host: s.user_host(),
                state: s.phase.code(),
                cursor,
                lines,
                prompt,
            }
        };
        slot_data.push(data);
    }

    // Empty-pane actions: choose another opened (single-leaf terminal) tab.
    let mut choices: Vec<PaneChoice> = Vec::new();
    if split_open && slot_data.iter().any(|d| d.empty) {
        for s in st
            .sessions
            .iter()
            .filter(|s| !s.pane_secondary && s.detached_window.is_none())
        {
            if s.id == top_id {
                continue;
            }
            let multi_leaf = s
                .panes
                .as_ref()
                .map(|p| p.root.leaf_count() > 1)
                .unwrap_or(false);
            let (disabled, reason) = if s.graphics() {
                (true, "图形会话仅支持单窗格")
            } else if multi_leaf {
                (true, "请先关闭该标签的分屏")
            } else {
                (false, "")
            };
            choices.push(PaneChoice {
                id: s.id,
                name: s.name.clone().into(),
                protocol: s.protocol.as_str().into(),
                user_host: s.user_host().into(),
                state: s.phase.code(),
                disabled,
                reason: reason.into(),
            });
        }
    }
    let profiles: Vec<PaneProfileChoice> = st
        .model
        .connections
        .iter()
        .map(|c| {
            let gfx = matches!(c.protocol, Protocol::Rdp | Protocol::Vnc);
            PaneProfileChoice {
                id: c.id,
                name: c.name.clone().into(),
                protocol: c.protocol.as_str().into(),
                user_host: c.login().into(),
                disabled: gfx,
                reason: if gfx {
                    "图形会话仅支持单窗格".into()
                } else {
                    "".into()
                },
            }
        })
        .collect();

    ui.set_split_open(split_open);
    ui.set_split_direction(root_direction);
    ui.set_split_ratio(root_ratio);
    ui.set_active_pane(active_pane);
    ui.set_pane_choices(model(choices));
    ui.set_pane_profile_choices(model(profiles));

    for (slot, d) in slot_data.into_iter().enumerate() {
        let lines = d.lines;
        let line_model = model(lines);
        match slot {
            0 => {
                ui.set_pane1_empty(d.empty);
                ui.set_pane1_name(d.name.into());
                ui.set_pane1_protocol(d.protocol.into());
                ui.set_pane1_user_host(d.user_host.into());
                ui.set_pane1_state(d.state);
                ui.set_pane1_term_cursor(d.cursor);
                ui.set_pane1_lines(line_model);
                ui.set_pane1_prompt(d.prompt.into());
                ui.set_pane1_prompt_color(accent);
            }
            1 => {
                ui.set_pane2_empty(d.empty);
                ui.set_pane2_name(d.name.into());
                ui.set_pane2_protocol(d.protocol.into());
                ui.set_pane2_user_host(d.user_host.into());
                ui.set_pane2_state(d.state);
                ui.set_pane2_term_cursor(d.cursor);
                ui.set_pane2_lines(line_model);
                ui.set_pane2_prompt(d.prompt.into());
                ui.set_pane2_prompt_color(accent);
            }
            2 => {
                ui.set_pane3_empty(d.empty);
                ui.set_pane3_name(d.name.into());
                ui.set_pane3_protocol(d.protocol.into());
                ui.set_pane3_user_host(d.user_host.into());
                ui.set_pane3_state(d.state);
                ui.set_pane3_term_cursor(d.cursor);
                ui.set_pane3_lines(line_model);
                ui.set_pane3_prompt(d.prompt.into());
                ui.set_pane3_prompt_color(accent);
            }
            _ => {
                ui.set_pane4_empty(d.empty);
                ui.set_pane4_name(d.name.into());
                ui.set_pane4_protocol(d.protocol.into());
                ui.set_pane4_user_host(d.user_host.into());
                ui.set_pane4_state(d.state);
                ui.set_pane4_term_cursor(d.cursor);
                ui.set_pane4_lines(line_model);
                ui.set_pane4_prompt(d.prompt.into());
                ui.set_pane4_prompt_color(accent);
            }
        }
    }
    push_pane_view_props(ui, st);
}

/// SSH 弱网断联自动重连退避（毫秒，最多 6 次）。
const SSH_RECONNECT_BACKOFF_MS: [u64; 6] = [1500, 3000, 5000, 8000, 12000, 15000];

/// 为意外断联的 SSH 会话排期下一次指数退避自动重连。
/// 返回 false 表示会话不满足自动重连条件或已在进行中。
fn schedule_ssh_auto_reconnect(ui: &AppWindow, st: &mut Inner, idx: usize) -> bool {
    let Some(s) = st.sessions.get(idx) else {
        return false;
    };
    if s.protocol != Protocol::Ssh
        || s.service_profile_id.is_empty()
        || s.reconnect_token != 0
        || s.reconnect_due.is_some()
        || s.phase == Phase::Ready
    {
        return false;
    }
    let attempt = s.reconnect_attempts.saturating_add(1);
    if attempt as usize > SSH_RECONNECT_BACKOFF_MS.len() {
        let s = &mut st.sessions[idx];
        s.reconnect_attempts = 0;
        s.reconnect_due = None;
        s.phase = Phase::Disconnected;
        s.error = Some(format!(
            "网络断开，自动重连已达上限（{} 次），请恢复网络后点击「重连」",
            SSH_RECONNECT_BACKOFF_MS.len()
        ));
        s.error_dismissed = false;
        let name = s.name.clone();
        push_workspace(ui, st);
        notify_styled(
            ui,
            &st.toast_gen,
            format!("SSH 会话「{name}」自动重连失败，请检查网络后手动重连"),
            1,
            "",
            0,
            5000,
        );
        return true;
    }
    let delay = SSH_RECONNECT_BACKOFF_MS[(attempt - 1) as usize];
    let s = &mut st.sessions[idx];
    s.reconnect_attempts = attempt;
    s.reconnect_token = 0;
    s.reconnect_due = Some(Instant::now() + Duration::from_millis(delay));
    s.phase = Phase::Connecting;
    s.error = Some(format!(
        "SSH 连接因网络波动断开，{:.1}s 后进行第 {attempt}/{} 次自动重连…",
        delay as f64 / 1000.0,
        SSH_RECONNECT_BACKOFF_MS.len()
    ));
    s.error_dismissed = false;
    push_workspace(ui, st);
    true
}

/// 立刻发起一次 SSH 就地重连（保留同一 sid / 标签 / 终端缓冲）。
fn start_reconnect_attempt(ui: &AppWindow, st: &mut Inner, idx: usize) -> bool {
    let Some(s) = st.sessions.get_mut(idx) else {
        return false;
    };
    if s.protocol != Protocol::Ssh || s.reconnect_token != 0 {
        return false;
    }
    let Some(sid) = s.service_sid.clone() else {
        return false;
    };
    let profile = s.service_profile_id.clone();
    if profile.is_empty() {
        return false;
    }
    let token = st.backend.next_token();
    let tab_id = s.id;
    s.reconnect_due = None;
    s.reconnect_token = token;
    s.phase = Phase::Connecting;
    s.error = Some("正在重新连接 SSH 会话…".into());
    s.error_dismissed = false;
    push_workspace(ui, st);
    st.backend
        .spawn_reconnect_session(token, tab_id, sid, profile);
    true
}

/// 按标签 ID 复制指定会话（新建独立 SID/标签，不关闭、不打断原会话）。
fn duplicate_session_by_id(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    if st.detached_window_id.is_some() {
        notify(ui, &st.toast_gen, "独立窗口暂不支持新建标签，请回到主窗口操作");
        return;
    }
    let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) else {
        open_local_tab(ui, st);
        return;
    };
    let protocol = st.sessions[idx].protocol;
    let service_pid = st.sessions[idx].service_profile_id.clone();
    let name = st.sessions[idx].name.clone();
    if protocol == Protocol::Local {
        open_local_tab(ui, st);
        notify(ui, &st.toast_gen, format!("已新建本地标签页：{name}"));
        return;
    }
    let model_id = st
        .model
        .connections
        .iter()
        .find(|c| c.service_id == service_pid)
        .map(|c| c.id);
    match model_id {
        Some(id) => {
            if open_profile_session(ui, st, id) {
                notify(ui, &st.toast_gen, format!("已新建连接标签页：{name}"));
            }
        }
        None => notify(ui, &st.toast_gen, "当前会话缺少连接配置，无法新建同连接标签"),
    }
}

/// 复制当前活动会话：新建独立 SID/标签，不关闭、不打断原会话。
fn duplicate_active_session(ui: &AppWindow, st: &mut Inner) {
    if st.detached_window_id.is_some() {
        notify(ui, &st.toast_gen, "独立窗口暂不支持复制会话，请回到主窗口操作");
        return;
    }
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再复制会话");
        return;
    };
    let tab_id = st.sessions[idx].id;
    duplicate_session_by_id(ui, st, tab_id);
}

/// 重新连接当前活动会话（顶部按钮 / 命令面板 / 横幅共用）：
/// SSH 优先就地重连；无服务会话或其它协议回退为新标签重开。
fn reconnect_active_session(ui: &AppWindow, st: &mut Inner) {
    let Some(idx) = st.active_index() else {
        notify(ui, &st.toast_gen, "请先进入工作区标签再重新连接");
        return;
    };
    let protocol = st.sessions[idx].protocol;
    let service_pid = st.sessions[idx].service_profile_id.clone();
    let name = st.sessions[idx].name.clone();
    let model_id = st
        .model
        .connections
        .iter()
        .find(|c| c.service_id == service_pid)
        .map(|c| c.id);
    if protocol == Protocol::Local {
        open_local_tab(ui, st);
        notify(ui, &st.toast_gen, format!("已重新打开本地终端：{name}"));
        return;
    }
    if protocol == Protocol::Ssh {
        if st.sessions[idx].reconnect_token != 0 {
            notify(ui, &st.toast_gen, "SSH 正在重连中，请稍候");
            return;
        }
        st.sessions[idx].reconnect_attempts = 0;
        st.sessions[idx].reconnect_due = None;
        if start_reconnect_attempt(ui, st, idx) {
            return;
        }
    }
    if let Some(pid) = model_id {
        open_profile_session(ui, st, pid);
        notify(ui, &st.toast_gen, format!("已重新连接：{name}"));
    } else {
        notify(ui, &st.toast_gen, "当前会话缺少连接配置，无法重新连接");
    }
}

fn open_profile_session(ui: &AppWindow, st: &mut Inner, profile_id: i32) -> bool {
    let Some(conn) = st.model.find(profile_id).cloned() else {
        return false;
    };
    st.next_tab_id += 1;
    let tab_id = st.next_tab_id;
    let token = st.backend.next_token();
    let service_id = conn.service_id.clone();
    st.sessions
        .push(new_session_from_conn(tab_id, token, &conn));
    let idx = st.sessions.len() - 1;
    st.sessions[idx].smb_wmi = profile_smb_wmi(&st.backend, &service_id);
    apply_pane_template_for_new_session(st, idx);
    st.active_sid = tab_id;
    st.page = 1;
    st.right_panel_input_focused = false;
    push_workspace(ui, st);
    push_home(ui, st);
    st.backend.spawn_connect(token, service_id);
    true
}

fn open_local_tab(ui: &AppWindow, st: &mut Inner) -> i32 {
    let local = st
        .model
        .connections
        .iter()
        .find(|c| c.protocol == Protocol::Local)
        .cloned();
    st.next_tab_id += 1;
    let tab_id = st.next_tab_id;
    let token = st.backend.next_token();
    st.sessions
        .push(new_local_pending(tab_id, token, local.as_ref()));
    let idx = st.sessions.len() - 1;
    apply_pane_template_for_new_session(st, idx);
    st.active_sid = tab_id;
    st.page = 1;
    st.right_panel_input_focused = false;
    push_workspace(ui, st);
    push_home(ui, st);
    st.backend.spawn_new_local(token);
    tab_id
}

fn close_tab(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    let dirty_tab = st.file_editor.as_ref().and_then(|ed| {
        if file_editor_dirty(ed) {
            ed.tab_id
        } else {
            None
        }
    });
    if dirty_tab == Some(tab_id) {
        let name = st
            .file_editor
            .as_ref()
            .map(|ed| ed.name.clone())
            .unwrap_or_default();
        terminal::clear_focus(st);
        st.confirm_action = Some(ConfirmAction::CloseTabDiscardFileEdit { tab_id });
        st.confirm_open = true;
        ui.set_confirm_third_label("".into());
        ui.set_confirm_third_primary(false);
        ui.set_confirm_check_label("".into());
        ui.set_confirm_checked(false);
        ui.set_confirm_danger(true);
        ui.set_confirm_title("放弃未保存的修改并关闭标签".into());
        ui.set_confirm_message(
            format!("标签「{name}」中的文件有未保存的修改，关闭后将丢失。").into(),
        );
        ui.set_confirm_label("放弃修改并关闭".into());
        ui.set_confirm_open(true);
        return;
    }
    close_tab_now(ui, st, tab_id);
}

fn close_tab_now(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    let Some(index) = st
        .sessions
        .iter()
        .position(|s| s.id == tab_id && !s.pane_secondary)
    else {
        return;
    };
    let restore_index = index;
    let primary = st.sessions.remove(index);
    let primary_key = pane_profile_key(&primary);
    let active_closed = st.active_sid == tab_id;
    if active_closed {
        st.right_panel_input_focused = false;
    }
    // Remove every secondary session bound to any leaf of this tab's tree
    // (deduplicated; detached windows / moved-out sessions are already gone).
    let mut bound_ids: Vec<i32> = Vec::new();
    if let Some(panes) = primary.panes.as_ref() {
        for sid in panes.root.session_ids() {
            if sid != primary.id && !bound_ids.contains(&sid) {
                bound_ids.push(sid);
            }
        }
    }
    let mut removed_keys: Vec<String> = Vec::new();
    if !primary_key.is_empty() {
        removed_keys.push(primary_key);
    }
    let mut secondary: Vec<Session> = Vec::new();
    for sec_id in &bound_ids {
        if let Some(pos) = st
            .sessions
            .iter()
            .position(|s| s.id == *sec_id && s.pane_secondary && s.detached_window.is_none())
        {
            let s = st.sessions.remove(pos);
            let k = pane_profile_key(&s);
            if !k.is_empty() && !removed_keys.contains(&k) {
                removed_keys.push(k);
            }
            secondary.push(s);
        }
    }
    let editor_tab = st.file_editor.as_ref().and_then(|e| e.tab_id);
    if editor_tab == Some(primary.id) || editor_tab.is_some_and(|id| bound_ids.contains(&id)) {
        st.file_editor = None;
        st.file_editor_open = false;
        push_file_editor(ui, st);
    }
    // 不立即关闭服务会话/终端：进入 8 秒撤销窗口（Ctrl+Shift+T 或命令面板可恢复）。
    // 关闭仍处于连接中（尚未 SessionReady）的标签时立即登记 pending 取消，
    // 防止撤销窗口内到达的 SessionReady 复活标签或误关后续新连接。
    let mut pending_cancelled = false;
    if primary.service_sid.is_none() && primary.pending_token.is_some() {
        register_cancelled_pending(st, &primary);
        pending_cancelled = true;
    }
    for sec in &secondary {
        if sec.service_sid.is_none() && sec.pending_token.is_some() {
            register_cancelled_pending(st, sec);
            pending_cancelled = true;
        }
    }
    let closed_name = primary.name.clone();
    let closed_primary_id = primary.id;
    let closed_primary_sid = primary.service_sid.clone();
    st.closed_tabs.push_back(ClosedTab {
        primary,
        secondary,
        removed_keys,
        restore_index,
        deadline: Instant::now() + Duration::from_secs(8),
        pending_cancelled,
    });
    while st.closed_tabs.len() > 10 {
        if let Some(old) = st.closed_tabs.pop_front() {
            finalize_closed_tab(st, old);
        }
    }
    terminal::on_tab_closed(st, closed_primary_id, active_closed);
    if active_closed {
        let next = if st.sessions.is_empty() {
            None
        } else {
            let top: Vec<i32> = st
                .sessions
                .iter()
                .filter(|s| !s.pane_secondary && s.detached_window.is_none())
                .map(|s| s.id)
                .collect();
            if top.is_empty() {
                None
            } else {
                Some(top[index.saturating_sub(1).min(top.len() - 1)])
            }
        };
        st.active_sid = next.unwrap_or(-1);
        terminal::on_active_pane_switched(st);
        if next.is_some() {
            sync_service_active_session(st);
        } else {
            st.backend.spawn_set_active(None);
        }
    }
    let _ = closed_primary_sid;
    if st.top_level_session_count() == 0 {
        st.page = 0;
        terminal::clear_focus(st);
    } else if active_closed && st.page == 1 {
        terminal::request_focus(st);
    }
    push_workspace(ui, st);
    push_home(ui, st);
    // 与现版一致：关闭 Toast 带「撤销」按钮，8 秒内可恢复标签。
    notify_action(
        ui,
        st,
        format!("已关闭会话「{closed_name}」"),
        "撤销",
        TOAST_ACTION_UNDO_CLOSE_BASE + closed_primary_id.max(1),
        8000,
    );
}

/// 真正关闭一个已过撤销窗口的标签（关闭终端绑定与服务会话）。
/// 布局模板按连接 profile 保留（与旧版一致），重新打开该连接时恢复树形/比例。
fn finalize_closed_tab(st: &mut Inner, tab: ClosedTab) {
    let _ = &tab.removed_keys;
    if let Some(sid) = tab.primary.service_sid.as_deref() {
        st.pending_auth_reports.remove(sid);
    }
    for sec in &tab.secondary {
        if let Some(sid) = sec.service_sid.as_deref() {
            st.pending_auth_reports.remove(sid);
        }
    }
    detach_and_close_session_with(st, &tab.primary, !tab.pending_cancelled);
    for sec in &tab.secondary {
        detach_and_close_session_with(st, sec, !tab.pending_cancelled);
    }
}

/// 过期撤销窗口（每轮事件泵调用）。
pub(crate) fn expire_closed_tabs(st: &mut Inner) {
    let now = Instant::now();
    while st
        .closed_tabs
        .front()
        .is_some_and(|tab| tab.deadline <= now)
    {
        if let Some(tab) = st.closed_tabs.pop_front() {
            finalize_closed_tab(st, tab);
        }
    }
}

/// 自测辅助：立即结束撤销窗口并真正关闭所有待关闭标签。
pub fn finalize_closed_tabs_for_test(inner: &Rc<RefCell<Inner>>) {
    let mut st = inner.borrow_mut();
    while let Some(tab) = st.closed_tabs.pop_front() {
        finalize_closed_tab(&mut st, tab);
    }
}

/// 撤销关闭标签（Ctrl+Shift+T / 命令面板）：恢复最近关闭的标签（不重连，保留终端状态）。
fn undo_closed_tab(ui: &AppWindow, st: &mut Inner) {
    undo_closed_tab_opt(ui, st, None);
}

/// 撤销指定标签的关闭通知（Toast「撤销」按 tab id 精确恢复）。
fn undo_closed_tab_for(ui: &AppWindow, st: &mut Inner, tab_id: i32) {
    undo_closed_tab_opt(ui, st, Some(tab_id));
}

fn undo_closed_tab_opt(ui: &AppWindow, st: &mut Inner, tab_id: Option<i32>) {
    let pos = match tab_id {
        Some(id) => st
            .closed_tabs
            .iter()
            .position(|tab| tab.primary.id == id),
        None => st.closed_tabs.len().checked_sub(1),
    };
    let Some(tab) = pos.and_then(|i| st.closed_tabs.remove(i)) else {
        notify(ui, &st.toast_gen, "没有可恢复的标签");
        return;
    };
    let primary_id = tab.primary.id;
    if tab.pending_cancelled {
        for s in std::iter::once(&tab.primary).chain(tab.secondary.iter()) {
            if s.service_sid.is_none() && s.pending_token.is_some() {
                let pid = Some(s.service_profile_id.clone());
                if let Some(i) = st
                    .cancelled_pending
                    .iter()
                    .position(|c| c.profile_id == pid && c.protocol == s.protocol)
                {
                    st.cancelled_pending.remove(i);
                }
            }
        }
    }
    let insert_at = tab.restore_index.min(st.sessions.len());
    st.sessions.insert(insert_at, tab.primary);
    for sec in tab.secondary {
        st.sessions.push(sec);
    }
    st.active_sid = primary_id;
    st.page = 1;
    st.right_panel_input_focused = false;
    terminal::on_active_pane_switched(st);
    terminal::request_focus(st);
    sync_service_active_session(st);
    push_workspace(ui, st);
    push_home(ui, st);
}

fn load_dir_for_index(ui: &AppWindow, st: &mut Inner, idx: usize, new_path: Option<String>) {
    let backend = st.backend.clone();
    let active = Some(idx) == st.active_index();
    {
        let s = &mut st.sessions[idx];
        s.tree_selected = -1;
        s.tree_children.clear();
        s.tree_expanded.clear();
        s.tree_loading.clear();
        s.tree_errors.clear();
        s.tree_depths.clear();
        s.tree_pending.clear();
    }
    if let Some(p) = new_path {
        let s = &mut st.sessions[idx];
        s.file_path = p;
        s.files.clear();
        s.file_error = None;
        let path_for_ui = s.file_path.clone();
        if active {
            ui.set_ws_file_path(path_for_ui.into());
        }
    }
    let proto = st.sessions[idx].protocol;
    match proto {
        Protocol::Local => {
            let path = st.sessions[idx].file_path.clone();
            let (items, err) = match local_entries(&backend, &path) {
                Ok(items) => (items, None),
                Err(e) => (Vec::new(), Some(e)),
            };
            let s = &mut st.sessions[idx];
            s.files_loading = false;
            s.file_error = err;
            s.dir_request_token = 0;
            s.tree_children.insert(path, items);
            rebuild_tree_files(s);
        }
        Protocol::Ssh | Protocol::Ftp | Protocol::Smb => {
            let sid = st.sessions[idx].service_sid.clone();
            let path = st.sessions[idx].file_path.clone();
            let token = backend.next_token();
            {
                let s = &mut st.sessions[idx];
                s.files_loading = true;
                s.file_error = None;
                s.dir_request_token = token;
            }
            match sid {
                Some(sid) => backend.spawn_list_dir(sid, path, token, proto),
                None => {
                    let s = &mut st.sessions[idx];
                    s.files_loading = false;
                    s.dir_request_token = 0;
                    s.file_error = Some("会话尚未就绪，无法列出目录".into());
                }
            }
        }
        _ => {}
    }
    if active {
        push_file_panel(ui, st);
    }
}

fn load_active_dir(ui: &AppWindow, st: &mut Inner, new_path: Option<String>) {
    let Some(idx) = st.active_index() else {
        return;
    };
    load_dir_for_index(ui, st, idx, new_path);
}

fn refresh_dir_for_tab(ui: &AppWindow, st: &mut Inner, tab_id: i32, new_path: Option<String>) {
    if let Some(idx) = st.sessions.iter().position(|s| s.id == tab_id) {
        load_dir_for_index(ui, st, idx, new_path);
    }
}

// ── connection editor ─────────────────────────────────────────────────────

fn editor_groups_ui(st: &Inner) -> ModelRc<SharedString> {
    model(
        st.model
            .custom_group_names()
            .into_iter()
            .map(SharedString::from)
            .collect(),
    )
}

/// 重置连接编辑器的高级选项字段（每次新建/编辑前保证不残留上一次输入）。
fn reset_editor_advanced_ui(ui: &AppWindow) {
    ui.set_ed_key_text("".into());
    ui.set_ed_key_passphrase("".into());
    ui.set_ed_privacy(false);
    ui.set_ed_login_cleanup(false);
    ui.set_ed_legacy_algorithms(false);
    ui.set_ed_client_banner("".into());
    ui.set_ed_init_commands("".into());
    ui.set_ed_color_depth("".into());
    ui.set_ed_rdp_resolution("".into());
    ui.set_ed_rdp_fps("".into());
    ui.set_ed_auto_restricted_admin(false);
    ui.set_ed_vnc_username_auth(false);
    ui.set_ed_vnc_tls_policy("acceptAny".into());
    ui.set_ed_ftps(false);
    ui.set_ed_ftps_accept_invalid(false);
    ui.set_ed_smb_wmi(false);
    ui.set_ed_smb_share("".into());
    ui.set_ed_serial_baud("115200".into());
    ui.set_ed_serial_data_bits("8".into());
    ui.set_ed_serial_stop_bits("1".into());
    ui.set_ed_serial_parity("none".into());
    ui.set_ed_serial_flow("none".into());
    ui.set_ed_proxy_kind("".into());
    ui.set_ed_proxy_host("".into());
    ui.set_ed_proxy_port("".into());
    ui.set_ed_proxy_user("".into());
    ui.set_ed_proxy_pass("".into());
    ui.set_ed_agent_fingerprints("".into());
}

/// 归一化/校验 NT hash（对应现版 validateNtHash：32 位十六进制，支持
/// `$NTLM$:` 前缀、`0x` 前缀与空格/冒号/下划线/连字符分隔）。
fn normalize_nt_hash(raw: &str) -> Result<String, String> {
    let mut text = raw.trim();
    if text.is_empty() {
        return Err("NT hash 不能为空".into());
    }
    let lower = text.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("$ntlm$:") {
        text = &text[text.len() - rest.len()..];
    } else if let Some(rest) = lower.strip_prefix("ntlm:") {
        text = &text[text.len() - rest.len()..];
    }
    let mut cleaned: String = text
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .chars()
        .filter(|c| !matches!(c, ' ' | ':' | '_' | '-'))
        .collect::<String>()
        .to_ascii_lowercase();
    if let Some(rest) = cleaned.strip_prefix("$ntlm$") {
        cleaned = rest.to_string();
    }
    if cleaned.len() != 32 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "NT hash 必须是 32 位十六进制（可带 $NTLM$: 前缀），当前长度 {}",
            cleaned.len()
        ));
    }
    Ok(cleaned)
}

fn push_editor_agent_ui(ui: &AppWindow, st: &Inner) {
    let selected: Vec<String> = ui
        .get_ed_agent_fingerprints()
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let rows: Vec<AgentIdentityRow> = st
        .editor_agent_ids
        .iter()
        .map(|id| {
            let mut detail = String::new();
            if id.certificate {
                detail.push_str(" · 证书");
            }
            if !id.comment.is_empty() {
                detail.push_str(&format!(" · {}", id.comment));
            }
            AgentIdentityRow {
                fingerprint: id.fingerprint.clone().into(),
                algorithm: id.algorithm.clone().into(),
                detail: detail.into(),
                selected: selected.iter().any(|s| s == &id.fingerprint),
            }
        })
        .collect();
    ui.set_ed_agent_loading(st.editor_agent_loading);
    ui.set_ed_agent_error(st.editor_agent_error.clone().into());
    ui.set_ed_agent_rows(model(rows));
}

fn reset_editor_agent_ui(ui: &AppWindow, st: &mut Inner) {
    st.editor_agent_ids.clear();
    st.editor_agent_loading = false;
    st.editor_agent_error.clear();
    st.editor_agent_token = 0;
    push_editor_agent_ui(ui, st);
}

fn request_editor_agent_identities(ui: &AppWindow, st: &mut Inner) {
    if editor_protocol(ui) != Protocol::Ssh {
        return;
    }
    let token = st.backend.next_token();
    st.editor_agent_token = token;
    st.editor_agent_loading = true;
    st.editor_agent_error.clear();
    st.editor_agent_ids.clear();
    push_editor_agent_ui(ui, st);
    st.backend.spawn_agent_identities(token);
}

fn push_editor_extra_keys_ui(ui: &AppWindow, st: &Inner) {
    let rows: Vec<ExtraKeyRow> = st
        .editor_extra_keys
        .iter()
        .enumerate()
        .map(|(i, k)| ExtraKeyRow {
            index: i as i32,
            content: k.content.clone().into(),
            passphrase: k.passphrase.clone().into(),
            certificate: k.certificate.clone().into(),
        })
        .collect();
    ui.set_ed_extra_keys(model(rows));
}

fn push_editor_jump_hosts_ui(ui: &AppWindow, st: &Inner) {
    let rows: Vec<JumpHostRow> = st
        .editor_jump_hosts
        .iter()
        .enumerate()
        .map(|(i, j)| JumpHostRow {
            index: i as i32,
            profile_ref: j.profile_ref.clone().into(),
            host: j.host.clone().into(),
            port: j.port.clone().into(),
            username: j.username.clone().into(),
            auth: j.auth.clone().into(),
            secret: j.secret.clone().into(),
        })
        .collect();
    ui.set_ed_jump_hosts(model(rows));
    let candidates: Vec<JumpCandidateRow> = st
        .model
        .connections
        .iter()
        .filter(|c| c.protocol == Protocol::Ssh)
        .map(|c| JumpCandidateRow {
            profile_ref: c.service_id.clone().into(),
            label: if c.name.trim().is_empty() {
                c.address().into()
            } else {
                format!("{} ({})", c.name, c.address()).into()
            },
        })
        .collect();
    ui.set_ed_jump_candidates(model(candidates));
}

fn refresh_editor_serial_ports(ui: &AppWindow, st: &mut Inner) {
    match st.backend.service().list_serial_ports() {
        Ok(ports) => {
            ui.set_ed_serial_ports(model(
                ports.into_iter().map(SharedString::from).collect::<Vec<_>>(),
            ));
        }
        Err(e) => {
            ui.set_ed_serial_ports(model(Vec::<SharedString>::new()));
            notify(ui, &st.toast_gen, format!("枚举串口设备失败：{e}"));
        }
    }
}

/// 把连接编辑器里的跳板机草稿转成服务入参（profileRef 引用或手填）。
fn build_jump_host_inputs(st: &Inner) -> Result<Vec<JumpHostInput>, String> {
    let mut out = Vec::new();
    for (i, d) in st.editor_jump_hosts.iter().enumerate() {
        let label = i + 1;
        let pref = d.profile_ref.trim();
        if !pref.is_empty() {
            out.push(JumpHostInput {
                config: jsh_core::JumpHostConfig::default(),
                profile_ref: Some(pref.to_string()),
            });
            continue;
        }
        if d.host.trim().is_empty() || d.username.trim().is_empty() {
            return Err(format!(
                "跳板机 #{label} 需填写主机和用户名（或填写引用 profileId）"
            ));
        }
        let port: u16 = if d.port.trim().is_empty() {
            22
        } else {
            match d.port.trim().parse::<u16>() {
                Ok(v) if v > 0 => v,
                _ => return Err(format!("跳板机 #{label} 端口无效（应为 1-65535）")),
            }
        };
        let auth = match d.auth.as_str() {
            "agent" => jsh_core::JumpAuth::Agent,
            "privatekey" => {
                if d.secret.trim().is_empty() {
                    return Err(format!("跳板机 #{label} 选择私钥认证但未填写私钥"));
                }
                jsh_core::JumpAuth::PrivateKey {
                    content: d.secret.clone(),
                    passphrase: None,
                }
            }
            _ => {
                if d.secret.is_empty() {
                    return Err(format!("跳板机 #{label} 密码认证需要填写密码"));
                }
                jsh_core::JumpAuth::Password(d.secret.clone())
            }
        };
        out.push(JumpHostInput {
            config: jsh_core::JumpHostConfig {
                host: d.host.trim().to_string(),
                port,
                username: d.username.trim().to_string(),
                auth,
                proxy: None,
            },
            profile_ref: None,
        });
    }
    Ok(out)
}

fn reset_editor_test_ui(ui: &AppWindow) {
    ui.set_ed_test_busy(false);
    ui.set_ed_test_status("".into());
    ui.set_ed_test_logs("".into());
}

/// 使当前测试结果/在途测试失效（切换协议/认证/主机等字段变化时）。
fn invalidate_editor_test(ui: &AppWindow, st: &mut Inner) {
    st.editor_test_token = 0;
    st.editor_test_sig.clear();
    ui.set_ed_test_busy(false);
    if !ui.get_ed_test_status().is_empty() {
        ui.set_ed_test_status("".into());
    }
    if !ui.get_ed_test_logs().is_empty() {
        ui.set_ed_test_logs("".into());
    }
}

fn editor_test_kind(proto: Protocol) -> u8 {
    match proto {
        Protocol::Ssh => 0,
        Protocol::Rdp => 1,
        Protocol::Vnc => 2,
        Protocol::Telnet => 3,
        Protocol::Ftp => 4,
        Protocol::Smb => 5,
        Protocol::Serial => 6,
        Protocol::Local => 7,
    }
}

/// 连接编辑器「测试连接」表单关键字段指纹；用于丢弃字段变化后的迟到结果。
fn editor_test_signature(ui: &AppWindow, st: &Inner) -> String {
    let jump_sig: String = st
        .editor_jump_hosts
        .iter()
        .map(|j| {
            format!(
                "{}:{}:{}:{}:{}:{}",
                j.profile_ref, j.host, j.port, j.username, j.auth, j.secret
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    [
        ui.get_ed_protocol().to_string(),
        ui.get_ed_host().to_string(),
        ui.get_ed_port().to_string(),
        ui.get_ed_user().to_string(),
        ui.get_ed_password().to_string(),
        ui.get_ed_auth().to_string(),
        ui.get_ed_domain().to_string(),
        ui.get_ed_key_text().to_string(),
        ui.get_ed_key_passphrase().to_string(),
        ui.get_ed_proxy_kind().to_string(),
        ui.get_ed_proxy_host().to_string(),
        ui.get_ed_proxy_port().to_string(),
        ui.get_ed_proxy_user().to_string(),
        ui.get_ed_proxy_pass().to_string(),
        ui.get_ed_smb_share().to_string(),
        ui.get_ed_vnc_tls_policy().to_string(),
        ui.get_ed_vnc_username_auth().to_string(),
        ui.get_ed_legacy_algorithms().to_string(),
        ui.get_ed_ftps().to_string(),
        ui.get_ed_ftps_accept_invalid().to_string(),
        ui.get_ed_serial_baud().to_string(),
        ui.get_ed_serial_data_bits().to_string(),
        ui.get_ed_serial_stop_bits().to_string(),
        ui.get_ed_serial_parity().to_string(),
        ui.get_ed_serial_flow().to_string(),
        ui.get_ed_clear_jump_hosts().to_string(),
        ui.get_ed_login_cleanup().to_string(),
        jump_sig,
    ]
    .join("\u{1f}")
}

/// 按连接编辑表单当前字段构造「测试连接」入参（未保存也可测试）。
fn build_editor_test_input(ui: &AppWindow, st: &Inner) -> Result<TestConnectionInput, String> {
    let proto = editor_protocol(ui);
    let kind = editor_test_kind(proto);
    let host = ui.get_ed_host().trim().to_string();
    if proto != Protocol::Local && host.is_empty() {
        return Err(if proto == Protocol::Serial {
            "请先填写串口设备（如 COM3）".into()
        } else {
            "请先填写主机地址".into()
        });
    }
    let port_raw = ui.get_ed_port().trim().to_string();
    let port: u16 = if port_raw.is_empty() {
        proto.default_port().unwrap_or(0)
    } else {
        port_raw
            .parse::<u16>()
            .map_err(|_| "端口无效（应为 1-65535）".to_string())?
    };
    if proto != Protocol::Local && proto != Protocol::Serial && port == 0 {
        return Err("请填写有效端口".into());
    }
    let auth_form = ui.get_ed_auth().to_string();
    let auth_method = match (proto, auth_form.as_str()) {
        (Protocol::Ssh, "publickey") => Some("key".to_string()),
        (Protocol::Ssh, "agent") => Some("agent".to_string()),
        (Protocol::Ssh, "auto") => None,
        (Protocol::Rdp, "nthash") | (Protocol::Smb, "nthash") => Some("nthash".to_string()),
        (_, "password") => Some("password".to_string()),
        _ => None,
    };
    let key_text = ui.get_ed_key_text().trim().to_string();
    let passphrase = ui.get_ed_key_passphrase().to_string();
    let domain = ui.get_ed_domain().trim().to_string();
    let smb_share = ui.get_ed_smb_share().trim().to_string();
    let tls_policy = ui.get_ed_vnc_tls_policy().trim().to_string();
    let px_kind = ui.get_ed_proxy_kind().trim().to_string();
    let disable_proxy = proto == Protocol::Ssh && px_kind.is_empty();
    let serial_port = if proto == Protocol::Serial {
        host.clone()
    } else {
        String::new()
    };
    let proxy = if px_kind.is_empty() {
        None
    } else {
        Some(ProxyInput {
            kind: px_kind,
            host: ui.get_ed_proxy_host().trim().to_string(),
            port: ui.get_ed_proxy_port().trim().to_string(),
            username: ui.get_ed_proxy_user().trim().to_string(),
            password: ui.get_ed_proxy_pass().to_string(),
        })
    };
    let jump_hosts = if proto == Protocol::Ssh {
        build_jump_host_inputs(st)?
    } else {
        Vec::new()
    };
    Ok(TestConnectionInput {
        kind,
        profile_id: st.editor_service_id.clone(),
        host,
        port,
        username: ui.get_ed_user().trim().to_string(),
        password: ui.get_ed_password().to_string(),
        auth_method,
        key_path: None,
        key_content: if key_text.is_empty() {
            None
        } else {
            Some(key_text)
        },
        passphrase: if passphrase.is_empty() {
            None
        } else {
            Some(passphrase)
        },
        domain: if domain.is_empty() {
            None
        } else {
            Some(domain)
        },
        smb_share: if smb_share.is_empty() {
            None
        } else {
            Some(smb_share)
        },
        vnc_username_auth: ui.get_ed_vnc_username_auth(),
        vnc_tls_policy: if tls_policy.is_empty() {
            None
        } else {
            Some(tls_policy)
        },
        legacy_algorithms: ui.get_ed_legacy_algorithms(),
        proxy,
        disable_proxy,
        jump_hosts,
        clear_jump_hosts: proto == Protocol::Ssh && ui.get_ed_clear_jump_hosts(),
        ftps: ui.get_ed_ftps(),
        ftps_accept_invalid_certs: ui.get_ed_ftps_accept_invalid(),
        serial_port,
        login_cleanup: ui.get_ed_login_cleanup(),
    })
}

fn open_editor_new(ui: &AppWindow, st: &mut Inner) {
    terminal::clear_focus(st);
    ui.set_ed_serial_ports(model(Vec::<SharedString>::new()));
    st.editor_service_id = None;
    st.editor_original_fav = false;
    st.editor_original_auth = String::new();
    let proto = Protocol::from_tab(st.model.proto_tab).unwrap_or(Protocol::Ssh);
    let group = match &st.model.group_sel {
        crate::model::GroupSel::Custom(name) => name.clone(),
        _ => String::new(),
    };
    reset_editor_advanced_ui(ui);
    reset_editor_test_ui(ui);
    st.editor_extra_keys.clear();
    st.editor_jump_hosts.clear();
    push_editor_extra_keys_ui(ui, st);
    push_editor_jump_hosts_ui(ui, st);
    reset_editor_agent_ui(ui, st);
    ui.set_ed_key_certificate("".into());
    ui.set_ed_otp_text("".into());
    ui.set_ed_jump_note("".into());
    ui.set_ed_clear_jump_hosts(false);
    ui.set_ed_confirm_login_cleanup(false);
    st.editor_test_token = 0;
    st.editor_test_sig.clear();
    ui.set_editor_title("新建连接".into());
    ui.set_ed_name("".into());
    ui.set_ed_protocol(proto.as_str().into());
    ui.set_ed_host("".into());
    ui.set_ed_port(
        proto
            .default_port()
            .map(|p| p.to_string())
            .unwrap_or_default()
            .into(),
    );
    ui.set_ed_user("".into());
    // 与现版一致：SSH 新建默认「自动」认证；其余协议默认密码。
    ui.set_ed_auth(
        if proto == Protocol::Ssh {
            "auto"
        } else {
            "password"
        }
        .into(),
    );
    ui.set_ed_group(group.into());
    ui.set_ed_fav(false);
    ui.set_ed_password("".into());
    ui.set_ed_domain("".into());
    ui.set_ed_auth_note("".into());
    ui.set_ed_error("".into());
    ui.set_ed_save_label("保存并连接".into());
    ui.set_ed_groups(editor_groups_ui(st));
    ui.set_editor_open(true);
    st.editor_open = true;
    if proto == Protocol::Ssh {
        request_editor_agent_identities(ui, st);
    }
}

fn open_editor_edit(ui: &AppWindow, st: &mut Inner, id: i32) {
    let Some(p) = st.model.find(id).cloned() else {
        return;
    };
    ui.set_ed_serial_ports(model(Vec::<SharedString>::new()));
    reset_editor_advanced_ui(ui);
    reset_editor_test_ui(ui);
    st.editor_extra_keys.clear();
    st.editor_jump_hosts.clear();
    push_editor_extra_keys_ui(ui, st);
    push_editor_jump_hosts_ui(ui, st);
    reset_editor_agent_ui(ui, st);
    ui.set_ed_key_certificate("".into());
    ui.set_ed_otp_text("".into());
    ui.set_ed_jump_note("".into());
    ui.set_ed_clear_jump_hosts(false);
    ui.set_ed_confirm_login_cleanup(false);
    st.editor_test_token = 0;
    st.editor_test_sig.clear();
    let detail = st.backend.service().get_profile(&p.service_id).ok();
    terminal::clear_focus(st);
    st.editor_service_id = Some(p.service_id.clone());
    st.editor_original_fav = p.fav;
    st.editor_original_auth = match p.auth {
        AuthMethod::Password => "password".into(),
        AuthMethod::PublicKey => "publickey".into(),
        AuthMethod::Agent => "agent".into(),
        AuthMethod::NtHash => "nthash".into(),
    };
    let auth_for_form = match p.auth {
        AuthMethod::Agent if p.protocol == Protocol::Ssh => "agent",
        AuthMethod::PublicKey if p.protocol == Protocol::Ssh => "publickey",
        AuthMethod::NtHash if matches!(p.protocol, Protocol::Rdp | Protocol::Smb) => "nthash",
        _ => "password",
    };
    let note = match p.auth {
        AuthMethod::PublicKey => format!(
            "当前凭证：{}（原为私钥认证）。密码留空保存将保留原凭证；输入新密码则改为密码认证。",
            p.auth.summary(p.extra_keys)
        ),
        _ => String::new(),
    };
    ui.set_editor_title("编辑连接".into());
    ui.set_ed_name(p.name.clone().into());
    ui.set_ed_protocol(p.protocol.as_str().into());
    ui.set_ed_host(p.host.clone().into());
    ui.set_ed_port(p.port.map(|v| v.to_string()).unwrap_or_default().into());
    ui.set_ed_user(p.username.clone().into());
    ui.set_ed_auth(auth_for_form.into());
    ui.set_ed_group(p.group.clone().unwrap_or_default().into());
    ui.set_ed_fav(p.fav);
    ui.set_ed_password("".into());
    ui.set_ed_domain(p.domain.clone().unwrap_or_default().into());
    ui.set_ed_auth_note(note.into());
    ui.set_ed_error("".into());
    ui.set_ed_save_label("保存".into());
    ui.set_ed_groups(editor_groups_ui(st));
    if let Some(d) = detail {
        ui.set_ed_jump_note(
            if d.jump_host_count > 0 {
                format!(
                    "已保存 {} 级跳板机（不回显秘密）；留空保留原链，填写或勾选清除后生效",
                    d.jump_host_count
                )
            } else {
                String::new()
            }
            .into(),
        );
        ui.set_ed_privacy(d.privacy);
        ui.set_ed_login_cleanup(d.login_cleanup);
        ui.set_ed_legacy_algorithms(d.legacy_algorithms);
        ui.set_ed_client_banner(d.client_banner.clone().into());
        ui.set_ed_init_commands(d.init_commands.join("\n").into());
        ui.set_ed_color_depth(
            if d.color_depth == 0 {
                String::new()
            } else {
                d.color_depth.to_string()
            }
            .into(),
        );
        ui.set_ed_rdp_resolution(d.rdp_resolution.clone().unwrap_or_default().into());
        ui.set_ed_rdp_fps(d.rdp_fps.map(|v| v.to_string()).unwrap_or_default().into());
        ui.set_ed_auto_restricted_admin(d.auto_enable_restricted_admin);
        ui.set_ed_vnc_username_auth(d.vnc_username_auth);
        if !d.vnc_tls_policy.is_empty() {
            ui.set_ed_vnc_tls_policy(d.vnc_tls_policy.clone().into());
        }
        ui.set_ed_ftps(d.ftps);
        ui.set_ed_ftps_accept_invalid(d.ftps_accept_invalid_certs);
        ui.set_ed_smb_wmi(d.smb_wmi);
        ui.set_ed_smb_share(d.smb_share.clone().into());
        ui.set_ed_agent_fingerprints(d.agent_allowed_fingerprints.join(",").into());
        if let Some(px) = &d.proxy {
            ui.set_ed_proxy_kind(px.kind.clone().into());
            ui.set_ed_proxy_host(px.host.clone().into());
            ui.set_ed_proxy_port(px.port.to_string().into());
            ui.set_ed_proxy_user(px.username.clone().into());
        }
        if let Some(sr) = &d.serial {
            ui.set_ed_serial_baud(sr.baud_rate.to_string().into());
            ui.set_ed_serial_data_bits(sr.data_bits.to_string().into());
            ui.set_ed_serial_stop_bits(sr.stop_bits.to_string().into());
            ui.set_ed_serial_parity(sr.parity.clone().into());
            ui.set_ed_serial_flow(sr.flow_control.clone().into());
        }
    }
    ui.set_editor_open(true);
    st.editor_open = true;
    if p.protocol == Protocol::Serial {
        refresh_editor_serial_ports(ui, st);
    }
    if p.protocol == Protocol::Ssh {
        request_editor_agent_identities(ui, st);
    }
}

fn close_editor(ui: &AppWindow, st: &mut Inner) {
    st.editor_open = false;
    st.editor_service_id = None;
    st.editor_original_auth.clear();
    ui.set_editor_open(false);
    reset_editor_test_ui(ui);
    st.editor_extra_keys.clear();
    st.editor_jump_hosts.clear();
    push_editor_extra_keys_ui(ui, st);
    push_editor_jump_hosts_ui(ui, st);
    reset_editor_agent_ui(ui, st);
    ui.set_ed_key_certificate("".into());
    ui.set_ed_otp_text("".into());
    ui.set_ed_jump_note("".into());
    ui.set_ed_clear_jump_hosts(false);
    ui.set_ed_confirm_login_cleanup(false);
    st.editor_test_token = 0;
    st.editor_test_sig.clear();
    ui.set_ed_error("".into());
    ui.set_ed_password("".into());
    if st.page == 1
        && !st.settings_open
        && !st.prompt_open
        && !st.confirm_open
        && !st.file_editor_open
    {
        terminal::request_focus(st);
        terminal::tick(ui, st);
    }
}

fn editor_protocol(ui: &AppWindow) -> Protocol {
    Protocol::from_form(&ui.get_ed_protocol()).unwrap_or(Protocol::Ssh)
}

fn perform_editor_save(ui: &AppWindow, st: &mut Inner) {
    let proto = editor_protocol(ui);
    let is_edit = st.editor_service_id.is_some();
    let host_in = ui.get_ed_host().trim().to_string();
    // 名称留空默认命名（与旧版分协议规则一致；空白字符也视为留空）：
    // 串口 → 设备名 /「串口设备」；本地 →「本地终端」；其它 → 主机 /「localhost」。
    let name = {
        let raw = ui.get_ed_name();
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            match proto {
                Protocol::Serial => {
                    if host_in.is_empty() {
                        "串口设备".to_string()
                    } else {
                        host_in.clone()
                    }
                }
                Protocol::Local => "本地终端".to_string(),
                _ => {
                    if host_in.is_empty() {
                        "localhost".to_string()
                    } else {
                        host_in.clone()
                    }
                }
            }
        }
    };
    let port_in = ui.get_ed_port().to_string();
    let user_in = ui.get_ed_user().trim().to_string();
    let auth_form = ui.get_ed_auth().to_string();
    let mut password = ui.get_ed_password().to_string();
    let domain_in = ui.get_ed_domain().trim().to_string();
    let group_text = ui.get_ed_group().to_string();
    let fav = ui.get_ed_fav();
    let key_text = ui.get_ed_key_text().to_string();
    let key_passphrase = ui.get_ed_key_passphrase().to_string();
    let key_certificate = ui.get_ed_key_certificate().trim().to_string();
    let otp_text = ui.get_ed_otp_text().trim().to_string();
    let privacy = ui.get_ed_privacy();
    let login_cleanup = ui.get_ed_login_cleanup();
    let legacy_algorithms = ui.get_ed_legacy_algorithms();
    let client_banner = ui.get_ed_client_banner();
    let init_commands: Vec<String> = ui
        .get_ed_init_commands()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let color_depth: u8 = ui
        .get_ed_color_depth()
        .trim()
        .parse::<u8>()
        .ok()
        .filter(|v| matches!(v, 8 | 16 | 24 | 32))
        .unwrap_or(0);
    let rdp_resolution = ui.get_ed_rdp_resolution().trim().to_string();
    let rdp_fps = ui
        .get_ed_rdp_fps()
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|v| matches!(v, 30 | 60));
    let auto_enable_restricted_admin = ui.get_ed_auto_restricted_admin();
    let vnc_username_auth = ui.get_ed_vnc_username_auth();
    let vnc_tls_policy = ui.get_ed_vnc_tls_policy().trim().to_string();
    let ftps = ui.get_ed_ftps();
    let ftps_accept_invalid_certs = ui.get_ed_ftps_accept_invalid();
    let smb_wmi = ui.get_ed_smb_wmi();
    let smb_share = ui.get_ed_smb_share().trim().to_string();
    let agent_allowed_fingerprints = ui.get_ed_agent_fingerprints().trim().to_string();

    if !backend::auth_allowed(proto, &auth_form) {
        ui.set_ed_error("当前协议不支持所选的认证方式".into());
        return;
    }

    // Host / port validation (mirrors the previous demo editor).
    let host = if proto == Protocol::Local {
        if host_in.is_empty() {
            "127.0.0.1".to_string()
        } else {
            host_in
        }
    } else if host_in.is_empty() {
        ui.set_ed_error(
            if proto == Protocol::Serial {
                "串口连接需要填写串口设备（如 COM3）"
            } else {
                "主机 / 地址不能为空"
            }
            .into(),
        );
        return;
    } else {
        host_in
    };
    let port_text = match proto {
        Protocol::Local | Protocol::Serial => String::new(),
        _ => match parse_port(&port_in, proto) {
            Ok(Some(p)) => p.to_string(),
            Ok(None) => proto
                .default_port()
                .map(|p| p.to_string())
                .unwrap_or_default(),
            Err(e) => {
                ui.set_ed_error(e.into());
                return;
            }
        },
    };

    // 认证/凭证校验（与现版 editor 对齐的关键规则）。
    let requires_secret = matches!(
        proto,
        Protocol::Ssh
            | Protocol::Rdp
            | Protocol::Vnc
            | Protocol::Telnet
            | Protocol::Ftp
            | Protocol::Smb
    );
    if auth_form == "nthash" {
        if user_in.is_empty() {
            ui.set_ed_error("NT hash 认证需要填写用户名（RDP / SMB 用户名为必填）".into());
            return;
        }
        if !password.trim().is_empty() {
            match normalize_nt_hash(&password) {
                Ok(n) => password = n,
                Err(e) => {
                    ui.set_ed_error(e.into());
                    return;
                }
            }
        } else if !is_edit {
            ui.set_ed_error("NT hash 认证需要填写 NT hash（或改用密码认证）".into());
            return;
        }
    }
    let has_extra_key = st
        .editor_extra_keys
        .iter()
        .any(|k| !k.content.trim().is_empty());
    if auth_form == "publickey" && !is_edit && key_text.trim().is_empty() && !has_extra_key {
        ui.set_ed_error("私钥认证需要粘贴私钥内容（-----BEGIN ... PRIVATE KEY-----）".into());
        return;
    }
    for (i, k) in st.editor_extra_keys.iter().enumerate() {
        if !k.content.trim().is_empty() && !k.content.contains("PRIVATE KEY-----") {
            ui.set_ed_error(
                format!("私钥 #{} 格式无效：需为 PEM / OpenSSH 私钥全文", i + 2).into(),
            );
            return;
        }
    }
    if !key_text.trim().is_empty() && !key_text.contains("PRIVATE KEY-----") {
        ui.set_ed_error("私钥格式无效：需为 PEM / OpenSSH 私钥全文".into());
        return;
    }
    if !is_edit
        && requires_secret
        && matches!(auth_form.as_str(), "password" | "nthash")
        && password.is_empty()
    {
        ui.set_ed_error(
            if auth_form == "nthash" {
                "NT hash 认证需要填写 NT hash（或改用密码认证）"
            } else if proto == Protocol::Ssh {
                "请输入密码（SSH 也可选择自动 / Agent / 私钥认证）"
            } else {
                "请输入密码"
            }
            .into(),
        );
        return;
    }

    let username = if proto == Protocol::Local && user_in.is_empty() {
        "local".to_string()
    } else {
        user_in
    };
    let group = if group_text.trim().is_empty() {
        None
    } else {
        match validate_group_name(group_text.trim()) {
            Ok(n) => Some(n),
            Err(e) => {
                ui.set_ed_error(format!("分组名无效：{e}").into());
                return;
            }
        }
    };
    let auth_method = backend::auth_method_for(proto, &auth_form);
    let mut keys = Vec::new();
    if proto == Protocol::Ssh && auth_form == "publickey" {
        if !key_text.trim().is_empty() {
            keys.push(PrivateKeyInput {
                content: key_text,
                passphrase: key_passphrase,
                certificate: key_certificate,
            });
        }
        for k in &st.editor_extra_keys {
            if k.content.trim().is_empty() {
                continue;
            }
            keys.push(PrivateKeyInput {
                content: k.content.clone(),
                passphrase: k.passphrase.clone(),
                certificate: k.certificate.trim().to_string(),
            });
        }
    }
    let jump_hosts = if proto == Protocol::Ssh {
        match build_jump_host_inputs(st) {
            Ok(v) => v,
            Err(e) => {
                ui.set_ed_error(e.into());
                return;
            }
        }
    } else {
        Vec::new()
    };
    let clear_jump_hosts = proto == Protocol::Ssh && ui.get_ed_clear_jump_hosts();
    let proxy_kind = ui.get_ed_proxy_kind().trim().to_string();
    let proxy = if proto == Protocol::Ssh && !proxy_kind.is_empty() {
        let p_host = ui.get_ed_proxy_host().trim().to_string();
        if p_host.is_empty() {
            ui.set_ed_error("代理主机不能为空（或选择「直连」清除代理）".into());
            return;
        }
        let p_port_raw = ui.get_ed_proxy_port().trim().to_string();
        let p_port: u16 = if p_port_raw.is_empty() {
            if proxy_kind == "http" {
                8080
            } else {
                1080
            }
        } else {
            match p_port_raw.parse::<u16>() {
                Ok(v) if (1..=65535).contains(&v) => v,
                _ => {
                    ui.set_ed_error("代理端口必须为 1-65535 的数字".into());
                    return;
                }
            }
        };
        Some(ProxyInput {
            kind: proxy_kind,
            host: p_host,
            port: p_port.to_string(),
            username: ui.get_ed_proxy_user().trim().to_string(),
            password: ui.get_ed_proxy_pass().to_string(),
        })
    } else {
        None
    };
    let serial = if proto == Protocol::Serial {
        let baud = ui
            .get_ed_serial_baud()

            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v > 0)
            .unwrap_or(115_200);
        let data_bits = ui
            .get_ed_serial_data_bits()
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|v| matches!(v, 5..=8))
            .unwrap_or(8);
        let stop_bits = ui
            .get_ed_serial_stop_bits()
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|v| matches!(v, 1 | 2))
            .unwrap_or(1);
        let parity = {
            let p = ui.get_ed_serial_parity().trim().to_string();
            if matches!(p.as_str(), "none" | "even" | "odd") {
                p
            } else {
                "none".into()
            }
        };
        let flow = {
            let f = ui.get_ed_serial_flow().trim().to_string();
            if matches!(f.as_str(), "none" | "software" | "hardware") {
                f
            } else {
                "none".into()
            }
        };
        Some(SerialConfigJson {
            name: (!name.trim().is_empty()).then(|| name.trim().to_string()),
            port: host.clone(),
            baud_rate: baud,
            data_bits,
            stop_bits,
            parity,
            flow_control: flow,
        })
    } else {
        None
    };
    let conn = NewConnection {
        name,
        kind: backend::kind_for_protocol(proto),
        host,
        port: port_text,
        username,
        password,
        domain: if proto == Protocol::Rdp {
            domain_in
        } else {
            String::new()
        },
        vnc_username_auth,
        auth_method,
        keys,
        proxy,
        init_commands,
        client_banner: client_banner.trim().to_string(),
        privacy_mode: privacy,
        login_cleanup,
        color_depth,
        auto_enable_restricted_admin: proto == Protocol::Rdp
            && auth_method == 2
            && auto_enable_restricted_admin,
        ftps: proto == Protocol::Ftp && ftps,
        ftps_accept_invalid_certs: proto == Protocol::Ftp && ftps && ftps_accept_invalid_certs,
        group,
        legacy_algorithms: proto == Protocol::Ssh && legacy_algorithms,
        jump_hosts,
        clear_jump_hosts,
        vnc_tls_policy,
        agent_allowed_fingerprints,
        rdp_resolution,
        rdp_fps,
        smb_wmi: proto == Protocol::Smb && smb_wmi,
        serial,
        smb_share,
    };

    let service = st.backend.service();
    let result = match &st.editor_service_id {
        Some(id) => service.update_profile(id, conn).map(|p| (p, true)),
        None => service.create_profile(conn).map(|p| (p, false)),
    };
    match result {
        Ok((dto, was_edit)) => {
            // 一次性 OTP 仅在下一次 SSH 连接握手时由 jsh-ssh 读取并清除。
            if !was_edit && proto == Protocol::Ssh && !otp_text.is_empty() {
                if let Err(e) = st.backend.service().set_ssh_otp(&otp_text) {
                    ui.set_ed_error(format!("设置 OTP 失败：{e}").into());
                    return;
                }
            }
            // Favorites are managed through the tag toggle API.
            if fav != st.editor_original_fav || (!was_edit && fav) {
                let _ = service.toggle_fav(&dto.id);
            }
            let created_name = dto.name.clone();
            // 新建后若当前停留在自定义分组但新连接不在该分组，切到新连接所属分组（避免“保存后消失”）。
            if !was_edit {
                let cur_custom = match st.prefs.connections.group_sel.clone() {
                    GroupSelection::Custom(cur) => Some(cur),
                    _ => None,
                };
                if let Some(cur) = cur_custom {
                    if dto.group.as_deref() != Some(cur.as_str()) {
                        st.prefs.mark_scalar_explicit(ScalarField::GroupSel);
                        st.prefs.connections.group_sel = match &dto.group {
                            Some(g) => GroupSelection::Custom(g.clone()),
                            None => GroupSelection::All,
                        };
                        st.model
                            .set_group_sel(&st.prefs.connections.group_sel.as_storage_value());
                        mark_prefs_dirty(st);
                    }
                }
            }
            close_editor(ui, st);
            reload_home(ui, st);
            if was_edit {
                notify(ui, &st.toast_gen, format!("已保存连接：{created_name}"));
            } else {
                // 与现版「保存并连接」一致：新建保存成功后立即打开对应连接会话。
                notify(ui, &st.toast_gen, format!("已保存连接：{created_name}"));
                if !st.suppress_save_connect_for_test {
                    let model_id = st
                        .model
                        .connections
                        .iter()
                        .find(|c| c.service_id == dto.id)
                        .map(|c| c.id);
                    if let Some(model_id) = model_id {
                        open_profile_session(ui, st, model_id);
                    }
                }
            }
        }
        Err(e) => {
            ui.set_ed_error(e.into());
        }
    }
}

// ── prompts / confirms ────────────────────────────────────────────────────

/// 关闭通用确认框并归还焦点（Esc / 取消按钮共用）。
fn close_confirm(ui: &AppWindow, st: &mut Inner) {
    if let Some(ConfirmAction::SmbEnableRam { .. }) = st.confirm_action.take() {
        st.smb_ram_busy = false;
        st.smb_ram_label.clear();
        push_workspace(ui, st);
    }
    if let Some(ConfirmAction::McpCallTool { server, tool, .. }) = st.confirm_action.take() {
        st.extra_ui.mcp_calling = false;
        st.extra_ui.mcp_call_pending_args = None;
        st.extra_ui.mcp_call_result = format!("[Cancelled] {tool} @ {server}\n用户已取消调用");
        push_extra_ui(ui, st);
    }
    st.confirm_open = false;
    st.confirm_action = None;
    ui.set_confirm_open(false);
    ui.set_confirm_third_label("".into());
    ui.set_confirm_third_primary(false);
    ui.set_confirm_check_label("".into());
    ui.set_confirm_checked(false);
    ui.set_confirm_danger(true);
    restore_focus_if_workspace(st);
    terminal::tick(ui, st);
}

fn show_prompt(
    ui: &AppWindow,
    st: &mut Inner,
    mode: PromptMode,
    title: &str,
    message: &str,
    placeholder: &str,
    confirm_label: &str,
    value: &str,
) {
    terminal::clear_focus(st);
    st.prompt_mode = Some(mode);
    st.prompt_open = true;
    ui.set_prompt_title(title.into());
    ui.set_prompt_message(message.into());
    ui.set_prompt_placeholder(placeholder.into());
    ui.set_prompt_confirm_label(confirm_label.into());
    ui.set_prompt_value(value.into());
    ui.set_prompt_error("".into());
    ui.set_prompt_password(false);
    ui.set_prompt_choices_label("".into());
    ui.set_prompt_choices(model(Vec::<SharedString>::new()));
    ui.set_prompt_open(true);
}

fn close_prompt(ui: &AppWindow, st: &mut Inner) {
    st.prompt_open = false;
    st.prompt_mode = None;
    ui.set_prompt_error("".into());
    ui.set_prompt_open(false);
    ui.set_prompt_value("".into());
    ui.set_prompt_password(false);
    restore_focus_if_workspace(st);
    terminal::tick(ui, st);
}

// ── app shutdown ──────────────────────────────────────────────────────────

fn collect_sids(st: &Inner) -> Vec<String> {
    let mut sids: Vec<String> = st
        .sessions
        .iter()
        .filter_map(|s| s.service_sid.clone())
        .collect();
    // 处于 8 秒撤销窗口的已关闭标签仍占用真实服务会话，退出/销毁窗口时一并关闭。
    for tab in &st.closed_tabs {
        if let Some(sid) = &tab.primary.service_sid {
            sids.push(sid.clone());
        }
        for sec in &tab.secondary {
            if let Some(sid) = &sec.service_sid {
                sids.push(sid.clone());
            }
        }
    }
    sids
}

/// Flush preferences, close live sessions and stop the service runtime.
/// Safe to call multiple times.
pub fn shutdown_app(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    crate::tray::shutdown();
    let (backend, mut sids, pref_err) = {
        let mut st = inner.borrow_mut();
        save_window_geometry_on_exit(ui, &mut st);
        let err = persist_prefs_now(&mut st);
        let sids = collect_sids(&st);
        if let Some(sid) = st.metrics_watched.take() {
            let _ = st.backend.service().set_metrics_watch(&sid, false);
        }
        terminal::shutdown(&mut st);
        (st.backend.clone(), sids, err)
    };
    sids.extend(shutdown_detached_sessions());
    // 事件循环退出后统一释放独立窗口强句柄。
    DETACHED_WINDOWS.with(|reg| reg.borrow_mut().clear());
    if let Some(e) = pref_err {
        eprintln!("[shutdown] {e}");
    }
    backend.shutdown(&sids);
    let _ = ui.hide();
}

// ── wiring ────────────────────────────────────────────────────────────────

macro_rules! on {
    ($ui:ident, $inner:ident, $setter:ident, |$u:ident, $st:ident $(, $arg:ident : $ty:ty)*| $body:block) => {{
        let weak = $ui.as_weak();
        let __inner = $inner.clone();
        $ui.$setter(move |$($arg: $ty),*| {
            let Some(__ui_value) = weak.upgrade() else { return; };
            let $u = &__ui_value;
            let mut __guard = __inner.borrow_mut();
            let _ = &mut __guard;
            let $st = &mut *__guard;
            let _ = &$st;
            $body
        });
    }};
}

fn apply_prefs_to_ui(ui: &AppWindow, st: &mut Inner) {
    let prefs = st.prefs.clone();
    st.model
        .set_group_sel(&prefs.connections.group_sel.as_storage_value());
    st.model.list_compact = prefs.connections.density == ListDensity::Compact;
    let w = prefs.file_panel_width.clamp(220, 640) as f32;
    ui.set_ws_file_width(w);
    let ds = clamp_dialog_size(prefs.settings_dialog_size, None);
    st.dialog_w = ds.w as f32;
    st.dialog_h = ds.h as f32;
    ui.set_settings_dialog_w(st.dialog_w);
    ui.set_settings_dialog_h(st.dialog_h);
}

/// Load service data, apply native preferences and push the initial UI state.
pub fn wire_ui(ui: &AppWindow, backend: Arc<Backend>) -> Rc<RefCell<Inner>> {
    let prefs_issue = backend.prefs_protection();
    let prefs = backend.load_prefs();
    let app_settings = backend.service().get_settings();
    let settings_saved = backend::settings_from_app(&app_settings);
    let ai_saved = backend::AiFormState::from_ai(&app_settings.ai);
    let extra_saved = backend::ExtraFormState::from_app(&app_settings);
    let agent_forwarding = backend.service().get_agent_forwarding();
    let recording_enabled = backend.service().get_session_recording_enabled();
    let vault = backend::vault_snapshot(backend.service());
    let workspaces = backend.service().list_workspaces();
    let dialog = clamp_dialog_size(prefs.settings_dialog_size, None);

    let mut model_state = ConnectionModel::empty();
    model_state.set_group_sel(&prefs.connections.group_sel.as_storage_value());
    model_state.list_compact = prefs.connections.density == ListDensity::Compact;

    let inner = Rc::new(RefCell::new(Inner {
        backend: backend.clone(),
        toast_gen: Rc::new(ToastBus::new()),
        activity_open: false,
        model: model_state,
        prefs,
        prefs_dirty_since: None,
        prefs_save_failed: false,
        prefs_save_error: String::new(),
        window_state: WindowState::new(backend.data_dir()),
        window_geom: None,
        window_state_dirty_since: None,
        app_settings,
        ai_saved: ai_saved.clone(),
        ai_draft: ai_saved,
        ai_test_busy: false,
        ai_test_status: String::new(),
        ai_probe_token: 0,
        ai_fetched_models: Vec::new(),
        extra_saved: extra_saved.clone(),
        extra_draft: extra_saved,
        extra_ui: ExtraUiState::default(),
        update_result: None,
        update_progress: None,
        update_checking: false,
        update_check_silent: false,
        update_updating: false,
        update_error: String::new(),
        update_modal_open: false,
        update_banner_dismissed: false,
        update_download_token: 0,
        smb_ram_busy: false,
        smb_ram_label: String::new(),
        pending_zmodem_notices: Vec::new(),
        tabs_dirty: false,
        auto_json_tree: false,
        last_json_copy: None,
        os_drag_active: false,
        os_drop_pos: None,
        pending_os_drop: Vec::new(),
        os_drop_target_row: -2,
        os_drop_target_dir: String::new(),
        os_drop_hover_row: -2,
        os_drop_hover_since: None,
        os_drop_hover_done_row: -2,
        os_drop_in_panel: false,
        pending_auth_reports: HashMap::new(),
        pending_action_toasts: Vec::new(),
        workspaces,
        vault,
        vault_busy: false,
        vault_token: 0,
        sessions: Vec::new(),
        active_sid: -1,
        next_tab_id: 0,
        next_pane_id: 0,
        page: 0,
        cancelled_pending: Vec::new(),
        orphan_output: HashMap::new(),
        terminal_dirty: false,
        settings_saved: settings_saved.clone(),
        settings_draft: settings_saved.clone(),
        bg_filter: 0,
        term_theme_query: String::new(),
        term_theme_filter: 0,
        terminal_mgr: TerminalManager::new(),
        graphics: crate::graphics::GraphicsManager::new(),
        settings_open: false,
        settings_page: 0,
        scrollback_text: settings_saved.term_scrollback.to_string(),
        dialog_w: dialog.w as f32,
        dialog_h: dialog.h as f32,
        editor_open: false,
        editor_test_token: 0,
        editor_test_sig: String::new(),
        editor_service_id: None,
        editor_original_fav: false,
        editor_original_auth: String::new(),
        editor_extra_keys: Vec::new(),
        editor_jump_hosts: Vec::new(),
        server_mod_open: false,
        server_mod_sid: None,
        server_mod_token: 0,
        server_mod_busy: false,
        server_mod_confirming: None,
        server_mod_loaded: false,
        server_mod_last: None,
        editor_agent_ids: Vec::new(),
        editor_agent_loading: false,
        editor_agent_error: String::new(),
        editor_agent_token: 0,
        prompt_open: false,
        prompt_mode: None,
        confirm_open: false,
        confirm_action: None,
        pending_file_ops: HashMap::new(),
        file_editor: None,
        file_editor_open: false,
        transfers: Vec::new(),
        transfers_dirty: false,
        transfers_last_poll: Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now),
        transfers_last_ui: Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now),
        metrics_watched: None,
        right_panel_input_focused: false,
        agent_forwarding,
        recording_enabled,
        recording_status: String::new(),
        recording_status_at: None,
        forwards_dirty: false,
        forwards_last_poll: Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now),
        command_open: false,
        recording_shortcut: None,
        shortcuts_help_open: false,
        ctx_menu: None,
        pending_term_ctx_menu: None,
        pending_ui_action: None,
        toast_action_kind: 0,
        home_focus_id: -1,
        last_tab_click: None,
        file_panel_focused: false,
        file_clip: None,
        home_search_focused: false,
        file_panel_input_focused: false,
        file_path_input_focused: false,
        suppress_save_connect_for_test: false,
        closed_tabs: VecDeque::new(),
        command_query: String::new(),
        command_selected: 0,
        command_filtered: Vec::new(),
        command_scroll: 0.0,
        command_focus_seq: 0,
        quit_suppressed_for_test: false,
        quit_requested_for_test: false,
        startup_notice: prefs_issue.map(|e| {
            format!("原生偏好文件读取失败，已保护原文件不被覆盖（{e}）；本次使用默认偏好，修复或移走原文件后可重新保存。")
        }),
        detached_window_id: None,
        settings_sync_rev: 0,
    }));

    {
        let mut st = inner.borrow_mut();
        ui.set_settings_dialog_w(st.dialog_w);
        ui.set_settings_dialog_h(st.dialog_h);
        ui.set_ws_file_width(st.prefs.file_panel_width.clamp(220, 640) as f32);
        ui.set_vault_mode(st.vault.mode.clone().into());
        ui.set_vault_initialized(st.vault.initialized);
        ui.set_vault_unlocked(st.vault.unlocked);
        ui.set_vault_busy(false);
        apply_theme(ui, &st.settings_saved);
        reload_home(ui, &mut st);
        push_settings(ui, &st);
        push_workspace(ui, &mut st);
        push_home(ui, &st);
        push_shortcut_ui(ui, &st);
    }

    // ── window controls ───────────────────────────────────────────────────
    on!(ui, inner, on_win_minimize, |ui, _st| {
        ui.window().set_minimized(true);
    });
    on!(ui, inner, on_win_maximize, |ui, st| {
        let next = !ui.get_win_maximized();
        ui.window().set_maximized(next);
        ui.set_win_maximized(next);
        if st.detached_window_id.is_none() {
            st.window_state_dirty_since = Some(Instant::now());
        }
    });
    on!(ui, inner, on_win_close, |ui, st| {
        let _ = handle_window_close_requested(ui, st);
    });
    // ── command palette ───────────────────────────────────────────────────
    on!(ui, inner, on_open_command_palette, |ui, st| {
        open_command_palette(ui, st);
    });
    on!(ui, inner, on_command_close, |ui, st| {
        close_command_palette(ui, st, true);
    });
    on!(
        ui,
        inner,
        on_command_query_edited,
        |ui, st, text: SharedString| {
            command_query_changed(ui, st, text.to_string());
        }
    );
    on!(
        ui,
        inner,
        on_command_selection_moved,
        |ui, st, delta: i32| {
            move_command_selection(ui, st, delta);
        }
    );
    on!(ui, inner, on_command_selection_set, |ui, st, index: i32| {
        set_command_selection(ui, st, index);
    });
    on!(ui, inner, on_command_execute, |ui, st, index: i32| {
        execute_command_at(ui, st, index);
    });

    // ── home ──────────────────────────────────────────────────────────────
    on!(ui, inner, on_search_edited, |ui, st, text: SharedString| {
        st.model.set_search(&text);
        push_home(ui, st);
    });
    on!(ui, inner, on_clear_search, |ui, st| {
        st.model.set_search("");
        ui.set_search_text("".into());
        push_home(ui, st);
    });
    on!(ui, inner, on_group_selected, |ui, st, key: SharedString| {
        st.prefs.mark_scalar_explicit(ScalarField::GroupSel);
        st.model.set_group_sel(&key);
        if let Some(e) = persist_prefs_now(st) {
            notify(ui, &st.toast_gen, e);
        }
        push_home(ui, st);
    });
    on!(ui, inner, on_proto_changed, |ui, st, tab: i32| {
        st.model.set_proto_tab(tab.max(0) as usize);
        push_home(ui, st);
    });
    on!(ui, inner, on_sort_changed, |ui, st, mode: i32| {
        st.model.set_sort_mode(mode);
        push_home(ui, st);
    });
    on!(ui, inner, on_density_changed, |ui, st, compact: bool| {
        st.prefs.mark_scalar_explicit(ScalarField::Density);
        st.model.list_compact = compact;
        if let Some(e) = persist_prefs_now(st) {
            notify(ui, &st.toast_gen, e);
        }
        push_home(ui, st);
    });
    on!(ui, inner, on_toggle_fav, |ui, st, id: i32| {
        let Some(conn) = st.model.find(id).cloned() else {
            return;
        };
        match st.backend.service().toggle_fav(&conn.service_id) {
            Ok(fav) => {
                reload_home(ui, st);
                notify(
                    ui,
                    &st.toast_gen,
                    if fav {
                        format!("已收藏「{}」", conn.name)
                    } else {
                        format!("已取消收藏「{}」", conn.name)
                    },
                );
            }
            Err(e) => {
                notify(ui, &st.toast_gen, format!("切换收藏失败：{e}"));
            }
        }
    });
    on!(ui, inner, on_connect, |ui, st, id: i32| {
        open_profile_session(ui, st, id);
    });
    on!(ui, inner, on_new_connection, |ui, st| {
        open_editor_new(ui, st);
    });
    on!(ui, inner, on_edit_connection, |ui, st, id: i32| {
        open_editor_edit(ui, st, id);
    });
    on!(ui, inner, on_set_connection_group, |ui, st, id: i32| {
        let Some(conn) = st.model.find(id).cloned() else {
            return;
        };
        let names: Vec<String> = st.model.custom_group_names();
        let msg = if names.is_empty() {
            "输入分组名（1-40 字符）；留空则清除该连接的分组标记。".to_string()
        } else {
            format!(
                "选择已有分组（{}），或在下方输入新分组名；留空则清除该连接的分组标记。",
                names.join(" / ")
            )
        };
        show_prompt(
            ui,
            st,
            PromptMode::SetGroup {
                service_id: conn.service_id.clone(),
                profile_name: conn.name.clone(),
            },
            "设置分组",
            &msg,
            "输入分组名（留空清除）",
            "保存",
            conn.group.as_deref().unwrap_or(""),
        );
        // 可选已有分组列表（与现版 PromptDialog choices 对齐）
        let mut choices: Vec<SharedString> =
            names.iter().cloned().map(SharedString::from).collect();
        choices.push("不分组（清除分组）".into());
        ui.set_prompt_choices_label("选择已有分组".into());
        ui.set_prompt_choices(model(choices));
    });
    on!(ui, inner, on_delete_connection, |ui, st, id: i32| {
        let Some(conn) = st.model.find(id).cloned() else {
            return;
        };
        match st.backend.service().delete_profile(&conn.service_id) {
            Ok(()) => {
                reload_home(ui, st);
                notify(ui, &st.toast_gen, format!("已删除连接：{}", conn.name));
            }
            Err(e) => {
                notify(ui, &st.toast_gen, format!("删除连接失败：{e}"));
            }
        }
    });
    on!(ui, inner, on_new_group, |ui, st| {
        show_prompt(
            ui,
            st,
            PromptMode::NewGroup,
            "新建分组",
            "分组名 1-40 字符；若分组已存在，将直接切换到该分组。",
            "例如：生产环境",
            "新建",
            "",
        );
    });
    on!(ui, inner, on_rename_group, |ui, st, name: SharedString| {
        show_prompt(
            ui,
            st,
            PromptMode::RenameGroup(name.to_string()),
            "重命名分组",
            "该分组下的连接会同步移动到新分组。",
            "输入新的分组名称",
            "重命名",
            &name,
        );
    });
    on!(ui, inner, on_delete_group, |ui, st, name: SharedString| {
        terminal::clear_focus(st);
        let name = name.to_string();
        st.confirm_action = Some(ConfirmAction::DeleteGroup(name.clone()));
        st.confirm_open = true;
        ui.set_confirm_third_label("".into());
        ui.set_confirm_title("删除分组".into());
        ui.set_confirm_message(
            format!("删除分组「{name}」？该分组下的连接会保留，但会被清除分组标记。").into(),
        );
        ui.set_confirm_label("删除分组".into());
        ui.set_confirm_open(true);
    });
    on!(ui, inner, on_more_action, |ui, st, action: i32| {
        match action {
            0 => {
                // Export profiles JSON (no credentials) into <data_dir>/export/.
                match st.backend.service().export_profiles() {
                    Ok(json) => {
                        let dir = st.backend.data_dir().join("export");
                        let secs = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let path = dir.join(format!("jokershell-profiles-{secs}.json"));
                        let res =
                            std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, json));
                        match res {
                            Ok(()) => notify(
                                ui,
                                &st.toast_gen,
                                format!("已导出连接（不含凭证）：{}", path.display()),
                            ),
                            Err(e) => notify(ui, &st.toast_gen, format!("导出连接失败：{e}")),
                        }
                    }
                    Err(e) => notify(ui, &st.toast_gen, format!("导出连接失败：{e}")),
                }
            }
            1 => {
                if let Some(path) = native_pick_file(
                    ui,
                    st,
                    "导入连接（JSON / ~/.ssh/config）",
                    &[FileFilter::new("连接配置 (JSON / SSH config)", &["*.json", "config", "*.*"])],
                ) {
                    import_profiles_json_file(ui, st, &path);
                }
            }
            2 => show_prompt(
                ui,
                st,
                PromptMode::SaveWorkspace,
                "保存工作区",
                "保存当前标签布局，之后可从「更多 → 工作区」一键恢复。",
                "例如：开发环境",
                "保存",
                "",
            ),
            3 => {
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
            _ => {}
        }
    });
    on!(
        ui,
        inner,
        on_load_workspace,
        |ui, st, name: SharedString| {
            let name = name.to_string();
            match st.backend.service().load_workspace(&name) {
                Ok(()) => {
                    st.workspaces = st.backend.service().list_workspaces();
                    push_home(ui, st);
                    notify(
                        ui,
                        &st.toast_gen,
                        format!("已加载工作区：{name}（请重新打开对应连接）"),
                    );
                }
                Err(e) => notify(ui, &st.toast_gen, format!("加载工作区失败：{e}")),
            }
        }
    );
    on!(ui, inner, on_open_local_terminal, |ui, st| {
        open_local_tab(ui, st);
    });
    on!(ui, inner, on_reset_filters, |ui, st| {
        st.model.set_search("");
        st.prefs.mark_scalar_explicit(ScalarField::GroupSel);
        st.model.set_group_sel("all");
        st.model.set_proto_tab(0);
        st.model.set_sort_mode(0);
        ui.set_search_text("".into());
        let _ = persist_prefs_now(st);
        push_home(ui, st);
    });
    on!(ui, inner, on_open_settings, |ui, st| {
        open_settings(ui, st, 0);
    });
    on!(ui, inner, on_goto_workspace, |ui, st| {
        if !st.sessions.is_empty() {
            st.page = 1;
            terminal::request_focus(st);
            push_workspace(ui, st);
            push_home(ui, st);
        }
    });
    on!(ui, inner, on_check_update, |ui, st| {
        st.update_modal_open = true;
        st.update_banner_dismissed = true;
        if st.update_result.is_none() && !st.update_checking {
            start_update_check(ui, st, false);
        } else {
            push_update_ui(ui, st);
        }
    });
    on!(ui, inner, on_update_open, |ui, st| {
        st.update_modal_open = true;
        if st.update_result.is_none() && !st.update_checking {
            start_update_check(ui, st, false);
        } else {
            push_update_ui(ui, st);
        }
    });
    on!(ui, inner, on_update_close, |ui, st| {
        st.update_modal_open = false;
        push_update_ui(ui, st);
    });
    on!(ui, inner, on_update_check, |ui, st| {
        start_update_check(ui, st, false);
    });
    on!(ui, inner, on_update_start, |ui, st| {
        start_update_download(ui, st);
    });
    on!(ui, inner, on_update_open_release, |ui, st| {
        let Some(url) = st
            .update_result
            .as_ref()
            .map(|r| r.release_url.clone())
            .filter(|u| !u.is_empty())
        else {
            notify(ui, &st.toast_gen, "当前没有可打开的 Release 页面");
            return;
        };
        match crate::updater::open_external_url(&url) {
            Ok(()) => notify(ui, &st.toast_gen, "已在系统浏览器打开 GitHub Release"),
            Err(e) => notify(ui, &st.toast_gen, format!("打开 Release 页面失败：{e}")),
        }
    });
    on!(ui, inner, on_update_dismiss_banner, |ui, st| {
        st.update_banner_dismissed = true;
        push_update_ui(ui, st);
    });

    // ── workspace ─────────────────────────────────────────────────────────
    on!(ui, inner, on_tab_selected, |ui, st, id: i32| {
        // 在连接管理页（page == 0）点击任意会话标签（含当前已激活标签），直接返回工作区并切到该标签。
        if st.page == 0 {
            st.last_tab_click = None;
            switch_to_tab(ui, st, id);
            return;
        }
        let now = Instant::now();
        let is_double_click = st.detached_window_id.is_none()
            && st
                .last_tab_click
                .is_some_and(|(t, prev_id)| prev_id == id && now.duration_since(t) <= Duration::from_millis(450));
        if is_double_click {
            st.last_tab_click = None;
            st.page = 0;
            st.right_panel_input_focused = false;
            terminal::clear_focus(st);
            push_home(ui, st);
            push_workspace(ui, st);
            return;
        }
        st.last_tab_click = Some((now, id));
        if st.active_sid != id {
            switch_to_tab(ui, st, id);
        }
    });
    on!(ui, inner, on_tab_closed, |ui, st, id: i32| {
        close_tab(ui, st, id);
    });
    on!(
        ui,
        inner,
        on_tab_drag_ended,
        |ui, st, id: i32, dx: f32, dy: f32| {
            // 优先用系统屏幕指针位置与窗口外框判定是否真正拖出窗口/落入主窗口，
            // 避免在本窗口内轻微纵向抖动就误拆窗；无窗口句柄（headless/非 Windows）回退位移阈值。
            let drop_decision = evaluate_tab_drop_target(ui, st, dy);
            match drop_decision {
                TabDropDecision::MergeToMain => {
                    merge_detached_to_main(ui, st);
                }
                TabDropDecision::Detach => {
                    switch_to_tab(ui, st, id);
                    if !detach_leaf_to_window(ui, st, None) {
                        notify(ui, &st.toast_gen, "当前标签无法分离到独立窗口");
                    }
                }
                TabDropDecision::Reorder => {
                    if dx > 40.0 {
                        move_tab_order(st, id, 1);
                        push_workspace(ui, st);
                    } else if dx < -40.0 {
                        move_tab_order(st, id, -1);
                        push_workspace(ui, st);
                    }
                }
            }
        }
    );
    on!(ui, inner, on_tab_move, |ui, st, id: i32, delta: i32| {
        move_tab_order(st, id, delta);
        push_workspace(ui, st);
    });
    on!(ui, inner, on_tab_detach, |ui, st, id: i32| {
        // 标签拖出标签栏：切到该标签后把当前叶分离为独立窗口（headless 自测不弹真实窗口）。
        switch_to_tab(ui, st, id);
        if !detach_leaf_to_window(ui, st, None) {
            notify(ui, &st.toast_gen, "当前标签无法分离到独立窗口");
        }
    });
    on!(ui, inner, on_new_tab, |ui, st| {
        if st.detached_window_id.is_some() {
            notify(ui, &st.toast_gen, "独立窗口暂不支持新建标签，请回到主窗口操作");
            return;
        }
        if let Some(idx) = st.active_index() {
            let tab_id = st.sessions[idx].id;
            duplicate_session_by_id(ui, st, tab_id);
        } else {
            open_local_tab(ui, st);
        }
    });
    on!(ui, inner, on_back_home, |ui, st| {
        st.page = 0;
        st.right_panel_input_focused = false;
        terminal::clear_focus(st);
        push_home(ui, st);
        push_workspace(ui, st);
    });
    on!(ui, inner, on_merge_to_main, |ui, st| {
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
                ui.set_confirm_title("放弃未保存的修改并合并窗口".into());
                ui.set_confirm_message(
                    format!("文件「{name}」有未保存的修改，合并回主窗口后将丢失。").into(),
                );
                ui.set_confirm_label("放弃修改并合并".into());
                ui.set_confirm_open(true);
            } else {
                merge_detached_to_main(ui, st);
            }
        }
    });
    // ── split panes (two-pane workspace) ──────────────────────────────────
    on!(ui, inner, on_pane_split, |ui, st, direction: i32| {
        split_active_pane(ui, st, direction);
    });
    on!(ui, inner, on_pane_focus, |ui, st, pane: i32| {
        focus_pane_callback(ui, st, pane);
    });
    on!(ui, inner, on_pane_close, |ui, st, pane: i32| {
        close_pane_callback(ui, st, pane);
    });
    on!(ui, inner, on_pane_ratio_changed, |ui, st, ratio: f32| {
        ratio_changed_callback(ui, st, ratio);
    });
    on!(
        ui,
        inner,
        on_pane_divider_ratio_changed,
        |ui, st, split_id: i32, ratio: f32| {
            divider_ratio_changed(ui, st, split_id, ratio);
        }
    );
    on!(
        ui,
        inner,
        on_pane_leaf_split,
        |ui, st, leaf_id: i32, direction: i32| {
            split_leaf_by_id(ui, st, leaf_id, direction);
        }
    );
    on!(ui, inner, on_pane_leaf_close, |ui, st, leaf_id: i32| {
        close_leaf_by_id(ui, st, leaf_id);
    });
    on!(ui, inner, on_pane_leaf_focus, |ui, st, leaf_id: i32| {
        focus_leaf_callback(ui, st, leaf_id);
    });
    on!(ui, inner, on_pane_leaf_detach, |ui, st, leaf_id: i32| {
        crate::app::detach_leaf_to_window(ui, st, Some(leaf_id));
    });
    on!(ui, inner, on_pane_leaf_new_local, |ui, st, leaf_id: i32| {
        new_local_in_leaf(ui, st, leaf_id);
    });
    on!(
        ui,
        inner,
        on_pane_leaf_move,
        |ui, st, leaf_id: i32, source_id: i32| {
            move_session_into_leaf(ui, st, leaf_id, source_id);
        }
    );
    on!(
        ui,
        inner,
        on_pane_leaf_connect,
        |ui, st, leaf_id: i32, profile_id: i32| {
            connect_profile_in_leaf(ui, st, leaf_id, profile_id);
        }
    );
    on!(ui, inner, on_pane_empty_new_local, |ui, st, pane: i32| {
        if let Some(leaf_id) = leaf_at_slot(st, pane.max(0) as usize) {
            new_local_in_leaf(ui, st, leaf_id);
        }
    });
    on!(
        ui,
        inner,
        on_pane_empty_move,
        |ui, st, pane: i32, source_id: i32| {
            if let Some(leaf_id) = leaf_at_slot(st, pane.max(0) as usize) {
                move_session_into_leaf(ui, st, leaf_id, source_id);
            }
        }
    );
    on!(
        ui,
        inner,
        on_pane_pointer,
        |ui, st, pane: i32, x: f32, y: f32, event: slint::language::PointerEvent| {
            let slot = pane.max(0) as usize;
            if let Some(leaf_id) = leaf_at_slot(st, slot) {
                if set_active_leaf_state(st, leaf_id) {
                    terminal::request_focus(st);
                    push_workspace(ui, st);
                }
            }
            terminal::on_pointer(ui, st, x, y, &event);
        }
    );
    on!(
        ui,
        inner,
        on_pane_motion,
        |ui, st, pane: i32, x: f32, y: f32| {
            let slot = pane.max(0) as usize;
            terminal::on_motion_in_slot(ui, st, slot, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_pane_wheel,
        |ui,
         st,
         pane: i32,
         x: f32,
         y: f32,
         delta: f32,
         modifiers: slint::language::KeyboardModifiers| {
            let slot = pane.max(0) as usize;
            terminal::on_wheel_in_slot(ui, st, slot, x, y, delta, &modifiers);
        }
    );
    on!(
        ui,
        inner,
        on_pane_scroll_to,
        |ui, st, pane: i32, fraction: f32| {
            let slot = pane.max(0) as usize;
            terminal::on_scroll_to_in_slot(ui, st, slot, fraction);
        }
    );
    on!(
        ui,
        inner,
        on_pane_focus_changed,
        |ui, st, pane: i32, focused: bool| {
            let slot = pane.max(0) as usize;
            terminal::on_pane_focus_changed(ui, st, slot, focused);
        }
    );
    on!(
        ui,
        inner,
        on_pane_geometry,
        |ui, st, pane: i32, width: f32, height: f32, x: f32, y: f32| {
            let slot = pane.max(0) as usize;
            terminal::on_pane_geometry(ui, st, slot, width, height, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_pane_search_changed,
        |ui, st, pane: i32, text: SharedString| {
            let slot = pane.max(0) as usize;
            terminal::search_changed_in_slot(ui, st, slot, text.to_string());
        }
    );
    on!(ui, inner, on_pane_search_next, |ui, st, pane: i32| {
        let slot = pane.max(0) as usize;
        terminal::search_next_in_slot(ui, st, slot);
    });
    on!(ui, inner, on_pane_search_prev, |ui, st, pane: i32| {
        let slot = pane.max(0) as usize;
        terminal::search_prev_in_slot(ui, st, slot);
    });
    on!(ui, inner, on_pane_search_close, |ui, st, pane: i32| {
        let slot = pane.max(0) as usize;
        terminal::close_search_in_slot(ui, st, slot);
    });
    on!(
        ui,
        inner,
        on_pane_search_open_request,
        |ui, st, pane: i32| {
            let slot = pane.max(0) as usize;
            terminal::open_search_in_slot(ui, st, slot);
        }
    );
    on!(ui, inner, on_toggle_files, |ui, st| {
        toggle_files_active(ui, st);
    });
    on!(ui, inner, on_toggle_panel, |ui, st, panel: i32| {
        st.right_panel_input_focused = false;
        if let Some(idx) = st.active_index() {
            let allowed = match panel {
                1 => st.sessions[idx].can_monitor(),
                3 => st.sessions[idx].can_forward(),
                2 | 4 => true,
                _ => false,
            };
            if allowed {
                st.sessions[idx].right_panel = if st.sessions[idx].right_panel == panel {
                    0
                } else {
                    panel
                };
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
    });
    on!(ui, inner, on_close_panel, |ui, st| {
        st.right_panel_input_focused = false;
        if let Some(idx) = st.active_index() {
            st.sessions[idx].right_panel = 0;
        }
        push_workspace(ui, st);
    });
    fn commit_file_path(ui: &AppWindow, st: &mut Inner, path: SharedString) {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (proto, tree_view) = (st.sessions[idx].protocol, st.sessions[idx].file_view_tree);
        let raw = path.trim().to_string();
        let root_default = match proto {
            Protocol::Local if cfg!(windows) => "@drives".to_string(),
            _ => "/".to_string(),
        };
        let normalized = if raw.is_empty() {
            root_default.clone()
        } else {
            raw
        };

        // 跨平台目录树跳转：本地会话在树视图下始终保留顶级根（Windows 为 @drives「此电脑」含全部盘符，
        // macOS/Linux 为 `/`），自动展开祖先链并选中目标目录，避免跳转后丢失其它盘符或父级目录。
        if proto == Protocol::Local && tree_view && normalized != root_default {
            let candidate = std::path::PathBuf::from(&normalized);
            if !candidate.exists() {
                notify(ui, &st.toast_gen, format!("路径不存在：{normalized}"));
                push_file_panel(ui, st);
                return;
            }
            let target_dir = if candidate.is_dir() {
                candidate
            } else {
                candidate.parent().map(|p| p.to_path_buf()).unwrap_or(candidate)
            };
            let canonical = std::fs::canonicalize(&target_dir)
                .map(|p| {
                    let s = p.to_string_lossy().to_string();
                    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
                })
                .unwrap_or_else(|_| target_dir.to_string_lossy().to_string());

            // 构造从顶级根到目标目录的祖先链（如 @drives -> C:\ -> C:\PerfLogs 或 / -> /etc -> /etc/nginx）。
            let mut chain: Vec<String> = Vec::new();
            let mut cur = canonical.clone();
            for _ in 0..64 {
                chain.push(cur.clone());
                if cur == root_default {
                    break;
                }
                let p = parent_path(Protocol::Local, &cur);
                if p == cur || p.is_empty() {
                    if cur != root_default {
                        chain.push(root_default.clone());
                    }
                    break;
                }
                cur = p;
            }
            chain.reverse();

            let backend = st.backend.clone();
            {
                let s = &mut st.sessions[idx];
                s.file_path = root_default.clone();
                s.file_error = None;
                for anc in &chain {
                    if let Ok(items) = local_entries(&backend, anc) {
                        s.tree_children.insert(anc.clone(), items);
                        s.tree_expanded.insert(anc.clone());
                    }
                }
                rebuild_tree_files(s);
                let found = s.files.iter().position(|f| {
                    if cfg!(windows) {
                        f.path.eq_ignore_ascii_case(&canonical)
                    } else {
                        f.path == canonical
                    }
                });
                s.tree_selected = found.map(|i| i as i32).unwrap_or(-1);
            }
            push_file_panel(ui, st);
            if st.sessions[idx].tree_selected >= 0 {
                ui.set_ws_file_reveal_index(st.sessions[idx].tree_selected);
                ui.set_ws_file_reveal_tick(ui.get_ws_file_reveal_tick().wrapping_add(1));
            }
            return;
        }

        // 跨平台目录树跳转：远端（SSH/FTP/SMB）在树视图下同样保留根 `/`，自动展开祖先链并按需加载未缓存目录。
        if proto != Protocol::Local && tree_view {
            let clean = if normalized == "/" {
                "/".to_string()
            } else {
                normalized.trim_end_matches('/').to_string()
            };
            let mut chain: Vec<String> = Vec::new();
            let mut cur = clean.clone();
            for _ in 0..64 {
                chain.push(cur.clone());
                if cur == "/" || cur.is_empty() {
                    break;
                }
                let p = parent_path(proto, &cur);
                if p == cur || p.is_empty() {
                    if cur != "/" {
                        chain.push("/".to_string());
                    }
                    break;
                }
                cur = p;
            }
            chain.reverse();

            let backend = st.backend.clone();
            let sid = st.sessions[idx].service_sid.clone();
            {
                let s = &mut st.sessions[idx];
                s.file_path = "/".to_string();
                s.file_error = None;
                for anc in &chain {
                    s.tree_expanded.insert(anc.clone());
                }
                if let Some(sid) = sid {
                    for anc in &chain {
                        if !s.tree_children.contains_key(anc) && !s.tree_loading.contains(anc) {
                            let token = backend.next_token();
                            s.tree_pending.insert(token, anc.clone());
                            s.tree_loading.insert(anc.clone());
                            backend.spawn_list_dir(sid.clone(), anc.clone(), token, proto);
                        }
                    }
                }
                rebuild_tree_files(s);
                let found = s.files.iter().position(|f| f.path == clean);
                s.tree_selected = found.map(|i| i as i32).unwrap_or(-1);
            }
            push_file_panel(ui, st);
            if st.sessions[idx].tree_selected >= 0 {
                ui.set_ws_file_reveal_index(st.sessions[idx].tree_selected);
                ui.set_ws_file_reveal_tick(ui.get_ws_file_reveal_tick().wrapping_add(1));
            }
            return;
        }

        {
            let s = &mut st.sessions[idx];
            s.file_path = normalized.clone();
            s.tree_selected = -1;
            s.files.clear();
            s.file_error = None;
        }
        if ui.get_ws_file_path() != normalized {
            ui.set_ws_file_path(normalized.into());
        }
        load_active_dir(ui, st, None);
    }
    on!(
        ui,
        inner,
        on_file_path_edited,
        |ui, st, path: SharedString| {
            // 兼容旧回调：等价于提交路径草稿。
            commit_file_path(ui, st, path);
        }
    );
    on!(ui, inner, on_file_path_commit, |ui, st, path: SharedString| {
        commit_file_path(ui, st, path);
    });
    on!(ui, inner, on_file_path_cancel, |ui, st| {
        // 草稿由 UI 恢复为当前已加载路径；这里不改目录、不清空展开状态，只刷新过滤提示。
        st.file_path_input_focused = false;
        push_file_panel(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_path_focus_changed,
        |ui, st, focused: bool| {
            let _ = ui;
            st.file_path_input_focused = focused;
        }
    );
    on!(ui, inner, on_file_width_reset, |ui, st| {
        st.prefs.mark_scalar_explicit(ScalarField::FilePanelWidth);
        st.prefs.file_panel_width = 272;
        ui.set_ws_file_width(272.0);
        mark_prefs_dirty(st);
    });
    on!(
        ui,
        inner,
        on_file_filter_edited,
        |ui, st, text: SharedString| {
            if let Some(idx) = st.active_index() {
                st.sessions[idx].file_filter = text.to_string();
                // Filtering re-indexes the flat row list; clear selection so the
                // highlighted row and operation target never point at a stale index.
                st.sessions[idx].tree_selected = -1;
                expand_ancestors_for_filter(&mut st.sessions[idx]);
                rebuild_tree_files(&mut st.sessions[idx]);
            }
            push_file_panel(ui, st);
        }
    );
    on!(ui, inner, on_file_selected, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if index < 0 {
            let old_sel = st.sessions[idx].tree_selected;
            st.sessions[idx].tree_selected = -1;
            if !update_file_selection_in_place(ui, st, old_sel, -1) {
                push_file_panel(ui, st);
            }
            return;
        }
        let Some(item) = st.sessions[idx].files.get(index as usize).cloned() else {
            return;
        };
        if item.is_dir && st.sessions[idx].file_view_tree {
            // 目录树视图：单击目录行即选中并展开/折叠（懒加载子目录）。
            st.sessions[idx].tree_selected = index;
            toggle_tree_expand(ui, st, idx, &item.path);
        } else if item.is_dir {
            load_active_dir(ui, st, Some(item.path));
        } else {
            let old_sel = st.sessions[idx].tree_selected;
            st.sessions[idx].tree_selected = index;
            if !update_file_selection_in_place(ui, st, old_sel, index) {
                push_file_panel(ui, st);
            }
        }
    });
    on!(ui, inner, on_file_view_changed, |ui, st, tree: bool| {
        if let Some(idx) = st.active_index() {
            let current_dir = file_operation_target_dir(&st.sessions[idx]);
            st.sessions[idx].file_view_tree = tree;
            st.sessions[idx].tree_selected = -1;
            if tree {
                // 切回目录树模式：恢复顶级根（本地 Windows 为 @drives，其余为 /），并自动展开到当前目录。
                commit_file_path(ui, st, current_dir.into());
                return;
            } else {
                // 切到平铺列表模式：展示当前焦点目录内容。
                st.sessions[idx].file_path = current_dir.clone();
                if !st.sessions[idx].tree_children.contains_key(&current_dir) {
                    load_dir_for_index(ui, st, idx, Some(current_dir));
                    return;
                }
                expand_ancestors_for_filter(&mut st.sessions[idx]);
                rebuild_tree_files(&mut st.sessions[idx]);
            }
        }
        push_file_panel(ui, st);
    });
    on!(ui, inner, on_file_toggle_hidden, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        {
            let s = &mut st.sessions[idx];
            s.file_show_hidden = !s.file_show_hidden;
            s.tree_selected = -1;
            expand_ancestors_for_filter(s);
            rebuild_tree_files(s);
        }
        push_file_panel(ui, st);
    });
    on!(ui, inner, on_file_toggle_follow_cwd, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (enabled, cwd_now) = {
            let s = &mut st.sessions[idx];
            s.file_follow_cwd = !s.file_follow_cwd;
            (s.file_follow_cwd, s.cwd.clone())
        };
        if enabled && !cwd_now.is_empty() && (cwd_now.starts_with('/') || (cwd_now.len() >= 2 && cwd_now.as_bytes()[1] == b':')) {
            st.sessions[idx].last_synced_cwd = cwd_now.clone();
            commit_file_path(ui, st, cwd_now.into());
        } else {
            push_file_panel(ui, st);
        }
        notify(
            ui,
            &st.toast_gen,
            if enabled {
                "已开启：文件面板将自动跟随终端目录"
            } else {
                "已关闭：文件面板不再自动跟随终端目录"
            },
        );
    });
    on!(ui, inner, on_file_collapse_all, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        {
            let s = &mut st.sessions[idx];
            s.tree_expanded.clear();
            s.tree_selected = -1;
            rebuild_tree_files(s);
        }
        push_file_panel(ui, st);
    });
    on!(ui, inner, on_file_cycle_sort, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        {
            let s = &mut st.sessions[idx];
            s.file_sort_mode = (s.file_sort_mode + 1).rem_euclid(4);
            s.tree_selected = -1;
            expand_ancestors_for_filter(s);
            rebuild_tree_files(s);
        }
        push_file_panel(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_crumb_selected,
        |ui, st, target: SharedString| {
            let Some(idx) = st.active_index() else {
                return;
            };
            let target = target.trim().to_string();
            if target.is_empty() {
                return;
            }
            {
                let s = &mut st.sessions[idx];
                s.file_filter.clear();
                s.tree_selected = -1;
            }
            commit_file_path(ui, st, target.into());
        }
    );
    on!(ui, inner, on_file_props, |ui, st| {
        open_file_props(ui, st);
    });
    on!(ui, inner, on_file_props_close, |ui, _st| {
        ui.set_file_props_open(false);
    });
    on!(ui, inner, on_file_props_copy_name, |ui, st| {
        let name = ui.get_file_props_name().to_string();
        if name.is_empty() {
            return;
        }
        match copy_to_clipboard(&name) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制文件名：{name}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制文件名失败：{e}")),
        }
    });
    on!(
        ui,
        inner,
        on_file_props_apply_chmod,
        |ui, st, mode_str: SharedString| {
            let raw = mode_str.trim();
            let parsed = u32::from_str_radix(raw, 8).ok().filter(|&m| m <= 0o7777);
            let Some(mode) = parsed else {
                notify(
                    ui,
                    &st.toast_gen,
                    format!("权限格式无效（请输入 3~4 位八进制，如 0755 或 644）：{raw}"),
                );
                return;
            };
            let path = ui.get_file_props_path().to_string();
            let Some(idx) = st.active_index() else {
                return;
            };
            let (proto, sid) = (st.sessions[idx].protocol, st.sessions[idx].service_sid.clone());
            if proto != Protocol::Ssh {
                notify(ui, &st.toast_gen, "仅 SFTP 会话支持修改 POSIX 权限");
                return;
            }
            let token = st.backend.next_token();
            st.pending_file_ops.insert(
                token,
                PendingFileOp {
                    tab_id: Some(st.sessions[idx].id),
                    refresh_dir: false,
                },
            );
            st.backend.spawn_file_job(
                token,
                FileJob::Chmod {
                    proto,
                    sid,
                    path,
                    mode,
                },
            );
            ui.set_file_props_perms(format!("{:04o}", mode).into());
        }
    );
    on!(ui, inner, on_file_upload_dir, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if !matches!(proto, Protocol::Ssh | Protocol::Ftp | Protocol::Smb) {
            notify(ui, &st.toast_gen, "目录递归上传仅支持 SFTP / FTP / SMB 会话");
            return;
        }
        let Some(sid) = sid else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法上传目录");
            return;
        };
        let Some(local) = native_pick_folder(ui, st, "上传目录：选择本机源目录") else {
            return;
        };
        spawn_file_job_ui(
            st,
            FileJob::UploadDir {
                proto,
                sid: Some(sid),
                local_path: local.to_string_lossy().to_string(),
                remote_dir: dir,
            },
            Some(tab_id),
            true,
        );
    });
    on!(ui, inner, on_file_drag_out, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if index < 0 {
            return;
        }
        let Some(item) = st.sessions[idx].files.get(index as usize).cloned() else {
            return;
        };
        let proto = st.sessions[idx].protocol;
        if proto != Protocol::Local {
            // 远端文件/目录拖出（SFTP / FTP / SMB）：跨平台统一进入下载选择流程。
            begin_item_download(ui, st, idx, &item);
            return;
        }
        if item.path.is_empty() || item.path == "@drives" || !std::path::Path::new(&item.path).exists() {
            notify(ui, &st.toast_gen, "拖出项目不存在或不可访问");
            return;
        }
        let paths = vec![item.path.clone()];
        let headless = HEADLESS_TEST.with(|h| h.get());
        if headless {
            match jsh_clipboard::write_files(&paths) {
                Ok(n) => notify(
                    ui,
                    &st.toast_gen,
                    format!("已复制 {n} 项文件到系统剪贴板（拖出）"),
                ),
                Err(e) => notify(ui, &st.toast_gen, format!("拖出文件失败：{e}")),
            }
            return;
        }
        // 必须释放 RefCell<Inner> 借用后再进入 Win32 OLE DoDragDrop 嵌套消息循环，
        // 否则拖出期间 20ms UI 定时器与窗口事件重入会导致 RefCell 借用冲突或界面卡死。
        // macOS / Linux 尚无原生跨进程拖出句柄时自动回退到系统文件剪贴板（NSPasteboard / text/uri-list）。
        let weak_ui = ui.as_weak();
        let toast_gen = st.toast_gen.clone();
        slint::Timer::single_shot(Duration::from_millis(0), move || {
            let msg = match jsh_clipboard::start_file_drag(&paths) {
                Ok(true) => "已拖出复制 1 个项目到文件管理器".to_string(),
                Ok(false) => "已取消拖出项目".to_string(),
                Err(drag_err) => match jsh_clipboard::write_files(&paths) {
                    Ok(n) => format!(
                        "系统拖出回退剪贴板（{drag_err}）：已复制 {n} 项，可按 {} 粘贴",
                        if cfg!(target_os = "macos") { "Cmd+V" } else { "Ctrl+V" }
                    ),
                    Err(e) => format!("拖出项目失败：{drag_err} / {e}"),
                },
            };
            if let Some(ui) = weak_ui.upgrade() {
                notify(&ui, &toast_gen, msg);
            }
        });
    });
    on!(ui, inner, on_file_compress_upload, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if proto != Protocol::Ssh {
            notify(
                ui,
                &st.toast_gen,
                "压缩上传仅支持 SFTP（FTP 远端无法保证解包能力）",
            );
            return;
        }
        let Some(sid) = sid else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法压缩上传");
            return;
        };
        let Some(local) = native_pick_folder(ui, st, "压缩上传：选择要打包上传的本机目录")
        else {
            return;
        };
        spawn_file_job_ui(
            st,
            FileJob::UploadCompressed {
                proto,
                sid: Some(sid),
                local_path: local.to_string_lossy().to_string(),
                remote_dir: dir,
            },
            Some(tab_id),
            true,
        );
    });
    on!(ui, inner, on_file_compress_download, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
            notify(ui, &st.toast_gen, "请先选择要压缩下载的文件或目录");
            return;
        };
        let (tab_id, proto, sid) = {
            let s = &st.sessions[idx];
            (s.id, s.protocol, s.service_sid.clone())
        };
        if proto != Protocol::Ssh {
            notify(
                ui,
                &st.toast_gen,
                "压缩下载仅支持 SFTP（FTP 不支持压缩传输：远端无法解压）",
            );
            return;
        }
        let Some(sid) = sid else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法压缩下载");
            return;
        };
        let Some(dir) = native_pick_folder(ui, st, "压缩下载：选择本地解压目录")
        else {
            return;
        };
        spawn_file_job_ui(
            st,
            FileJob::DownloadCompressed {
                proto,
                sid: Some(sid),
                remote_path: item.path,
                local_dir: dir.to_string_lossy().to_string(),
            },
            Some(tab_id),
            false,
        );
    });
    on!(ui, inner, on_file_props_copy_path, |ui, st| {
        let path = ui.get_file_props_path().to_string();
        if path.is_empty() {
            return;
        }
        match copy_to_clipboard(&path) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制路径：{path}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制路径失败：{e}")),
        }
    });
    on!(ui, inner, on_file_refresh, |ui, st| {
        load_active_dir(ui, st, None);
    });
    on!(ui, inner, on_file_width_changed, |ui, st, width: f32| {
        let _ = ui;
        let w = (width.round() as i64).clamp(220, 640) as u32;
        if w != st.prefs.file_panel_width {
            st.prefs.mark_scalar_explicit(ScalarField::FilePanelWidth);
            st.prefs.file_panel_width = w;
            mark_prefs_dirty(st);
        }
    });
    on!(ui, inner, on_file_up, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let proto = st.sessions[idx].protocol;
        let cur = file_operation_target_dir(&st.sessions[idx]);
        let parent = parent_path(proto, &cur);
        if parent == cur {
            notify(ui, &st.toast_gen, "已在根目录");
            return;
        }
        commit_file_path(ui, st, parent.into());
    });
    on!(ui, inner, on_file_new_folder, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
            notify(ui, &st.toast_gen, "请先进入一个本地目录");
            return;
        }
        let message = format!("在 {dir} 中创建文件夹");
        show_prompt(
            ui,
            st,
            PromptMode::FileMkdir {
                tab_id,
                proto,
                sid,
                dir,
            },
            "新建文件夹",
            &message,
            "文件夹名称",
            "创建",
            "",
        );
    });
    on!(ui, inner, on_file_new_file, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
            notify(ui, &st.toast_gen, "请先进入一个本地目录");
            return;
        }
        let message = format!("在 {dir} 中新建空文件");
        show_prompt(
            ui,
            st,
            PromptMode::FileNew {
                tab_id,
                proto,
                sid,
                dir,
            },
            "新建文件",
            &message,
            "文件名（例如 notes.txt）",
            "创建",
            "",
        );
    });
    on!(ui, inner, on_file_rename, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
            notify(ui, &st.toast_gen, "请先选择要重命名的文件或文件夹");
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                parent_path(s.protocol, &item.path),
            )
        };
        let message = format!("将「{}」重命名为：", item.name);
        show_prompt(
            ui,
            st,
            PromptMode::FileRename {
                tab_id,
                proto,
                sid,
                from: item.path.clone(),
                dir,
                old_name: item.name.clone(),
            },
            "重命名",
            &message,
            "新名称",
            "重命名",
            &item.name,
        );
    });
    on!(ui, inner, on_file_delete, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
            notify(ui, &st.toast_gen, "请先选择要删除的文件或文件夹");
            return;
        };
        let (tab_id, proto, sid) = {
            let s = &st.sessions[idx];
            (s.id, s.protocol, s.service_sid.clone())
        };
        terminal::clear_focus(st);
        st.confirm_action = Some(ConfirmAction::DeleteFile {
            tab_id,
            proto,
            sid,
            path: item.path.clone(),
            is_dir: item.is_dir,
        });
        st.confirm_open = true;
        ui.set_confirm_third_label("".into());
        ui.set_confirm_title(
            if item.is_dir {
                "删除文件夹"
            } else {
                "删除文件"
            }
            .into(),
        );
        let message = if item.is_dir {
            format!(
                "确定删除文件夹「{}」？文件夹及其中的全部内容将被递归删除，且无法恢复。",
                item.name
            )
        } else {
            format!("确定删除文件「{}」？此操作无法恢复。", item.name)
        };
        ui.set_confirm_message(message.into());
        ui.set_confirm_label("删除".into());
        ui.set_confirm_open(true);
    });
    on!(ui, inner, on_file_upload, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (tab_id, proto, sid, dir) = {
            let s = &st.sessions[idx];
            (
                s.id,
                s.protocol,
                s.service_sid.clone(),
                file_operation_target_dir(s),
            )
        };
        if proto == Protocol::Local && (dir.is_empty() || dir == "@drives") {
            notify(ui, &st.toast_gen, "请先进入目标目录");
            return;
        }
        let title = if proto == Protocol::Local {
            "本地复制（上传）：选择源文件"
        } else {
            "上传文件：选择本机源文件"
        };
        let Some(path) = native_pick_file(ui, st, title, &[FileFilter::new("所有文件", &["*.*"])])
        else {
            return;
        };
        if !path.is_file() {
            notify(
                ui,
                &st.toast_gen,
                format!("所选源文件不存在或不可读取：{}", path.display()),
            );
            return;
        }
        spawn_file_job_ui(
            st,
            FileJob::Upload {
                proto,
                sid,
                remote_dir: dir,
                local_path: path.to_string_lossy().to_string(),
            },
            Some(tab_id),
            true,
        );
    });
    on!(ui, inner, on_file_download, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let Some(item) = selected_file(&st.sessions[idx]).cloned() else {
            notify(ui, &st.toast_gen, "请先选择要下载/复制的文件");
            return;
        };
        begin_item_download(ui, st, idx, &item);
    });
    on!(ui, inner, on_file_copy_path, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let path = {
            let s = &st.sessions[idx];
            selected_file(s)
                .map(|f| f.path.clone())
                .unwrap_or_else(|| s.file_path.clone())
        };
        match copy_to_clipboard(&path) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制路径：{path}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制路径失败（{path}）：{e}")),
        }
    });
    on!(ui, inner, on_file_sudo, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let proto = st.sessions[idx].protocol;
        if proto != Protocol::Ssh {
            notify(ui, &st.toast_gen, "仅 SSH 会话支持 SUDO 提权");
            return;
        }
        let Some(sid) = st.sessions[idx].service_sid.clone() else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法启用 SUDO 提权");
            return;
        };
        if matches!(st.sessions[idx].sudo_state, 1 | 2) {
            st.sessions[idx].sudo_state = 3;
            match st.backend.service().probe_sftp(&sid) {
                Ok(()) => notify(ui, &st.toast_gen, "正在探测 SUDO 状态…"),
                Err(e) => notify(ui, &st.toast_gen, format!("探测 SUDO 状态失败：{e}")),
            }
            push_workspace(ui, st);
            return;
        }
        // 直接继承当前 SSH 会话的账号密码或私钥（NOPASSWD / 会话凭证密码），无需额外弹窗输入。
        st.sessions[idx].sudo_state = 3;
        push_workspace(ui, st);
        match st.backend.service().enable_sudo(&sid, None) {
            Ok(()) => notify(ui, &st.toast_gen, "正在使用当前会话凭证启用 SUDO 提权…"),
            Err(e) => {
                st.sessions[idx].sudo_state = 0;
                push_workspace(ui, st);
                notify(ui, &st.toast_gen, format!("启用 SUDO 提权失败：{e}"));
            }
        }
    });
    on!(ui, inner, on_file_smb_ram, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].protocol != Protocol::Smb {
            notify(ui, &st.toast_gen, "仅 SMB 会话支持受限管理员设置");
            return;
        }
        if st.smb_ram_busy {
            return;
        }
        let Some(sid) = st.sessions[idx].service_sid.clone() else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法查询受限管理员状态");
            return;
        };
        st.smb_ram_busy = true;
        st.smb_ram_label = "查询中".into();
        push_workspace(ui, st);
        st.backend.spawn_smb_ram_status(sid);
    });
    on!(ui, inner, on_file_activated, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if index < 0 {
            return;
        }
        let Some(item) = st.sessions[idx].files.get(index as usize).cloned() else {
            return;
        };
        if item.is_dir {
            load_dir_for_index(ui, st, idx, Some(item.path));
        } else {
            open_file_editor_for_item(ui, st, idx, item);
        }
    });
    on!(
        ui,
        inner,
        on_transfer_action,
        |ui, st, action: i32, task_id: i32| {
            let _ = ui;
            if task_id < 0 {
                return;
            }
            let action = match action {
                0 => TransferAction::Pause,
                1 => TransferAction::Resume,
                2 => TransferAction::Cancel,
                3 => TransferAction::Retry,
                _ => return,
            };
            let token = st.backend.next_token();
            st.backend.spawn_file_job(
                token,
                FileJob::TransferAction {
                    action,
                    task_id: task_id as u64,
                },
            );
        }
    );
    on!(ui, inner, on_transfer_clear, |ui, st| {
        let _ = ui;
        let token = st.backend.next_token();
        st.backend.spawn_file_job(token, FileJob::ClearTransfers);
    });
    on!(ui, inner, on_transfer_refresh, |ui, st| {
        refresh_transfers_ui(ui, st);
    });
    on!(
        ui,
        inner,
        on_transfer_copy_error,
        |ui, st, error: SharedString| {
            let text = error.to_string();
            if text.is_empty() {
                return;
            }
            match copy_to_clipboard(&text) {
                Ok(()) => notify(ui, &st.toast_gen, "已复制错误信息"),
                Err(e) => notify(ui, &st.toast_gen, format!("复制错误信息失败：{e}")),
            }
        }
    );
    on!(ui, inner, on_metrics_copy_host, |ui, st| {
        let host = ui.get_ws_metrics().host.to_string();
        if host.is_empty() || host == "—" {
            notify(ui, &st.toast_gen, "当前没有可复制的数据来源主机名");
            return;
        }
        match copy_to_clipboard(&host) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制主机名：{host}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制主机名失败：{e}")),
        }
    });
    // ── 右侧面板：AI 助手 / 端口转发 / Agent 转发 / 输入焦点 ────────────
    on!(
        ui,
        inner,
        on_panel_input_focused,
        |ui, st, focused: bool| {
            let _ = ui;
            st.right_panel_input_focused = focused;
        }
    );
    on!(
        ui,
        inner,
        on_ai_input_edited,
        |ui, st, text: SharedString| {
            let Some(idx) = st.active_index() else {
                return;
            };
            let s = &mut st.sessions[idx];
            s.ai.input = text.to_string();
            let can_send = ai_can_send(&s.ai);
            ui.set_ws_ai_can_send(can_send);
        }
    );
    on!(ui, inner, on_ai_attach_image, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].ai.in_flight {
            notify(ui, &st.toast_gen, "AI 正在处理中，请先停止后再附加图片");
            return;
        }
        if st.sessions[idx].ai.images.len() >= 4 {
            notify(ui, &st.toast_gen, "单次最多附加 4 张图片");
            return;
        }
        let picked = match file_dialog::pick_files(
            "选择图片附件（可多选）",
            &[FileFilter::new(
                "图片",
                &["png", "jpg", "jpeg", "webp", "gif"],
            )],
        ) {
            Ok(paths) => paths,
            Err(e) => {
                notify(ui, &st.toast_gen, format!("打开文件对话框失败：{e}"));
                return;
            }
        };
        if picked.is_empty() {
            return;
        }
        let mut changed = false;
        let mut messages: Vec<String> = Vec::new();
        for path in picked {
            let Some(session) = st.sessions.get_mut(idx) else {
                break;
            };
            if session.ai.images.len() >= 4 {
                messages.push("单次最多附加 4 张图片".into());
                break;
            }
            match ai_read_image_file(&path) {
                Ok(img) => {
                    if let Err(e) = append_ai_attachment(session, &img.mime, img.base64, &img.name)
                    {
                        messages.push(e);
                    } else {
                        changed = true;
                    }
                }
                Err(e) => {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("image");
                    if e == "超过 4MB 限制" {
                        messages.push(format!("图片 {name} 超过 4MB 限制，已跳过"));
                    } else {
                        messages.push(format!("附加图片失败：{e}"));
                    }
                }
            }
        }
        if changed {
            push_workspace(ui, st);
        }
        if let Some(last) = messages.last() {
            notify(ui, &st.toast_gen, last.clone());
        }
    });
    on!(ui, inner, on_ai_paste_image, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].ai.in_flight {
            notify(ui, &st.toast_gen, "AI 正在处理中，请先停止后再粘贴图片");
            return;
        }
        if st.sessions[idx].ai.images.len() >= 4 {
            notify(ui, &st.toast_gen, "单次最多附加 4 张图片");
            return;
        }
        match read_clipboard_image_base64() {
            Ok(Some(b64)) => {
                let session = &mut st.sessions[idx];
                match append_ai_attachment(session, "image/png", b64, "截图.png") {
                    Ok(()) => {
                        push_workspace(ui, st);
                        notify(ui, &st.toast_gen, "已从剪贴板粘贴截图");
                    }
                    Err(e) => notify(ui, &st.toast_gen, e),
                }
            }
            Ok(None) => notify(ui, &st.toast_gen, "剪贴板中没有图片"),
            Err(e) => notify(ui, &st.toast_gen, format!("读取剪贴板图片失败：{e}")),
        }
    });
    on!(ui, inner, on_ai_remove_image, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let s = &mut st.sessions[idx];
        let i = index.max(0) as usize;
        if i < s.ai.images.len() {
            s.ai.images.remove(i);
            push_workspace(ui, st);
        }
    });
    on!(ui, inner, on_ai_send, |ui, st| {
        let text = ui.get_ws_ai_input().to_string();
        ai_send_text(ui, st, &text);
    });
    on!(ui, inner, on_ai_quick_prompt, |ui, st, index: i32| {
        const QUICK_PROMPTS: [&str; 4] = [
            "读取当前终端输出并分析报错原因",
            "检查系统负载、内存和磁盘占用",
            "列出当前会话和已保存连接",
            "帮我生成安全清理日志的命令",
        ];
        let Some(text) = QUICK_PROMPTS.get(index.max(0) as usize) else {
            return;
        };
        let text = text.to_string();
        if let Some(idx) = st.active_index() {
            st.sessions[idx].ai.input = text.clone();
        }
        ai_send_text(ui, st, &text);
    });
    on!(ui, inner, on_ai_stop, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let sid = st.sessions[idx].service_sid.clone();
        match st.backend.service().ai_cancel(sid.as_deref()) {
            Ok(count) => {
                let had = {
                    let s = &mut st.sessions[idx];
                    let had = s.ai.in_flight || s.ai.streaming_request.is_some();
                    s.ai.in_flight = false;
                    s.ai.streaming_request = None;
                    s.ai.min_request_id = s.ai.max_request_id.saturating_add(1);
                    if had && count == 0 {
                        let mut item = AiItem::new(AiItemKind::Error);
                        item.text = "已停止（服务端无在途请求，UI 状态已复位）".into();
                        s.ai.items.push(item);
                        s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
                    }
                    had
                };
                push_workspace(ui, st);
                let msg = if count > 0 {
                    "已请求停止当前 AI 请求".to_string()
                } else if had {
                    "已停止本轮 AI（UI 状态已复位）".to_string()
                } else {
                    "当前没有进行中的 AI 请求".to_string()
                };
                notify(ui, &st.toast_gen, msg);
            }
            Err(e) => notify(ui, &st.toast_gen, format!("取消 AI 请求失败：{e}")),
        }
    });
    on!(ui, inner, on_ai_clear, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].ai.in_flight {
            notify(ui, &st.toast_gen, "AI 正在处理中，请先停止后再清空");
            return;
        }
        {
            let s = &mut st.sessions[idx];
            s.ai.items.clear();
            s.ai.streaming_request = None;
            s.ai.min_request_id = s.ai.max_request_id.saturating_add(1);
            s.ai.scroll_tick = s.ai.scroll_tick.wrapping_add(1);
        }
        push_workspace(ui, st);
    });
    on!(ui, inner, on_ai_thinking_toggle, |ui, st, index: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if index >= 0 {
            if let Some(item) = st.sessions[idx].ai.items.get_mut(index as usize) {
                if item.kind == AiItemKind::Thinking {
                    item.expanded = !item.expanded;
                }
            }
        }
        push_workspace(ui, st);
    });

    on!(ui, inner, on_ai_result_toggle, |ui, st, index: i32| {
        let Some(sidx) = st.active_index() else {
            return;
        };
        if index < 0 {
            return;
        }
        {
            let s = &mut st.sessions[sidx];
            if let Some(item) = s.ai.items.get_mut(index as usize) {
                if item.kind == AiItemKind::Tool {
                    item.result_expanded = !item.result_expanded;
                }
            }
        }
        push_workspace(ui, st);
    });
    on!(
        ui,
        inner,
        on_ai_confirm_tool,
        |ui, st, request_id: i32, call_id: SharedString, allow: bool| {
            let _ = ui;
            if request_id < 0 {
                return;
            }
            st.backend
                .spawn_ai_confirm(request_id as u64, call_id.to_string(), allow);
        }
    );
    on!(ui, inner, on_forward_pick_kind, |ui, st, kind: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let k = kind.clamp(0, 2);
        {
            let s = &mut st.sessions[idx];
            s.forward_kind = k;
            if k == 2 {
                s.forward_target.clear();
                if s.forward_listen.trim().is_empty() {
                    s.forward_listen = "0.0.0.0:1080".into();
                }
            } else if s.forward_listen.trim().is_empty() {
                s.forward_listen = "127.0.0.1:8080".into();
            }
        }
        push_forwards_ui(ui, st);
    });
    on!(
        ui,
        inner,
        on_forward_listen_edited,
        |ui, st, text: SharedString| {
            let _ = ui;
            if let Some(idx) = st.active_index() {
                st.sessions[idx].forward_listen = text.to_string();
            }
        }
    );
    on!(
        ui,
        inner,
        on_forward_target_edited,
        |ui, st, text: SharedString| {
            let _ = ui;
            if let Some(idx) = st.active_index() {
                st.sessions[idx].forward_target = text.to_string();
            }
        }
    );
    on!(ui, inner, on_forward_add, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let (proto, ready, sid, kind, listen, target) = {
            let s = &st.sessions[idx];
            (
                s.protocol,
                s.phase == Phase::Ready && s.service_sid.is_some(),
                s.service_sid.clone(),
                s.forward_kind,
                s.forward_listen.clone(),
                s.forward_target.clone(),
            )
        };
        if proto != Protocol::Ssh || !ready {
            notify(ui, &st.toast_gen, "仅 SSH 已就绪会话支持端口转发");
            return;
        }
        let Some(sid) = sid else {
            notify(ui, &st.toast_gen, "仅 SSH 已就绪会话支持端口转发");
            return;
        };
        let (listen, target) = match validate_forward_form(kind, &listen, &target) {
            Ok(v) => v,
            Err(e) => {
                notify(ui, &st.toast_gen, format!("端口转发参数无效：{e}"));
                return;
            }
        };
        match st
            .backend
            .service()
            .add_forward(&sid, kind, &listen, &target)
        {
            Ok(()) => {
                {
                    let s = &mut st.sessions[idx];
                    s.forward_listen.clear();
                    s.forward_target.clear();
                }
                st.forwards_dirty = true;
                push_workspace(ui, st);
                notify(ui, &st.toast_gen, "已提交端口转发规则，等待服务确认…");
            }
            Err(e) => notify(ui, &st.toast_gen, format!("添加端口转发失败：{e}")),
        }
    });
    on!(ui, inner, on_forward_remove, |ui, st, id: i32| {
        let Some(idx) = st.active_index() else {
            return;
        };
        if st.sessions[idx].protocol != Protocol::Ssh {
            notify(ui, &st.toast_gen, "仅 SSH 会话支持端口转发");
            return;
        }
        let Some(sid) = st.sessions[idx].service_sid.clone() else {
            notify(ui, &st.toast_gen, "会话尚未就绪，无法移除转发");
            return;
        };
        if id < 0 {
            return;
        }
        match st.backend.service().remove_forward(&sid, id as u64) {
            Ok(()) => {
                st.forwards_dirty = true;
                push_workspace(ui, st);
                notify(
                    ui,
                    &st.toast_gen,
                    format!("已请求停止端口转发 [{id}]，等待服务确认…"),
                );
            }
            Err(e) => notify(ui, &st.toast_gen, format!("移除端口转发失败：{e}")),
        }
    });
    on!(ui, inner, on_toggle_agent_forwarding, |ui, st| {
        let next = !st.agent_forwarding;
        match st.backend.service().set_agent_forwarding(next) {
            Ok(()) => {
                st.agent_forwarding = next;
                push_workspace(ui, st);
                let msg = if next {
                    "端口转发已开启（对新建连接生效）"
                } else {
                    "端口转发已关闭（对新建连接生效）"
                };
                notify(ui, &st.toast_gen, msg);
            }
            Err(e) => notify(ui, &st.toast_gen, format!("切换端口转发失败：{e}")),
        }
    });
    on!(ui, inner, on_ws_toggle_recording, |ui, st| {
        toggle_session_recording(ui, st);
    });
    on!(
        ui,
        inner,
        on_ws_pick_term_theme,
        |ui, st, id: SharedString| {
            let id = id.to_string();
            if id != AUTO_TERM_THEME_ID && !TERM_THEMES.iter().any(|t| t.id == id) {
                return;
            }
            let mut draft = st.settings_draft.clone();
            draft.term_theme = id.clone();
            let latest = st.backend.service().get_settings();
            let updated = backend::apply_settings_to_app(&latest, &draft);
            match st.backend.service().save_settings(updated.clone()) {
                Ok(()) => {
                    st.app_settings = updated;
                    st.settings_saved.term_theme = id.clone();
                    st.settings_draft.term_theme = id;
                    publish_settings_broadcast(st);
                    let saved = st.settings_saved.clone();
                    apply_theme(ui, &saved);
                    terminal::apply_settings(st, &saved);
                    if let Some(err) = persist_prefs_now(st) {
                        notify(ui, &st.toast_gen, format!("保存终端配色失败：{err}"));
                    }
                    push_workspace(ui, st);
                    if st.settings_open {
                        push_settings(ui, st);
                    }
                    let light = get_background(&st.settings_saved.background).light;
                    notify(
                        ui,
                        &st.toast_gen,
                        format!(
                            "终端配色已切换：{}",
                            resolve_term_theme(&st.settings_saved.term_theme, light).name
                        ),
                    );
                }
                Err(e) => notify(ui, &st.toast_gen, format!("保存终端配色失败：{e}")),
            }
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_edited,
        |ui, st, text: SharedString| {
            let text = text.to_string();
            if let Some(ed) = st.file_editor.as_mut() {
                if ed.loading || ed.binary {
                    return;
                }
                if ed.content == text {
                    return;
                }
                ed.content = text.clone();
                ed.render_content = render_editor_content(&ed.content);
                ed.highlight_content = render_code_numbered(&ed.content);
                if ed.find_open {
                    refresh_editor_find(ed);
                }
                let dirty = ed.content != ed.saved_content;
                let lines = line_count(&ed.content);
                // `fe-content` is two-way bound to the editor dialog's `content`
                // which is two-way bound to the TextInput; do not write it back
                // from the edited callback (that can reset caret/selection and
                // drop characters while typing).
                ui.set_fe_dirty(dirty);
                ui.set_fe_gutter(gutter_for(&ed.content).into());
                ui.set_fe_lines(lines as i32);
                ui.set_fe_find_result(ed.find_result.clone().into());
                let size_label = format!("{} · {} 行", format_size(ed.size), lines);
                ui.set_fe_size_label(size_label.into());
            }
        }
    );
    on!(ui, inner, on_file_editor_save, |ui, st| {
        request_save_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_close, |ui, st| {
        request_close_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_view_mode, |ui, st, mode: i32| {
        if let Some(ed) = st.file_editor.as_mut() {
            if ed.kind == "text" || ed.kind == "svg" {
                ed.view_mode = mode.clamp(0, 2);
                if ed.kind == "text" {
                    // Refresh preview/highlight projections from current content.
                    ed.render_content = if ed.lang == "md" {
                        render_markdown_preview(&ed.content)
                    } else if ed.csv_preview {
                        render_csv_table(&ed.content, if ed.lang == "tsv" { '\t' } else { ',' })
                    } else {
                        render_editor_content(&ed.content)
                    };
                    ed.highlight_content = render_code_numbered(&ed.content);
                    if ed.lang == "svg" {
                        ed.preview_image = slint::Image::load_from_svg_data(ed.content.as_bytes()).ok();
                        ed.svg_preview = ed.preview_image.is_some();
                    }
                    if ed.find_open {
                        refresh_editor_find(ed);
                    }
                }
            }
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_beautify, |ui, st| {
        let mut result: Result<(String, String), String> = Err("没有可编辑的文件".into());
        if let Some(ed) = st.file_editor.as_mut() {
            if ed.kind != "text" || !ed.editable {
                result = Err("当前文件不可编辑（只读/二进制）".into());
            } else {
                let lang = ed.lang.clone();
                match beautify_code(&ed.content, &lang) {
                    Ok(formatted) => {
                        ed.content = formatted;
                        ed.render_content = if lang == "md" {
                            render_markdown_preview(&ed.content)
                        } else if ed.csv_preview {
                            render_csv_table(
                                &ed.content,
                                if lang == "tsv" { '\t' } else { ',' },
                            )
                        } else {
                            render_editor_content(&ed.content)
                        };
                        ed.highlight_content = render_code_numbered(&ed.content);
                        if lang == "svg" {
                            ed.preview_image =
                                slint::Image::load_from_svg_data(ed.content.as_bytes()).ok();
                            ed.svg_preview = ed.preview_image.is_some();
                        }
                        if ed.find_open {
                            refresh_editor_find(ed);
                        }
                        result = Ok((
                            format!("已按 {} 美化格式", editor_lang_label(&lang)),
                            editor_lang_label(&lang).to_string(),
                        ));
                    }
                    Err(e) => result = Err(format!("格式化失败：{e}")),
                }
            }
        }
        match result {
            Ok((msg, _)) => notify(ui, &st.toast_gen, msg),
            Err(e) => notify(ui, &st.toast_gen, e),
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_compress, |ui, st| {
        let mut result: Result<(), String> = Err("当前文件不可编辑".into());
        if let Some(ed) = st.file_editor.as_mut() {
            if ed.kind != "text" || !ed.editable {
                result = Err("当前文件不可编辑（只读/二进制）".into());
            } else {
                match parse_json_lenient(&ed.content) {
                    Some(v) => match serde_json::to_string(&v) {
                        Ok(compact) => {
                            ed.content = compact;
                            ed.render_content = render_editor_content(&ed.content);
                            ed.highlight_content = render_code_numbered(&ed.content);
                            if ed.find_open {
                                refresh_editor_find(ed);
                            }
                            result = Ok(());
                        }
                        Err(e) => result = Err(format!("JSON 压缩失败：{e}")),
                    },
                    None => result = Err("当前文件不是有效的 JSON/JSONC，无法压缩".into()),
                }
            }
        }
        if let Err(e) = result {
            notify(ui, &st.toast_gen, e);
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_toggle_find, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.find_open = !ed.find_open;
            if !ed.find_open {
                ed.find_result.clear();
            } else {
                refresh_editor_find(ed);
            }
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_find_changed,
        |ui, st, text: SharedString| {
            if let Some(ed) = st.file_editor.as_mut() {
                ed.find_text = text.to_string();
                ed.find_index = 0;
                refresh_editor_find(ed);
            }
            push_file_editor(ui, st);
        }
    );
    on!(ui, inner, on_file_editor_find_next, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            if !ed.find_matches.is_empty() {
                ed.find_index = (ed.find_index + 1) % ed.find_matches.len();
            }
            refresh_editor_find(ed);
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_find_prev, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            if !ed.find_matches.is_empty() {
                ed.find_index = (ed.find_index + ed.find_matches.len() - 1) % ed.find_matches.len();
            }
            refresh_editor_find(ed);
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_archive_enter,
        |ui, st, path: SharedString| {
            let path = path.to_string();
            let mut open_nested = false;
            let mut changed = false;
            if let Some(ed) = st.file_editor.as_mut() {
                if ed.kind == "archive" {
                    let norm = path.trim_matches('/').to_string();
                    if let Some(entry) = ed
                        .archive_entries
                        .iter()
                        .find(|e| e.path.trim_matches('/') == norm)
                        .cloned()
                    {
                        if entry.is_dir {
                            ed.archive_dir = norm;
                            ed.error = None;
                            changed = true;
                        } else {
                            ed.archive_dir.clear();
                            ed.nested_path.push(entry.path);
                            open_nested = true;
                        }
                    } else if !norm.is_empty() {
                        // 合成的虚拟目录节点（压缩包无显式目录项但存在该前缀下的子条目）。
                        let sub_prefix = format!("{norm}/");
                        if ed
                            .archive_entries
                            .iter()
                            .any(|e| e.path.trim_matches('/').starts_with(&sub_prefix))
                        {
                            ed.archive_dir = norm;
                            ed.error = None;
                            changed = true;
                        }
                    }
                }
            }
            if open_nested {
                reinspect_file_editor(ui, st);
            } else if changed {
                push_file_editor(ui, st);
            }
        }
    );
    on!(ui, inner, on_file_editor_copy_all, |ui, st| {
        let text = ui.get_fe_content().to_string();
        if text.is_empty() {
            notify(ui, &st.toast_gen, "没有可复制的文件内容");
            return;
        }
        match copy_to_clipboard(&text) {
            Ok(()) => notify(ui, &st.toast_gen, "已复制文件全文"),
            Err(e) => notify(ui, &st.toast_gen, format!("复制文件全文失败：{e}")),
        }
    });
    on!(ui, inner, on_file_editor_copy_path, |ui, st| {
        let path = ui.get_fe_title().to_string();
        if path.is_empty() {
            return;
        }
        match copy_to_clipboard(&path) {
            Ok(()) => notify(ui, &st.toast_gen, format!("已复制文件地址：{path}")),
            Err(e) => notify(ui, &st.toast_gen, format!("复制文件地址失败：{e}")),
        }
    });
    on!(ui, inner, on_file_editor_archive_up, |ui, st| {
        let mut reopen = false;
        if let Some(ed) = st.file_editor.as_mut() {
            if !ed.archive_dir.is_empty() {
                let trimmed = ed.archive_dir.trim_matches('/');
                ed.archive_dir = match trimmed.rfind('/') {
                    Some(pos) => trimmed[..pos].to_string(),
                    None => String::new(),
                };
                ed.error = None;
                push_file_editor(ui, st);
            } else if !ed.nested_path.is_empty() {
                ed.nested_path.pop();
                ed.archive_dir.clear();
                ed.error = None;
                reopen = true;
            }
        }
        if reopen {
            reinspect_file_editor(ui, st);
        }
    });
    on!(ui, inner, on_file_editor_json_toggle, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.json_tree = !ed.json_tree;
            if ed.json_tree && ed.json_expanded.is_empty() {
                if let Some(v) = parse_json_lenient(&ed.content) {
                    json_collect_default_expanded(&v, "$", 0, &mut ed.json_expanded);
                }
            }
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_json_expand_all, |ui, st| {
        let mut paths = HashSet::new();
        if let Some(ed) = st.file_editor.as_ref() {
            if let Some(v) = parse_json_lenient(&ed.content) {
                json_collect_paths(&v, "$", &mut paths);
            }
        }
        if let Some(ed) = st.file_editor.as_mut() {
            ed.json_expanded = paths;
            ed.json_tree = true;
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_json_collapse_all, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.json_expanded.clear();
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_json_row_toggle,
        |ui, st, path: SharedString| {
            let path = path.to_string();
            if let Some(ed) = st.file_editor.as_mut() {
                if !ed.json_expanded.remove(&path) {
                    ed.json_expanded.insert(path);
                }
            }
            push_file_editor(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_json_query_edited,
        |ui, st, text: SharedString| {
            if let Some(ed) = st.file_editor.as_mut() {
                ed.json_query = text.to_string();
            }
            push_file_editor(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_json_copy_value,
        |ui, st, path: SharedString| {
            let path = path.to_string();
            let text = st
                .file_editor
                .as_ref()
                .and_then(|ed| parse_json_lenient(&ed.content))
                .and_then(|v| {
                    json_value_at(&v, &path).map(|x| match x {
                        serde_json::Value::String(t) => t.clone(),
                        other => other.to_string(),
                    })
                });
            match text {
                Some(t) => {
                    st.last_json_copy = Some(t.clone());
                    match copy_to_clipboard(&t) {
                        Ok(()) => notify(ui, &st.toast_gen, format!("已复制 JSON 值：{t}")),
                        Err(e) => notify(ui, &st.toast_gen, format!("复制 JSON 值失败：{e}")),
                    }
                }
                None => notify(ui, &st.toast_gen, "该节点没有可复制的值"),
            }
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_json_copy_node,
        |ui, st, path: SharedString| {
            let path = path.to_string();
            let text = st
                .file_editor
                .as_ref()
                .and_then(|ed| parse_json_lenient(&ed.content))
                .and_then(|v| json_value_at(&v, &path).cloned())
                .and_then(|v| serde_json::to_string_pretty(&v).ok());
            match text {
                Some(t) => {
                    st.last_json_copy = Some(t.clone());
                    match copy_to_clipboard(&t) {
                        Ok(()) => notify(ui, &st.toast_gen, "已复制 JSON 节点"),
                        Err(e) => notify(ui, &st.toast_gen, format!("复制 JSON 节点失败：{e}")),
                    }
                }
                None => notify(ui, &st.toast_gen, "该节点没有可复制的内容"),
            }
        }
    );
    on!(ui, inner, on_file_editor_image_zoom_in, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_zoom = (ed.image_zoom * 1.25).clamp(0.1, 16.0);
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_image_zoom_out, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_zoom = (ed.image_zoom / 1.25).clamp(0.1, 16.0);
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_image_wheel,
        |ui, st, delta: f32| {
            if let Some(ed) = st.file_editor.as_mut() {
                let factor = if delta > 0.0 { 1.0 / 1.15 } else { 1.15 };
                ed.image_zoom = (ed.image_zoom * factor).clamp(0.1, 16.0);
            }
            push_file_editor(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_file_editor_image_pan_by,
        |ui, st, dx: f32, dy: f32| {
            if let Some(ed) = st.file_editor.as_mut() {
                ed.image_pan.0 = (ed.image_pan.0 + dx).clamp(-4000.0, 4000.0);
                ed.image_pan.1 = (ed.image_pan.1 + dy).clamp(-4000.0, 4000.0);
            }
            push_file_editor(ui, st);
        }
    );
    on!(ui, inner, on_file_editor_image_reset, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_zoom = 1.0;
            ed.image_rotation = 0;
            ed.image_one_to_one = false;
            ed.image_bg = 0;
            ed.image_pan = (0.0, 0.0);
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_image_rotate, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_rotation = (ed.image_rotation + 90) % 360;
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_image_cycle_bg, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_bg = (ed.image_bg + 1) % 3;
        }
        push_file_editor(ui, st);
    });
    on!(ui, inner, on_file_editor_image_one_to_one, |ui, st| {
        if let Some(ed) = st.file_editor.as_mut() {
            ed.image_one_to_one = !ed.image_one_to_one;
        }
        push_file_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_file_editor_archive_query_edited,
        |ui, st, text: SharedString| {
            if let Some(ed) = st.file_editor.as_mut() {
                ed.archive_query = text.to_string();
            }
            push_file_editor(ui, st);
        }
    );

    on!(ui, inner, on_open_workspace_settings, |ui, st| {
        open_settings(ui, st, 0);
    });
    on!(ui, inner, on_open_ai_settings, |ui, st| {
        open_settings(ui, st, 4);
    });

    // ── real terminal view / search ───────────────────────────────────────
    on!(
        ui,
        inner,
        on_term_pointer,
        |ui, st, x: f32, y: f32, event: slint::language::PointerEvent| {
            terminal::on_pointer(ui, st, x, y, &event);
        }
    );
    on!(ui, inner, on_term_motion, |ui, st, x: f32, y: f32| {
        terminal::on_motion(ui, st, x, y);
    });
    on!(
        ui,
        inner,
        on_term_wheel,
        |ui, st, x: f32, y: f32, delta: f32, modifiers: slint::language::KeyboardModifiers| {
            terminal::on_wheel(ui, st, x, y, delta, &modifiers);
        }
    );
    on!(ui, inner, on_term_scroll_to, |ui, st, fraction: f32| {
        terminal::on_scroll_to(ui, st, fraction);
    });
    on!(ui, inner, on_term_focus_changed, |ui, st, focused: bool| {
        terminal::on_focus_changed(ui, st, focused);
    });
    on!(
        ui,
        inner,
        on_term_geometry,
        |ui, st, width: f32, height: f32, x: f32, y: f32| {
            terminal::on_geometry(ui, st, width, height, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_term_search_changed,
        |ui, st, text: SharedString| {
            terminal::search_changed(ui, st, text.to_string());
        }
    );
    on!(ui, inner, on_term_search_next, |ui, st| {
        terminal::search_next(ui, st);
    });
    on!(ui, inner, on_term_search_prev, |ui, st| {
        terminal::search_prev(ui, st);
    });
    on!(ui, inner, on_term_search_close, |ui, st| {
        terminal::close_search(ui, st);
    });
    on!(ui, inner, on_term_search_open_request, |ui, st| {
        terminal::open_search(ui, st);
    });

    // ── native graphics surface callbacks ────────────────────────────────
    on!(
        ui,
        inner,
        on_gfx_pointer,
        |ui, st, x: f32, y: f32, kind: i32, button: i32| {
            let _ = ui;
            crate::graphics::on_pointer(st, x, y, kind, button);
        }
    );
    on!(ui, inner, on_gfx_motion, |ui, st, x: f32, y: f32| {
        let _ = ui;
        crate::graphics::on_motion(st, x, y);
    });
    on!(
        ui,
        inner,
        on_gfx_wheel,
        |ui, st, x: f32, y: f32, delta_y: f32| {
            let _ = ui;
            crate::graphics::on_wheel(st, x, y, delta_y);
        }
    );
    on!(ui, inner, on_gfx_pointer_leave, |ui, st| {
        st.file_panel_focused = false;
        let _ = ui;
        crate::graphics::on_pointer_leave(st);
    });
    on!(
        ui,
        inner,
        on_gfx_key,
        |ui,
         st,
         text: SharedString,
         ctrl: bool,
         shift: bool,
         alt: bool,
         meta: bool,
         pressed: bool,
         repeat: bool| {
            let _ = ui;
            crate::graphics::on_key(st, &text, ctrl, shift, alt, meta, pressed, repeat);
        }
    );
    on!(ui, inner, on_gfx_focus_changed, |ui, st, focused: bool| {
        let _ = ui;
        crate::graphics::on_focus_changed(st, focused);
    });
    on!(
        ui,
        inner,
        on_gfx_geometry,
        |ui, st, width: f32, height: f32, x: f32, y: f32| {
            crate::graphics::on_geometry(ui, st, width, height, x, y);
        }
    );
    on!(ui, inner, on_gfx_sync_clipboard, |ui, st| {
        let msg = crate::graphics::sync_local_clipboard(ui, st);
        notify(ui, &st.toast_gen, msg);
    });
    {
        let ui_w = ui.as_weak();
        let inner_c = inner.clone();
        ui.on_gfx_drag_out_files(move || {
            let Some(ui) = ui_w.upgrade() else {
                return;
            };
            // 点击「拖出文件」按钮时直接将已接收的远端文件写入本机剪贴板（并登记防回声），
            // 不再在单击释放后触发 SHDoDragDrop 导致文件立即落回本窗口引发 RDP 粘贴死循环。
            let mut st = inner_c.borrow_mut();
            let msg = crate::graphics::copy_remote_files_to_clipboard(&ui, &mut st);
            notify(&ui, &st.toast_gen, msg);
        });
    }

    // ── settings ──────────────────────────────────────────────────────────
    on!(ui, inner, on_settings_close, |ui, st| {
        close_settings(ui, st, false);
    });
    on!(ui, inner, on_settings_cancel, |ui, st| {
        close_settings(ui, st, false);
    });
    on!(ui, inner, on_settings_save, |ui, st| {
        if st.extra_ui.mcp_editor.is_some() {
            if let Err(e) = commit_mcp_editor(st) {
                st.extra_ui.mcp_editor_error = e.clone();
                push_extra_ui(ui, st);
                notify(ui, &st.toast_gen, format!("保存设置失败：{e}"));
                return;
            }
        }
        // Re-read the latest AppSettings so non-UI fields changed by other
        // service paths are preserved while UI fields are overlaid.
        let latest = st.backend.service().get_settings();
        let updated = backend::apply_settings_to_app(&latest, &st.settings_draft);
        let updated = match backend::apply_ai_form_to_app(&updated, &st.ai_draft) {
            Ok(u) => u,
            Err(e) => {
                notify(ui, &st.toast_gen, format!("保存设置失败：{e}"));
                return;
            }
        };
        let updated = match backend::apply_extra_form_to_app(
            &updated,
            &st.extra_draft,
            st.backend.data_dir(),
        ) {
            Ok(u) => u,
            Err(e) => {
                set_extra_validation_error(st, &e);
                push_extra_ui(ui, st);
                notify(ui, &st.toast_gen, format!("保存设置失败：{e}"));
                return;
            }
        };
        match st.backend.service().save_settings(updated.clone()) {
            Ok(()) => {
                st.app_settings = updated.clone();
                st.ai_saved = backend::AiFormState::from_ai(&updated.ai);
                st.ai_draft = st.ai_saved.clone();
                st.extra_saved = backend::ExtraFormState::from_app(&updated);
                st.extra_draft = st.extra_saved.clone();
                st.ai_test_busy = false;
                st.ai_test_status.clear();
                st.extra_ui.mcp_error.clear();
                st.extra_ui.http_error.clear();
                st.extra_ui.gfx_error.clear();
                close_settings(ui, st, true);
                publish_settings_broadcast(st);
                let tg = st.toast_gen.clone();
                notify(ui, &tg, "设置已保存");
            }
            Err(e) => {
                notify(ui, &st.toast_gen, format!("保存设置失败：{e}"));
            }
        }
    });
    on!(ui, inner, on_settings_resized, |ui, st, w: f32, h: f32| {
        let clamped = clamp_dialog_size(
            DialogSize {
                w: w as f64,
                h: h as f64,
            },
            None,
        );
        st.dialog_w = clamped.w as f32;
        st.dialog_h = clamped.h as f32;
        st.prefs.mark_scalar_explicit(ScalarField::SettingsDialogSize);
        st.prefs.settings_dialog_size = clamped;
        if let Some(e) = persist_prefs_now(st) {
            notify(ui, &st.toast_gen, format!("保存设置窗口尺寸失败：{e}"));
        }
    });
    on!(ui, inner, on_settings_page_selected, |ui, st, page: i32| {
        st.settings_page = page.clamp(0, 10);
        ui.set_settings_page(st.settings_page);
    });
    on!(
        ui,
        inner,
        on_settings_search_edited,
        |ui, _st, text: SharedString| {
            ui.set_settings_search_text(text.clone());
            apply_settings_search(ui, text.as_str());
        }
    );
    on!(ui, inner, on_settings_search_cleared, |ui, _st| {
        ui.set_settings_search_text("".into());
        apply_settings_search(ui, "");
    });
    on!(ui, inner, on_settings_pick_combo, |ui, st, index: i32| {
        if let Some(combo) = QUICK_COMBOS.get(index.max(0) as usize) {
            st.settings_draft.background = combo.bg.to_string();
            st.settings_draft.accent = combo.accent.to_string();
            st.settings_draft.term_theme = combo.term.to_string();
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    });
    on!(
        ui,
        inner,
        on_settings_pick_bg,
        |ui, st, id: SharedString| {
            let new_bg = get_background(&id);
            let old_light = get_background(&st.settings_draft.background).light;
            st.settings_draft.background = new_bg.id.to_string();
            if new_bg.light != old_light {
                st.settings_draft.accent = new_bg.accent.to_string();
                if st.settings_draft.term_theme != AUTO_TERM_THEME_ID {
                    st.settings_draft.term_theme =
                        suggested_term_theme(new_bg.id, new_bg.light).to_string();
                }
            }
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_pick_accent,
        |ui, st, id: SharedString| {
            let light = get_background(&st.settings_draft.background).light;
            let acc = get_accent(&id);
            if acc.light == light {
                st.settings_draft.accent = acc.id.to_string();
            }
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_bg_filter,
        |ui, st, filter: i32| {
            st.bg_filter = filter.clamp(0, 2);
            push_settings(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_pick_term,
        |ui, st, id: SharedString| {
            let id = id.to_string();
            if id == AUTO_TERM_THEME_ID || TERM_THEMES.iter().any(|t| t.id == id) {
                st.settings_draft.term_theme = id;
                preview_settings(ui, st);
                push_workspace(ui, st);
            }
        }
    );
    on!(
        ui,
        inner,
        on_term_query_edited,
        |ui, st, text: SharedString| {
            st.term_theme_query = text.to_string();
            push_settings(ui, st);
        }
    );
    on!(ui, inner, on_term_filter_picked, |ui, st, filter: i32| {
        st.term_theme_filter = filter.clamp(0, 2);
        push_settings(ui, st);
    });
    on!(ui, inner, on_settings_set_ui_scale, |ui, st, value: i32| {
        st.settings_draft.ui_scale = clamp_ui_scale(value.max(0) as u32);
        preview_settings(ui, st);
        push_workspace(ui, st);
    });
    on!(ui, inner, on_settings_set_ui_font, |ui, st, value: i32| {
        st.settings_draft.ui_font = clamp_ui_font(value.max(0) as u32);
        preview_settings(ui, st);
        push_workspace(ui, st);
    });
    on!(
        ui,
        inner,
        on_settings_set_density,
        |ui, st, compact: bool| {
            st.settings_draft.compact = compact;
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(ui, inner, on_settings_reset_defaults, |ui, st| {
        let def = Settings::default();
        let term_font = std::mem::take(&mut st.settings_draft.term_font);
        let term_font_size = st.settings_draft.term_font_size;
        let term_line_height = st.settings_draft.term_line_height;
        let term_cursor = st.settings_draft.term_cursor.clone();
        let term_scrollback = st.settings_draft.term_scrollback;
        let confirm_multiline = st.settings_draft.confirm_multiline_paste;
        st.settings_draft = Settings {
            term_font,
            term_font_size,
            term_line_height,
            term_cursor,
            term_scrollback,
            confirm_multiline_paste: confirm_multiline,
            ..def
        };
        preview_settings(ui, st);
        push_workspace(ui, st);
    });
    on!(
        ui,
        inner,
        on_settings_step_font_size,
        |ui, st, delta: i32| {
            let next = st.settings_draft.term_font_size as i32 + delta;
            st.settings_draft.term_font_size = clamp_term_font_size(next.max(0) as u32);
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_step_line_height,
        |ui, st, delta: i32| {
            let next = st.settings_draft.term_line_height as i32 + delta;
            st.settings_draft.term_line_height = clamp_term_line_height(next.max(0) as u32);
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_term_cursor,
        |ui, st, cursor: SharedString| {
            let c = cursor.to_string();
            if matches!(c.as_str(), "block" | "bar" | "underline") {
                st.settings_draft.term_cursor = c;
                preview_settings(ui, st);
                push_workspace(ui, st);
            }
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_term_scrollback,
        |ui, st, text: SharedString| {
            st.scrollback_text = text.to_string();
            if let Ok(value) = st.scrollback_text.trim().parse::<u32>() {
                st.settings_draft.term_scrollback = clamp_scrollback(value);
                let draft = st.settings_draft.clone();
                terminal::apply_settings(st, &draft);
                terminal::tick(ui, st);
            }
            ui.set_draft(build_draft(st));
            ui.set_settings_dirty(st.is_dirty());
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_term_font,
        |ui, st, text: SharedString| {
            st.settings_draft.term_font = text.to_string();
            if st.settings_draft.term_font.is_empty() {
                ui.set_settings_font_text("".into());
            }
            apply_theme(ui, &st.settings_draft);
            let draft = st.settings_draft.clone();
            terminal::apply_settings(st, &draft);
            ui.set_draft(build_draft(st));
            ui.set_settings_dirty(st.is_dirty());
            push_workspace(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_settings_set_multiline,
        |ui, st, checked: bool| {
            st.settings_draft.confirm_multiline_paste = checked;
            preview_settings(ui, st);
            push_workspace(ui, st);
        }
    );

    // ── AI 助手设置表单（真实 AppSettings.ai） ───────────────────────────
    on!(
        ui,
        inner,
        on_ai_field_edited,
        |ui, st, field: SharedString, value: SharedString| {
            let v = value.to_string();
            match field.as_str() {
                "base_url" => st.ai_draft.base_url = v,
                "model" => st.ai_draft.model = v,
                "key" => {
                    st.ai_draft.key_input = v;
                    if !st.ai_draft.key_input.is_empty() {
                        st.ai_draft.key_clear = false;
                    }
                }
                "max_tokens" => st.ai_draft.max_tokens = v,
                "system_prompt" => st.ai_draft.system_prompt = v,
                "allowed_hosts" => st.ai_draft.allowed_hosts = v,
                "max_rounds" => st.ai_draft.max_rounds = v,
                "max_calls" => st.ai_draft.max_calls = v,
                _ => {}
            }
            push_ai_settings_ui(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_ai_pick,
        |ui, st, kind: SharedString, value: SharedString| {
            let v = value.to_string();
            match kind.as_str() {
                "provider" => {
                    let p = match v.as_str() {
                        "Anthropic" => "Anthropic",
                        "Ollama" => "Ollama",
                        "Echo" => "Echo",
                        _ => "OpenAI",
                    };
                    if st.ai_draft.provider != p {
                        st.ai_draft.provider = p.to_string();
                        st.ai_fetched_models.clear();
                        let (bu, model, max_tokens) = provider_defaults(p);
                        st.ai_draft.base_url = bu.to_string();
                        st.ai_draft.model = model.to_string();
                        st.ai_draft.max_tokens = max_tokens.to_string();
                        if p != "OpenAI" && p != "Anthropic" {
                            st.ai_draft.key_input.clear();
                            st.ai_draft.key_clear = false;
                        }
                    }
                }
                "preset" => {
                    st.ai_draft.prompt_preset = match v.as_str() {
                        "ops" | "security" | "script" | "windows" | "concise" | "" => v,
                        _ => "ops".to_string(),
                    };
                }
                "thinking" => {
                    st.ai_draft.thinking = match v.as_str() {
                        "off" | "low" | "medium" | "high" => v,
                        _ => "off".to_string(),
                    };
                }
                "model" if !v.trim().is_empty() => {
                    st.ai_draft.model = v.trim().to_string();
                }
                _ => {}
            }
            push_ai_settings_ui(ui, st);
        }
    );
    on!(
        ui,
        inner,
        on_ai_toggle,
        |ui, st, field: SharedString, value: bool| {
            match field.as_str() {
                "enabled" => st.ai_draft.enabled = value,
                "action_read_terminal" => st.ai_draft.allow_read_terminal = value,
                "action_write_terminal" => st.ai_draft.allow_write_terminal = value,
                "action_list_sessions" => st.ai_draft.allow_list_sessions = value,
                "action_file_list" => st.ai_draft.allow_file_list = value,
                "action_file_read" => st.ai_draft.allow_file_read = value,
                "require_confirm_write" => st.ai_draft.require_confirm_write = value,
                "auto_tools" => st.ai_draft.auto_tools_enabled = value,
                _ => {}
            }
            push_ai_settings_ui(ui, st);
        }
    );
    on!(ui, inner, on_ai_clear_key, |ui, st| {
        if !st.ai_draft.key_input.is_empty() {
            st.ai_draft.key_input.clear();
            st.ai_draft.key_clear = false;
        } else {
            st.ai_draft.key_clear = !st.ai_draft.key_clear;
        }
        push_ai_settings_ui(ui, st);
    });
    on!(ui, inner, on_ai_test, |ui, st| {
        if st.ai_test_busy {
            return;
        }
        let latest = st.backend.service().get_settings();
        let base = backend::apply_settings_to_app(&latest, &st.settings_draft);
        let settings = match backend::apply_ai_form_to_app(&base, &st.ai_draft) {
            Ok(s) => s,
            Err(e) => {
                st.ai_test_status = format!("配置无效：{e}");
                push_ai_settings_ui(ui, st);
                return;
            }
        };
        st.ai_test_busy = true;
        st.ai_test_status = "测试中…".into();
        let token = st.backend.next_token();
        st.ai_probe_token = token;
        st.backend
            .spawn_ai_probe(token, backend::AiProbeKind::Test, settings);
        push_ai_settings_ui(ui, st);
    });
    on!(ui, inner, on_ai_fetch_models, |ui, st| {
        if st.ai_test_busy {
            return;
        }
        let latest = st.backend.service().get_settings();
        let base = backend::apply_settings_to_app(&latest, &st.settings_draft);
        let settings = match backend::apply_ai_form_to_app(&base, &st.ai_draft) {
            Ok(s) => s,
            Err(e) => {
                st.ai_test_status = format!("配置无效：{e}");
                push_ai_settings_ui(ui, st);
                return;
            }
        };
        st.ai_test_busy = true;
        st.ai_test_status = "获取模型列表…".into();
        st.ai_fetched_models.clear();
        let token = st.backend.next_token();
        st.ai_probe_token = token;
        st.backend
            .spawn_ai_probe(token, backend::AiProbeKind::Models, settings);
        push_ai_settings_ui(ui, st);
    });
    on!(
        ui,
        inner,
        on_settings_extra_edit,
        |ui, st, field: SharedString, value: SharedString| {
            settings_extra_edit(ui, st, field.as_str(), value.as_str());
        }
    );
    on!(
        ui,
        inner,
        on_settings_extra_action,
        |ui, st, action: SharedString, arg: SharedString| {
            settings_extra_action(ui, st, action.as_str(), arg.as_str());
        }
    );

    // ── vault ─────────────────────────────────────────────────────────────
    on!(
        ui,
        inner,
        on_home_search_focus_changed,
        |_ui, st, focused: bool| {
            st.home_search_focused = focused;
        }
    );
    on!(
        ui,
        inner,
        on_file_input_focus_changed,
        |_ui, st, focused: bool| {
            st.file_panel_input_focused = focused;
        }
    );
    on!(ui, inner, on_shortcut_record, |ui, st, id: SharedString| {
        toggle_shortcut_recording(ui, st, id.as_str());
    });
    on!(ui, inner, on_shortcut_reset, |ui, st| {
        reset_custom_shortcuts(ui, st);
    });
    on!(ui, inner, on_shortcut_help_close, |ui, st| {
        close_shortcut_help(ui, st, false);
    });
    on!(ui, inner, on_toast_action, |ui, st| {
        let kind = st.toast_gen.take_action(ui, None);
        st.toast_action_kind = 0;
        if kind >= TOAST_ACTION_UNDO_CLOSE_BASE {
            undo_closed_tab_for(ui, st, kind - TOAST_ACTION_UNDO_CLOSE_BASE);
        } else if kind == TOAST_ACTION_UNDO_CLOSE {
            undo_closed_tab(ui, st);
        }
        let open_dir_range = crate::graphics::TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE
            ..(crate::graphics::TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE
                + crate::graphics::GFX_OPEN_DIR_ACTION_SLOTS);
        if open_dir_range.contains(&kind) {
            let msg = crate::graphics::open_received_files_dir_action(ui, st, kind);
            notify(ui, &st.toast_gen, msg);
        }
    });
    on!(ui, inner, on_toast_dismiss, |ui, st| {
        st.toast_gen.remove(ui, None);
        st.toast_action_kind = 0;
    });
    on!(ui, inner, on_toast_item_action, |ui, st, id: i32| {
        let kind = st.toast_gen.take_action(ui, Some(id.max(0) as u64));
        if kind >= TOAST_ACTION_UNDO_CLOSE_BASE {
            undo_closed_tab_for(ui, st, kind - TOAST_ACTION_UNDO_CLOSE_BASE);
        } else if kind == TOAST_ACTION_UNDO_CLOSE {
            undo_closed_tab(ui, st);
        }
        let open_dir_range = crate::graphics::TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE
            ..(crate::graphics::TOAST_ACTION_GFX_OPEN_RECEIVED_DIR_BASE
                + crate::graphics::GFX_OPEN_DIR_ACTION_SLOTS);
        if open_dir_range.contains(&kind) {
            let msg = crate::graphics::open_received_files_dir_action(ui, st, kind);
            notify(ui, &st.toast_gen, msg);
        }
    });
    on!(ui, inner, on_toast_item_dismiss, |ui, st, id: i32| {
        st.toast_gen.remove(ui, Some(id.max(0) as u64));
    });
    on!(ui, inner, on_activity_toggle, |ui, st| {
        st.activity_open = !st.activity_open;
        ui.set_activity_open(st.activity_open);
    });
    on!(ui, inner, on_activity_close, |ui, st| {
        st.activity_open = false;
        ui.set_activity_open(false);
    });
    on!(ui, inner, on_activity_clear, |ui, st| {
        st.toast_gen.clear_activities(ui);
    });
    on!(ui, inner, on_activity_copy_all, |ui, st| {
        let text = st.toast_gen.activities_text();
        if text.is_empty() {
            return;
        }
        match copy_to_clipboard(&text) {
            Ok(()) => notify(ui, &st.toast_gen, "已复制全部活动记录"),
            Err(e) => notify(ui, &st.toast_gen, format!("复制活动记录失败：{e}")),
        }
    });
    on!(ui, inner, on_activity_copy_item, |ui, st, id: i32| {
        if let Some(text) = st.toast_gen.activity_text_by_id(id.max(0) as u64) {
            match copy_to_clipboard(&text) {
                Ok(()) => notify(ui, &st.toast_gen, "已复制该条活动记录"),
                Err(e) => notify(ui, &st.toast_gen, format!("复制活动记录失败：{e}")),
            }
        }
    });
    on!(
        ui,
        inner,
        on_home_card_context,
        |ui, st, id: i32, x: f32, y: f32| {
            open_home_card_ctx(ui, st, id, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_home_group_context,
        |ui, st, name: SharedString, x: f32, y: f32| {
            open_home_group_ctx(ui, st, name.as_str(), x, y);
        }
    );
    on!(
        ui,
        inner,
        on_home_blank_context,
        |ui, st, x: f32, y: f32| {
            open_home_blank_ctx(ui, st, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_workspace_tab_context,
        |ui, st, id: i32, x: f32, y: f32| {
            open_tab_ctx(ui, st, id, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_workspace_file_context,
        |ui, st, index: i32, x: f32, y: f32| {
            open_file_ctx(ui, st, index, x, y);
        }
    );
    on!(
        ui,
        inner,
        on_workspace_file_blank_context,
        |ui, st, x: f32, y: f32| {
            open_file_blank_ctx(ui, st, x, y);
        }
    );
    on!(ui, inner, on_workspace_selection_copy, |ui, st| {
        copy_terminal_selection(ui, st);
    });
    on!(ui, inner, on_workspace_selection_clear, |ui, st| {
        clear_terminal_selection(ui, st);
    });
    on!(ui, inner, on_workspace_file_panel_focused, |_ui, st| {
        st.file_panel_focused = true;
    });
    on!(ui, inner, on_session_duplicate, |ui, st| {
        duplicate_active_session(ui, st);
    });
    on!(ui, inner, on_session_copy_ip, |ui, st| {
        if let Some(idx) = st.active_index() {
            let addr = st.sessions[idx].address();
            match copy_to_clipboard(&addr) {
                Ok(()) => notify(ui, &st.toast_gen, format!("已复制 IP 地址：{addr}")),
                Err(e) => notify(ui, &st.toast_gen, format!("复制 IP 地址失败：{e}")),
            }
        }
    });
    on!(ui, inner, on_session_reconnect, |ui, st| {
        reconnect_active_session(ui, st);
    });
    on!(ui, inner, on_sm_close, |ui, st| {
        close_server_mod(ui, st);
    });
    on!(ui, inner, on_sm_refresh, |ui, st| {
        if st.server_mod_open && !st.server_mod_busy {
            request_server_audit(ui, st);
        }
    });
    on!(ui, inner, on_sm_action, |ui, st, action: SharedString| {
        if st.server_mod_open {
            server_mod_action(ui, st, &action);
        }
    });
    on!(ui, inner, on_ws_session_dismiss_error, |ui, st| {
        if let Some(idx) = st.active_index() {
            st.sessions[idx].error_dismissed = true;
        }
        push_workspace(ui, st);
    });
    on!(ui, inner, on_ws_session_edit_connection, |ui, st| {
        let Some(idx) = st.active_index() else {
            return;
        };
        let service_id = st.sessions[idx].service_profile_id.clone();
        if let Some(conn_id) = st
            .model
            .connections
            .iter()
            .find(|c| c.service_id == service_id)
            .map(|c| c.id)
        {
            open_editor_edit(ui, st, conn_id);
        } else {
            notify(ui, &st.toast_gen, "当前会话缺少连接配置，无法编辑");
        }
    });
    on!(ui, inner, on_ctx_close, |ui, st| {
        close_ctx_menu(ui, st);
    });
    on!(
        ui,
        inner,
        on_ctx_pick,
        |ui, st, id: SharedString, index: i32| {
            ctx_pick(ui, st, id.to_string(), index);
        }
    );
    on!(ui, inner, on_ctx_hover, |ui, st, index: i32| {
        ctx_hover(ui, st, index);
    });
    on!(ui, inner, on_vault_init, |ui, st| {
        if st.vault_busy {
            return;
        }
        let pass = ui.get_vault_pass().to_string();
        if pass.chars().count() < 8 {
            notify(ui, &st.toast_gen, "主口令至少需要 8 个字符");
            return;
        }
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend.spawn_vault_op(token, VaultOp::Initialize, pass);
    });
    on!(ui, inner, on_vault_unlock, |ui, st| {
        if st.vault_busy {
            return;
        }
        let pass = ui.get_vault_pass().to_string();
        if pass.is_empty() {
            notify(ui, &st.toast_gen, "请输入主口令");
            return;
        }
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend.spawn_vault_op(token, VaultOp::Unlock, pass);
    });
    on!(ui, inner, on_vault_lock, |ui, st| {
        if st.vault_busy {
            return;
        }
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend
            .spawn_vault_op(token, VaultOp::Lock, String::new());
    });
    // 首次启动强制设置主口令：校验规则与原版 VaultSetupDialog 一致
    on!(ui, inner, on_vault_setup_submit, |ui, st| {
        if st.vault_busy {
            return;
        }
        let pass = ui.get_vault_setup_pass().to_string();
        let confirm = ui.get_vault_setup_confirm().to_string();
        let ack = ui.get_vault_setup_ack();
        let invalid = if pass.chars().count() < 8 {
            Some("主口令至少需要 8 个字符")
        } else if pass != confirm {
            Some("两次输入的主口令不一致")
        } else if !ack {
            Some("请先确认已了解主口令丢失无法恢复")
        } else {
            None
        };
        if let Some(msg) = invalid {
            ui.set_vault_setup_error(msg.into());
            notify(ui, &st.toast_gen, msg);
            return;
        }
        ui.set_vault_setup_error("".into());
        st.vault_busy = true;
        ui.set_vault_busy(true);
        let token = st.backend.next_token();
        st.vault_token = token;
        st.backend.spawn_vault_op(token, VaultOp::Initialize, pass);
    });

    // ── connection editor ─────────────────────────────────────────────────
    on!(ui, inner, on_editor_close, |ui, st| {
        close_editor(ui, st);
    });
    on!(
        ui,
        inner,
        on_editor_pick_protocol,
        |ui, st, proto: SharedString| {
            invalidate_editor_test(ui, st);
            if let Some(p) = Protocol::from_form(&proto) {
                ui.set_ed_protocol(p.as_str().into());
                ui.set_ed_port(
                    p.default_port()
                        .map(|v| v.to_string())
                        .unwrap_or_default()
                        .into(),
                );
                if p == Protocol::Local && ui.get_ed_host().trim().is_empty() {
                    ui.set_ed_host("127.0.0.1".into());
                }
                if p == Protocol::Serial {
                    refresh_editor_serial_ports(ui, st);
                } else {
                    ui.set_ed_serial_ports(model(Vec::<SharedString>::new()));
                }
                // 切换协议：重置认证方式（SSH 默认自动，其余默认密码）并清空已填密码。
                ui.set_ed_auth(
                    if p == Protocol::Ssh {
                        "auto"
                    } else {
                        "password"
                    }
                    .into(),
                );
                ui.set_ed_password("".into());
                if p != Protocol::Ssh {
                    ui.set_ed_proxy_kind("".into());
                    ui.set_ed_auth_note("".into());
                }
                ui.set_ed_error("".into());
            }
        }
    );
    on!(
        ui,
        inner,
        on_editor_pick_auth,
        |ui, st, auth: SharedString| {
            invalidate_editor_test(ui, st);
            let p = editor_protocol(ui);
            let a = auth.to_string();
            let normalized = match a.as_str() {
                "auto" if p == Protocol::Ssh => "auto",
                "publickey" if p == Protocol::Ssh => "publickey",
                "agent" if p == Protocol::Ssh => "agent",
                "nthash" if matches!(p, Protocol::Rdp | Protocol::Smb) => "nthash",
                _ => "password",
            };
            ui.set_ed_auth(normalized.into());
            ui.set_ed_error("".into());
            if normalized == "agent" && p == Protocol::Ssh && !st.editor_agent_loading {
                request_editor_agent_identities(ui, st);
            }
        }
    );
    on!(
        ui,
        inner,
        on_editor_save,
        |ui,
         st,
         _name: SharedString,
         _protocol: SharedString,
         _host: SharedString,
         _port: SharedString,
         _user: SharedString,
         _auth: SharedString,
         _group: SharedString,
         _fav: bool| {
            perform_editor_save(ui, st);
        }
    );
    on!(ui, inner, on_editor_test_connection, |ui, st| {
        if st.editor_test_token != 0 {
            return;
        }
        match build_editor_test_input(ui, st) {
            Ok(input) => {
                if editor_protocol(ui) == Protocol::Ssh {
                    let otp = ui.get_ed_otp_text().trim().to_string();
                    if !otp.is_empty() {
                        let _ = st.backend.service().set_ssh_otp(&otp);
                    }
                }
                let token = st.backend.next_token();
                st.editor_test_token = token;
                st.editor_test_sig = editor_test_signature(ui, st);
                ui.set_ed_error("".into());
                ui.set_ed_test_busy(true);
                ui.set_ed_test_status("正在测试连接…".into());
                ui.set_ed_test_logs("".into());
                st.backend.spawn_connection_test(token, input);
            }
            Err(msg) => {
                st.editor_test_token = 0;
                st.editor_test_sig.clear();
                ui.set_ed_test_busy(false);
                ui.set_ed_test_status(format!("✗ {msg}").into());
                ui.set_ed_test_logs("".into());
            }
        }
    });
    {
        let weak = ui.as_weak();
        let inner_fc = inner.clone();
        ui.on_editor_field_changed(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // May be invoked synchronously while a Rust callback already holds
            // the Inner borrow (e.g. protocol switch); rely on explicit reset
            // there and only clear stale results from UI-driven edits.
            if let Ok(mut st) = inner_fc.try_borrow_mut() {
                if !st.editor_open {
                    return;
                }
                if st.editor_test_token != 0
                    || !st.editor_test_sig.is_empty()
                    || ui.get_ed_test_busy()
                    || !ui.get_ed_test_status().is_empty()
                    || !ui.get_ed_test_logs().is_empty()
                {
                    invalidate_editor_test(&ui, &mut st);
                }
                if !ui.get_ed_error().is_empty() {
                    ui.set_ed_error("".into());
                }
            }
        });
    }

    on!(ui, inner, on_editor_pick_key_file, |ui, st, index: i32| {
        let Some(path) = native_pick_file(
            ui,
            st,
            "选择私钥文件",
            &[FileFilter::new("私钥 / 所有文件", &["*.*"])],
        ) else {
            return;
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                notify(ui, &st.toast_gen, format!("读取私钥文件失败：{e}"));
                return;
            }
        };
        if !text.contains("PRIVATE KEY-----") {
            notify(ui, &st.toast_gen, "所选文件不是 PEM / OpenSSH 私钥");
            return;
        }
        if index < 0 {
            ui.set_ed_key_text(text.into());
        } else if let Some(k) = st.editor_extra_keys.get_mut(index as usize) {
            k.content = text;
            push_editor_extra_keys_ui(ui, st);
        }
        notify(ui, &st.toast_gen, "已载入私钥文件");
    });
    on!(ui, inner, on_editor_pick_cert_file, |ui, st| {
        let Some(path) = native_pick_file(
            ui,
            st,
            "选择 OpenSSH 用户证书",
            &[FileFilter::new("证书 / 所有文件", &["*.*"])],
        ) else {
            return;
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                ui.set_ed_key_certificate(text.into());
                notify(ui, &st.toast_gen, "已载入证书文件");
            }
            Err(e) => notify(ui, &st.toast_gen, format!("读取证书文件失败：{e}")),
        }
    });
    on!(
        ui,
        inner,
        on_editor_pick_extra_cert_file,
        |ui, st, index: i32| {
            let Some(path) = native_pick_file(
                ui,
                st,
                "选择 OpenSSH 用户证书",
                &[FileFilter::new("证书 / 所有文件", &["*.*"])],
            ) else {
                return;
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    if let Some(k) = st.editor_extra_keys.get_mut(index.max(0) as usize) {
                        k.certificate = text;
                        push_editor_extra_keys_ui(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已为私钥 #{} 载入证书文件", index + 2),
                        );
                    }
                }
                Err(e) => notify(ui, &st.toast_gen, format!("读取证书文件失败：{e}")),
            }
        }
    );
    on!(
        ui,
        inner,
        on_editor_jump_move,
        |ui, st, index: i32, delta: i32| {
            let n = st.editor_jump_hosts.len();
            let from = index.max(0) as usize;
            if from >= n || delta == 0 {
                return;
            }
            let to = (from as i32 + delta).clamp(0, n as i32 - 1) as usize;
            if to != from {
                st.editor_jump_hosts.swap(from, to);
                push_editor_jump_hosts_ui(ui, st);
            }
        }
    );
    on!(ui, inner, on_editor_refresh_serial_ports, |ui, st| {
        refresh_editor_serial_ports(ui, st);
    });
    on!(
        ui,
        inner,
        on_editor_pick_serial_port,
        |ui, _st, port: SharedString| {
            ui.set_ed_host(port);
        }
    );
    on!(ui, inner, on_editor_key_add, |ui, st| {
        st.editor_extra_keys.push(ExtraKeyDraft::default());
        push_editor_extra_keys_ui(ui, st);
    });
    on!(ui, inner, on_editor_key_remove, |ui, st, index: i32| {
        if index >= 0 && (index as usize) < st.editor_extra_keys.len() {
            st.editor_extra_keys.remove(index as usize);
            push_editor_extra_keys_ui(ui, st);
        }
    });
    on!(
        ui,
        inner,
        on_editor_key_edit,
        |ui,
         st,
         index: i32,
         content: SharedString,
         passphrase: SharedString,
         certificate: SharedString| {
            if index >= 0 {
                if let Some(k) = st.editor_extra_keys.get_mut(index as usize) {
                    k.content = content.to_string();
                    k.passphrase = passphrase.to_string();
                    k.certificate = certificate.to_string();
                    push_editor_extra_keys_ui(ui, st);
                }
            }
        }
    );
    on!(ui, inner, on_editor_jump_add, |ui, st| {
        st.editor_jump_hosts.push(JumpHostDraft {
            auth: "password".into(),
            port: "22".into(),
            ..JumpHostDraft::default()
        });
        push_editor_jump_hosts_ui(ui, st);
    });
    on!(ui, inner, on_editor_jump_remove, |ui, st, index: i32| {
        if index >= 0 && (index as usize) < st.editor_jump_hosts.len() {
            st.editor_jump_hosts.remove(index as usize);
            push_editor_jump_hosts_ui(ui, st);
        }
    });
    on!(
        ui,
        inner,
        on_editor_jump_edit,
        |ui,
         st,
         index: i32,
         profile_ref: SharedString,
         host: SharedString,
         port: SharedString,
         username: SharedString,
         auth: SharedString,
         secret: SharedString| {
            if index >= 0 {
                if let Some(j) = st.editor_jump_hosts.get_mut(index as usize) {
                    j.profile_ref = profile_ref.to_string();
                    j.host = host.to_string();
                    j.port = port.to_string();
                    j.username = username.to_string();
                    j.auth = auth.to_string();
                    j.secret = secret.to_string();
                    push_editor_jump_hosts_ui(ui, st);
                }
            }
        }
    );

    on!(ui, inner, on_editor_agent_select_all, |ui, st| {
        let all = st
            .editor_agent_ids
            .iter()
            .map(|i| i.fingerprint.clone())
            .collect::<Vec<_>>()
            .join(",");
        ui.set_ed_agent_fingerprints(all.into());
        push_editor_agent_ui(ui, st);
    });
    on!(ui, inner, on_editor_agent_select_none, |ui, st| {
        ui.set_ed_agent_fingerprints("".into());
        push_editor_agent_ui(ui, st);
    });
    on!(
        ui,
        inner,
        on_editor_agent_toggle,
        |ui, st, fingerprint: SharedString, selected: bool| {
            let fp = fingerprint.to_string();
            let mut list: Vec<String> = ui
                .get_ed_agent_fingerprints()
                .split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
            if selected {
                if !list.iter().any(|x| x == &fp) {
                    list.push(fp);
                }
            } else {
                list.retain(|x| x != &fp);
            }
            ui.set_ed_agent_fingerprints(list.join(",").into());
            push_editor_agent_ui(ui, st);
        }
    );
    on!(ui, inner, on_editor_login_cleanup_request, |ui, st| {
        let _ = st;
        ui.set_ed_confirm_login_cleanup(true);
    });
    on!(ui, inner, on_editor_login_cleanup_cancel, |ui, st| {
        let _ = st;
        ui.set_ed_confirm_login_cleanup(false);
    });
    on!(ui, inner, on_editor_login_cleanup_confirm, |ui, st| {
        let _ = st;
        ui.set_ed_login_cleanup(true);
        ui.set_ed_confirm_login_cleanup(false);
    });

    // ── prompt / confirm ──────────────────────────────────────────────────
    on!(ui, inner, on_prompt_close, |ui, st| {
        close_prompt(ui, st);
    });
    on!(ui, inner, on_prompt_confirm, |ui, st, raw: SharedString| {
        let Some(mode) = st.prompt_mode.take() else {
            close_prompt(ui, st);
            return;
        };
        match mode {
            PromptMode::NewGroup => match st.model.add_group(&raw) {
                Ok(result) => {
                    let name = raw.trim().to_string();
                    st.model.select_group(&format!("g:{name}"));
                    let err = persist_prefs_now(st);
                    close_prompt(ui, st);
                    push_home(ui, st);
                    match result {
                        crate::model::GroupAdd::Created => {
                            notify(ui, &st.toast_gen, format!("已新建分组：{name}"))
                        }
                        crate::model::GroupAdd::Exists => {
                            notify(ui, &st.toast_gen, format!("分组「{name}」已存在，已切换"))
                        }
                    }
                    if let Some(e) = err {
                        notify(ui, &st.toast_gen, e);
                    }
                }
                Err(e) => {
                    ui.set_prompt_error(e.into());
                    st.prompt_mode = Some(PromptMode::NewGroup);
                }
            },
            PromptMode::RenameGroup(old) => {
                let old_name = old.clone();
                match st.model.rename_group(&old, &raw) {
                    Ok(()) => {
                        let new_name = raw.trim().to_string();
                        let affected: Vec<String> = st
                            .model
                            .connections
                            .iter()
                            .filter(|c| c.group.as_deref() == Some(new_name.as_str()))
                            .map(|c| c.service_id.clone())
                            .collect();
                        let mut sync_err: Option<String> = None;
                        for sid in &affected {
                            if let Err(e) = st
                                .backend
                                .service()
                                .set_profile_group(sid, Some(new_name.as_str()))
                            {
                                sync_err = Some(e);
                                break;
                            }
                        }
                        if let Some(e) = sync_err {
                            let _ = st.model.rename_group(&new_name, &old_name);
                            ui.set_prompt_error(format!("同步分组到共享服务失败：{e}").into());
                            st.prompt_mode = Some(PromptMode::RenameGroup(old_name));
                            return;
                        }
                        let _ = persist_prefs_now(st);
                        close_prompt(ui, st);
                        reload_home(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已重命名分组：{old_name} → {new_name}"),
                        );
                    }
                    Err(e) => {
                        ui.set_prompt_error(e.into());
                        st.prompt_mode = Some(PromptMode::RenameGroup(old_name));
                    }
                }
            }
            PromptMode::SetGroup {
                service_id,
                profile_name,
            } => {
                let raw_trim = raw.trim();
                let group = if raw_trim.is_empty() || raw_trim == "不分组（清除分组）" {
                    None
                } else if let Ok(n) = raw_trim.parse::<usize>() {
                    // 数字输入按已有自定义分组序号解析（1 开始）；越界保持弹框并提示。
                    let names = st.model.custom_group_names();
                    if n >= 1 && n <= names.len() {
                        Some(names[n - 1].clone())
                    } else {
                        ui.set_prompt_error("分组序号无效".into());
                        st.prompt_mode = Some(PromptMode::SetGroup {
                            service_id,
                            profile_name,
                        });
                        return;
                    }
                } else {
                    match validate_group_name(raw_trim) {
                        Ok(n) => Some(n),
                        Err(e) => {
                            ui.set_prompt_error(e.into());
                            st.prompt_mode = Some(PromptMode::SetGroup {
                                service_id,
                                profile_name,
                            });
                            return;
                        }
                    }
                };
                match st
                    .backend
                    .service()
                    .set_profile_group(&service_id, group.as_deref())
                {
                    Ok(_) => {
                        let msg = match &group {
                            Some(g) => {
                                if !st.model.groups.iter().any(|x| x == g) {
                                    st.model.groups.push(g.clone());
                                }
                                format!("已将「{profile_name}」移入分组：{g}")
                            }
                            None => format!("已清除「{profile_name}」的分组"),
                        };
                        let _ = persist_prefs_now(st);
                        close_prompt(ui, st);
                        reload_home(ui, st);
                        notify(ui, &st.toast_gen, msg);
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("设置分组失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::SetGroup {
                            service_id,
                            profile_name,
                        });
                    }
                }
            }
            PromptMode::MoveToGroup {
                service_id,
                profile_name,
            } => {
                let trimmed = raw.trim();
                let group = if let Ok(n) = trimmed.parse::<usize>() {
                    let names = st.model.custom_group_names();
                    if n >= 1 && n <= names.len() {
                        names[n - 1].clone()
                    } else {
                        ui.set_prompt_error("分组序号无效".into());
                        st.prompt_mode = Some(PromptMode::MoveToGroup {
                            service_id,
                            profile_name,
                        });
                        return;
                    }
                } else {
                    match validate_group_name(trimmed) {
                        Ok(n) if !n.is_empty() => n,
                        Ok(_) => {
                            ui.set_prompt_error("分组名不能为空".into());
                            st.prompt_mode = Some(PromptMode::MoveToGroup {
                                service_id,
                                profile_name,
                            });
                            return;
                        }
                        Err(e) => {
                            ui.set_prompt_error(e.into());
                            st.prompt_mode = Some(PromptMode::MoveToGroup {
                                service_id,
                                profile_name,
                            });
                            return;
                        }
                    }
                };
                match st
                    .backend
                    .service()
                    .set_profile_group(&service_id, Some(&group))
                {
                    Ok(_) => {
                        if !st.model.groups.iter().any(|g| g == &group) {
                            st.model.groups.push(group.clone());
                        }
                        let _ = persist_prefs_now(st);
                        close_prompt(ui, st);
                        reload_home(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已将「{profile_name}」移入分组：{group}"),
                        );
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("设置分组失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::MoveToGroup {
                            service_id,
                            profile_name,
                        });
                    }
                }
            }
            PromptMode::CopyToGroup { service_id } => {
                let trimmed = raw.trim();
                let group = if let Ok(n) = trimmed.parse::<usize>() {
                    let names = st.model.custom_group_names();
                    if n >= 1 && n <= names.len() {
                        names[n - 1].clone()
                    } else {
                        ui.set_prompt_error("分组序号无效".into());
                        st.prompt_mode = Some(PromptMode::CopyToGroup { service_id });
                        return;
                    }
                } else {
                    match validate_group_name(trimmed) {
                        Ok(n) if !n.is_empty() => n,
                        Ok(_) => {
                            ui.set_prompt_error("分组名不能为空".into());
                            st.prompt_mode = Some(PromptMode::CopyToGroup { service_id });
                            return;
                        }
                        Err(e) => {
                            ui.set_prompt_error(e.into());
                            st.prompt_mode = Some(PromptMode::CopyToGroup { service_id });
                            return;
                        }
                    }
                };
                match st
                    .backend
                    .service()
                    .duplicate_profile(&service_id, Some(group.as_str()))
                {
                    Ok(p) => {
                        if !st.model.groups.iter().any(|g| g == &group) {
                            st.model.groups.push(group.clone());
                        }
                        let _ = persist_prefs_now(st);
                        close_prompt(ui, st);
                        reload_home(ui, st);
                        notify(ui, &st.toast_gen, format!("已复制连接：{}", p.name));
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("复制连接失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::CopyToGroup { service_id });
                    }
                }
            }
            PromptMode::SaveWorkspace => {
                let name = raw.trim().to_string();
                if name.is_empty() {
                    ui.set_prompt_error("工作区名称不能为空".into());
                    st.prompt_mode = Some(PromptMode::SaveWorkspace);
                    return;
                }
                match st.backend.service().save_workspace(&name) {
                    Ok(()) => {
                        st.workspaces = st.backend.service().list_workspaces();
                        close_prompt(ui, st);
                        push_home(ui, st);
                        notify(ui, &st.toast_gen, format!("已保存工作区：{name}"));
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("保存工作区失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::SaveWorkspace);
                    }
                }
            }
            PromptMode::LoadWorkspace => {
                let name = raw.trim().to_string();
                if name.is_empty() {
                    ui.set_prompt_error("工作区名称不能为空".into());
                    st.prompt_mode = Some(PromptMode::LoadWorkspace);
                    return;
                }
                match st.backend.service().load_workspace(&name) {
                    Ok(()) => {
                        st.workspaces = st.backend.service().list_workspaces();
                        close_prompt(ui, st);
                        push_home(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            format!("已加载工作区：{name}（请重新打开对应连接）"),
                        );
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("加载工作区失败：{e}").into());
                        st.prompt_mode = Some(PromptMode::LoadWorkspace);
                    }
                }
            }
            PromptMode::FileMkdir {
                tab_id,
                proto,
                sid,
                dir,
            } => {
                let name = match validate_entry_name(&raw, "文件夹名称") {
                    Ok(n) => n,
                    Err(e) => {
                        ui.set_prompt_error(e.into());
                        st.prompt_mode = Some(PromptMode::FileMkdir {
                            tab_id,
                            proto,
                            sid,
                            dir,
                        });
                        return;
                    }
                };
                let path = join_service_entry(proto, &dir, &name);
                close_prompt(ui, st);
                spawn_file_job_ui(st, FileJob::Mkdir { proto, sid, path }, Some(tab_id), true);
            }
            PromptMode::FileNew {
                tab_id,
                proto,
                sid,
                dir,
            } => {
                let name = match validate_entry_name(&raw, "文件名") {
                    Ok(n) => n,
                    Err(e) => {
                        ui.set_prompt_error(e.into());
                        st.prompt_mode = Some(PromptMode::FileNew {
                            tab_id,
                            proto,
                            sid,
                            dir,
                        });
                        return;
                    }
                };
                let path = join_service_entry(proto, &dir, &name);
                close_prompt(ui, st);
                spawn_file_job_ui(
                    st,
                    FileJob::WriteFile {
                        proto,
                        sid,
                        path,
                        content: String::new(),
                    },
                    Some(tab_id),
                    true,
                );
            }
            PromptMode::FileRename {
                tab_id,
                proto,
                sid,
                from,
                dir,
                old_name,
            } => {
                let new_name = match validate_entry_name(&raw, "新名称") {
                    Ok(n) => n,
                    Err(e) => {
                        ui.set_prompt_error(e.into());
                        st.prompt_mode = Some(PromptMode::FileRename {
                            tab_id,
                            proto,
                            sid,
                            from,
                            dir,
                            old_name,
                        });
                        return;
                    }
                };
                if new_name == old_name {
                    ui.set_prompt_error("名称未变化".into());
                    st.prompt_mode = Some(PromptMode::FileRename {
                        tab_id,
                        proto,
                        sid,
                        from,
                        dir,
                        old_name,
                    });
                    return;
                }
                let to = join_service_entry(proto, &dir, &new_name);
                close_prompt(ui, st);
                spawn_file_job_ui(
                    st,
                    FileJob::Rename {
                        proto,
                        sid,
                        from,
                        to,
                    },
                    Some(tab_id),
                    true,
                );
            }
            PromptMode::McpRevealToken => {
                let pass = raw.to_string();
                ui.set_prompt_value("".into());
                match st.backend.service().mcp_http_reveal_token(Some(&pass)) {
                    Ok(tok) => {
                        close_prompt(ui, st);
                        st.extra_ui.http_visible_token = Some(tok);
                        st.extra_ui.http_error.clear();
                        push_extra_ui(ui, st);
                        notify(
                            ui,
                            &st.toast_gen,
                            "主口令校验通过，已显示历史 MCP Auth Token（仅本次显示，不写入日志）",
                        );
                    }
                    Err(e) => {
                        ui.set_prompt_error(format!("校验或读取失败：{e}").into());
                        ui.set_prompt_value("".into());
                        ui.set_prompt_password(true);
                        st.prompt_mode = Some(PromptMode::McpRevealToken);
                    }
                }
            }
            PromptMode::EnableSudo { tab_id, sid } => {
                let _ = tab_id;
                let password = raw.to_string();
                // Never retain the plaintext password in UI state or logs.
                ui.set_prompt_value("".into());
                ui.set_prompt_password(false);
                close_prompt(ui, st);
                let pw = if password.is_empty() {
                    None
                } else {
                    Some(password.as_str())
                };
                match st.backend.service().enable_sudo(&sid, pw) {
                    Ok(()) => notify(ui, &st.toast_gen, "已请求启用 SUDO 提权，等待服务端确认…"),
                    Err(e) => notify(ui, &st.toast_gen, format!("启用 SUDO 提权失败：{e}")),
                }
            }
        }
    });
    on!(ui, inner, on_confirm_close, |ui, st| {
        close_confirm(ui, st);
    });
    on!(
        ui,
        inner,
        on_confirm_check_changed,
        |ui, _st, checked: bool| {
            ui.set_confirm_checked(checked);
        }
    );
    on!(ui, inner, on_confirm_third, |ui, st| {
        let action = st.confirm_action.take();
        let checked = ui.get_confirm_checked();
        st.confirm_open = false;
        ui.set_confirm_open(false);
        ui.set_confirm_third_label("".into());
        ui.set_confirm_third_primary(false);
        ui.set_confirm_check_label("".into());
        ui.set_confirm_checked(false);
        ui.set_confirm_danger(true);
        match action {
            Some(ConfirmAction::CloseWindow) => {
                if checked {
                    save_close_action(ui, st, CloseAction::Tray);
                }
                let _ = hide_window_to_tray(ui, st);
            }
            Some(ConfirmAction::FtpDownloadResume {
                tab_id,
                proto,
                sid,
                remote_path,
                local_path,
            }) => {
                spawn_file_job_ui(
                    st,
                    FileJob::Download {
                        proto,
                        sid,
                        remote_path,
                        local_path,
                        resume: Some(true),
                    },
                    Some(tab_id),
                    true,
                );
            }
            Some(ConfirmAction::ImportProfiles { text }) => {
                run_import_profiles(ui, st, text, "merge");
            }
            _ => {}
        }
    });
    on!(ui, inner, on_confirm_accept, |ui, st| {
        let action = st.confirm_action.take();
        let checked = ui.get_confirm_checked();
        st.confirm_open = false;
        ui.set_confirm_open(false);
        ui.set_confirm_third_label("".into());
        ui.set_confirm_third_primary(false);
        ui.set_confirm_check_label("".into());
        ui.set_confirm_checked(false);
        ui.set_confirm_danger(true);
        match action {
            Some(ConfirmAction::DeleteGroup(name)) => {
                let affected: Vec<String> = st
                    .model
                    .connections
                    .iter()
                    .filter(|c| c.group.as_deref() == Some(name.as_str()))
                    .map(|c| c.service_id.clone())
                    .collect();
                let mut sync_err: Option<String> = None;
                for sid in &affected {
                    if let Err(e) = st.backend.service().set_profile_group(sid, None) {
                        sync_err = Some(e);
                        break;
                    }
                }
                st.model.delete_group(&name);
                let perr = persist_prefs_now(st);
                reload_home(ui, st);
                let mut msg = format!("已删除分组：{name}");
                if let Some(e) = sync_err {
                    msg.push_str(&format!("（部分连接分组同步失败：{e}）"));
                }
                notify(ui, &st.toast_gen, msg);
                if let Some(e) = perr {
                    notify(ui, &st.toast_gen, e);
                }
                restore_focus_if_workspace(st);
            }
            Some(ConfirmAction::SmbEnableRam { sid }) => {
                st.smb_ram_busy = true;
                st.smb_ram_label = "写入中".into();
                push_workspace(ui, st);
                st.backend.spawn_smb_ram_enable(sid);
            }
            Some(ConfirmAction::McpCallTool { server, tool, args }) => {
                let token = st.backend.next_token();
                st.extra_ui.mcp_call_token = token;
                st.extra_ui.mcp_calling = true;
                st.extra_ui.mcp_call_result.clear();
                st.backend
                    .spawn_mcp_call_tool(token, server, tool, args, true);
                push_extra_ui(ui, st);
            }
            Some(ConfirmAction::DeleteFile {
                tab_id,
                proto,
                sid,
                path,
                is_dir,
            }) => {
                // Reuse st.toast_gen before spawn helper borrows st mutably.
                spawn_file_job_ui(
                    st,
                    FileJob::Remove {
                        proto,
                        sid,
                        path,
                        is_dir,
                    },
                    Some(tab_id),
                    true,
                );
                restore_focus_if_workspace(st);
            }
            Some(ConfirmAction::DiscardFileEdit) => {
                close_file_editor(ui, st);
            }
            Some(ConfirmAction::CloseTabDiscardFileEdit { tab_id }) => {
                close_tab_now(ui, st, tab_id);
            }
            Some(ConfirmAction::QuitDiscardFileEdit) => {
                perform_quit(ui, st);
            }
            Some(ConfirmAction::DetachedWindowDiscard { window_id }) => {
                if !merge_detached_to_main(ui, st) {
                    close_detached_window(ui, st, window_id);
                }
            }
            Some(ConfirmAction::FtpDownloadResume {
                tab_id,
                proto,
                sid,
                remote_path,
                local_path,
            }) => {
                spawn_file_job_ui(
                    st,
                    FileJob::Download {
                        proto,
                        sid,
                        remote_path,
                        local_path,
                        resume: Some(false),
                    },
                    Some(tab_id),
                    true,
                );
            }
            Some(ConfirmAction::PasteMultiline { text }) => {
                if checked {
                    st.settings_saved.confirm_multiline_paste = false;
                    st.settings_draft.confirm_multiline_paste = false;
                    let _ = persist_toggled_visual_settings(st);
                    push_settings(ui, st);
                }
                terminal::paste_text_into_active(ui, st, &text);
            }
            Some(ConfirmAction::DeleteConnection { service_id, name }) => {
                match st.backend.service().delete_profile(&service_id) {
                    Ok(()) => {
                        reload_home(ui, st);
                        notify(ui, &st.toast_gen, format!("已删除连接：{name}"));
                    }
                    Err(e) => {
                        notify(ui, &st.toast_gen, format!("删除连接失败：{e}"));
                    }
                }
                restore_focus_if_workspace(st);
            }
            Some(ConfirmAction::CloseWindow) => {
                if checked {
                    save_close_action(ui, st, CloseAction::Quit);
                }
                request_quit(ui, st);
            }
            Some(ConfirmAction::ImportProfiles { text }) => {
                run_import_profiles(ui, st, text, "replace");
            }
            Some(ConfirmAction::BackupResetPrefs) => {
                backup_and_reset_prefs(ui, st);
            }
            None => {
                restore_focus_if_workspace(st);
                terminal::tick(ui, st);
            }
        }
    });

    // Unified physical keyboard / IME / focus / drag-drop bridge. Slint's winit
    // backend stores only one `window_event_filter` per window, so all of these
    // must go through the same registration (separate registrations overwrite
    // each other, which broke ordinary-launch terminal input and shortcuts).
    {
        let inner_active = inner.clone();
        let inner_host = inner.clone();
        let inner_drop = inner.clone();
        let inner_geom = inner.clone();
        let weak_host = ui.as_weak();
        let weak_geom = ui.as_weak();
        crate::input::install_unified_window_events(
            ui.window(),
            move || {
                inner_active
                    .try_borrow()
                    .ok()
                    .and_then(|st| terminal::active_binding(&st))
            },
            move |event| {
                if let Some(ui) = weak_host.upgrade() {
                    if let Ok(mut st) = inner_host.try_borrow_mut() {
                        match event {
                            jsh_terminal_view::HostInputEvent::Focus(true) => {
                                crate::graphics::on_window_focus(&mut st);
                            }
                            jsh_terminal_view::HostInputEvent::Focus(false) => {
                                crate::graphics::on_window_blur(&mut st);
                            }
                            _ => {}
                        }
                        if terminal::handle_host_input(&ui, &mut st, event) {
                            return jsh_terminal_view::InputDisposition::Consumed;
                        }
                    }
                }
                jsh_terminal_view::InputDisposition::Continue
            },
            move |ev| {
                if let Ok(mut st) = inner_drop.try_borrow_mut() {
                    on_window_drop_event(&mut st, ev);
                }
            },
            move |ev| {
                if let Some(ui) = weak_geom.upgrade() {
                    if let Ok(mut st) = inner_geom.try_borrow_mut() {
                        on_window_geometry_event(&ui, &mut st, ev);
                    }
                }
            },
        );
    }

    inner
}

// ── startup views / CLI helpers ───────────────────────────────────────────

/// Apply a named view before the event loop starts (CLI `--view`).
/// Returns false when the view name is unknown (home is used).
pub fn apply_view(ui: &AppWindow, inner: &Rc<RefCell<Inner>>, view: &str) -> bool {
    let mut st = inner.borrow_mut();
    match view {
        "home" => true,
        "workspace" | "workspace-monitor" | "workspace-ai" | "workspace-transfers" => {
            let Some(local_id) = st
                .model
                .connections
                .iter()
                .find(|c| c.protocol == Protocol::Local)
                .map(|c| c.id)
            else {
                return false;
            };
            if !open_profile_session(ui, &mut st, local_id) {
                return false;
            }
            let panel = match view {
                "workspace-monitor" => 1,
                "workspace-ai" => 2,
                "workspace-transfers" => 4,
                _ => 0,
            };
            if panel > 0 {
                if let Some(idx) = st.active_index() {
                    st.sessions[idx].right_panel = panel;
                }
                if view == "workspace-transfers" {
                    seed_preview_transfers(&st);
                    refresh_transfers(&mut st);
                }
                push_workspace(ui, &mut st);
            }
            true
        }
        "workspace-local" => {
            open_local_tab(ui, &mut st);
            true
        }
        "workspace-term-picker" => {
            open_local_tab(ui, &mut st);
            ui.set_ws_term_picker_open(true);
            true
        }
        "workspace-split-horizontal" | "workspace-split-vertical" | "workspace-split" => {
            open_local_tab(ui, &mut st);
            let dir = if view == "workspace-split-vertical" {
                1
            } else {
                0
            };
            split_active_pane(ui, &mut st, dir);
            new_local_in_secondary_pane(ui, &mut st);
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "workspace-split-empty" => {
            open_local_tab(ui, &mut st);
            split_active_pane(ui, &mut st, 0);
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "workspace-split-tree" | "workspace-split-tree4" => {
            open_local_tab(ui, &mut st);
            let Some(tab_idx) = st.active_index() else {
                return false;
            };
            ensure_primary_pane_tree(&mut st, tab_idx);
            let Some(leaf_a) = st.sessions[tab_idx].panes.as_ref().map(|p| p.active_leaf) else {
                return false;
            };
            if !split_leaf_by_id(ui, &mut st, leaf_a, 0) {
                return false;
            }
            let Some(leaves) = st.sessions[tab_idx]
                .panes
                .as_ref()
                .map(|p| p.root.ordered_leaves())
            else {
                return false;
            };
            let Some(leaf_b) = leaves.get(1).map(|(id, _)| *id) else {
                return false;
            };
            new_local_in_leaf(ui, &mut st, leaf_b);
            let Some(tab_idx) = st.active_index() else {
                return false;
            };
            if !split_leaf_by_id(ui, &mut st, leaf_b, 1) {
                return false;
            }
            let Some(leaves) = st.sessions[tab_idx]
                .panes
                .as_ref()
                .map(|p| p.root.ordered_leaves())
            else {
                return false;
            };
            let Some(leaf_c) = leaves.iter().map(|(id, _)| *id).next_back() else {
                return false;
            };
            new_local_in_leaf(ui, &mut st, leaf_c);
            if view == "workspace-split-tree4" {
                let Some(tab_idx) = st.active_index() else {
                    return false;
                };
                if !split_leaf_by_id(ui, &mut st, leaf_b, 0) {
                    return false;
                }
                let Some(leaves) = st.sessions[tab_idx]
                    .panes
                    .as_ref()
                    .map(|p| p.root.ordered_leaves())
                else {
                    return false;
                };
                let Some(leaf_d) = leaves
                    .iter()
                    .find(|(id, sid)| {
                        *id != leaf_a && *id != leaf_b && *id != leaf_c && sid.is_none()
                    })
                    .map(|(id, _)| *id)
                else {
                    return false;
                };
                new_local_in_leaf(ui, &mut st, leaf_d);
            }
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "command-palette" => {
            open_local_tab(ui, &mut st);
            open_command_palette(ui, &mut st);
            ui.set_toast_visible(false);
            ui.set_toast_text("".into());
            true
        }
        "workspace-ssh" | "workspace-rdp" => {
            let want = if view == "workspace-rdp" {
                Protocol::Rdp
            } else {
                Protocol::Ssh
            };
            let Some(id) = st
                .model
                .connections
                .iter()
                .find(|c| c.protocol == want)
                .map(|c| c.id)
            else {
                return false;
            };
            open_profile_session(ui, &mut st, id)
        }
        "workspace-forward" => {
            let Some(id) = st
                .model
                .connections
                .iter()
                .find(|c| c.protocol == Protocol::Ssh)
                .map(|c| c.id)
            else {
                return false;
            };
            if !open_profile_session(ui, &mut st, id) {
                return false;
            }
            if let Some(idx) = st.active_index() {
                st.sessions[idx].right_panel = 3;
            }
            push_workspace(ui, &mut st);
            true
        }
        "settings-appearance" => {
            open_settings(ui, &mut st, 0);
            true
        }
        "settings-shortcuts" => {
            open_settings(ui, &mut st, 1);
            true
        }
        "settings-terminal" => {
            open_settings(ui, &mut st, 2);
            true
        }
        "settings-graphics" => {
            open_settings(ui, &mut st, 3);
            true
        }
        "settings-ai" => {
            open_settings(ui, &mut st, 4);
            true
        }
        "settings-mcp" => {
            open_settings(ui, &mut st, 5);
            true
        }
        "settings-mcp-editor" => {
            open_settings(ui, &mut st, 5);
            settings_extra_action(ui, &mut st, "mcp:new", "");
            true
        }
        "settings-ai-models" => {
            open_settings(ui, &mut st, 4);
            st.ai_fetched_models = vec![
                "gpt-4o-mini".to_string(),
                "gpt-4.1".to_string(),
                "gpt-4.1-mini".to_string(),
            ];
            push_ai_settings_ui(ui, &st);
            true
        }
        "update-modal" => {
            st.update_result = Some(crate::updater::UpdateCheckResult {
                current_version: "0.0.4".into(),
                latest_version: "0.0.5".into(),
                has_update: true,
                release_notes: "## 更新内容\n- 原生桌面体验优化\n- 修复若干问题\n- 新增在线更新与多格式预览".into(),
                published_at: "2026-12-22T00:00:00Z".into(),
                release_url: "https://github.com/pur3w1n3/JokerShell/releases".into(),
                asset_name: Some("JokerShell-windows-x86_64-setup.exe".into()),
                asset_url: Some("https://github.com/pur3w1n3/JokerShell/releases/download/v0.0.5/JokerShell-windows-x86_64-setup.exe".into()),
                asset_size: 14_680_064,
                checksums_url: Some("https://github.com/pur3w1n3/JokerShell/releases/download/v0.0.5/SHA256SUMS.txt".into()),
                install_mode: "installed".into(),
                can_auto_update: true,
                repo: "pur3w1n3/JokerShell".into(),
            });
            st.update_modal_open = true;
            st.update_error.clear();
            st.update_progress = None;
            push_update_ui(ui, &st);
            true
        }
        "activity-center" => {
            notify_styled(
                ui,
                &st.toast_gen,
                "已复制文件路径：C:/data/project/README.md",
                0,
                "",
                0,
                60_000,
            );
            notify_styled(
                ui,
                &st.toast_gen,
                "连接失败：目标主机不可达（示例提示）",
                1,
                "",
                0,
                60_000,
            );
            notify_styled(
                ui,
                &st.toast_gen,
                "已断开 SSH 会话 prod-web-01",
                0,
                "撤销",
                1,
                60_000,
            );
            st.activity_open = true;
            ui.set_activity_open(true);
            true
        }
        "settings-vault" => {
            open_settings(ui, &mut st, 6);
            true
        }
        "settings-known-hosts" => {
            open_settings(ui, &mut st, 7);
            true
        }
        "settings-audit" => {
            open_settings(ui, &mut st, 8);
            true
        }
        "settings-cleanup" => {
            open_settings(ui, &mut st, 9);
            true
        }
        "settings-about" => {
            open_settings(ui, &mut st, 10);
            true
        }
        "shortcuts-help" => {
            open_local_tab(ui, &mut st);
            open_shortcut_help(ui, &mut st);
            true
        }
        "home-session" => {
            open_local_tab(ui, &mut st);
            st.page = 0;
            terminal::clear_focus(&mut st);
            push_home(ui, &st);
            push_workspace(ui, &mut st);
            true
        }
        "home-context" => {
            if let Some(cid) = st.model.connections.first().map(|c| c.id) {
                open_home_card_ctx(ui, &mut st, cid, 520.0, 250.0);
            }
            true
        }
        "workspace-tab-context" => {
            let tid = open_local_tab(ui, &mut st);
            open_tab_ctx(ui, &mut st, tid, 150.0, 70.0);
            true
        }
        "editor" => {
            open_editor_new(ui, &mut st);
            true
        }
        "editor-file" | "editor-json-tree" | "editor-csv-table" | "editor-markdown" => {
            let (file_name, content, auto_json) = match view {
                "editor-json-tree" => (
                    "preview-tree.json",
                    "{\n  \"name\": \"jokershell\",\n  \"version\": \"0.0.4\",\n  \"features\": [\"terminal\", \"files\", \"rdp\"],\n  \"nested\": { \"ok\": true, \"count\": 3 }\n}\n",
                    true,
                ),
                "editor-csv-table" => (
                    "preview-table.csv",
                    "name,protocol,status,size\nprod-web-01,SSH,ready,128\nwin-dc01,RDP,ready,4096\nnas-01,SMB,idle,512\nbackup-01,SFTP,paused,2048\n",
                    false,
                ),
                "editor-markdown" => (
                    "preview-readme.md",
                    "# JokerShell\n\n## 原生桌面\n\n- Rust + Slint\n- 真实共享服务\n\n> 富预览渲染\n\n```rust\nfn main() {}\n```\n\n---\n\n[项目主页](https://github.com/pur3w1n3/JokerShell)\n",
                    false,
                ),
                _ => (
                    "preview-notes.txt",
                    "# JokerShell 文件编辑器\n第一行：真实读取本地文件（read_local_file）\n第二行：编辑后通过 write_local_file 保存\n\nfn main() {\n    println!(\"hello from native editor\");\n}\n",
                    false,
                ),
            };
            let sample = st.backend.data_dir().join(file_name);
            if !sample.is_file() {
                let _ = std::fs::write(&sample, content);
            }
            let Some(local_id) = st
                .model
                .connections
                .iter()
                .find(|c| c.protocol == Protocol::Local)
                .map(|c| c.id)
            else {
                return false;
            };
            if !open_profile_session(ui, &mut st, local_id) {
                return false;
            }
            let tab_id = st.sessions.last().map(|s| s.id);
            st.auto_json_tree = auto_json;
            open_file_editor_path(
                ui,
                &mut st,
                tab_id,
                Protocol::Local,
                None,
                sample.to_string_lossy().to_string(),
                file_name.into(),
            );
            true
        }
        _ => false,
    }
}

/// Pump backend events until startup connections settle (or `timeout_ms`).
/// Used by `--screenshot` for workspace views (runs before the event loop).
pub fn wait_for_view_ready(ui: &AppWindow, inner: &Rc<RefCell<Inner>>, timeout_ms: u64) -> bool {
    let start = Instant::now();
    let mut settled_at: Option<Instant> = None;
    loop {
        process_backend_events(ui, inner);
        let (connecting, loading, any_session, has_output, active_ready) = {
            let st = inner.borrow();
            let connecting = st.sessions.iter().any(|s| s.phase == Phase::Connecting);
            let loading = st.sessions.iter().any(|s| s.files_loading);
            let any_session = !st.sessions.is_empty();
            let ready_count = st
                .sessions
                .iter()
                .filter(|s| s.phase == Phase::Ready)
                .count();
            let has_output = ready_count > 0
                && st
                    .sessions
                    .iter()
                    .filter(|s| s.phase == Phase::Ready)
                    .all(|s| !s.output.is_empty());
            let leaves_ready = st
                .visible_leaf_bindings()
                .into_iter()
                .filter_map(|(_, idx)| idx)
                .all(|i| st.sessions[i].phase == Phase::Ready);
            let active_ready = leaves_ready;
            (connecting, loading, any_session, has_output, active_ready)
        };
        let idle = !connecting && !loading && (!any_session || (active_ready && has_output));
        if idle {
            let t = *settled_at.get_or_insert_with(Instant::now);
            if t.elapsed() >= Duration::from_millis(260) {
                process_backend_events(ui, inner);
                return true;
            }
        } else {
            settled_at = None;
        }
        if start.elapsed() >= Duration::from_millis(timeout_ms) {
            process_backend_events(ui, inner);
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Apply a persisted background preset by id (plus its recommended accent and
/// terminal theme when the light/dark surface family changes). Used by `--theme`.
fn apply_theme_preset_into(ui: &AppWindow, st: &mut Inner, bg_id: &str) -> bool {
    if !BACKGROUNDS.iter().any(|b| b.id == bg_id) {
        return false;
    }
    let new_bg = get_background(bg_id);
    let old_light = get_background(&st.settings_saved.background).light;
    st.settings_saved.background = bg_id.to_string();
    if new_bg.light != old_light {
        st.settings_saved.accent = new_bg.accent.to_string();
        st.settings_saved.term_theme = suggested_term_theme(bg_id, new_bg.light).to_string();
    }
    st.settings_draft = st.settings_saved.clone();
    apply_theme(ui, &st.settings_saved);
    let saved = st.settings_saved.clone();
    terminal::apply_settings(st, &saved);
    push_settings(ui, st);
    push_home(ui, st);
    push_workspace(ui, st);
    true
}

/// Apply a persisted background preset by id (plus its recommended accent and
/// terminal theme when the light/dark surface family changes). Used by `--theme`.
pub fn apply_theme_preset(ui: &AppWindow, inner: &Rc<RefCell<Inner>>, bg_id: &str) -> bool {
    let mut guard = inner.borrow_mut();
    let st = &mut *guard;
    apply_theme_preset_into(ui, st, bg_id)
}

fn import_legacy_preferences_into(
    ui: &AppWindow,
    st: &mut Inner,
    path: &std::path::Path,
) -> Result<Vec<String>, String> {
    let report = st.backend.import_legacy_preferences(path)?;
    let lines = backend::describe_migration_report(&report);
    for l in &lines {
        println!("{l}");
    }
    st.prefs = st.backend.load_prefs();
    apply_prefs_to_ui(ui, st);
    reload_home(ui, st);
    push_settings(ui, st);
    let summary = format!(
        "旧端偏好已导入：接受 {} 项 / 缺失 {} 项 / 丢弃 {} 项（详见控制台输出）",
        report.import.imported_keys.len(),
        report.import.missing_keys.len(),
        report.import.discarded.len()
    );
    notify(ui, &st.toast_gen.clone(), summary);
    Ok(lines)
}

/// Import a legacy WebView preferences export (`--import-preferences` or tests):
/// merges into `native-preferences.json` via `jsh-prefs::migrate_file_with_options`,
/// reloads native prefs and reports accepted / missing / discarded items.
pub fn import_legacy_preferences(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    path: &std::path::Path,
) -> Result<Vec<String>, String> {
    let mut guard = inner.borrow_mut();
    import_legacy_preferences_into(ui, &mut guard, path)
}

pub fn set_startup_notice(inner: &Rc<RefCell<Inner>>, text: String) {
    let mut st = inner.borrow_mut();
    st.startup_notice = Some(match st.startup_notice.take() {
        Some(existing) if !existing.is_empty() && !existing.contains(&text) => {
            format!("{text}；{existing}")
        }
        _ => text,
    });
}

/// Selftest helper: intercept the quit command so the test process keeps running.
/// 自测辅助：外部直接改服务后刷新首页模型。
pub fn refresh_home_for_test(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    let mut st = inner.borrow_mut();
    reload_home(ui, &mut st);
    push_home(ui, &st);
}

/// 自测辅助：关闭/恢复「新建保存后立即连接」（其余自动化用例单独测 CRUD）。
pub fn set_save_connect_for_test(inner: &Rc<RefCell<Inner>>, enabled: bool) {
    inner.borrow_mut().suppress_save_connect_for_test = !enabled;
}

pub fn set_quit_suppressed_for_test(inner: &Rc<RefCell<Inner>>, suppressed: bool) {
    let mut st = inner.borrow_mut();
    st.quit_suppressed_for_test = suppressed;
    if !suppressed {
        st.quit_requested_for_test = false;
    }
}

pub fn take_quit_request_for_test(inner: &Rc<RefCell<Inner>>) -> bool {
    let mut st = inner.borrow_mut();
    let requested = st.quit_requested_for_test;
    st.quit_requested_for_test = false;
    requested
}

/// Shared backend handle (used by selftest helpers / future terminal module).
pub fn backend_handle(inner: &Rc<RefCell<Inner>>) -> Arc<Backend> {
    inner.borrow().backend.clone()
}

// ── terminal integration helpers (selftest / diagnostics) ─────────────────

pub fn terminal_debug(
    inner: &Rc<RefCell<Inner>>,
    tab_id: i32,
) -> Option<terminal::TerminalDebugInfo> {
    let st = inner.borrow();
    terminal::debug_info(&st, tab_id)
}

/// 自检：在终端完整缓冲中查找包含指定文本的行。
pub fn terminal_buffer_lines_containing(
    inner: &Rc<RefCell<Inner>>,
    tab_id: i32,
    needle: &str,
) -> Vec<String> {
    inner
        .borrow()
        .sessions
        .iter()
        .find(|s| s.id == tab_id)
        .and_then(|s| s.terminal.clone())
        .map(|t| t.borrow_mut().buffer_lines_containing(needle))
        .unwrap_or_default()
}

pub fn terminal_attached_tabs(inner: &Rc<RefCell<Inner>>) -> Vec<(i32, bool)> {
    terminal::attached_tabs(&inner.borrow())
}

pub fn terminal_session_count(inner: &Rc<RefCell<Inner>>) -> usize {
    terminal::terminal_session_count(&inner.borrow())
}

pub fn terminal_type_text(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    text: &str,
    enter: bool,
) -> usize {
    let mut st = inner.borrow_mut();
    terminal::test_type_text(ui, &mut st, text, enter)
}

/// 自检：全选终端内容或清除选区（触发选区摘要刷新）。
pub fn terminal_select_all_for_test(inner: &Rc<RefCell<Inner>>, tab_id: i32, select: bool) -> bool {
    let mut st = inner.borrow_mut();
    let Some(term) = st
        .sessions
        .iter()
        .find(|s| s.id == tab_id)
        .and_then(|s| s.terminal.clone())
    else {
        return false;
    };
    {
        let mut t = term.borrow_mut();
        if select {
            t.select_all();
        } else {
            t.clear_selection();
        }
    }
    st.terminal_mgr.dirty = true;
    true
}

pub fn terminal_feed_for_test(inner: &Rc<RefCell<Inner>>, tab_id: i32, bytes: &[u8]) -> bool {
    let mut st = inner.borrow_mut();
    terminal::feed_for_test(&mut st, tab_id, bytes)
}

/// Snapshot of one leaf in the active tab's recursive pane tree.
#[derive(Clone, Debug)]
pub struct PaneLeafSnapshot {
    pub leaf_id: i32,
    pub session_id: Option<i32>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Snapshot of one split divider in the active tab's recursive pane tree.
#[derive(Clone, Debug)]
pub struct PaneDividerSnapshot {
    pub split_id: i32,
    /// 0 = horizontal split (left/right), 1 = vertical split (top/bottom).
    pub direction: i32,
    pub ratio: f32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Snapshot of the active tab's pane tree (selftest / diagnostics).
pub fn pane_tree_snapshot(inner: &Rc<RefCell<Inner>>) -> Option<PaneTreeSnapshot> {
    let st = inner.borrow();
    let idx = st.active_index()?;
    let panes = st.sessions[idx].panes.as_ref()?;
    let (leaves, dividers) = panes.root.layout();
    Some(PaneTreeSnapshot {
        leaves: leaves
            .into_iter()
            .map(|l| PaneLeafSnapshot {
                leaf_id: l.leaf_id,
                session_id: l.session_id,
                x: l.rect.x,
                y: l.rect.y,
                w: l.rect.w,
                h: l.rect.h,
            })
            .collect(),
        dividers: dividers
            .into_iter()
            .map(|d| PaneDividerSnapshot {
                split_id: d.split_id,
                direction: d.direction,
                ratio: d.ratio,
                x: d.x,
                y: d.y,
                w: d.w,
                h: d.h,
            })
            .collect(),
        active_leaf: panes.active_leaf,
        template: panes.root.to_template(),
    })
}

/// Snapshot of the active tab's recursive pane tree.
pub struct PaneTreeSnapshot {
    pub leaves: Vec<PaneLeafSnapshot>,
    pub dividers: Vec<PaneDividerSnapshot>,
    pub active_leaf: i32,
    pub template: PaneTemplate,
}

// ── graphics integration helpers (selftest / --gfx-test-frame preview) ─────

/// Add a real tab backed by a synthetic RDP/VNC graphics session (no remote
/// server). The session subscribes through the real AppService GfxHub, so
/// `Event::FrameUpdated` published on the service bus is encoded into JGF1,
/// queued in `GfxInbox`, composed by `FrameSurface` and presented as a Slint
/// `Image` exactly like a real remote session.
pub(crate) fn add_graphics_test_session(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
    service_sid: &str,
    protocol: Protocol,
    name: &str,
) -> i32 {
    let mut st = inner.borrow_mut();
    st.next_tab_id += 1;
    let tab_id = st.next_tab_id;
    let s = Session {
        id: tab_id,
        service_sid: Some(service_sid.to_string()),
        service_profile_id: String::new(),
        pending_token: None,
        reconnect_attempts: 0,
        reconnect_due: None,
        reconnect_token: 0,
        error_dismissed: false,
        has_output: false,
        waiting_input: false,
        zmodem: terminal::ZmodemDetector::default(),
        colorizer: crate::colorize::SmartColorizer::default(),
        pane_secondary: false,
        panes: None,
        pane_template_checked: false,
        detached_window: None,
        name: name.to_string(),
        protocol,
        host: "10.0.0.5".into(),
        port: protocol.default_port(),
        username: "admin".into(),
        auth: AuthMethod::Password,
        domain: None,
        os: OsKind::guess(protocol),
        phase: Phase::Ready,
        error: None,
        files_open: false,
        right_panel: 0,
        file_path: "/".into(),
        file_filter: String::new(),
        file_show_hidden: true,
        file_follow_cwd: true,
        last_synced_cwd: String::new(),
        file_sort_mode: 0,
        file_view_tree: true,
        tree_selected: -1,
        tree_children: HashMap::new(),
        tree_expanded: HashSet::new(),
        tree_loading: HashSet::new(),
        tree_errors: HashMap::new(),
        tree_depths: HashMap::new(),
        tree_pending: HashMap::new(),
        cwd: "~".into(),
        output: Vec::new(),
        terminal: None,
        files: Vec::new(),
        files_loading: false,
        file_error: None,
        dir_request_token: 0,
        sudo_enabled: false,
        sudo_state: 0,
        auth_report: String::new(),
        smb_wmi: false,
        metrics: None,
        metrics_error: None,
        ai: AiChatState::default(),
        forwards: Vec::new(),
        forwards_loaded: false,
        forward_kind: 2,
        forward_listen: "0.0.0.0:1080".into(),
        forward_target: String::new(),
    };
    st.sessions.push(s);
    st.active_sid = tab_id;
    st.page = 1;
    let idx = st.sessions.len() - 1;
    crate::graphics::on_session_ready(&mut st, idx);
    terminal::request_focus(&mut st);
    push_workspace(ui, &mut st);
    tab_id
}

/// Explicit preview hook used by `--gfx-test-frame` screenshot mode only.
pub fn inject_graphics_preview(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) -> i32 {
    add_graphics_test_session(ui, inner, "990001", Protocol::Rdp, "win-dc01（合成测试帧）")
}

/// Selftest helper: snapshot graphics state (surface size, image props, input state).
pub fn graphics_debug_info(
    ui: &AppWindow,
    inner: &Rc<RefCell<Inner>>,
) -> crate::graphics::GfxDebugInfo {
    let st = inner.borrow();
    crate::graphics::debug_info(ui, &st)
}

/// UI-thread snapshot of session state: (tab id, phase code, service sid, has_output).
pub fn session_status(inner: &Rc<RefCell<Inner>>) -> Vec<(i32, i32, Option<String>, bool)> {
    let st = inner.borrow();
    st.sessions
        .iter()
        .map(|s| {
            (
                s.id,
                s.phase.code(),
                s.service_sid.clone(),
                !s.output.is_empty(),
            )
        })
        .collect()
}

/// Latest AppSettings mirrored by the controller (includes non-UI fields).
pub fn current_app_settings(inner: &Rc<RefCell<Inner>>) -> AppSettings {
    inner.borrow().app_settings.clone()
}

/// Active metrics-watch session id (selftest assertions).
pub(crate) fn metrics_watch_for_test(inner: &Rc<RefCell<Inner>>) -> Option<String> {
    inner.borrow().metrics_watched.clone()
}

/// Show the queued startup notice (if any) once the UI is running.
pub fn show_startup_notice(ui: &AppWindow, inner: &Rc<RefCell<Inner>>) {
    let (text, tg) = {
        let mut st = inner.borrow_mut();
        (st.startup_notice.take(), st.toast_gen.clone())
    };
    if let Some(t) = text {
        notify(ui, &tg, t);
    }
}

/// Save the current window contents as a PNG (used by `--screenshot`).
pub fn save_snapshot(ui: &AppWindow, path: &str) -> Result<(), String> {
    let img = ui
        .window()
        .take_snapshot()
        .map_err(|e| format!("take_snapshot failed: {e}"))?;
    let file = std::fs::File::create(path).map_err(|e| format!("create {path}: {e}"))?;
    let mut encoder = png::Encoder::new(file, img.width(), img.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .map_err(|e| format!("png header: {e}"))?
        .write_image_data(img.as_bytes())
        .map_err(|e| format!("png data: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod second_wave_file_tests {
    use super::*;

    fn transfer(id: u64, name: &str, state: &str, done: u64, total: u64, updated_at: u64) -> TransferRecord {
        TransferRecord {
            id,
            session_id: 1,
            protocol: "ftp".into(),
            direction: "download".into(),
            name: name.into(),
            local: format!("C:/tmp/{name}"),
            remote: format!("/remote/{name}"),
            state: state.into(),
            done,
            total,
            offset: 0,
            resumable: true,
            error: None,
            speed: 0,
            eta: None,
            started_at: 0,
            updated_at,
        }
    }

    #[test]
    fn jsonc_parse_and_beautify_all_languages() {
        let jsonc = "{\n // comment\n \"a\": 1,\n /* block */\n \"b\": [1,2,],\n}";
        let v = parse_json_lenient(jsonc).expect("jsonc");
        assert_eq!(v["a"], 1);
        let pretty = beautify_code(jsonc, "json").expect("json beautify");
        assert!(pretty.contains("\"a\": 1"));
        assert!(!pretty.contains("comment"));

        let js = "function f(){const x={};if(x){return 1;}else{return 2;}}";
        let out = beautify_code(js, "js").unwrap();
        assert!(out.contains("function f() {"), "{out}");
        assert!(out.contains("const x= {};"), "{out}");
        assert_eq!(beautify_code(js, "ts").unwrap(), out);

        let css = "a{color:red;margin:0 1px;}";
        let out = beautify_code(css, "css").unwrap();
        assert!(out.contains("a {"), "{out}");
        assert!(out.contains("  color: red;"), "{out}");

        for lang in ["html", "xml", "svg"] {
            let src = "<root><child>text</child></root>";
            let out = beautify_code(src, lang).unwrap();
            assert!(out.contains("<root>\n  <child>\n    text\n  </child>\n</root>"), "{lang}: {out}");
        }

        let sql = "select a,b from t where a=1 and b=2 order by a";
        let out = beautify_code(sql, "sql").unwrap();
        assert!(out.contains("SELECT"), "{out}");
        assert!(out.contains("\nFROM"), "{out}");
        assert!(out.contains("\nWHERE"), "{out}");

        assert!(beautify_code("{not json", "json").is_err());
    }

    #[test]
    fn markdown_inline_spans_preserve_rich_segments() {
        let spans = parse_markdown_spans("a `code` **bold** *it* [link](https://x)");
        let kinds: Vec<i32> = spans.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, vec![0, 1, 0, 2, 0, 3, 0, 4]);
        assert_eq!(spans[1].text, "code");
        assert_eq!(spans[7].text, "link");
        let rows = build_markdown_rows("# Title `x`\n\n- item **b**\n---");
        assert_eq!(rows[0].kind, 1);
        assert!(rows[0].spans.iter().any(|s| s.kind == 1));
        assert_eq!(rows[1].kind, 9);
        assert!(rows.iter().any(|r| r.kind == 8));
    }

    #[test]
    fn csv_truncation_and_rfc4180_quotes() {
        let mut csv = String::from("a,b\n\"line1\nline2\",x\n");
        for i in 0..2005 {
            csv.push_str(&format!("r{i},v{i}\n"));
        }
        let rows = parse_csv_rows(&csv, ',');
        assert_eq!(rows[1][0], "line1\nline2");
        let (_, _, _, label) = build_csv_cells(&csv, ',');
        assert!(label.contains("2000"), "{label}");
        let wide: String = (0..101).map(|i| format!("c{i}")).collect::<Vec<_>>().join(",");
        let (_, _, _, label) = build_csv_cells(&wide, ',');
        assert!(label.contains("100"), "{label}");
        let (_, _, _, none) = build_csv_cells("a,b\n1,2\n", ',');
        assert!(none.is_empty());
    }

    #[test]
    fn transfer_badges_and_bar_summary() {
        let recs = vec![
            transfer(1, "a.bin", "running", 40, 100, 10),
            transfer(2, "b.bin", "paused", 10, 100, 9),
            transfer(3, "c.bin", "completed", 100, 100, 8),
            transfer(4, "d.bin", "failed", 0, 100, 7),
        ];
        let (label, pct, kind) = file_transfer_badge("a.bin", &recs).unwrap();
        assert_eq!(kind, 1);
        assert!(label.contains("传输中"));
        assert!((pct - 40.0).abs() < 0.1);
        let bar = build_transfer_bar(&recs);
        assert!(bar.contains("a.bin"), "{bar}");
        assert!(bar.contains("+1"), "{bar}");
    }

    #[test]
    fn sanitize_auth_report_redacts_secrets() {
        let s = sanitize_auth_report("publickey", "user=alice password=hunter2 token=abc key=xyz ok");
        assert!(s.contains("publickey"));
        assert!(!s.contains("hunter2"));
        assert!(!s.contains("abc"));
        assert!(s.contains("***"));
        let long = sanitize_auth_report("password", &"x".repeat(200));
        assert!(long.chars().count() < 110);
    }

    #[test]
    fn hit_test_file_rows_prefers_panel_and_row() {
        let rows = vec![
            FileRow {
                index: -1, name: "root".into(), is_dir: true, size: "".into(), depth: 0,
                selected: false, expanded: true, icon: "home".into(), icon_tone: 4,
                has_task: false, task_label: "".into(),
                task_percent: 0.0, task_kind: 0,
            },
            FileRow {
                index: 0, name: "dir".into(), is_dir: true, size: "".into(), depth: 1,
                selected: false, expanded: false, icon: "folder".into(), icon_tone: 1,
                has_task: false, task_label: "".into(),
                task_percent: 0.0, task_kind: 0,
            },
        ];
        // body starts at 36 (titlebar)+44 (tabbar), row list starts +156, first row @ +2
        let body_y = 80.0;
        let body_h = 400.0;
        let hit0 = hit_test_file_rows(&rows, 120.0, body_y + 156.0 + 3.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 0.0);
        assert_eq!(hit0, Some(0));
        let hit1 = hit_test_file_rows(&rows, 120.0, body_y + 156.0 + 2.0 + 30.0 + 5.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 0.0);
        assert_eq!(hit1, Some(1));
        let outside = hit_test_file_rows(&rows, 10.0, body_y + 160.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 0.0);
        assert_eq!(outside, None);
        // Scrolled list: the viewport top now maps to the next row instead of row 0.
        let scrolled = hit_test_file_rows(&rows, 120.0, body_y + 156.0 + 3.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 30.0);
        assert_eq!(scrolled, Some(1));
        // Scrolling past the end maps to no row.
        let past_end = hit_test_file_rows(&rows, 120.0, body_y + 156.0 + 3.0, 1000.0, 600.0, body_y, body_h, 300.0, 28.0, 90.0);
        assert_eq!(past_end, None);
    }
}

#[cfg(test)]
mod second_wave_editor_tests {
    use super::*;

    fn blank_editor() -> FileEditorState {
        FileEditorState {
            tab_id: None,
            proto: Protocol::Local,
            sid: None,
            path: "C:/tmp/file".into(),
            name: "file".into(),
            content: String::new(),
            saved_content: String::new(),
            binary: false,
            size: 0,
            loading: false,
            saving: false,
            load_token: 1,
            save_token: 0,
            error: None,
            kind: "text".into(),
            mime: String::new(),
            editable: true,
            preview_image: None,
            archive_format: String::new(),
            archive_entries: Vec::new(),
            archive_dir: String::new(),
            nested_path: Vec::new(),
            view_mode: 0,
            render_content: String::new(),
            highlight_content: String::new(),
            preview_markdown: false,
            find_open: false,
            find_text: String::new(),
            find_result: String::new(),
            find_matches: Vec::new(),
            find_index: 0,
            json_tree: false,
            json_expanded: HashSet::new(),
            json_query: String::new(),
            image_zoom: 1.0,
            image_rotation: 0,
            image_bg: 0,
            image_one_to_one: false,
            image_natural: (0, 0),
            image_pan: (0.0, 0.0),
            archive_query: String::new(),
            csv_preview: false,
            hex_truncated: false,
            lang: "text".into(),
            svg_preview: false,
            archive_truncated: false,
            text_truncated: false,
        }
    }

    fn inspect_dto(kind: &str, content: &str, editable: bool) -> jsh_app_service::FileInspectDto {
        jsh_app_service::FileInspectDto {
            kind: kind.into(),
            size: content.len() as u64,
            mime: "text/plain".into(),
            editable,
            content: content.into(),
            data_url: None,
            archive_format: None,
            entries: Vec::new(),
            truncated: false,
        }
    }

    #[test]
    fn svg_stays_editable_with_preview_flag() {
        let mut ed = blank_editor();
        ed.name = "logo.svg".into();
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#69c"/></svg>"##;
        apply_inspect_result(&mut ed, inspect_dto("text", svg, true));
        assert_eq!(ed.kind, "text");
        assert!(ed.editable);
        assert_eq!(ed.content, svg);
        assert_eq!(ed.lang, "svg");
        assert!(can_beautify_lang(&ed.lang));
        assert!(ed.svg_preview, "SVG 应可渲染预览");
        assert_eq!(ed.view_mode, 1);
    }

    #[test]
    fn jsonc_preview_available_and_nested_extension_used() {
        let mut ed = blank_editor();
        ed.name = "config.json".into();
        let jsonc = "{\n // note\n \"a\": 1,\n \"b\": [2,3],\n}";
        apply_inspect_result(&mut ed, inspect_dto("text", jsonc, true));
        assert_eq!(ed.lang, "json");
        let v = parse_json_lenient(&ed.content).expect("JSONC 应可解析");
        let mut expanded = HashSet::new();
        json_collect_default_expanded(&v, "$", 0, &mut expanded);
        let rows = build_json_rows(&ed.content, &expanded, "");
        assert!(rows.len() >= 4, "JSONC 树应可展开: {}", rows.len());

        // 外层是 zip；嵌套条目按 readme.md 扩展名识别为 Markdown。
        let mut ed2 = blank_editor();
        ed2.name = "bundle.zip".into();
        ed2.nested_path = vec!["docs".into(), "README.md".into()];
        apply_inspect_result(&mut ed2, inspect_dto("text", "# Hello `x` **b**", false));
        assert_eq!(ed2.kind, "text");
        assert!(!ed2.editable);
        assert_eq!(ed2.lang, "md");
        assert!(ed2.preview_markdown);
        assert_eq!(ed2.view_mode, 1);
        assert!(!ed2.svg_preview);
    }
}

#[cfg(test)]
mod second_wave_drop_and_guard_tests {
    use super::*;

    fn frow(index: i32, name: &str, is_dir: bool) -> FileRow {
        FileRow {
            index,
            name: name.into(),
            is_dir,
            size: "".into(),
            depth: 1,
            selected: false,
            expanded: false,
            icon: if is_dir { "folder" } else { "file" }.into(),
            icon_tone: if is_dir { 1 } else { 0 },
            has_task: false,
            task_label: "".into(),
            task_percent: 0.0,
            task_kind: 0,
        }
    }

    #[test]
    fn drop_target_uses_dir_row_and_file_parent() {
        let mut s = new_local_pending(1, 1, None);
        s.file_path = "/root".into();
        s.files = vec![
            FileItem { name: "folderb".into(), path: "/root/folderb".into(), is_dir: true, size: 0 },
            FileItem { name: "note.txt".into(), path: "/root/folderb/note.txt".into(), is_dir: false, size: 5 },
        ];
        let root = frow(-1, "root", true);
        let (dir, hover) = os_drop_target_for_row(&s, Some(&root));
        assert_eq!(dir, "/root");
        assert!(hover.is_none());
        let dir_row = frow(0, "folderb", true);
        let (dir, hover) = os_drop_target_for_row(&s, Some(&dir_row));
        assert_eq!(dir, "/root/folderb");
        assert_eq!(hover.as_deref(), Some("/root/folderb"));
        let file_row = frow(1, "note.txt", false);
        let (dir, hover) = os_drop_target_for_row(&s, Some(&file_row));
        assert_eq!(dir, "/root/folderb");
        assert!(hover.is_none());
        let (dir, hover) = os_drop_target_for_row(&s, None);
        assert_eq!(dir, "/root");
        assert!(hover.is_none());
    }

    #[test]
    fn pure_file_view_only_for_ftp_and_non_wmi_smb() {
        let mut s = new_local_pending(1, 1, None);
        s.protocol = Protocol::Local;
        assert!(!s.file_only());
        s.protocol = Protocol::Ssh;
        assert!(!s.file_only());
        s.protocol = Protocol::Ftp;
        assert!(s.file_only());
        s.protocol = Protocol::Smb;
        s.smb_wmi = false;
        assert!(s.file_only());
        s.smb_wmi = true;
        assert!(!s.file_only());
    }

    #[test]
    fn dirty_editor_detection_does_not_mutate_disk() {
        let mut ed = FileEditorState {
            tab_id: Some(7),
            proto: Protocol::Local,
            sid: None,
            path: "C:/nonexistent/never-written.txt".into(),
            name: "never-written.txt".into(),
            content: "changed".into(),
            saved_content: "original".into(),
            binary: false,
            size: 8,
            loading: false,
            saving: false,
            load_token: 1,
            save_token: 0,
            error: None,
            kind: "text".into(),
            mime: "text/plain".into(),
            editable: true,
            preview_image: None,
            archive_format: String::new(),
            archive_entries: Vec::new(),
            archive_dir: String::new(),
            nested_path: Vec::new(),
            view_mode: 0,
            render_content: String::new(),
            highlight_content: String::new(),
            preview_markdown: false,
            find_open: false,
            find_text: String::new(),
            find_result: String::new(),
            find_matches: Vec::new(),
            find_index: 0,
            json_tree: false,
            json_expanded: HashSet::new(),
            json_query: String::new(),
            image_zoom: 1.0,
            image_rotation: 0,
            image_bg: 0,
            image_one_to_one: false,
            image_natural: (0, 0),
            image_pan: (0.0, 0.0),
            archive_query: String::new(),
            csv_preview: false,
            hex_truncated: false,
            lang: "text".into(),
            svg_preview: false,
            archive_truncated: false,
            text_truncated: false,
        };
        assert!(file_editor_dirty(&ed));
        ed.content = ed.saved_content.clone();
        assert!(!file_editor_dirty(&ed));
        ed.content = "again".into();
        ed.loading = true;
        assert!(!file_editor_dirty(&ed));
    }

    #[test]
    fn archive_visible_entries_synthesizes_nested_jar_dirs() {
        let mut ed = FileEditorState {
            tab_id: None,
            proto: Protocol::Ssh,
            sid: None,
            path: "/root/app.jar".into(),
            name: "app.jar".into(),
            content: String::new(),
            saved_content: String::new(),
            binary: true,
            size: 1024,
            loading: false,
            saving: false,
            load_token: 1,
            save_token: 0,
            error: None,
            kind: "archive".into(),
            mime: "application/x-archive".into(),
            editable: false,
            preview_image: None,
            archive_format: "ZIP".into(),
            archive_entries: vec![
                ArchiveEntryDto {
                    path: "io/netty/bootstrap/Bootstrap.class".into(),
                    name: "Bootstrap.class".into(),
                    is_dir: false,
                    size: 4096,
                    compressed_size: 1800,
                    is_archive: false,
                },
                ArchiveEntryDto {
                    path: "META-INF/".into(),
                    name: "META-INF".into(),
                    is_dir: true,
                    size: 0,
                    compressed_size: 0,
                    is_archive: false,
                },
                ArchiveEntryDto {
                    path: "META-INF/MANIFEST.MF".into(),
                    name: "MANIFEST.MF".into(),
                    is_dir: false,
                    size: 120,
                    compressed_size: 90,
                    is_archive: false,
                },
            ],
            archive_dir: String::new(),
            nested_path: Vec::new(),
            view_mode: 0,
            render_content: String::new(),
            highlight_content: String::new(),
            preview_markdown: false,
            find_open: false,
            find_text: String::new(),
            find_result: String::new(),
            find_matches: Vec::new(),
            find_index: 0,
            json_tree: false,
            json_expanded: HashSet::new(),
            json_query: String::new(),
            image_zoom: 1.0,
            image_rotation: 0,
            image_bg: 0,
            image_one_to_one: false,
            image_natural: (0, 0),
            image_pan: (0.0, 0.0),
            archive_query: String::new(),
            csv_preview: false,
            hex_truncated: false,
            lang: "text".into(),
            svg_preview: false,
            archive_truncated: false,
            text_truncated: false,
        };
        let root_rows = archive_visible_entries(&ed);
        let root_names: Vec<&str> = root_rows.iter().map(|(e, _)| e.name.as_str()).collect();
        assert_eq!(root_names, vec!["META-INF", "io"]);
        assert!(root_rows.iter().all(|(e, _)| e.is_dir));

        ed.archive_dir = "io".into();
        let io_rows = archive_visible_entries(&ed);
        assert_eq!(io_rows.len(), 1);
        assert_eq!(io_rows[0].0.name, "netty");
        assert!(io_rows[0].0.is_dir);

        ed.archive_query = "bootstrap".into();
        let q_rows = archive_visible_entries(&ed);
        assert_eq!(q_rows.len(), 1);
        assert_eq!(q_rows[0].1, "io/netty/bootstrap/Bootstrap.class");
    }

    #[test]
    fn classify_file_icon_matches_system_dirs_and_extensions() {
        assert_eq!(classify_file_icon("root", true, false), ("home", 4));
        assert_eq!(classify_file_icon("etc", true, false), ("folder-cog", 0));
        assert_eq!(classify_file_icon(".ssh", true, false), ("folder-key", 1));
        assert_eq!(classify_file_icon("boot", true, false), ("server", 4));
        assert_eq!(classify_file_icon(".bashrc", false, false), ("terminal", 3));
        assert_eq!(
            classify_file_icon("app.jar", false, false),
            ("file-archive", 1)
        );
        assert_eq!(
            classify_file_icon(".pydistutils.cfg", false, false),
            ("braces", 1)
        );
    }
}
