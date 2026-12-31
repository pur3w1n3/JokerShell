//! 真机 RDP 登录验证（默认忽略，用 --ignored 运行）。
//!
//! 环境变量（**必填，仓库内不保存任何测试机地址或凭证**）：
//!   RDP_HOST / RDP_USER      真机地址与账号
//!   RDP_PASS                 密码（密码登录用）
//!   RDP_HASH                 NT hash（hash 登录用，32 位十六进制）
//! 可选：
//!   RDP_PORT / RDP_DOMAIN
//!   RDP_TLS_MIN（1.0/1.1/1.2/1.3；默认 1.2，老 Win7 必须显式设 1.0）
//!   RDP_STRICT_TLS=1（严格校验证书；默认真机测试显式启用接受自签名证书选项）
//!   RDP_ALLOW_STANDARD_SECURITY=1（允许降级 Standard RDP Security）
//!   RDP_ALLOW_REMOTE_CLIPBOARD_FILES=1（允许远端文件剪贴板自动落盘）
//!
//! 缺少必填变量时测试会打印 SKIP 并直接返回（视为通过），不会去连默认地址。
//! 自签/老系统连接现在通过 per-connection `RdpConnectOptions` 显式配置，
//! 不再依赖进程级环境变量（见 [`live_options`]）。

use std::time::Duration;

use jsh_core::InputEvent;
use jsh_rdp::client::{run_client_with_options, RdpClientParams, RdpEvent, RdpInput, RdpSecret};
use jsh_rdp::{RdpConnectOptions, RdpTlsCertPolicy, RdpTlsMinVersion};
use tokio::sync::mpsc;

/// 读取必填环境变量；缺失或空白返回 None，测试据此跳过。
/// 真机地址与凭证一律不写入仓库，避免误连生产机与凭证泄漏。
fn env_required(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => {
            eprintln!("SKIP: 需要设置环境变量 {key}（真机信息不写入仓库）");
            None
        }
    }
}

/// 读取可选环境变量；缺失或空白返回 None。
fn env_optional(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// 非敏感的可调参数（如点击坐标）：缺失时用默认值。
/// 主机、账号、密码、hash 绝不允许走这个函数。
fn env_or(key: &str, default: &str) -> String {
    env_optional(key).unwrap_or_else(|| default.to_string())
}

fn env_flag(key: &str) -> bool {
    std::env::var(key)
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
}

/// 真机测试的连接选项（显式 per-connection options，不依赖隐藏环境变量）：
/// - 测试机多为自签名证书，默认启用 AcceptInvalid；`RDP_STRICT_TLS=1` 可恢复严格校验；
/// - `RDP_TLS_MIN` 控制最低 TLS 版本（Win7 需显式 1.0）；
/// - `RDP_ALLOW_STANDARD_SECURITY=1` / `RDP_ALLOW_REMOTE_CLIPBOARD_FILES=1` 映射到对应选项。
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
    if env_flag("RDP_ALLOW_REMOTE_CLIPBOARD_FILES") {
        options.clipboard.allow_remote_files = true;
    }
    options
}

/// 一次真机连接的目标信息（从环境变量读取，不提供任何默认值）。
struct RdpTarget {
    host: String,
    port: u16,
    user: String,
    domain: Option<String>,
}

fn rdp_target() -> Option<RdpTarget> {
    Some(RdpTarget {
        host: env_required("RDP_HOST")?,
        port: env_optional("RDP_PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(3389),
        user: env_required("RDP_USER")?,
        domain: env_optional("RDP_DOMAIN"),
    })
}

/// 统计画面中央 50% 区域（登录面板所在处）的红色像素：
/// 返回（红像素总数，最大 8 连通块大小）。
///
/// 红色定义与旧判据一致（R>150, G<80, B<80），只收窄空间范围：
/// 桌面图标在左缘、任务栏在底缘、窗口边框在四周，都不属于登录错误提示。
fn center_red_stats(canvas: &[u8], width: usize, height: usize) -> (usize, usize) {
    let (x0, x1) = (width / 4, width * 3 / 4);
    let (y0, y1) = (height / 4, height * 3 / 4);
    let is_red = |x: usize, y: usize| {
        let i = (y * width + x) * 4;
        canvas[i] > 150 && canvas[i + 1] < 80 && canvas[i + 2] < 80
    };
    let mut seen = vec![false; width * height];
    let mut count = 0usize;
    let mut largest = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            if seen[y * width + x] || !is_red(x, y) {
                continue;
            }
            let mut stack = vec![(x, y)];
            seen[y * width + x] = true;
            let mut size = 0usize;
            while let Some((cx, cy)) = stack.pop() {
                size += 1;
                count += 1;
                for ny in cy.saturating_sub(1).max(y0)..=(cy + 1).min(y1 - 1) {
                    for nx in cx.saturating_sub(1).max(x0)..=(cx + 1).min(x1 - 1) {
                        if !seen[ny * width + nx] && is_red(nx, ny) {
                            seen[ny * width + nx] = true;
                            stack.push((nx, ny));
                        }
                    }
                }
            }
            largest = largest.max(size);
        }
    }
    (count, largest)
}

