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
    // 设置类引用是确定性的（不存 JSON），同样迁移旧服务名下的 settings 条目。
    if let Some(raw) = store.get_raw(crate::settings::SETTINGS_KEY) {
        for new_ref in crate::settings::settings_secret_refs_for_raw(&raw) {
            if let Some(rest) = new_ref.strip_prefix(NEW) {
                old_refs.push(format!("{OLD}{rest}"));
                new_refs.push(new_ref);
            }
        }
    }
    if old_refs.is_empty() {
        return;
    }
    let migrated = jsh_store::keyring_store::migrate_legacy_entries(&old_refs, &new_refs);
    let migrated_set: std::collections::HashSet<String> = migrated.into_iter().collect();
    if migrated_set
        .iter()
        .any(|r| r.starts_with("jokershell:settings:"))
    {
        tracing::info!("已迁移旧命名下的设置类凭证条目");
    }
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
        if let Err(e) = store.compact_private_data() {
            tracing::warn!("清理旧凭证引用数据库残留失败: {e}");
        }
    }
}

/// 一次性迁移：旧 profile 里明文保存的代理密码转存 keyring，profile 只留引用；
/// 同时自动迁移旧版设置 JSON 中的明文密钥/旧 MCP 映射与孤儿设置引用。
/// 已是引用、空密码或写入失败则原样保留，下次启动/解锁可重试。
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
    // 旧版明文设置（AI key / provider key / MCP env）在凭证后端可用时自动迁移；
    // 锁定/不可用时保留明文并等待下次解锁重试。
    let settings_changed = match crate::settings::migrate_legacy_settings_secrets(store) {
        Ok(n) => n > 0,
        Err(e) => {
            tracing::debug!("迁移旧版设置明文密钥暂缓（将在解锁/后端可用后重试）: {e}");
            false
        }
    };
    // 顺带清理可枚举后端（保险库）中不再被任何设置引用的 settings 孤儿密钥，
    // 避免 `vault_export` 导出已删除/改名服务器的残留。锁定/不可用时该函数返回 0。
    let orphan_cleaned = crate::settings::cleanup_orphan_settings_secrets(store);
    if orphan_cleaned > 0 {
        tracing::info!("已清理 {orphan_cleaned} 条孤儿设置凭据");
    }
    // 只有本轮确实改写了敏感数据（代理密码或设置明文）才做 VACUUM，
    // 避免每次启动/解锁都执行高开销的截断 WAL + VACUUM。
    if migrated > 0 || settings_changed {
        if let Err(e) = store.compact_private_data() {
            tracing::warn!("迁移明文凭据后压缩数据库清除残留失败: {e}");
        }
    }
}

/// 收集 profile 相关凭证引用（主凭证、额外凭证、代理密码引用）。
fn collect_profile_credential_refs(store: &AppStore) -> Vec<CredentialRef> {
    let mut refs = Vec::new();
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
    refs
}

/// 收集设置类凭证引用（AI key / provider key / MCP env 逐项引用 + 旧版合并引用）。
fn collect_settings_credential_refs(store: &AppStore) -> Vec<CredentialRef> {
    let Some(raw) = store.get_raw(crate::settings::SETTINGS_KEY) else {
        return Vec::new();
    };
    crate::settings::settings_secret_refs_for_raw(&raw)
        .into_iter()
        .map(CredentialRef::new)
        .collect()
}

/// 凭证后端切换迁移结果统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CredentialMigrationOutcome {
    /// 写入目标后端并回读验证成功的条目数。
    pub copied: usize,
    /// 目标后端已有同名条目（无需覆盖）的数量。
    pub already_present: usize,
    /// 读取/写入/验证失败的条目数（失败条目保留在源后端，下次可重试）。
    pub failed: usize,
    /// 已确认目标存在后从源后端清理的条目数。
    pub removed_from_source: usize,
}

