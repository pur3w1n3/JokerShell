//! 仓储层：连接配置、凭证、偏好设置的持久化抽象。
//!
//! 生产实现：SQLite（rusqlite）存非敏感配置 + 系统密钥环（keyring）存凭证。
//! 凭证只以引用形式存在于 SQLite，明文永不落盘、永不写日志（docs/00 §4）。
//! 内存实现保留用于测试与无后端环境的降级。

pub mod keyring_store;
pub mod known_hosts;
pub mod local_key;
pub mod sqlite;
pub mod vault;

use dashmap::DashMap;
use parking_lot::RwLock;

use jsh_core::{
    ConnectionProfile, Credential, CredentialRef, CredentialStore, DisplayConfig, DomainError,
    ProfileId, Result,
};

pub use keyring_store::KeyringCredentialStore;
pub use known_hosts::{KnownHostsConflict, KnownHostsImportReport, KnownHostsStore};
pub use sqlite::SqliteStore;
pub use vault::Vault;

pub trait ProfileRepository: Send + Sync {
    fn upsert(&self, profile: &ConnectionProfile) -> Result<()>;
    fn get(&self, id: ProfileId) -> Option<ConnectionProfile>;
    fn list(&self) -> Vec<ConnectionProfile>;
    fn delete(&self, id: ProfileId) -> Result<()>;
    /// 为新建连接分配持久化唯一 id。SQLite 实现跨进程原子递增；
    /// 默认实现供纯内存仓储使用进程内计数器。
    fn allocate_profile_id(&self) -> Result<ProfileId> {
        Ok(ProfileId::next())
    }
}

pub trait ConfigRepository: Send + Sync {
    fn display(&self) -> DisplayConfig;
    fn set_display(&self, cfg: DisplayConfig) -> Result<()>;
    fn get_raw(&self, key: &str) -> Option<String>;
    fn set_raw(&self, key: &str, value: &str) -> Result<()>;
}

/// 统一存储门面：组合配置仓储与凭证仓储。
pub struct AppStore {
    profiles: std::sync::Arc<dyn ProfileRepository>,
    config: std::sync::Arc<dyn ConfigRepository>,
    credentials: std::sync::Arc<dyn CredentialStore>,
}

impl AppStore {
    pub fn new(
        profiles: std::sync::Arc<dyn ProfileRepository>,
        config: std::sync::Arc<dyn ConfigRepository>,
        credentials: std::sync::Arc<dyn CredentialStore>,
    ) -> Self {
        Self {
            profiles,
            config,
            credentials,
        }
    }

    /// 生产构造：SQLite 文件 + 系统密钥环。
    pub fn open_production(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let sqlite = std::sync::Arc::new(SqliteStore::open(path)?);
        let creds = std::sync::Arc::new(KeyringCredentialStore::new());
        Ok(Self::new(sqlite.clone(), sqlite, creds))
    }

    pub fn upsert_profile(&self, p: &ConnectionProfile) -> Result<()> {
        self.profiles.upsert(p)
    }
    /// 通过底层仓储原子分配新连接 id，避免 GUI 与 MCP 多进程共享数据库时撞 id。
    pub fn allocate_profile_id(&self) -> Result<ProfileId> {
        self.profiles.allocate_profile_id()
    }
    pub fn profile(&self, id: ProfileId) -> Option<ConnectionProfile> {
        self.profiles.get(id)
    }
    pub fn profiles(&self) -> Vec<ConnectionProfile> {
        self.profiles.list()
    }
    pub fn delete_profile(&self, id: ProfileId) -> Result<()> {
        self.profiles.delete(id)
    }

    pub fn display(&self) -> DisplayConfig {
        self.config.display()
    }
    pub fn set_display(&self, cfg: DisplayConfig) -> Result<()> {
        self.config.set_display(cfg)
    }
    pub fn get_raw(&self, key: &str) -> Option<String> {
        self.config.get_raw(key)
    }
    pub fn set_raw(&self, key: &str, value: &str) -> Result<()> {
        self.config.set_raw(key, value)
    }

