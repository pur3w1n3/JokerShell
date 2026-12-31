//! RDP 键盘 + 剪贴板双向真机验证（默认忽略）。
//!
//! 真实操作：连接 Win7 虚拟机 → 合成远端画面并等到桌面真正出现 →
//! 鼠标点「开始」→ 键盘输入 `notepad` 回车 → 把本地剪贴板文本送入远端 →
//! Ctrl+V 粘贴 → Ctrl+A/Ctrl+C 复制回来，验证本地收到与粘贴内容一致的
//! ClipboardText 事件（本地 → 远端 → 本地闭环）。全程只操作虚拟机，不碰本机鼠标。
//!
//! 环境变量：RDP_HOST / RDP_PORT / RDP_USER / RDP_PASS / RDP_DOMAIN
//! 可选：RDP_TLS_MIN（Win7 需显式 1.0）、RDP_STRICT_TLS=1（严格校验证书；
//! 默认真机测试显式启用接受自签名证书选项）、RDP_ALLOW_STANDARD_SECURITY=1。
//! 测试通过 per-connection `RdpConnectOptions` 显式开启远端剪贴板文件接收
//! （`clipboard.allow_remote_files = true`），不再依赖 `JSH_RDP_ALLOW_REMOTE_CLIPBOARD_FILES`。
//! 运行：cargo test -p jsh-rdp --test clipboard_live -- --ignored --nocapture

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsh_core::InputEvent;
use jsh_rdp::client::{run_client_with_options, RdpClientParams, RdpEvent, RdpInput, RdpSecret};
use jsh_rdp::{RdpConnectOptions, RdpTlsCertPolicy, RdpTlsMinVersion};
use jsh_smb::{SmbSecret, SmbSession, SmbTarget};
use tokio::sync::mpsc;

const W: usize = 1024;
const H: usize = 768;

/// 必填环境变量：缺失或空白时打印 SKIP 并返回 None（真机信息不写入仓库）。
fn env_required(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => {
            eprintln!("SKIP: 需要设置环境变量 {key}（真机信息不写入仓库）");
            None
        }
    }
}

/// 可选环境变量：缺失或空白返回 None。
fn env_optional(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn env_flag(key: &str) -> bool {
    std::env::var(key)
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
}

/// 真机剪贴板测试选项：显式允许远端文件剪贴板（本测试核心目标），并默认
/// 接受自签名测试机证书（`RDP_STRICT_TLS=1` 可恢复严格校验）。
fn live_options() -> RdpConnectOptions {
    let mut options = RdpConnectOptions::default();
    if !env_flag("RDP_STRICT_TLS") {
        options.tls_cert_policy = RdpTlsCertPolicy::AcceptInvalid;
    }
    if let Some(min) = env_optional("RDP_TLS_MIN").and_then(|v| RdpTlsMinVersion::parse(&v)) {
        options.min_tls_version = min;
    }
    if env_flag("RDP_ALLOW_STANDARD_SECURITY") {
        options.allow_standard_security_fallback = true;
    }
    options.clipboard.allow_remote_files = true;
    options
}

#[derive(Default)]
struct Screen {
    canvas: Vec<u8>,
    /// 已收到帧的最低像素行（会话分辨率可能小于 768）。
    bottom: usize,
    frames: usize,
    /// 是否已收到至少 320x240 的“像样”图形帧（不是连接初期的纯黑小帧）。
    big_frame: bool,
    clipboard: Option<String>,
    /// 远端文件剪贴板落地目录（FilesReceived）。
    files: Option<String>,
    terminated: Option<String>,
}

impl Screen {
    fn new() -> Self {
        Self {
            canvas: vec![0u8; W * H * 4],
            ..Default::default()
        }
    }
}

type Shared = Arc<Mutex<Screen>>;

fn blit(canvas: &mut [u8], rect: (u16, u16, u16, u16), stride: u16, rgba: &[u8]) {
    for row in 0..rect.3 as usize {
        let src = row * stride as usize;
        let dst = ((rect.1 as usize + row) * W + rect.0 as usize) * 4;
        let n = rect.2 as usize * 4;
        if src + n <= rgba.len() && dst + n <= canvas.len() {
            canvas[dst..dst + n].copy_from_slice(&rgba[src..src + n]);
        }
    }
}

fn snapshot(s: &Shared) -> Vec<u8> {
    s.lock().unwrap().canvas.clone()
}

fn changed(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).filter(|(x, y)| x != y).count()
}