/// 两阶段凭证迁移：
/// 1) 先把所有缺失（或按 `overwrite_existing` 需覆盖）的条目写入目标后端并回读校验；
/// 2) 全部完成后才删除源后端对应条目。
///
/// 任一时刻崩溃都不会丢失凭证：复制阶段源数据完整保留；删除阶段目标全部已验证。
pub(crate) fn migrate_credentials_two_phase(
    source: &dyn CredentialStore,
    dest: &dyn CredentialStore,
    refs: &[CredentialRef],
    overwrite_existing: bool,
) -> CredentialMigrationOutcome {
    let mut unique: Vec<CredentialRef> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for r in refs {
        if seen.insert(r.as_str().to_string()) {
            unique.push(r.clone());
        }
    }
    let mut outcome = CredentialMigrationOutcome::default();
    let mut verified_for_delete: Vec<CredentialRef> = Vec::new();

    // ── Phase 1：复制并回读验证（此阶段绝不删除源）──
    for r in &unique {
        let src_cred = match source.get(r) {
            Ok(c) => c,
            Err(jsh_core::DomainError::UserError { .. }) => continue,
            Err(e) => {
                outcome.failed += 1;
                tracing::warn!("读取旧凭证后端条目失败（{}）: {e}", r.as_str());
                continue;
            }
        };
        let dest_existing = match dest.get(r) {
            Ok(c) => Some(c),
            Err(jsh_core::DomainError::UserError { .. }) => None,
            Err(e) => {
                // 目标后端不可用/锁定：不要当成“不存在”继续，也绝不删除源。
                outcome.failed += 1;
                tracing::warn!("读取目标凭证后端失败（{}）: {e}", r.as_str());
                continue;
            }
        };
        match dest_existing {
            Some(existing) if !overwrite_existing || existing == src_cred => {
                // 目标已存在（非覆盖模式或内容一致）：确认可读后允许清理源残留。
                outcome.already_present += 1;
                verified_for_delete.push(r.clone());
            }
            Some(_) | None => {
                if let Err(e) = dest.put(r, &src_cred) {
                    outcome.failed += 1;
                    tracing::warn!("写入目标凭证后端失败（{}）: {e}", r.as_str());
                    continue;
                }
                match dest.get(r) {
                    Ok(readback) if readback == src_cred => {
                        outcome.copied += 1;
                        verified_for_delete.push(r.clone());
                    }
                    Ok(_) => {
                        outcome.failed += 1;
                        tracing::warn!("目标凭证回读不一致，保留源条目（{}）", r.as_str());
                    }
                    Err(e) => {
                        outcome.failed += 1;
                        tracing::warn!("目标凭证回读失败，保留源条目（{}）: {e}", r.as_str());
                    }
                }
            }
        }
    }

    // ── Phase 2：目标全部提交/验证后，再清理源后端条目 ──
    for r in verified_for_delete {
        match source.delete(&r) {
            Ok(()) => outcome.removed_from_source += 1,
            Err(jsh_core::DomainError::UserError { .. }) => {}
            Err(e) => {
                tracing::warn!("清理旧凭证后端条目失败（{}）: {e}", r.as_str());
            }
        }
    }
    outcome
}

/// 一次性迁移：老版本存在系统 keyring 的凭证（含 profile 与 `jokershell:settings:*`）
/// 复制到默认保险库。默认后端改为保险库后，若不做这一步，升级用户会看到
/// 「所有密码/设置密钥都丢了」。
///
/// 采用两阶段提交：全部目标条目写入并验证后才删除 keyring 中的旧副本
/// （安全修复要求迁移完成后不把旧副本留在系统密钥环，但任何中断都不会丢数据）。
/// 已存在于保险库的引用不覆盖；返回新迁入的条目数。
pub fn migrate_keyring_credentials_to_vault(store: &AppStore, vault: &Vault) -> usize {
    // 懒加载模型下启动时不预解锁：只要凭证引擎就绪（内存 DK 或本地 vault.key 有效），
    // 首次 vault.get 会按需加载 DK；此守卫只排除确实不可用/未初始化的保险库。
    if !vault.is_ready() {
        return 0;
    }
    let keyring = KeyringCredentialStore::new();
    let mut refs = collect_profile_credential_refs(store);
    refs.extend(collect_settings_credential_refs(store));
    let outcome = migrate_credentials_two_phase(&keyring, vault, &refs, false);
    // 旧版把自动解锁 DK 存在 keyring：迁移/采纳完成后尽力清理（失败不致命）。
    if let Err(e) = jsh_store::keyring_store::clear_auto_unlock_key() {
        tracing::debug!("清理旧 keyring 自动解锁密钥失败（可能本来不存在）: {e}");
    }
    if outcome.copied > 0 || outcome.removed_from_source > 0 {
        tracing::info!(
            "已从系统密钥环迁移 {} 条凭证到保险库（已存在 {}，清理旧条目 {}，失败 {}）",
            outcome.copied,
            outcome.already_present,
            outcome.removed_from_source,
            outcome.failed
        );
    }
    outcome.copied
}

