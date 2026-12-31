//! 已知主机密钥持久化：兼容 OpenSSH `~/.ssh/known_hosts` 格式（TOFU + 变更告警）。
//!
//! 设计要点
//! --------
//! - **读**：同时接受 OpenSSH 标准行（`host ssh-ed25519 AAAA...` / `host SHA256:xxx`、
//!   `[host]:port`、逗号多主机、`*`/`?` 通配符、`!` 否定、`|1|salt|hash` 哈希化主机）
//!   与旧版自造格式（`host:port<TAB>SHA256:xxx`，读取时迁移为 OpenSSH 主机模式）。
//! - **写**：只写 OpenSSH 语法——22 端口写 `host SHA256:xxx`，非 22 写 `[host]:port SHA256:xxx`。
//! - **多密钥**：一个主机模式可对应多个指纹（换密钥类型 / 轮换），命中任一即通过；
//!   新指纹按「追加」而非「替换」处理（通过 `learn` 显式录入）。
//! - **撤销**：解析并遵守 OpenSSH `@revoked <host-pattern> <keytype> <base64>` /
//!   `@revoked <host-pattern> SHA256:...`；命中撤销指纹时一律拒绝（优先于信任匹配与 TOFU），
//!   重写文件时原样保留 `@revoked` 行。
//! - **安全**：已匹配的主机 presenting 未记录指纹 → 拒绝（疑似中间人），绝不静默放行；
//!   仅首次见到某主机时按 TOFU 记录并信任。
//! - **原子性**：临时文件 + fsync + rename；每次校验前在写锁内重读磁盘并合并，
//!   避免多实例互相覆盖已信任指纹（TOFU 降级）。
//!
//! 本 crate 未引入 russh / ssh-key / sha2 依赖（可改文件清单不含 Cargo.toml），
//! 因此 base64 / SHA-256 / HMAC-SHA1 以小型纯 Rust 实现内嵌于本模块，
//! 并通过 RFC 向量与 russh 真实主机密钥指纹交叉验证（见下方测试）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use jsh_core::{DomainError, HostKeyVerifier, Result};

/// 单条 `@revoked` 撤销记录：主机模式 + 被撤销指纹 + 原始行（重写时原样保留）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RevokedEntry {
    host: String,
    fingerprint: String,
    line: String,
}

/// 已知主机内存状态：信任表 + 撤销表。
#[derive(Debug, Clone, Default)]
struct KnownHostsState {
    known: HashMap<String, Vec<String>>,
    revoked: Vec<RevokedEntry>,
}

/// known_hosts 文件大小上限（防止超大文件耗尽内存）。
///
/// 与 `jsh-app-service` 的导入上限统一为 16 MiB，避免“导入成功写入 8–16 MiB
/// 文件后，后续校验/学习与下次启动都因超限失败”的不一致。
pub const MAX_KNOWN_HOSTS_BYTES: u64 = 16 * 1024 * 1024;

/// 基于文件的已知主机仓储（TOFU）。
/// 键为 OpenSSH 主机模式，值为该模式对应的指纹列表（多密钥）。
pub struct KnownHostsStore {
    path: PathBuf,
    state: RwLock<KnownHostsState>,
}

/// known_hosts 导入结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnownHostsImportReport {
    /// 新写入（或 `append_conflicts` 时追加）的条目数。
    pub imported: usize,
    /// 已存在完全相同的「主机 + 指纹」而跳过的条目数。
    pub skipped: usize,
    /// 同一主机模式已有不同指纹的条目数（默认不写入）。
    pub conflicts: usize,
    /// 无法解析的非空行数（坏行 / 不支持的 @ 标记）。
    pub invalid: usize,
    /// 识别到的 `@revoked` 撤销条目数（这些行会生效并写入撤销表）。
    pub revoked: usize,
    /// 冲突明细（最多保留前 50 条，供 UI 展示确认）。
    pub conflict_details: Vec<KnownHostsConflict>,
}

/// 一条主机密钥冲突：同一 host 模式已有其它指纹。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHostsConflict {
    /// 主机模式（可能是 `host`、`[host]:port` 或 `|1|salt|hash`）。
    pub host: String,
    /// 导入行声明的算法（仅当该行带 `<keytype>` 时可知）。
    pub algorithm: Option<String>,
    /// 本次要导入的指纹。
    pub incoming: String,
    /// 当前已信任的指纹列表。
    pub existing: Vec<String>,
}

/// 冲突明细最多保留条数：足够用户判断，又不会让 DTO 无限膨胀。
const IMPORT_CONFLICT_DETAIL_LIMIT: usize = 50;