/// 连接并验证「可正常操作」：进入图形界面（大帧）+ 输入被接受 + 会话持续存活。
async fn try_login(target: &RdpTarget, secret: RdpSecret, label: &str) -> Result<String, String> {
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(16);

    let params = RdpClientParams {
        host: target.host.clone(),
        port: target.port,
        username: target.user.clone(),
        secret,
        domain: target.domain.clone(),
        width: 1024,
        height: 768,
        color_depth_bits: 16,
        decode_policy: jsh_rdp::gfx::DecodePolicy::Auto,
        share: None,
        input_rx,
        event_tx,
    };

    println!(
        "[{label}] 连接 {}:{} user={} ...",
        target.host, target.port, target.user
    );
    let client =
        tokio::spawn(async move { run_client_with_options(params, live_options()).await });

    // 累积所有帧到完整 framebuffer：RDP 后续帧多为局部矩形，单帧不是全屏。
    let mut canvas = vec![0u8; 1024 * 768 * 4];
    // 1) 等一个像样的图形帧（>= 320x240），证明真的进入了桌面/登录界面。
    let big_frame = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            match event_rx.recv().await {
                Some(RdpEvent::Frame {
                    rect,
                    stride,
                    ref rgba,
                    ..
                }) => {
                    for row in 0..rect.3 as usize {
                        let src = row * stride as usize;
                        let dst = ((rect.1 as usize + row) * 1024 + rect.0 as usize) * 4;
                        let n = rect.2 as usize * 4;
                        if src + n <= rgba.len() && dst + n <= canvas.len() {
                            canvas[dst..dst + n].copy_from_slice(&rgba[src..src + n]);
                        }
                    }
                    if rect.2 >= 320 && rect.3 >= 240 {
                        return Ok((rect, rgba.len()));
                    }
                }
                Some(RdpEvent::Terminated(msg)) => return Err(format!("会话终止: {msg}")),
                None => return Err("事件通道关闭".into()),
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| "等待图形帧超时".to_string())??;
    println!(
        "[{label}] 图形帧 {:?}，{} 字节 RGBA",
        big_frame.0, big_frame.1
    );

    // 输入前快照：错误提示只会在输入（回车提交）之后新出现，
    // 据此把「桌面本来就有的红色元素」与「认证错误」区分开。
    let before_input = canvas.clone();

    // 2) Win7 未开 NLA 时弹「其他用户已登录，是否继续」，焦点在「否」。
    //    用 XT scancode：Shift(0x2a)+Tab(0x0f) 切到「是」，再 Enter(0x1c)。
    for ev in [
        InputEvent::KeyDown {
            code: 0x2a,
            modifiers: 0,
            extended: false,
        },
        InputEvent::KeyDown {
            code: 0x0f,
            modifiers: 0,
            extended: false,
        },
        InputEvent::KeyUp {
            code: 0x0f,
            modifiers: 0,
            extended: false,
        },
        InputEvent::KeyUp {
            code: 0x2a,
            modifiers: 0,
            extended: false,
        },
        InputEvent::KeyDown {
            code: 0x1c,
            modifiers: 0,
            extended: false,
        },
        InputEvent::KeyUp {
            code: 0x1c,
            modifiers: 0,
            extended: false,
        },
    ] {
        input_tx
            .send(RdpInput::Input(ev))
            .await
            .map_err(|_| "输入通道关闭".to_string())?;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    tokio::time::sleep(Duration::from_millis(800)).await;

    // 3) 输入后再观察 4 秒：会话不能异常终止，且最好有新帧（画面在响应）。
    // 同时抓取后期帧存档——连接初期的全屏帧是纯黑，真实画面在输入之后才出现。
    let mut frames_after = 0usize;
    let mut terminated: Option<String> = None;
    let dump = std::env::var_os("RDP_DUMP_FRAME").is_some();
    let obs = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match event_rx.recv().await {
                Some(RdpEvent::Frame {
                    rect,
                    stride,
                    ref rgba,
                    ..
                }) => {
                    frames_after += 1;
                    for row in 0..rect.3 as usize {
                        let src = row * stride as usize;
                        let dst = ((rect.1 as usize + row) * 1024 + rect.0 as usize) * 4;
                        let n = rect.2 as usize * 4;
                        if src + n <= rgba.len() && dst + n <= canvas.len() {
                            canvas[dst..dst + n].copy_from_slice(&rgba[src..src + n]);
                        }
                    }
                }
                Some(RdpEvent::Terminated(msg)) => {
                    terminated = Some(msg);
                    break;
                }
                None => break,
                _ => {}
            }
        }
    })
    .await;
    if obs.is_err() {
        // 超时是预期：说明会话还活着（没有终止）。
    }
    let _ = input_tx.send(RdpInput::Close).await;
    let result = tokio::time::timeout(Duration::from_secs(5), client).await;

    if dump {
        let path = std::env::temp_dir().join(format!("rdp_canvas_{label}.raw"));
        let _ = std::fs::write(&path, &canvas);
        println!("[{label}] 已存完整画布 {}", path.display());
    }

    // 画面判定：只统计「中央登录面板」内、输入后新出现的红色错误像素。
    // 旧判据统计全屏红色像素（阈值 200），但桌面图标（左缘 Firefox 红）、
    // 任务栏和窗口边框的红色元素会轻易超过阈值，把已成功登录的桌面误判为
    // 认证失败。Win7 的「用户名/密码不正确」图标位于登录面板中部，
    // 因此限定中央 50% 区域，并要求红色是输入之后新增的。
    let (red_center_before, _) = center_red_stats(&before_input, 1024, 768);
    let (red_center, red_center_max) = center_red_stats(&canvas, 1024, 768);
    let red_new = red_center.saturating_sub(red_center_before);
    println!(
        "[{label}] 中央区域红像素：输入前 {red_center_before}，输入后 {red_center}（新增 {red_new}，最大连通块 {red_center_max}）"
    );
    if red_new > 100 {
        return Err(format!(
            "登录失败：画面出现认证错误提示（中央区域新增红像素 {red_new}，最大连通块 {red_center_max}）"
        ));
    }

    if let Some(msg) = terminated {
        return Err(format!("输入后会话异常终止: {msg}"));
    }
    if let Ok(Ok(Err(e))) = result {
        return Err(format!("客户端报错: {e}"));
    }
    println!("[{label}] ✅ 可操作：输入后会话持续存活，收到 {frames_after} 个后续帧");
    Ok(format!(
        "图形帧 {:?} + 输入后存活 + {} 后续帧",
        big_frame.0, frames_after
    ))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn rdp_live_password() {
    let Some(target) = rdp_target() else {
        return;
    };
    let Some(pass) = env_required("RDP_PASS") else {
        return;
    };
    let r = try_login(&target, RdpSecret::Password(pass), "password").await;
    println!("=== password 结果: {r:?}");
    assert!(r.is_ok(), "密码登录失败: {r:?}");
}

