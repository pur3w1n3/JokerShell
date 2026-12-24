//! 旧数据目录 / 凭证引用 / keyring → 本地加密保险库的一次性迁移。
//!
//! 从 `app/src/main.rs` 抽取的纯业务逻辑：不依赖 Tauri，供 `AppService` 初始化时按选项调用。

use jsh_core::{Credential, CredentialRef, CredentialStore, Secret};
use jsh_store::{AppStore, KeyringCredentialStore, Vault};

use crate::data_migration::{
    execute_data_migration, legacy_data_dirs, DataMigrationOptions, MigrationError, MigrationReport,
};

/// 是否执行旧目录文件复制迁移。
///
/// 自检/冒烟使用临时数据目录；`--mcp-server` 通常由 AI 客户端在后台拉起，
/// 不得静默把用户目录里的真实旧数据复制/改写进正式数据目录
/// （需要迁移时先正常启动一次 GUI）。
pub fn legacy_copy_enabled(selftest_mode: bool, smoke: bool, mcp_server: bool) -> bool {
    !selftest_mode && !smoke && !mcp_server
}

/// 是否执行凭证引用/明文密码/keyring 等一次性迁移。同样在 MCP 服务端模式跳过。
pub fn credential_migration_enabled(selftest_mode: bool, mcp_server: bool) -> bool {
    !selftest_mode && !mcp_server
}

/// 安全复制旧目录数据到目标数据目录（新 API，返回错误/报告）。
///
/// - 自动发现候选：`JSH_LEGACY_DATA_DIR`、`%LOCALAPPDATA%\\JokerShell|JockerShell`、
///   可执行文件旁便携 `data/`；也可直接调用 [`execute_data_migration`] 指定源目录。
/// - 目标已存在数据库时保持旧行为不迁移（返回 `Ok(None)`）。
/// - 使用 SQLite 一致性备份 + 暂存校验 + 失败回滚；默认冲突策略为 `Fail`：
///   目标已有任何关联条目（DB / vault.key / known_hosts / layout / sessions 等，
///   包括目标中源不存在的残留条目）时整组中止且不修改目标，禁止静默混合数据。
///   如需覆盖请由桌面显式调用 `execute_data_migration` 并选择 `Overwrite`。
pub fn copy_legacy_files_report(
    data_dir: &std::path::Path,
    db_path: &std::path::Path,
) -> Result<Option<MigrationReport>, MigrationError> {
    if db_path.exists() {
        return Ok(None);
    }
    let options = DataMigrationOptions::default();
    for legacy_dir in legacy_data_dirs(Some(data_dir)) {
        if !legacy_dir.is_dir() {
            continue;
        }
        let has_db = ["jokershell.db", "jockershell.db"]
            .iter()
            .any(|n| legacy_dir.join(n).is_file());
        if !has_db {
            continue;
        }
        match execute_data_migration(&legacy_dir, data_dir, options.clone()) {
            Ok(report) => {
                tracing::info!(
                    "已从 {} 安全迁移旧数据到 {}（状态={}，条目={}，跳过={}）",
                    legacy_dir.display(),
                    data_dir.display(),
                    report.status,
                    report.items.len(),
                    report.skipped.len()
                );
                return Ok(Some(report));
            }
            Err(e) => {
                tracing::error!(
                    "迁移旧数据失败（{} → {}）: {e}",
                    legacy_dir.display(),
                    data_dir.display()
                );
                return Err(e);
            }
        }
    }
    Ok(None)
}

/// 旧入口兼容包装：保留原函数名/参数，返回可靠错误（冲突时目标与源均不被修改）。
pub fn copy_legacy_files(
    data_dir: &std::path::Path,
    db_path: &std::path::Path,
) -> Result<Option<MigrationReport>, MigrationError> {
    copy_legacy_files_report(data_dir, db_path)
}

