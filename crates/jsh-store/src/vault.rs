//! 主口令加密的 SQLite 凭证保险库（系统 keyring 不可用时的兜底）。
//!
//! 采用信封加密，避免把 DeriveKey 的密钥再存回同一数据库：
//! - DK（data key，32 字节随机）加密全部凭证（AES-256-GCM）；
//! - KEK 由主口令 + 16 字节随机 salt 经 Argon2id 派生，只用于加密 DK；
//! - SQLite 只存 salt、wrapped_dk 与密文；DK/KEK 仅存在于进程内存，锁定即 zeroize。
//!
//! 修改主口令时会轮换 DK 并用新 DK 重新加密全部凭证（新 nonce），再用新 KEK 包裹新 DK。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::Argon2;
use jsh_core::{Credential, CredentialRef, CredentialStore, DomainError, Result};
use parking_lot::RwLock;
use rusqlite::{params, Connection};
use zeroize::Zeroizing;

const VERSION: &str = "1";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const MIN_PASSPHRASE_LEN: usize = 8;
/// wrapped_dk 的关联数据：防止元数据被替换成其它密文。
const WRAPPED_DK_AAD: &[u8] = b"jokershell:wrapped_dk:v1";
/// 用 DK 加密的 canary：用于校验 OS 凭据库中的自动解锁密钥确实属于本保险库。
const DK_CANARY_AAD: &[u8] = b"jokershell:dk_canary:v1";
const DK_CANARY_PLAIN: &[u8] = b"jokershell:vault:dk-canary:v1";
const DK_CANARY_KEY: &str = "dk_canary";

type SecretKey = Zeroizing<[u8; 32]>;

/// 基于主口令的凭证保险库。实现 `CredentialStore`，可直接替换 keyring 后端。
pub struct Vault {
    conn: Mutex<Connection>,
    /// 已解锁时的 DK；`None` 表示锁定。零化在 Drop 时自动发生。
    dk: RwLock<Option<Arc<SecretKey>>>,
    /// 本地 DK 文件（`data/vault.key`）路径。`Some` 时凭证读写按需自动加载 DK，
    /// 日常流程无需主口令；`None` 表示禁用懒加载（内存库/自检/禁用自动解锁）。
    dk_file: Option<PathBuf>,
    /// 生命周期操作互斥：initialize / unlock / lock / reset / change_passphrase /
    /// restore_key 串行化，避免改口令与锁定/重置互相覆盖状态。
    op_lock: Mutex<()>,
    /// 状态代次：`lock()` / `reset()` / `change_passphrase()` 递增；懒加载读取 DK
    /// 文件前记录代次，写回内存前若代次已变化则放弃恢复，避免锁返回或口令轮换后
    /// 并发线程又把旧 DK 写回内存。
    lock_epoch: AtomicU64,
}

