//! 系统密钥环凭证存储（满足 docs/00 §4：凭证入 keyring，禁止明文落盘）。
//!
//! 凭证以 JSON 序列化后写入操作系统凭证存储：
//! - Windows: Windows Credential Manager
//! - macOS: Keychain Services
//! - Linux: Secret Service (dbus)
//!
//! 操作系统负责加密；明文永不进入 SQLite 或日志。

use jsh_core::{Credential, CredentialRef, CredentialStore, DomainError, Result};

const SERVICE: &str = "jokershell";
/// 旧服务名，仅用于一次性迁移（迁移完成后运行时不再读取）。
const LEGACY_SERVICE: &str = "jockershell";
/// 旧版主口令保险库的数据密钥专用 keyring 条目（遗留，运行时已不再读写）：
/// 自动解锁现由 `local_key` 模块把 DK 存到程序数据目录的 `vault.key`。
/// 保留此常量与下方函数仅供旧数据/工具兼容；keyring 中的 DK 可能与数据库不匹配，
/// 新逻辑绝不再用它来尝试恢复解锁，否则会导致反复要求主口令。
const AUTO_UNLOCK_USER: &str = "jokershell:auto-unlock";

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    // 只接受 ASCII：&str 的字节切片必须落在 UTF-8 字符边界上，否则会 panic。
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in text.as_bytes().chunks_exact(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// 【遗留接口】保存 DK 到系统凭据库。自动解锁已改用 `local_key::save_dk`，
/// 生产代码不再调用此函数；仅为旧数据/工具兼容保留。
pub fn save_auto_unlock_key(key: &[u8; 32]) -> Result<()> {
    keyring::Entry::new(SERVICE, AUTO_UNLOCK_USER)
        .map_err(|e| DomainError::storage(format!("访问系统凭据库失败: {e}")))?
        .set_password(&hex(key))
        .map_err(|e| DomainError::storage(format!("保存自动解锁密钥失败: {e}")))
}

/// 【遗留接口】读取系统凭据库中的 DK；不存在或后端不可用返回 None。
/// 生产代码不再调用（keyring 中的旧 DK 可能与数据库不匹配）。
pub fn load_auto_unlock_key() -> Option<[u8; 32]> {
    let raw = keyring::Entry::new(SERVICE, AUTO_UNLOCK_USER)
        .ok()?
        .get_password()
        .ok()?;
    unhex(&raw)
}

/// 【遗留接口】清除系统凭据库中的旧 DK。如需清除当前自动解锁凭证，
/// 应使用 `local_key::clear_dk(data_dir)`。
pub fn clear_auto_unlock_key() -> Result<()> {
    keyring::Entry::new(SERVICE, AUTO_UNLOCK_USER)
        .map_err(|e| DomainError::storage(format!("访问系统凭据库失败: {e}")))?
        .delete_credential()
        .map_err(|e| DomainError::storage(format!("清除自动解锁密钥失败: {e}")))
}

/// 一次性迁移：把旧服务名 `jockershell` 下的凭证条目复制到新服务名，
/// 复制成功后尽力删除旧条目，返回成功迁移的新引用列表。
/// keyring v1 无法枚举条目，调用方需从数据库提供引用对。
pub fn migrate_legacy_entries(old_refs: &[String], new_refs: &[String]) -> Vec<String> {
    let mut done = Vec::new();
    for (old, new) in old_refs.iter().zip(new_refs.iter()) {
        let Ok(old_entry) = keyring::Entry::new(LEGACY_SERVICE, old) else {
            continue;
        };
        let Ok(raw) = old_entry.get_password() else {
            continue;
        };
        let Ok(new_entry) = keyring::Entry::new(SERVICE, new) else {
            continue;
        };
        if new_entry.set_password(&raw).is_ok() {
            // 回读确认新条目确实落库后才删除旧条目：任何一步中断都不会丢凭证
            // （最坏情况新旧各一份，下次迁移幂等重试）。
            match new_entry.get_password() {
                Ok(readback) if readback == raw => {}
                Ok(_) => {
                    eprintln!("[jsh-store] 新 keyring 凭证回读不一致，保留旧条目（{new}）");
                    continue;
                }
                Err(e) => {
                    eprintln!("[jsh-store] 新 keyring 凭证回读失败，保留旧条目（{new}）: {e}");
                    continue;
                }
            }
            // 删除失败不影响迁移结果（下次可重试）；仅记录日志避免静默残留。
            if let Err(e) = old_entry.delete_credential() {
                eprintln!("[jsh-store] 清理旧 keyring 凭证条目失败（{old}）: {e}");
            }
            done.push(new.clone());
        }
    }
    done
}

/// 基于系统密钥环的凭证仓储。
#[derive(Default)]
pub struct KeyringCredentialStore;

impl KeyringCredentialStore {
    pub fn new() -> Self {
        Self
    }

    /// 检测当前平台是否有可用的凭证存储后端。
    pub fn available() -> bool {
        keyring::Entry::store_status().is_ok()
    }

    fn entry(key: &CredentialRef) -> Result<keyring::Entry> {
        keyring::Entry::new(SERVICE, key.as_str())
            .map_err(|e| DomainError::storage(format!("访问系统密钥环失败: {e}")))
    }
}

impl CredentialStore for KeyringCredentialStore {
    fn get(&self, key: &CredentialRef) -> Result<Credential> {
        let raw = match Self::entry(key)?.get_password() {
            Ok(raw) => raw,
            // NoEntry 必须映射为「确定不存在」，不能与后端不可用混为一谈。
            Err(keyring::Error::NoEntry) => return Err(DomainError::user("未找到凭证")),
            Err(e) => return Err(DomainError::storage(format!("读取凭证失败: {e}"))),
        };
        serde_json::from_str(&raw).map_err(|e| DomainError::storage(format!("解析凭证失败: {e}")))
    }

    fn put(&self, key: &CredentialRef, value: &Credential) -> Result<()> {
        // 凭证仅写入系统密钥环，绝不写入 SQLite 或日志文件。
        let raw = serde_json::to_string(value)
            .map_err(|e| DomainError::storage(format!("序列化凭证失败: {e}")))?;
        Self::entry(key)?
            .set_password(&raw)
            .map_err(|e| match e {
                keyring::Error::TooLong(attr, limit) => DomainError::user(format!(
                    "凭证超出系统密钥环长度限制（{attr} 最大 {limit} 字符），请拆分或改用主口令保险库"
                )),
                other => DomainError::storage(format!("写入凭证失败（可能超出系统密钥环大小限制）: {other}")),
            })
    }

    fn delete(&self, key: &CredentialRef) -> Result<()> {
        Self::entry(key)?
            .delete_credential()
            .map_err(|e| DomainError::storage(format!("删除凭证失败: {e}")))
    }

    fn list(&self) -> Result<Vec<CredentialRef>> {
        // keyring v1 API 不提供枚举；引用列表由 SQLite 的 profiles 表持有。
        // 这里返回空列表并明确说明，避免伪造数据。
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_core::{Secret, TabId};

    #[test]
    fn keyring_roundtrip_when_backend_available() {
        if !KeyringCredentialStore::available() {
            eprintln!("SKIP: 当前环境无可用系统凭证存储后端");
            return;
        }
        let store = KeyringCredentialStore::new();
        // 用唯一 key 避免与真实数据冲突。
        let key = CredentialRef::new(format!("jokershell:test:{}", TabId::next().get()));
        let cred = Credential {
            username: "tester".into(),
            secret: Secret::Password("s3cr3t-value".into()),
        };
        store.put(&key, &cred).unwrap();
        let got = store.get(&key).unwrap();
        assert_eq!(got.username, "tester");
        assert_eq!(got.secret, Secret::Password("s3cr3t-value".into()));
        store.delete(&key).unwrap();
        assert!(store.get(&key).is_err());
    }

    #[test]
    fn unhex_rejects_non_ascii_without_panicking() {
        // "你" 为 3 字节：21 个汉字 + 1 个 ASCII 恰好 64 字节，
        // 旧实现按 i*2 切 &str 会落在字符中间直接 panic。
        let bad = format!("{}a", "你".repeat(21));
        assert_eq!(bad.len(), 64);
        assert!(unhex(&bad).is_none());
        assert!(unhex("abc").is_none());
        let valid = "ab".repeat(32);
        assert_eq!(unhex(&valid), Some([0xabu8; 32]));
    }

    #[test]
    fn secret_debug_never_leaks() {
        let cred = Credential {
            username: "u".into(),
            secret: Secret::Password("hunter2".into()),
        };
        let dbg = format!("{cred:?}");
        assert!(!dbg.contains("hunter2"));
    }
}
