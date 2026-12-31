//! 完整 RDP 客户端（IronRDP 全栈，阻塞式，供 `tokio::task::spawn_blocking` 运行）：
//!
//! X.224 协商 → TLS（native-tls，默认校验系统根证书与主机名、最低 TLS 1.2；
//! 自签/旧 TLS/Standard Security/远端文件剪贴板等通过 per-connection
//! [`RdpConnectOptions`]（`run_client_with_options`）或兼容环境变量显式配置）
//! → CredSSP/NLA（域账号 / 本地账号；密码 或 `$NTLM$:<hash>` pass-the-hash，由 sspi 支持）
//! → 连接序列（许可交换/通道连接/激活）→ ActiveStage 会话循环
//! （仅在显式 opt-in 且服务端仅支持老协议时才跳过 TLS/NLA，启用 Standard RDP
//! Security 的 RC4/MAC 加密，由 `ironrdp-rdpsec` 与 vendor 后的 connector/session 共同承载）
//! （fast/slow-path 解码 → RGBA 帧缓冲）→ fast-path 鼠标/键盘输入。
//!
//! 认证由服务器 advertised security protocol 协商决定：NLA(HYBRID) 走 CredSSP；
//! TLS-only 服务器进入图形登录界面（enable_tls=true 时允许）。

use std::collections::VecDeque;
use std::net::{SocketAddr, TcpStream as StdTcpStream, ToSocketAddrs};

/// RDP 的 TCP 建连超时：目标离线时尽快给出明确错误，而不是等系统默认超时。
const TCP_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 会话循环的 socket 读超时（默认 10ms）。
///
/// 空闲桌面没有新帧时，主循环靠读超时周期性回到顶部消费键鼠输入：
/// 100ms 的旧值会让一次按键最多等 100ms（体感“不跟手”）。10ms 把最坏等待
/// 压到一帧刷新以内；空闲时每秒约 100 次空转唤醒，CPU 开销可忽略。
/// `JSH_RDP_READ_TIMEOUT_MS` 可覆盖（1..=100），便于现场对比测量。
fn session_read_timeout() -> Duration {
    let ms = std::env::var("JSH_RDP_READ_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|v| v.clamp(1, 100))
        .unwrap_or(10);
    Duration::from_millis(ms)
}

/// TLS 最低协议版本映射：由 [`RdpConnectOptions::min_tls_version`] 独立控制，
/// 与证书校验策略解耦（老服务器可用 TLS 1.0/1.1 + 严格证书校验）。
fn resolve_tls_min_protocol(version: RdpTlsMinVersion) -> native_tls::Protocol {
    match version {
        RdpTlsMinVersion::Tls10 => native_tls::Protocol::Tlsv10,
        RdpTlsMinVersion::Tls11 => native_tls::Protocol::Tlsv11,
        RdpTlsMinVersion::Tls12 => native_tls::Protocol::Tlsv12,
        RdpTlsMinVersion::Tls13 => native_tls::Protocol::Tlsv13,
    }
}

/// TLS 握手失败的可操作错误：明确提示证书策略与最低 TLS 版本的 profile 选项/environment 变量。
fn tls_handshake_error_message(
    host: &str,
    options: &RdpConnectOptions,
    detail: impl std::fmt::Display,
) -> String {
    let policy_hint = match options.tls_cert_policy {
        RdpTlsCertPolicy::SystemRoots => format!(
            "若目标使用自签名/不受信任证书（或 IP 主机名不匹配），请在连接配置启用「接受自签名/不受信任证书」（选项 {PROFILE_OPTION_TLS_CERT_POLICY}=acceptInvalid，或环境变量 {ENV_ALLOW_INSECURE_TLS}=1）"
        ),
        RdpTlsCertPolicy::AcceptInvalid => format!(
            "当前已启用接受自签名/不受信任证书策略（{PROFILE_OPTION_TLS_CERT_POLICY}=acceptInvalid）"
        ),
    };
    let min_hint = match options.min_tls_version {
        RdpTlsMinVersion::Tls12 | RdpTlsMinVersion::Tls13 => format!(
            "若服务器仅支持 TLS 1.0/1.1（旧版 Windows），请在连接配置降低最低 TLS 版本（选项 {PROFILE_OPTION_TLS_MIN}=1.0，或环境变量 {ENV_TLS_MIN}=1.0）"
        ),
        _ => format!(
            "当前已允许 TLS 1.0/1.1（{PROFILE_OPTION_TLS_MIN}={}）",
            options.min_tls_version.as_str()
        ),
    };
    format!(
        "TLS 握手失败（{host}）: {detail}；{policy_hint}；{min_hint}（当前证书策略={}，最低 TLS={}）",
        options.tls_cert_policy.as_str(),
        options.min_tls_version.as_str()
    )
}

/// 服务器疑似仅支持 Standard RDP Security 且未启用回退时的可操作错误提示。
fn standard_security_error_message(err: &DomainError) -> String {
    format!(
        "{err}；服务器疑似仅支持旧式 Standard RDP Security（PROTOCOL_RDP）。默认禁止降级以防中间人；请在连接配置启用「允许 Standard Security 回退」（选项 {PROFILE_OPTION_ALLOW_STANDARD_SECURITY}=true，或环境变量 {ENV_ALLOW_STANDARD_SECURITY}=1）后重试"
    )
}

/// 预检取消：连接/握手阶段也可被可靠关闭（不依赖可能已满的输入队列）。
fn cancel_requested(token: Option<&RdpCancelToken>) -> bool {
    token.is_some_and(RdpCancelToken::is_cancelled)
}

/// 延迟诊断开关：`JSH_RDP_LATENCY=1` 时记录输入排队与帧端到端耗时。
/// 关闭时只有一次静态判断，无额外开销。
fn latency_diag() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("JSH_RDP_LATENCY").is_some())
}

/// Unix 毫秒时间戳：与前端 `Date.now()` 是同一系统时钟，可直接算端到端耗时。
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 是否允许宣告 AVC（默认允许；`JSH_RDP_AVC=0` 强制回到 `AVC_DISABLED`）。
fn avc_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("JSH_RDP_AVC")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

/// 是否启用 EGFX 图形管道（默认启用；`JSH_RDP_EGFX=0` 逃生开关回退 legacy 位图）。
fn egfx_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("JSH_RDP_EGFX")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_blocking as brd;
use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, ClipboardPdu, LockDataId};
use ironrdp_cliprdr::CliprdrClient;
use ironrdp_connector::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationState,
};
use ironrdp_connector::{
    ClientConnector, ClientConnectorState, Config as ConnectorConfig, ConnectionOutcome,
    Credentials, DesktopSize, Sequence as _, ServerName,
};
use ironrdp_core::WriteBuf;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::gcc;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::{MousePdu, PointerFlags};
use ironrdp_rdpdr::Rdpdr;
use ironrdp_rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
// slow-path 输入：`ScanCodePdu` 用的是 scan_code 模块的 u16 KeyboardFlags，
// 与 fast-path 的 u8 KeyboardFlags 同名不同型，必须显式取别名区分。
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::input::scan_code::KeyboardFlags as SlowPathKeyboardFlags;
use ironrdp_pdu::input::{InputEvent as PduInputEvent, InputEventPdu, ScanCodePdu};
use ironrdp_pdu::rdp::capability_sets::{InputFlags, MajorPlatformType};
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_pdu::rdp::headers::ShareDataPdu;
use ironrdp_pdu::{Action, RDP_HINT};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_svc::{ChannelFlags, SvcMessage, SvcProcessorMessages};
use jsh_core::{DomainError, InputEvent, Result};

use crate::clipboard::{ClipboardSignal, JshClipboardBackend};
use crate::gfx::{AvcGfxHandler, AvcRuntimeState, DecodePolicy, GfxH264Decoder};
use crate::options::{
    RdpCancelToken, RdpConnectOptions, RdpTlsCertPolicy, RdpTlsMinVersion,
    ENV_ALLOW_INSECURE_TLS, ENV_ALLOW_STANDARD_SECURITY, ENV_TLS_MIN,
    PROFILE_OPTION_ALLOW_STANDARD_SECURITY, PROFILE_OPTION_REACTIVATION_TIMEOUT_SECS,
    PROFILE_OPTION_TLS_CERT_POLICY, PROFILE_OPTION_TLS_MIN,
};
use rand::seq::IndexedRandom;
use rand::Rng;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// TLS / 明文两条路径的底层流统一类型。
///
/// 用枚举而不是 `Box<dyn Read + Write>`：会话循环需要拿回底层 `TcpStream` 句柄来设置
/// 读超时。Windows 上 SO_RCVTIMEO 只对设置它的那个 socket 句柄生效，`try_clone` 出来的
/// 克隆句柄设置超时不会传播给正在读帧的原始句柄（实测）。
enum RdpStream {
    Plain(StdTcpStream),
    // Box：TlsStream 内含 SChannel 上下文，枚举整体尺寸不必等于最大变体（一次分配可忽略）。
    Tls(Box<native_tls::TlsStream<StdTcpStream>>),
}

impl RdpStream {
    /// 在真正用于读帧的句柄上设置读超时。
    fn set_read_timeout(&self, timeout: Duration) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.set_read_timeout(Some(timeout)),
            Self::Tls(t) => t.get_ref().set_read_timeout(Some(timeout)),
        }
    }
}

impl std::io::Read for RdpStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(t) => t.read(buf),
        }
    }
}

impl std::io::Write for RdpStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(t) => t.flush(),
        }
    }
}

/// RDP 连接标识每次随机生成：client_name 伪装成普通 Windows 主机名，
/// client_build 从常见 mstsc 构建号中随机取值，避免固定指纹/产品名暴露。
fn random_client_identity() -> (String, u32) {
    let mut rng = rand::rng();
    const BUILDS: [u32; 5] = [
        0x0000_1F08,
        0x0000_2600,
        0x0000_3A00,
        0x0000_4A00,
        0x0000_6A00,
    ];
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let suffix: String = (0..8)
        .map(|_| CHARS[rng.random_range(0..CHARS.len())] as char)
        .collect();
    (
        format!("DESKTOP-{suffix}"),
        *BUILDS.choose(&mut rng).unwrap_or(&0x0000_1F08),
    )
}

// ─── 对外类型 ───────────────────────────────────────────────────────────

/// RDP 认证凭证（密码 或 NT hash）。
#[derive(Debug, Clone)]
pub enum RdpSecret {
    /// 明文密码（仅内存 / keyring 传递，不落盘）。
    Password(String),
    /// NTLM NT hash（32 位十六进制）→ pass-the-hash（sspi `$NTLM$:` 前缀协议）。
    NtHash(String),
}

/// 客户端 → 会话循环的输入。
#[derive(Debug)]
pub enum RdpInput {
    Input(InputEvent),
    /// 带排队时间戳的输入（仅 `JSH_RDP_LATENCY` 诊断时由 app 层使用）：
    /// 会话循环消费时记录「Tauri 命令 → 会话处理」的等待耗时。
    InputAt {
        event: InputEvent,
        at: Instant,
    },
    /// 本地剪贴板文本（Ctrl+V 兜底）：存入后端并宣告 CF_UNICODETEXT，
    /// 待远端请求时以 UTF-16LE 延迟渲染。
    Clipboard(String),
    ClipboardFiles(Vec<String>),
    /// 请求重发当前完整画面（拆分窗口/重挂载后立即恢复显示）。
    RequestFullFrame,
    /// 动态调整桌面分辨率（DisplayControl DVC；服务器不支持时忽略）。
    Resize {
        width: u16,
        height: u16,
    },
    Close,
    /// 内部使用：输入桥线程收到后退出，不会进入会话队列。
    Shutdown,
}

/// 会话循环 → 上层的事件。
#[derive(Debug)]
pub enum RdpEvent {
    /// 帧更新：rect 区域内像素（rgba 紧凑存储，`stride == width * 4`）。
    Frame {
        /// (left, top, width, height)
        rect: (u16, u16, u16, u16),
        /// 行距（字节数）。P0 起按行紧排，恒等于 rect 宽 × 4。
        stride: u16,
        /// 完整帧缓冲尺寸：前端据此设定画布，不靠 rect 推断（EGFX 局部更新/分辨率变化时可靠）。
        fb_width: u16,
        fb_height: u16,
        rgba: Vec<u8>,
        /// 帧产生时的 Unix 毫秒时间戳（0 = 未启用诊断），前端据此算端到端延迟。
        at_ms: u64,
    },
    PointerPosition {
        x: u16,
        y: u16,
    },
    /// 远端复制到本地剪贴板的文本（UTF-16LE 已解码为 String）。
    ClipboardText(String),
    FilesReceived {
        dir: String,
    },
    /// 驱动器重定向 / 剪贴板等子系统的可读状态提示（UI 以 toast 展示，不静默）。
    Info(String),
    Terminated(String),
}

// ─── 入口 ───────────────────────────────────────────────────────────────