impl Vault {
    /// 打开（或创建）指定路径的保险库文件。打开后默认处于锁定状态。
    /// 不启用 DK 懒加载（用于测试、内存库替代与显式禁用自动解锁的场景）。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        // 先以 0600 预创建文件，避免 SQLite 默认按 umask 创建出更宽权限的窗口。
        crate::sqlite::precreate_private_db_file(path)?;
        let conn = Connection::open(path)
            .map_err(|e| DomainError::storage(format!("打开凭证保险库失败: {e}")))?;
        let store = Self::from_connection(conn)?;
        // 与 SqliteStore 共用实现：Unix 上收紧为 0600（含已存在文件与 WAL/SHM 旁路文件）。
        crate::sqlite::restrict_db_permissions(path)?;
        Ok(store)
    }

    /// 打开保险库并记住本地 DK 文件（`data/vault.key`）路径。
    /// 凭证 get/put 时若内存中没有 DK，会自动从该文件加载 DK 并用 canary 校验，
    /// 无需主口令、也无需启动时显式 `restore_key`。
    pub fn open_with_dk_file(path: impl AsRef<Path>, dk_file: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        crate::sqlite::precreate_private_db_file(path)?;
        let conn = Connection::open(path)
            .map_err(|e| DomainError::storage(format!("打开凭证保险库失败: {e}")))?;
        let mut store = Self::from_connection(conn)?;
        crate::sqlite::restrict_db_permissions(path)?;
        store.dk_file = Some(dk_file.as_ref().to_path_buf());
        Ok(store)
    }

    /// 内存版，用于自检（绝不落盘）。
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| DomainError::storage(format!("打开内存库失败: {e}")))?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        // 与 SqliteStore 共用同一 DB 文件：设置 busy_timeout，避免并发写时立即 SQLITE_BUSY。
        // secure_delete：删除/覆盖凭证与元数据时以零覆盖旧内容，减少磁盘残留。
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA secure_delete = ON;")
            .map_err(|e| DomainError::storage(format!("设置数据库超时失败: {e}")))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS vault_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS vault_credentials (
                 cred_ref TEXT PRIMARY KEY,
                 payload BLOB NOT NULL
             );",
        )
        .map_err(|e| DomainError::storage(format!("初始化凭证保险库表失败: {e}")))?;
        Ok(Self {
            conn: Mutex::new(conn),
            dk: RwLock::new(None),
            dk_file: None,
            op_lock: Mutex::new(()),
            lock_epoch: AtomicU64::new(0),
        })
    }

    fn op_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.op_lock
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库操作锁被污染: {e}")))
    }

    /// 一次性读取解锁所需的 salt 与 wrapped_dk，避免两次 meta 读取之间被
    /// change_passphrase 提交打断而拼出不一致的 (salt, wrapped_dk) 组合。
    fn read_wrapped_dk(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        let (salt_hex, wrapped_hex) = {
            let conn = self
                .conn
                .lock()
                .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
            let read = |key: &str| -> Result<Option<String>> {
                let mut stmt = conn
                    .prepare("SELECT value FROM vault_meta WHERE key = ?1")
                    .map_err(|e| DomainError::storage(format!("读取保险库元数据失败: {e}")))?;
                let mut rows = stmt
                    .query_map(params![key], |row| row.get::<_, String>(0))
                    .map_err(|e| DomainError::storage(format!("读取保险库元数据失败: {e}")))?;
                match rows.next() {
                    Some(Ok(v)) => Ok(Some(v)),
                    Some(Err(e)) => {
                        Err(DomainError::storage(format!("解析保险库元数据失败: {e}")))
                    }
                    None => Ok(None),
                }
            };
            let salt = read("salt")?
                .ok_or_else(|| DomainError::user("凭证保险库尚未初始化"))?;
            let wrapped = read("wrapped_dk")?
                .ok_or_else(|| DomainError::user("凭证保险库元数据不完整"))?;
            (salt, wrapped)
        };
        Ok((Self::unhex(&salt_hex)?, Self::unhex(&wrapped_hex)?))
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let mut stmt = conn
            .prepare("SELECT value FROM vault_meta WHERE key = ?1")
            .map_err(|e| DomainError::storage(format!("读取保险库元数据失败: {e}")))?;
        let rows = stmt
            .query_map(params![key], |row| row.get::<_, String>(0))
            .map_err(|e| DomainError::storage(format!("读取保险库元数据失败: {e}")))?;
        let result = match rows.into_iter().next() {
            Some(Ok(v)) => Ok(Some(v)),
            Some(Err(e)) => Err(DomainError::storage(format!("解析保险库元数据失败: {e}"))),
            None => Ok(None),
        };
        result
    }

    fn set_metas(&self, entries: &[(&str, &str)]) -> Result<()> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let tx = conn
            .transaction()
            .map_err(|e| DomainError::storage(format!("开启事务失败: {e}")))?;
        for (k, v) in entries {
            tx.execute(
                "INSERT INTO vault_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![k, v],
            )
            .map_err(|e| DomainError::storage(format!("写入保险库元数据失败: {e}")))?;
        }
        tx.commit()
            .map_err(|e| DomainError::storage(format!("提交保险库元数据失败: {e}")))
    }

    /// 仅用于首次初始化：任何一个 key 已存在就整笔失败，绝不覆盖已有 wrapped_dk。
    fn insert_metas_if_absent(&self, entries: &[(&str, &str)]) -> Result<()> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let tx = conn
            .transaction()
            .map_err(|e| DomainError::storage(format!("开启事务失败: {e}")))?;
        for (k, v) in entries {
            let n = tx
                .execute(
                    "INSERT INTO vault_meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO NOTHING",
                    params![k, v],
                )
                .map_err(|e| DomainError::storage(format!("写入保险库元数据失败: {e}")))?;
            if n == 0 {
                return Err(DomainError::user(
                    "凭证保险库已存在主口令配置，拒绝覆盖（请使用解锁或修改主口令）",
                ));
            }
        }
        tx.commit()
            .map_err(|e| DomainError::storage(format!("提交保险库元数据失败: {e}")))
    }

    /// 读取初始化状态；读取失败时向上传播，避免把"读不到"误判成"未初始化"而覆盖密钥。
    fn try_is_initialized(&self) -> Result<bool> {
        Ok(self.meta("version")?.is_some()
            && self.meta("salt")?.is_some()
            && self.meta("wrapped_dk")?.is_some())
    }

    /// 保险库是否已设置主口令（UI 展示用；异常时按未初始化处理）。
    pub fn is_initialized(&self) -> bool {
        self.try_is_initialized().unwrap_or(false)
    }

    /// 尝试采纳一个外部 DK（如旧版本存在 OS keyring 里的密钥）：
    /// 校验它确实能解开本保险库（兼容无 canary 的旧库），有效则载入内存并写入
    /// 本地 dk_file，供后续按需解密使用。返回是否采纳成功。
    /// 用于把旧 keyring 密钥一次性迁移到新的本地密钥文件，避免老用户反复输入主口令。
    pub fn try_adopt_key(&self, key: [u8; 32]) -> Result<bool> {
        let _op = self.op_guard()?;
        let secret = Zeroizing::new(key);
        if !self.dk_matches(&secret)? {
            return Ok(false);
        }
        self.restore_key_inner(key)?;
        if let Some(dk_file) = &self.dk_file {
            let dir = dk_file.parent().unwrap_or_else(|| Path::new("."));
            crate::local_key::save_dk(dir, &secret)?;
        }
        // 采纳成功后清理旧版 keyring 中的自动解锁密钥（best-effort，失败仅记录）。
        if let Err(e) = crate::keyring_store::clear_auto_unlock_key() {
            eprintln!("[jsh-store] 清理旧版 keyring 自动解锁密钥失败: {e}");
        }
        Ok(true)
    }

    /// 当前内存中的 DK 是否已加载（真正的解锁态）。
    pub fn is_unlocked(&self) -> bool {
        self.dk.read().is_some()
    }

    /// 凭证引擎是否就绪：DK 已在内存，或本地 `vault.key` 存在且与本保险库配套。
    /// 仅用于状态展示，不会把 DK 加载进内存；真正加载发生在第一次凭证读写时。
    pub fn is_ready(&self) -> bool {
        if self.is_unlocked() {
            return true;
        }
        let Some(dk_file) = &self.dk_file else {
            return false;
        };
        let dir = dk_file.parent().unwrap_or_else(|| Path::new("."));
        match crate::local_key::load_dk(dir) {
            Some(key) => matches!(self.dk_matches(&Zeroizing::new(key)), Ok(true)),
            None => false,
        }
    }

    fn validate_passphrase(pass: &str) -> Result<()> {
        // 用 Unicode 字符数而非字节数，避免中文等口令按字节"凑够 8 位"。
        if pass.chars().count() < MIN_PASSPHRASE_LEN {
            return Err(DomainError::user(format!(
                "主口令至少 {MIN_PASSPHRASE_LEN} 个字符"
            )));
        }
        Ok(())
    }

    fn derive_kek(pass: &str, salt: &[u8]) -> Result<SecretKey> {
        let mut kek = Zeroizing::new([0u8; 32]);
        Argon2::default()
            .hash_password_into(pass.as_bytes(), salt, &mut *kek)
            .map_err(|e| DomainError::storage(format!("主口令派生失败: {e}")))?;
        Ok(kek)
    }

    fn seal(key: &SecretKey, plain: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        let nonce: [u8; NONCE_LEN] = rand::random();
        let cipher = Aes256Gcm::new_from_slice(&**key)
            .map_err(|e| DomainError::storage(format!("初始化 AES-GCM 失败: {e}")))?;
        let mut sealed = cipher
            .encrypt(&Nonce::from(nonce), Payload { msg: plain, aad })
            .map_err(|_| DomainError::storage("AES-GCM 加密失败"))?;
        let mut blob = Vec::with_capacity(NONCE_LEN + sealed.len());
        blob.extend_from_slice(&nonce);
        blob.append(&mut sealed);
        Ok(blob)
    }

    fn unseal(key: &SecretKey, blob: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        if blob.len() < NONCE_LEN + TAG_LEN {
            return Err(DomainError::storage("保险库密文格式错误"));
        }
        let cipher = Aes256Gcm::new_from_slice(&**key)
            .map_err(|e| DomainError::storage(format!("初始化 AES-GCM 失败: {e}")))?;
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&blob[..NONCE_LEN]);
        cipher
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &blob[NONCE_LEN..],
                    aad,
                },
            )
            .map_err(|_| DomainError::auth("主口令错误或保险库数据已损坏"))
    }

    /// 尽力清除数据库残留：截断 WAL 并 VACUUM 重写整库。
    /// 用于重置保险库 / 轮换数据密钥后，避免旧密文/旧元数据留在空闲页或 WAL 中。
    fn compact_locked(conn: &Connection) {
        if let Err(e) = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
            eprintln!("[jsh-store] 截断保险库 WAL 失败: {e}");
        }
        if let Err(e) = conn.execute_batch("VACUUM;") {
            eprintln!("[jsh-store] 压缩保险库数据库失败: {e}");
        }
        // VACUUM 在 WAL 模式下可能仍有新页/旧页残留在 WAL：再次截断确保清除。
        if let Err(e) = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
            eprintln!("[jsh-store] 截断保险库 WAL 失败: {e}");
        }
    }

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    fn unhex(text: &str) -> Result<Vec<u8>> {
        // 按字节切片 &str 必须落在 UTF-8 字符边界上，否则 panic；先拒绝非 ASCII。
        if text.len() % 2 != 0 || !text.is_ascii() {
            return Err(DomainError::storage(
                "保险库元数据十六进制长度错误或含非 ASCII 字符",
            ));
        }
        let invalid = || DomainError::storage("保险库元数据含非法十六进制字符");
        text.as_bytes()
            .chunks_exact(2)
            .map(|c| {
                let hi = (c[0] as char).to_digit(16).ok_or_else(invalid)?;
                let lo = (c[1] as char).to_digit(16).ok_or_else(invalid)?;
                Ok(((hi << 4) | lo) as u8)
            })
            .collect()
    }

    /// 校验给定 DK 是否属于本保险库。
    /// - 新库：解开初始化时写入的 canary。
    /// - 旧库（无 canary，升级前格式）：用 DK 实际解密一条现存凭证来验证——
    ///   canary 是在 M28 才加入的，早期版本的库根本没这个字段，不能因缺少它
    ///   就把有效的 DK 判为无效（否则会导致可解密的旧数据反复要求主口令）。
    ///
    /// 不 panic、不泄露具体原因。
    fn dk_matches(&self, dk: &SecretKey) -> Result<bool> {
        let canary_hex = match self.meta(DK_CANARY_KEY)? {
            Some(v) => v,
            None => return self.dk_matches_legacy(dk),
        };
        let blob = Self::unhex(&canary_hex)?;
        Ok(match Self::unseal(dk, &blob, DK_CANARY_AAD) {
            Ok(plain) => plain == DK_CANARY_PLAIN,
            Err(_) => false,
        })
    }

    /// 旧库（无 canary）的 DK 校验：用 DK 尝试解密一条现存凭证（AAD = cred_ref）。
    /// 任一条能解密即认为 DK 有效；库中没有凭证时无法判定，保守返回 false
    /// （此时只能靠主口令解锁，但空库本就没有需要解密的数据）。
    fn dk_matches_legacy(&self, dk: &SecretKey) -> Result<bool> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let mut stmt = conn
            .prepare("SELECT cred_ref, payload FROM vault_credentials LIMIT 1")
            .map_err(|e| DomainError::storage(format!("读取凭证失败: {e}")))?;
        let row: Option<(String, Vec<u8>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| DomainError::storage(format!("查询凭证失败: {e}")))?
            .next()
            .and_then(|r| r.ok());
        drop(stmt);
        drop(conn);
        match row {
            Some((cred_ref, blob)) => Ok(Self::unseal(dk, &blob, cred_ref.as_bytes()).is_ok()),
            None => Ok(false),
        }
    }

    /// 为缺少/损坏 canary 的旧库补写 canary。best-effort：失败不阻断正常解锁，
    /// 最坏情况只是自动解锁不可用，用户仍可用主口令解锁。
    fn ensure_dk_canary(&self, dk: &SecretKey) {
        if matches!(self.dk_matches(dk), Ok(true)) {
            return;
        }
        let canary_hex = match Self::seal(dk, DK_CANARY_PLAIN, DK_CANARY_AAD) {
            Ok(blob) => Self::hex(&blob),
            Err(_) => return,
        };
        let _ = self.set_metas(&[(DK_CANARY_KEY, &canary_hex)]);
    }

    /// 首次设置主口令并创建保险库；已初始化时拒绝调用（修改口令请用 `change_passphrase`）。
    pub fn initialize(&self, passphrase: &str) -> Result<()> {
        let _guard = self.op_guard()?;
        Self::validate_passphrase(passphrase)?;
        if self.try_is_initialized()? {
            return Err(DomainError::user(
                "凭证保险库已初始化，请直接解锁或修改主口令",
            ));
        }
        let salt: [u8; 16] = rand::random();
        let dk = Zeroizing::new(rand::random::<[u8; 32]>());
        let kek = Self::derive_kek(passphrase, &salt)?;
        let wrapped = Self::seal(&kek, &*dk, WRAPPED_DK_AAD)?;
        let canary_hex = Self::hex(&Self::seal(&dk, DK_CANARY_PLAIN, DK_CANARY_AAD)?);
        self.insert_metas_if_absent(&[
            ("version", VERSION),
            ("salt", &Self::hex(&salt)),
            ("wrapped_dk", &Self::hex(&wrapped)),
            (DK_CANARY_KEY, &canary_hex),
        ])?;
        *self.dk.write() = Some(Arc::new(dk));
        Ok(())
    }

    /// 用主口令解锁：派生 KEK → 解开 wrapped_dk → 把 DK 放入内存。
    pub fn unlock(&self, passphrase: &str) -> Result<()> {
        let _op = self.op_guard()?;
        let (salt, wrapped) = self.read_wrapped_dk()?;
        let kek = Self::derive_kek(passphrase, &salt)?;
        let dk_bytes = Zeroizing::new(Self::unseal(&kek, &wrapped, WRAPPED_DK_AAD)?);
        let arr: &[u8; 32] = dk_bytes
            .as_slice()
            .try_into()
            .map_err(|_| DomainError::storage("保险库数据密钥长度错误"))?;
        let dk = Zeroizing::new(*arr);
        // 旧库（无 canary）在成功用主口令解锁后自动补写，使自动解锁恢复可用。
        self.ensure_dk_canary(&dk);
        *self.dk.write() = Some(Arc::new(dk));
        Ok(())
    }

    /// 锁定：丢弃内存中的 DK（zeroize）。
    /// 若启用了 DK 懒加载，同时清除本地 `vault.key`，否则下一次凭证读写会自动
    /// 重新加载 DK，"锁定"就形同虚设。清除后需用户显式输入主口令重新解锁
    /// （解锁会重新生成本地 DK 文件）。未配置 `dk_file` 的实例只清内存 DK。
    pub fn lock(&self) -> Result<()> {
        // 先串行化生命周期操作，再持有写锁递增代次、清内存 DK 并删除本地 DK，
        // 防止并发懒加载/改口令在锁定过程中把 DK 写回内存或重建 vault.key。
        let _op = self.op_guard()?;
        let mut guard = self.dk.write();
        self.lock_epoch.fetch_add(1, Ordering::SeqCst);
        *guard = None;
        if let Some(dk_file) = &self.dk_file {
            let dir = dk_file.parent().unwrap_or_else(|| Path::new("."));
            crate::local_key::clear_dk(dir)?;
        }
        drop(guard);
        Ok(())
    }

    /// 重置保险库：清除内存 DK、删除本地 `vault.key`，并清空 `vault_credentials` 与 `vault_meta`
    /// （仅清除加密凭据与主口令，不删除连接配置记录）。重置后 `is_initialized()` 返回 false，
    /// 用户可立即重新设置新主口令。返回已清除的凭据条数。
    pub fn reset(&self) -> Result<usize> {
        let _op = self.op_guard()?;
        let mut guard = self.dk.write();
        self.lock_epoch.fetch_add(1, Ordering::SeqCst);
        *guard = None;
        if let Some(dk_file) = &self.dk_file {
            let dir = dk_file.parent().unwrap_or_else(|| Path::new("."));
            crate::local_key::clear_dk(dir)?;
        }
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let tx = conn
            .transaction()
            .map_err(|e| DomainError::storage(format!("开启重置事务失败: {e}")))?;
        let deleted = tx
            .execute("DELETE FROM vault_credentials", [])
            .map_err(|e| DomainError::storage(format!("清空保险库凭据失败: {e}")))?;
        tx.execute("DELETE FROM vault_meta", [])
            .map_err(|e| DomainError::storage(format!("清空保险库元数据失败: {e}")))?;
        tx.commit()
            .map_err(|e| DomainError::storage(format!("提交重置事务失败: {e}")))?;
        // 删除后清除 WAL / 空闲页残留（secure_delete 已在连接上启用）。
        Self::compact_locked(&conn);
        drop(conn);
        drop(guard);
        Ok(deleted)
    }

    /// 修改主口令：验证旧口令后轮换数据密钥 DK，用新 DK 重新加密全部凭证，
    /// 再用新口令派生 KEK 包裹新 DK；并清除旧密文在数据库中的磁盘残留。
    ///
    /// 与 `lock()` / `reset()` / lazy unlock 通过 `op_lock` + `dk` 写锁 + 代次号
    /// 串行化：期间并发锁定不会被本次改口令“撤销”；若调用时保险库处于锁定态，
    /// 改口令后仍保持锁定（不重建 `vault.key`）。
    ///
    /// 数据库事务提交是唯一权威成功点：提交后即使本地 `vault.key` 写入失败，
    /// 也会尽力删除过期的旧 `vault.key` 并返回 `Ok(())`（新主口令已生效，
    /// 自动解锁降级为需要输入主口令），绝不再返回“失败但口令其实已改”的歧义结果。
    pub fn change_passphrase(&self, old: &str, new: &str) -> Result<()> {
        Self::validate_passphrase(new)?;
        let _op = self.op_guard()?;
        let (salt, wrapped) = self.read_wrapped_dk()?;
        let old_kek = Self::derive_kek(old, &salt)?;
        let dk_bytes = Zeroizing::new(Self::unseal(&old_kek, &wrapped, WRAPPED_DK_AAD)?);
        let old_arr: &[u8; 32] = dk_bytes
            .as_slice()
            .try_into()
            .map_err(|_| DomainError::storage("保险库数据密钥长度错误"))?;
        let old_dk = Zeroizing::new(*old_arr);

        // 轮换数据密钥 DK：用全新随机 DK 重新加密全部凭证（每条都用新随机 nonce），
        // 再用新口令派生 KEK 包裹新 DK。即使旧密文/旧口令泄露，也无法解密改口令后的数据。
        let new_dk = Zeroizing::new(rand::random::<[u8; 32]>());
        let new_salt: [u8; 16] = rand::random();
        let new_kek = Self::derive_kek(new, &new_salt)?;
        let new_wrapped = Self::seal(&new_kek, &*new_dk, WRAPPED_DK_AAD)?;
        let new_canary_hex = Self::hex(&Self::seal(&new_dk, DK_CANARY_PLAIN, DK_CANARY_AAD)?);

        // 持有 dk 写锁贯穿事务：阻塞并发 get/put/lazy unlock，保证它们要么在
        // 旧 DK/旧密文下完成，要么等待改口令完成后看到新 DK；期间的 lock/reset
        // 已被 op_lock 串行化。
        let mut dk_guard = self.dk.write();
        let was_unlocked = dk_guard.is_some();
        let key_file_present = self
            .dk_file
            .as_ref()
            .map(|f| f.exists())
            .unwrap_or(false);

        let mut conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let tx = conn
            .transaction()
            .map_err(|e| DomainError::storage(format!("开启修改口令事务失败: {e}")))?;
        let rows: Vec<(String, Vec<u8>)> = {
            let mut stmt = tx
                .prepare("SELECT cred_ref, payload FROM vault_credentials")
                .map_err(|e| DomainError::storage(format!("读取凭证失败: {e}")))?;
            let mapped = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| DomainError::storage(format!("读取凭证失败: {e}")))?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row.map_err(|e| DomainError::storage(format!("读取凭证失败: {e}")))?);
            }
            out
        };
        for (cred_ref, blob) in rows {
            let plain = Zeroizing::new(Self::unseal(
                &old_dk,
                &blob,
                cred_ref.as_bytes(),
            )?);
            let new_blob = Self::seal(&new_dk, plain.as_slice(), cred_ref.as_bytes())?;
            tx.execute(
                "UPDATE vault_credentials SET payload = ?1 WHERE cred_ref = ?2",
                params![new_blob, cred_ref],
            )
            .map_err(|e| DomainError::storage(format!("重新加密凭证失败: {e}")))?;
        }
        for (k, v) in [
            ("version", VERSION.to_string()),
            ("salt", Self::hex(&new_salt)),
            ("wrapped_dk", Self::hex(&new_wrapped)),
            (DK_CANARY_KEY, new_canary_hex),
        ] {
            tx.execute(
                "INSERT INTO vault_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![k, v],
            )
            .map_err(|e| DomainError::storage(format!("写入保险库元数据失败: {e}")))?;
        }
        tx.commit()
            .map_err(|e| DomainError::storage(format!("提交修改口令事务失败: {e}")))?;
        // ── 以下数据库已提交，新口令/新 DK 生效，不再回滚 ──
        // 清除旧 DK 加密的旧密文/旧 meta 在 WAL 与空闲页中的残留。
        Self::compact_locked(&conn);
        drop(conn);

        // 递增代次：使改口令前已读到旧 DK/旧 vault.key 的懒加载恢复失效。
        self.lock_epoch.fetch_add(1, Ordering::SeqCst);
        if was_unlocked {
            // 保持解锁态但必须切换到新 DK（旧 DK 已无法解密新密文）。
            *dk_guard = Some(Arc::new(Zeroizing::new(*new_dk)));
        } else {
            // 调用时处于锁定态（例如并发 lock 先完成）：保持锁定，绝不重建 vault.key。
            *dk_guard = None;
        }

        // 本地自动解锁密钥若原本存在（包括懒加载就绪但尚未载入内存的状态），
        // 同步更新为新 DK。显式 lock() 会删除 vault.key，因此锁后不会误重建。
        // 写入失败时删除旧 vault.key（旧 DK 已失效，留着只会导致下次自动解锁
        // 反复校验失败），但本次操作仍视为成功——数据库提交是权威结果。
        if key_file_present {
            if let Some(dk_file) = &self.dk_file {
                let dir = dk_file.parent().unwrap_or_else(|| Path::new("."));
                if let Err(e) = crate::local_key::save_dk(dir, &new_dk) {
                    eprintln!(
                        "[jsh-store] 主口令已修改，但更新本地自动解锁密钥失败: {e}；将清除过期 vault.key"
                    );
                    if let Err(clear_err) = crate::local_key::clear_dk(dir) {
                        eprintln!(
                            "[jsh-store] 清除过期本地自动解锁密钥失败: {clear_err}（下次自动解锁会校验失败并回退主口令）"
                        );
                    }
                }
            }
        }
        drop(dk_guard);
        Ok(())
    }

    /// 用主口令派生并解出 DK（只返回临时密钥，不修改内存解锁状态、不写磁盘）。
    fn derive_dk_from_passphrase(&self, passphrase: &str) -> Result<Zeroizing<[u8; 32]>> {
        let (salt, wrapped) = self.read_wrapped_dk()?;
        let kek = Self::derive_kek(passphrase, &salt)?;
        let dk_bytes = Zeroizing::new(Self::unseal(&kek, &wrapped, WRAPPED_DK_AAD)?);
        let arr: &[u8; 32] = dk_bytes
            .as_slice()
            .try_into()
            .map_err(|_| DomainError::storage("保险库数据密钥长度错误"))?;
        Ok(Zeroizing::new(*arr))
    }

    /// 校验主口令是否正确（不解锁、不修改状态），用于导出等敏感操作前的身份验证。
    pub fn verify_passphrase(&self, passphrase: &str) -> Result<()> {
        let _ = self.derive_dk_from_passphrase(passphrase)?;
        Ok(())
    }

    fn get_with_key(&self, key: &CredentialRef, dk: &SecretKey) -> Result<Credential> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let mut stmt = conn
            .prepare("SELECT payload FROM vault_credentials WHERE cred_ref = ?1")
            .map_err(|e| DomainError::storage(format!("查询凭证失败: {e}")))?;
        let blob: Vec<u8> = match stmt.query_row(params![key.as_str()], |row| row.get(0)) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(DomainError::user("未找到凭证"))
            }
            Err(e) => return Err(DomainError::storage(format!("查询凭证失败: {e}"))),
        };
        drop(stmt);
        drop(conn);
        let plain = Zeroizing::new(Self::unseal(dk, &blob, key.as_str().as_bytes())?);
        serde_json::from_slice(&plain)
            .map_err(|e| DomainError::storage(format!("解析凭证失败: {e}")))
    }

    /// 用主口令临时解出 DK 并读取单条凭证：即使保险库处于锁定态且本地无
    /// `vault.key`（如 Linux 上 lock 后、禁用自动解锁），正确口令也能完成本次操作。
    pub fn get_with_passphrase(&self, key: &CredentialRef, passphrase: &str) -> Result<Credential> {
        let dk = self.derive_dk_from_passphrase(passphrase)?;
        self.get_with_key(key, &dk)
    }

    /// 用主口令临时解出 DK 并读取全部凭证（导出专用），不改变锁定状态。
    pub fn export_all_with_passphrase(
        &self,
        passphrase: &str,
    ) -> Result<Vec<(CredentialRef, Credential)>> {
        let dk = self.derive_dk_from_passphrase(passphrase)?;
        let conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let refs: Vec<CredentialRef> = {
            let mut stmt = conn
                .prepare("SELECT cred_ref FROM vault_credentials")
                .map_err(|e| DomainError::storage(format!("列举凭证失败: {e}")))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| DomainError::storage(format!("列举凭证失败: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                let s = row.map_err(|e| DomainError::storage(format!("解析凭证引用失败: {e}")))?;
                out.push(CredentialRef::new(s));
            }
            out
        };
        drop(conn);
        let mut items = Vec::with_capacity(refs.len());
        for r in refs {
            let c = self.get_with_key(&r, &dk)?;
            items.push((r, c));
        }
        Ok(items)
    }

    /// 取出当前 DK，用于交给 OS 凭据库保存以便下次自动解锁。
    /// 返回 `Zeroizing`，调用方用完即零化。
    pub fn export_key(&self) -> Result<Zeroizing<[u8; 32]>> {
        let guard = self.dk_guard()?;
        let key = guard
            .as_ref()
            .ok_or_else(|| DomainError::auth("凭证保险库未解锁"))?;
        Ok(Zeroizing::new(***key))
    }

    /// 用 OS 凭据库保存的 DK 直接恢复解锁状态（无需用户输入主口令）。
    /// 必须先用 canary 确认该 DK 属于本保险库，否则陈旧的自动解锁密钥会被
    /// 误当作已解锁，导致读不出旧凭证、新写入的密文也永远无法解开。
    pub fn restore_key(&self, key: [u8; 32]) -> Result<()> {
        let _op = self.op_guard()?;
        self.restore_key_inner(key)
    }

    fn restore_key_inner(&self, key: [u8; 32]) -> Result<()> {
        if !self.is_initialized() {
            return Err(DomainError::user("凭证保险库尚未初始化"));
        }
        let dk = Zeroizing::new(key);
        if !self.dk_matches(&dk)? {
            return Err(DomainError::auth(
                "自动解锁密钥与凭证保险库不匹配，请使用主口令解锁",
            ));
        }
        *self.dk.write() = Some(Arc::new(dk));
        Ok(())
    }

    /// 懒加载专用：仅当调用方读取 DK 文件前后锁定代次未变化时才恢复 DK。
    /// 若期间发生过 `lock()`，放弃恢复并返回 false，防止锁定返回后 DK 又被写回内存。
    fn restore_key_at_epoch(&self, key: [u8; 32], epoch: u64) -> Result<bool> {
        if !self.is_initialized() {
            return Err(DomainError::user("凭证保险库尚未初始化"));
        }
        let dk = Zeroizing::new(key);
        if !self.dk_matches(&dk)? {
            return Err(DomainError::auth(
                "自动解锁密钥与凭证保险库不匹配，请使用主口令解锁",
            ));
        }
        let mut guard = self.dk.write();
        if self.lock_epoch.load(Ordering::SeqCst) != epoch {
            return Ok(false);
        }
        *guard = Some(Arc::new(dk));
        Ok(true)
    }

    /// 持有读锁守卫贯穿整个凭证操作，使 `lock()` 会等待在途操作结束，
    /// 保证「锁定后不再返回明文」，也避免 DK 被 Arc 延长生命周期。
    /// 内存中没有 DK 时，若配置了本地 `vault.key`，按需自动加载并校验 DK：
    /// 日常读写凭证无需主口令、无需启动时显式解锁。
    fn dk_guard(&self) -> Result<parking_lot::RwLockReadGuard<'_, Option<Arc<SecretKey>>>> {
        {
            // 快路径：已解锁则直接返回读锁守卫。
            let guard = self.dk.read();
            if guard.is_some() {
                return Ok(guard);
            }
            // restore_key 需要写锁，必须先释放读锁再懒加载，避免自死锁。
        }

        if let Some(dk_file) = &self.dk_file {
            let dir = dk_file.parent().unwrap_or_else(|| Path::new("."));
            let epoch = self.lock_epoch.load(Ordering::SeqCst);
            if let Some(key) = crate::local_key::load_dk(dir) {
                // restore 内部用 canary 校验配套，并在写回前校验状态代次，避免与 lock()/改口令竞态。
                match self.restore_key_at_epoch(key, epoch) {
                    Ok(true) => {}
                    Ok(false) | Err(_) => {
                        // 失败期间可能已有其它线程完成解锁/改口令并写入了新 DK：
                        // 若内存中已有有效 DK 则直接使用，避免误报“未解锁”。
                        let guard = self.dk.read();
                        if guard.is_some() {
                            return Ok(guard);
                        }
                        return Err(DomainError::auth(
                            "凭证保险库未解锁，请先在设置中输入主口令",
                        ));
                    }
                }
                // 重新获取读锁并贯穿本次凭证操作；若期间被 lock()，这里会返回锁定态。
                let guard = self.dk.read();
                if guard.is_some() {
                    return Ok(guard);
                }
            }
        }
        Err(DomainError::auth(
            "凭证保险库未解锁，请先在设置中输入主口令",
        ))
    }
}