/// 反向一次性迁移：切回系统密钥环后端时，把保险库中的凭证（含设置类密钥）
/// 两阶段复制到 keyring，验证完成后再清理保险库副本。
/// 保险库未就绪（锁定/未初始化）时返回 0，绝不丢弃任何数据。
pub fn migrate_vault_credentials_to_keyring(store: &AppStore, vault: &Vault) -> usize {
    if !vault.is_ready() {
        return 0;
    }
    let keyring = KeyringCredentialStore::new();
    if !KeyringCredentialStore::available() {
        tracing::warn!("系统密钥环不可用，跳过保险库→keyring 凭证迁移");
        return 0;
    }
    let mut refs = match vault.list() {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!("列举保险库凭证失败，跳过保险库→keyring 迁移: {e}");
            return 0;
        }
    };
    refs.extend(collect_profile_credential_refs(store));
    refs.extend(collect_settings_credential_refs(store));
    let outcome = migrate_credentials_two_phase(vault, &keyring, &refs, true);
    if outcome.copied > 0 || outcome.removed_from_source > 0 {
        tracing::info!(
            "已从保险库迁移 {} 条凭证到系统密钥环（已存在 {}，清理旧条目 {}，失败 {}）",
            outcome.copied,
            outcome.already_present,
            outcome.removed_from_source,
            outcome.failed
        );
    }
    outcome.copied
}

/// 把旧 `jockershell:` 前缀的凭证引用迁移到新命名（供 lib 根路径调用兼容）。
pub fn migrate_legacy_credential_refs(store: &AppStore) {
    migrate_credential_refs(store);
}