/// 客户端启动参数（避免超长参数列表）。
pub struct RdpClientParams {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub secret: RdpSecret,
    pub domain: Option<String>,
    pub width: u16,
    pub height: u16,
    /// 色彩深度位数（8/16/24/32）。
    pub color_depth_bits: u8,
    /// 图形解码偏好（auto / gpu / cpu）；无解码组件时自动保持 AVC 关闭。
    pub decode_policy: DecodePolicy,
    /// 可选的 RDPDR 驱动器重定向（已通过安全边界校验）。
    /// `None` = 不建立 rdpdr 通道（共享目录未启用或校验失败）。
    pub share: Option<crate::rdpdr::ResolvedShare>,
    pub input_rx: mpsc::Receiver<RdpInput>,
    pub event_tx: mpsc::Sender<RdpEvent>,
}

/// 启动完整 RDP 客户端会话（阻塞线程运行，事件经 mpsc 报告）。
///
/// 使用 [`RdpConnectOptions::default()`]（读取既有环境变量，保持向后兼容）。
/// 运行时/命令层需要按连接配置控制证书策略、Standard Security 回退、远端文件
/// 剪贴板或可靠取消时，请改用 [`run_client_with_options`]。
pub async fn run_client(params: RdpClientParams) -> Result<()> {
    run_client_with_options(params, RdpConnectOptions::default()).await
}

/// 启动完整 RDP 客户端会话，并显式传入每连接选项。
pub async fn run_client_with_options(
    params: RdpClientParams,
    options: RdpConnectOptions,
) -> Result<()> {
    tokio::task::spawn_blocking(move || run_blocking(params, options))
        .await
        .map_err(|e| DomainError::network("rdp", format!("RDP 任务中止: {e}"), false))?
}

fn conn_err(context: &str, e: ironrdp_connector::ConnectorError) -> DomainError {
    DomainError::protocol("rdp", format!("{context}: {e}"))
}

/// 错误文本是否明确指向服务器只支持 PROTOCOL_RDP（Standard RDP Security）。
///
/// 不匹配通用「连接发起阶段失败」等协商/网络错误：那类错误绝不允许触发
/// 自动关闭 TLS/NLA 的降级重试。
fn looks_like_standard_security_only(err: &DomainError) -> bool {
    let text = err.to_string();
    text.contains("Standard RDP Security")
        || text.contains("standard RDP security")
        || text.contains("SSL_NOT_ALLOWED_BY_SERVER")
        || text.contains("client advertised")
}

/// 是否应在本次错误后重试 Standard RDP Security：
/// 必须同时满足用户显式 opt-in 且错误明确指向服务器仅支持 Standard security。
fn should_retry_standard_security(opt_in: bool, err: &DomainError) -> bool {
    opt_in && looks_like_standard_security_only(err)
}

