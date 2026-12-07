//! 真机验证「服务端修改」的**写入路径**（默认忽略）。
//!
//! `ram_live.rs` 只验证查询；本测试先把 `DisableRestrictedAdmin` 经同一 MS-RRP
//! 通道预置为 1（禁用），再调用产品函数 `enable_restricted_admin` 一键写回 0，
//! 并独立回读确认——真正覆盖 `BaseRegSetValue`（opnum 22）与写后验证。
//! 任何失败路径都会尽力把值恢复为 0（初始状态）。
//!
//! 环境变量：SMB_HOST / SMB_USER / SMB_PASS（或 SMB_HASH）/ SMB_DOMAIN
//! 运行：cargo test -p jsh-smb --test ram_write_live -- --ignored --nocapture

use jsh_smb::ram::DISABLED_DWORD;
use jsh_smb::{
    enable_restricted_admin, restricted_admin_status, RamStatus, SmbSecret, SmbTarget, LSA_SUBKEY,
    VALUE_NAME,
};

mod common;
use common::{env_optional, env_required};

/// 从环境变量构造目标；主机/账号/凭证任一缺失返回 None（测试直接跳过）。
fn target() -> Option<SmbTarget> {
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

/// 32 位十六进制 NT hash → 16 字节（允许空格/冒号/连字符分隔和 0x/$NTLM$: 前缀）。
fn nt_hash_bytes(raw: &str) -> [u8; 16] {
    let hex: String = raw
        .trim()
        .trim_start_matches("$NTLM$:")
        .trim_start_matches("0x")
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    assert_eq!(hex.len(), 32, "NT hash 必须为 32 位十六进制");
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("合法十六进制");
    }
    out
}

/// 直接经 MS-RRP 把开关写成 `value`（用于制造「禁用」前置状态与失败恢复）。
async fn rrp_set(target: &SmbTarget, value: u32) -> Result<(), String> {
    let mut client = smb2_client::SmbClient::connect(&target.host)
        .await
        .map_err(|e| format!("SMB 连接失败: {e:?}"))?;
    let login = match &target.secret {
        SmbSecret::Password(p) => {
            client
                .login(&target.host, &target.domain, &target.username, p)
                .await
        }
        SmbSecret::NtHash(h) => {
            let bytes = nt_hash_bytes(h);
            client
                .login_hash(&target.host, &target.domain, &target.username, &bytes)
                .await
        }
    };
    login.map_err(|e| format!("SMB 认证失败: {e:?}"))?;
    client
        .tree_connect(&format!("\\\\{}\\IPC$", target.host))
        .await
        .map_err(|e| format!("连接 IPC$ 失败: {e:?}"))?;
    let bound = match &target.secret {
        SmbSecret::Password(p) => {
            dcerpc::rrp::RegistryClient::connect(
                &mut client,
                &target.domain,
                &target.username,
                p,
                &target.host,
            )
            .await
        }
        SmbSecret::NtHash(h) => {
            let bytes = nt_hash_bytes(h);
            dcerpc::rrp::RegistryClient::connect_hash(
                &mut client,
                &target.domain,
                &target.username,
                &bytes,
                &target.host,
            )
            .await
        }
    };
    let mut reg = bound.map_err(|e| format!("绑定 winreg 失败: {e}"))?;
    reg.write_dword(LSA_SUBKEY, VALUE_NAME, value)
        .await
        .map_err(|e| format!("写注册表失败: {e}"))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn restricted_admin_write_path() {
    let Some(t) = target() else {
        return;
    };
    // 1) 先预置为「禁用」，确保产品函数必须真正写入。
    rrp_set(&t, DISABLED_DWORD).await.expect("预置禁用状态失败");
    let mid = restricted_admin_status(&t).await.expect("预置后查询失败");
    assert_eq!(mid, RamStatus::Disabled, "预置后应为已禁用");
    println!("[ram-write] 已预置为禁用，调用产品函数一键启用…");

    // 2) 产品函数：查询 → BaseRegSetValue(0) → 回读验证。
    let outcome = enable_restricted_admin(&t).await;
    let final_status = restricted_admin_status(&t).await;
    println!(
        "[ram-write] 产品函数结果: {:?}；独立复查: {:?}",
        outcome.as_ref().map(|o| (o.before, o.after, o.changed)),
        final_status.as_ref().map(|s| s.label())
    );

    match outcome {
        Ok(o) => {
            assert_eq!(o.before, RamStatus::Disabled);
            assert_eq!(o.after, RamStatus::Enabled);
            assert!(o.changed, "预置禁用后应发生真实写入");
        }
        Err(e) => {
            let _ = rrp_set(&t, 0).await;
            panic!("enable_restricted_admin 失败: {e}");
        }
    }
    assert_eq!(
        final_status.expect("最终查询失败"),
        RamStatus::Enabled,
        "独立复查应已启用"
    );
}
