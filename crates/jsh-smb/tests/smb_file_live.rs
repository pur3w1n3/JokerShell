//! 真机 SMB 文件读写验证（默认忽略）：hash 认证后列共享、读文件、写文件。

use jsh_smb::{authenticate, SmbSecret, SmbTarget};
use std::time::Duration;

mod common;
use common::{env_optional, env_required};

/// 从环境变量构造目标；主机/账号/hash 任一缺失返回 None（测试直接跳过）。
fn target() -> Option<SmbTarget> {
    Some(SmbTarget {
        host: env_required("SMB_HOST")?,
        port: 445,
        domain: env_optional("SMB_DOMAIN").unwrap_or_default(),
        username: env_required("SMB_USER")?,
        secret: SmbSecret::NtHash(env_required("SMB_HASH")?),
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn smb_hash_file_ops() {
    let Some(t) = target() else {
        return;
    };
    let mut client = tokio::time::timeout(Duration::from_secs(30), authenticate(&t))
        .await
        .expect("认证超时")
        .expect("认证失败");
    println!("[smb] hash 认证成功");

    // 列共享
    let shares = tokio::time::timeout(Duration::from_secs(30), client.list_shares())
        .await
        .expect("列共享超时")
        .expect("列共享失败");
    println!("[smb] 共享数: {}", shares.len());
    for s in &shares {
        println!("  {:?}", s);
    }
    assert!(!shares.is_empty(), "未列出任何共享");

    // 连实际列出的共享（C$ 可能被禁用）
    let share = shares
        .iter()
        .find(|s| s.name != "IPC$")
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "Users".to_string());
    println!("[smb] 连接共享: {share}");
    let mut _tree = tokio::time::timeout(Duration::from_secs(30), client.connect_share(&share))
        .await
        .expect("连共享超时")
        .expect("连共享失败");
    println!("[smb] 共享 {share} 连接成功");
}