/// tokio mpsc 输入 → 会话循环共享队列的桥。
///
/// 桥线程从独立的 `std::sync::mpsc` 收消息，因此会话的任意退出路径
/// （Close / 远端 Terminate / 错误返回 / panic）都能由 `Drop` 立即投递
/// `Shutdown` 哨兵，随后 abort 转发任务并有界 join 线程，
/// 不会像旧实现那样每次连接遗留一个永久阻塞的线程。
struct InputBridge {
    queue: Arc<Mutex<VecDeque<RdpInput>>>,
    /// 收到过 Close（独立于队列位置；重激活/握手阶段用于轮询取消）。
    close_requested: Arc<AtomicBool>,
    shutdown_tx: std::sync::mpsc::Sender<RdpInput>,
    forwarder: tokio::task::JoinHandle<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl InputBridge {
    fn start(input_rx: mpsc::Receiver<RdpInput>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let close_requested = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel::<RdpInput>();

        let worker_queue = Arc::clone(&queue);
        let worker_close = Arc::clone(&close_requested);
        let worker = std::thread::spawn(move || {
            while let Ok(ev) = shutdown_rx.recv() {
                if matches!(ev, RdpInput::Shutdown) {
                    break;
                }
                if matches!(ev, RdpInput::Close) {
                    worker_close.store(true, Ordering::SeqCst);
                }
                let Ok(mut q) = worker_queue.lock() else {
                    break;
                };
                // 鼠标移动可合并：队列里已有未消费的移动事件时只更新坐标，
                // 高频移动就不会把键盘/按钮/剪贴板事件挤出队列（最新位置才有意义）。
                if let RdpInput::Input(InputEvent::MouseMove { x, y }) = &ev {
                    let existing = q.iter_mut().find_map(|e| match e {
                        RdpInput::Input(InputEvent::MouseMove { x: px, y: py })
                        | RdpInput::InputAt {
                            event: InputEvent::MouseMove { x: px, y: py },
                            ..
                        } => Some((px, py)),
                        _ => None,
                    });
                    if let Some((px, py)) = existing {
                        *px = *x;
                        *py = *y;
                        continue;
                    }
                }
                // 诊断：在入队处打时间戳，会话循环消费时即可算出
                // 「命令/桥接收到 → 会话处理」的等待（含读超时造成的空等）。
                let ev = if latency_diag() {
                    match ev {
                        RdpInput::Input(event) => RdpInput::InputAt {
                            event,
                            at: Instant::now(),
                        },
                        other => other,
                    }
                } else {
                    ev
                };
                q.push_back(ev);
            }
        });

        // 外部 tokio channel 由轻量任务转发到桥线程的 std channel；
        // 会话结束时 abort 该任务即可释放它持有的 shutdown_tx 副本。
        let forward_tx = shutdown_tx.clone();
        let forwarder = tokio::spawn(async move {
            let mut rx = input_rx;
            while let Some(ev) = rx.recv().await {
                if forward_tx.send(ev).is_err() {
                    break;
                }
            }
        });

        Self {
            queue,
            close_requested,
            shutdown_tx,
            forwarder,
            worker: Some(worker),
        }
    }

    fn pop(&self) -> Option<RdpInput> {
        self.queue.lock().ok().and_then(|mut q| q.pop_front())
    }

    /// 是否已通过输入桥收到 Close（供重激活等阻塞等待阶段轮询）。
    fn close_requested(&self) -> bool {
        self.close_requested.load(Ordering::SeqCst)
    }

    /// 是否还有待消费输入：一帧处理完后据此立刻回到循环顶部，而不是先阻塞读下一帧。
    fn has_pending(&self) -> bool {
        self.queue.lock().map(|q| !q.is_empty()).unwrap_or(false)
    }

    /// 投递关闭哨兵、终止转发任务、有界 join 工作线程。
    /// 返回 true 表示线程确实已结束；幂等，可重复调用。
    fn stop(&mut self) -> bool {
        let _ = self.shutdown_tx.send(RdpInput::Shutdown);
        self.forwarder.abort();
        let Some(worker) = self.worker.take() else {
            return true;
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if worker.is_finished() {
            let _ = worker.join();
            true
        } else {
            // 哨兵/发送端释放后线程仍会自行退出，不为此无限阻塞会话关闭。
            false
        }
    }
}

impl Drop for InputBridge {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// 运行完整会话（阻塞，直到断开/出错）。
fn run_blocking(params: RdpClientParams, options: RdpConnectOptions) -> Result<()> {
    // 输入桥只创建一次：先尝试 TLS/NLA，协商失败且疑似目标仅支持
    // PROTOCOL_RDP 时，用同一输入桥重试 Standard security（RC4）连接。
    let bridge = InputBridge::start(params.input_rx);

    let attempt = |standard: bool| {
        run_attempt(
            &params.host,
            params.port,
            &params.username,
            &params.secret,
            params.domain.as_deref(),
            params.width,
            params.height,
            params.color_depth_bits,
            params.decode_policy,
            params.share.as_ref(),
            &params.event_tx,
            &bridge,
            &options,
            standard,
        )
    };

    let allow_standard_fallback = options.allow_standard_security_fallback;
    match attempt(false) {
        Ok(()) => Ok(()),
        Err(enhanced_err)
            if should_retry_standard_security(allow_standard_fallback, &enhanced_err) =>
        {
            info!("RDP 服务器仅支持 Standard security（已显式允许降级），改用 PROTOCOL_RDP 重试: {enhanced_err}");
            match attempt(true) {
                Ok(()) => Ok(()),
                Err(standard_err) => Err(DomainError::protocol(
                    "rdp",
                    format!("Standard RDP Security 连接失败: {standard_err}；增强安全协商错误: {enhanced_err}"),
                )),
            }
        }
        // 疑似仅支持 Standard security 但未启用回退：给出可操作提示而不是原始隐晦错误。
        Err(enhanced_err) if looks_like_standard_security_only(&enhanced_err) => Err(
            DomainError::protocol("rdp", standard_security_error_message(&enhanced_err)),
        ),
        Err(e) => Err(e),
    }
}

// 单次连接尝试需要会话参数 + 共享输入桥 + 安全模式；拆成结构体反而
// 会把 RdpClientParams 中不可克隆的 Receiver 生命周期复杂化。
#[allow(clippy::too_many_arguments)]
fn run_attempt(
    host: &str,
    port: u16,
    username: &str,
    secret: &RdpSecret,
    domain: Option<&str>,
    width: u16,
    height: u16,
    color_depth_bits: u8,
    decode_policy: DecodePolicy,
    share: Option<&crate::rdpdr::ResolvedShare>,
    event_tx: &mpsc::Sender<RdpEvent>,
    bridge: &InputBridge,
    options: &RdpConnectOptions,
    standard_security: bool,
) -> Result<()> {
    let cancel_token = options.cancel_token.clone();
    if cancel_requested(cancel_token.as_ref()) {
        let _ = event_tx.try_send(RdpEvent::Terminated("用户断开".into()));
        return Ok(());
    }
    // ── 1. TCP ──
    // 带超时的连接：目标离线时不必等满系统默认 TCP 超时（约 21 秒）才给反馈。
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| {
            DomainError::network("rdp", format!("解析主机 {host}:{port} 失败: {e}"), false)
        })?
        .collect();
    let mut stream = None;
    let mut last_err = None;
    for addr in &addrs {
        match StdTcpStream::connect_timeout(addr, TCP_CONNECT_TIMEOUT) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let stream = stream.ok_or_else(|| {
        DomainError::network(
            "rdp",
            format!(
                "TCP 连接 {host}:{port} 失败（{} 秒超时）: {}",
                TCP_CONNECT_TIMEOUT.as_secs(),
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "无法解析地址".to_string())
            ),
            true,
        )
    })?;
    stream
        .set_nodelay(true)
        .map_err(|e| DomainError::network("rdp", format!("设置 NODELAY 失败: {e}"), true))?;
    // 后台 TCP 保活（15s 空闲后每 5s 探测一次）与写超时（15s）：
    // 防止桌面空闲时防火墙/NAT 回收映射，并在弱网黑洞时及时感知断线，不永久卡死线程。
    {
        let sock = socket2::SockRef::from(&stream);
        let ka = socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(15))
            .with_interval(Duration::from_secs(5));
        if let Err(e) = sock.set_tcp_keepalive(&ka) {
            warn!("设置 RDP TCP Keepalive 失败（不影响继续连接）: {e}");
        }
    }
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let client_addr: SocketAddr = stream
        .local_addr()
        .map_err(|e| DomainError::network("rdp", format!("获取本地地址失败: {e}"), true))?;

    // ── 2. X.224 协商（X.224 + RDP_NEG）──
    let is_nthash = matches!(secret, RdpSecret::NtHash(_));
    // 客户端标识只生成一次：Client Info PDU 与 RDPDR 的计算机名保持一致，
    // 远端「J on <计算机名>」不会出现两个不同的随机名。
    let (client_name, client_build) = random_client_identity();
    let config = build_connector_config(
        username,
        secret.clone(),
        domain.map(str::to_owned),
        width,
        height,
        color_depth_bits,
        standard_security,
        client_name.clone(),
        client_build,
    )?;
    let mut connector = ClientConnector::new(config, client_addr);
    if is_nthash {
        // pass-the-hash：CredSSP/NLA 用 hash 认证；Client Info PDU 的 password 字段必须清空，
        // 否则 Winlogon 会把 "$NTLM$:..." 当字面密码，图形登录必然失败。
        // with_redirection_password_cookie 只替换 PDU 的 password，不影响 CredSSP 凭据。
        connector = connector
            .with_redirection_password_cookie(Vec::new())
            .with_restricted_admin();
    }

    // ── CLIPRDR 剪贴板静态通道（文本双向）──
    // 后端回调不能直接操作 SVC 处理器，通过 std channel 把动作送回会话主循环。
    let (clip_signal_tx, clip_signal_rx) = std::sync::mpsc::channel::<ClipboardSignal>();
    let backend = JshClipboardBackend::new(
        clip_signal_tx.clone(),
        event_tx.clone(),
        options.clipboard,
    );
    let cliprdr = CliprdrClient::new(Box::new(backend));
    connector = connector.with_static_channel(cliprdr);

    // ── RDPDR 驱动器重定向（共享目录，可选）──
    // 每个 RDP 连接建立自己的 rdpdr 静态通道与后端；断开即随会话销毁，
    // 其它用户的会话看不到这个共享盘。校验失败只提示，不阻断 RDP 连接本身。
    let mut share_stats: Option<Arc<crate::rdpdr::ShareStats>> = None;
    if let Some(share) = share {
        match crate::rdpdr::build_rdpdr_client(share, &client_name, event_tx.clone()) {
            Ok((rdpdr, stats)) => {
                // MS-RDPEFS Appendix A：rdpdr 必须与 rdpsnd 一同宣告；我们用空音频后端，
                // 只为让 Windows 服务器真正挂载重定向驱动器（不播放声音）。
                connector = connector.with_static_channel(Rdpsnd::new(Box::new(NoopRdpsndBackend)));
                connector = connector.with_static_channel(rdpdr);
                share_stats = Some(stats);
            }
            Err(e) => {
                warn!("RDP 共享目录不可用: {e}");
                let _ = event_tx.try_send(RdpEvent::Info(format!("RDP 共享目录不可用：{e}")));
            }
        }
    }

    // ── DRDYNVC 动态通道：DisplayControl（动态分辨率）+ EGFX（图形管道）──
    // 服务器不支持 DVC 时通道会被拒绝，会话继续用 legacy 位图。
    //
    // P1：解码管线先建好再决定是否宣告 AVC。没有组件（或用户设了仅 CPU 且无
    // 软件解码器）时 avc_support 为 false，handler 继续发 AVC_DISABLED。
    let decode_policy = if std::env::var("JSH_GFX_FORCE_HW")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        DecodePolicy::ForceHardware
    } else {
        decode_policy
    };
    let pipeline = jsh_gfx::VideoPipeline::open(decode_policy);
    // AVC444 的两路配对尚无真实服务器/解码器验证：默认绝不宣告。
    // 只有验证通过后才把常量改为 true（并在 gfx 模块补真机记录）。
    const AVC444_VERIFIED: bool = false;
    let support = pipeline.avc_support();
    let support = jsh_gfx::AvcSupport {
        avc420: support.avc420,
        avc444: support.avc444 && AVC444_VERIFIED,
    };
    let avc_enabled = avc_enabled() && support.avc420;
    let avc_state = Arc::new(AvcRuntimeState::new(if avc_enabled {
        support
    } else {
        jsh_gfx::AvcSupport::disabled()
    }));
    let mut drdynvc = DrdynvcClient::new()
        .with_dynamic_channel(DisplayControlClient::new(|_caps| Ok(Vec::new())));
    if egfx_enabled() {
        let handler = AvcGfxHandler::new(avc_state.clone());
        let h264: Option<Box<dyn ironrdp_egfx::decode::H264Decoder>> = if avc_enabled {
            Some(Box::new(GfxH264Decoder::new(
                pipeline,
                avc_state.clone(),
                AVC444_VERIFIED,
            )))
        } else {
            tracing::info!(
                "EGFX 已启用但不宣告 AVC（解码器：{}，原因：{}）",
                pipeline.active_decoder().as_str(),
                pipeline
                    .degrade_reason()
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| "无解码组件".to_string())
            );
            None
        };
        drdynvc =
            drdynvc.with_dynamic_channel(GraphicsPipelineClient::new(Box::new(handler), h264));
    }
    connector = connector.with_static_channel(drdynvc);

    let mut framed = brd::Framed::new(stream);
    let should_upgrade = brd::connect_begin(&mut framed, &mut connector)
        .map_err(|e| conn_err("连接发起阶段失败", e))?;

    // ── 3. 按协商结果选择 TLS 升级或 Standard RDP Security 明文路径 ──
    let (raw_stream, leftover) = framed.into_inner();
    let standard_selected = match &connector.state {
        ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol } => {
            selected_protocol.is_standard_rdp_security()
        }
        _ => false,
    };

    // 两条路径的底层流类型不同（TcpStream / TlsStream），统一成同一个枚举，
    // 这样会话循环仍能拿回底层句柄设置读超时。
    let (mut framed, server_public_key): (brd::Framed<RdpStream>, Vec<u8>) = if standard_selected {
        info!("RDP Standard security (PROTOCOL_RDP) 协商成功，跳过 TLS/CredSSP");
        (
            brd::Framed::new_with_leftover(RdpStream::Plain(raw_stream), leftover),
            Vec::new(),
        )
    } else {
        if cancel_requested(cancel_token.as_ref()) {
            let _ = event_tx.try_send(RdpEvent::Terminated("用户断开".into()));
            return Ok(());
        }
        // 证书校验策略与最低 TLS 版本独立配置：
        // - 默认严格校验系统根证书与主机名；仅在连接配置/环境变量显式 opt-in
        //   （RdpTlsCertPolicy::AcceptInvalid / JSH_RDP_ALLOW_INSECURE_TLS=1）时关闭；
        // - 最低版本默认 TLS 1.2；显式设置为 1.0/1.1 时即使保持严格校验也生效
        //   （兼容使用受信任证书的旧服务器）。
        // 最高版本不设上限：由系统协商到支持的最高版本（Win10+/OpenSSL 3 可用 TLS1.3，
        // 老系统自动落到 1.2），避免硬编码 1.2 浪费现代服务端的能力。
        let allow_insecure = options.tls_cert_policy == RdpTlsCertPolicy::AcceptInvalid;
        let mut nb = native_tls::TlsConnector::builder();
        if allow_insecure {
            warn!(
                "RDP TLS 证书/主机名校验已通过连接选项或环境变量 {ENV_ALLOW_INSECURE_TLS} 显式关闭（不安全，仅限受信任环境）"
            );
            nb.danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true);
        }
        let min = resolve_tls_min_protocol(options.min_tls_version);
        nb.min_protocol_version(Some(min));
        nb.max_protocol_version(None);
        let tls_connector = nb.build().map_err(|e| {
            DomainError::protocol(
                "rdp",
                format!(
                    "TLS 配置失败: {e}；请检查连接配置的最低 TLS 版本（选项 {PROFILE_OPTION_TLS_MIN} / 环境变量 {ENV_TLS_MIN}，当前 {}）",
                    options.min_tls_version.as_str()
                ),
            )
        })?;
        let tls = tls_connector
            .connect(host, raw_stream)
            .map_err(|e| DomainError::protocol("rdp", tls_handshake_error_message(host, options, e)))?;
        // 服务器叶子证书 → 服务器公钥（CredSSP 绑定所需）。
        let cert_der = tls
            .peer_certificate()
            .map_err(|e| DomainError::protocol("rdp", format!("读取 TLS 证书失败: {e}")))?
            .ok_or_else(|| DomainError::protocol("rdp", "服务器未提供 TLS 证书"))?
            .to_der()
            .map_err(|e| DomainError::protocol("rdp", format!("解析 TLS 证书失败: {e}")))?;
        let server_public_key = extract_subject_public_key(&cert_der)?;
        info!("RDP TLS 升级完成");
        (
            brd::Framed::new_with_leftover(RdpStream::Tls(Box::new(tls)), leftover),
            server_public_key,
        )
    };

    // ── 4. CredSSP/NLA + 连接序列收尾 ──
    let upgraded = brd::mark_as_upgraded(should_upgrade, &mut connector);
    let outcome = brd::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut NoopNetworkClient,
        ServerName::new(host),
        server_public_key,
        None,
    )
    .map_err(|e| conn_err("连接序列失败（CredSSP 认证 / 通道连接）", e))?;
    let connection_result = match outcome {
        ConnectionOutcome::Connected(r) => r,
        ConnectionOutcome::Redirected(_) => {
            return Err(DomainError::protocol(
                "rdp",
                "服务器要求重定向，暂不支持跟随",
            ));
        }
    };
    info!(
        "RDP 连接序列完成: io={} user={} share={}",
        connection_result.io_channel_id,
        connection_result.user_channel_id,
        connection_result.share_id
    );

    // ── 会话读超时（Bug C）──
    // 握手已结束，这里才启用短读超时：阻塞式的 read_by_hint 会周期性返回
    // WouldBlock/TimedOut，会话循环随后回到顶部继续 bridge.pop() 消费输入。
    // 没有它时，静态桌面（enable_server_pointer:false，无新帧）会一直卡在读帧，
    // 用户排队的键鼠事件要等偶然的新帧才迟到生效。默认 10ms，见 session_read_timeout()。
    //
    // 关键：必须在 Framed 内部真正读帧的那个句柄上设置。Windows 的 SO_RCVTIMEO
    // 只对设置它的 socket 句柄生效，对 try_clone 出来的副本设置不会传播（实测），
    // 所以不能像旧实现那样在克隆句柄上设置后读原句柄。
    framed
        .get_inner_mut()
        .0
        .set_read_timeout(session_read_timeout())
        .map_err(|e| DomainError::network("rdp", format!("设置读取超时失败: {e}"), true))?;

    // ── 5. 会话循环 ──
    // 重激活（Deactivation-Reactivation）用的工厂：服务器在会话切换/分辨率变化时
    // 会发送 Deactivate-All 并要求重新走一遍能力交换。没有它就只能看着会话崩掉。
    let activation_factory = connection_result.activation_factory.clone();
    let mut image = DecodedImage::new(
        PixelFormat::RgbA32,
        connection_result.desktop_size.width,
        connection_result.desktop_size.height,
    );
    let mut active_stage = ActiveStageBuilder {
        static_channels: connection_result.static_channels,
        user_channel_id: connection_result.user_channel_id,
        io_channel_id: connection_result.io_channel_id,
        message_channel_id: connection_result.message_channel_id,
        share_id: connection_result.share_id,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        // Standard RDP Security 的 RC4 密钥流由 connector 武装后透传到会话层。
        security: connection_result.security,
    }
    .build();

    // 服务器是否宣告 fast-path 输入能力（MS-RDPBCGR 2.2.8.1.2）：
    // 未宣告 INPUT_FLAG_FASTPATH_INPUT / INPUT_FLAG_FASTPATH_INPUT2 时客户端
    // MUST NOT 发送 fast-path 输入，否则部分服务端（如 VirtualBox VRDP）会
    // 直接丢弃/拒绝全部 fast-path 输入 PDU，表现为画面正常但点击/键盘全无效。
    // 此时必须回退到 slow-path 的 ShareDataPdu::Input。
    let mut fast_path_input_ok = connection_result
        .input_flags
        .contains(InputFlags::FASTPATH_INPUT)
        || connection_result
            .input_flags
            .contains(InputFlags::FASTPATH_INPUT_2);
    if fast_path_input_ok {
        info!(
            "服务器已宣告 fast-path 输入能力 (input_flags={:?})，使用 fast-path 输入",
            connection_result.input_flags
        );
    } else {
        warn!(
            "服务器未宣告 fast-path 输入能力 (input_flags={:?})，回退 slow-path 输入",
            connection_result.input_flags
        );
    }

    let mut last_clipboard_drive = Instant::now();
    // 延迟执行的剪贴板信号（异步文件列表重试）：主循环每轮检查到期项，绝不阻塞。
    let mut pending_signals: VecDeque<(Instant, ClipboardSignal)> = VecDeque::new();
    // 诊断：输入排队耗时按 1 秒窗口聚合（逐条鼠标移动刷日志反而会拖慢会话）。
    let mut input_lat_window = Instant::now();
    let mut input_lat_count = 0u32;
    let mut input_lat_sum = Duration::ZERO;
    let mut input_lat_max = Duration::ZERO;
    // 诊断：读超时次数，用来验证短读超时是否真的在空闲时周期性唤醒主循环。
    let mut read_timeouts = 0u32;
    // 队列满时未能送出的脏区：合并后从保留的 image 重发，绝不永久丢画面。
    // （RDP 只推送变化区域，丢掉一个增量矩形意味着该区域永远停在旧内容。）
    let mut pending_repaint: Option<InclusiveRectangle> = None;
    // DisplayControl 不可用时只提示一次，避免每次窗口缩放刷日志。
    let mut display_resize_warned = false;
    // RDPDR：延迟完成的轮询节流 + “通道是否真的建立”的看门狗（只提示一次）。
    let session_started = Instant::now();
    let mut last_rdpdr_poll = Instant::now();
    let mut share_watchdog_done = share_stats.is_none();
    let reactivation_timeout = options.reactivation_timeout;

    loop {
        // 可靠关闭/取消：取消令牌（即使输入队列已满）与输入桥 Close 标记均在
        // 每轮循环顶部检查，读超时（默认 10ms）保证空闲桌面也能及时响应。
        if cancel_requested(cancel_token.as_ref()) || bridge.close_requested() {
            return graceful_disconnect(&mut active_stage, &mut framed, event_tx);
        }
        // 消费输入队列（非阻塞）。
        while let Some(ev) = bridge.pop() {
            // 诊断变体先还原成普通输入，顺带记录从 Tauri 命令到会话处理的等待。
            let ev = match ev {
                RdpInput::InputAt { event, at } => {
                    if latency_diag() {
                        let wait = at.elapsed();
                        input_lat_count += 1;
                        input_lat_sum += wait;
                        input_lat_max = input_lat_max.max(wait);
                        if input_lat_window.elapsed() >= Duration::from_secs(1) {
                            // 诊断模式用 stderr：测试/命令行启动都能看到，不依赖 tracing subscriber。
                            eprintln!(
                                "[LATENCY] RDP 输入排队 n={} avg={:.1}ms max={:.1}ms 读超时={}",
                                input_lat_count,
                                input_lat_sum.as_secs_f64() * 1000.0 / f64::from(input_lat_count),
                                input_lat_max.as_secs_f64() * 1000.0,
                                read_timeouts
                            );
                            input_lat_window = Instant::now();
                            input_lat_count = 0;
                            input_lat_sum = Duration::ZERO;
                            input_lat_max = Duration::ZERO;
                            read_timeouts = 0;
                        }
                    }
                    RdpInput::Input(event)
                }
                other => other,
            };
            match ev {
                RdpInput::Shutdown => {
                    // 桥线程内部哨兵，正常不会进入会话队列；即便进入也直接忽略。
                }
                RdpInput::ClipboardFiles(paths) => {
                    // 展开文件与目录树（保留目录条目与相对路径），远端粘贴时按偏移流式读取。
                    let files = crate::clipboard::collect_local_entries(&paths);
                    if files.is_empty() {
                        warn!("剪贴板文件列表为空或均无效");
                    } else if let Some(cliprdr) =
                        active_stage.get_svc_processor_mut::<CliprdrClient>()
                    {
                        let ready = cliprdr.is_ready();
                        if let Some(backend) = cliprdr.downcast_backend_mut::<JshClipboardBackend>()
                        {
                            info!(
                                "RDP 收到本地文件/目录条目（{} 个，cliprdr_ready={ready}），准备向远端宣告",
                                files.len()
                            );
                            backend.set_local_files(files);
                            // 仅在通道已 Ready 时立即宣告；初始化阶段留给 on_ready() 补宣告，
                            // 避免 initiate_file_copy 因尚未 Ready 报错。
                            if ready {
                                backend.announce_local_files();
                            }
                        } else {
                            warn!("CLIPRDR 后端类型不匹配，无法宣告文件剪贴板");
                        }
                    } else {
                        warn!("CLIPRDR 通道尚未就绪，无法宣告文件剪贴板");
                    }
                }
                RdpInput::Clipboard(text) => {
                    info!(
                        "RDP 收到本地剪贴板文本（{} 字节），等待远端粘贴请求",
                        text.len()
                    );
                    // 本地复制文本 → 写入后端，稍后远端请求时以 UTF-16LE 延迟渲染。
                    if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                        if let Some(backend) = cliprdr.downcast_backend_mut::<JshClipboardBackend>()
                        {
                            backend.set_local_text(text);
                            backend.mark_announced();
                        }
                    }
                    // 宣告本地剪贴板格式，远端据此在 Ctrl+V 时请求数据。
                    let _ = clip_signal_tx.send(ClipboardSignal::Message(
                        ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(
                            ClipboardFormatId::CF_UNICODETEXT,
                        )]),
                    ));
                }
                RdpInput::RequestFullFrame => {
                    // 把保留的完整画面重发一遍（窗口重新挂载后立即恢复显示）。
                    let full = InclusiveRectangle {
                        left: 0,
                        top: 0,
                        right: image.width().saturating_sub(1),
                        bottom: image.height().saturating_sub(1),
                    };
                    if !try_emit_frame(event_tx, &image, &full) {
                        pending_repaint = Some(full);
                    }
                }
                RdpInput::Resize { width, height } => {
                    // MS-RDPEDISP 2.2.2.2.1：宽高 200..8192，宽必须为偶数。
                    let w = u32::from(width.clamp(200, 8192)) & !1;
                    let h = u32::from(height.clamp(200, 8192));
                    match active_stage.encode_resize(w, h, None, None) {
                        Some(Ok(bytes)) => {
                            framed.write_all(&bytes).map_err(|e| {
                                DomainError::network(
                                    "rdp",
                                    format!("发送分辨率调整失败: {e}"),
                                    true,
                                )
                            })?;
                            info!("已请求 DisplayControl 调整分辨率: {w}x{h}");
                        }
                        Some(Err(e)) => warn!("DisplayControl 分辨率编码失败: {e}"),
                        None => {
                            if !display_resize_warned {
                                display_resize_warned = true;
                                info!(
                                    "服务器不支持 DisplayControl 动态分辨率，保持连接时尺寸（前端等比缩放）"
                                );
                            }
                        }
                    }
                }
                RdpInput::Close => {
                    return graceful_disconnect(&mut active_stage, &mut framed, event_tx);
                }
                RdpInput::Input(ie) => {
                    // 诊断：鼠标按钮事件频率低，记录以确认前端输入确实到达 RDP 会话循环。
                    if matches!(ie, InputEvent::MouseButton { .. }) {
                        info!("RDP 收到鼠标按钮输入: {ie:?}");
                    }
                    let Some(events) = map_input_event(&ie) else {
                        continue;
                    };
                    // 按服务器宣告的输入能力分流：未宣告 fast-path 输入时必须走
                    // slow-path，否则输入 PDU 会被服务端拒绝（点击/键盘失效）。
                    let outputs = if fast_path_input_ok {
                        active_stage
                            .process_fastpath_input(&mut image, &events)
                            .map_err(|e| {
                                DomainError::protocol("rdp", format!("输入处理失败: {e}"))
                            })?
                    } else {
                        send_slowpath_input(&active_stage, &events)?
                    };
                    if std::env::var_os("JSH_RDP_DIAG").is_some() {
                        for o in &outputs {
                            if let ActiveStageOutput::ResponseFrame(f) = o {
                                let hex: String = f
                                    .iter()
                                    .take(32)
                                    .map(|b| format!("{b:02x}"))
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                eprintln!(
                                    "[DIAG] 输入 {ie:?} -> fast_path={fast_path_input_ok} 写出 {} 字节: {hex}",
                                    f.len()
                                );
                            }
                        }
                    }
                    write_response_frames(&mut framed, &outputs)?;
                }
                // 循环顶部已把 InputAt 归一化成 Input，这里仅为枚举穷尽。
                RdpInput::InputAt { .. } => unreachable!("InputAt 已在循环顶部归一化"),
            }
        }

        // ── CLIPRDR 后端信号 → SVC 消息 → 网络帧 ──
        // 回调发生在 active_stage.process() 内部（后端只拿到 &mut self），
        // 因此动作须回到主循环、借助 SVC processor 接口编码后写出。
        // 先取出到期的延迟信号（异步文件列表重试），再处理即时信号。
        let mut signals: Vec<ClipboardSignal> = Vec::new();
        let now = Instant::now();
        while pending_signals.front().is_some_and(|(at, _)| *at <= now) {
            if let Some((_, signal)) = pending_signals.pop_front() {
                signals.push(signal);
            }
        }
        while let Ok(signal) = clip_signal_rx.try_recv() {
            signals.push(signal);
        }
        for signal in signals {
            // 诊断（RUST_LOG=debug）：CLIPRDR 上行 PDU 序列。只打印元数据，
            // 不打印剪贴板内容（文本/文件数据可能敏感）。
            match &signal {
                ClipboardSignal::Message(ClipboardMessage::SendInitiateCopy(formats)) => {
                    debug!(
                        "CLIPRDR -> FormatList {:?}",
                        formats.iter().map(|f| f.id).collect::<Vec<_>>()
                    );
                }
                ClipboardSignal::Message(ClipboardMessage::SendFormatData(_)) => {
                    debug!("CLIPRDR -> FormatDataResponse");
                }
                ClipboardSignal::Message(ClipboardMessage::SendInitiatePaste(format)) => {
                    debug!("CLIPRDR -> FormatDataRequest({format:?})");
                }
                ClipboardSignal::Message(ClipboardMessage::SendInitiateFileCopy(files)) => {
                    debug!(
                        "CLIPRDR -> FormatList(FileGroupDescriptorW, {} 个文件)",
                        files.len()
                    );
                }
                ClipboardSignal::Message(ClipboardMessage::SendFileContentsRequest(r)) => {
                    debug!(
                        "CLIPRDR -> FileContentsRequest(stream={} index={} flags={:?} pos={} size={} data_id={:?})",
                        r.stream_id, r.index, r.flags, r.position, r.requested_size, r.data_id
                    );
                }
                ClipboardSignal::Message(ClipboardMessage::SendFileContentsResponse(r)) => {
                    debug!(
                        "CLIPRDR -> FileContentsResponse(stream={} error={} {} 字节)",
                        r.stream_id(),
                        r.is_error(),
                        r.data().len()
                    );
                }
                ClipboardSignal::Message(other) => {
                    debug!("CLIPRDR -> {other:?}");
                }
                ClipboardSignal::Lock(id) => debug!("CLIPRDR -> Lock({id})"),
                ClipboardSignal::Unlock(id) => debug!("CLIPRDR -> Unlock({id})"),
                ClipboardSignal::RetryPaste { format, delay } => {
                    debug!("CLIPRDR 重试 {format:?}，延迟 {delay:?}");
                }
                ClipboardSignal::RetryPasteNow { format } => {
                    debug!("CLIPRDR 重试到期 {format:?}");
                }
            }
            let result = match signal {
                ClipboardSignal::Message(ClipboardMessage::SendInitiateCopy(formats)) => {
                    active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .map(|c| c.initiate_copy(&formats))
                }
                ClipboardSignal::Message(ClipboardMessage::SendFormatData(data)) => active_stage
                    .get_svc_processor_mut::<CliprdrClient>()
                    .map(|c| c.submit_format_data(data)),
                ClipboardSignal::Message(ClipboardMessage::SendInitiatePaste(format)) => {
                    active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .map(|c| c.initiate_paste(format))
                }
                ClipboardSignal::Message(ClipboardMessage::SendInitiateFileCopy(files)) => {
                    active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .map(|c| c.initiate_file_copy(files))
                }
                ClipboardSignal::Message(ClipboardMessage::SendFileContentsRequest(request)) => {
                    active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .map(|c| c.request_file_contents(request))
                }
                ClipboardSignal::Message(ClipboardMessage::SendFileContentsResponse(response)) => {
                    active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .map(|c| c.submit_file_contents(response))
                }
                ClipboardSignal::Message(other) => {
                    warn!("忽略不支持的剪贴板信号: {other:?}");
                    continue;
                }
                // crate 0.9 没有公开 Lock/Unlock API：自己编码 PDU 发送。
                ClipboardSignal::Lock(id) => {
                    let pdu = ClipboardPdu::LockData(LockDataId(id));
                    if let Err(e) = send_raw_cliprdr_pdu(&mut active_stage, &mut framed, pdu) {
                        warn!("发送 CLIPRDR Lock({id}) 失败: {e}");
                    }
                    continue;
                }
                ClipboardSignal::Unlock(id) => {
                    let pdu = ClipboardPdu::UnlockData(LockDataId(id));
                    if let Err(e) = send_raw_cliprdr_pdu(&mut active_stage, &mut framed, pdu) {
                        warn!("发送 CLIPRDR Unlock({id}) 失败: {e}");
                    }
                    continue;
                }
                // 重试必须延迟：先排进延迟队列，下一轮到期再发。
                ClipboardSignal::RetryPaste { format, delay } => {
                    pending_signals.push_back((
                        Instant::now() + delay,
                        ClipboardSignal::RetryPasteNow { format },
                    ));
                    continue;
                }
                // 到期的重试：期间可能已开始新复制或已放弃，向后端确认后再发。
                ClipboardSignal::RetryPasteNow { format } => {
                    let still_wanted = active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .and_then(|c| c.downcast_backend_mut::<JshClipboardBackend>())
                        .is_some_and(|b| b.wants_retry(format));
                    if !still_wanted {
                        continue;
                    }
                    active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .map(|c| c.initiate_paste(format))
                }
            };
            match result {
                Some(Ok(messages)) => {
                    if let Err(e) =
                        send_clipboard_messages(&mut active_stage, &mut framed, messages)
                    {
                        warn!("发送 CLIPRDR 消息失败: {e}");
                    }
                }
                Some(Err(e)) => warn!("构造 CLIPRDR 消息失败: {e}"),
                None => warn!("CLIPRDR 静态通道不可用，忽略剪贴板信号"),
            }
        }

        // 定期驱动 CLIPRDR 超时清理（锁 / 陈旧传输；本实现只做文本，通常为空操作）。
        if last_clipboard_drive.elapsed() >= Duration::from_secs(5) {
            last_clipboard_drive = Instant::now();
            if let Some(cliprdr) = active_stage.get_svc_processor_mut::<CliprdrClient>() {
                match cliprdr.drive_timeouts() {
                    Ok(messages) => {
                        if let Err(e) =
                            send_clipboard_messages(&mut active_stage, &mut framed, messages)
                        {
                            warn!("发送 CLIPRDR 超时消息失败: {e}");
                        }
                    }
                    Err(e) => warn!("CLIPRDR 超时驱动失败: {e}"),
                }
            }
        }

        // ── RDPDR 驱动器重定向：延迟完成回写 + 通道看门狗 ──
        if let Some(stats) = &share_stats {
            if last_rdpdr_poll.elapsed() >= Duration::from_millis(100) {
                last_rdpdr_poll = Instant::now();
                let deferred = active_stage
                    .get_svc_processor_mut::<Rdpdr>()
                    .map(|rdpdr| rdpdr.poll_deferred_messages());
                match deferred {
                    Some(Ok(messages)) if !messages.is_empty() => {
                        match active_stage.process_svc_processor_messages::<Rdpdr>(
                            SvcProcessorMessages::new(messages),
                        ) {
                            Ok(bytes) => {
                                if let Err(e) = framed.write_all(&bytes) {
                                    warn!("发送 RDPDR 延迟完成失败: {e}");
                                }
                            }
                            Err(e) => warn!("编码 RDPDR 延迟完成失败: {e}"),
                        }
                    }
                    Some(Err(e)) => warn!("RDPDR 延迟完成处理失败: {e}"),
                    _ => {}
                }
            }
            // 服务器没有接受 rdpdr 通道时后端永远收不到 Server Announce：
            // 12 秒后明确提示一次，而不是让用户以为共享目录“应该在那里”。
            if !share_watchdog_done && session_started.elapsed() >= Duration::from_secs(12) {
                share_watchdog_done = true;
                if !stats.snapshot().announced {
                    let _ = event_tx.try_send(RdpEvent::Info(
                        "远端未协商 RDP 驱动器重定向（服务器可能不支持 RDPDR）；共享目录在本会话不可用"
                            .into(),
                    ));
                }
            }
        }

        // 队列有空位时补发上一轮被合并的脏区（从 image 重新取像素）。
        if let Some(pending) = pending_repaint.as_ref() {
            if try_emit_frame(event_tx, &image, pending) {
                pending_repaint = None;
            }
        }

        // 读一帧（TPKT/X224 或 fast-path，RDP_HINT 自动判别）。
        // 读超时不是协议错误：它只是给输入消费一个周期性机会，显式忽略并 continue。
        // ironrdp_blocking::Framed 的 read_exact 会把超时前读到的半帧字节留在内部
        // buffer 中，下一轮 read_by_hint 会接着拼帧，因此这里重试不会丢帧。
        let frame = match framed.read_by_hint(&RDP_HINT) {
            Ok(frame) => frame,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                read_timeouts = read_timeouts.saturating_add(1);
                continue;
            }
            Err(e) => {
                return Err(DomainError::network(
                    "rdp",
                    format!("读取帧失败: {e}"),
                    true,
                ));
            }
        };
        let action = Action::from_fp_output_header(frame[0])
            .map_err(|b| DomainError::protocol("rdp", format!("未知帧类型头: 0x{b:02X}")))?;
        let outputs = active_stage
            .process(&mut image, action, &frame, framed.last_read_at())
            .map_err(|e| DomainError::protocol("rdp", format!("帧解码失败: {e}")))?;

        let mut rects: Vec<InclusiveRectangle> = Vec::new();
        for out in outputs {
            match out {
                ActiveStageOutput::ResponseFrame(resp) => {
                    framed.write_all(&resp).map_err(|e| {
                        DomainError::network("rdp", format!("发送响应失败: {e}"), true)
                    })?;
                }
                ActiveStageOutput::GraphicsUpdate(rect) => {
                    // 先收集，整帧处理完再统一发送（见 emit_rects 的合并策略）。
                    rects.push(rect);
                }
                ActiveStageOutput::PointerPosition { x, y } => {
                    // 指针位置高频，同样不可阻塞会话循环。
                    let _ = event_tx.try_send(RdpEvent::PointerPosition { x, y });
                }
                ActiveStageOutput::Terminate(reason) => {
                    info!("RDP 会话结束: {reason:?}");
                    let _ = event_tx.blocking_send(RdpEvent::Terminated(format!("{reason:?}")));
                    return Ok(());
                }
                ActiveStageOutput::DeactivateAll => {
                    // 服务器要求执行 Deactivation-Reactivation Sequence（MS-RDPBCGR
                    // 2.2.6.1）：会话切换（如 Win7「其他用户已登录」点「是」后接管会话）、
                    // 桌面分辨率变化都会触发。必须完整走完新的能力交换并把结果应用回
                    // ActiveStage，否则后续 PDU 用旧 share_id/能力集解析，会话随即崩溃。
                    info!("收到 Deactivate-All，执行重激活序列");
                    // 桌面尺寸/会话可能变化，旧的待重发区域不再可信。
                    pending_repaint = None;
                    rects.clear();
                    match run_reactivation(
                        &mut framed,
                        &mut active_stage,
                        &activation_factory,
                        &mut image,
                        &mut fast_path_input_ok,
                        bridge,
                        cancel_token.as_ref(),
                        reactivation_timeout,
                    )? {
                        ReactivationOutcome::Completed => {
                            // 重激活后帧缓冲是全新的（尺寸也可能变了）：补一次全帧，
                            // 否则服务端只发局部更新时前端会残留旧尺寸/旧内容。
                            if image.width() > 0 && image.height() > 0 {
                                let full = InclusiveRectangle {
                                    left: 0,
                                    top: 0,
                                    right: image.width() - 1,
                                    bottom: image.height() - 1,
                                };
                                if !try_emit_frame(event_tx, &image, &full) {
                                    pending_repaint = Some(full);
                                }
                            }
                            info!("重激活序列完成，会话继续");
                        }
                        ReactivationOutcome::Cancelled => {
                            info!("重激活期间收到关闭/取消请求，优雅断开");
                            return graceful_disconnect(&mut active_stage, &mut framed, event_tx);
                        }
                    }
                }
                _ => {}
            }
        }
        // 一帧的全部图形更新统一发送：相邻小矩形合并成一次 IPC；分散区域仍逐个发送。
        emit_rects(event_tx, &image, &rects, &mut pending_repaint);

        // 一帧（可能含整屏位图）处理完后，若输入已排队就立刻回到顶部消费，
        // 不必先阻塞在下一次读取上（流式画面下这是输入延迟的主要来源）。
        if bridge.has_pending() {
            continue;
        }
    }
}