impl KnownHostsStore {
    /// 从 OpenSSH known_hosts 文本导入并合并（去重、保留现有信任）。
    ///
    /// 冲突策略：同一 host 模式已有**不同**指纹时不静默覆盖，默认只报告；
    /// 调用方在用户确认后可传 `append_conflicts = true` 追加（多密钥语义）。
    /// 说明：本仓存储格式只保存指纹，无法区分算法，因此「同主机不同指纹」
    /// 一律按冲突处理，由用户确认。
    pub fn import_openssh(
        &self,
        text: &str,
        append_conflicts: bool,
    ) -> Result<KnownHostsImportReport> {
        if text.len() as u64 > MAX_KNOWN_HOSTS_BYTES {
            return Err(DomainError::storage(format!(
                "known_hosts 内容过大（{} 字节，上限 {MAX_KNOWN_HOSTS_BYTES} 字节）",
                text.len()
            )));
        }
        let mut report = KnownHostsImportReport::default();
        let mut parsed: Vec<(ParsedHostLine, String)> = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue; // 注释 / 空行不是坏行
            }
            match parse_line_detail(line) {
                Some(p) => parsed.push((p, trimmed.to_string())),
                None => report.invalid += 1,
            }
        }

        let mut state = self
            .state
            .write()
            .map_err(|_| DomainError::storage("已知主机锁被污染"))?;
        let mut candidate = self.merged_snapshot(&state)?;
        let mut changed = false;
        for (p, raw_line) in parsed {
            if p.revoked {
                // 撤销行生效：记录撤销条目并在持久化时原样保留原始行。
                // 合法 @revoked 行不是无效行，不得计入 invalid。
                report.revoked += 1;
                if !candidate
                    .revoked
                    .iter()
                    .any(|e| e.host == p.host && e.fingerprint == p.fingerprint)
                {
                    candidate.revoked.push(RevokedEntry {
                        host: p.host,
                        fingerprint: p.fingerprint,
                        line: raw_line,
                    });
                    changed = true;
                }
                continue;
            }
            match candidate.known.get_mut(&p.host) {
                None => {
                    candidate
                        .known
                        .insert(p.host.clone(), vec![p.fingerprint.clone()]);
                    report.imported += 1;
                    changed = true;
                }
                Some(fps) if fps.contains(&p.fingerprint) => report.skipped += 1,
                Some(fps) => {
                    report.conflicts += 1;
                    if report.conflict_details.len() < IMPORT_CONFLICT_DETAIL_LIMIT {
                        report.conflict_details.push(KnownHostsConflict {
                            host: p.host.clone(),
                            algorithm: p.algorithm.clone(),
                            incoming: p.fingerprint.clone(),
                            existing: fps.clone(),
                        });
                    }
                    if append_conflicts {
                        push_unique(fps, p.fingerprint.clone());
                        report.imported += 1;
                        changed = true;
                    }
                }
            }
        }
        if changed {
            // 持久化成功后才更新内存（与 learn 相同的失败语义）。
            self.persist_locked(&candidate)?;
        }
        *state = candidate;
        Ok(report)
    }

    /// 打开（或创建）持久化文件。若文件已存在则加载已有指纹。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let state = Self::read_from_disk(&path)?;
        Ok(Self {
            path,
            state: RwLock::new(state),
        })
    }

    /// 内存态仓储（测试用，不落盘）。
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            state: RwLock::new(KnownHostsState::default()),
        }
    }

    /// 把不可读/超大/损坏的 known_hosts 文件移走备份（而非删除），并记录告警。
    /// 保留原文件内容以便用户排查；返回备份路径（重命名失败时返回 None）。
    fn quarantine_file(path: &Path, reason: &str) -> Option<PathBuf> {
        let name = path.file_name()?.to_string_lossy().into_owned();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let backup = path.with_file_name(format!(
            "{name}.{reason}-{}-{nanos}.bak",
            std::process::id()
        ));
        match std::fs::rename(path, &backup) {
            Ok(()) => {
                eprintln!(
                    "[jsh-store] 已知主机文件不可用（{reason}），已备份到 {} 并重新开始",
                    backup.display()
                );
                Some(backup)
            }
            Err(e) => {
                // 备份失败也不能让启动/SSH 校验永久失败；跳过该文件并告警。
                eprintln!(
                    "[jsh-store] 已知主机文件不可用（{reason}），且备份到 {} 失败: {e}；本次忽略该文件",
                    backup.display()
                );
                None
            }
        }
    }

    /// 从磁盘读取指纹。文件不存在视为空；超大/非 UTF-8 损坏文件会被隔离备份
    /// 后按空表继续（不阻塞启动/SSH），其它 I/O 错误照常报错。
    fn read_from_disk(path: &Path) -> Result<KnownHostsState> {
        let mut state = KnownHostsState::default();
        if path.as_os_str().is_empty() || !path.exists() {
            return Ok(state);
        }
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(state),
            Err(e) => return Err(DomainError::storage(format!("读取已知主机文件失败: {e}"))),
        };
        if meta.len() > MAX_KNOWN_HOSTS_BYTES {
            let _ = Self::quarantine_file(path, "oversized");
            return Ok(state);
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(state),
            Err(e) => return Err(DomainError::storage(format!("读取已知主机文件失败: {e}"))),
        };
        if bytes.len() as u64 > MAX_KNOWN_HOSTS_BYTES {
            let _ = Self::quarantine_file(path, "oversized");
            return Ok(state);
        }
        let text = match String::from_utf8(bytes) {
            Ok(t) => t,
            Err(_) => {
                let _ = Self::quarantine_file(path, "corrupt");
                return Ok(state);
            }
        };
        for line in text.lines() {
            let Some(p) = parse_line_detail(line) else {
                continue;
            };
            if p.revoked {
                if !state
                    .revoked
                    .iter()
                    .any(|e| e.host == p.host && e.fingerprint == p.fingerprint)
                {
                    state.revoked.push(RevokedEntry {
                        host: p.host,
                        fingerprint: p.fingerprint,
                        line: line.trim().to_string(),
                    });
                }
            } else {
                push_unique(state.known.entry(p.host).or_default(), p.fingerprint);
            }
        }
        Ok(state)
    }

    /// 把当前信任表原子写回磁盘。调用方持有写锁。
    fn persist_locked(&self, state: &KnownHostsState) -> Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(()); // 内存模式
        }
        // 保留本模块不管理的内容：注释、`@cert-authority` 标记行与解析不了的扩展行。
        // `@revoked` 行由 state.revoked 原样写回（确保不丢失用户的撤销策略）。
        let mut preserved: Vec<String> = Vec::new();
        if let Ok(existing) = std::fs::read_to_string(&self.path) {
            for line in existing.lines() {
                let line = line.trim_end_matches(['\r', '\n']);
                if line.trim().is_empty() {
                    continue;
                }
                match parse_line_detail(line) {
                    None => preserved.push(line.to_string()),
                    Some(p) if p.revoked => {} // 由 state.revoked 统一输出
                    Some(_) => {}
                }
            }
        }
        let mut lines: Vec<String> = state
            .known
            .iter()
            .flat_map(|(host, fps)| fps.iter().map(move |fp| format!("{host} {fp}")))
            .collect();
        lines.extend(state.revoked.iter().map(|r| r.line.clone()));
        lines.sort();
        lines.dedup();
        preserved.extend(lines);
        let mut text = preserved.join("\n");
        text.push('\n');
        if text.len() as u64 > MAX_KNOWN_HOSTS_BYTES {
            return Err(DomainError::storage(format!(
                "已知主机数据过大（{} 字节，上限 {MAX_KNOWN_HOSTS_BYTES} 字节），拒绝写入",
                text.len()
            )));
        }

        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let name = self
            .path
            .file_name()
            .ok_or_else(|| DomainError::storage("已知主机文件路径无效"))?;
        // 唯一临时文件名：避免并发实例互相踩踏。
        let tmp = parent.join(format!(
            ".{}.tmp-{}-{}",
            name.to_string_lossy(),
            std::process::id(),
            rand::random::<u64>()
        ));

        let result = (|| -> Result<()> {
            use std::io::Write;

            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp)
                .map_err(|e| DomainError::storage(format!("创建已知主机临时文件失败: {e}")))?;
            file.write_all(text.as_bytes())
                .map_err(|e| DomainError::storage(format!("写入已知主机临时文件失败: {e}")))?;
            file.sync_all()
                .map_err(|e| DomainError::storage(format!("同步已知主机临时文件失败: {e}")))?;
            drop(file);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| DomainError::storage(format!("收紧已知主机文件权限失败: {e}")))?;
            }
            std::fs::rename(&tmp, &self.path)
                .map_err(|e| DomainError::storage(format!("替换已知主机文件失败: {e}")))?;
            // 尽力把目录项刷盘，避免崩溃后 rename 丢失。
            #[cfg(unix)]
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// 在写锁内构造「内存 + 磁盘」合并快照。
    /// 每个实例看到的都是最新全量信任表，不会用旧快照覆盖他人记录。
    fn merged_snapshot(&self, state: &KnownHostsState) -> Result<KnownHostsState> {
        if self.path.as_os_str().is_empty() {
            return Ok(state.clone());
        }
        let mut candidate = state.clone();
        let disk = Self::read_from_disk(&self.path)?;
        for (host, fps) in disk.known {
            let entry = candidate.known.entry(host).or_default();
            for fp in fps {
                push_unique(entry, fp);
            }
        }
        for rev in disk.revoked {
            if !candidate
                .revoked
                .iter()
                .any(|e| e.host == rev.host && e.fingerprint == rev.fingerprint)
            {
                candidate.revoked.push(rev);
            }
        }
        Ok(candidate)
    }

    /// 显式登记一个指纹（多密钥录入）。已存在则追加，不替换。
    /// 用于「服务器新增密钥类型 / 密钥轮换」的知情录入；verify 自身不会
    /// 对未知指纹调用本方法，从而保留中间人检测能力。
    pub fn learn(&self, host: &str, port: u16, fingerprint: &str) -> Result<()> {
        let fp = normalize_fingerprint(fingerprint);
        let mut state = self
            .state
            .write()
            .map_err(|_| DomainError::storage("已知主机锁被污染"))?;
        let mut candidate = self.merged_snapshot(&state)?;
        push_unique(
            candidate.known.entry(canonical_host(host, port)).or_default(),
            fp,
        );
        // 只有持久化成功后才更新内存：失败时进程内也不授予信任，
        // 避免出现"本次已信任、重启后失忆"的 TOFU 降级。
        self.persist_locked(&candidate)?;
        *state = candidate;
        Ok(())
    }

    /// 查询某主机当前记录的指纹（供 UI/测试展示）。
    pub fn fingerprint(&self, host: &str, port: u16) -> Option<String> {
        let state = self.state.read().ok()?;
        let candidates = host_candidates(host, port);
        if let Some(fps) = state.known.get(&canonical_host(host, port)) {
            if let Some(fp) = fps.first() {
                return Some(fp.clone());
            }
        }
        for (pattern, fps) in state.known.iter() {
            if entry_matches(pattern, &candidates) {
                if let Some(fp) = fps.first() {
                    return Some(fp.clone());
                }
            }
        }
        None
    }

    /// 查询某主机当前记录的全部指纹（多密钥展示）。
    pub fn fingerprints(&self, host: &str, port: u16) -> Vec<String> {
        let Ok(state) = self.state.read() else {
            return Vec::new();
        };
        let candidates = host_candidates(host, port);
        let mut out = Vec::new();
        for (pattern, fps) in state.known.iter() {
            if entry_matches(pattern, &candidates) {
                for fp in fps {
                    push_unique(&mut out, fp.clone());
                }
            }
        }
        out
    }
}

