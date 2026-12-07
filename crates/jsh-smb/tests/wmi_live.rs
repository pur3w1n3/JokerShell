//! 真机 WMI pass-the-hash 命令执行验证（默认忽略）。
//! 参考 wmiexec-pro 链路：hash → DCOM 激活 → IWbemLevel1Login → Win32_Process.Create。
//! 注意：dcerpc 的 wmi_exec 返回的是 RPC 调用码（HRESULT），不是 WMI 方法的 ReturnValue；
//! 验证真实执行需检查远端文件（见 README / 环境变量说明）。

use jsh_smb::exec_with_hash;
use std::time::Duration;

mod common;
use common::{env_optional, env_required};

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn wmi_exec_via_nthash() {
    let Some(host) = env_required("SMB_HOST") else {
        return;
    };
    let Some(user) = env_required("SMB_USER") else {
        return;
    };
    let Some(hash) = env_required("SMB_HASH") else {
        return;
    };
    let domain = env_optional("SMB_DOMAIN").unwrap_or_default();
    let cmd = env_optional("WMI_CMD").unwrap_or_else(|| {
        r"cmd.exe /Q /c echo JSH_PTH_OK > C:\Users\Public\jsh_pth_test.txt".to_string()
    });

    println!("[wmi] 用 hash 在 {host} 执行: {cmd}");
    let r = tokio::time::timeout(
        Duration::from_secs(60),
        exec_with_hash(&host, &domain, &user, &hash, &cmd),
    )
    .await;
    match r {
        Ok(Ok(hr)) => {
            println!("[wmi] RPC HRESULT = 0x{hr:08x}");
            assert_eq!(hr, 0, "WMI RPC 调用失败");
        }
        Ok(Err(e)) => panic!("WMI 执行失败: {e}"),
        Err(_) => panic!("WMI 执行超时"),
    }
    // 真实执行证据需检查远端文件（C:\Users\Public\jsh_pth_test.txt）。
}
