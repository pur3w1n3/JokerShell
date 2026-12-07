//! 真机 SMB pass-the-hash 验证（默认忽略）。
//! 环境变量：SMB_HOST / SMB_PORT / SMB_USER / SMB_PASS / SMB_HASH / SMB_DOMAIN

use jsh_smb::{authenticate, SmbSecret, SmbTarget};
use std::time::Duration;

mod common;
use common::{env_optional, env_required};

async fn try_auth(secret: SmbSecret, label: &str) -> Result<(), String> {
    let Some(host) = env_required("SMB_HOST") else {
        return Ok(());
    };
    let Some(username) = env_required("SMB_USER") else {
        return Ok(());
    };
    let target = SmbTarget {
        host,
        port: env_optional("SMB_PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(445),
        domain: env_optional("SMB_DOMAIN").unwrap_or_default(),
        username,
        secret,
    };
    println!("[{label}] SMB 认证 {}@{}...", target.username, target.host);
    match tokio::time::timeout(Duration::from_secs(30), authenticate(&target)).await {
        Ok(Ok(_client)) => {
            println!("[{label}] ✅ SMB 认证成功（SESSION_SETUP 通过）");
            Ok(())
        }
        Ok(Err(e)) => Err(format!("[{label}] ❌ 认证失败: {e}")),
        Err(_) => Err(format!("[{label}] ❌ 认证超时")),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn smb_live_password() {
    let Some(pass) = env_required("SMB_PASS") else {
        return;
    };
    let r = try_auth(SmbSecret::Password(pass), "password").await;
    println!("password: {r:?}");
    assert!(r.is_ok(), "密码认证失败: {r:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn smb_live_nthash() {
    let Some(hash) = env_required("SMB_HASH") else {
        return;
    };
    let r = try_auth(SmbSecret::NtHash(hash), "nthash").await;
    println!("nthash: {r:?}");
    assert!(r.is_ok(), "hash 认证失败: {r:?}");
}