/// 鼠标点击真机验证：在「其他用户已登录，是否继续」对话框上点「是」。
/// 通过画布差异判断点击是否真的被远端接受（对话框消失 → 像素变化巨大）。
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn rdp_live_mouse_click() {
    let Some(target) = rdp_target() else {
        return;
    };
    let Some(pass) = env_required("RDP_PASS") else {
        return;
    };
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(16);
    let (w, h) = (1024u16, 768u16);

    let params = RdpClientParams {
        host: target.host.clone(),
        port: target.port,
        username: target.user.clone(),
        secret: RdpSecret::Password(pass),
        domain: target.domain.clone(),
        width: w,
        height: h,
        color_depth_bits: 16,
        decode_policy: jsh_rdp::gfx::DecodePolicy::Auto,
        share: None,
        input_rx,
        event_tx,
    };
    let client =
        tokio::spawn(async move { run_client_with_options(params, live_options()).await });

    let mut canvas = vec![0u8; w as usize * h as usize * 4];
    let blit = |rect: (u16, u16, u16, u16), stride: u16, rgba: &[u8], canvas: &mut Vec<u8>| {
        for row in 0..rect.3 as usize {
            let src = row * stride as usize;
            let dst = ((rect.1 as usize + row) * w as usize + rect.0 as usize) * 4;
            let n = rect.2 as usize * 4;
            if src + n <= rgba.len() && dst + n <= canvas.len() {
                canvas[dst..dst + n].copy_from_slice(&rgba[src..src + n]);
            }
        }
    };

    // 1) 等到完整帧
    let got = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            match event_rx.recv().await {
                Some(RdpEvent::Frame {
                    rect,
                    stride,
                    ref rgba,
                    ..
                }) => {
                    blit(rect, stride, rgba, &mut canvas);
                    if rect.2 >= 320 && rect.3 >= 240 {
                        return true;
                    }
                }
                Some(RdpEvent::Terminated(m)) => {
                    println!("会话终止: {m}");
                    return false;
                }
                None => return false,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(got, "未收到图形帧");

    // 保存点击前画面
    let before: Vec<u8> = canvas.clone();
    if std::env::var_os("RDP_DUMP_FRAME").is_some() {
        let p = std::env::temp_dir().join("rdp_click_before.raw");
        let _ = std::fs::write(&p, &before);
        println!("点击前画面 {}", p.display());
    }

    // 2) 鼠标点击：默认「是」按钮（1024x768 下约 463,580）；可用环境变量覆盖。
    let cx: u16 = env_or("RDP_CLICK_X", "463").parse().unwrap_or(463);
    let cy: u16 = env_or("RDP_CLICK_Y", "580").parse().unwrap_or(580);
    for ev in [
        InputEvent::MouseMove { x: cx, y: cy },
        InputEvent::MouseButton {
            button: 0,
            pressed: true,
            x: cx,
            y: cy,
        },
        InputEvent::MouseButton {
            button: 0,
            pressed: false,
            x: cx,
            y: cy,
        },
    ] {
        input_tx.send(RdpInput::Input(ev)).await.expect("输入通道");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // 3) 观察 5 秒，累积帧
    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        let mut n = 0usize;
        loop {
            match event_rx.recv().await {
                Some(RdpEvent::Frame {
                    rect,
                    stride,
                    ref rgba,
                    ..
                }) => {
                    blit(rect, stride, rgba, &mut canvas);
                    n += 1;
                }
                Some(RdpEvent::Terminated(_)) => break,
                None => break,
                _ => {}
            }
        }
        n
    })
    .await
    .unwrap_or(0);

    if std::env::var_os("RDP_DUMP_FRAME").is_some() {
        let p = std::env::temp_dir().join("rdp_click_after.raw");
        let _ = std::fs::write(&p, &canvas);
        println!("点击后画面 {}", p.display());
    }

    // 4) 计算变化像素比例
    let changed = canvas
        .chunks_exact(4)
        .zip(before.chunks_exact(4))
        .filter(|(a, b)| a != b)
        .count();
    let ratio = changed as f64 / (w as f64 * h as f64);
    println!(
        "点击后观测帧数={observed}，变化像素={changed}（{:.2}%）",
        ratio * 100.0
    );

    let _ = input_tx.send(RdpInput::Close).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), client).await;

    assert!(
        ratio > 0.02,
        "鼠标点击似乎未生效：画面几乎没变化（{:.2}%）",
        ratio * 100.0
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn rdp_live_nthash() {
    let Some(target) = rdp_target() else {
        return;
    };
    let Some(hash) = env_required("RDP_HASH") else {
        return;
    };
    let r = try_login(&target, RdpSecret::NtHash(hash), "nthash").await;
    println!("=== nthash 结果: {r:?}");
    assert!(r.is_ok(), "hash 登录失败: {r:?}");
}

// ─── 驱动器重定向（RDPDR）真机验证 ─────────────────────────────────────

async fn send_key(tx: &mpsc::Sender<RdpInput>, code: u8, down: bool, extended: bool) {
    let event = if down {
        InputEvent::KeyDown {
            code: u32::from(code),
            modifiers: 0,
            extended,
        }
    } else {
        InputEvent::KeyUp {
            code: u32::from(code),
            modifiers: 0,
            extended,
        }
    };
    tx.send(RdpInput::Input(event))
        .await
        .expect("输入通道应存活");
    tokio::time::sleep(Duration::from_millis(8)).await;
}

/// 通过文本剪贴板通道在远端「运行」框执行命令：
/// 先把命令送入远端剪贴板，再 Win+R、Ctrl+V、回车。
///
/// 比逐字符扫描码输入可靠：不依赖远端键盘布局/焦点细节，
/// 也复用了本项目已经真机验证过的文本剪贴板路径。
async fn run_remote_command(tx: &mpsc::Sender<RdpInput>, command: &str) {
    let _ = tx.send(RdpInput::Clipboard(command.to_string())).await;
    // 给 CLIPRDR 一次宣告/请求往返的时间。
    tokio::time::sleep(Duration::from_millis(800)).await;
    open_run_dialog(tx).await;
    // Ctrl+V（XT 扫描码）。
    send_key(tx, 0x1d, true, false).await;
    send_key(tx, 0x2f, true, false).await;
    send_key(tx, 0x2f, false, false).await;
    send_key(tx, 0x1d, false, false).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    press_enter(tx).await;
}

/// Win+R 打开「运行」。
async fn open_run_dialog(tx: &mpsc::Sender<RdpInput>) {
    send_key(tx, 0x5b, true, true).await;
    send_key(tx, 0x13, true, false).await;
    send_key(tx, 0x13, false, false).await;
    send_key(tx, 0x5b, false, true).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
}

async fn press_enter(tx: &mpsc::Sender<RdpInput>) {
    send_key(tx, 0x1c, true, false).await;
    send_key(tx, 0x1c, false, false).await;
}

/// 真机画面/事件累积器：在等待某个条件时持续消费事件，避免队列塞满。
struct Recorder {
    canvas: Vec<u8>,
    width: usize,
    big_frame: bool,
    infos: Vec<String>,
    clipboard: Vec<String>,
    terminated: Option<String>,
}

impl Recorder {
    fn new(width: usize, height: usize) -> Self {
        Self {
            canvas: vec![0u8; width * height * 4],
            width,
            big_frame: false,
            infos: Vec::new(),
            clipboard: Vec::new(),
            terminated: None,
        }
    }

    fn apply(&mut self, event: RdpEvent) {
        match event {
            RdpEvent::Frame {
                rect, stride, rgba, ..
            } => {
                for row in 0..rect.3 as usize {
                    let src = row * stride as usize;
                    let dst = ((rect.1 as usize + row) * self.width + rect.0 as usize) * 4;
                    let n = rect.2 as usize * 4;
                    if src + n <= rgba.len() && dst + n <= self.canvas.len() {
                        self.canvas[dst..dst + n].copy_from_slice(&rgba[src..src + n]);
                    }
                }
                if rect.2 >= 320 && rect.3 >= 240 {
                    self.big_frame = true;
                }
            }
            RdpEvent::Info(message) => {
                println!("[RDPDR] {message}");
                self.infos.push(message);
            }
            RdpEvent::ClipboardText(text) => {
                println!("[远端剪贴板] {text}");
                self.clipboard.push(text);
            }
            RdpEvent::Terminated(message) => {
                self.terminated = Some(message);
            }
            _ => {}
        }
    }

    /// 把当前画面写成 32 位 BMP（失败诊断用，可用图片查看器/read 直接看）。
    fn dump_bmp(&self, name: &str) {
        let w = self.width;
        if w == 0 {
            return;
        }
        let h = self.canvas.len() / 4 / w;
        let size = (54 + w * h * 4) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(w as i32).to_le_bytes());
        out.extend_from_slice(&(h as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        for y in (0..h).rev() {
            for x in 0..w {
                let i = (y * w + x) * 4;
                // RGBA → BMP 的 BGRA
                out.extend_from_slice(&[
                    self.canvas[i + 2],
                    self.canvas[i + 1],
                    self.canvas[i],
                    self.canvas[i + 3],
                ]);
            }
        }
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::write(&path, out);
        println!("[RDPDR] 画面已保存 {}", path.display());
    }

    /// 画面变化像素数（用于判断某个 UI 动作是否真的生效）。
    fn changed_pixels(&self, before: &[u8]) -> usize {
        self.canvas
            .chunks_exact(4)
            .zip(before.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count()
    }

    /// 近黑像素数：白底编辑框里出现文字时会显著增加（不用 OCR 也能判断粘贴是否成功）。
    fn dark_pixels(&self) -> usize {
        self.canvas
            .chunks_exact(4)
            .filter(|p| u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2]) < 180)
            .count()
    }

    /// 消费事件直到条件满足或超时；返回条件是否满足。
    async fn pump_until(
        &mut self,
        rx: &mut mpsc::Receiver<RdpEvent>,
        timeout: Duration,
        mut done: impl FnMut(&Self) -> bool,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if done(self) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return done(self);
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(event)) => self.apply(event),
                Ok(None) => return done(self),
                Err(_) => return done(self),
            }
        }
    }
}