/// 把旧 `jockershell:` 前缀的凭证引用 + keyring 条目一次性转成新 `jokershell:` 命名。
/// 迁移后运行时不再读取旧服务名；失败条目保持原样，下次启动仍可重试。
pub fn migrate_credential_refs(store: &AppStore) {
    const OLD: &str = "jockershell:";
    const NEW: &str = "jokershell:";
    let mut old_refs: Vec<String> = Vec::new();
    let mut new_refs: Vec<String> = Vec::new();
    for p in store.profiles() {
        if let Some(rest) = p.credential_ref.as_str().strip_prefix(OLD) {
            old_refs.push(p.credential_ref.as_str().to_string());
            new_refs.push(format!("{NEW}{rest}"));
        }
        for r in &p.extra_credentials {
            if let Some(rest) = r.as_str().strip_prefix(OLD) {
                old_refs.push(r.as_str().to_string());
                new_refs.push(format!("{NEW}{rest}"));
            }
        }
    }
    if old_refs.is_empty() {
        return;
    }
    let migrated = jsh_store::keyring_store::migrate_legacy_entries(&old_refs, &new_refs);
    let migrated_set: std::collections::HashSet<String> = migrated.into_iter().collect();
    let mut profiles_changed = 0usize;
    for mut p in store.profiles() {
        let mut changed = false;
        if let Some(rest) = p.credential_ref.as_str().strip_prefix(OLD) {
            let nr = format!("{NEW}{rest}");
            if migrated_set.contains(&nr) {
                p.credential_ref = CredentialRef::new(nr);
                changed = true;
            }
        }
        let mut extras = Vec::new();
        for r in &p.extra_credentials {
            if let Some(rest) = r.as_str().strip_prefix(OLD) {
                let nr = format!("{NEW}{rest}");
                if migrated_set.contains(&nr) {
                    extras.push(CredentialRef::new(nr));
                    changed = true;
                    continue;
                }
            }
            extras.push(r.clone());
        }
        p.extra_credentials = extras;
        if changed && store.upsert_profile(&p).is_ok() {
            profiles_changed += 1;
        }
    }
    if profiles_changed > 0 {
        tracing::info!("已迁移 {profiles_changed} 个连接的凭证引用到新命名");
    }
}

/// 一次性迁移：旧 profile 里明文保存的代理密码转存 keyring，profile 只留引用。
/// 已是引用、空密码或写入失败则原样保留，下次启动可重试。
pub fn migrate_plaintext_proxy_passwords(store: &AppStore) {
    let mut migrated = 0usize;
    for mut p in store.profiles() {
        let Some(px) = p.options.proxy.as_mut() else {
            continue;
        };
        let Some(pw) = px.password.as_deref() else {
            continue;
        };
        if pw.is_empty() || pw.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX) {
            continue;
        }
        let pw_owned = pw.to_string();
        let username = px.username.clone().unwrap_or_default();
        let r = CredentialRef::new(format!(
            "{}{}",
            jsh_core::PROXY_PASSWORD_REF_PREFIX,
            p.id.get()
        ));
        if store
            .put_credential(
                &r,
                &Credential {
                    username,
                    secret: Secret::Password(pw_owned),
                },
            )
            .is_ok()
        {
            px.password = Some(r.as_str().to_string());
            if store.upsert_profile(&p).is_ok() {
                migrated += 1;
            }
        }
    }
    if migrated > 0 {
        tracing::info!("已迁移 {migrated} 个连接的代理密码到加密凭证后端");
    }
}

/// 一次性迁移：老版本存在系统 keyring 的凭证复制到默认保险库。
/// 默认后端改为保险库后，若不做这一步，升级用户会看到「所有密码都丢了」。
/// 只复制不删除 keyring 条目，迁移可逆；已存在于保险库的引用不覆盖。
/// 返回成功迁移的条目数。
pub fn migrate_keyring_credentials_to_vault(store: &AppStore, vault: &Vault) -> usize {
    // 懒加载模型下启动时不预解锁：只要凭证引擎就绪（内存 DK 或本地 vault.key 有效），
    // 首次 vault.get 会按需加载 DK；此守卫只排除确实不可用/未初始化的保险库。
    if !vault.is_ready() {
        return 0;
    }
    let keyring = KeyringCredentialStore::new();
    let mut refs: Vec<CredentialRef> = Vec::new();
    for p in store.profiles() {
        refs.push(p.credential_ref.clone());
        refs.extend(p.extra_credentials.iter().cloned());
        if let Some(pw) = p
            .options
            .proxy
            .as_ref()
            .and_then(|px| px.password.as_deref())
        {
            if pw.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX) {
                refs.push(CredentialRef::new(pw));
            }
        }
    }
    let mut migrated = 0usize;
    for r in refs {
        // 保险库已有该引用（用户新建/已迁移过）时不覆盖。
        if vault.get(&r).is_ok() {
            continue;
        }
        if let Ok(cred) = keyring.get(&r) {
            if vault.put(&r, &cred).is_ok() {
                migrated += 1;
            }
        }
    }
    if migrated > 0 {
        tracing::info!("已从系统密钥环迁移 {migrated} 条凭证到保险库（原条目保留）");
    }
    migrated
}

