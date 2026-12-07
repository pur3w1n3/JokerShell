//! 真机测试的公共环境读取。
//!
//! 仓库内不保存任何测试机地址或凭证：主机、账号、密码、hash 一律由调用者通过
//! 环境变量提供。缺失时返回 None，测试应打印 SKIP 并直接返回。
#![allow(dead_code)]

/// 必填环境变量：缺失或空白返回 None。
pub fn env_required(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => {
            eprintln!("SKIP: 需要设置环境变量 {key}（真机信息不写入仓库）");
            None
        }
    }
}

/// 可选环境变量：缺失或空白返回 None。
pub fn env_optional(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}
