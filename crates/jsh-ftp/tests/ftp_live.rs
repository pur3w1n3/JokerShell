//! 真机 FTP 验证（默认忽略，用 --ignored 运行）。
//!
//! 环境变量（**必填，仓库内不保存任何测试机地址或凭证**）：
//!   JSH_VERIFY_FTP_HOST / JSH_VERIFY_FTP_USER
//!   JSH_VERIFY_FTP_PASS
//! 可选：
//!   JSH_VERIFY_FTP_PORT（默认 21）
//!
//! 缺少必填变量时测试打印 SKIP 并直接返回（视为通过），不会去连默认地址。
//! 覆盖：目录递归上传/下载、远端 SIZE 续传上传（APPE/REST）、本地长度续传下载。

use std::path::{Path, PathBuf};

use jsh_ftp::{FtpConfig, FtpSession, UploadResumeMode};

fn env_required(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => {
            eprintln!("SKIP: 需要设置环境变量 {key}（真机信息不写入仓库）");
            None
        }
    }
}

fn env_optional(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

struct FtpTarget {
    host: String,
    port: u16,
    user: String,
    pass: String,
}

fn ftp_target() -> Option<FtpTarget> {
    Some(FtpTarget {
        host: env_required("JSH_VERIFY_FTP_HOST")?,
        port: env_optional("JSH_VERIFY_FTP_PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(21),
        user: env_required("JSH_VERIFY_FTP_USER")?,
        pass: env_required("JSH_VERIFY_FTP_PASS")?,
    })
}

/// 独立临时目录：测试结束删除。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "jsh-ftp-live-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "需要真实 FTP 服务器（JSH_VERIFY_FTP_* 环境变量）"]
async fn ftp_live_tree_and_resume_roundtrip() {
    let Some(t) = ftp_target() else {
        return;
    };
    let mut session = FtpSession::open(FtpConfig::new(&t.host, t.port, &t.user, &t.pass))
        .await
        .expect("FTP 登录应成功");

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let base = format!("/jsh-live-{stamp}");

    // 本地源目录：两层结构，验证递归建目录与内容往返。
    let src = TempDir::new("src");
    std::fs::create_dir_all(src.path().join("sub")).unwrap();
    std::fs::write(src.path().join("a.txt"), b"alpha").unwrap();
    std::fs::write(src.path().join("sub/b.txt"), b"bravo!!").unwrap();

    let mut tree_progress = |_path: &str, _done: u64, _total: u64| {};
    let report = session
        .upload_tree(src.path(), &base, &mut tree_progress)
        .await
        .expect("目录递归上传应成功");
    assert_eq!(report.files, 2, "应上传 2 个文件");
    assert_eq!(report.bytes, 5 + 7);

    // 远端侧验证：目录与文件大小真实存在。
    let entries = session.list_dir(Some(&base)).await.unwrap();
    assert!(entries
        .iter()
        .any(|e| e.name == "a.txt" && e.size == Some(5)));
    let sub = session
        .list_dir(Some(&format!("{base}/sub")))
        .await
        .unwrap();
    assert!(sub.iter().any(|e| e.name == "b.txt" && e.size == Some(7)));

    // 递归下载并与源内容比对。
    let dst = TempDir::new("dst");
    let report = session
        .download_tree(&base, dst.path(), &mut tree_progress)
        .await
        .expect("目录递归下载应成功");
    assert_eq!(report.files, 2);
    assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"alpha");
    assert_eq!(
        std::fs::read(dst.path().join("sub/b.txt")).unwrap(),
        b"bravo!!"
    );

    // 续传上传：远端已有前 6 字节，本地文件完整。
    let remote = format!("{base}/resume.txt");
    session.write_file(&remote, b"hello ").await.unwrap();
    let local = TempDir::new("up");
    let local_file = local.path().join("resume.txt");
    std::fs::write(&local_file, b"hello world").unwrap();
    let out = session
        .upload_file_streaming(&local_file, &remote, true, &mut |_d, _t| {})
        .await
        .expect("续传上传应成功");
    assert!(
        matches!(out.mode, UploadResumeMode::Append | UploadResumeMode::Rest),
        "应从 6 字节处续传，实际 {:?}",
        out.mode
    );
    assert_eq!(out.uploaded_from, 6);
    assert_eq!(session.read_file(&remote).await.unwrap(), b"hello world");

    // 续传下载：本地已有前 6 字节。
    let local_out = local.path().join("downloaded.txt");
    std::fs::write(&local_out, b"hello ").unwrap();
    let out = session
        .download_file_streaming(&remote, &local_out, true, &mut |_d, _t| {})
        .await
        .expect("续传下载应成功");
    assert_eq!(out.resumed_from, 6, "应从本地已有长度续传");
    assert_eq!(std::fs::read(&local_out).unwrap(), b"hello world");

    // 清理本次创建的目录（已知结构，逐个删除）。
    session.remove(&remote).await.unwrap();
    session.remove(&format!("{base}/sub/b.txt")).await.unwrap();
    session.remove(&format!("{base}/a.txt")).await.unwrap();
    session.rmdir(&format!("{base}/sub")).await.unwrap();
    session.rmdir(&base).await.unwrap();
    session.close().await.unwrap();
}