impl HostKeyVerifier for KnownHostsStore {
    fn verify(&self, host: &str, port: u16, fingerprint: &str) -> Result<bool> {
        let fp = normalize_fingerprint(fingerprint);
        let candidates = host_candidates(host, port);

        let mut state = self
            .state
            .write()
            .map_err(|_| DomainError::storage("已知主机锁被污染"))?;
        let candidate = self.merged_snapshot(&state)?;

        // 撤销优先：匹配任何 @revoked 约束（支持通配符 / `*`）即拒绝，
        // 即使同一指纹同时存在于信任表也绝不放行，更不能落入 TOFU 自动信任。
        if candidate
            .revoked
            .iter()
            .any(|r| entry_matches(&r.host, &candidates) && r.fingerprint == fp)
        {
            *state = candidate;
            return Ok(false);
        }

        let matched: Vec<&String> = candidate
            .known
            .keys()
            .filter(|pattern| entry_matches(pattern, &candidates))
            .collect();

        if matched
            .iter()
            .any(|key| candidate.known.get(*key).is_some_and(|fps| fps.contains(&fp)))
        {
            // 命中任一已记录指纹：通过。同步合并结果但不触发写入。
            *state = candidate;
            return Ok(true);
        }

        if !matched.is_empty() {
            // 主机已知但指纹未记录：疑似中间人 / 未登记的新密钥，明确拒绝，不写入。
            *state = candidate;
            return Ok(false);
        }

        // 首次见该主机：TOFU 记录并信任。
        let mut next = candidate;
        push_unique(
            next.known.entry(canonical_host(host, port)).or_default(),
            fp,
        );
        self.persist_locked(&next)?;
        *state = next;
        Ok(true)
    }
}

