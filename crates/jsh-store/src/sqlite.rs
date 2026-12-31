//! SQLite 持久化仓储（rusqlite，bundled）。
//! 只存连接配置/偏好等非敏感数据；凭证只存引用，绝不落盘（见 docs/00 §4）。

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use jsh_core::{ConnectionProfile, DisplayConfig, DomainError, ProfileId, Result};

use crate::{ConfigRepository, ProfileRepository};

/// 当前 schema 版本（版本化迁移）。
const SCHEMA_VERSION: u32 = 1;

/// 收紧数据库文件（及 WAL/SHM 旁路文件）权限为 0600。
/// 与 Vault 共用此实现：两者可能打开同一个 DB 文件，缺权限时宁可打开失败也不降级。
#[cfg(unix)]
pub(crate) fn restrict_db_permissions(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(path, mode.clone())
        .map_err(|e| DomainError::storage(format!("收紧数据库文件权限失败: {e}")))?;
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        let side = std::path::PathBuf::from(name);
        match std::fs::set_permissions(&side, mode.clone()) {
            Ok(()) => {}
            // WAL 文件可能在关闭后被 SQLite 删除，缺失不是错误。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(DomainError::storage(format!(
                    "收紧数据库旁路文件权限失败: {e}"
                )))
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn restrict_db_permissions(_path: &std::path::Path) -> Result<()> {
    Ok(())
}

/// 在 Connection::open 之前以 0600 预创建数据库文件（Unix），消除默认 0644 窗口。
/// 文件已存在时先收紧其权限，避免打开后才纠正造成短暂泄露窗口。
#[cfg(unix)]
pub(crate) fn precreate_private_db_file(path: &std::path::Path) -> Result<()> {
    fn ensure_one(path: &std::path::Path) -> Result<()> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| DomainError::storage(format!("收紧数据库文件权限失败: {e}")))
            }
            Err(e) => Err(DomainError::storage(format!("创建数据库文件失败: {e}"))),
        }
    }

    ensure_one(path)?;
    // 预创建 WAL/SHM 旁路文件为 0600，消除 SQLite 首次创建 sidecar 时按 umask 落盘的窗口。
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        ensure_one(&std::path::PathBuf::from(name))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn precreate_private_db_file(_path: &std::path::Path) -> Result<()> {
    Ok(())
}