/// 兼容/公开包装：迁移设置 JSON 中的旧版明文密钥与旧 MCP 映射引用。
pub fn migrate_legacy_settings_secrets(store: &AppStore) -> Result<usize, String> {
    crate::settings::migrate_legacy_settings_secrets(store)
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
    fn migrate_plaintext_proxy_password_removes_plaintext_residue() {
        let dir = temp_dir("proxy-compact");
        let db = dir.join("jokershell.db");
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::open(&db).unwrap());
        let creds = std::sync::Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), sqlite, creds);
        let secret = "very-unique-proxy-password-9f3a7c1e";
        let mut p =
            jsh_core::ConnectionProfile::new("px", jsh_core::Protocol::Ssh, "10.0.0.1", 22);
        p.options.proxy = Some(jsh_core::ProxyConfig {
            kind: jsh_core::ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("u".into()),
            password: Some(secret.into()),
        });
        store.upsert_profile(&p).unwrap();
        migrate_plaintext_proxy_passwords(&store);
        let got = store.profile(p.id).expect("profile 应保留");
        let px = got.options.proxy.expect("proxy 应保留");
        assert!(
            px.password
                .as_deref()
                .is_some_and(|v| v.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX)),
            "应改写为凭证引用"
        );
        drop(store);
        let mut bytes = std::fs::read(&db).unwrap();
        let mut wal = db.as_os_str().to_os_string();
        wal.push("-wal");
        bytes.extend(std::fs::read(std::path::PathBuf::from(wal)).unwrap_or_default());
        assert!(
            !bytes
                .windows(secret.len())
                .any(|w| w == secret.as_bytes()),
            "迁移后 SQLite/WAL 不应残留明文代理密码"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct CountingConfig {
        inner: std::sync::Arc<jsh_store::SqliteStore>,
        compacts: std::sync::atomic::AtomicUsize,
    }

    impl jsh_store::ConfigRepository for CountingConfig {
        fn display(&self) -> jsh_core::DisplayConfig {
            self.inner.display()
        }
        fn set_display(&self, cfg: jsh_core::DisplayConfig) -> jsh_core::Result<()> {
            self.inner.set_display(cfg)
        }
        fn get_raw(&self, key: &str) -> Option<String> {
            self.inner.get_raw(key)
        }
        fn set_raw(&self, key: &str, value: &str) -> jsh_core::Result<()> {
            self.inner.set_raw(key, value)
        }
        fn compact_private_data(&self) -> jsh_core::Result<()> {
            self.compacts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.compact_private_data()
        }
    }

    #[test]
    fn proxy_password_migration_compacts_only_when_changed() {
        let dir = temp_dir("proxy-compact-once");
        let db = dir.join("jokershell.db");
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::open(&db).unwrap());
        let config = std::sync::Arc::new(CountingConfig {
            inner: sqlite.clone(),
            compacts: std::sync::atomic::AtomicUsize::new(0),
        });
        let creds = std::sync::Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), config.clone(), creds);
        let mut p =
            jsh_core::ConnectionProfile::new("px", jsh_core::Protocol::Ssh, "10.0.0.1", 22);
        p.options.proxy = Some(jsh_core::ProxyConfig {
            kind: jsh_core::ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("u".into()),
            password: Some("plaintext-proxy-password".into()),
        });
        store.upsert_profile(&p).unwrap();
        migrate_plaintext_proxy_passwords(&store);
        assert_eq!(config.compacts.load(std::sync::atomic::Ordering::SeqCst), 1);
        // 再次启动/解锁：无迁移发生，不得每次 VACUUM。
        migrate_plaintext_proxy_passwords(&store);
        migrate_plaintext_proxy_passwords(&store);
        assert_eq!(
            config.compacts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "无数据变更时不得重复 compact"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FailingDest {
        inner: jsh_store::InMemoryCredentialStore,
        fail_key: String,
    }

    impl CredentialStore for FailingDest {
        fn get(&self, key: &CredentialRef) -> jsh_core::Result<Credential> {
            self.inner.get(key)
        }
        fn put(&self, key: &CredentialRef, value: &Credential) -> jsh_core::Result<()> {
            if key.as_str() == self.fail_key {
                return Err(jsh_core::DomainError::storage("injected put failure"));
            }
            self.inner.put(key, value)
        }
        fn delete(&self, key: &CredentialRef) -> jsh_core::Result<()> {
            self.inner.delete(key)
        }
        fn list(&self) -> jsh_core::Result<Vec<CredentialRef>> {
            self.inner.list()
        }
    }

    #[test]
    fn two_phase_credential_migration_never_deletes_uncommitted_source() {
        let source = jsh_store::InMemoryCredentialStore::default();
        let dest = FailingDest {
            inner: jsh_store::InMemoryCredentialStore::default(),
            fail_key: "jokershell:test:two-phase:2".into(),
        };
        let k1 = CredentialRef::new("jokershell:test:two-phase:1");
        let k2 = CredentialRef::new("jokershell:test:two-phase:2");
        for (k, v) in [(&k1, "one"), (&k2, "two")] {
            source
                .put(
                    k,
                    &Credential {
                        username: "u".into(),
                        secret: Secret::Password(v.into()),
                    },
                )
                .unwrap();
        }
        let outcome = migrate_credentials_two_phase(&source, &dest, &[k1.clone(), k2.clone()], false);
        assert_eq!(outcome.copied, 1);
        assert_eq!(outcome.failed, 1);
        assert_eq!(outcome.removed_from_source, 1);
        assert!(dest.get(&k1).is_ok());
        // 写入失败的条目必须完整保留在源后端（不丢凭证），可下次重试。
        assert_eq!(
            source.get(&k2).unwrap().secret,
            Secret::Password("two".into())
        );
        assert!(source.get(&k1).is_err(), "已验证提交的条目才删除源副本");

        // 成功路径：两个方向都完整搬移后再清理源。
        let source2 = jsh_store::InMemoryCredentialStore::default();
        let dest2 = jsh_store::InMemoryCredentialStore::default();
        for (k, v) in [(&k1, "a"), (&k2, "b")] {
            source2
                .put(
                    k,
                    &Credential {
                        username: "u".into(),
                        secret: Secret::Password(v.into()),
                    },
                )
                .unwrap();
        }
        let outcome = migrate_credentials_two_phase(&source2, &dest2, &[k1.clone(), k2.clone()], false);
        assert_eq!(outcome.copied, 2);
        assert_eq!(outcome.failed, 0);
        assert_eq!(outcome.removed_from_source, 2);
        assert!(dest2.get(&k1).is_ok() && dest2.get(&k2).is_ok());
        assert!(source2.get(&k1).is_err() && source2.get(&k2).is_err());
    }

    #[test]
    fn settings_secret_refs_cover_ai_provider_and_mcp_env_for_migration() {
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::in_memory().unwrap());
        let creds = std::sync::Arc::new(jsh_store::InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), sqlite, creds.clone());
        let mut settings = crate::settings::AppSettings::default();
        settings.ai.api_key = "sk-ai".into();
        settings.ai.provider = Some(jsh_ai::AiProviderConfig::Anthropic(
            jsh_ai::AnthropicConfig {
                api_key: "sk-ant".into(),
                ..Default::default()
            },
        ));
        settings.mcp_servers.push(crate::settings::McpServerConfig {
            id: "srv1".into(),
            name: "srv1".into(),
            env: [("TOKEN".to_string(), "tok".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        });
        settings.save(Some(&store)).unwrap();
        let raw = store
            .get_raw(crate::settings::SETTINGS_KEY)
            .expect("settings raw");
        let refs = crate::settings::settings_secret_refs_for_raw(&raw);
        assert!(refs.contains(&crate::settings::AI_API_KEY_REF.to_string()));
        assert!(refs.contains(&crate::settings::AI_PROVIDER_KEY_REF.to_string()));
        assert!(refs.iter().any(|r| r.contains(":mcp:") && r.contains(":env:")));
        // 综述：迁移引用集合与实际保存的凭证引用覆盖一致（含逐项 MCP ref）。
        let stored: Vec<String> = creds
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.as_str().to_string())
            .collect();
        for r in &stored {
            assert!(refs.contains(&r.to_string()), "迁移引用缺少 {r}");
        }
    }

    #[test]
    fn settings_credentials_migrate_between_keyring_and_vault_both_directions() {
        if !KeyringCredentialStore::available() {
            eprintln!("SKIP: 当前环境无可用系统凭证存储后端");
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let sqlite = std::sync::Arc::new(jsh_store::SqliteStore::in_memory().unwrap());
        let vault = std::sync::Arc::new(Vault::in_memory().unwrap());
        const PASS: &str = "correct-horse-battery";
        vault.initialize(PASS).unwrap();
        let store = AppStore::new(sqlite.clone(), sqlite, vault.clone());
        let mut settings = crate::settings::AppSettings::default();
        settings.mcp_servers.push(crate::settings::McpServerConfig {
            id: format!("mig-{stamp}"),
            name: "mig".into(),
            env: [("TOKEN".to_string(), String::new())]
                .into_iter()
                .collect(),
            ..Default::default()
        });
        store
            .set_raw(
                crate::settings::SETTINGS_KEY,
                &serde_json::to_string(&settings).unwrap(),
            )
            .unwrap();
        let refs = crate::settings::settings_secret_refs_for_raw(
            &store.get_raw(crate::settings::SETTINGS_KEY).unwrap(),
        );
        let mcp_ref = refs
            .iter()
            .find(|r| r.contains(":mcp:") && r.contains(":env:"))
            .cloned()
            .expect("应生成逐项 MCP env 引用");
        let cred_ref = CredentialRef::new(mcp_ref.clone());
        let cred = Credential {
            username: "settings".into(),
            secret: Secret::Password("cross-backend-secret".into()),
        };

        // keyring → vault
        let keyring = KeyringCredentialStore::new();
        keyring.put(&cred_ref, &cred).unwrap();
        let migrated = migrate_keyring_credentials_to_vault(&store, &vault);
        assert_eq!(migrated, 1);
        assert_eq!(vault.get(&cred_ref).unwrap(), cred);
        assert!(keyring.get(&cred_ref).is_err(), "验证迁入后清理旧 keyring 条目");

        // vault → keyring（反向）
        let migrated_back = migrate_vault_credentials_to_keyring(&store, &vault);
        assert_eq!(migrated_back, 1);
        assert_eq!(keyring.get(&cred_ref).unwrap(), cred);
        assert!(vault.get(&cred_ref).is_err(), "验证迁出后清理保险库副本");
        let _ = keyring.delete(&cred_ref);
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