// ─── OpenSSH known_hosts 解析与匹配 ──────────────────────────────────────

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// 写入时使用的 OpenSSH 主机模式：22 端口省略端口，非 22 用 `[host]:port`。
fn canonical_host(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

/// 校验时可能被 OpenSSH 记录采用的主机名形态。
///
/// OpenSSH 语义：裸主机名只代表 22 端口；非 22 端口必须带 `[host]:port`。
/// 不能把裸 `host` 放进非 22 端口候选，否则 22 端口的信任记录会误命中
/// 同主机的其它端口并触发“主机密钥变更”拒绝。
fn host_candidates(host: &str, port: u16) -> Vec<String> {
    if port == 22 {
        vec![
            host.to_string(),
            format!("[{host}]:22"),
            // 旧版自造格式的残留（若外部手工写入了未迁移的 `host:port` 行）。
            format!("{host}:22"),
        ]
    } else {
        vec![
            format!("[{host}]:{port}"),
            // 仅为兼容旧版自造格式的 `host:port` 行；绝不能混入裸 host。
            format!("{host}:{port}"),
        ]
    }
}

/// 把旧版 `host:port` 键迁移为 OpenSSH 主机模式。
fn normalize_legacy_key(key: &str) -> String {
    if let Some((host, port)) = key.rsplit_once(':') {
        if !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            if port == "22" {
                return host.to_string();
            }
            return format!("[{host}]:{port}");
        }
    }
    key.to_string()
}

/// 规范化指纹：`sha256=`/大小写前缀统一为 `SHA256:`，并去掉可能存在的 `=` 填充
/// （russh 的 `Fingerprint::to_string()` 产出无填充的标准 base64）。
fn normalize_fingerprint(fp: &str) -> String {
    let fp = fp.trim();
    if let Some((alg, payload)) = fp.split_once(':') {
        if alg.eq_ignore_ascii_case("sha256") || alg.eq_ignore_ascii_case("sha512") {
            return format!(
                "{}:{}",
                alg.to_ascii_uppercase(),
                payload.trim_end_matches('=')
            );
        }
    }
    fp.to_string()
}

/// 一行 known_hosts 的解析结果（导入时还需要算法信息判定冲突）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHostLine {
    host: String,
    fingerprint: String,
    /// 公钥算法（来自 `<keytype>` 字段）；只有指纹的行无法判断，为 None。
    algorithm: Option<String>,
    /// 是否来自 `@revoked` 撤销行。
    revoked: bool,
}

/// 解析一行 known_hosts，返回 (主机模式, 指纹)。无法识别 / 注释 / 空行 / 撤销行返回 None。
#[cfg(test)]
fn parse_line(line: &str) -> Option<(String, String)> {
    let p = parse_line_detail(line)?;
    if p.revoked {
        return None;
    }
    Some((p.host, p.fingerprint))
}

