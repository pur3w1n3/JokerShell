//! SMB2/3 客户端：支持密码与 NT hash（pass-the-hash）认证。
//!
//! 基于 fork 的 `smb2` crate（vendor/smb2，新增 `nt_hash` 字段）：
//! NT hash 直接作为 NTOWF 参与 NTLMv2 挑战响应，等价于知道明文密码。
//! 这复刻了 wmiexec.py / wmiexec-pro 的认证链路：SMB2 SESSION_SETUP 内嵌 NTLMSSP，
//! 密码或 hash 在这里被校验；成功后建立 IPC$ 会话，可进一步走 DCOM/WMI。

use smb2::{ClientConfig, FileDownload, FileWriter, SmbClient, Tree};
use std::collections::HashMap;
use tracing::info;

/// 服务端修改：RDP 受限管理员开关（MS-RRP 直写注册表）。
pub mod ram;
pub use ram::{
    enable_restricted_admin, restricted_admin_status, RamOutcome, RamStatus, LSA_SUBKEY, VALUE_NAME,
};

/// 高层 SMB 会话：持有 client 与已连接的共享树，供 UI 文件面板复用。
pub struct SmbSession {
    pub client: SmbClient,
    trees: HashMap<String, Tree>,
}

#[derive(Debug, Clone)]
pub struct SmbEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    /// 目录项是 junction / symlink 等重解析点时恒为 true。
    /// 递归删除绝不能展开它，否则会删到链接目标的内容。
    pub is_link: bool,
    pub size: u64,
}

/// `stat` 的精简结果（只暴露文件面板需要的字段）。
#[derive(Debug, Clone)]
pub struct SmbStat {
    pub size: u64,
    pub is_dir: bool,
    pub is_link: bool,
}

/// 流式下载句柄：每次只取一个分块，调用方边读边写，不把整个文件读进内存。
pub struct SmbDownload {
    inner: FileDownload<'static>,
}

impl SmbDownload {
    /// 文件总大小（打开时由 CREATE 响应给出）。
    pub fn size(&self) -> u64 {
        self.inner.size()
    }

    /// 取下一个分块；`None` 表示已到 EOF（句柄同时关闭）。
    pub async fn next_chunk(&mut self) -> Option<Result<Vec<u8>>> {
        match self.inner.next_chunk().await {
            None => None,
            Some(Ok(bytes)) => Some(Ok(bytes)),
            Some(Err(e)) => Some(Err(SmbError::Other(format!("读取文件失败: {e}")))),
        }
    }
}

/// 流式上传句柄：调用方按块推送数据，内存占用与文件大小无关。
pub struct SmbUpload {
    inner: FileWriter,
}

impl SmbUpload {
    /// 推送下一块数据（内部按 SMB 协商的 MaxWriteSize 拆分并流水线发送）。
    pub async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.inner
            .write_chunk(data)
            .await
            .map_err(|e| SmbError::Other(format!("写入文件失败: {e}")))
    }

    /// 冲刷并关闭句柄，返回服务器确认写入的总字节数。
    pub async fn finish(self) -> Result<u64> {
        self.inner
            .finish()
            .await
            .map_err(|e| SmbError::Other(format!("完成上传失败: {e}")))
    }

    /// 放弃未发送数据并关闭句柄（不 fsync），用于取消/错误路径。
    pub async fn abort(self) -> Result<u64> {
        self.inner
            .abort()
            .await
            .map_err(|e| SmbError::Other(format!("中止上传失败: {e}")))
    }

    /// 服务器已确认写入的字节数。
    pub fn bytes_written(&self) -> u64 {
        self.inner.bytes_written()
    }
}