/// 建立带共享目录的 RDP 会话，返回客户端句柄与事件/输入通道。
#[allow(clippy::type_complexity)]
async fn open_shared_desktop(
    target: &RdpTarget,
    pass: String,
    share_root: &std::path::Path,
    read_only: bool,
) -> (
    tokio::task::JoinHandle<jsh_core::Result<()>>,
    mpsc::Sender<RdpInput>,
    mpsc::Receiver<RdpEvent>,
    Recorder,
) {
    // 真机排障：INFO 默认，RUST_LOG 可把 ironrdp_rdpdr 提到 debug 看设备公告时序。
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        ))
        .try_init();
    let (event_tx, event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(16);
    let (w, h) = (1024u16, 768u16);
    let params = RdpClientParams {
        host: target.host.clone(),
        port: target.port,
        username: target.user.clone(),
        secret: RdpSecret::Password(pass),
        domain: target.domain.clone(),
        width: w,
        height: h,
        color_depth_bits: 16,
        decode_policy: jsh_rdp::gfx::DecodePolicy::Auto,
        share: Some(jsh_rdp::rdpdr::ResolvedShare {
            root: share_root.to_path_buf(),
            display_name: jsh_rdp::rdpdr::SHARE_DISPLAY_NAME.to_string(),
            read_only,
        }),
        input_rx,
        event_tx,
    };
    let client =
        tokio::spawn(async move { run_client_with_options(params, live_options()).await });
    (
        client,
        input_tx,
        event_rx,
        Recorder::new(w as usize, h as usize),
    )
}