/// 解析一行 known_hosts 的完整信息（主机模式 / 指纹 / 算法 / 是否 revoked）。
fn parse_line_detail(line: &str) -> Option<ParsedHostLine> {
    let line = line.trim_end_matches(['\r', '\n']).trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    // 旧版自造格式：`host:port<TAB>SHA256:xxx`（迁移）。
    // OpenSSH 允许字段间用任意空白，`host<TAB>ssh-ed25519<TAB>AAAA...` 是标准行：
    // 只有制表符后的内容整体像指纹（无空白）时才按旧格式处理。
    if let Some((key, fp)) = line.split_once('\t') {
        let (key, fp) = (key.trim(), fp.trim());
        if !key.is_empty() && !fp.is_empty() && !fp.chars().any(char::is_whitespace) {
            return Some(ParsedHostLine {
                host: normalize_legacy_key(key),
                fingerprint: normalize_fingerprint(fp),
                algorithm: None,
                revoked: false,
            });
        }
    }

    // OpenSSH 行允许行尾注释；`#` 不会出现在 base64 / 主机模式中。
    let content = line.split_once('#').map_or(line, |(l, _)| l).trim_end();
    if content.is_empty() {
        return None;
    }
    let mut fields = content.split_whitespace();
    let first = fields.next()?;
    let (revoked, hosts) = if first.eq_ignore_ascii_case("@revoked") {
        // `@revoked <host-pattern> <keytype> <base64>` 或 `@revoked <host-pattern> SHA256:...`
        (true, fields.next()?)
    } else if first.starts_with('@') {
        // @cert-authority 等其它标记不支持，保持原样忽略（但重写时保留原文）。
        return None;
    } else {
        (false, first)
    };
    let rest: Vec<&str> = fields.collect();
    if rest.is_empty() {
        return None;
    }

    // 关键是区分 `SHA256:xxx`（直接比对）与 `<keytype> <base64公钥>`（需算指纹）。
    let mut algorithm = None;
    let fingerprint = rest.iter().enumerate().find_map(|(i, field)| {
        if field.starts_with("SHA256:") || field.starts_with("SHA512:") {
            return Some(normalize_fingerprint(field));
        }
        if is_key_type(field) {
            if let Some(blob) = rest.get(i + 1).and_then(|s| b64_decode(s)) {
                if !blob.is_empty() {
                    // OpenSSH 存的 base64 就是 SSH wire-format 公钥 blob，
                    // 其 SHA256（无填充 base64）即 russh 计算出的指纹。
                    algorithm = Some(field.to_string());
                    return Some(format!("SHA256:{}", b64_encode(&sha256(&blob))));
                }
            }
        }
        None
    })?;

    Some(ParsedHostLine {
        host: hosts.to_string(),
        fingerprint,
        algorithm,
        revoked,
    })
}

fn is_key_type(s: &str) -> bool {
    s.starts_with("ssh-")
        || s.starts_with("ecdsa-")
        || s.starts_with("sk-")
        || s.starts_with("rsa-")
        || s.starts_with("dsa-")
}

/// 一个主机模式字段（可能含逗号分隔、`!` 否定、通配符或哈希主机）是否匹配当前主机。
fn entry_matches(pattern_field: &str, candidates: &[String]) -> bool {
    let mut positive = false;
    for raw in pattern_field.split(',') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let (negated, pattern) = match raw.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, raw),
        };
        let matched = pattern_matches_one(pattern, candidates);
        if negated {
            // 任一否定模式命中即整条记录不适用（与 OpenSSH 语义一致）。
            if matched {
                return false;
            }
        } else if matched {
            positive = true;
        }
    }
    positive
}

fn pattern_matches_one(pattern: &str, candidates: &[String]) -> bool {
    if let Some(hashed) = pattern.strip_prefix("|1|") {
        let mut parts = hashed.split('|');
        let (Some(salt), Some(hash)) = (parts.next(), parts.next()) else {
            return false;
        };
        let (Some(salt), Some(hash)) = (b64_decode(salt), b64_decode(hash)) else {
            return false;
        };
        // 哈希化主机是 HMAC-SHA1(salt, host_port)；22 端口为 host，其它为 [host]:port。
        // 逐个候选尝试即可同时覆盖两种形态。
        return candidates
            .iter()
            .any(|c| hmac_sha1(&salt, c.as_bytes())[..] == hash[..]);
    }
    candidates.iter().any(|c| glob_match(pattern, c))
}

/// 支持 `*` / `?` 的 glob 匹配（ASCII 大小写不敏感，贴近 OpenSSH 的主机名匹配）。
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let text: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut retry = 0usize;

    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            pi += 1;
            retry = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            retry += 1;
            ti = retry;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

// ─── 内嵌的最小加密原语（base64 / SHA-256 / SHA-1 / HMAC-SHA1） ──────────