impl CredentialStore for Vault {
    fn get(&self, key: &CredentialRef) -> Result<Credential> {
        let dk_guard = self.dk_guard()?;
        let dk = dk_guard
            .as_ref()
            .ok_or_else(|| DomainError::auth("凭证保险库未解锁"))?;
        self.get_with_key(key, dk)
    }

    fn put(&self, key: &CredentialRef, value: &Credential) -> Result<()> {
        let dk_guard = self.dk_guard()?;
        let dk = dk_guard
            .as_ref()
            .ok_or_else(|| DomainError::auth("凭证保险库未解锁"))?;
        let plain = Zeroizing::new(
            serde_json::to_vec(value)
                .map_err(|e| DomainError::storage(format!("序列化凭证失败: {e}")))?,
        );
        let blob = Self::seal(dk, plain.as_slice(), key.as_str().as_bytes())?;
        let conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        conn.execute(
            "INSERT INTO vault_credentials (cred_ref, payload) VALUES (?1, ?2)
             ON CONFLICT(cred_ref) DO UPDATE SET payload = excluded.payload",
            params![key.as_str(), blob],
        )
        .map(|_| ())
        .map_err(|e| DomainError::storage(format!("写入加密凭证失败: {e}")))
    }

    fn delete(&self, key: &CredentialRef) -> Result<()> {
        let _dk_guard = self.dk_guard()?;
        let conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        conn.execute(
            "DELETE FROM vault_credentials WHERE cred_ref = ?1",
            params![key.as_str()],
        )
        .map_err(|e| DomainError::storage(format!("删除凭证失败: {e}")))?;
        Ok(())
    }