/// 桌面是否已出现：任务栏左下角应是深色条（登录欢迎屏那里是亮色壁纸）。
fn desktop_visible(s: &Shared) -> bool {
    let g = s.lock().unwrap();
    if g.bottom < 200 {
        return false;
    }
    let y0 = g.bottom.saturating_sub(14);
    let mut sum = 0u64;
    let mut n = 0u64;
    for y in y0..g.bottom.saturating_sub(2) {
        for x in (120..320).step_by(4) {
            let i = (y * W + x) * 4;
            sum += g.canvas[i] as u64 + g.canvas[i + 1] as u64 + g.canvas[i + 2] as u64;
            n += 3;
        }
    }
    sum / n.max(1) < 80
}

fn dump_canvas(s: &Shared, tag: &str) {
    if std::env::var_os("RDP_DUMP_FRAME").is_none() {
        return;
    }
    let path = std::env::temp_dir().join(format!("rdp_clip_{tag}.raw"));
    let _ = std::fs::write(&path, snapshot(s));
    println!("[clipboard] 已存画布 {}", path.display());
}

async fn tap(input: &mpsc::Sender<RdpInput>, code: u32, extended: bool) {
    input
        .send(RdpInput::Input(InputEvent::KeyDown {
            code,
            modifiers: 0,
            extended,
        }))
        .await
        .expect("输入通道关闭");
    input
        .send(RdpInput::Input(InputEvent::KeyUp {
            code,
            modifiers: 0,
            extended,
        }))
        .await
        .expect("输入通道关闭");
    tokio::time::sleep(Duration::from_millis(70)).await;
}