/// 两个矩形的并集（用于合并未能送达的脏区）。
fn union_rect(a: &InclusiveRectangle, b: &InclusiveRectangle) -> InclusiveRectangle {
    InclusiveRectangle {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

/// 矩形面积（像素数）。
fn rect_area(r: &InclusiveRectangle) -> u64 {
    u64::from(r.right - r.left + 1) * u64::from(r.bottom - r.top + 1)
}

/// 发送一帧内的全部图形更新。
///
/// - 先并入上一轮未送达的 `pending`，保证最终画面一致；
/// - 并集面积不超过各矩形面积和 2 倍时合并成一次事件（相邻文字/滚动区域常见），
///   显著减少 base64 + JSON + IPC 次数；
/// - 分散区域仍逐个发送，避免为两个小角重绘整屏；
/// - 队列满的矩形继续并入 `pending`，下一轮从 image 重发，绝不永久丢画面。
fn emit_rects(
    event_tx: &mpsc::Sender<RdpEvent>,
    image: &DecodedImage,
    rects: &[InclusiveRectangle],
    pending: &mut Option<InclusiveRectangle>,
) {
    if rects.is_empty() {
        return;
    }
    let mut all: Vec<InclusiveRectangle> = Vec::with_capacity(rects.len() + 1);
    if let Some(p) = pending.take() {
        all.push(p);
    }
    all.extend_from_slice(rects);

    let mut union = all[0].clone();
    for r in &all[1..] {
        union = union_rect(&union, r);
    }
    let sum: u64 = all.iter().map(rect_area).sum();
    if all.len() > 1 && rect_area(&union) <= sum.saturating_mul(2) {
        if !try_emit_frame(event_tx, image, &union) {
            *pending = Some(union);
        }
        return;
    }
    for r in all {
        if !try_emit_frame(event_tx, image, &r) {
            *pending = Some(match pending.take() {
                Some(p) => union_rect(&p, &r),
                None => r,
            });
        }
    }
}

/// 尝试把一个矩形作为帧事件送出；队列满时返回 false，由调用方合并后重试。
/// 用 capacity 预检，避免队列满时白白分配大块像素内存。
///
/// 按行紧排：`data_for_rect` 的切片行距是整帧宽，直接 `to_vec()` 会让 200×100 的
/// 脏矩形携带约 495 KiB（1280 宽）而非 78 KiB。这里逐行只取 rect 宽的像素。
fn try_emit_frame(
    event_tx: &mpsc::Sender<RdpEvent>,
    image: &DecodedImage,
    rect: &InclusiveRectangle,
) -> bool {
    if event_tx.capacity() == 0 {
        return false;
    }
    let packed = pack_rect(image, rect);
    let width = rect.right - rect.left + 1;
    event_tx
        .try_send(RdpEvent::Frame {
            rect: (rect.left, rect.top, width, rect.bottom - rect.top + 1),
            stride: width.saturating_mul(4),
            fb_width: image.width(),
            fb_height: image.height(),
            rgba: packed,
            at_ms: if latency_diag() { epoch_ms() } else { 0 },
        })
        .is_ok()
}

/// 把矩形区域按行紧排成 `width * height * 4` 字节。
///
/// `DecodedImage::data_for_rect` 返回的是从 (left, top) 开始、行距为整帧宽的切片；
/// 前端按 `stride = width * 4` 上传，必须先逐行裁剪掉行间空隙。
fn pack_rect(image: &DecodedImage, rect: &InclusiveRectangle) -> Vec<u8> {
    let stride = image.stride();
    let row_bytes = usize::from(rect.right - rect.left + 1) * 4;
    let rows = usize::from(rect.bottom - rect.top + 1);
    pack_rows(image.data_for_rect(rect), stride, row_bytes, rows)
}

/// 从带行距的源数据中逐行取 `row_bytes`，拼成紧排缓冲。
fn pack_rows(src: &[u8], stride: usize, row_bytes: usize, rows: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(row_bytes * rows);
    for row in 0..rows {
        let start = row * stride;
        out.extend_from_slice(&src[start..start + row_bytes]);
    }
    out
}

/// 重激活结果：正常完成，或因用户关闭/取消而中止（调用方负责优雅断开）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReactivationOutcome {
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReactivationAbort {
    CloseRequested,
    Cancelled,
    TimedOut,
}

/// 重激活等待阶段的可取消/超时监视器（每轮读超时都会轮询）。
struct ReactivationWatch<'a> {
    deadline: Instant,
    bridge: &'a InputBridge,
    cancel_token: Option<&'a RdpCancelToken>,
}

impl<'a> ReactivationWatch<'a> {
    fn new(
        timeout: Duration,
        bridge: &'a InputBridge,
        cancel_token: Option<&'a RdpCancelToken>,
    ) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            bridge,
            cancel_token,
        }
    }

    fn check(&self) -> Option<ReactivationAbort> {
        if cancel_requested(self.cancel_token) {
            return Some(ReactivationAbort::Cancelled);
        }
        if self.bridge.close_requested() {
            return Some(ReactivationAbort::CloseRequested);
        }
        if Instant::now() >= self.deadline {
            return Some(ReactivationAbort::TimedOut);
        }
        None
    }
}