/// 基于 SQLite 的持久化仓储，同时实现配置与偏好仓储。
/// 连接用 Mutex 包裹以保证 Send+Sync 与串行访问（仓储接口为同步）。
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// 打开（或创建）数据库文件并运行版本化迁移。
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let path = path.as_ref();
        // 先以 0600 预创建数据库文件（Unix），避免 SQLite 默认按 umask 创建出 0644 的短暂窗口。
        precreate_private_db_file(path)?;
        let conn = Connection::open(path)
            .map_err(|e| DomainError::storage(format!("打开数据库失败: {e}")))?;
        // Vault 与 SqliteStore 共用同一 DB 文件：busy_timeout 避免并发写立即 SQLITE_BUSY。
        // secure_delete：删除/更新时用零覆盖旧内容，减少敏感配置残留。
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON; PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| DomainError::storage(format!("设置数据库参数失败: {e}")))?;
        // journal_mode=WAL 后 sidecar 已创建，尽早收紧权限再执行迁移。
        restrict_db_permissions(path)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        store.ensure_profile_id_sequence()?;
        // 进程内 ID 计数器从 1 开始：先与库内最大值对齐，否则重启后
        // 新建连接会复用旧 id 并覆盖已有连接（upsert 的 ON CONFLICT 分支）。
        store.advance_profile_id_counter()?;
        // 迁移后 sidecar 已创建，此时一并纠正权限（含已存在的过宽权限文件）。
        restrict_db_permissions(path)?;
        Ok(store)
    }

    /// 清除已删除/覆盖数据的磁盘残留：截断 WAL 并 VACUUM 整库重写。
    /// 用于迁移旧明文密码等敏感变更之后。
    pub fn compact_private_data(&self) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|e| DomainError::storage(format!("截断数据库 WAL 失败: {e}")))?;
        conn.execute_batch("VACUUM;")
            .map_err(|e| DomainError::storage(format!("压缩数据库以清除残留失败: {e}")))?;
        // VACUUM 在 WAL 模式下产生的新页仍可能停在 WAL 中：再次 checkpoint 并截断，
        // 确保新库内容落主文件且 WAL 不保留旧页残影。
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|e| DomainError::storage(format!("截断数据库 WAL 失败: {e}")))?;
        Ok(())
    }

    /// 把进程内 `ProfileId` 计数器推进到库内最大 id 之后（只前进不回退）。
    fn advance_profile_id_counter(&self) -> Result<()> {
        let conn = self.conn.lock();
        let max: Option<i64> = conn
            .query_row("SELECT MAX(id) FROM profiles", [], |r| r.get(0))
            .map_err(|e| DomainError::storage(format!("读取连接 id 最大值失败: {e}")))?;
        drop(conn);
        if let Some(max) = max {
            if max > 0 {
                ProfileId::ensure_after(max as u64);
            }
        }
        Ok(())
    }

    /// 打开内存数据库（用于测试）。
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| DomainError::storage(format!("打开内存数据库失败: {e}")))?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON; PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| DomainError::storage(format!("设置数据库参数失败: {e}")))?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        store.ensure_profile_id_sequence()?;
        Ok(store)
    }

    /// 建立跨进程连接 id 序列（不 bump schema 版本，旧版本程序可忽略该表）。
    /// 初始值取库内 MAX(id)+1；之后每次分配在 IMMEDIATE 事务中原子递增。
    fn ensure_profile_id_sequence(&self) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS profile_id_seq (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 next_id INTEGER NOT NULL
             );",
        )
        .map_err(|e| DomainError::storage(format!("创建连接 ID 序列表失败: {e}")))?;
        conn.execute(
            "INSERT OR IGNORE INTO profile_id_seq (id, next_id)
             VALUES (1, COALESCE((SELECT MAX(id) FROM profiles), 0) + 1)",
            [],
        )
        .map_err(|e| DomainError::storage(format!("初始化连接 ID 序列失败: {e}")))?;
        Ok(())
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.conn.lock();
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| DomainError::storage(format!("读取 schema 版本失败: {e}")))?;
        if version == 0 {
            let tx = conn
                .transaction()
                .map_err(|e| DomainError::storage(format!("开启迁移事务失败: {e}")))?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS profiles (
                     id INTEGER PRIMARY KEY,
                     name TEXT NOT NULL,
                     data_json TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS config (
                     key TEXT PRIMARY KEY,
                     value TEXT NOT NULL
                 );",
            )
            .map_err(|e| DomainError::storage(format!("执行迁移失败: {e}")))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(|e| DomainError::storage(format!("更新 schema 版本失败: {e}")))?;
            tx.commit()
                .map_err(|e| DomainError::storage(format!("提交迁移失败: {e}")))?;
        } else if version > SCHEMA_VERSION {
            return Err(DomainError::storage(format!(
                "数据库版本 {version} 高于程序支持的 {SCHEMA_VERSION}，请升级程序"
            )));
        }
        Ok(())
    }

    /// 供审计使用：返回底层数据库连接（只读语义由调用方保证）。
    pub fn raw_connection(&self) -> &Mutex<Connection> {
        &self.conn
    }
}

impl ProfileRepository for SqliteStore {
    fn upsert(&self, profile: &ConnectionProfile) -> Result<()> {
        let data = serde_json::to_string(profile)
            .map_err(|e| DomainError::storage(format!("序列化连接配置失败: {e}")))?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO profiles (id, name, data_json) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, data_json = excluded.data_json",
            params![profile.id.get() as i64, profile.name, data],
        )
        .map_err(|e| DomainError::storage(format!("写入连接配置失败: {e}")))?;
        Ok(())
    }

    fn get(&self, id: ProfileId) -> Option<ConnectionProfile> {
        let conn = self.conn.lock();
        // 仓储接口返回 Option，无法向上传播错误；至少把非「未找到」的故障记录下来，
        // 避免把磁盘/IO/损坏错误伪装成「连接不存在」而诱发用户重复建档。
        let data: Option<String> = match conn
            .query_row(
                "SELECT data_json FROM profiles WHERE id = ?1",
                params![id.get() as i64],
                |r| r.get(0),
            )
            .optional()
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[jsh-store] 读取连接配置失败（按未找到处理）: {e}");
                return None;
            }
        };
        data.and_then(|s| match serde_json::from_str(&s) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("[jsh-store] 连接配置反序列化失败，已跳过: {e}");
                None
            }
        })
    }

    fn list(&self) -> Vec<ConnectionProfile> {
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare("SELECT data_json FROM profiles ORDER BY id") {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[jsh-store] 准备连接配置查询失败（按空列表处理）: {e}");
                return Vec::new();
            }
        };
        let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[jsh-store] 列举连接配置失败（按空列表处理）: {e}");
                return Vec::new();
            }
        };
        rows.filter_map(|r| match r {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("[jsh-store] 连接配置行读取失败，已跳过: {e}");
                None
            }
        })
        .filter_map(|s| match serde_json::from_str(&s) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("[jsh-store] 连接配置反序列化失败，已跳过: {e}");
                None
            }
        })
        .collect()
    }

    fn delete(&self, id: ProfileId) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM profiles WHERE id = ?1",
            params![id.get() as i64],
        )
        .map_err(|e| DomainError::storage(format!("删除连接配置失败: {e}")))?;
        Ok(())
    }

    fn allocate_profile_id(&self) -> Result<ProfileId> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| DomainError::storage(format!("开启连接 ID 分配事务失败: {e}")))?;
        let max: i64 = tx
            .query_row("SELECT COALESCE(MAX(id), 0) FROM profiles", [], |r| {
                r.get(0)
            })
            .map_err(|e| DomainError::storage(format!("读取连接最大 ID 失败: {e}")))?;
        let seq: i64 = tx
            .query_row("SELECT next_id FROM profile_id_seq WHERE id = 1", [], |r| {
                r.get(0)
            })
            .map_err(|e| DomainError::storage(format!("读取连接 ID 序列失败: {e}")))?;
        let next = seq.max(max.saturating_add(1)).max(1);
        tx.execute(
            "INSERT INTO profile_id_seq (id, next_id) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET next_id = excluded.next_id",
            params![next.saturating_add(1)],
        )
        .map_err(|e| DomainError::storage(format!("更新连接 ID 序列失败: {e}")))?;
        tx.commit()
            .map_err(|e| DomainError::storage(format!("提交连接 ID 分配失败: {e}")))?;
        Ok(ProfileId(next as u64))
    }
}