/// 规范化共享内路径：`\` 视为分隔符，合并重复 `/`，去掉首尾 `/` 与空段。
/// 不解析 `..`：那是服务端语义，客户端擅自折叠会改变目标。
pub fn normalize_share_path(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// 拼接共享内路径（父目录 + 子项名），结果恒为共享根相对路径。
pub fn join_share_path(parent: &str, name: &str) -> String {
    normalize_share_path(&format!("{parent}/{name}"))
}

impl SmbSession {
    pub async fn connect(target: &SmbTarget) -> Result<Self> {
        let client = authenticate(target).await?;
        Ok(Self {
            client,
            trees: HashMap::new(),
        })
    }

    pub async fn list_shares(&mut self) -> Result<Vec<String>> {
        self.client
            .list_shares()
            .await
            .map(|v| v.iter().map(|s| s.name.clone()).collect())
            .map_err(|e| SmbError::Other(format!("列共享失败: {e}")))
    }

    pub async fn connect_share(&mut self, share: &str) -> Result<()> {
        if self.trees.contains_key(share) {
            return Ok(());
        }
        let tree = self
            .client
            .connect_share(share)
            .await
            .map_err(|e| SmbError::Other(format!("连接共享 {share} 失败: {e}")))?;
        self.trees.insert(share.to_string(), tree);
        Ok(())
    }

    pub async fn list_dir(&mut self, share: &str, path: &str) -> Result<Vec<SmbEntry>> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get_mut(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        let entries = self
            .client
            .list_directory(tree, path)
            .await
            .map_err(|e| SmbError::Other(friendly_smb_dir_error(&e.to_string())))?;
        Ok(entries
            .into_iter()
            .filter(|e| e.name != "." && e.name != "..")
            .map(|e| {
                let is_link = e.is_link();
                let p = if path.is_empty() {
                    e.name.clone()
                } else {
                    format!("{}/{}", path.trim_end_matches('/'), e.name)
                };
                SmbEntry {
                    name: e.name,
                    path: p,
                    is_dir: e.is_directory,
                    is_link,
                    size: e.size,
                }
            })
            .collect())
    }

    pub async fn read_file(&mut self, share: &str, path: &str) -> Result<Vec<u8>> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get_mut(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        self.client
            .read_file(tree, path)
            .await
            .map_err(|e| SmbError::Other(format!("读文件失败: {e}")))
    }

    pub async fn write_file(&mut self, share: &str, path: &str, data: &[u8]) -> Result<()> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        self.client
            .write_file(tree, path, data)
            .await
            .map_err(|e| SmbError::Other(format!("写文件失败: {e}")))?;
        Ok(())
    }

    /// 查询单个路径的属性（文件 / 目录 / 链接）。
    pub async fn stat(&mut self, share: &str, path: &str) -> Result<SmbStat> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get_mut(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        let info = self
            .client
            .stat(tree, path)
            .await
            .map_err(|e| SmbError::Other(format!("查询属性失败: {e}")))?;
        Ok(SmbStat {
            size: info.size,
            is_dir: info.is_directory,
            is_link: info.is_link(),
        })
    }

    /// 新建目录。
    pub async fn create_dir(&mut self, share: &str, path: &str) -> Result<()> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        self.client
            .create_directory(tree, path)
            .await
            .map_err(|e| SmbError::Other(format!("新建目录失败: {e}")))
    }

    /// 删除单个文件（重解析点只删链接本身）。
    pub async fn delete_file(&mut self, share: &str, path: &str) -> Result<()> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        self.client
            .delete_file(tree, path)
            .await
            .map_err(|e| SmbError::Other(format!("删除文件失败: {e}")))
    }

    /// 删除空目录（递归删除由 [`SmbSession::remove`] 负责）。
    pub async fn delete_dir(&mut self, share: &str, path: &str) -> Result<()> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        self.client
            .delete_directory(tree, path)
            .await
            .map_err(|e| SmbError::Other(format!("删除目录失败: {e}")))
    }

    /// 删除链接本身（junction / symlink），不触碰目标。
    pub async fn delete_link(&mut self, share: &str, path: &str) -> Result<()> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        self.client
            .delete_link(tree, path)
            .await
            .map_err(|e| SmbError::Other(format!("删除链接失败: {e}")))
    }

    /// 重命名 / 同共享内移动。
    pub async fn rename(&mut self, share: &str, from: &str, to: &str) -> Result<()> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        self.client
            .rename(tree, from, to)
            .await
            .map_err(|e| SmbError::Other(format!("重命名失败: {e}")))
    }

    /// 打开流式下载：大文件按分块读取，内存占用与文件大小无关。
    pub async fn open_download(&mut self, share: &str, path: &str) -> Result<SmbDownload> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        let inner = self
            .client
            .open_file_download(tree, path)
            .await
            .map_err(|e| SmbError::Other(format!("打开下载失败: {e}")))?;
        Ok(SmbDownload { inner })
    }

    /// 打开流式上传：先 CREATE/截断远端文件，随后按块写入，避免整文件入内存。
    pub async fn open_upload(&mut self, share: &str, path: &str) -> Result<SmbUpload> {
        self.connect_share(share).await?;
        let tree = self
            .trees
            .get(share)
            .ok_or_else(|| SmbError::Other("共享未连接".into()))?;
        let writer = self
            .client
            .create_file_writer(tree, path)
            .await
            .map_err(|e| SmbError::Other(format!("打开上传失败: {e}")))?;
        Ok(SmbUpload { inner: writer })
    }

    /// 删除文件、空目录或递归删除目录；链接只删链接本身。
    pub async fn remove(&mut self, share: &str, path: &str) -> Result<()> {
        let st = self.stat(share, path).await?;
        if st.is_link {
            return self.delete_link(share, path).await;
        }
        if st.is_dir {
            let mut ops = ShareOps {
                session: self,
                share,
            };
            remove_tree_with(&mut ops, path).await
        } else {
            self.delete_file(share, path).await
        }
    }
}