    fn list(&self) -> Result<Vec<CredentialRef>> {
        let _dk_guard = self.dk_guard()?;
        let conn = self
            .conn
            .lock()
            .map_err(|e| DomainError::storage(format!("保险库锁被污染: {e}")))?;
        let mut stmt = conn
            .prepare("SELECT cred_ref FROM vault_credentials")
            .map_err(|e| DomainError::storage(format!("列举凭证失败: {e}")))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| DomainError::storage(format!("列举凭证失败: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            let s = row.map_err(|e| DomainError::storage(format!("解析凭证引用失败: {e}")))?;
            out.push(CredentialRef::new(s));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsh_core::Secret;

    const PASS: &str = "correct-horse-battery";

    #[test]
    fn envelope_roundtrip_and_wrong_passphrase() {
        let vault = Vault::in_memory().unwrap();
        assert!(!vault.is_initialized());
        assert!(!vault.is_unlocked());
        vault.initialize(PASS).unwrap();
        assert!(vault.is_initialized() && vault.is_unlocked());
        // 口令过短必须在初始化时拒绝。
        assert!(Vault::in_memory().unwrap().initialize("short").is_err());

        let key = CredentialRef::new("jokershell:test:vault:1");
        vault
            .put(
                &key,
                &Credential {
                    username: "alice".into(),
                    secret: Secret::Password("s3cr3t-value".into()),
                },
            )
            .unwrap();

        // 锁定后读写必须失败（不能静默用旧密钥）。
        vault.lock().unwrap();
        assert!(!vault.is_unlocked());
        assert!(vault.get(&key).is_err());
        assert!(vault.unlock("wrong-passphrase").is_err());
        assert!(!vault.is_unlocked());

        vault.unlock(PASS).unwrap();
        assert!(vault.is_unlocked());
        let got = vault.get(&key).unwrap();
        assert_eq!(got.username, "alice");
        assert_eq!(got.secret, Secret::Password("s3cr3t-value".into()));
        assert_eq!(vault.list().unwrap().len(), 1);

        // 密文中不能出现明文口令/用户名。
        let conn = vault.conn.lock().unwrap();
        let blob: Vec<u8> = conn
            .query_row("SELECT payload FROM vault_credentials", [], |r| r.get(0))
            .unwrap();
        assert!(!String::from_utf8_lossy(&blob).contains("s3cr3t-value"));
        assert!(!String::from_utf8_lossy(&blob).contains("alice"));
    }

    #[test]
    fn ciphertext_is_bound_to_credential_ref() {
        let vault = Vault::in_memory().unwrap();
        vault.initialize(PASS).unwrap();
        let a = CredentialRef::new("jokershell:test:vault:a");
        let b = CredentialRef::new("jokershell:test:vault:b");
        for (k, u) in [(&a, "alice"), (&b, "bob")] {
            vault
                .put(
                    k,
                    &Credential {
                        username: u.into(),
                        secret: Secret::Password("p".into()),
                    },
                )
                .unwrap();
        }
        // 模拟攻击者把 B 的密文挪到 A 名下：AAD 绑定后解密必须失败。
        {
            let conn = vault.conn.lock().unwrap();
            let pa: Vec<u8> = conn
                .query_row(
                    "SELECT payload FROM vault_credentials WHERE cred_ref = ?1",
                    params![a.as_str()],
                    |r| r.get(0),
                )
                .unwrap();
            let pb: Vec<u8> = conn
                .query_row(
                    "SELECT payload FROM vault_credentials WHERE cred_ref = ?1",
                    params![b.as_str()],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "UPDATE vault_credentials SET payload = ?2 WHERE cred_ref = ?1",
                params![a.as_str(), pb],
            )
            .unwrap();
            conn.execute(
                "UPDATE vault_credentials SET payload = ?2 WHERE cred_ref = ?1",
                params![b.as_str(), pa],
            )
            .unwrap();
        }
        assert!(vault.get(&a).is_err());
        assert!(vault.get(&b).is_err());
    }

    #[test]
    fn change_passphrase_keeps_credentials_and_invalidates_old() {
        let vault = Vault::in_memory().unwrap();
        vault.initialize(PASS).unwrap();
        let key = CredentialRef::new("jokershell:test:vault:2");
        vault
            .put(
                &key,
                &Credential {
                    username: "bob".into(),
                    secret: Secret::NtHash("32ed87bdb5fdc5e9cba88547376818d4".into()),
                },
            )
            .unwrap();

        assert!(vault
            .change_passphrase("wrong", "new-passphrase-ok")
            .is_err());
        vault.change_passphrase(PASS, "new-passphrase-ok").unwrap();
        vault.lock().unwrap();
        assert!(vault.unlock(PASS).is_err());
        vault.unlock("new-passphrase-ok").unwrap();
        assert_eq!(
            vault.get(&key).unwrap().secret,
            Secret::NtHash("32ed87bdb5fdc5e9cba88547376818d4".into())
        );
    }

    #[test]
    fn change_passphrase_rotates_data_key_and_reencrypts_rows() {
        let vault = Vault::in_memory().unwrap();
        vault.initialize(PASS).unwrap();
        let key = CredentialRef::new("jokershell:test:vault:rotate");
        vault
            .put(
                &key,
                &Credential {
                    username: "rot".into(),
                    secret: Secret::Password("rotate-secret".into()),
                },
            )
            .unwrap();
        let old_dk = *vault.export_key().unwrap();
        let old_blob: Vec<u8> = {
            let conn = vault.conn.lock().unwrap();
            conn.query_row(
                "SELECT payload FROM vault_credentials WHERE cred_ref = ?1",
                params![key.as_str()],
                |r| r.get(0),
            )
            .unwrap()
        };
        vault.change_passphrase(PASS, "rotated-passphrase").unwrap();
        // 内存中的解锁 DK 必须同步轮换，否则后续读写会用旧 DK 解密失败。
        assert!(vault.is_unlocked());
        let new_dk = *vault.export_key().unwrap();
        assert_ne!(old_dk, new_dk, "修改主口令必须轮换数据密钥 DK");
        let new_blob: Vec<u8> = {
            let conn = vault.conn.lock().unwrap();
            conn.query_row(
                "SELECT payload FROM vault_credentials WHERE cred_ref = ?1",
                params![key.as_str()],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_ne!(old_blob, new_blob, "全部凭证必须用新 DK + 新 nonce 重加密");
        assert_eq!(vault.get(&key).unwrap().username, "rot");
        // 锁定后旧口令失效，新口令可解密重加密后的凭证。
        vault.lock().unwrap();
        assert!(vault.unlock(PASS).is_err());
        vault.unlock("rotated-passphrase").unwrap();
        assert_eq!(vault.get(&key).unwrap().username, "rot");
    }

    #[test]
    fn reset_compacts_and_allows_fresh_initialization_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reset-compact.db");
        {
            let vault = Vault::open(&path).unwrap();
            vault.initialize(PASS).unwrap();
            vault
                .put(
                    &CredentialRef::new("jokershell:test:vault:reset-compact"),
                    &Credential {
                        username: "u".into(),
                        secret: Secret::Password("secret".into()),
                    },
                )
                .unwrap();
            assert_eq!(vault.reset().unwrap(), 1);
            vault.initialize("brand-new-passphrase").unwrap();
        }
        let vault = Vault::open(&path).unwrap();
        vault.unlock("brand-new-passphrase").unwrap();
        assert!(vault
            .get(&CredentialRef::new("jokershell:test:vault:reset-compact"))
            .is_err());
    }

    #[test]
    fn passphrase_rotation_and_reset_leave_no_old_ciphertext_in_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("residue.db");
        let vault = Vault::open(&path).unwrap();
        vault.initialize(PASS).unwrap();
        let key = CredentialRef::new("jokershell:test:vault:residue");
        vault
            .put(
                &key,
                &Credential {
                    username: "res".into(),
                    secret: Secret::Password("residue-secret".into()),
                },
            )
            .unwrap();
        let old_blob: Vec<u8> = {
            let conn = vault.conn.lock().unwrap();
            conn.query_row(
                "SELECT payload FROM vault_credentials WHERE cred_ref = ?1",
                params![key.as_str()],
                |r| r.get(0),
            )
            .unwrap()
        };
        vault.change_passphrase(PASS, "rotated-passphrase-2").unwrap();
        let new_blob: Vec<u8> = {
            let conn = vault.conn.lock().unwrap();
            conn.query_row(
                "SELECT payload FROM vault_credentials WHERE cred_ref = ?1",
                params![key.as_str()],
                |r| r.get(0),
            )
            .unwrap()
        };
        let disk_bytes = |p: &Path| {
            let mut all = std::fs::read(p).unwrap_or_default();
            for suffix in ["-wal", "-shm"] {
                let mut os = p.as_os_str().to_os_string();
                os.push(suffix);
                all.extend(std::fs::read(std::path::PathBuf::from(os)).unwrap_or_default());
            }
            all
        };
        let after_rotate = disk_bytes(&path);
        assert!(
            !after_rotate
                .windows(old_blob.len())
                .any(|w| w == old_blob.as_slice()),
            "改口令后旧密文不应残留在数据库/WAL 文件中"
        );
        // 重置后新密文同样不得残留。
        vault.reset().unwrap();
        let after_reset = disk_bytes(&path);
        assert!(
            !after_reset
                .windows(new_blob.len())
                .any(|w| w == new_blob.as_slice()),
            "重置后凭据密文不应残留在数据库/WAL 文件中"
        );
    }

    #[test]
    fn persistence_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.db");
        {
            let vault = Vault::open(&path).unwrap();
            vault.initialize(PASS).unwrap();
            vault
                .put(
                    &CredentialRef::new("jokershell:test:vault:3"),
                    &Credential {
                        username: "carol".into(),
                        secret: Secret::Password("persisted".into()),
                    },
                )
                .unwrap();
        }
        // 新实例默认锁定，解锁后可读取——证明是真正落盘的持久化。
        let vault = Vault::open(&path).unwrap();
        assert!(!vault.is_unlocked());
        vault.unlock(PASS).unwrap();
        assert_eq!(
            vault
                .get(&CredentialRef::new("jokershell:test:vault:3"))
                .unwrap()
                .username,
            "carol"
        );
    }

    #[test]
    fn lazy_unlock_from_dk_file_needs_no_explicit_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lazy.db");
        let dk_file = dir.path().join("vault.key");
        let a = CredentialRef::new("jokershell:test:vault:lazy-a");
        let b = CredentialRef::new("jokershell:test:vault:lazy-b");
        {
            let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
            vault.initialize(PASS).unwrap();
            let key = vault.export_key().unwrap();
            crate::local_key::save_dk(dir.path(), &key).unwrap();
            vault
                .put(
                    &a,
                    &Credential {
                        username: "dave".into(),
                        secret: Secret::Password("lazy-secret".into()),
                    },
                )
                .unwrap();
        }

        // 新实例内存中无 DK，但本地 vault.key 有效：引擎就绪，首次读写自动加载 DK。
        let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
        assert!(!vault.is_unlocked());
        assert!(vault.is_ready());
        assert_eq!(vault.get(&a).unwrap().username, "dave");
        assert!(vault.is_unlocked());
        // 写入同样无需显式 unlock。
        vault
            .put(
                &b,
                &Credential {
                    username: "erin".into(),
                    secret: Secret::Password("another-secret".into()),
                },
            )
            .unwrap();
        assert_eq!(vault.list().unwrap().len(), 2);
    }

    #[test]
    fn lazy_unlock_rejects_corrupt_or_mismatched_dk_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lazy-bad.db");
        let dk_file = dir.path().join("vault.key");
        let key = CredentialRef::new("jokershell:test:vault:lazy-bad");
        {
            let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
            vault.initialize(PASS).unwrap();
            vault
                .put(
                    &key,
                    &Credential {
                        username: "frank".into(),
                        secret: Secret::Password("secret".into()),
                    },
                )
                .unwrap();
            // 格式合法但属于"另一个保险库"的 DK：canary 校验必须拒绝。
            crate::local_key::save_dk(dir.path(), &[0x11u8; 32]).unwrap();
        }
        let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
        assert!(!vault.is_ready());
        assert!(vault.get(&key).is_err());
        assert!(!vault.is_unlocked());

        // 文件内容损坏（非 hex）同样不能解锁。Windows 上 vault.key 是只读文件，先清除再重写。
        crate::local_key::clear_dk(dir.path()).unwrap();
        std::fs::write(&dk_file, b"not-a-dk").unwrap();
        assert!(!vault.is_ready());
        assert!(vault.get(&key).is_err());
        assert!(!vault.is_unlocked());
        // 保险库本身仍可通过主口令恢复。
        vault.unlock(PASS).unwrap();
        assert_eq!(vault.get(&key).unwrap().username, "frank");
    }