fn b64_decode(input: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    if input.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &c in input.as_bytes() {
        if c == b'=' || c == b'\r' || c == b'\n' {
            break;
        }
        acc = (acc << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1u32 << bits) - 1;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn b64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut chunks = data.chunks_exact(3);
    for c in &mut chunks {
        let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | c[2] as u32;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
    }
    let tail = chunks.remainder();
    if tail.len() == 1 {
        let n = (tail[0] as u32) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
    } else if tail.len() == 2 {
        let n = ((tail[0] as u32) << 16) | ((tail[1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
    }
    out
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h = [
        0x6a09e667u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, bytes) in block.chunks_exact(4).take(16).enumerate() {
            w[i] = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d) = (h[0], h[1], h[2], h[3]);
        let (mut e, mut f, mut g, mut hh) = (h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (word, dst) in h.iter().zip(out.chunks_exact_mut(4)) {
        dst.copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, bytes) in block.chunks_exact(4).take(16).enumerate() {
            w[i] = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (word, dst) in h.iter().zip(out.chunks_exact_mut(4)) {
        dst.copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut padded = [0u8; BLOCK];
    if key.len() > BLOCK {
        padded[..20].copy_from_slice(&sha1(key));
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(BLOCK + data.len());
    inner.extend(padded.iter().map(|&b| b ^ 0x36));
    inner.extend_from_slice(data);
    let inner_hash = sha1(&inner);
    let mut outer = Vec::with_capacity(BLOCK + 20);
    outer.extend(padded.iter().map(|&b| b ^ 0x5c));
    outer.extend_from_slice(&inner_hash);
    sha1(&outer)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── 加密原语：RFC / 已知向量 ───

    #[test]
    fn sha256_matches_rfc_vectors() {
        let hex =
            |data: &[u8]| -> String { sha256(data).iter().map(|b| format!("{b:02x}")).collect() };
        assert_eq!(
            hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha1_and_hmac_match_rfc_vectors() {
        let hex =
            |data: &[u8]| -> String { sha1(data).iter().map(|b| format!("{b:02x}")).collect() };
        assert_eq!(hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        // RFC 2202 HMAC-SHA1 test case 1: key=0x0b*20, data="Hi There"
        let key = [0x0bu8; 20];
        let mac = hmac_sha1(&key, b"Hi There");
        let got: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, "b617318655057264e28bc0b6fb378c8ef146be00");
    }

    #[test]
    fn base64_roundtrip_and_fingerprint_of_real_host_key() {
        let key = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
        let blob = b64_decode(key).unwrap();
        assert_eq!(b64_encode(&blob), key);
        assert_eq!(
            format!("SHA256:{}", b64_encode(&sha256(&blob))),
            "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE"
        );
    }

    // ─── 解析器 ───

    #[test]
    fn parses_openssh_fingerprint_line() {
        let (host, fp) = parse_line("example.com SHA256:abc123").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(fp, "SHA256:abc123");
    }

    #[test]
    fn parses_openssh_base64_public_key_line() {
        let (host, fp) = parse_line(
            "example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ comment",
        )
        .unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(fp, "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE");
    }

    #[test]
    fn parses_nonstandard_port_and_legacy_lines() {
        let (host, fp) = parse_line("[example.com]:2222 SHA256:portkey").unwrap();
        assert_eq!(host, "[example.com]:2222");
        assert_eq!(fp, "SHA256:portkey");

        // 旧格式迁移：22 端口去掉 :22，非 22 变成 [host]:port。
        assert_eq!(
            parse_line("old.example:22\tSHA256:legacy").unwrap(),
            ("old.example".to_string(), "SHA256:legacy".to_string())
        );
        assert_eq!(
            parse_line("old.example:2222\tSHA256:legacy").unwrap(),
            (
                "[old.example]:2222".to_string(),
                "SHA256:legacy".to_string()
            )
        );
    }

    #[test]
    fn tab_separated_openssh_line_is_not_misread_as_legacy() {
        // 标准行可以全用制表符分隔：不能把 keytype 当成旧格式的指纹。
        let (host, fp) = parse_line(
            "example.com\tssh-ed25519\tAAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ",
        )
        .unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(fp, "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE");
        // 真正的旧格式仍走迁移分支。
        assert_eq!(
            parse_line("old.example:2222\tSHA256:legacy").unwrap(),
            (
                "[old.example]:2222".to_string(),
                "SHA256:legacy".to_string()
            )
        );
    }

    #[test]
    fn ignores_comments_markers_and_blank_lines() {
        assert!(parse_line("# comment").is_none());
        assert!(parse_line("   ").is_none());
        assert!(parse_line("@revoked example.com ssh-ed25519 AAAA").is_none());
        assert!(parse_line("").is_none());
    }

    // ─── 模式匹配 ───

    #[test]
    fn glob_wildcards_and_negation() {
        let candidates = host_candidates("db1.internal", 22);
        assert!(entry_matches("*.internal", &candidates));
        assert!(entry_matches("db?.internal", &candidates));
        assert!(!entry_matches("*.external", &candidates));
        // 否定命中 → 整条不适用
        assert!(!entry_matches("*.internal,!db1.internal", &candidates));
        assert!(entry_matches("*.internal,!db2.internal", &candidates));
    }

    #[test]
    fn hashed_hostname_matches_via_hmac_sha1() {
        // 来自 russh 自带 known_hosts 测试的真实向量：该 |1| 记录的是 example.com。
        let candidates = host_candidates("example.com", 22);
        assert!(entry_matches(
            "|1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak=",
            &candidates
        ));
        assert!(!entry_matches(
            "|1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak=",
            &host_candidates("not-example.com", 22)
        ));
    }

    // ─── known_hosts 导入 ───

    #[test]
    fn port22_trust_does_not_match_other_ports() {
        let store = KnownHostsStore::in_memory();
        assert!(store.verify("example.com", 22, "SHA256:key22").unwrap());
        // 同一主机的 2222 端口是独立信任条目：应 TOFU 自己的密钥而不是误报变更。
        assert!(store.verify("example.com", 2222, "SHA256:key2222").unwrap());
        assert_eq!(
            store.fingerprint("example.com", 2222).as_deref(),
            Some("SHA256:key2222")
        );
        // 2222 端口再次用不同指纹连接必须拒绝。
        assert!(!store
            .verify("example.com", 2222, "SHA256:other2222")
            .unwrap());
        // 22 端口原记录不受影响。
        assert!(store.verify("example.com", 22, "SHA256:key22").unwrap());
    }

    #[test]
    fn import_parses_standard_hashed_port_and_counts_bad_lines() {
        let store = KnownHostsStore::in_memory();
        let text = concat!(
            "# 注释行不是坏行\n",
            "\n",
            "example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ user@host\n",
            "[example.com]:2222 SHA256:portkey\n",
            "|1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak= SHA256:hashedkey\n",
            "this-is-not-a-host-line\n",
            "@revoked example.com ssh-ed25519 AAAA\n",
            "host-without-key\n",
        );
        let report = store.import_openssh(text, false).unwrap();
        assert_eq!(report.imported, 3);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.conflicts, 0);
        assert_eq!(report.invalid, 2, "只有真正无法解析的坏行计入 invalid");
        assert_eq!(report.revoked, 1, "@revoked 合法行单独计入 revoked");
        assert_eq!(
            store.fingerprint("example.com", 22).as_deref(),
            Some("SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE")
        );
        assert_eq!(
            store.fingerprint("example.com", 2222).as_deref(),
            Some("SHA256:portkey")
        );
        // hashed 主机保留原模式，匹配时经 HMAC-SHA1 命中：与标准行合并到同一主机。
        let fps = store.fingerprints("example.com", 22);
        assert!(fps.contains(&"SHA256:hashedkey".to_string()), "{fps:?}");
        assert!(
            fps.contains(&"SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE".to_string()),
            "{fps:?}"
        );
    }

    #[test]
    fn import_dedups_and_keeps_existing_trust() {
        let store = KnownHostsStore::in_memory();
        assert!(store.verify("h", 22, "SHA256:one").unwrap());
        let report = store
            .import_openssh("h SHA256:one\nh SHA256:one\n", false)
            .unwrap();
        assert_eq!(report.imported, 0);
        assert_eq!(report.skipped, 2, "完全相同的条目必须去重");
        assert_eq!(store.fingerprints("h", 22), vec!["SHA256:one".to_string()]);
    }

    #[test]
    fn import_conflict_is_reported_not_overwritten_until_confirmed() {
        let store = KnownHostsStore::in_memory();
        assert!(store.verify("h", 22, "SHA256:one").unwrap());

        // 默认：只报告冲突，不覆盖现有信任。
        let report = store
            .import_openssh("h ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ\n", false)
            .unwrap();
        assert_eq!(report.conflicts, 1);
        assert_eq!(report.imported, 0);
        assert_eq!(report.conflict_details.len(), 1);
        assert_eq!(report.conflict_details[0].host, "h");
        assert_eq!(
            report.conflict_details[0].algorithm.as_deref(),
            Some("ssh-ed25519")
        );
        assert_eq!(store.fingerprints("h", 22), vec!["SHA256:one".to_string()]);

        // 用户确认后：追加（多密钥），而不是替换。
        let report = store.import_openssh("h SHA256:two\n", true).unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(
            store.fingerprints("h", 22),
            vec!["SHA256:one".to_string(), "SHA256:two".to_string()]
        );
    }

    #[test]
    fn import_persists_to_file_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        {
            let store = KnownHostsStore::open(&path).unwrap();
            let report = store
                .import_openssh("[srv]:2222 SHA256:imported\n", false)
                .unwrap();
            assert_eq!(report.imported, 1);
        }
        let reopened = KnownHostsStore::open(&path).unwrap();
        assert_eq!(
            reopened.fingerprint("srv", 2222).as_deref(),
            Some("SHA256:imported")
        );
    }

    #[test]
    fn import_empty_text_is_noop() {
        let store = KnownHostsStore::in_memory();
        let report = store.import_openssh("", false).unwrap();
        assert_eq!(report, KnownHostsImportReport::default());
    }

    // ─── @revoked 撤销语义 ───

    #[test]
    fn revoked_key_rejected_even_without_normal_entry() {
        let store = KnownHostsStore::in_memory();
        let report = store
            .import_openssh(
                "@revoked example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ\n",
                false,
            )
            .unwrap();
        assert_eq!(report.revoked, 1);
        let fp = "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE";
        // 撤销优先于 TOFU：即使没有任何信任记录也必须拒绝，且不得写入信任表。
        assert!(!store.verify("example.com", 22, fp).unwrap());
        assert!(
            store.fingerprint("example.com", 22).is_none(),
            "@revoked 指纹不得被 TOFU 记为受信任"
        );
        // 其它主机不受该模式影响。
        assert!(store.verify("other.example", 22, fp).unwrap());
    }

    #[test]
    fn revoked_wildcard_and_fingerprint_entries_work_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        std::fs::write(
            &path,
            concat!(
                "@revoked *.internal SHA256:revoked-fp\n",
                "@revoked * SHA256:global-revoked\n",
                "trusted.example SHA256:trusted-fp\n",
            ),
        )
        .unwrap();
        let store = KnownHostsStore::open(&path).unwrap();
        assert!(!store.verify("db.internal", 22, "SHA256:revoked-fp").unwrap());
        assert!(!store.verify("anything.example", 2222, "SHA256:global-revoked").unwrap());
        // 被撤销的指纹即使同主机已有其它信任指纹也不能放行。
        std::fs::write(
            &path,
            format!(
                "trusted.example SHA256:trusted-fp\n@revoked trusted.example SHA256:trusted-fp\n"
            ),
        )
        .unwrap();
        let store = KnownHostsStore::open(&path).unwrap();
        assert!(!store.verify("trusted.example", 22, "SHA256:trusted-fp").unwrap());
    }

    #[test]
    fn revoked_line_preserved_on_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let revoked = "@revoked example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
        std::fs::write(&path, format!("{revoked}\n")).unwrap();
        let store = KnownHostsStore::open(&path).unwrap();
        // 触发整文件重写。
        assert!(store.verify("fresh.example", 22, "SHA256:fresh").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(revoked),
            "@revoked 原始行必须保留: {text}"
        );
        // 重新打开后撤销仍然生效。
        let reopened = KnownHostsStore::open(&path).unwrap();
        assert!(!reopened
            .verify(
                "example.com",
                22,
                "SHA256:T7SvZ2cslqpPj6nKzitCBHHlpVF3r3MvLwmFL0fk0IE"
            )
            .unwrap());
    }

    #[test]
    fn oversized_known_hosts_file_is_quarantined_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_KNOWN_HOSTS_BYTES + 1).unwrap();
        drop(f);
        // 超大文件不得阻塞启动/SSH：移走备份后按空表打开，后续读写恢复可用。
        let store = KnownHostsStore::open(&path).expect("超大文件应可恢复打开");
        assert!(!path.exists(), "原超大文件应已隔离");
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".oversized-") && n.ends_with(".bak"))
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        // 后续校验/学习/导入都不再报“过大”。
        assert!(store.verify("example.com", 22, "SHA256:ok").unwrap());
        assert!(path.exists());
        assert_eq!(
            KnownHostsStore::open(&path)
                .unwrap()
                .fingerprint("example.com", 22)
                .as_deref(),
            Some("SHA256:ok")
        );
    }

    #[test]
    fn corrupt_utf8_known_hosts_file_is_quarantined_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        std::fs::write(&path, [0xff, 0xfe, 0x00, 0x80]).unwrap();
        let store = KnownHostsStore::open(&path).expect("损坏文件应可恢复打开");
        assert!(!path.exists());
        assert_eq!(store.fingerprint("h", 22), None);
        assert!(store.verify("h", 22, "SHA256:x").unwrap());
        assert!(path.exists());
    }

    #[test]
    fn import_accepts_files_in_unified_9mib_to_16mib_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let mut text = String::with_capacity(9 * 1024 * 1024);
        while text.len() < 8 * 1024 * 1024 + 1024 {
            text.push_str("# padding comment line for size test\n");
        }
        text.push_str("big.example SHA256:bigkey\n");
        // 9 MiB 文件应能打开、校验（旧 8 MiB 上限会在此永久失败）。
        std::fs::write(&path, &text).unwrap();
        let reopened = KnownHostsStore::open(&path).expect("9 MiB known_hosts 应可打开");
        assert_eq!(
            reopened.fingerprint("big.example", 22).as_deref(),
            Some("SHA256:bigkey")
        );
        assert!(reopened.verify("big.example", 22, "SHA256:bigkey").unwrap());
        // 导入 9 MiB 内容同样成功；超过 16 MiB 被明确拒绝。
        let store = KnownHostsStore::in_memory();
        let report = store.import_openssh(&text, false).unwrap();
        assert_eq!(report.imported, 1);
        let too_big = "x".repeat((MAX_KNOWN_HOSTS_BYTES as usize) + 1);
        assert!(store.import_openssh(&too_big, false).is_err());
    }

    // ─── 原有 TOFU 语义（保留） ───

    #[test]
    fn tofu_accepts_change_rejects() {
        let store = KnownHostsStore::in_memory();
        assert!(store.verify("10.0.0.1", 22, "SHA256:aaa").unwrap());
        assert!(store.verify("10.0.0.1", 22, "SHA256:aaa").unwrap());
        assert!(!store.verify("10.0.0.1", 22, "SHA256:evil").unwrap());
        assert_eq!(
            store.fingerprint("10.0.0.1", 22).as_deref(),
            Some("SHA256:aaa")
        );
    }

    #[test]
    fn persists_across_reopen_and_detects_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        {
            let store = KnownHostsStore::open(&path).unwrap();
            assert!(store.verify("srv", 22, "SHA256:one").unwrap());
        }
        {
            let store = KnownHostsStore::open(&path).unwrap();
            assert!(store.verify("srv", 22, "SHA256:one").unwrap());
            assert!(!store.verify("srv", 22, "SHA256:two").unwrap());
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("srv SHA256:one"),
            "写入必须是 OpenSSH 格式: {text}"
        );
    }

    #[test]
    fn multiple_instances_do_not_clobber_trust() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let a = KnownHostsStore::open(&path).unwrap();
        let b = KnownHostsStore::open(&path).unwrap();

        assert!(a.verify("h1", 22, "SHA256:one").unwrap());
        assert!(b.verify("h2", 22, "SHA256:two").unwrap());

        let c = KnownHostsStore::open(&path).unwrap();
        assert_eq!(c.fingerprint("h1", 22).as_deref(), Some("SHA256:one"));
        assert_eq!(c.fingerprint("h2", 22).as_deref(), Some("SHA256:two"));
        assert!(!b.verify("h1", 22, "SHA256:evil").unwrap());
        assert!(!c.verify("h1", 22, "SHA256:evil").unwrap());
        assert!(c.verify("h1", 22, "SHA256:one").unwrap());
    }

    #[test]
    fn rewrite_preserves_markers_and_comments() {
        // 回归：整文件重写曾把 @revoked / @cert-authority / 注释行全部丢掉，
        // 被撤销的密钥会在下次读取时重新生效。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let marker = "@revoked example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIG";
        let ca = "@cert-authority *.corp ssh-rsa AAAAB3NzaC1yc2E";
        std::fs::write(
            &path,
            format!("# 用户注释\n{marker}\n{ca}\nexisting.example SHA256:keep\n"),
        )
        .unwrap();

        let store = KnownHostsStore::open(&path).unwrap();
        assert!(store.verify("new.example", 22, "SHA256:new").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(marker), "@revoked 行必须保留: {text}");
        assert!(text.contains(ca), "@cert-authority 行必须保留: {text}");
        assert!(text.contains("# 用户注释"), "注释行必须保留: {text}");
        assert!(text.contains("existing.example SHA256:keep"));
        assert!(text.contains("new.example SHA256:new"));
    }

    #[test]
    fn persist_failure_does_not_grant_in_memory_trust() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join("known_hosts");
        let store = KnownHostsStore::open(&path).unwrap();
        assert!(store.verify("h", 22, "SHA256:x").is_err());
        assert!(store.fingerprint("h", 22).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn atomic_write_leaves_no_temp_files_and_keeps_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let store = KnownHostsStore::open(&path).unwrap();
        assert!(store.verify("h", 22, "SHA256:x").unwrap());

        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".tmp-"), "残留临时文件: {name}");
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