/// 递归删除所需的最小操作集：生产实现是 [`SmbSession`]，单测用内存假文件系统。
#[allow(async_fn_in_trait)]
trait RemoveOps {
    async fn list(&mut self, path: &str) -> Result<Vec<SmbEntry>>;
    /// 路径是否为重解析点（链接）。列目录未必可靠（Samba 会把 Unix symlink
    /// 列成目标类型），下钻前再 stat 一次，避免递归删到链接目标。
    async fn is_link(&mut self, path: &str) -> Result<bool>;
    async fn remove_file(&mut self, path: &str) -> Result<()>;
    async fn remove_dir(&mut self, path: &str) -> Result<()>;
}

struct ShareOps<'a> {
    session: &'a mut SmbSession,
    share: &'a str,
}

impl RemoveOps for ShareOps<'_> {
    async fn list(&mut self, path: &str) -> Result<Vec<SmbEntry>> {
        self.session.list_dir(self.share, path).await
    }

    async fn is_link(&mut self, path: &str) -> Result<bool> {
        Ok(self.session.stat(self.share, path).await?.is_link)
    }

    async fn remove_file(&mut self, path: &str) -> Result<()> {
        self.session.delete_file(self.share, path).await
    }

    async fn remove_dir(&mut self, path: &str) -> Result<()> {
        self.session.delete_dir(self.share, path).await
    }
}

/// 显式栈迭代删除：普通文件立即删除，真实目录入栈；最后按后序（子目录先于父目录）删空目录。
/// 目录链接（junction / symlink）不展开，直接删链接本身，避免删到目标内容。
async fn remove_tree_with<O: RemoveOps>(ops: &mut O, root: &str) -> Result<()> {
    let mut stack = vec![root.to_string()];
    let mut dirs = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in ops.list(&dir).await? {
            if entry.is_dir {
                if entry.is_link || ops.is_link(&entry.path).await? {
                    ops.remove_dir(&entry.path).await?;
                } else {
                    stack.push(entry.path);
                }
            } else {
                ops.remove_file(&entry.path).await?;
            }
        }
        dirs.push(dir);
    }
    for dir in dirs.into_iter().rev() {
        ops.remove_dir(&dir).await?;
    }
    Ok(())
}