/// 执行 Deactivation-Reactivation Sequence（MS-RDPBCGR 2.2.6.1）。
///
/// 服务器发送 Deactivate-All 后，会重新发起一轮能力交换（新的 share_id、桌面尺寸、
/// 输入能力集）。这里同步驱动 `ConnectionActivationSequence` 直到 `Finalized`，再把
/// 协商结果应用回 `ActiveStage`（reactivate）并重建帧缓冲。
///
/// 读操作沿用会话的短读超时（默认 10ms），每次读超时都轮询取消令牌/Close 并检查
/// 整体超时，避免服务器停滞重激活时无限循环；Close/取消时返回
/// [`ReactivationOutcome::Cancelled`] 由主循环优雅断开。
#[allow(clippy::too_many_arguments)]
fn run_reactivation<S>(
    framed: &mut brd::Framed<S>,
    active_stage: &mut ActiveStage,
    activation_factory: &ConnectionActivationFactory,
    image: &mut DecodedImage,
    fast_path_input_ok: &mut bool,
    bridge: &InputBridge,
    cancel_token: Option<&RdpCancelToken>,
    timeout: Duration,
) -> Result<ReactivationOutcome>
where
    S: std::io::Read + std::io::Write,
{
    let mut sequence = activation_factory.create();
    let mut buf = WriteBuf::new();
    let watch = ReactivationWatch::new(timeout, bridge, cancel_token);

    loop {
        match watch.check() {
            Some(ReactivationAbort::CloseRequested | ReactivationAbort::Cancelled) => {
                return Ok(ReactivationOutcome::Cancelled);
            }
            Some(ReactivationAbort::TimedOut) => {
                return Err(DomainError::network(
                    "rdp",
                    format!(
                        "重激活超时（{} 秒内服务器未完成能力交换）；可在连接配置调高 {PROFILE_OPTION_REACTIVATION_TIMEOUT_SECS} 后重试",
                        timeout.as_secs()
                    ),
                    true,
                ));
            }
            None => {}
        }
        buf.clear();
        let written = if let Some(hint) = sequence.next_pdu_hint() {
            // 读超时不是错误：期间没有新 PDU 就继续等，但必须轮询取消与整体超时。
            let pdu = loop {
                match watch.check() {
                    Some(ReactivationAbort::CloseRequested | ReactivationAbort::Cancelled) => {
                        return Ok(ReactivationOutcome::Cancelled);
                    }
                    Some(ReactivationAbort::TimedOut) => {
                        return Err(DomainError::network(
                            "rdp",
                            format!(
                                "重激活超时（{} 秒内服务器未完成能力交换）；可在连接配置调高 {PROFILE_OPTION_REACTIVATION_TIMEOUT_SECS} 后重试",
                                timeout.as_secs()
                            ),
                            true,
                        ));
                    }
                    None => {}
                }
                match framed.read_by_hint(hint) {
                    Ok(pdu) => break pdu,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => {
                        return Err(DomainError::network(
                            "rdp",
                            format!("重激活读取失败: {e}"),
                            true,
                        ))
                    }
                }
            };
            sequence
                .step(&pdu, framed.last_read_at(), &mut buf)
                .map_err(|e| DomainError::protocol("rdp", format!("重激活步骤失败: {e}")))?
        } else {
            sequence
                .step_no_input(&mut buf)
                .map_err(|e| DomainError::protocol("rdp", format!("重激活步骤失败: {e}")))?
        };

        if let Some(len) = written.size() {
            framed
                .write_all(&buf[..len])
                .map_err(|e| DomainError::network("rdp", format!("重激活回写失败: {e}"), true))?;
        }

        match sequence.connection_activation_state() {
            ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                input_flags,
                static_channel_chunk_size,
                enable_server_pointer,
                pointer_software_rendering,
                ..
            } => {
                let ok = active_stage.reactivate(
                    sequence.io_channel_id(),
                    sequence.user_channel_id(),
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                );
                if !ok {
                    return Err(DomainError::protocol(
                        "rdp",
                        "重激活失败：服务器协商的静态通道分片大小非法",
                    ));
                }
                // 桌面尺寸可能变化：重建帧缓冲（旧尺寸下的局部更新坐标不再适用）。
                *image =
                    DecodedImage::new(PixelFormat::RgbA32, desktop_size.width, desktop_size.height);
                *fast_path_input_ok = input_flags.contains(InputFlags::FASTPATH_INPUT)
                    || input_flags.contains(InputFlags::FASTPATH_INPUT_2);
                info!(
                    "重激活完成: share={share_id} desktop={}x{} fast_path_input={}",
                    desktop_size.width, desktop_size.height, *fast_path_input_ok
                );
                return Ok(ReactivationOutcome::Completed);
            }
            ConnectionActivationState::Redirected { .. } => {
                return Err(DomainError::protocol(
                    "rdp",
                    "重激活期间服务器要求重定向，暂不支持跟随",
                ));
            }
            ConnectionActivationState::Consumed => {
                return Err(DomainError::protocol(
                    "rdp",
                    "重激活序列异常结束（Consumed）",
                ));
            }
            _ => {}
        }
    }
}

