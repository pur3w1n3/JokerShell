//! 传输队列：全局并发限制、取消令牌、断点续作、冲突策略、进度事件。

use std::collections::HashMap;
use std::sync::Arc;

use jsh_core::{
    ConflictPolicy, DomainError, FileSystem, Result, TransferDirection, TransferEvent, TransferId,
    TransferTask,
};
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::info;

/// 传输进度事件（UI 订阅）。
#[derive(Debug, Clone)]
pub enum TransferProgress {
    Started {
        id: TransferId,
    },
    Progress {
        id: TransferId,
        done: u64,
        total: u64,
    },
    Finished {
        id: TransferId,
    },
    Failed {
        id: TransferId,
        reason: String,
    },
    Cancelled {
        id: TransferId,
    },
}

/// 传输完成/失败回调出口。
pub type ProgressSink = mpsc::Sender<TransferProgress>;

/// 传输队列：持有文件系统端口，调度上传/下载任务。
pub struct TransferQueue {
    fs: Arc<dyn FileSystem>,
    semaphore: Arc<Semaphore>,
    cancel_tokens: HashMap<TransferId, CancellationToken>,
    sink: ProgressSink,
}

impl TransferQueue {
    pub fn new(fs: Arc<dyn FileSystem>, max_concurrent: usize, sink: ProgressSink) -> Self {
        Self {
            fs,
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
            cancel_tokens: HashMap::new(),
            sink,
        }
    }

    /// 提交一个传输任务，返回其 ID。任务在后台执行。
    pub fn submit(&mut self, task: TransferTask) -> TransferId {
        let id = task.id;
        let token = CancellationToken::new();
        self.cancel_tokens.insert(id, token.clone());

        let fs = self.fs.clone();
        let sem = self.semaphore.clone();
        let sink = self.sink.clone();

        tokio::spawn(async move {
            let _permit = match sem.acquire().await {
                Ok(p) => p,
                Err(_) => return,
            };
            // 排队期间已被暂停/取消：不再打开文件（避免创建 0 字节半成品），
            // 直接发取消终态，由上层传输中心按意图落成 paused / cancelled。
            if token.is_cancelled() {
                let _ = sink.send(TransferProgress::Cancelled { id }).await;
                return;
            }
            let result = run_transfer(fs.as_ref(), task, token, sink.clone()).await;
            // 终态事件只在此处发一次：取消是正常终态，不能再额外发 Failed，
            // 否则 UI 状态机会收到两个互斥终态（Cancelled + Failed）。
            match result {
                Ok(()) => {}
                Err(DomainError::Cancelled) => {
                    let _ = sink.send(TransferProgress::Cancelled { id }).await;
                }
                Err(e) => {
                    let _ = sink
                        .send(TransferProgress::Failed {
                            id,
                            reason: e.to_string(),
                        })
                        .await;
                }
            }
        });

        id
    }

