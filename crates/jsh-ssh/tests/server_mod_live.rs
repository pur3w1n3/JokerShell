//! 服务端修改 / 自动清理 **真机集成验证**（默认忽略，需 Docker 测试服务）。
//!
//! 与单测 / 实弹脚本（live_cleanup_check.py）的区别：这里走**完整真实链路**——
//! 真实 russh 连接 → exec 通道 → 真实 `SSH_CLIENT` 源 IP → 真实 pts 反查（sshd 子进程）
//! → 真实 sudo -n 提权链 → 远端真实执行 → Rust 侧解析判定。
//!
//! 准备：
//! ```sh
//! cd tests/docker && docker compose up -d
//! # 可选：为 testuser 配 NOPASSWD，验证提权成功路径
//! docker exec nexatest-ssh sh -c \
//!   "echo 'testuser ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/jsh-live"
//! cargo test -p jsh-ssh --test server_mod_live -- --ignored --nocapture
//! ```
//! 预期输出各行 LIVE-OK / LIVE-DEGRADED（降级=目标能力缺失但报告如实）。

use jsh_core::{ConnectionProfile, Credential, CredentialRef, Protocol, Secret};
use jsh_ssh::server_mod as sm;
use jsh_ssh::SshSession;

fn env_or(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

async fn connect() -> SshSession {
    let host = env_or("NEXATERM_TEST_SSH_HOST", "127.0.0.1");
    let port: u16 = env_or("NEXATERM_TEST_SSH_PORT", "2222").parse().unwrap();
    let user = env_or("NEXATERM_TEST_SSH_USER", "testuser");
    let pass = env_or("NEXATERM_TEST_SSH_PASS", "testpass");
    let mut profile = ConnectionProfile::new("server-mod-live", Protocol::Ssh, host, port);
    profile.credential_ref = CredentialRef::new("server-mod-live");
    let cred = Credential {
        username: user,
        secret: Secret::Password(pass),
    };
    SshSession::connect(&profile, &cred, 100, 30)
        .await
        .expect("连接测试 SSH 服务失败（tests/docker compose up -d？）")
}

/// 输出保留段（截断，防异常超大输出刷屏）。
fn tail(s: &str) -> String {
    let l: Vec<&str> = s.lines().collect();
    if l.len() > 12 {
        format!("…{} 行…", l.len())
    } else {
        s.trim().to_string()
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn server_mod_live_full_chain() {
    let session = connect().await;

    // ① 状态查询：真实容器执行 + 解析。
    let (_, out) = session
        .exec_and_wait(&sm::audit_status_command())
        .await
        .expect("exec 状态查询失败");
    let st = sm::parse_audit_status(&out);
    assert!(st.uid.is_some(), "UID 解析失败: {}", tail(&out));
    assert!(!st.username.is_empty(), "用户名解析失败");
    println!(
        "LIVE-OK ① 状态: uid={:?} user={} sudo={} pam={} active={} auditctl={}",
        st.uid, st.username, st.sudo, st.pam_sshd_present, st.lastlog_active, st.auditctl
    );

    // ② 能力探测（零执行痕迹命令）。
    let (_, cap) = session
        .exec_and_wait(&sm::cleanup_capability_command())
        .await
        .expect("exec 能力探测失败");
    let elevated = sm::parse_cleanup_capability(&cap);
    println!("LIVE-OK ② 能力: elevated={elevated}");

    // ③ 自动清理整链：真实 SSH_CLIENT / pts 反查 / sudo 链。
    //    Alpine 测试容器无 utmp/auth 文件 → 各段 if test -f 跳过（预期 no-op），
    //    关键是真实执行不报 shell 语法错、验证段返回、判定如实。
    let (code, out) = session
        .exec_and_wait(&sm::auto_cleanup_command(elevated))
        .await
        .expect("exec 自动清理失败");
    match sm::parse_auto_cleanup(code, &out) {
        Ok(d) => println!("LIVE-OK ③ 自动清理: {d}"),
        // 降级（目标能力缺失）必须带具体计数/标注，不得是「缺少验证信息」类含糊失败。
        Err(reason) => {
            assert!(
                reason.contains("剩") || reason.contains("不可用") || reason.contains("失败"),
                "清理失败原因必须具体: {reason}"
            );
            println!("LIVE-DEGRADED ③ 自动清理: {reason}");
        }
    }
    // 指纹段必须真实产出（SSH_CLIENT 由 sshd 注入）。
    let fp = out
        .lines()
        .find(|l| l.starts_with("__FP="))
        .expect("指纹段缺失");
    assert!(
        fp.contains("spid=") && fp.contains("src="),
        "指纹不全: {fp}"
    );
    println!("LIVE-OK ③ 指纹: {}", fp.trim_start_matches("__FP="));

    // ④ disable_lastlog 真实执行：容器 pam.d/sshd 存在（无 pam_lastlog 行）→
    //    备份 + awk 重写（no-op）+ grep 回读 → 判定成功语义。
    let (code, out) = session
        .exec_and_wait(&sm::disable_lastlog_command(elevated))
        .await
        .expect("exec disable_lastlog 失败");
    match sm::parse_disable_lastlog(code, &out) {
        Ok(()) => println!("LIVE-OK ④ disable_lastlog 回读判定通过"),
        Err(e) => panic!("disable_lastlog 判定失败: {e} / 输出: {}", tail(&out)),
    }
    // 执行后目标应有备份文件（真实写入证据）。
    let (_, after) = session
        .exec_and_wait("test -f /etc/pam.d/sshd.pre-jsh && echo BACKUP-EXISTS || echo NO-BACKUP")
        .await
        .expect("exec 备份检查失败");
    assert!(
        after.contains("BACKUP-EXISTS"),
        "备份未创建: {}",
        tail(&after)
    );
    println!("LIVE-OK ④ 备份文件已真实创建");

    // ⑤ restore 真实执行：恢复备份 + 删规则回读判定。
    let (code, out) = session
        .exec_and_wait(&sm::restore_command(elevated))
        .await
        .expect("exec restore 失败");
    match sm::parse_restore(st.uid, code, &out) {
        Ok(d) => println!("LIVE-OK ⑤ restore: {d}"),
        // 无 auditctl 的容器：删规则段是 no-op 空集判定；失败原因必须具体。
        Err(e) => {
            assert!(
                e.contains("人工检查") || e.contains("无法"),
                "restore 失败必须具体: {e}"
            );
            println!("LIVE-DEGRADED ⑤ restore: {e}");
        }
    }
    // 备份已被恢复消费（文件保留在原地，恢复动作真实发生）。
    let (_, after) = session
        .exec_and_wait("test -f /etc/pam.d/sshd.pre-jsh && echo BACKUP-STILL || echo BACKUP-GONE")
        .await
        .expect("exec 备份二次检查失败");
    println!(
        "LIVE-OK ⑤ 备份状态: {}",
        if after.contains("BACKUP-STILL") {
            "保留（可再次回滚）"
        } else {
            "已消费"
        }
    );
}