/// 优雅关闭会话（用户 Close / 取消 / 重激活期间取消共用）。
fn graceful_disconnect(
    active_stage: &mut ActiveStage,
    framed: &mut brd::Framed<impl std::io::Read + std::io::Write>,
    event_tx: &mpsc::Sender<RdpEvent>,
) -> Result<()> {
    let outputs = active_stage
        .graceful_shutdown()
        .map_err(|e| DomainError::protocol("rdp", format!("优雅断开失败: {e}")))?;
    write_response_frames(framed, &outputs)?;
    let _ = event_tx.blocking_send(RdpEvent::Terminated("用户断开".into()));
    Ok(())
}

/// 将 CLIPRDR SVC 消息编码为网络帧并写出（与输入帧共用同一个 Framed）。
fn send_clipboard_messages(
    active_stage: &mut ActiveStage,
    framed: &mut brd::Framed<impl std::io::Read + std::io::Write>,
    messages: SvcProcessorMessages<CliprdrClient>,
) -> Result<()> {
    let bytes = active_stage
        .process_svc_processor_messages::<CliprdrClient>(messages)
        .map_err(|e| DomainError::protocol("rdp", format!("CLIPRDR 消息编码失败: {e}")))?;
    framed
        .write_all(&bytes)
        .map_err(|e| DomainError::network("rdp", format!("发送 CLIPRDR 帧失败: {e}"), true))
}

/// 直接发送一个 CLIPRDR PDU。
///
/// ironrdp-cliprdr 0.9 没有公开 Lock/Unlock 的 API（只在检测到
/// FileGroupDescriptorW 时内部自动加锁），只提供 CF_HDROP 的服务端需要
/// 我们主动锁住文件流数据，因此在这里用 crate 自己的 PDU 编码器发送。
fn send_raw_cliprdr_pdu(
    active_stage: &mut ActiveStage,
    framed: &mut brd::Framed<impl std::io::Read + std::io::Write>,
    pdu: ClipboardPdu<'static>,
) -> Result<()> {
    let message = SvcMessage::from(pdu).with_flags(ChannelFlags::SHOW_PROTOCOL);
    send_clipboard_messages(
        active_stage,
        framed,
        SvcProcessorMessages::new(vec![message]),
    )
}

fn write_response_frames(
    framed: &mut brd::Framed<impl std::io::Read + std::io::Write>,
    outputs: &[ActiveStageOutput],
) -> Result<()> {
    for out in outputs {
        if let ActiveStageOutput::ResponseFrame(frame) = out {
            framed
                .write_all(frame)
                .map_err(|e| DomainError::network("rdp", format!("发送响应帧失败: {e}"), true))?;
        }
    }
    Ok(())
}

// ─── 辅助 ───────────────────────────────────────────────────────────────

/// 从 DER 证书提取 SubjectPublicKeyInfo BIT STRING（CredSSP 服务器公钥绑定）。
fn extract_subject_public_key(cert_der: &[u8]) -> Result<Vec<u8>> {
    use x509_cert::der::Decode as _;
    let cert = x509_cert::Certificate::from_der(cert_der)
        .map_err(|e| DomainError::protocol("rdp", format!("解析服务器证书失败: {e}")))?;
    cert.tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .map(|b| b.to_vec())
        .ok_or_else(|| DomainError::protocol("rdp", "服务器公钥 BIT STRING 未对齐"))
}

/// 密码形态 → sspi 可识别的密码串（NT hash 走 `$NTLM$:` 前缀协议，pass-the-hash）。
/// 无效 hash 必须在连接前报错，避免把 32 位以外的字符串当密码发给服务器。
pub fn sspi_password(secret: &RdpSecret) -> Result<String> {
    match secret {
        RdpSecret::Password(p) => Ok(p.clone()),
        // sspi NTLM 内部识别该前缀并直接使用 32-hex NT hash（不做 MD4 派生）。
        RdpSecret::NtHash(h) => jsh_core::normalize_nt_hash(h)
            .map(|hash| format!("$NTLM$:{hash}"))
            .map_err(|e| DomainError::auth(format!("RDP NT hash 无效: {e}"))),
    }
}

/// 用户名/域拆分：
/// - 显式填写 domain 时优先使用；
/// - 未填 domain 且用户名为 `DOMAIN\user` 时自动拆开（RDP 常见写法）；
/// - `user@domain` 保持 UPN 形式，不拆。
fn split_domain_user(username: &str, domain: Option<String>) -> (String, Option<String>) {
    let domain = domain.filter(|d| !d.trim().is_empty());
    if domain.is_some() {
        // sspi 不接受 "DOMAIN\user" 与显式 domain 共存（MixedFormat），
        // 因此显式域名存在时剥离用户名里的前缀。
        let user = username
            .split_once('\\')
            .filter(|(dom, u)| !dom.trim().is_empty() && !u.trim().is_empty())
            .map(|(_, u)| u)
            .unwrap_or(username);
        return (user.to_string(), domain);
    }
    if let Some((dom, user)) = username.split_once('\\') {
        if !dom.trim().is_empty() && !user.trim().is_empty() {
            return (user.to_string(), Some(dom.to_string()));
        }
    }
    (username.to_string(), None)
}

#[allow(clippy::too_many_arguments)]
fn build_connector_config(
    username: &str,
    secret: RdpSecret,
    domain: Option<String>,
    width: u16,
    height: u16,
    color_depth_bits: u8,
    standard_security: bool,
    client_name: String,
    client_build: u32,
) -> Result<ConnectorConfig> {
    let (username, domain) = split_domain_user(username, domain);
    let password = sspi_password(&secret)?;
    Ok(ConnectorConfig {
        desktop_size: DesktopSize { width, height },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        // 首选 NLA（HYBRID）+ TLS；仅当服务端只支持 PROTOCOL_RDP 时的
        // 第二次尝试才关闭增强安全并启用 Standard security（RC4）。
        enable_tls: !standard_security,
        enable_credssp: !standard_security,
        enable_standard_rdp_security: standard_security,
        credentials: Credentials::UsernamePassword { username, password },
        domain,
        client_build,
        client_name,
        keyboard_type: gcc::KeyboardType(0x0000_0004), // IBM enhanced 101/102
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0x0000_0409, // US English
        connection_type: gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_string(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::empty(),
        platform: MajorPlatformType::WINDOWS,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        enable_audio_capture: false,
        performance_flags: PerformanceFlags::empty(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: egfx_enabled(),
        // 色彩模式（8/16/24/32bpp）：profile.options.color_depth 可配置。
        bitmap: Some(ironrdp_connector::BitmapConfig {
            lossy_compression: true,
            color_depth: u32::from(color_depth_bits.max(16)),
            // Legacy RemoteFX 兜底：EGRAPHICS/EGFX 不可用（老服务器、DVC 被拒）时
            // 服务端仍可用 RemoteFX 降低带宽；空列表会退回纯 RAW 位图。
            codecs: ironrdp_pdu::rdp::capability_sets::client_codecs_capabilities(&[])
                .unwrap_or_else(|_| ironrdp_pdu::rdp::capability_sets::BitmapCodecs(Vec::new())),
        }),
    })
}

/// 输入事件 → fast-path 输入 PDU（鼠标 + 扫描码键盘）。
fn map_input_event(ev: &InputEvent) -> Option<Vec<FastPathInputEvent>> {
    match ev {
        InputEvent::MouseMove { x, y } => Some(vec![FastPathInputEvent::MouseEvent(MousePdu {
            flags: PointerFlags::MOVE,
            number_of_wheel_rotation_units: 0,
            x_position: *x,
            y_position: *y,
        })]),
        InputEvent::MouseButton {
            button,
            pressed,
            x,
            y,
        } => {
            let mut flags = PointerFlags::empty();
            match button {
                0 => flags.insert(PointerFlags::LEFT_BUTTON),
                1 => flags.insert(PointerFlags::MIDDLE_BUTTON_OR_WHEEL),
                2 => flags.insert(PointerFlags::RIGHT_BUTTON),
                _ => return None,
            }
            if *pressed {
                // 严格对齐 IronRDP 官方（ironrdp-input Operation::MouseButtonPressed）：
                // 按下 = DOWN | 按钮位，**不带 MOVE**。某些服务端把带 MOVE 的按钮事件
                // 当作纯移动处理，导致点击无效。
                flags.insert(PointerFlags::DOWN);
            } else {
                // 松开 = 仅按钮位，不带 DOWN、不带 MOVE（官方 MouseButtonReleased）。
                flags.remove(PointerFlags::DOWN);
                flags.remove(PointerFlags::MOVE);
            }
            Some(vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags,
                number_of_wheel_rotation_units: 0,
                x_position: *x,
                y_position: *y,
            })])
        }
        InputEvent::KeyDown {
            code,
            modifiers: _,
            extended,
        } => {
            // 扩展键（方向键/Home/End/Insert/Delete/NumpadEnter/右 Ctrl 等）
            // 与主区或小键盘同码，必须置 EXTENDED 才能被远端正确识别。
            let flags = if *extended {
                KeyboardFlags::EXTENDED
            } else {
                KeyboardFlags::empty()
            };
            Some(vec![FastPathInputEvent::KeyboardEvent(flags, *code as u8)])
        }
        InputEvent::KeyUp {
            code,
            modifiers: _,
            extended,
        } => {
            let flags = if *extended {
                KeyboardFlags::RELEASE | KeyboardFlags::EXTENDED
            } else {
                KeyboardFlags::RELEASE
            };
            Some(vec![FastPathInputEvent::KeyboardEvent(flags, *code as u8)])
        }
        InputEvent::Clipboard(_) => None,
        // 文件剪贴板走 RdpInput::ClipboardFiles（需要读文件元数据），不进这里。
        InputEvent::ClipboardFiles(_) => None,
    }
}