/// 登录到桌面：等首帧 → 处理 Win7 单会话提示 → 等 4 秒稳定。
async fn login_to_desktop(
    rec: &mut Recorder,
    rx: &mut mpsc::Receiver<RdpEvent>,
    tx: &mpsc::Sender<RdpInput>,
) -> Result<(), String> {
    // 1) 等图形帧（登录界面/桌面）。
    if !rec
        .pump_until(rx, Duration::from_secs(40), |r| r.big_frame)
        .await
    {
        return Err(match &rec.terminated {
            Some(msg) => format!("等待图形帧时会话终止: {msg}"),
            None => "等待图形帧超时".into(),
        });
    }
    // 2) Win7 单会话时会出现「其他用户已登录」提示（焦点在「否」）：
    //    Shift+Tab 切到「是」，回车继续。
    for (code, down) in [
        (0x2a, true),
        (0x0f, true),
        (0x0f, false),
        (0x2a, false),
        (0x1c, true),
        (0x1c, false),
    ] {
        send_key(tx, code, down, false).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    // 3) 等桌面稳定（帧继续到达即可，不做像素判据）。
    let _ = rec.pump_until(rx, Duration::from_secs(4), |_| false).await;
    Ok(())
}

/// 关闭会话：无论测试成败都执行，确保阻塞式 RDP 线程退出，测试进程不会挂住。
async fn close_shared(
    client: tokio::task::JoinHandle<jsh_core::Result<()>>,
    tx: mpsc::Sender<RdpInput>,
) {
    let _ = tx.send(RdpInput::Close).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), client).await;
}

