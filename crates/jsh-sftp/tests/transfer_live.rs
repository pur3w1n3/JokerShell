//! SFTP 上传/下载真机验证（默认忽略，需本地 Docker SSH 测试服务）。
//!
//! 真实操作：1 MiB 数据经 SFTP 写入远端 → stat 大小 → 读回逐字节比对 →
//! 列目录 → 重命名 → 删除。全部走真实 SSH/SFTP 子系统。
//!
//! 环境变量：JSH_SSH_HOST / JSH_SSH_PORT / JSH_SSH_USER / JSH_SSH_PASS
//! 运行：cargo test -p jsh-sftp --test transfer_live -- --ignored --nocapture

use jsh_core::{ConnectionProfile, Credential, FileSystem, Protocol, Secret};
use jsh_sftp::SftpFileSystem;
use jsh_ssh::SshSession;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

async fn connect() -> SshSession {
    let host = env_or("JSH_SSH_HOST", "127.0.0.1");
    let port: u16 = env_or("JSH_SSH_PORT", "2222").parse().unwrap_or(2222);
    let user = env_or("JSH_SSH_USER", "testuser");
    let pass = env_or("JSH_SSH_PASS", "testpass");
    let mut profile = ConnectionProfile::new("sftp-live", Protocol::Ssh, &host, port);
    profile.credential_ref = jsh_core::CredentialRef::new("sftp-live");
    let cred = Credential {
        username: user,
        secret: Secret::Password(pass),
    };
    SshSession::connect(&profile, &cred, 120, 40)
        .await
        .expect("SSH 连接失败（Docker 测试服务是否已启动？）")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn sftp_upload_download_roundtrip() {
    let session = connect().await;
    let fs = SftpFileSystem::from_session(&session.client_handle())
        .await
        .expect("打开 SFTP 子系统失败");

    let path = "/tmp/jsh_sftp_live.bin";
    let renamed = "/tmp/jsh_sftp_live_renamed.bin";
    // 默认 1 MiB；JSH_SFTP_TEST_MB 可加大（大文件真机验证）。
    let mb: usize = std::env::var("JSH_SFTP_TEST_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let mut data = vec![0u8; mb * 1024 * 1024];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i * 31 + 7) % 251) as u8;
    }

    fs.write(path, 0, &data).await.expect("SFTP 写入失败");
    let meta = fs.stat(path).await.expect("SFTP stat 失败");
    assert_eq!(meta.size, data.len() as u64, "远端文件大小不一致");

    // 真实下载是分块循环：单次 SFTP read 可能只返回协议允许的一块。
    let mut back = Vec::with_capacity(data.len());
    while back.len() < data.len() {
        let want = (data.len() - back.len()).min(64 * 1024);
        let chunk = fs
            .read(path, back.len() as u64, want)
            .await
            .expect("SFTP 读取失败");
        if chunk.is_empty() {
            break;
        }
        back.extend_from_slice(&chunk);
    }
    if back != data {
        let first = back.iter().zip(&data).position(|(a, b)| a != b);
        panic!(
            "上传/下载内容不一致: uploaded={} downloaded={} first_mismatch={:?}",
            data.len(),
            back.len(),
            first.map(|i| (i, back[i], data[i]))
        );
    }

    let names: Vec<String> = fs
        .readdir("/tmp")
        .await
        .expect("SFTP 列目录失败")
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(
        names.iter().any(|n| n == "jsh_sftp_live.bin"),
        "目录列表中缺少刚上传的文件"
    );

    fs.rename(path, renamed).await.expect("远端重命名失败");
    fs.remove(renamed).await.expect("远端删除失败");
    let _ = session.close().await;
}