/// 把 fast-path 输入事件转换成 slow-path `InputEventPdu` 的事件列表。
///
/// - 鼠标事件：`MousePdu` 是两种路径共用的结构，直接复用（含 DOWN/按钮位）。
/// - 键盘事件：fast-path 的 5-bit 标志（RELEASE/EXTENDED/EXTENDED1）需要映射到
///   slow-path `scan_code::KeyboardFlags`（u16，位布局完全不同），并补齐
///   DOWN/RELEASE 语义：fast-path 以「无 RELEASE 位」表示按下，slow-path
///   必须显式置 DOWN 才是按键按下。
/// - 其余 fast-path 专有事件（Unicode / MouseEx / QoE / Sync）当前输入映射
///   不会产生，这里忽略以免静默构造非法 slow-path PDU。
fn fastpath_events_to_slowpath_events(events: &[FastPathInputEvent]) -> Vec<PduInputEvent> {
    events
        .iter()
        .filter_map(|event| match *event {
            FastPathInputEvent::MouseEvent(pdu) => Some(PduInputEvent::Mouse(pdu)),
            FastPathInputEvent::KeyboardEvent(flags, code) => {
                let mut slow_flags = SlowPathKeyboardFlags::empty();
                if flags.contains(KeyboardFlags::RELEASE) {
                    slow_flags.insert(SlowPathKeyboardFlags::RELEASE);
                } else {
                    // fast-path 无 RELEASE 位 = 按下；slow-path 必须显式置 DOWN。
                    slow_flags.insert(SlowPathKeyboardFlags::DOWN);
                }
                if flags.contains(KeyboardFlags::EXTENDED) {
                    slow_flags.insert(SlowPathKeyboardFlags::EXTENDED);
                }
                if flags.contains(KeyboardFlags::EXTENDED1) {
                    slow_flags.insert(SlowPathKeyboardFlags::EXTENDED_1);
                }
                Some(PduInputEvent::ScanCode(ScanCodePdu {
                    flags: slow_flags,
                    key_code: u16::from(code),
                }))
            }
            _ => None,
        })
        .collect()
}

/// 将输入事件编码为 slow-path `ShareDataPdu::Input`，做安全封装后包成响应帧。
///
/// 复用 `ActiveStage::encode_static`（会填入协商的 share_id / MCS 通道）
/// 与 `ActiveStage::secure_outgoing_frame`（Standard RDP Security 的 RC4/MAC），
/// 编码出的 TPKT 帧交给既有 `write_response_frames` 写出，与 fast-path 分支对称。
fn send_slowpath_input(
    active_stage: &ActiveStage,
    events: &[FastPathInputEvent],
) -> Result<Vec<ActiveStageOutput>> {
    let pdu_events = fastpath_events_to_slowpath_events(events);
    if pdu_events.is_empty() {
        return Ok(Vec::new());
    }
    let mut buf = WriteBuf::new();
    active_stage
        .encode_static(&mut buf, ShareDataPdu::Input(InputEventPdu(pdu_events)))
        .map_err(|e| DomainError::protocol("rdp", format!("slow-path 输入编码失败: {e}")))?;
    let frame = active_stage
        .secure_outgoing_frame(buf.into_inner())
        .map_err(|e| DomainError::protocol("rdp", format!("slow-path 输入安全封装失败: {e}")))?;
    Ok(vec![ActiveStageOutput::ResponseFrame(frame)])
}

/// Kerberos NLA 的 HTTP 客户端占位：NTLM 路径不使用；若服务器强制 Kerberos 会得到明确错误。
struct NoopNetworkClient;