/// Win7 测试机是单会话（fSingleSessionPerUser）：共享目录的两个真机测试
/// 必须串行，否则后连的会话会把前一个踢下线。
static SHARE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 驱动器重定向（读写）：远端通过 `\\tsclient\J` 读本地文件并写回，
/// 双向都落到真实文件系统上验证。
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn rdp_live_drive_share() {
    let Some(target) = rdp_target() else {
        return;
    };
    let Some(pass) = env_required("RDP_PASS") else {
        return;
    };
    let _serial = SHARE_TEST_LOCK.lock().await;
    let share = std::env::temp_dir().join(format!("jsh-rdp-share-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&share);
    std::fs::create_dir_all(&share).expect("创建共享目录");
    std::fs::write(share.join("local-read.txt"), b"hello-from-local").expect("写本地文件");

    let (client, input_tx, mut event_rx, mut rec) =
        open_shared_desktop(&target, pass, &share, false).await;

    // 所有失败都以 Result 返回而不是 panic：先关闭会话再断言，
    // 否则阻塞式 RDP 线程会让测试进程一直挂住。
    let outcome: Result<(), String> = async {
        login_to_desktop(&mut rec, &mut event_rx, &input_tx).await?;

        // 设备公告必须被远端接受（否则后面的文件访问无从谈起）。
        let _ = rec
            .pump_until(&mut event_rx, Duration::from_secs(25), |r| {
                r.infos
                    .iter()
                    .any(|m| m.contains("已映射") || m.contains("拒绝了"))
            })
            .await;
        if !rec.infos.iter().any(|m| m.contains("已映射")) {
            return Err(format!("远端未接受共享驱动器: {:?}", rec.infos));
        }

        // 远端命令：读本机文件 → 写回共享目录（roundtrip 文件出现即证明双向可用）。
        // 分步执行并留证据：文本进远端剪贴板 → Win+R → Ctrl+V → 回车。
        let _ = input_tx
            .send(RdpInput::Clipboard(
                r"cmd /c copy \\tsclient\J\local-read.txt \\tsclient\J\roundtrip.txt".to_string(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        let before_run = rec.canvas.clone();
        open_run_dialog(&input_tx).await;
        let _ = rec
            .pump_until(&mut event_rx, Duration::from_millis(1200), |_| false)
            .await;
        println!(
            "[RDPDR] Win+R 变化像素 {}（近黑 {}）",
            rec.changed_pixels(&before_run),
            rec.dark_pixels()
        );
        let dark_before = rec.dark_pixels();
        send_key(&input_tx, 0x1d, true, false).await;
        send_key(&input_tx, 0x2f, true, false).await;
        send_key(&input_tx, 0x2f, false, false).await;
        send_key(&input_tx, 0x1d, false, false).await;
        let _ = rec
            .pump_until(&mut event_rx, Duration::from_millis(1500), |_| false)
            .await;
        rec.dump_bmp("jsh-rdp-share-pasted.bmp");
        println!(
            "[RDPDR] Ctrl+V 后近黑像素 {dark_before} → {}",
            rec.dark_pixels()
        );
        press_enter(&input_tx).await;
        let _ = rec
            .pump_until(&mut event_rx, Duration::from_millis(2500), |_| false)
            .await;

        let roundtrip = share.join("roundtrip.txt");
        let _ = rec
            .pump_until(&mut event_rx, Duration::from_secs(25), |_| {
                roundtrip.exists()
            })
            .await;
        if !roundtrip.exists() {
            rec.dump_bmp("jsh-rdp-share-copy-fail.bmp");
            return Err(format!("远端未写回 roundtrip.txt: {:?}", rec.infos));
        }
        let content = std::fs::read(&roundtrip).map_err(|e| format!("读取 roundtrip 失败: {e}"))?;
        if content != b"hello-from-local" {
            return Err(format!("远端读到的内容不一致: {content:?}"));
        }

        // 远端新建文件（写路径）。
        run_remote_command(
            &input_tx,
            r"cmd /c echo written-by-remote> \\tsclient\J\remote-created.txt",
        )
        .await;
        let created = share.join("remote-created.txt");
        let _ = rec
            .pump_until(&mut event_rx, Duration::from_secs(25), |_| created.exists())
            .await;
        if !created.exists() {
            return Err(format!("远端未创建 remote-created.txt: {:?}", rec.infos));
        }
        let text = std::fs::read_to_string(&created).unwrap_or_default();
        if !text.contains("written-by-remote") {
            return Err(format!("远端写入内容不一致: {text:?}"));
        }
        Ok(())
    }
    .await;

    close_shared(client, input_tx).await;
    let _ = std::fs::remove_dir_all(&share);
    assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
}

/// 驱动器重定向（只读）：远端写入/删除必须失败，本机目录不得出现新文件。
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn rdp_live_drive_share_read_only() {
    let Some(target) = rdp_target() else {
        return;
    };
    let Some(pass) = env_required("RDP_PASS") else {
        return;
    };
    let _serial = SHARE_TEST_LOCK.lock().await;
    let share = std::env::temp_dir().join(format!("jsh-rdp-share-ro-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&share);
    std::fs::create_dir_all(&share).expect("创建共享目录");

    let (client, input_tx, mut event_rx, mut rec) =
        open_shared_desktop(&target, pass, &share, true).await;
    let outcome: Result<(), String> = async {
        login_to_desktop(&mut rec, &mut event_rx, &input_tx).await?;
        let _ = rec
            .pump_until(&mut event_rx, Duration::from_secs(25), |r| {
                r.infos
                    .iter()
                    .any(|m| m.contains("已映射") || m.contains("拒绝了"))
            })
            .await;
        if !rec.infos.iter().any(|m| m.contains("已映射")) {
            return Err(format!("远端未接受共享驱动器: {:?}", rec.infos));
        }

        // 远端尝试写入：必须被只读后端拒绝，本机不能出现该文件。
        run_remote_command(
            &input_tx,
            r"cmd /c echo should-not-appear> \\tsclient\J\ro-blocked.txt",
        )
        .await;

        let blocked = share.join("ro-blocked.txt");
        let _ = rec
            .pump_until(&mut event_rx, Duration::from_secs(10), |_| blocked.exists())
            .await;
        if blocked.exists() {
            return Err("只读共享目录不应允许远端创建文件".into());
        }
        if !rec.infos.iter().any(|m| {
            m.contains("只读") || m.contains("写保护") || m.contains("MEDIA_WRITE_PROTECTED")
        }) {
            return Err(format!("只读拒绝应有可读提示: {:?}", rec.infos));
        }
        Ok(())
    }
    .await;

    close_shared(client, input_tx).await;
    let _ = std::fs::remove_dir_all(&share);
    assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
}

/// 空闲桌面下的输入延迟：连接后等桌面静止，再以 200ms 间隔发送无害的 Shift
/// 按下/抬起，由客户端 `[LATENCY]` 诊断输出「入队 → 会话处理」等待。
///
/// 运行（需设 JSH_RDP_LATENCY=1 才有诊断输出）：
/// `RDP_HOST=... JSH_RDP_LATENCY=1 cargo test -p jsh-rdp --test rdp_live rdp_live_input_latency -- --ignored --nocapture`
/// 对比旧读超时：再加 `JSH_RDP_READ_TIMEOUT_MS=100`。
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn rdp_live_input_latency() {
    let Some(target) = rdp_target() else {
        return;
    };
    let Some(pass) = env_required("RDP_PASS") else {
        return;
    };
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let (input_tx, input_rx) = mpsc::channel(16);
    let params = RdpClientParams {
        host: target.host.clone(),
        port: target.port,
        username: target.user.clone(),
        secret: RdpSecret::Password(pass),
        domain: target.domain.clone(),
        width: 1024,
        height: 768,
        color_depth_bits: 16,
        decode_policy: jsh_rdp::gfx::DecodePolicy::Auto,
        share: None,
        input_rx,
        event_tx,
    };
    let client =
        tokio::spawn(async move { run_client_with_options(params, live_options()).await });

    // 等首帧（确认进入图形界面），再让桌面静止 3 秒。
    let got = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            match event_rx.recv().await {
                Some(RdpEvent::Frame { .. }) => return true,
                Some(RdpEvent::Terminated(_)) | None => return false,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(got, "未收到图形帧");
    tokio::time::sleep(Duration::from_secs(3)).await;

    // 只发 Shift 的按下/抬起：对远端桌面无副作用，但走完整输入通道。
    for i in 0..10u32 {
        let event = if i % 2 == 0 {
            InputEvent::KeyDown {
                code: 0x2a,
                modifiers: 0,
                extended: false,
            }
        } else {
            InputEvent::KeyUp {
                code: 0x2a,
                modifiers: 0,
                extended: false,
            }
        };
        input_tx
            .send(RdpInput::InputAt {
                event,
                at: std::time::Instant::now(),
            })
            .await
            .expect("输入通道");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = input_tx.send(RdpInput::Close).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), client).await;
    println!("INPUT_LATENCY_DONE");
}

#[test]
fn center_red_stats_ignores_edge_red() {
    // 桌面截图里的红色元素都在边缘：左缘图标、底缘任务栏、顶部标题栏。
    // 它们绝不能被当成登录错误提示。
    let (w, h) = (100usize, 100usize);
    let mut canvas = vec![0u8; w * h * 4];
    for y in 20..30 {
        for x in 0..5 {
            set_red(&mut canvas, w, x, y);
        }
    }
    for x in 0..10 {
        set_red(&mut canvas, w, x, h - 1);
    }
    for x in 90..100 {
        set_red(&mut canvas, w, x, 1);
    }
    assert_eq!(center_red_stats(&canvas, w, h), (0, 0));

    // 中央的红色错误图标：计为一个连通块。
    for y in 48..53 {
        for x in 48..53 {
            set_red(&mut canvas, w, x, y);
        }
    }
    assert_eq!(center_red_stats(&canvas, w, h), (25, 25));
}

#[test]
fn center_red_stats_reports_largest_component() {
    let (w, h) = (100usize, 100usize);
    let mut canvas = vec![0u8; w * h * 4];
    // 两个分离的中央红色块：2x2 与 4x4。
    for y in 40..42 {
        for x in 40..42 {
            set_red(&mut canvas, w, x, y);
        }
    }
    for y in 60..64 {
        for x in 60..64 {
            set_red(&mut canvas, w, x, y);
        }
    }
    let (count, largest) = center_red_stats(&canvas, w, h);
    assert_eq!(count, 4 + 16);
    assert_eq!(largest, 16);
}

/// 单元测试辅助：把一个像素写成判据认定的「错误红」。
fn set_red(canvas: &mut [u8], width: usize, x: usize, y: usize) {
    let i = (y * width + x) * 4;
    canvas[i] = 255;
    canvas[i + 1] = 40;
    canvas[i + 2] = 40;
}
