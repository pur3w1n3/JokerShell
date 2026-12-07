//! 真机服务端修改验证（默认忽略）：RDP 受限管理员开关直接读写（MS-RRP）。
//!
//! 链路：NT hash → SMB2 445 认证（smb2-client）→ `\PIPE\winreg` 绑定（NTLMSSP sign+seal）
//! → MS-RRP `BaseRegOpenKey`/`BaseRegSetValue`(opnum 22)/`BaseRegQueryValue`。
//! `enable_restricted_admin` 写入 `DisableRestrictedAdmin=0` 后回读验证，
//! 本测试再独立查询确认状态翻转。
//!
//! 环境变量：SMB_HOST / SMB_USER / SMB_DOMAIN / SMB_HASH（或 SMB_PASS）。
//! 前置：目标 Remote Registry 服务运行、身份为本地管理员、Win7/2008R2 需装 KB2984972。

use jsh_smb::{enable_restricted_admin, restricted_admin_status, RamStatus, SmbSecret, SmbTarget};
use std::time::Duration;

mod common;
use common::{env_optional, env_required};

/// 从环境变量构造目标；主机/账号/凭证任一缺失返回 None（测试直接跳过）。
fn target_from_env() -> Option<SmbTarget> {
    let secret = match env_optional("SMB_PASS") {
        Some(p) => SmbSecret::Password(p),
        None => SmbSecret::NtHash(env_required("SMB_HASH")?),
    };
    Some(SmbTarget {
        host: env_required("SMB_HOST")?,
        port: 445,
        domain: env_optional("SMB_DOMAIN").unwrap_or_default(),
        username: env_required("SMB_USER")?,
        secret,
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn restricted_admin_enable_via_rrp() {
    let Some(target) = target_from_env() else {
        return;
    };
    println!("[ram] 目标 {} 查询受限管理员开关…", target.host);
    let before = restricted_admin_status(&target)
        .await
        .expect("查询受限管理员开关失败（Remote Registry 服务是否运行？）");
    println!("[ram] 修改前状态: {}", before.label());

    let outcome = tokio::time::timeout(Duration::from_secs(60), enable_restricted_admin(&target))
        .await
        .expect("启用受限管理员超时")
        .expect("启用受限管理员失败");
    println!(
        "[ram] 修改结果: before={} after={} changed={}",
        outcome.before.label(),
        outcome.after.label(),
        outcome.changed
    );

    // 独立再查一次，确认状态翻转确实落盘（写后回读之外的第二次验证）。
    let after = restricted_admin_status(&target)
        .await
        .expect("复查受限管理员开关失败");
    println!("[ram] 独立复查: {}", after.label());
    assert_eq!(after, RamStatus::Enabled, "受限管理员应已启用");
}