/// 通过 SMB（NT hash 认证）读取远端文件，用于验证 WMI 命令执行的产物。
pub async fn read_file_with_hash(target: &SmbTarget, share: &str, path: &str) -> Result<Vec<u8>> {
    let mut client = authenticate(target).await?;
    let mut tree = client
        .connect_share(share)
        .await
        .map_err(|e| SmbError::Other(format!("连接共享失败: {e}")))?;
    let data = client
        .read_file(&mut tree, path)
        .await
        .map_err(|e| SmbError::Other(format!("读文件失败: {e}")))?;
    Ok(data)
}

/// 通过 DCOM/WMI 执行命令（支持明文密码与 NT hash 两种凭证，参考 wmiexec-pro 认证链路）。
/// 返回 HRESULT，0 表示进程创建成功。命令在远端 WmiPrvSE 下以该用户身份运行。
/// 输出需重定向到文件再通过 SMB 读回（经典 wmiexec 做法）。
pub async fn exec_wmi(target: &SmbTarget, command: &str) -> Result<i32> {
    let (password, nt_hash_bytes) = match &target.secret {
        SmbSecret::Password(p) => (p.as_str(), None),
        SmbSecret::NtHash(nt_hash_hex) => {
            let hash = jsh_core::normalize_nt_hash(nt_hash_hex).map_err(SmbError::Invalid)?;
            let mut bytes = [0u8; 16];
            for (i, chunk) in hash.as_bytes().chunks(2).enumerate() {
                bytes[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap_or(""), 16)
                    .map_err(|e| SmbError::Invalid(format!("hash 解析失败: {e}")))?;
            }
            ("", Some(bytes))
        }
    };
    let hr = dcerpc::dcom_wmi::wmi_exec(
        &target.host,
        &target.domain,
        &target.username,
        password,
        nt_hash_bytes.as_ref(),
        "",
        command,
    )
    .await
    .map_err(|e| SmbError::Other(format!("WMI 执行失败: {e}")))?;
    Ok(hr)
}

/// 把常见的 SMB2 NTSTATUS 目录错误转成易懂提示（保留原错误细节以便排障）。
fn friendly_smb_dir_error(raw: &str) -> String {
    if raw.contains("STATUS_STOPPED_ON_SYMLINK") {
        "该目录为 Windows 符号链接/联接点（如 All Users / Default User），SMB 共享不允许跨共享跟随"
            .to_string()
    } else if raw.contains("STATUS_ACCESS_DENIED") {
        "无权访问该目录（拒绝访问）".to_string()
    } else if raw.contains("STATUS_OBJECT_NAME_NOT_FOUND")
        || raw.contains("STATUS_OBJECT_PATH_NOT_FOUND")
    {
        "目录不存在或已被移除".to_string()
    } else {
        format!("列目录失败: {raw}")
    }
}

/// 通过 DCOM/WMI 以 NT hash 执行命令（参考 wmiexec-pro 的认证链路）。
/// 返回 HRESULT，0 表示进程创建成功。命令在远端 WmiPrvSE 下以该用户身份运行。
/// 输出需重定向到文件再通过 SMB 读回（经典 wmiexec 做法）。
pub async fn exec_with_hash(
    host: &str,
    domain: &str,
    user: &str,
    nt_hash_hex: &str,
    command: &str,
) -> Result<i32> {
    let hash = jsh_core::normalize_nt_hash(nt_hash_hex).map_err(SmbError::Invalid)?;
    let mut bytes = [0u8; 16];
    for (i, chunk) in hash.as_bytes().chunks(2).enumerate() {
        bytes[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap_or(""), 16)
            .map_err(|e| SmbError::Invalid(format!("hash 解析失败: {e}")))?;
    }
    let hr = dcerpc::dcom_wmi::wmi_exec(host, domain, user, "", Some(&bytes), "", command)
        .await
        .map_err(|e| SmbError::Other(format!("WMI 执行失败: {e}")))?;
    Ok(hr)
}

