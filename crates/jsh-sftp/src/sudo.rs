//! SUDO / sftp-server 探测（docs 02 §2.3）：启用提权前探测远端 sftp-server 可用性。
//! 候选路径列表 + stat 探测；全部失败则明确回 Disabled，禁止静默降级。

use jsh_core::{DomainError, FileSystem, Result, SudoEvent, SudoState};

/// 常见 sftp-server 路径（按命中概率排序，覆盖 OpenSSH 主流发行版）。
pub const SFTP_SERVER_CANDIDATES: &[&str] = &[
    "/usr/lib/openssh/sftp-server",
    "/usr/libexec/sftp-server",
    "/usr/lib/openssh/sftp-server",
    "/usr/local/libexec/sftp-server",
    "/usr/lib/x86_64-linux-gnu/openssh/sftp-server",
    "/usr/lib/ssh/sftp-server",
];

/// 探测给定 FileSystem（通常是基于 sudo 的 FS 适配器）上存在的 sftp-server 路径。
/// 返回首个命中的路径；全部失败返回结构化错误（不静默降级）。
pub async fn probe_sftp_server(fs: &dyn FileSystem) -> Result<String> {
    let mut attempted = Vec::new();
    for path in SFTP_SERVER_CANDIDATES {
        match fs.stat(path).await {
            Ok(meta) if !meta.is_dir => return Ok(path.to_string()),
            Ok(_) => attempted.push(format!("{path}(目录)")),
            Err(e) => attempted.push(format!("{path}({e})")),
        }
    }
    Err(DomainError::protocol(
        "sudo",
        format!("未找到可用的 sftp-server，已尝试: {}", attempted.join(", ")),
    ))
}

/// 用状态机推进 SUDO 启用流程：探测成功 → Enabled，失败 → Disabled（携带错误）。
pub fn sudo_on_probe(state: SudoState, ok: bool) -> Result<SudoState> {
    let event = if ok {
        SudoEvent::ProbeOk
    } else {
        SudoEvent::ProbeFailed
    };
    state.transition(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use jsh_core::{FileEntry, FileMeta};

    struct FakeFs(&'static str);
    #[async_trait]
    impl FileSystem for FakeFs {
        async fn readdir(&self, _: &str) -> Result<Vec<FileEntry>> {
            Ok(vec![])
        }
        async fn stat(&self, p: &str) -> Result<FileMeta> {
            if p == self.0 {
                Ok(FileMeta {
                    path: p.into(),
                    is_dir: false,
                    size: 0,
                    permissions: None,
                })
            } else {
                Err(DomainError::user("not found"))
            }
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

    #[tokio::test]
    async fn probe_finds_candidate() {
        let fs = FakeFs("/usr/lib/openssh/sftp-server");
        assert_eq!(
            probe_sftp_server(&fs).await.unwrap(),
            "/usr/lib/openssh/sftp-server"
        );
    }

    #[tokio::test]
    async fn probe_failure_is_structured() {
        let fs = FakeFs("/nonexistent");
        let err = probe_sftp_server(&fs).await.unwrap_err();
        assert!(err.to_string().contains("sftp-server"));
    }

    #[test]
    fn sudo_state_transitions() {
        assert_eq!(
            sudo_on_probe(SudoState::PreAuthenticating, true).unwrap(),
            SudoState::Enabled
        );
        assert_eq!(
            sudo_on_probe(SudoState::PreAuthenticating, false).unwrap(),
            SudoState::Disabled
        );
    }
}