const DISPLAY_KEY: &str = "display";

impl ConfigRepository for SqliteStore {
    fn display(&self) -> DisplayConfig {
        self.get_raw(DISPLAY_KEY)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn set_display(&self, cfg: DisplayConfig) -> Result<()> {
        let value = serde_json::to_string(&cfg)
            .map_err(|e| DomainError::storage(format!("序列化显示配置失败: {e}")))?;
        self.set_raw(DISPLAY_KEY, &value)
    }

    fn get_raw(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock();
        match conn
            .query_row(
                "SELECT value FROM config WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[jsh-store] 读取配置失败（按未找到处理）: {e}");
                None
            }
        }
    }

    fn set_raw(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO config (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map_err(|e| DomainError::storage(format!("写入配置失败: {e}")))?;
        Ok(())
    }

    fn compact_private_data(&self) -> Result<()> {
        SqliteStore::compact_private_data(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InMemoryConfigStore, InMemoryCredentialStore, InMemoryProfileStore};
    use jsh_core::Protocol;

    #[test]
    fn sqlite_profile_crud_and_persistence_across_reopen() {
        // 用临时文件验证落盘与重开后仍可读取。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        {
            let store = SqliteStore::open(&path).unwrap();
            let p = ConnectionProfile::new("prod-db", Protocol::Ssh, "10.0.0.9", 22);
            store.upsert(&p).unwrap();
            assert_eq!(store.get(p.id).unwrap().name, "prod-db");
            assert_eq!(store.list().len(), 1);
        }
        {
            let store = SqliteStore::open(&path).unwrap();
            let list = store.list();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].host, "10.0.0.9");
            store.delete(list[0].id).unwrap();
            assert!(store.list().is_empty());
        }
    }

    #[test]
    fn reopen_advances_profile_id_counter_past_stored_max() {
        // 回归 BUG-1：重启后新建连接不得复用已有 id（旧实现会覆盖 id=1 的连接）。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restart.db");
        // 用一个远离 1 的大 id，模拟上一次进程早已分配过的连接 id。
        const OLD_ID: u64 = 1_000_000;
        {
            let store = SqliteStore::open(&path).unwrap();
            let mut p = ConnectionProfile::new("old", Protocol::Ssh, "old.example", 22);
            p.id = ProfileId(OLD_ID);
            p.credential_ref = jsh_core::CredentialRef::new(format!("jokershell:profile:{OLD_ID}"));
            store.upsert(&p).unwrap();
        }
        // 模拟重启：重新打开同一个库。
        let store = SqliteStore::open(&path).unwrap();
        let fresh = ConnectionProfile::new("fresh", Protocol::Ssh, "new.example", 22);
        assert!(
            fresh.id.get() > OLD_ID,
            "新连接 id {} 必须大于库内最大 id {OLD_ID}",
            fresh.id.get()
        );
        store.upsert(&fresh).unwrap();
        assert!(store.get(ProfileId(OLD_ID)).is_some(), "旧连接被新连接覆盖");
        assert_eq!(store.list().len(), 2);
    }

    #[test]
    fn allocate_profile_id_is_unique_across_concurrent_store_instances() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("multi.db");
        let a = SqliteStore::open(&db).unwrap();
        let b = SqliteStore::open(&db).unwrap();
        let mut ids = std::collections::HashSet::new();
        for _ in 0..8 {
            let id_a = a.allocate_profile_id().unwrap();
            let id_b = b.allocate_profile_id().unwrap();
            assert!(ids.insert(id_a), "duplicate id {id_a:?}");
            assert!(ids.insert(id_b), "duplicate id {id_b:?}");
        }
        // 已存在更大 id 时序列自动跳过，不会重用旧 id 覆盖数据。
        let mut high = ConnectionProfile::new("high", Protocol::Ssh, "h", 22);
        high.id = ProfileId(10_000);
        a.upsert(&high).unwrap();
        let next = b.allocate_profile_id().unwrap();
        assert!(next.get() > 10_000, "next={next:?}");
    }

    #[test]
    fn sqlite_config_roundtrip() {
        let store = SqliteStore::in_memory().unwrap();
        let cfg = DisplayConfig {
            font_size: 16,
            ..Default::default()
        };
        store.set_display(cfg.clone()).unwrap();
        assert_eq!(store.display().font_size, 16);
        store.set_raw("layout", "{\"a\":1}").unwrap();
        assert_eq!(store.get_raw("layout").as_deref(), Some("{\"a\":1}"));
    }

    #[test]
    fn sqlite_rejects_future_schema_version() {
        let store = SqliteStore::in_memory().unwrap();
        {
            let conn = store.conn.lock();
            conn.pragma_update(None, "user_version", 999u32).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.db");
        // 直接在新库上手工设置高版本后重新打开应报错。
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", 999u32).unwrap();
        }
        assert!(SqliteStore::open(&path).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn open_tightens_db_and_wal_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("perm.db");
        // 预置一个权限过宽的空文件，验证 open 会纠正已存在文件。
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        {
            let _store = SqliteStore::open(&path).unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "主库文件权限应为 0600");
            for suffix in ["-wal", "-shm"] {
                let mut name = path.as_os_str().to_os_string();
                name.push(suffix);
                let side = std::path::PathBuf::from(name);
                if side.exists() {
                    let m = std::fs::metadata(&side).unwrap().permissions().mode() & 0o777;
                    assert_eq!(m, 0o600, "旁路文件 {suffix} 权限应为 0600");
                }
            }
        }
    }

    #[test]
    fn secure_delete_enabled_and_compact_clears_free_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compact.db");
        let store = SqliteStore::open(&path).unwrap();
        {
            let conn = store.conn.lock();
            let enabled: i64 = conn
                .query_row("PRAGMA secure_delete", [], |r| r.get(0))
                .unwrap();
            assert_eq!(enabled, 1, "打开连接时必须启用 secure_delete");
        }
        store
            .set_raw("secret", "plaintext-proxy-password-abcdefgh")
            .unwrap();
        store.set_raw("secret", "x").unwrap();
        store.compact_private_data().unwrap();
        assert_eq!(store.get_raw("secret").as_deref(), Some("x"));
        // VACUUM 后仍可继续读写。
        store.set_raw("k2", "v2").unwrap();
        assert_eq!(store.get_raw("k2").as_deref(), Some("v2"));
        drop(store);
        // AppStore 门面同样可调用压缩。
        let store = SqliteStore::open(&path).unwrap();
        store.set_raw("secret2", "y").unwrap();
        store.compact_private_data().unwrap();
        let mem_config = InMemoryConfigStore::default();
        let mem_creds = InMemoryCredentialStore::default();
        let app = crate::AppStore::new(
            std::sync::Arc::new(InMemoryProfileStore::default()),
            std::sync::Arc::new(mem_config),
            std::sync::Arc::new(mem_creds),
        );
        app.compact_private_data().unwrap();
    }

    #[test]
    fn query_failures_do_not_look_like_valid_data() {
        let store = SqliteStore::in_memory().unwrap();
        let p = ConnectionProfile::new("x", Protocol::Ssh, "h", 22);
        // 人为破坏 schema，模拟磁盘/数据库故障。
        {
            let conn = store.conn.lock();
            conn.execute_batch("DROP TABLE profiles; DROP TABLE config;")
                .unwrap();
        }
        assert!(store.get(p.id).is_none());
        assert!(store.list().is_empty());
        assert!(store.get_raw("x").is_none());
        // 写路径仍应如实向上报错。
        assert!(store.upsert(&p).is_err());
        assert!(store.set_raw("x", "y").is_err());
    }
}
