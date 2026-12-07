//! SSH 交互式真机验证（默认忽略，需本地 Docker SSH 测试服务）。
//!
//! 真实操作（不是 mock）：在远端 shell 里用 vim 编辑并保存文件、vim 行复制粘贴、
//! bracketed paste 终端粘贴，最后通过独立 exec 通道回读文件内容做事实校验。
//!
//! 环境变量：JSH_SSH_HOST / JSH_SSH_PORT / JSH_SSH_USER / JSH_SSH_PASS
//! 运行：cargo test -p jsh-ssh --test interactive_live -- --ignored --nocapture

use std::time::Duration;

use jsh_core::{ConnectionProfile, Credential, Protocol, Secret};
use jsh_ssh::{SshEvent, SshSession};
use tokio::time::timeout;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

async fn connect() -> SshSession {
    let host = env_or("JSH_SSH_HOST", "127.0.0.1");
    let port: u16 = env_or("JSH_SSH_PORT", "2222").parse().unwrap_or(2222);
    let user = env_or("JSH_SSH_USER", "testuser");
    let pass = env_or("JSH_SSH_PASS", "testpass");
    let mut profile = ConnectionProfile::new("interactive-live", Protocol::Ssh, &host, port);
    profile.credential_ref = jsh_core::CredentialRef::new("interactive-live");
    let cred = Credential {
        username: user,
        secret: Secret::Password(pass),
    };
    SshSession::connect(&profile, &cred, 120, 40)
        .await
        .expect("SSH 连接失败（Docker 测试服务是否已启动？）")
}

/// 驱动 SSH 事件循环直到安静 `quiet` 时长，返回这段时间的终端输出。
async fn drain(
    session: &mut SshSession,
    events: &mut tokio::sync::mpsc::Receiver<SshEvent>,
    quiet: Duration,
) -> String {
    let mut acc = Vec::new();
    while let Ok(Ok(true)) = timeout(quiet, session.pump()).await {
        while let Ok(ev) = events.try_recv() {
            match ev {
                SshEvent::Data(b) => acc.extend_from_slice(&b),
                SshEvent::Closed => return String::from_utf8_lossy(&acc).into_owned(),
                _ => {}
            }
        }
    }
    String::from_utf8_lossy(&acc).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn ssh_vim_edit_copy_paste_and_terminal_paste() {
    let mut session = connect().await;
    let mut events = session.take_event_stream();

    let banner = drain(&mut session, &mut events, Duration::from_millis(600)).await;
    assert!(!banner.is_empty(), "未收到 shell 输出");

    session
        .write(b"rm -f /tmp/jsh_vim_live.txt\r")
        .await
        .unwrap();
    drain(&mut session, &mut events, Duration::from_millis(400)).await;

    // 1) 真实 vim 编辑：插入两行 → 保存退出。
    session.write(b"vi /tmp/jsh_vim_live.txt\r").await.unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    drain(&mut session, &mut events, Duration::from_millis(300)).await;
    session
        .write(b"ihello from vim\rsecond line\x1b")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // 普通模式：yy 复制当前行，p 粘贴，:wq 保存退出。
    session.write(b"yyp:wq\r").await.unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    drain(&mut session, &mut events, Duration::from_millis(300)).await;

    let (code, text) = session
        .exec_and_wait("cat /tmp/jsh_vim_live.txt")
        .await
        .unwrap();
    assert_eq!(code, 0, "cat 失败");
    assert!(
        text.contains("hello from vim"),
        "vim 编辑内容缺失: {text:?}"
    );
    assert_eq!(
        text.matches("second line").count(),
        2,
        "vim yy/p 复制粘贴未生效: {text:?}"
    );

    // 2) 终端粘贴（bracketed paste）：粘贴文本作为 shell 行内文本，回车后执行。
    session.write(b"echo '").await.unwrap();
    session
        .write(b"\x1b[200~PASTE_A PASTE_B\x1b[201~")
        .await
        .unwrap();
    session
        .write(b"' > /tmp/jsh_paste_live.txt\r")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drain(&mut session, &mut events, Duration::from_millis(400)).await;
    let (code, text) = session
        .exec_and_wait("cat /tmp/jsh_paste_live.txt")
        .await
        .unwrap();
    assert_eq!(code, 0, "cat 粘贴结果失败");
    assert_eq!(text.trim(), "PASTE_A PASTE_B", "终端粘贴内容不符: {text:?}");

    let _ = session
        .exec_and_wait("rm -f /tmp/jsh_vim_live.txt /tmp/jsh_paste_live.txt")
        .await;
    let _ = session.close().await;
}
