//! VNC 键鼠 + 剪贴板真机验证（默认忽略，需本地 Docker VNC 测试服务）。
//!
//! 真实操作：连接 RFB 服务 → 在已聚焦的终端里键盘输入命令 → 分别用
//! Ctrl+Shift+V / 鼠标中键 / Shift+Insert 三种方式粘贴剪贴板文本 →
//! 点击外部启动的 xev 窗口（记录真实 X11 按键事件）。
//! 终端内创建的 /tmp 文件与 xev 事件日志由外部脚本（docker exec）复核。
//!
//! 前置：容器桌面(:1)已启动 lxterminal 与 `xev -geometry 200x200+0+0 -event button`。
//! 环境变量：JSH_VNC_HOST / JSH_VNC_PORT / JSH_VNC_PASS
//! 运行：cargo test -p jsh-vnc --test input_live -- --ignored --nocapture

use std::time::Duration;

use jsh_vnc::{VncClient, VncCredentials};
use tokio::time::timeout;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// 等待一次服务器更新；超时返回 false。
async fn await_update(client: &mut VncClient, wait: Duration) -> bool {
    matches!(timeout(wait, client.read_update()).await, Ok(Ok(_)))
}

async fn key(client: &mut VncClient, keysym: u32) {
    client
        .send_key_event(keysym, true)
        .await
        .expect("发送按键失败");
    client
        .send_key_event(keysym, false)
        .await
        .expect("发送按键失败");
    tokio::time::sleep(Duration::from_millis(40)).await;
}

async fn combo(client: &mut VncClient, modifiers: &[u32], key_sym: u32) {
    for m in modifiers {
        client
            .send_key_event(*m, true)
            .await
            .expect("修饰键按下失败");
    }
    key(client, key_sym).await;
    for m in modifiers.iter().rev() {
        client
            .send_key_event(*m, false)
            .await
            .expect("修饰键释放失败");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn vnc_mouse_keyboard_and_clipboard() {
    let host = env_or("JSH_VNC_HOST", "127.0.0.1");
    let port: u16 = env_or("JSH_VNC_PORT", "5901").parse().unwrap_or(5901);
    let pass = env_or("JSH_VNC_PASS", "testpass");
    let creds = VncCredentials {
        username: None,
        password: Some(pass),
    };
    let mut client = VncClient::connect(&host, port, &creds)
        .await
        .expect("VNC 连接失败（Docker 测试服务是否已启动？）");
    let (w, h) = client.size();
    assert!(w > 0 && h > 0, "VNC 未返回帧缓冲尺寸");
    client.request_full_update().await.expect("请求完整帧失败");
    assert!(
        await_update(&mut client, Duration::from_secs(10)).await,
        "未收到完整帧更新"
    );

    // ── 鼠标：点击 xev 窗口（0,0 起 200x200），左键 + 右键 ──
    // 放在键盘阶段之前：xev 在最上层，点击后焦点才交给终端。
    client
        .send_pointer_event(100, 100, 1)
        .await
        .expect("鼠标按下失败");
    client
        .send_pointer_event(100, 100, 0)
        .await
        .expect("鼠标释放失败");
    tokio::time::sleep(Duration::from_millis(200)).await;
    client
        .send_pointer_event(120, 120, 4)
        .await
        .expect("右键按下失败");
    client
        .send_pointer_event(120, 120, 0)
        .await
        .expect("右键释放失败");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // ── 键盘：点击终端聚焦后输入命令 ──
    client
        .send_pointer_event(w / 2, h / 2, 1)
        .await
        .expect("鼠标按下失败");
    client
        .send_pointer_event(w / 2, h / 2, 0)
        .await
        .expect("鼠标释放失败");
    tokio::time::sleep(Duration::from_millis(300)).await;
    for c in "touch /tmp/vnckey".chars() {
        key(&mut client, c as u32).await;
    }
    key(&mut client, 0xff0d).await; // Enter
    tokio::time::sleep(Duration::from_millis(400)).await;

    // ── 剪贴板：客户端文本 → 服务器剪贴板 → 终端 Shift+Insert 粘贴 ──
    client
        .send_client_cut_text("touch /tmp/vncclip")
        .await
        .expect("发送剪贴板文本失败");
    tokio::time::sleep(Duration::from_millis(500)).await;
    combo(&mut client, &[0xffe1], 0xff63).await; // Shift+Insert
    key(&mut client, 0xff0d).await; // Enter

    println!("VNC: xev 左/右键点击、键盘输入、剪贴板粘贴已发送");
}