/// 把旧 `jockershell:` 前缀的凭证引用迁移到新命名（供 lib 根路径调用兼容）。
pub fn migrate_legacy_credential_refs(store: &AppStore) {
    migrate_credential_refs(store);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        old: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set_legacy(dir: &std::path::Path) -> Self {
            let old = std::env::var_os("JSH_LEGACY_DATA_DIR");
            std::env::set_var("JSH_LEGACY_DATA_DIR", dir);
            Self { old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var("JSH_LEGACY_DATA_DIR", v),
                None => std::env::remove_var("JSH_LEGACY_DATA_DIR"),
            }
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "jsh-legacy-migration-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_source_db(source: &std::path::Path) {
        use jsh_store::{ProfileRepository, SqliteStore};
        let sqlite = SqliteStore::open(source.join("jokershell.db")).unwrap();
        let p = jsh_core::ConnectionProfile::new("Legacy", jsh_core::Protocol::Ssh, "10.0.0.9", 22);
        sqlite.upsert(&p).unwrap();
    }

    #[test]
    fn copy_legacy_files_defaults_to_fail_on_related_target_files() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = temp_dir("conflict");
        let source = root.join("source");
        let target = root.join("target");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(target.join("logs")).unwrap();
        make_source_db(&source);
        std::fs::write(source.join("known_hosts"), b"new-hosts").unwrap();
        std::fs::write(source.join("vault.key"), b"new-vault").unwrap();
        let source_db = std::fs::read(source.join("jokershell.db")).unwrap();
        std::fs::write(target.join("known_hosts"), b"old-hosts").unwrap();
        std::fs::write(target.join("vault.key"), b"old-vault").unwrap();
        std::fs::write(target.join("layout.json"), b"{\"old\":1}").unwrap();
        std::fs::write(target.join("logs").join("keep.log"), b"old-log").unwrap();
        let _guard = EnvGuard::set_legacy(&source);

        let db_path = target.join("jokershell.db");
        let err = copy_legacy_files_report(&target, &db_path).unwrap_err();
        assert!(matches!(err, MigrationError::Conflict(_)), "{err}");
        // 旧入口同样返回可靠错误，且目标/源均未被修改。
        let err2 = copy_legacy_files(&target, &db_path).unwrap_err();
        assert!(matches!(err2, MigrationError::Conflict(_)), "{err2}");
        assert_eq!(
            std::fs::read(target.join("known_hosts")).unwrap(),
            b"old-hosts"
        );
        assert_eq!(
            std::fs::read(target.join("vault.key")).unwrap(),
            b"old-vault"
        );
        assert_eq!(
            std::fs::read(target.join("layout.json")).unwrap(),
            b"{\"old\":1}"
        );
        assert_eq!(
            std::fs::read(target.join("logs").join("keep.log")).unwrap(),
            b"old-log"
        );
        assert!(!db_path.exists());
        assert!(!target
            .join(crate::data_migration::MIGRATION_MARKER_FILE)
            .exists());
        assert_eq!(
            std::fs::read(source.join("jokershell.db")).unwrap(),
            source_db
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_legacy_files_report_migrates_clean_target() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = temp_dir("clean");
        let source = root.join("source");
        let target = root.join("target");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        make_source_db(&source);
        std::fs::write(source.join("known_hosts"), b"new-hosts").unwrap();
        let _guard = EnvGuard::set_legacy(&source);
        let db_path = target.join("jokershell.db");
        let report = copy_legacy_files(&target, &db_path)
            .unwrap()
            .expect("应迁移成功");
        assert_eq!(report.status, "completed");
        assert!(db_path.is_file());
        assert_eq!(
            std::fs::read(target.join("known_hosts")).unwrap(),
            b"new-hosts"
        );
        // 已有目标 DB 时旧入口保持幂等返回 Ok(None)。
        let again = copy_legacy_files_report(&target, &db_path).unwrap();
        assert!(again.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