    pub fn cancel(&self, id: TransferId) -> bool {
        if let Some(token) = self.cancel_tokens.get(&id) {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// 会话关闭时取消全部在途任务；丢弃 sink 也会让进度转发任务退出。
    pub fn cancel_all(&self) {
        for token in self.cancel_tokens.values() {
            token.cancel();
        }
    }

    pub fn is_cancelled(&self, id: TransferId) -> bool {
        self.cancel_tokens
            .get(&id)
            .map(|t| t.is_cancelled())
            .unwrap_or(false)
    }

    pub fn cleanup(&mut self, id: TransferId) {
        self.cancel_tokens.remove(&id);
    }
}

/// 执行单个传输任务。
/// 分块读写，每块上报进度；取消令牌触发时记录 bytes_done（供 Retry 从 offset 续作）。
async fn run_transfer(
    fs: &dyn FileSystem,
    mut task: TransferTask,
    cancel: CancellationToken,
    sink: ProgressSink,
) -> Result<()> {
    let _ = sink.send(TransferProgress::Started { id: task.id }).await;
    task.state = task.state.transition(TransferEvent::Start)?;

    const CHUNK: usize = 256 * 1024;
    let mut offset = task.bytes_done;

    // 大文件关键：本地文件句柄只打开一次，按 offset 分块读；
    // 旧实现每个分块都 tokio::fs::read() 整个文件（O(n²) I/O，大文件卡死/OOM）。
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
    let mut local_file = if task.direction == TransferDirection::Upload {
        let mut file = tokio::fs::File::open(&task.local_path)
            .await
            .map_err(|e| DomainError::storage(format!("打开本地文件失败: {e}")))?;
        // 断点续作前提：本地文件必须至少覆盖 offset，否则 seek 后读到 EOF
        // 会提前 break 并把不完整传输误报为 Finished。
        let local_len = file
            .metadata()
            .await
            .map_err(|e| DomainError::storage(format!("读取本地文件失败: {e}")))?
            .len();
        if offset > 0 && offset > local_len {
            info!("上传续作偏移 {offset} 超过本地文件长度 {local_len}，改为从头重传");
            offset = 0;
            task.bytes_done = 0;
        }
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| DomainError::storage(format!("定位本地文件失败: {e}")))?;
        file
    } else {
        // 下载：以可写方式打开（不存在则创建），断点续作从 offset 继续。
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(offset == 0)
            .write(true)
            .open(&task.local_path)
            .await
            .map_err(|e| DomainError::storage(format!("打开本地文件失败: {e}")))?;
        // 长度与已传字节不一致时不能直接 seek：短文件会形成稀疏空洞，
        // 长文件则追加到旧尾部，两者都会产出损坏文件却报 Finished。
        let local_len = file
            .metadata()
            .await
            .map_err(|e| DomainError::storage(format!("读取本地文件失败: {e}")))?
            .len();
        if offset > 0 && local_len != offset {
            info!("下载续作偏移 {offset} 与本地文件长度 {local_len} 不一致，改为从头重传");
            file.set_len(0)
                .await
                .map_err(|e| DomainError::storage(format!("截断本地文件失败: {e}")))?;
            offset = 0;
            task.bytes_done = 0;
        }
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| DomainError::storage(format!("定位本地文件失败: {e}")))?;
        file
    };

    // 0 字节上传：本地文件句柄打开/定位不会触发远端 open，旧实现跳过循环后直接报
    // Finished，既不创建也不截断远端文件。显式写一次空数据以创建/清空远端文件。
    if task.direction == TransferDirection::Upload && task.bytes_total == 0 {
        fs.write(&task.remote_path, 0, &[]).await?;
    }