    #[test]
    fn lock_clears_local_dk_and_stops_lazy_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lazy-lock.db");
        let dk_file = dir.path().join("vault.key");
        let key = CredentialRef::new("jokershell:test:vault:lazy-lock");
        let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
        vault.initialize(PASS).unwrap();
        let good = *vault.export_key().unwrap();
        crate::local_key::save_dk(dir.path(), &good).unwrap();
        vault
            .put(
                &key,
                &Credential {
                    username: "grace".into(),
                    secret: Secret::Password("secret".into()),
                },
            )
            .unwrap();
        assert!(vault.is_ready());

        vault.lock().unwrap();
        assert!(!vault.is_unlocked());
        assert!(!vault.is_ready());
        assert!(vault.get(&key).is_err());
        // 重新解锁会重建本地 DK 文件，按需解密恢复可用。
        vault.restore_key(good).unwrap();
        crate::local_key::save_dk(dir.path(), &good).unwrap();
        assert!(vault.is_ready());
        assert_eq!(vault.get(&key).unwrap().username, "grace");
    }

    #[test]
    fn lock_epoch_blocks_stale_lazy_restore() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("race.db");
        let dk_file = dir.path().join("vault.key");
        let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
        vault.initialize(PASS).unwrap();
        let key = *vault.export_key().unwrap();
        crate::local_key::save_dk(dir.path(), &key).unwrap();
        let stale_epoch = vault.lock_epoch.load(Ordering::SeqCst);
        vault.lock().unwrap();
        // 模拟懒加载线程在 lock() 之前读到 DK、lock() 返回后才写回内存。
        assert!(!vault.restore_key_at_epoch(key, stale_epoch).unwrap());
        assert!(!vault.is_unlocked());
        // 当前代次仍可正常恢复（用户显式解锁路径）。
        let epoch = vault.lock_epoch.load(Ordering::SeqCst);
        assert!(vault.restore_key_at_epoch(key, epoch).unwrap());
        assert!(vault.is_unlocked());
    }

    #[test]
    fn passphrase_operation_works_after_lock_without_dk_file() {
        let vault = Vault::in_memory().unwrap();
        vault.initialize(PASS).unwrap();
        let key = CredentialRef::new("jokershell:test:vault:pass-op");
        vault
            .put(
                &key,
                &Credential {
                    username: "lock".into(),
                    secret: Secret::Password("secret".into()),
                },
            )
            .unwrap();
        vault.lock().unwrap();
        assert!(!vault.is_unlocked());
        // 锁定且无 vault.key：普通读取失败，但携带正确主口令的导出/查看必须成功。
        assert!(vault.get(&key).is_err());
        assert_eq!(
            vault.get_with_passphrase(&key, PASS).unwrap().username,
            "lock"
        );
        let all = vault.export_all_with_passphrase(PASS).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, key);
        assert!(!vault.is_unlocked(), "临时口令操作不得改变锁定状态");
    }

    #[test]
    fn unhex_rejects_non_ascii_without_panicking() {
        // "你" 为 3 字节；偶数长度的中文串旧实现按 &text[i..i+2] 切会 panic。
        assert!(Vault::unhex(&"你".repeat(32)).is_err());
        assert!(Vault::unhex(&format!("{}a", "你".repeat(21))).is_err());
        assert!(Vault::unhex("abc").is_err());
        assert!(Vault::unhex("zz").is_err());
        assert_eq!(
            Vault::unhex(&"0f".repeat(3)).unwrap(),
            vec![0x0f, 0x0f, 0x0f]
        );
    }

    #[test]
    fn restore_key_verifies_dk_binding() {
        let vault = Vault::in_memory().unwrap();
        vault.initialize(PASS).unwrap();
        let good = *vault.export_key().unwrap();
        let key = CredentialRef::new("jokershell:test:vault:restore");
        vault.lock().unwrap();

        // 陈旧的/伪造的自动解锁密钥必须被拒绝，且不能进入"已解锁"状态。
        assert!(vault.restore_key([0u8; 32]).is_err());
        assert!(!vault.is_unlocked());
        assert!(vault
            .put(
                &key,
                &Credential {
                    username: "u".into(),
                    secret: Secret::Password("p".into()),
                }
            )
            .is_err());

        vault.restore_key(good).unwrap();
        assert!(vault.is_unlocked());
        vault
            .put(
                &key,
                &Credential {
                    username: "u".into(),
                    secret: Secret::Password("p".into()),
                },
            )
            .unwrap();
        assert_eq!(vault.get(&key).unwrap().username, "u");
    }

    #[test]
    fn unlock_backfills_canary_for_legacy_vault() {
        let vault = Vault::in_memory().unwrap();
        vault.initialize(PASS).unwrap();
        let good = *vault.export_key().unwrap();
        // 模拟旧版本库：初始化时未写 canary。
        {
            let conn = vault.conn.lock().unwrap();
            conn.execute(
                "DELETE FROM vault_meta WHERE key = ?1",
                params![DK_CANARY_KEY],
            )
            .unwrap();
        }
        vault.lock().unwrap();
        // 旧库无 canary 时自动解锁应拒绝，降级为主口令。
        assert!(vault.restore_key(good).is_err());
        vault.unlock(PASS).unwrap();
        assert!(vault.dk_matches(&Zeroizing::new(good)).unwrap());
        vault.lock().unwrap();
        vault.restore_key(good).unwrap();
        assert!(vault.is_unlocked());
    }

    #[test]
    fn query_error_is_not_reported_as_missing_credential() {
        let vault = Vault::in_memory().unwrap();
        vault.initialize(PASS).unwrap();
        let key = CredentialRef::new("jokershell:test:vault:not-found");
        assert!(matches!(
            vault.get(&key),
            Err(DomainError::UserError { .. })
        ));

        // 破坏表结构模拟数据库故障：必须上报 StorageError 而不是"未找到凭证"。
        {
            let conn = vault.conn.lock().unwrap();
            conn.execute_batch("DROP TABLE vault_credentials;").unwrap();
        }
        let err = vault.get(&key).unwrap_err();
        assert!(
            matches!(err, DomainError::StorageError { .. }),
            "应符合存储错误而非未找到: {err}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn open_tightens_vault_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault-perm.db");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _vault = Vault::open(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "保险库文件权限应为 0600");
    }

    #[test]
    fn reset_clears_credentials_and_meta_allowing_reinit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault-reset.db");
        let vault =
            Vault::open_with_dk_file(&path, dir.path().join(crate::local_key::DK_FILE_NAME))
                .unwrap();
        vault.initialize(PASS).unwrap();
        let dk = vault.export_key().unwrap();
        crate::local_key::save_dk(dir.path(), &dk).unwrap();
        let k = CredentialRef::new("jokershell:test:reset:1");
        vault
            .put(
                &k,
                &Credential {
                    username: "root".into(),
                    secret: Secret::Password("secret".into()),
                },
            )
            .unwrap();
        assert!(vault.is_initialized());
        let deleted = vault.reset().unwrap();
        assert_eq!(deleted, 1);
        assert!(!vault.is_initialized());
        assert!(!vault.is_unlocked());
        assert!(crate::local_key::load_dk(dir.path()).is_none());

        // 重置后可用新主口令重新初始化，旧凭据已清空。
        vault.initialize("brand-new-passphrase").unwrap();
        assert!(vault.is_initialized());
        assert!(vault.is_unlocked());
        assert!(vault.get(&k).is_err());
    }

    #[test]
    fn change_passphrase_while_locked_stays_locked_and_does_not_recreate_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("locked-change.db");
        let dk_file = dir.path().join("vault.key");
        let key = CredentialRef::new("jokershell:test:vault:locked-change");
        let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
        vault.initialize(PASS).unwrap();
        vault
            .put(
                &key,
                &Credential {
                    username: "locked".into(),
                    secret: Secret::Password("secret".into()),
                },
            )
            .unwrap();
        let dk = *vault.export_key().unwrap();
        crate::local_key::save_dk(dir.path(), &dk).unwrap();
        vault.lock().unwrap();
        assert!(!vault.is_unlocked());
        assert!(!dk_file.exists());

        // 锁定态下改口令：必须正常轮换 DB 密钥，但保持锁定且绝不重建 vault.key。
        vault.change_passphrase(PASS, "new-passphrase-ok").unwrap();
        assert!(!vault.is_unlocked(), "改口令不得撤销先前的 lock()");
        assert!(!vault.is_ready(), "不得凭旧 vault.key 自动恢复");
        assert!(!dk_file.exists(), "锁定态改口令不得重建 vault.key");
        assert!(vault.get(&key).is_err());
        assert!(vault.unlock(PASS).is_err(), "旧口令应失效");
        vault.unlock("new-passphrase-ok").unwrap();
        assert_eq!(vault.get(&key).unwrap().username, "locked");
    }

    #[test]
    fn change_passphrase_updates_existing_key_file_and_rotates_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("keyfile-change.db");
        let dk_file = dir.path().join("vault.key");
        let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
        vault.initialize(PASS).unwrap();
        let old_dk = *vault.export_key().unwrap();
        crate::local_key::save_dk(dir.path(), &old_dk).unwrap();
        let epoch = vault.lock_epoch.load(Ordering::SeqCst);
        vault.change_passphrase(PASS, "new-passphrase-ok").unwrap();
        assert!(vault.is_unlocked());
        let new_dk = *vault.export_key().unwrap();
        assert_ne!(new_dk, old_dk);
        assert_eq!(
            crate::local_key::load_dk(dir.path()),
            Some(new_dk),
            "已存在的 vault.key 必须同步为新 DK"
        );
        assert!(vault.lock_epoch.load(Ordering::SeqCst) > epoch);
        // 旧 DK/旧代次的懒加载恢复不得再把旧 DK 写回。
        assert!(!matches!(
            vault.restore_key_at_epoch(old_dk, epoch),
            Ok(true)
        ));
        assert_eq!(*vault.export_key().unwrap(), new_dk);
    }

    #[test]
    fn change_passphrase_updates_key_file_for_lazy_ready_vault_without_memory_dk() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lazy-change.db");
        let dk_file = dir.path().join("vault.key");
        let key = CredentialRef::new("jokershell:test:vault:lazy-change");
        {
            let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
            vault.initialize(PASS).unwrap();
            vault
                .put(
                    &key,
                    &Credential {
                        username: "lazy".into(),
                        secret: Secret::Password("secret".into()),
                    },
                )
                .unwrap();
            let dk = *vault.export_key().unwrap();
            crate::local_key::save_dk(dir.path(), &dk).unwrap();
        }
        // 新进程实例：内存中无 DK，但 vault.key 有效（懒加载就绪）。
        let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
        assert!(!vault.is_unlocked());
        assert!(vault.is_ready());
        vault.change_passphrase(PASS, "new-passphrase-ok").unwrap();
        assert!(!vault.is_unlocked(), "原本未载入内存的实例改口令后仍保持懒加载语义");
        assert!(vault.is_ready(), "新 vault.key 必须有效");
        assert_eq!(vault.get(&key).unwrap().username, "lazy");
        assert!(std::fs::read_dir(dir.path()).unwrap().all(|e| {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            !name.contains(".tmp-")
        }));
    }

    #[test]
    fn change_passphrase_returns_ok_after_commit_even_if_key_file_update_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("keyfail.db");
        // 用同名目录占住 vault.key 路径，模拟本地密钥文件无法写入/替换。
        let dk_file = dir.path().join("vault.key");
        std::fs::create_dir(&dk_file).unwrap();
        let key = CredentialRef::new("jokershell:test:vault:keyfail");
        let vault = Vault::open_with_dk_file(&db, &dk_file).unwrap();
        vault.initialize(PASS).unwrap();
        vault
            .put(
                &key,
                &Credential {
                    username: "u".into(),
                    secret: Secret::Password("secret".into()),
                },
            )
            .unwrap();
        // 数据库提交是权威成功点：key 文件失败不得把已生效的改口令报成失败。
        vault.change_passphrase(PASS, "new-passphrase-ok").unwrap();
        assert!(vault.is_unlocked());
        assert_eq!(vault.get(&key).unwrap().username, "u");
        // 重新打开保险库：新口令可解锁并读取重加密凭证，旧口令失效。
        drop(vault);
        let reopened = Vault::open(&db).unwrap();
        assert!(reopened.unlock(PASS).is_err());
        reopened.unlock("new-passphrase-ok").unwrap();
        assert_eq!(reopened.get(&key).unwrap().username, "u");
        let _ = std::fs::remove_dir_all(&dk_file);
    }

    #[test]
    fn concurrent_change_passphrase_and_lock_leave_consistent_locked_state() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("race-change-lock.db");
        let dk_file = dir.path().join("vault.key");
        let key = CredentialRef::new("jokershell:test:vault:race-change-lock");
        let vault = Arc::new(Vault::open_with_dk_file(&db, &dk_file).unwrap());
        vault.initialize(PASS).unwrap();
        vault
            .put(
                &key,
                &Credential {
                    username: "race".into(),
                    secret: Secret::Password("secret".into()),
                },
            )
            .unwrap();
        let dk = *vault.export_key().unwrap();
        crate::local_key::save_dk(dir.path(), &dk).unwrap();

        let v1 = vault.clone();
        let changer = std::thread::spawn(move || v1.change_passphrase(PASS, "new-passphrase-ok"));
        let v2 = vault.clone();
        let locker = std::thread::spawn(move || v2.lock());
        let change_res = changer.join().unwrap();
        let lock_res = locker.join().unwrap();
        // 串行化后两种执行顺序的最终不变量都应为：锁定、无 vault.key、
        // 数据库已使用新口令（若 change 失败也只可能是并发下旧口令校验失败，
        // 但此处无 reset 且 op_lock 串行，旧口令始终有效 -> change 必须成功）。
        change_res.unwrap();
        lock_res.unwrap();
        assert!(!vault.is_unlocked(), "lock 不得被并发改口令撤销");
        assert!(!dk_file.exists(), "锁定后不得残留新/旧 vault.key");
        assert!(vault.get(&key).is_err());
        assert!(vault.unlock(PASS).is_err());
        vault.unlock("new-passphrase-ok").unwrap();
        assert_eq!(vault.get(&key).unwrap().username, "race");
    }
}
