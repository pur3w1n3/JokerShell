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
    clamp_window_opacity, get_accent, get_background, resolve_term_theme, suggested_term_theme,
    Settings, TermTheme,
    AUTO_TERM_THEME_ID, BACKGROUNDS, QUICK_COMBOS, TERM_THEMES,
};
use crate::terminal::{self, TerminalManager};
use crate::window_state::{geometry_for_save, resolve_geometry, MonitorRect, WindowGeometry, WindowState};
use crate::{
    AboutFormView, AccentItem, ActivityItem, AgentIdentityRow, AiFormView, AiImageRow, AiItemRow,
    AppWindow, ArchiveEntryRow, BgItem, ComboItem, CommandItem, CsvCellRow, ExtraKeyRow, FileRow,
    ForwardRow, GraphicsFormView, GroupItem, HexRow, JsonTreeRow, JumpCandidateRow, JumpHostRow,
    ContainerRow, HiddenShellRow,
    ListRow, MarkdownPreviewRow, MarkdownSpan, McpFormView, McpRow, McpScopeProfile, McpScopeTag,
    MenuItem, MetricsView, PaneChoice, PaneDivider, PaneProfileChoice, PathCrumb, PickerRow,
    SecurityFormView, SettingsDraft, ShortcutRow, SyntaxLineRow, TabItem, TermLine, TermThemeItem,
    Theme, ToastItem,
    TransferRow, UpdateView,
};

// 平台感知的界面默认字体（中文由系统字体回退）。
#[cfg(target_os = "macos")]
pub(crate) const UI_FONT_FAMILY: &str = "PingFang SC";
#[cfg(target_os = "linux")]
pub(crate) const UI_FONT_FAMILY: &str = "Noto Sans CJK SC";
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) const UI_FONT_FAMILY: &str = "Segoe UI";

// 平台感知的终端默认等宽字体（中文走系统回退）。
#[cfg(target_os = "macos")]
pub(crate) const DEFAULT_TERM_FONT: &str = "Menlo";
#[cfg(target_os = "linux")]
pub(crate) const DEFAULT_TERM_FONT: &str = "DejaVu Sans Mono";
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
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
    /// Cached auto-discovery result for containers / hidden shells on this SSH session.
    pub(crate) host_targets: Option<jsh_app_service::HostTargets>,
    pub(crate) host_targets_loading: bool,
    pub(crate) host_targets_error: Option<String>,
    /// Correlation token of the latest in-flight discovery request.
    pub(crate) host_targets_token: u64,
    /// Last discovery launch time (throttles automatic refresh).
    pub(crate) host_targets_last: Option<Instant>,
    /// Search filter for the container management panel.
    pub(crate) container_query: String,
    /// Custom tab title for sessions launched with a container/shell enter command.
    custom_title: Option<String>,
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
        host_targets: None,
        host_targets_loading: false,
        host_targets_error: None,
        host_targets_token: 0,
        host_targets_last: None,
        container_query: String::new(),
        custom_title: None,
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
        host_targets: None,
        host_targets_loading: false,
        host_targets_error: None,
        host_targets_token: 0,
        host_targets_last: None,
        container_query: String::new(),
        custom_title: None,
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
    /// 确认后执行「去除本次登录」（直接擦除目标机本次会话登录记录）。
    ServerRemoveLogin,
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
    pub(crate) server_mod_open: bool,
    server_mod_sid: Option<String>,
    server_mod_token: u64,
    server_mod_busy: bool,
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
    pub(crate) update_modal_open: bool,
    update_banner_dismissed: bool,
    update_download_token: u64,
    /// 已下载并通过校验的更新安装包路径；启动安装程序成功前保留，失败后可直接重试。
    pending_update_install: Option<String>,
    /// 用户在脏编辑器确认框中已确认放弃修改并退出安装更新（重试时不再二次确认）。
    update_quit_approved: bool,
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
    pending_ui_action: VecDeque<Box<dyn FnOnce(&AppWindow)>>,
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
    pub(crate) file_path_input_focused: bool,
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
    // Connection picker opened by the "+" button.
    pub(crate) picker_open: bool,
    picker_query: String,
    pub(crate) picker_selected: usize,
    picker_filtered: Vec<i32>,
    picker_scroll: f32,
    picker_focus_seq: i32,
    quit_suppressed_for_test: bool,
    quit_requested_for_test: bool,
    // startup notice (e.g. preference import result)
    startup_notice: Option<String>,
    /// Non-zero when this controller belongs to a detached top-level window.
    pub(crate) detached_window_id: Option<i32>,
    /// True for a dedicated floating window opened from container management.
    /// Hides host-only surfaces (SFTP/files, monitor/forward) and closes without merging.
    pub(crate) container_window: bool,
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


// ── 按业务域拆分的子模块片段（与原单体 app.rs 保持零行为差异） ──────────────
include!("detached_and_palette.rs");
include!("projection.rs");
include!("files_and_editor.rs");
include!("panels_and_settings.rs");
include!("shortcuts_and_menus.rs");
include!("events.rs");
include!("sessions_and_dialogs.rs");
include!("wiring.rs");
include!("tests.rs");