    loop {
        if cancel.is_cancelled() {
            // 只返回错误，终态事件由 submit 统一发送，避免双终态。
            return Err(DomainError::Cancelled);
        }
        if offset >= task.bytes_total {
            break;
        }
        let len = CHUNK.min((task.bytes_total - offset) as usize);
        let file = &mut local_file;

        // 关键：按“实际读/写字节数”推进 offset。SFTP 单次 read 常小于请求长度
        // （受服务端包大小限制），若按请求长度推进会静默跳过后半段，导致下载截断。
        // 弱网自动断点续传：单块远端读写遇到瞬时网络抖动时，从当前 offset 自动退避重试
        // 最多 3 次（1s / 2s / 4s），期间随时响应取消令牌；仍失败则保留 bytes_done 供手动点击「重试」继续。
        const CHUNK_RETRY_DELAYS_MS: [u64; 3] = [1000, 2000, 4000];
        let advance = match task.direction {
            TransferDirection::Upload => {
                // 分块读：只读取当前块，避免重复读整个文件。
                let mut buf = vec![0u8; len];
                let mut filled = 0usize;
                while filled < len {
                    let n = file
                        .read(&mut buf[filled..])
                        .await
                        .map_err(|e| DomainError::storage(format!("读取本地文件失败: {e}")))?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                if filled == 0 {
                    break; // 文件提前结束（大小不匹配）
                }
                let mut attempt = 0usize;
                loop {
                    match fs.write(&task.remote_path, offset, &buf[..filled]).await {
                        Ok(()) => break,
                        Err(e)
                            if !matches!(e, DomainError::Cancelled)
                                && attempt < CHUNK_RETRY_DELAYS_MS.len()
                                && !cancel.is_cancelled() => {
                            let delay = CHUNK_RETRY_DELAYS_MS[attempt];
                            attempt += 1;
                            info!(
                                "SFTP 上传分块失败（offset={offset}），{delay}ms 后第 {attempt}/{} 次断点重试: {e}",
                                CHUNK_RETRY_DELAYS_MS.len()
                            );
                            tokio::select! {
                                _ = cancel.cancelled() => return Err(DomainError::Cancelled),
                                _ = tokio::time::sleep(std::time::Duration::from_millis(delay)) => {}
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                filled
            }
            TransferDirection::Download => {
                let mut attempt = 0usize;
                let data = loop {
                    match fs.read(&task.remote_path, offset, len).await {
                        Ok(d) => break d,
                        Err(e)
                            if !matches!(e, DomainError::Cancelled)
                                && attempt < CHUNK_RETRY_DELAYS_MS.len()
                                && !cancel.is_cancelled() => {
                            let delay = CHUNK_RETRY_DELAYS_MS[attempt];
                            attempt += 1;
                            info!(
                                "SFTP 下载分块失败（offset={offset}），{delay}ms 后第 {attempt}/{} 次断点重试: {e}",
                                CHUNK_RETRY_DELAYS_MS.len()
                            );
                            tokio::select! {
                                _ = cancel.cancelled() => return Err(DomainError::Cancelled),
                                _ = tokio::time::sleep(std::time::Duration::from_millis(delay)) => {}
                            }
                        }
                        Err(e) => return Err(e),
                    }
                };
                if data.is_empty() {
                    break;
                }
                file.write_all(&data)
                    .await
                    .map_err(|e| DomainError::storage(format!("写入本地文件失败: {e}")))?;
                data.len()
            }
        };

        offset += advance as u64;
        task.bytes_done = offset;
        let _ = sink
            .send(TransferProgress::Progress {
                id: task.id,
                done: offset,
                total: task.bytes_total,
            })
            .await;
    }

    // 源文件比登记的大小时短（远端被替换/截断、本地文件被改小）：不能报完成。
    // 上面的循环在 EOF 处 break，若不检查就会把残缺文件标记为 Finished。
    if offset < task.bytes_total {
        return Err(DomainError::storage(format!(
            "传输提前结束：已传 {offset}/{} 字节（源文件比预期短或已发生变化）",
            task.bytes_total
        )));
    }

    // 下载落盘：确保用户/后续进程立即可见完整内容（Finished 后立刻读取不应截断）。
    if task.direction == TransferDirection::Download {
        local_file
            .flush()
            .await
            .map_err(|e| DomainError::storage(format!("刷新本地文件失败: {e}")))?;
    }

    task.state = task.state.transition(TransferEvent::Complete)?;
    let _ = sink.send(TransferProgress::Finished { id: task.id }).await;
    info!("传输完成: {:?}", task.id);
    Ok(())
}

/// 冲突策略决策（供 UI 在创建任务前调用）。
pub fn resolve_conflict(policy: ConflictPolicy, target_exists: bool, name: &str) -> String {
    if !target_exists {
        return name.to_string();
    }
    match policy {
        ConflictPolicy::Overwrite => name.to_string(),
        ConflictPolicy::Skip => String::new(),
        ConflictPolicy::Rename => {
            let (stem, ext) = match name.rsplit_once('.') {
                Some((s, e)) => (s, format!(".{e}")),
                None => (name, String::new()),
            };
            format!("{stem}_copy{ext}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use jsh_core::{FileEntry, FileMeta, SessionId};

    struct MemFs;
    #[async_trait]
    impl FileSystem for MemFs {
        async fn readdir(&self, _: &str) -> Result<Vec<FileEntry>> {
            Ok(vec![])
        }
        async fn stat(&self, p: &str) -> Result<FileMeta> {
            Ok(FileMeta {
                path: p.into(),
                is_dir: false,
                size: 0,
                permissions: None,
            })
        }
        async fn read(&self, _: &str, _: u64, _: usize) -> Result<Vec<u8>> {
            Ok(vec![])
        }
        async fn write(&self, _: &str, _: u64, _: &[u8]) -> Result<()> {
            Ok(())
        }
        async fn mkdir(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    fn task(bytes: u64) -> TransferTask {
        TransferTask::new(
            TransferDirection::Download,
            SessionId(1),
            "/remote",
            std::env::temp_dir().join("jsh-sftp-download-empty-test.bin"),
            bytes,
        )
    }

    /// 等一个终态事件（Finished / Failed / Cancelled），返回它。
    async fn wait_terminal(rx: &mut mpsc::Receiver<TransferProgress>) -> Option<TransferProgress> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.try_recv() {
                if matches!(
                    ev,
                    TransferProgress::Finished { .. }
                        | TransferProgress::Failed { .. }
                        | TransferProgress::Cancelled { .. }
                ) {
                    return Some(ev);
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        None
    }

    #[tokio::test]
    async fn zero_byte_download_finishes() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut q = TransferQueue::new(Arc::new(MemFs), 2, tx);
        let id = q.submit(task(0));
        assert!(matches!(
            wait_terminal(&mut rx).await,
            Some(TransferProgress::Finished { .. })
        ));
        q.cleanup(id);
    }

    /// 记录写入内容的内存远端，模拟 SFTP write 的截断/偏移语义。
    #[derive(Default)]
    struct RecordingFs {
        files: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
        writes: std::sync::Mutex<Vec<(String, u64, usize)>>,
    }

    #[async_trait]
    impl FileSystem for RecordingFs {
        async fn readdir(&self, _: &str) -> Result<Vec<FileEntry>> {
            Ok(vec![])
        }
        async fn stat(&self, p: &str) -> Result<FileMeta> {
            Ok(FileMeta {
                path: p.into(),
                is_dir: false,
                size: 0,
                permissions: None,
            })
        }
        async fn read(&self, _: &str, _: u64, _: usize) -> Result<Vec<u8>> {
            Ok(vec![])
        }
        async fn write(&self, path: &str, offset: u64, data: &[u8]) -> Result<()> {
            self.writes
                .lock()
                .unwrap()
                .push((path.to_string(), offset, data.len()));
            let mut files = self.files.lock().unwrap();
            let entry = files.entry(path.to_string()).or_default();
            if offset == 0 {
                entry.clear();
            }
            let off = offset as usize;
            if entry.len() < off {
                entry.resize(off, 0);
            }
            let end = off + data.len();
            if entry.len() < end {
                entry.resize(end, 0);
            }
            entry[off..end].copy_from_slice(data);
            Ok(())
        }
        async fn mkdir(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn zero_byte_upload_creates_new_remote_file() {
        let local = std::env::temp_dir().join(format!(
            "jsh-sftp-empty-upload-new-{}.bin",
            std::process::id()
        ));
        std::fs::write(&local, b"").unwrap();
        let fs = Arc::new(RecordingFs::default());
        let (tx, mut rx) = mpsc::channel(16);
        let mut q = TransferQueue::new(fs.clone(), 1, tx);
        let task = TransferTask::new(
            TransferDirection::Upload,
            SessionId(1),
            "/remote/new-empty.bin".to_string(),
            local.clone(),
            0,
        );
        let id = q.submit(task);
        assert!(matches!(
            wait_terminal(&mut rx).await,
            Some(TransferProgress::Finished { .. })
        ));
        let files = fs.files.lock().unwrap();
        assert_eq!(
            files.get("/remote/new-empty.bin"),
            Some(&Vec::<u8>::new()),
            "0 字节上传必须创建远端空文件，而不是只报完成"
        );
        assert_eq!(
            fs.writes.lock().unwrap().as_slice(),
            &[("/remote/new-empty.bin".to_string(), 0, 0)]
        );
        drop(files);
        let _ = std::fs::remove_file(&local);
        q.cleanup(id);
    }

    #[tokio::test]
    async fn zero_byte_upload_truncates_existing_remote_file() {
        let local = std::env::temp_dir().join(format!(
            "jsh-sftp-empty-upload-old-{}.bin",
            std::process::id()
        ));
        std::fs::write(&local, b"").unwrap();
        let fs = Arc::new(RecordingFs::default());
        fs.files
            .lock()
            .unwrap()
            .insert("/remote/old.bin".to_string(), b"previous content".to_vec());
        let (tx, mut rx) = mpsc::channel(16);
        let mut q = TransferQueue::new(fs.clone(), 1, tx);
        let task = TransferTask::new(
            TransferDirection::Upload,
            SessionId(1),
            "/remote/old.bin".to_string(),
            local.clone(),
            0,
        );
        let id = q.submit(task);
        assert!(matches!(
            wait_terminal(&mut rx).await,
            Some(TransferProgress::Finished { .. })
        ));
        let files = fs.files.lock().unwrap();
        assert_eq!(
            files.get("/remote/old.bin"),
            Some(&Vec::<u8>::new()),
            "0 字节覆盖上传必须截断已有远端内容"
        );
        drop(files);
        let _ = std::fs::remove_file(&local);
        q.cleanup(id);
    }

    #[tokio::test]
    async fn source_shorter_than_declared_fails_instead_of_finishing() {
        // 回归：源在传输中 EOF（远端被截断/替换）时，旧实现 break 后照样报 Finished。
        let (tx, mut rx) = mpsc::channel(16);
        let mut q = TransferQueue::new(Arc::new(MemFs), 2, tx);
        let id = q.submit(task(10));
        match wait_terminal(&mut rx).await {
            Some(TransferProgress::Failed { reason, .. }) => {
                assert!(reason.contains("提前结束"), "{reason}");
            }
            other => panic!("短源必须失败，实际 {other:?}"),
        }
        q.cleanup(id);
    }

    /// 模拟 SFTP：单次 read 最多返回 max 字节（真实服务端受包大小限制）。
    struct ShortReadFs {
        data: Vec<u8>,
        max: usize,
    }

    #[async_trait]
    impl FileSystem for ShortReadFs {
        async fn readdir(&self, _: &str) -> Result<Vec<FileEntry>> {
            Ok(vec![])
        }
        async fn stat(&self, _: &str) -> Result<FileMeta> {
            Ok(FileMeta {
                path: "/remote".into(),
                is_dir: false,
                size: self.data.len() as u64,
                permissions: None,
            })
        }
        async fn read(&self, _: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
            let start = (offset as usize).min(self.data.len());
            let end = (start + len.min(self.max)).min(self.data.len());
            Ok(self.data[start..end].to_vec())
        }
        async fn write(&self, _: &str, _: u64, _: &[u8]) -> Result<()> {
            Ok(())
        }
        async fn mkdir(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn download_short_reads_are_not_skipped() {
        // 回归：SFTP read 单次返回小于请求长度时，旧实现按请求长度推进 offset，
        // 会静默跳过后半段（实测 600KB 下载少 2KB）。
        let payload: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        let path =
            std::env::temp_dir().join(format!("jsh-sftp-short-read-{}.bin", std::process::id()));
        let _ = tokio::fs::remove_file(&path).await;
        let (tx, mut rx) = mpsc::channel(256);
        let mut q = TransferQueue::new(
            Arc::new(ShortReadFs {
                data: payload.clone(),
                max: 7,
            }),
            1,
            tx,
        );
        let task = TransferTask::new(
            TransferDirection::Download,
            SessionId(1),
            "/remote".to_string(),
            path.clone(),
            payload.len() as u64,
        );
        let id = q.submit(task);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut finished = false;
        let mut failure: Option<String> = None;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.try_recv() {
                match ev {
                    TransferProgress::Finished { .. } => {
                        finished = true;
                        break;
                    }
                    TransferProgress::Failed { reason, .. } => {
                        failure = Some(reason);
                        break;
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let got = tokio::fs::read(&path).await.unwrap_or_default();
        let _ = tokio::fs::remove_file(&path).await;
        q.cleanup(id);
        assert!(
            finished,
            "短读下载未完成（failure={failure:?}，已写入 {} 字节）",
            got.len()
        );
        assert_eq!(got, payload, "短读后内容/长度不一致（存在跳块）");
    }

    /// 始终返回 Cancelled，模拟取消令牌在分块循环中生效。
    struct CancelledFs;
    #[async_trait]
    impl FileSystem for CancelledFs {
        async fn readdir(&self, _: &str) -> Result<Vec<FileEntry>> {
            Ok(vec![])
        }
        async fn stat(&self, p: &str) -> Result<FileMeta> {
            Ok(FileMeta {
                path: p.into(),
                is_dir: false,
                size: 0,
                permissions: None,
            })
        }
        async fn read(&self, _: &str, _: u64, _: usize) -> Result<Vec<u8>> {
            Err(DomainError::Cancelled)
        }
        async fn write(&self, _: &str, _: u64, _: &[u8]) -> Result<()> {
            Err(DomainError::Cancelled)
        }
        async fn mkdir(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancellation_emits_exactly_one_terminal_event() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut q = TransferQueue::new(Arc::new(CancelledFs), 1, tx);
        let id = q.submit(task(10));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut terminal = Vec::new();
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.try_recv() {
                if matches!(
                    ev,
                    TransferProgress::Cancelled { .. } | TransferProgress::Failed { .. }
                ) {
                    terminal.push(ev);
                }
            }
            if !terminal.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // 再等一小段时间，确认没有迟到的第二个终态事件。
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        while let Ok(ev) = rx.try_recv() {
            if matches!(
                ev,
                TransferProgress::Cancelled { .. } | TransferProgress::Failed { .. }
            ) {
                terminal.push(ev);
            }
        }
        assert_eq!(terminal.len(), 1, "取消只能产生一个终态事件: {terminal:?}");
        assert!(
            matches!(terminal[0], TransferProgress::Cancelled { .. }),
            "取消不应再报 Failed"
        );
        q.cleanup(id);
    }

    #[tokio::test]
    async fn short_resume_file_is_retransmitted_from_zero() {
        // 回归：本地文件长度与 bytes_done 不一致时直接 seek 会产生空洞/垃圾，
        // 但任务仍报 Finished。正确行为是从 0 重传并得到完整内容。
        let payload: Vec<u8> = b"abcdefghij".to_vec();
        let path =
            std::env::temp_dir().join(format!("jsh-sftp-resume-short-{}.bin", std::process::id()));
        std::fs::write(&path, b"xx").unwrap(); // 长度 2，但声明已传 5 字节
        let (tx, mut rx) = mpsc::channel(256);
        let mut q = TransferQueue::new(
            Arc::new(ShortReadFs {
                data: payload.clone(),
                max: 100,
            }),
            1,
            tx,
        );
        let mut t = TransferTask::new(
            TransferDirection::Download,
            SessionId(1),
            "/remote",
            path.clone(),
            payload.len() as u64,
        );
        t.bytes_done = 5;
        let id = q.submit(t);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut finished = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.try_recv() {
                if matches!(ev, TransferProgress::Finished { .. }) {
                    finished = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let got = tokio::fs::read(&path).await.unwrap_or_default();
        let _ = tokio::fs::remove_file(&path).await;
        q.cleanup(id);
        assert!(finished);
        assert_eq!(got, payload);
    }

    /// 可随机读取的内存远端：用于验证取消后按已传偏移重投。
    struct SliceFs {
        data: Vec<u8>,
    }

    #[async_trait]
    impl FileSystem for SliceFs {
        async fn readdir(&self, _: &str) -> Result<Vec<FileEntry>> {
            Ok(vec![])
        }
        async fn stat(&self, p: &str) -> Result<FileMeta> {
            Ok(FileMeta {
                path: p.into(),
                is_dir: false,
                size: self.data.len() as u64,
                permissions: None,
            })
        }
        async fn read(&self, _: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
            let start = (offset as usize).min(self.data.len());
            let end = (start + len).min(self.data.len());
            Ok(self.data[start..end].to_vec())
        }
        async fn write(&self, _: &str, _: u64, _: &[u8]) -> Result<()> {
            Ok(())
        }
        async fn mkdir(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    /// 暂停/取消语义：取消后按最近一次进度偏移重投，最终文件必须完整。
    #[tokio::test]
    async fn cancel_then_resubmit_from_reported_offset_completes_file() {
        let payload: Vec<u8> = (0..600 * 1024).map(|i| (i % 251) as u8).collect();
        let path =
            std::env::temp_dir().join(format!("jsh-sftp-resume-cancel-{}.bin", std::process::id()));
        let _ = tokio::fs::remove_file(&path).await;
        let (tx, mut rx) = mpsc::channel(4096);
        let mut q = TransferQueue::new(
            Arc::new(SliceFs {
                data: payload.clone(),
            }),
            1,
            tx,
        );

        let task = TransferTask::new(
            TransferDirection::Download,
            SessionId(1),
            "/remote",
            path.clone(),
            payload.len() as u64,
        );
        let id = task.id;
        q.submit(task);

        // 等到传过一半再取消（模拟用户点“暂停”）。
        let mut last_done = 0u64;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
                Ok(Some(TransferProgress::Progress { done, .. })) => {
                    last_done = done;
                    if done >= 300 * 1024 {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(last_done >= 300 * 1024, "未收到足够进度: {last_done}");
        q.cancel(id);

        // 等待取消终态：到达即代表旧任务已退出，可以安全重投。
        let mut cancelled = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
                Ok(Some(TransferProgress::Cancelled { .. }))
                | Ok(Some(TransferProgress::Failed { .. })) => {
                    cancelled = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(cancelled, "取消后必须收到终态事件");
        q.cleanup(id);

        // 重投：沿用原 id 与已传偏移（与 app 传输中心的恢复路径一致）。
        let mut resumed = TransferTask::new(
            TransferDirection::Download,
            SessionId(1),
            "/remote",
            path.clone(),
            payload.len() as u64,
        );
        resumed.id = id;
        resumed.bytes_done = last_done;
        q.submit(resumed);

        let mut finished = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
                Ok(Some(TransferProgress::Finished { .. })) => {
                    finished = true;
                    break;
                }
                Ok(Some(TransferProgress::Failed { reason, .. })) => {
                    panic!("续传失败: {reason}");
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        let got = tokio::fs::read(&path).await.unwrap_or_default();
        let _ = tokio::fs::remove_file(&path).await;
        q.cleanup(id);
        assert!(finished, "续传未完成（已写入 {} 字节）", got.len());
        assert_eq!(got, payload, "取消后续传内容必须完整");
    }

    #[test]
    fn conflict_policies() {
        assert_eq!(
            resolve_conflict(ConflictPolicy::Overwrite, true, "a.txt"),
            "a.txt"
        );
        assert_eq!(resolve_conflict(ConflictPolicy::Skip, true, "a.txt"), "");
        assert_eq!(
            resolve_conflict(ConflictPolicy::Rename, true, "a.txt"),
            "a_copy.txt"
        );
        assert_eq!(
            resolve_conflict(ConflictPolicy::Rename, false, "a.txt"),
            "a.txt"
        );
    }
}