    pub fn credential(&self, key: &CredentialRef) -> Result<Credential> {
        self.credentials.get(key)
    }
    pub fn put_credential(&self, key: &CredentialRef, value: &Credential) -> Result<()> {
        self.credentials.put(key, value)
    }
    pub fn delete_credential(&self, key: &CredentialRef) -> Result<()> {
        self.credentials.delete(key)
    }
}

/// 内存版连接配置仓储（测试 / 无 SQLite 环境）。
#[derive(Default)]
pub struct InMemoryProfileStore {
    profiles: DashMap<ProfileId, ConnectionProfile>,
}

impl ProfileRepository for InMemoryProfileStore {
    fn upsert(&self, profile: &ConnectionProfile) -> Result<()> {
        self.profiles.insert(profile.id, profile.clone());
        Ok(())
    }
    fn get(&self, id: ProfileId) -> Option<ConnectionProfile> {
        self.profiles.get(&id).map(|p| p.clone())
    }
    fn list(&self) -> Vec<ConnectionProfile> {
        self.profiles.iter().map(|p| p.clone()).collect()
    }
    fn delete(&self, id: ProfileId) -> Result<()> {
        self.profiles.remove(&id);
        Ok(())
    }
}

/// 内存版偏好仓储（测试 / 无 SQLite 环境）。
#[derive(Default)]
pub struct InMemoryConfigStore {
    display: RwLock<DisplayConfig>,
    raw: DashMap<String, String>,
}

impl ConfigRepository for InMemoryConfigStore {
    fn display(&self) -> DisplayConfig {
        self.display.read().clone()
    }
    fn set_display(&self, cfg: DisplayConfig) -> Result<()> {
        *self.display.write() = cfg;
        Ok(())
    }
    fn get_raw(&self, key: &str) -> Option<String> {
        self.raw.get(key).map(|v| v.clone())
    }
    fn set_raw(&self, key: &str, value: &str) -> Result<()> {
        self.raw.insert(key.into(), value.into());
        Ok(())
    }
}

/// 仅供测试的凭证存储（生产环境必须用 KeyringCredentialStore）。
#[derive(Default)]
pub struct InMemoryCredentialStore {
    creds: DashMap<CredentialRef, Credential>,
}

impl CredentialStore for InMemoryCredentialStore {
    fn get(&self, key: &CredentialRef) -> Result<Credential> {
        self.creds
            .get(key)
            .map(|c| c.clone())
            .ok_or_else(|| DomainError::user("未找到凭证"))
    }
    fn put(&self, key: &CredentialRef, value: &Credential) -> Result<()> {
        self.creds.insert(key.clone(), value.clone());
        Ok(())
    }
    fn delete(&self, key: &CredentialRef) -> Result<()> {
        self.creds.remove(key);
        Ok(())
    }
    fn list(&self) -> Result<Vec<CredentialRef>> {
        Ok(self.creds.iter().map(|e| e.key().clone()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_core::Protocol;

    #[test]
    fn profile_repository_crud() {
        let store = InMemoryProfileStore::default();
        let p = ConnectionProfile::new("dev", Protocol::Ssh, "host", 22);
        store.upsert(&p).unwrap();
        assert_eq!(store.get(p.id).unwrap().name, "dev");
        assert_eq!(store.list().len(), 1);
        store.delete(p.id).unwrap();
        assert!(store.get(p.id).is_none());
    }

    #[test]
    fn config_roundtrip() {
        let store = InMemoryConfigStore::default();
        assert_eq!(store.display().color_depth, jsh_core::ColorDepth::Bit24);
        store.set_raw("layout", "{}").unwrap();
        assert_eq!(store.get_raw("layout").as_deref(), Some("{}"));
    }

    #[test]
    fn app_store_combines_sqlite_and_memory_credentials() {
        let sqlite = std::sync::Arc::new(SqliteStore::in_memory().unwrap());
        let creds = std::sync::Arc::new(InMemoryCredentialStore::default());
        let store = AppStore::new(sqlite.clone(), sqlite, creds);
        let p = ConnectionProfile::new("dev", Protocol::Ssh, "h", 22);
        store.upsert_profile(&p).unwrap();
        assert_eq!(store.profile(p.id).unwrap().name, "dev");
    }
}