async fn combo(input: &mpsc::Sender<RdpInput>, modifier: u32, code: u32) {
    input
        .send(RdpInput::Input(InputEvent::KeyDown {
            code: modifier,
            modifiers: 0,
            extended: false,
        }))
        .await
        .expect("输入通道关闭");
    tap(input, code, false).await;
    input
        .send(RdpInput::Input(InputEvent::KeyUp {
            code: modifier,
            modifiers: 0,
            extended: false,
        }))
        .await
        .expect("输入通道关闭");
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// Win 组合键（Win 是扩展键 E0 前缀，物理按住再按目标键）。
async fn win_combo(input: &mpsc::Sender<RdpInput>, code: u32) {
    input
        .send(RdpInput::Input(InputEvent::KeyDown {
            code: 0x5b,
            modifiers: 0,
            extended: true,
        }))
        .await
        .expect("输入通道关闭");
    tap(input, code, false).await;
    input
        .send(RdpInput::Input(InputEvent::KeyUp {
            code: 0x5b,
            modifiers: 0,
            extended: true,
        }))
        .await
        .expect("输入通道关闭");
    tokio::time::sleep(Duration::from_millis(120)).await;
}

/// Ctrl+Esc 打开开始菜单 → 输入 "cmd" 回车 → 等到命令窗口出现。
/// 不用 Win+R：部分会话里 Win 组合键不生效，输入会落到前台其它窗口（如 IE）。
async fn open_cmd(input: &mpsc::Sender<RdpInput>, screen: &Shared) -> Result<(), String> {
    for _ in 0..3 {
        let before = snapshot(screen);
        input
            .send(RdpInput::Input(InputEvent::KeyDown {
                code: 0x1d,
                modifiers: 0,
                extended: false,
            }))
            .await
            .map_err(|e| format!("输入通道关闭: {e}"))?;
        tap(input, 0x01, false).await; // Esc
        input
            .send(RdpInput::Input(InputEvent::KeyUp {
                code: 0x1d,
                modifiers: 0,
                extended: false,
            }))
            .await
            .map_err(|e| format!("输入通道关闭: {e}"))?;
        tokio::time::sleep(Duration::from_millis(900)).await;
        type_text(input, "cmd").await;
        tap(input, 0x1c, false).await; // Enter
        tokio::time::sleep(Duration::from_millis(1500)).await;
        if changed(&before, &snapshot(screen)) > 5000 {
            return Ok(());
        }
    }
    Err("无法打开命令提示符（Ctrl+Esc → cmd → Enter 未生效）".into())
}

/// 字符 →（Set-1 扫描码，是否需要 Shift）。覆盖美式键盘全部可打印 ASCII。
fn key_for(c: char) -> Option<(u32, bool)> {
    let (code, shift) = match c {
        'a' | 'A' => (0x1e, false),
        'b' | 'B' => (0x30, false),
        'c' | 'C' => (0x2e, false),
        'd' | 'D' => (0x20, false),
        'e' | 'E' => (0x12, false),
        'f' | 'F' => (0x21, false),
        'g' | 'G' => (0x22, false),
        'h' | 'H' => (0x23, false),
        'i' | 'I' => (0x17, false),
        'j' | 'J' => (0x24, false),
        'k' | 'K' => (0x25, false),
        'l' | 'L' => (0x26, false),
        'm' | 'M' => (0x32, false),
        'n' | 'N' => (0x31, false),
        'o' | 'O' => (0x18, false),
        'p' | 'P' => (0x19, false),
        'q' | 'Q' => (0x10, false),
        'r' | 'R' => (0x13, false),
        's' | 'S' => (0x1f, false),
        't' | 'T' => (0x14, false),
        'u' | 'U' => (0x16, false),
        'v' | 'V' => (0x2f, false),
        'w' | 'W' => (0x11, false),
        'x' | 'X' => (0x2d, false),
        'y' | 'Y' => (0x15, false),
        'z' | 'Z' => (0x2c, false),
        '0' | ')' => (0x0b, c == ')'),
        '1' | '!' => (0x02, c == '!'),
        '2' | '@' => (0x03, c == '@'),
        '3' | '#' => (0x04, c == '#'),
        '4' | '$' => (0x05, c == '$'),
        '5' | '%' => (0x06, c == '%'),
        '6' | '^' => (0x07, c == '^'),
        '7' | '&' => (0x08, c == '&'),
        '8' | '*' => (0x09, c == '*'),
        '9' | '(' => (0x0a, c == '('),
        '-' | '_' => (0x0c, c == '_'),
        '=' | '+' => (0x0d, c == '+'),
        ' ' => (0x39, false),
        '[' | '{' => (0x1a, c == '{'),
        ']' | '}' => (0x1b, c == '}'),
        '\\' | '|' => (0x2b, c == '|'),
        ';' | ':' => (0x27, c == ':'),
        '\'' | '"' => (0x28, c == '"'),
        ',' | '<' => (0x33, c == '<'),
        '.' | '>' => (0x34, c == '>'),
        '/' | '?' => (0x35, c == '?'),
        '`' | '~' => (0x29, c == '~'),
        _ => return None,
    };
    Some((code, shift))
}

/// 逐字符输入 ASCII 文本（物理按住 Shift 输入大写/符号，与 combo 同一机制）。
async fn type_text(input: &mpsc::Sender<RdpInput>, text: &str) {
    for c in text.chars() {
        let Some((code, shift)) = key_for(c) else {
            continue;
        };
        if shift {
            input
                .send(RdpInput::Input(InputEvent::KeyDown {
                    code: 0x2a,
                    modifiers: 0,
                    extended: false,
                }))
                .await
                .expect("输入通道关闭");
        }
        tap(input, code, false).await;
        if shift {
            input
                .send(RdpInput::Input(InputEvent::KeyUp {
                    code: 0x2a,
                    modifiers: 0,
                    extended: false,
                }))
                .await
                .expect("输入通道关闭");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn rdp_keyboard_and_clipboard_roundtrip() {
    let Some(host) = env_required("RDP_HOST") else {
        return;
    };
    let port: u16 = env_optional("RDP_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3389);
    let Some(user) = env_required("RDP_USER") else {
        return;
    };
    let Some(pass) = env_required("RDP_PASS") else {
        return;
    };
    let domain = env_optional("RDP_DOMAIN");

    // 可选诊断日志：RUST_LOG=debug 时打印 CLIPRDR 全过程（默认静默）。
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    // 固定远端文件落地目录：失败时可直接检查半成品，判断卡在 SIZE 还是 RANGE。
    let drop_dir = std::env::temp_dir().join(format!("jsh-rdp-live-drop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&drop_dir);
    std::env::set_var("JSH_RDP_DROP_DIR", &drop_dir);

    let (event_tx, mut event_rx) = mpsc::channel(1024);
    let (input_tx, input_rx) = mpsc::channel(64);
    let params = RdpClientParams {
        host: host.clone(),
        port,
        username: user.clone(),
        secret: RdpSecret::Password(pass),
        domain,
        width: W as u16,
        height: H as u16,
        color_depth_bits: 16,
        decode_policy: jsh_rdp::gfx::DecodePolicy::Auto,
        share: None,
        input_rx,
        event_tx,
    };
    println!("[clipboard] 连接 {host}:{port} user={user} ...");
    let client =
        tokio::spawn(async move { run_client_with_options(params, live_options()).await });

    // 独立任务持续消费事件：避免事件通道满后客户端停止读输入（互相等待死锁）。
    let screen: Shared = Arc::new(Mutex::new(Screen::new()));
    let screen_task = screen.clone();
    let drain = tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            let mut g = screen_task.lock().unwrap();
            match ev {
                RdpEvent::Frame {
                    rect, stride, rgba, ..
                } => {
                    blit(&mut g.canvas, rect, stride, &rgba);
                    g.bottom = g.bottom.max((rect.1 + rect.3) as usize);
                    g.frames += 1;
                }
                RdpEvent::ClipboardText(text) => g.clipboard = Some(text),
                RdpEvent::FilesReceived { dir } => g.files = Some(dir),
                RdpEvent::Terminated(msg) => {
                    g.terminated = Some(msg);
                    break;
                }
                _ => {}
            }
        }
    });

    // 所有阶段先执行、记录结果；断言放在清理之后，避免 panic 时任务悬挂。
    // 整体加硬超时：输入通道在会话停止消费时会阻塞，不能让测试无限挂起。
    let outcome: Result<String, String> = match tokio::time::timeout(
        Duration::from_secs(300),
        async {
        // 1) 首个图形帧。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
        while screen.lock().unwrap().frames == 0 {
            if let Some(msg) = screen.lock().unwrap().terminated.clone() {
                return Err(format!("会话终止: {msg}"));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("45 秒内未收到图形帧".into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        // 2) 若已有控制台用户登录，会出现「其他用户已登录，是否继续」：Shift+Tab → Enter。
        input_tx
            .send(RdpInput::Input(InputEvent::KeyDown {
                code: 0x2a,
                modifiers: 0,
                extended: false,
            }))
            .await
            .map_err(|e| format!("输入通道关闭: {e}"))?;
        tap(&input_tx, 0x0f, false).await; // Tab
        input_tx
            .send(RdpInput::Input(InputEvent::KeyUp {
                code: 0x2a,
                modifiers: 0,
                extended: false,
            }))
            .await
            .map_err(|e| format!("输入通道关闭: {e}"))?;
        tap(&input_tx, 0x1c, false).await; // Enter

        // 3) 等桌面真正出现（欢迎屏/登录过渡可能要几十秒）。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        while !desktop_visible(&screen) {
            if tokio::time::Instant::now() >= deadline {
                return Err("90 秒内未进入桌面（仍停留在登录/欢迎屏）".into());
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        println!("[clipboard] 桌面已就绪");
        tokio::time::sleep(Duration::from_secs(1)).await;
        // 重连到已有会话时可能有残留窗口（IE/记事本）抢焦点：先显示桌面。
        win_combo(&input_tx, 0x20).await; // Win+D
        tokio::time::sleep(Duration::from_millis(400)).await;

        // 4) 打开 cmd（Ctrl+Esc → cmd），再启动 notepad。
        //    不用 Win+R：部分会话里 Win 组合键不生效，输入会落到前台其它窗口（实测被 IE 截获）。
        open_cmd(&input_tx, &screen).await?;
        let before_typing = snapshot(&screen);
        type_text(&input_tx, "notepad").await;
        tap(&input_tx, 0x1c, false).await; // Enter
        tokio::time::sleep(Duration::from_secs(2)).await;
        let d_notepad = changed(&before_typing, &snapshot(&screen));
        dump_canvas(&screen, "notepad");
        if d_notepad <= 5000 {
            return Err(format!("notepad 未打开（{d_notepad} 个字节差异）"));
        }

        // 6) 剪贴板：本地文本 → notepad 粘贴 → 全选复制回本地。
        let marker = format!("JSHCLIP{}", std::process::id());
        input_tx
            .send(RdpInput::Clipboard(marker.clone()))
            .await
            .map_err(|e| format!("输入通道关闭: {e}"))?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        combo(&input_tx, 0x1d, 0x2f).await; // Ctrl+V
        tokio::time::sleep(Duration::from_millis(800)).await;
        combo(&input_tx, 0x1d, 0x1e).await; // Ctrl+A
        combo(&input_tx, 0x1d, 0x2e).await; // Ctrl+C

        let mut text: Option<String> = None;
        for _ in 0..100 {
            if let Some(t) = screen.lock().unwrap().clipboard.clone() {
                text = Some(t);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let text =
            text.ok_or_else(|| "未收到远端剪贴板文本（本地→远端粘贴或远端→本地复制失败）".to_string())?;
        if !text.contains(&marker) {
            return Err(format!(
                "剪贴板往返内容不一致: 期望包含 {marker:?}，实际 {text:?}"
            ));
        }
        println!("[clipboard] 文本剪贴板往返通过: {text:?}");

        // 7) 远端文件剪贴板：在远端会话里用 PowerShell 放一个 CF_HDROP（活的 owner），
        //    远端应发 CF_HDROP 格式列表 → 我们 Lock + 请求 DROPFILES → SIZE/RANGE → FilesReceived。
        //    先向远端宣告本机文件剪贴板（本地→远端方向已可用）：部分服务端只有在双向
        //    文件剪贴板都协商后才会渲染 CF_HDROP 数据。
        let announce_dir = drop_dir.join("announce");
        std::fs::create_dir_all(&announce_dir).ok();
        let announce_file = announce_dir.join("announce.txt");
        std::fs::write(&announce_file, b"announce").ok();
        input_tx
            .send(RdpInput::ClipboardFiles(vec![announce_file
                .to_string_lossy()
                .into_owned()]))
            .await
            .map_err(|e| format!("输入通道关闭: {e}"))?;
        tokio::time::sleep(Duration::from_secs(2)).await;

        // 同一个 cmd 窗口里先建文件，再用一行 PowerShell 持有 CF_HDROP（活的 owner）。
        open_cmd(&input_tx, &screen).await?;
        type_text(
            &input_tx,
            "mkdir C:\\Users\\Administrator\\jshdrop 2>nul & echo hello> C:\\Users\\Administrator\\jshdrop\\a.txt",
        )
        .await;
        tap(&input_tx, 0x1c, false).await; // Enter
        tokio::time::sleep(Duration::from_secs(1)).await;
        type_text(
            &input_tx,
            "powershell -sta -command \"Add-Type -AssemblyName System.Windows.Forms;$f=New-Object System.Collections.Specialized.StringCollection;$f.Add('C:\\Users\\Administrator\\jshdrop\\a.txt');[System.Windows.Forms.Clipboard]::SetFileDropList($f);Start-Sleep 120\"",
        )
        .await;
        tap(&input_tx, 0x1c, false).await; // Enter
        println!("[clipboard] 已在远端会话设置 CF_HDROP（活的 owner）");
        dump_canvas(&screen, "explorer");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(dir) = screen.lock().unwrap().files.clone() {
                let names: Vec<String> = std::fs::read_dir(&dir)
                    .map(|it| {
                        it.flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                if names.is_empty() {
                    return Err(format!("文件剪贴板已上报但目录为空: {dir}"));
                }
                return Ok(format!(
                    "键盘+文本剪贴板+远端文件剪贴板通过（{text:?}；文件 {names:?} → {dir}）"
                ));
            }
            if let Some(msg) = screen.lock().unwrap().terminated.clone() {
                return Err(format!("会话终止: {msg}"));
            }
            if tokio::time::Instant::now() >= deadline {
                let leftovers: Vec<String> = std::fs::read_dir(&drop_dir)
                    .map(|it| {
                        it.flatten()
                            .map(|e| e.path().to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                return Err(format!(
                    "120 秒内未收到 FilesReceived；落地目录内容: {leftovers:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    },
    )
    .await
    {
        Ok(r) => r,
        Err(_) => Err("整体超时（300 秒）：卡在输入发送 / 文件传输 / 事件等待".into()),
    };

    // 清理：关闭输入通道（会话已停止消费时不能无限等待）、停止事件任务，再断言。
    let _ = tokio::time::timeout(Duration::from_secs(3), input_tx.send(RdpInput::Close)).await;
    drain.abort();
    let _ = tokio::time::timeout(Duration::from_secs(3), client).await;
    // 诊断型 ignored 测试：RDP 阻塞线程可能因会话未正常关闭而持续存活，
    // Tokio Runtime 析构会无限等待阻塞任务。显式结束进程，避免整个测试挂死。
    match outcome {
        Ok(msg) => {
            println!("RDP: {msg}");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("RDP FAILED: {e}");
            std::process::exit(101);
        }
    }
}

// ─── Win2012：Explorer 文件剪贴板「远端 → 本机」真机验证 ─────────────────

/// 远端 C$ 上的测试文件（SMB 校验/清理用，避免依赖远端会话里的任何状态）。
async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// 真机测试的远端文件系统（SMB C$）：校验合成按键是否真的进入远端会话、并清理测试文件。
struct RemoteFs {
    session: SmbSession,
}

impl RemoteFs {
    async fn connect(host: &str, user: &str, pass: &str) -> Result<Self, String> {
        let target = SmbTarget {
            host: host.to_string(),
            port: 445,
            domain: String::new(),
            username: user.to_string(),
            secret: SmbSecret::Password(pass.to_string()),
        };
        let session = tokio::time::timeout(Duration::from_secs(30), SmbSession::connect(&target))
            .await
            .map_err(|_| "SMB 连接超时".to_string())?
            .map_err(|e| format!("SMB 连接失败: {e}"))?;
        Ok(Self { session })
    }

    async fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        // smb2 只把 `/` 当分隔符（`\` 是文件名字符），路径必须规范化。
        let path = jsh_smb::normalize_share_path(path);
        // 用流式下载而不是 read_file：复合读一次要整个 MaxReadSize 的 credits，
        // 这台服务器的 credit 窗口较小会直接 CreditStarvation。
        let mut download = self
            .session
            .open_download("C$", &path)
            .await
            .map_err(|e| format!("SMB 打开 C$\\{path} 失败: {e}"))?;
        let mut out = Vec::new();
        while let Some(chunk) = download.next_chunk().await {
            out.extend_from_slice(&chunk.map_err(|e| format!("SMB 读取 C$\\{path} 失败: {e}"))?);
        }
        Ok(out)
    }

    /// 删除远端测试文件；文件不存在是正常情况，不算失败。
    async fn remove(&mut self, path: &str) {
        let path_norm = jsh_smb::normalize_share_path(path);
        if self.read(path).await.is_err() {
            return; // 不存在（或已删）
        }
        if let Err(e) = self.session.delete_file("C$", &path_norm).await {
            eprintln!("[clipboard] 清理远端 C$\\{path_norm}: {e}");
        }
    }
}

/// 等远端文件出现（并可指定期望内容）；超时返回 None（打印最后一次 SMB 错误便于定位）。
async fn wait_remote_file(
    fs: &mut RemoteFs,
    path: &str,
    expected: Option<&[u8]>,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    loop {
        let last = match fs.read(path).await {
            Ok(data) if expected.map_or(true, |e| data == e) => return Some(data),
            Ok(data) => format!("内容尚未就绪（{} 字节）", data.len()),
            Err(e) => e,
        };
        if Instant::now() >= deadline {
            eprintln!("[clipboard] 等待远端文件超时 {path}: {last}");
            return None;
        }
        sleep_ms(300).await;
    }
}

/// 鼠标左键点击（按下 + 松开）。
async fn click(input: &mpsc::Sender<RdpInput>, x: u16, y: u16) {
    for pressed in [true, false] {
        input
            .send(RdpInput::Input(InputEvent::MouseButton {
                button: 0,
                pressed,
                x,
                y,
            }))
            .await
            .expect("输入通道关闭");
    }
    sleep_ms(200).await;
}

/// 「远端 → 本机」文件剪贴板真机验证：
/// 1. 关掉前台窗口，把焦点交回桌面；
/// 2. 本地文件 → 远端桌面 Ctrl+V，SMB 校验内容（证明合成按键确实进入远端会话）；
/// 3. 粘贴后图标处于选中状态，Ctrl+C，断言 CLIPRDR 把文件内容完整传回本机；
/// 4. 回归一次文本剪贴板（Explorer 地址栏）。
/// 注：.141 上 Win+R 运行框被策略禁用（Win / Win+D / Win+E 均有效），因此不靠 Win+R 建文件。
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn rdp_remote_file_clipboard_to_local() {
    let Some(host) = env_required("RDP_HOST") else {
        return;
    };
    let port: u16 = env_optional("RDP_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3389);
    let Some(user) = env_required("RDP_USER") else {
        return;
    };
    let Some(pass) = env_required("RDP_PASS") else {
        return;
    };
    let domain = env_optional("RDP_DOMAIN");

    // 真机排障：RUST_LOG=info 可看到 CLIPRDR 格式列表/PDU 过程。
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let drop_dir = std::env::temp_dir().join(format!("jsh-rdp-file-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&drop_dir);
    std::env::set_var("JSH_RDP_DROP_DIR", &drop_dir);

    let (event_tx, mut event_rx) = mpsc::channel(1024);
    let (input_tx, input_rx) = mpsc::channel(64);
    let params = RdpClientParams {
        host: host.clone(),
        port,
        username: user.clone(),
        secret: RdpSecret::Password(pass.clone()),
        domain,
        width: W as u16,
        height: H as u16,
        color_depth_bits: 16,
        decode_policy: jsh_rdp::gfx::DecodePolicy::Auto,
        share: None,
        input_rx,
        event_tx,
    };
    println!("[clipboard] 连接 {host}:{port} user={user} ...");
    let client =
        tokio::spawn(async move { run_client_with_options(params, live_options()).await });

    let screen: Shared = Arc::new(Mutex::new(Screen::new()));
    let screen_task = screen.clone();
    let drain = tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            let mut g = screen_task.lock().unwrap();
            match ev {
                RdpEvent::Frame {
                    rect, stride, rgba, ..
                } => {
                    blit(&mut g.canvas, rect, stride, &rgba);
                    g.bottom = g.bottom.max((rect.1 + rect.3) as usize);
                    g.frames += 1;
                    if rect.2 >= 320 && rect.3 >= 240 {
                        g.big_frame = true;
                    }
                }
                RdpEvent::ClipboardText(text) => g.clipboard = Some(text),
                RdpEvent::FilesReceived { dir } => g.files = Some(dir),
                RdpEvent::Terminated(msg) => {
                    g.terminated = Some(msg);
                    break;
                }
                _ => {}
            }
        }
    });

    let token = std::process::id();
    let name = format!("jsh_rt_{token}.txt");
    let marker = format!("JSHFILE{token}");
    let remote_path = format!(r"Users\Administrator\Desktop\{name}");

    let outcome: Result<String, String> =
        match tokio::time::timeout(Duration::from_secs(360), async {
            // 1) 首个像样的图形帧。
            let deadline = Instant::now() + Duration::from_secs(45);
            while !screen.lock().unwrap().big_frame {
                if let Some(msg) = screen.lock().unwrap().terminated.clone() {
                    return Err(format!("会话终止: {msg}"));
                }
                if Instant::now() >= deadline {
                    return Err("45 秒内未收到 320x240 以上的图形帧".into());
                }
                sleep_ms(200).await;
            }

            // 2) 「其他用户已登录，是否继续」提示（若有）：Shift+Tab → Enter。
            input_tx
                .send(RdpInput::Input(InputEvent::KeyDown {
                    code: 0x2a,
                    modifiers: 0,
                    extended: false,
                }))
                .await
                .map_err(|e| format!("输入通道关闭: {e}"))?;
            tap(&input_tx, 0x0f, false).await; // Tab
            input_tx
                .send(RdpInput::Input(InputEvent::KeyUp {
                    code: 0x2a,
                    modifiers: 0,
                    extended: false,
                }))
                .await
                .map_err(|e| format!("输入通道关闭: {e}"))?;
            tap(&input_tx, 0x1c, false).await; // Enter

            // 3) 等桌面出现。
            let deadline = Instant::now() + Duration::from_secs(90);
            while !desktop_visible(&screen) {
                if let Some(msg) = screen.lock().unwrap().terminated.clone() {
                    return Err(format!("会话终止: {msg}"));
                }
                if Instant::now() >= deadline {
                    return Err("90 秒内未进入桌面（仍停留在登录/欢迎屏）".into());
                }
                sleep_ms(300).await;
            }
            println!("[clipboard] 桌面已就绪");
            sleep_ms(1000).await;

            // 4) SMB 会话 + 预清理。
            let mut fs = RemoteFs::connect(&host, &user, &pass).await?;
            fs.remove(&remote_path).await;
            fs.remove(&name).await;

            // 5) 把焦点交回桌面：Win+D 是 toggle（桌面已显示时会恢复窗口），
            //    因此最多试 3 次，每次粘贴后用 SMB 校验文件是否真的落到了桌面。
            let local_dir = std::env::temp_dir().join(format!("jsh-rt-local-{token}"));
            let _ = std::fs::remove_dir_all(&local_dir);
            std::fs::create_dir_all(&local_dir).map_err(|e| format!("创建本地目录失败: {e}"))?;
            let local_file = local_dir.join(&name);
            std::fs::write(&local_file, marker.as_bytes())
                .map_err(|e| format!("写本地测试文件失败: {e}"))?;
            let mut pasted = false;
            for attempt in 1..=3 {
                win_combo(&input_tx, 0x20).await; // Win+D
                sleep_ms(800).await;
                click(&input_tx, 700, 300).await;
                input_tx
                    .send(RdpInput::ClipboardFiles(vec![local_file
                        .to_string_lossy()
                        .into_owned()]))
                    .await
                    .map_err(|e| format!("输入通道关闭: {e}"))?;
                sleep_ms(1500).await;
                combo(&input_tx, 0x1d, 0x2f).await; // Ctrl+V 粘贴到桌面
                if wait_remote_file(
                    &mut fs,
                    &remote_path,
                    Some(marker.as_bytes()),
                    Duration::from_secs(8),
                )
                .await
                .is_some()
                {
                    pasted = true;
                    println!("[clipboard] 远端桌面已粘贴文件（第 {attempt} 次尝试，SMB 校验）");
                    break;
                }
                eprintln!("[clipboard] 第 {attempt} 次粘贴未落到桌面，重试");
            }
            if !pasted {
                return Err(format!(
                    "Ctrl+V 后远端桌面没有 {remote_path}（SMB 校验不到，按键可能未进入会话）"
                ));
            }
            dump_canvas(&screen, "10-desktop-pasted");

            // 6) 粘贴后的图标处于选中状态：Ctrl+C → CLIPRDR 远端 → 本机。
            combo(&input_tx, 0x1d, 0x2e).await; // Ctrl+C

            // 等待 CLIPRDR 把远端剪贴板里的文件传到本机。
            let deadline = Instant::now() + Duration::from_secs(60);
            while screen.lock().unwrap().files.is_none() {
                if let Some(msg) = screen.lock().unwrap().terminated.clone() {
                    return Err(format!("会话终止: {msg}"));
                }
                if Instant::now() >= deadline {
                    let leftovers: Vec<String> = std::fs::read_dir(&drop_dir)
                        .map(|it| {
                            it.flatten()
                                .map(|e| e.path().to_string_lossy().into_owned())
                                .collect()
                        })
                        .unwrap_or_default();
                    return Err(format!(
                        "60 秒内未收到 FilesReceived；落地目录内容: {leftovers:?}"
                    ));
                }
                sleep_ms(300).await;
            }
            let dir = screen.lock().unwrap().files.clone().expect("刚检查过");
            let received: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
                .map_err(|e| format!("读取落地目录失败 {dir}: {e}"))?
                .flatten()
                .map(|e| e.path())
                .collect();
            let path = received
                .iter()
                .find(|p| p.file_name().is_some_and(|n| n == name.as_str()))
                .ok_or_else(|| format!("落地目录里没有 {name}: {received:?}"))?;
            let data = std::fs::read(path).map_err(|e| format!("读取落地文件失败: {e}"))?;
            if data != marker.as_bytes() {
                return Err(format!(
                    "落地文件内容不符: {:?}",
                    String::from_utf8_lossy(&data)
                ));
            }
            println!(
                "[clipboard] FilesReceived: {} 字节 {:?} → {}",
                data.len(),
                String::from_utf8_lossy(&data),
                path.display()
            );

            // 8) 文本剪贴板回归：本地文本 → Explorer 地址栏 Ctrl+V → 全选复制回本地。
            win_combo(&input_tx, 0x12).await; // Win+E
            sleep_ms(1500).await;
            combo(&input_tx, 0x1d, 0x26).await; // Ctrl+L 地址栏
            sleep_ms(400).await;
            let text_marker = format!("JSHTXT{token}");
            input_tx
                .send(RdpInput::Clipboard(text_marker.clone()))
                .await
                .map_err(|e| format!("输入通道关闭: {e}"))?;
            sleep_ms(500).await;
            combo(&input_tx, 0x1d, 0x2f).await; // Ctrl+V
            sleep_ms(500).await;
            combo(&input_tx, 0x1d, 0x1e).await; // Ctrl+A
            combo(&input_tx, 0x1d, 0x2e).await; // Ctrl+C
            let mut text: Option<String> = None;
            for _ in 0..100 {
                if let Some(t) = screen.lock().unwrap().clipboard.clone() {
                    text = Some(t);
                    break;
                }
                sleep_ms(100).await;
            }
            let text = text.ok_or("未收到远端剪贴板文本回归事件")?;
            if !text.contains(&text_marker) {
                return Err(format!(
                    "文本剪贴板回归不一致: 期望包含 {text_marker:?}，实际 {text:?}"
                ));
            }

            // 9) 先触发 CLIPRDR 释放远端文件锁：initiate_file_copy 会先 Unlock 旧锁。
            //    否则 rdpclip 会一直持有桌面文件句柄，SMB 删除得到 STATUS_CANNOT_DELETE。
            input_tx
                .send(RdpInput::ClipboardFiles(vec![local_file
                    .to_string_lossy()
                    .into_owned()]))
                .await
                .map_err(|e| format!("输入通道关闭: {e}"))?;
            sleep_ms(1500).await;

            Ok(format!(
                "远端→本机文件剪贴板通过（{name} {} 字节 → {dir}）；文本回归通过: {text:?}",
                data.len()
            ))
        })
        .await
        {
            Ok(r) => r,
            Err(_) => Err("整体超时（360 秒）：卡在输入发送 / 文件传输 / 事件等待".into()),
        };

    // 先关闭会话：Explorer 可能仍持有粘贴文件的句柄，会话结束后 SMB 才能删除。
    let _ = tokio::time::timeout(Duration::from_secs(3), input_tx.send(RdpInput::Close)).await;
    drain.abort();
    let _ = tokio::time::timeout(Duration::from_secs(5), client).await;
    // 清理远端测试文件（无论成败）：文件锁可能由断开后仍存活的会话持有，
    // 因此带较长重试（最多约 2 分钟），拿到锁就删。
    if let Ok(mut fs) = RemoteFs::connect(&host, &user, &pass).await {
        for attempt in 0..24 {
            fs.remove(&remote_path).await;
            fs.remove(&name).await;
            if fs.read(&remote_path).await.is_err() && fs.read(&name).await.is_err() {
                break;
            }
            if attempt == 23 {
                eprintln!("[clipboard] 警告：远端测试文件仍被会话句柄占用，未能删除 {remote_path}");
            }
            sleep_ms(5000).await;
        }
    }
    match outcome {
        Ok(msg) => {
            println!("RDP: {msg}");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("RDP FAILED: {e}");
            std::process::exit(101);
        }
    }
}