impl ironrdp_connector::sspi::network_client::NetworkClient for NoopNetworkClient {
    fn send(
        &self,
        request: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> std::result::Result<Vec<u8>, ironrdp_connector::sspi::Error> {
        Err(ironrdp_connector::sspi::Error::new(
            ironrdp_connector::sspi::ErrorKind::UnsupportedFunction,
            format!("Kerberos 网络请求不可用: {}", request.url),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nt_hash_is_normalized_and_prefixed() {
        let expected = "32ed87bdb5fdc5e9cba88547376818d4";
        // 大写 + $NTLM$ 前缀 + 空格都应被归一成 sspi 协议串。
        let got = sspi_password(&RdpSecret::NtHash(
            "$NTLM$:32ED87BD B5FDC5E9 CBA88547 376818D4".into(),
        ))
        .unwrap();
        assert_eq!(got, format!("$NTLM$:{expected}"));

        // 长度/字符错误必须在连接前拒绝，不能静默当密码发送。
        assert!(sspi_password(&RdpSecret::NtHash("deadbeef".into())).is_err());
        assert!(sspi_password(&RdpSecret::NtHash("zz".repeat(16))).is_err());
    }

    #[test]
    fn standard_security_config_switches_off_enhanced_security() {
        let standard = build_connector_config(
            "user",
            RdpSecret::Password("pw".into()),
            None,
            1024,
            768,
            32,
            true,
            "TESTCLIENT".into(),
            0x1F08,
        )
        .unwrap();
        assert!(standard.enable_standard_rdp_security);
        assert!(!standard.enable_tls);
        assert!(!standard.enable_credssp);

        let enhanced = build_connector_config(
            "user",
            RdpSecret::Password("pw".into()),
            None,
            1024,
            768,
            32,
            false,
            "TESTCLIENT".into(),
            0x1F08,
        )
        .unwrap();
        assert!(!enhanced.enable_standard_rdp_security);
        assert!(enhanced.enable_tls);
        assert!(enhanced.enable_credssp);
    }

    #[test]
    fn standard_only_errors_require_explicit_opt_in() {
        let specific = DomainError::protocol(
            "rdp",
            "连接发起阶段失败: server only supports Standard RDP Security",
        );
        assert!(looks_like_standard_security_only(&specific));
        // 未显式 opt-in 时即使错误明确也不得自动降级。
        assert!(!should_retry_standard_security(false, &specific));
        assert!(should_retry_standard_security(true, &specific));

        // 通用「连接发起阶段失败」绝不能触发降级（即使 opt-in）。
        let generic = DomainError::protocol("rdp", "连接发起阶段失败: connection reset by peer");
        assert!(!looks_like_standard_security_only(&generic));
        assert!(!should_retry_standard_security(false, &generic));
        assert!(!should_retry_standard_security(true, &generic));

        assert!(!looks_like_standard_security_only(&DomainError::network(
            "rdp",
            "connection refused",
            true
        )));
    }

    #[test]
    fn tls_min_protocol_maps_all_versions_independently_of_cert_policy() {
        assert!(matches!(
            resolve_tls_min_protocol(RdpTlsMinVersion::Tls10),
            native_tls::Protocol::Tlsv10
        ));
        assert!(matches!(
            resolve_tls_min_protocol(RdpTlsMinVersion::Tls11),
            native_tls::Protocol::Tlsv11
        ));
        assert!(matches!(
            resolve_tls_min_protocol(RdpTlsMinVersion::Tls12),
            native_tls::Protocol::Tlsv12
        ));
        assert!(matches!(
            resolve_tls_min_protocol(RdpTlsMinVersion::Tls13),
            native_tls::Protocol::Tlsv13
        ));
        // 默认选项：严格证书 + TLS 1.2。
        let defaults = RdpConnectOptions::default();
        assert_eq!(defaults.tls_cert_policy, RdpTlsCertPolicy::SystemRoots);
        assert_eq!(defaults.min_tls_version, RdpTlsMinVersion::Tls12);
    }

    #[test]
    fn tls_handshake_error_mentions_profile_options_and_env() {
        let strict = RdpConnectOptions::default();
        let msg = tls_handshake_error_message("10.0.0.5", &strict, "certificate verify failed");
        assert!(msg.contains("TLS 握手失败"), "{msg}");
        assert!(msg.contains("rdp_tls_cert_policy=acceptInvalid"), "{msg}");
        assert!(msg.contains("JSH_RDP_ALLOW_INSECURE_TLS=1"), "{msg}");
        assert!(msg.contains("rdp_tls_min=1.0"), "{msg}");
        assert!(msg.contains("RDP_TLS_MIN=1.0"), "{msg}");

        let insecure = RdpConnectOptions {
            tls_cert_policy: RdpTlsCertPolicy::AcceptInvalid,
            min_tls_version: RdpTlsMinVersion::Tls10,
            ..RdpConnectOptions::default()
        };
        let msg = tls_handshake_error_message("10.0.0.5", &insecure, "protocol version");
        assert!(msg.contains("acceptInvalid"), "{msg}");
        assert!(msg.contains("当前已允许 TLS 1.0/1.1"), "{msg}");
    }

    #[test]
    fn standard_security_error_hint_mentions_profile_option_and_env() {
        let err = DomainError::protocol(
            "rdp",
            "连接发起阶段失败: server only supports Standard RDP Security",
        );
        let msg = standard_security_error_message(&err);
        assert!(msg.contains("rdp_allow_standard_security=true"), "{msg}");
        assert!(msg.contains("JSH_RDP_ALLOW_STANDARD_SECURITY=1"), "{msg}");
    }

    #[tokio::test]
    async fn reactivation_watch_reports_cancel_close_and_timeout() {
        let (_tx, rx) = mpsc::channel(8);
        let bridge = InputBridge::start(rx);

        // 超时（零超时立即触发）。
        let watch = ReactivationWatch::new(Duration::ZERO, &bridge, None);
        assert_eq!(watch.check(), Some(ReactivationAbort::TimedOut));

        // 取消令牌优先于超时。
        let token = RdpCancelToken::new();
        token.cancel();
        let watch = ReactivationWatch::new(Duration::from_secs(30), &bridge, Some(&token));
        assert_eq!(watch.check(), Some(ReactivationAbort::Cancelled));

        // 输入桥 Close 标记。
        let (tx, rx) = mpsc::channel(8);
        let mut bridge = InputBridge::start(rx);
        tx.send(RdpInput::Close).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !bridge.close_requested() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(bridge.close_requested(), "Close 应设置可靠关闭标记");
        let watch = ReactivationWatch::new(Duration::from_secs(30), &bridge, None);
        assert_eq!(watch.check(), Some(ReactivationAbort::CloseRequested));
        assert!(bridge.stop());
    }

    #[tokio::test]
    async fn reactivation_watch_within_deadline_is_not_aborted() {
        let (_tx, rx) = mpsc::channel(8);
        let bridge = InputBridge::start(rx);
        let watch = ReactivationWatch::new(Duration::from_secs(30), &bridge, None);
        assert_eq!(watch.check(), None);
    }

    #[tokio::test]
    async fn input_bridge_forwards_inputs_and_shutdown_joins_worker() {
        let (tx, rx) = mpsc::channel(8);
        let mut bridge = InputBridge::start(rx);

        tx.send(RdpInput::Input(InputEvent::MouseMove { x: 1, y: 2 }))
            .await
            .unwrap();
        let mut received = false;
        for _ in 0..100 {
            if bridge.pop().is_some() {
                received = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(received, "输入应被转发到共享队列");

        assert!(bridge.stop(), "工作线程应被 join");
        assert!(bridge.stop(), "stop 应幂等");
    }

    #[tokio::test]
    async fn input_bridge_shutdown_sentinel_exits_without_queueing() {
        let (_tx, rx) = mpsc::channel(8);
        let mut bridge = InputBridge::start(rx);
        bridge.shutdown_tx.send(RdpInput::Shutdown).unwrap();
        assert!(bridge.stop());
        assert!(bridge.pop().is_none(), "Shutdown 不应进入会话队列");
    }

    #[test]
    fn emit_rects_merges_adjacent_and_keeps_pending_when_full() {
        let image = DecodedImage::new(PixelFormat::RgbA32, 8, 8);
        let (tx, mut rx) = mpsc::channel(4);
        let mut pending = None;
        let a = InclusiveRectangle {
            left: 0,
            top: 0,
            right: 3,
            bottom: 3,
        };
        let b = InclusiveRectangle {
            left: 4,
            top: 0,
            right: 7,
            bottom: 3,
        };
        // 相邻矩形：并集面积 = 各矩形之和 → 合并成一条事件。
        emit_rects(&tx, &image, &[a, b], &mut pending);
        assert!(pending.is_none());
        match rx.try_recv().expect("应收到合并帧") {
            RdpEvent::Frame { rect, .. } => assert_eq!(rect, (0, 0, 8, 4)),
            other => panic!("期望帧事件: {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "相邻矩形应只发一条事件");

        // 分散矩形：并集面积远大于各矩形面积和 → 逐个发送，避免整屏重绘。
        let c = InclusiveRectangle {
            left: 0,
            top: 4,
            right: 1,
            bottom: 5,
        };
        let d = InclusiveRectangle {
            left: 6,
            top: 6,
            right: 7,
            bottom: 7,
        };
        emit_rects(&tx, &image, &[c, d], &mut pending);
        assert!(matches!(
            rx.try_recv(),
            Ok(RdpEvent::Frame {
                rect: (0, 4, 2, 2),
                ..
            })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(RdpEvent::Frame {
                rect: (6, 6, 2, 2),
                ..
            })
        ));

        // 队列满：未能送出的区域并入 pending，队列有空位后从 image 补发。
        let (tx1, mut rx1) = mpsc::channel(1);
        let e = InclusiveRectangle {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        let f = InclusiveRectangle {
            left: 6,
            top: 6,
            right: 7,
            bottom: 7,
        };
        assert!(try_emit_frame(&tx1, &image, &e));
        let mut pending = None;
        emit_rects(&tx1, &image, &[e, f], &mut pending);
        let p = pending.expect("队列满时必须保留脏区");
        assert_eq!((p.left, p.top, p.right, p.bottom), (0, 0, 7, 7));
        assert!(rx1.try_recv().is_ok());
        assert!(try_emit_frame(&tx1, &image, &p), "队列有空位后应能补发");
    }

    #[test]
    fn pack_rows_drops_row_gaps() {
        // 两行、每行 4 字节有效数据，行距 8：应只保留有效列。
        let src = [1u8, 2, 3, 4, 90, 91, 92, 93, 5, 6, 7, 8, 94, 95, 96, 97];
        assert_eq!(pack_rows(&src, 8, 4, 2), vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn pack_rect_shrinks_small_dirty_rect() {
        // 1920×1080 全帧行距下，200×100 脏矩形：旧切片 743.3 KiB → 紧排 78.1 KiB。
        let image = DecodedImage::new(PixelFormat::RgbA32, 1920, 1080);
        let rect = InclusiveRectangle {
            left: 100,
            top: 50,
            right: 299,
            bottom: 149,
        };
        let old_len = image.data_for_rect(&rect).len();
        let packed = pack_rect(&image, &rect);
        assert_eq!(packed.len(), 200 * 100 * 4);
        assert_eq!(old_len, 99 * 1920 * 4 + 200 * 4);
        assert!(old_len > packed.len() * 9, "旧路径应携带约 9.5 倍无效字节");
    }

    #[test]
    fn domain_can_be_split_from_username() {
        assert_eq!(
            split_domain_user(r"CORP\alice", None),
            ("alice".to_string(), Some("CORP".to_string()))
        );
        // 显式域名优先，并剥离用户名内嵌的 DOMAIN\，避免 sspi MixedFormat。
        assert_eq!(
            split_domain_user(r"CORP\alice", Some("OTHER".to_string())),
            ("alice".to_string(), Some("OTHER".to_string()))
        );
        // UPN 保持原样，交给 NTLM 处理。
        assert_eq!(
            split_domain_user("alice@corp.local", None),
            ("alice@corp.local".to_string(), None)
        );
        assert_eq!(
            split_domain_user("alice", Some("  ".to_string())),
            ("alice".to_string(), None)
        );
    }

    #[test]
    fn map_mouse_button_down_sets_down_and_release_clears_it() {
        let down = map_input_event(&InputEvent::MouseButton {
            button: 0,
            pressed: true,
            x: 12,
            y: 34,
        })
        .expect("鼠标按下应产生 fast-path 事件");
        let FastPathInputEvent::MouseEvent(pdu) = down[0] else {
            panic!("期望鼠标事件");
        };
        assert!(pdu.flags.contains(PointerFlags::LEFT_BUTTON));
        assert!(
            !pdu.flags.contains(PointerFlags::MOVE),
            "按钮事件不带 MOVE（仅 MouseMove 携带），严格对齐 ironrdp-input 官方编码"
        );
        assert!(
            pdu.flags.contains(PointerFlags::DOWN),
            "按下必须置 DOWN (0x8000)，否则远端认为按钮永远抬起"
        );
        assert_eq!((pdu.x_position, pdu.y_position), (12, 34));

        let up = map_input_event(&InputEvent::MouseButton {
            button: 0,
            pressed: false,
            x: 12,
            y: 34,
        })
        .unwrap();
        let FastPathInputEvent::MouseEvent(pdu) = up[0] else {
            panic!("期望鼠标事件");
        };
        assert!(!pdu.flags.contains(PointerFlags::DOWN), "松开绝不能带 DOWN");
        assert!(pdu.flags.contains(PointerFlags::LEFT_BUTTON));
        assert!(
            !pdu.flags.contains(PointerFlags::MOVE),
            "松开按钮不带 MOVE，严格对齐 ironrdp-input 官方编码"
        );

        // 右键同样遵循 DOWN/释放语义。
        let right = map_input_event(&InputEvent::MouseButton {
            button: 2,
            pressed: true,
            x: 1,
            y: 2,
        })
        .unwrap();
        let FastPathInputEvent::MouseEvent(pdu) = right[0] else {
            panic!("期望鼠标事件");
        };
        assert!(pdu.flags.contains(PointerFlags::RIGHT_BUTTON));
        assert!(pdu.flags.contains(PointerFlags::DOWN));
    }

    #[test]
    fn map_keyboard_extended_flag_propagates_to_flags() {
        // 方向键 0x48 与小键盘 8 同码，必须靠 EXTENDED(0x02) 区分。
        let ext_down = map_input_event(&InputEvent::KeyDown {
            code: 0x48,
            modifiers: 0,
            extended: true,
        })
        .unwrap();
        let FastPathInputEvent::KeyboardEvent(flags, code) = ext_down[0] else {
            panic!("期望键盘事件");
        };
        assert_eq!(flags, KeyboardFlags::EXTENDED);
        assert_eq!(code, 0x48);

        let ext_up = map_input_event(&InputEvent::KeyUp {
            code: 0x48,
            modifiers: 0,
            extended: true,
        })
        .unwrap();
        let FastPathInputEvent::KeyboardEvent(flags, code) = ext_up[0] else {
            panic!("期望键盘事件");
        };
        assert_eq!(flags, KeyboardFlags::RELEASE | KeyboardFlags::EXTENDED);
        assert_eq!(code, 0x48);

        // 普通键保持旧行为：按下无标志，松开仅 RELEASE。
        let plain_down = map_input_event(&InputEvent::KeyDown {
            code: 0x1e,
            modifiers: 0,
            extended: false,
        })
        .unwrap();
        let FastPathInputEvent::KeyboardEvent(flags, code) = plain_down[0] else {
            panic!("期望键盘事件");
        };
        assert_eq!(flags, KeyboardFlags::empty());
        assert_eq!(code, 0x1e);

        let plain_up = map_input_event(&InputEvent::KeyUp {
            code: 0x1e,
            modifiers: 0,
            extended: false,
        })
        .unwrap();
        let FastPathInputEvent::KeyboardEvent(flags, _) = plain_up[0] else {
            panic!("期望键盘事件");
        };
        assert_eq!(flags, KeyboardFlags::RELEASE);
    }

    #[test]
    fn fastpath_mouse_event_converts_to_slowpath_mouse_preserving_flags() {
        let mouse = MousePdu {
            flags: PointerFlags::LEFT_BUTTON | PointerFlags::DOWN,
            number_of_wheel_rotation_units: 0,
            x_position: 123,
            y_position: 456,
        };
        let events = fastpath_events_to_slowpath_events(&[FastPathInputEvent::MouseEvent(mouse)]);
        assert_eq!(events.len(), 1, "鼠标事件应一对一直通转换");
        let PduInputEvent::Mouse(converted) = events[0] else {
            panic!("期望 slow-path Mouse 事件");
        };
        assert_eq!(
            converted, mouse,
            "MousePdu 应原样复用（含 DOWN/按钮位/坐标）"
        );
    }

    #[test]
    fn fastpath_keyboard_event_maps_flags_and_down_release() {
        // 普通键按下：fast-path 无 RELEASE 位 → slow-path 必须显式置 DOWN。
        let down = fastpath_events_to_slowpath_events(&[FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::empty(),
            0x1e,
        )]);
        let PduInputEvent::ScanCode(pdu) = &down[0] else {
            panic!("期望 slow-path ScanCode 事件");
        };
        assert_eq!(pdu.flags, SlowPathKeyboardFlags::DOWN);
        assert_eq!(pdu.key_code, 0x1e);

        // 普通键松开：RELEASE 位 → slow-path RELEASE，且不带 DOWN。
        let up = fastpath_events_to_slowpath_events(&[FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::RELEASE,
            0x1e,
        )]);
        let PduInputEvent::ScanCode(pdu) = &up[0] else {
            panic!("期望 slow-path ScanCode 事件");
        };
        assert_eq!(pdu.flags, SlowPathKeyboardFlags::RELEASE);
        assert!(!pdu.flags.contains(SlowPathKeyboardFlags::DOWN));

        // 扩展键（方向键）：EXTENDED 位映射到 slow-path 的 0x0100，按下仍带 DOWN。
        let ext_down = fastpath_events_to_slowpath_events(&[FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::EXTENDED,
            0x48,
        )]);
        let PduInputEvent::ScanCode(pdu) = &ext_down[0] else {
            panic!("期望 slow-path ScanCode 事件");
        };
        assert_eq!(
            pdu.flags,
            SlowPathKeyboardFlags::DOWN | SlowPathKeyboardFlags::EXTENDED
        );

        let ext_up = fastpath_events_to_slowpath_events(&[FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::RELEASE | KeyboardFlags::EXTENDED,
            0x48,
        )]);
        let PduInputEvent::ScanCode(pdu) = &ext_up[0] else {
            panic!("期望 slow-path ScanCode 事件");
        };
        assert_eq!(
            pdu.flags,
            SlowPathKeyboardFlags::RELEASE | SlowPathKeyboardFlags::EXTENDED
        );

        // EXTENDED1 位映射到 slow-path 的 EXTENDED_1。
        let ext1 = fastpath_events_to_slowpath_events(&[FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::EXTENDED1,
            0x1d,
        )]);
        let PduInputEvent::ScanCode(pdu) = &ext1[0] else {
            panic!("期望 slow-path ScanCode 事件");
        };
        assert!(pdu.flags.contains(SlowPathKeyboardFlags::EXTENDED_1));
        assert!(pdu.flags.contains(SlowPathKeyboardFlags::DOWN));
    }

    #[test]
    fn fastpath_only_events_are_dropped_in_slowpath_conversion() {
        // QoE 时间戳是 fast-path 专有事件，slow-path 无对应变体，应被过滤。
        let events = fastpath_events_to_slowpath_events(&[
            FastPathInputEvent::QoeEvent(42),
            FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::MOVE,
                number_of_wheel_rotation_units: 0,
                x_position: 7,
                y_position: 8,
            }),
        ]);
        assert_eq!(events.len(), 1, "仅保留可转换的事件");
        assert!(matches!(events[0], PduInputEvent::Mouse(_)));
    }

    #[test]
    fn slowpath_input_pdu_encodes_into_tpkt_frame() {
        // 纯编码检查（不需要 ActiveStage）：InputEventPdu 作为 ShareDataPdu::Input
        // 编码出的帧应以 TPKT 版本字节 0x03 开头，才能被 secure_outgoing_frame
        // 识别为 slow-path 并走 MCS 用户数据封装。
        use ironrdp_pdu::rdp::headers::encode_share_data;
        let events = fastpath_events_to_slowpath_events(&[FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::empty(),
            0x1e,
        )]);
        let mut buf = WriteBuf::new();
        // MCS PER 编码要求 initiator/channel id >= BASE_CHANNEL_ID(1001)，用真实取值。
        let written = encode_share_data(
            1003,
            1003,
            3,
            ShareDataPdu::Input(InputEventPdu(events)),
            &mut buf,
        )
        .expect("slow-path Input PDU 编码应成功");
        assert!(written > 0);
        assert_eq!(buf.into_inner()[0], 0x03, "帧首字节应为 TPKT 版本 0x03");
    }
    #[test]
    fn union_rect_covers_both_rectangles() {
        let a = InclusiveRectangle {
            left: 4,
            top: 8,
            right: 20,
            bottom: 30,
        };
        let b = InclusiveRectangle {
            left: 1,
            top: 25,
            right: 10,
            bottom: 40,
        };
        let u = union_rect(&a, &b);
        assert_eq!((u.left, u.top, u.right, u.bottom), (1, 8, 20, 40));
    }
}