/// 认证错误（不含任何明文秘密）。
#[derive(Debug, thiserror::Error)]
pub enum SmbError {
    #[error("SMB 连接失败: {0}")]
    Connect(String),
    #[error("SMB 认证失败: {0}")]
    Auth(String),
    #[error("无效参数: {0}")]
    Invalid(String),
    #[error("操作失败: {0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, SmbError>;

/// 认证凭证：明文密码或 32 位 NT hash（二选一）。
#[derive(Debug, Clone)]
pub enum SmbSecret {
    Password(String),
    NtHash(String),
}

impl SmbSecret {
    /// 转成 SMb2 接受的 password 字符串。hash 走 fork 的 `JSH_NTHASH:` 前缀，
    /// vendor/smb2 解析后填入 `NtlmCredentials.nt_hash`，不经过 MD4(password)。
    fn to_smb_password(&self) -> Result<String> {
        match self {
            SmbSecret::Password(p) => Ok(p.clone()),
            SmbSecret::NtHash(h) => {
                let normalized = jsh_core::normalize_nt_hash(h).map_err(SmbError::Invalid)?;
                Ok(format!("JSH_NTHASH:{normalized}"))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct SmbTarget {
    pub host: String,
    pub port: u16,
    pub domain: String,
    pub username: String,
    pub secret: SmbSecret,
}

/// 用给定凭证连到目标，成功即证明认证通过（SMB2 SESSION_SETUP 返回 STATUS_SUCCESS）。
/// 返回 SmbClient 以便后续列共享 / 打开 IPC$ 命名管道 / DCOM。
pub async fn authenticate(target: &SmbTarget) -> Result<SmbClient> {
    if target.host.trim().is_empty() || target.username.trim().is_empty() {
        return Err(SmbError::Invalid("主机与用户名不能为空".into()));
    }
    let password = target.secret.to_smb_password()?;
    // smb2::connect 是便捷函数（5s 超时）；这里用 ClientConfig 放宽到 30s 并传 domain。
    let config = ClientConfig {
        addr: format!("{}:{}", target.host, target.port),
        timeout: std::time::Duration::from_secs(30),
        username: target.username.clone(),
        password,
        domain: target.domain.clone(),
        ..Default::default()
    };
    let client = SmbClient::connect(config)
        .await
        .map_err(|e| SmbError::Auth(format!("{e:?}")))?;
    info!(host = %target.host, user = %target.username, "SMB 认证成功");
    let _ = &target.domain; // 域账号场景后续可通过 ClientConfig 传入。
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nthash_becomes_prefix() {
        let s = SmbSecret::NtHash("32ED87BD B5FDC5E9 CBA88547 376818D4".into());
        assert_eq!(
            s.to_smb_password().unwrap(),
            "JSH_NTHASH:32ed87bdb5fdc5e9cba88547376818d4"
        );
    }

    #[test]
    fn invalid_hash_rejected() {
        assert!(SmbSecret::NtHash("deadbeef".into())
            .to_smb_password()
            .is_err());
    }

    // ─── 路径拼接 ────────────────────────────────────────────────────────

    #[test]
    fn normalize_share_path_unifies_separators() {
        assert_eq!(normalize_share_path(""), "");
        assert_eq!(normalize_share_path("/"), "");
        assert_eq!(normalize_share_path("\\dir//sub\\"), "dir/sub");
        assert_eq!(normalize_share_path("dir/./sub"), "dir/sub");
        // `..` 交由服务端解析，客户端不折叠。
        assert_eq!(normalize_share_path("dir/../sub"), "dir/../sub");
    }

    #[test]
    fn join_share_path_stays_share_relative() {
        assert_eq!(join_share_path("", "a.txt"), "a.txt");
        assert_eq!(join_share_path("dir", "a.txt"), "dir/a.txt");
        assert_eq!(join_share_path("dir/", "sub/"), "dir/sub");
        assert_eq!(join_share_path("/dir", "/sub"), "dir/sub");
        assert_eq!(join_share_path("dir\\sub", "a"), "dir/sub/a");
        assert_eq!(join_share_path("", ""), "");
    }

    // ─── 递归删除 ────────────────────────────────────────────────────────

    fn entry(parent: &str, name: &str, is_dir: bool, is_link: bool) -> SmbEntry {
        SmbEntry {
            name: name.to_string(),
            path: join_share_path(parent, name),
            is_dir,
            is_link,
            size: 0,
        }
    }

    #[derive(Default)]
    struct FakeFs {
        dirs: HashMap<String, Vec<SmbEntry>>,
        /// 列目录看不出来、只有 stat 才能发现的链接（模拟 Samba 的 Unix symlink）。
        links: Vec<String>,
        listed: Vec<String>,
        removed: Vec<String>,
    }

    impl RemoveOps for FakeFs {
        async fn list(&mut self, path: &str) -> Result<Vec<SmbEntry>> {
            self.listed.push(path.to_string());
            Ok(self.dirs.get(path).cloned().unwrap_or_default())
        }

        async fn is_link(&mut self, path: &str) -> Result<bool> {
            Ok(self.links.iter().any(|l| l == path))
        }

        async fn remove_file(&mut self, path: &str) -> Result<()> {
            self.removed.push(format!("file:{path}"));
            Ok(())
        }

        async fn remove_dir(&mut self, path: &str) -> Result<()> {
            self.removed.push(format!("dir:{path}"));
            Ok(())
        }
    }

    #[tokio::test]
    async fn recursive_remove_deletes_files_then_empty_dirs_bottom_up() {
        let mut fs = FakeFs::default();
        fs.dirs.insert(
            "top".into(),
            vec![
                entry("top", "a.txt", false, false),
                entry("top", "sub", true, false),
                entry("top", "link", true, true),
                entry("top", "sneaky", true, false),
            ],
        );
        fs.dirs.insert(
            "top/sub".into(),
            vec![entry("top/sub", "b.txt", false, false)],
        );
        // 列目录看起来是普通目录，stat 才发现是链接：绝不能下钻。
        fs.dirs.insert(
            "top/sneaky".into(),
            vec![entry("top/sneaky", "secret.txt", false, false)],
        );
        fs.links.push("top/sneaky".into());

        remove_tree_with(&mut fs, "top").await.expect("remove");

        // 链接不展开：从不列它的内容，只在遍历父目录时删掉链接本身。
        assert!(!fs.listed.contains(&"top/link".to_string()));
        assert!(!fs.listed.contains(&"top/sneaky".to_string()));
        assert!(!fs
            .removed
            .contains(&"file:top/sneaky/secret.txt".to_string()));
        // 文件先于目录被删；子目录先于父目录被删。
        let pos = |s: &str| fs.removed.iter().position(|x| x == s).expect(s);
        assert!(pos("file:top/a.txt") < pos("dir:top"));
        assert!(pos("file:top/sub/b.txt") < pos("dir:top/sub"));
        assert!(pos("dir:top/sub") < pos("dir:top"));
        assert!(fs.removed.contains(&"dir:top/link".to_string()));
        assert!(fs.removed.contains(&"dir:top/sneaky".to_string()));
        assert_eq!(fs.removed.len(), 6, "{:?}", fs.removed);
    }

    #[tokio::test]
    async fn recursive_remove_propagates_listing_error() {
        struct Failing;
        impl RemoveOps for Failing {
            async fn list(&mut self, path: &str) -> Result<Vec<SmbEntry>> {
                Err(SmbError::Other(format!("拒绝访问: {path}")))
            }
            async fn is_link(&mut self, _path: &str) -> Result<bool> {
                Ok(false)
            }
            async fn remove_file(&mut self, _path: &str) -> Result<()> {
                Ok(())
            }
            async fn remove_dir(&mut self, _path: &str) -> Result<()> {
                Ok(())
            }
        }
        let err = remove_tree_with(&mut Failing, "top").await.unwrap_err();
        assert!(err.to_string().contains("拒绝访问"), "{err}");
    }
}
