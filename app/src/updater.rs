//! 在线更新（GitHub Releases）：
//! - 检查仓库最新 Release（版本比对 + 更新说明 + 匹配当前平台/架构的安装包）；
//! - 先完整下载更新包到临时目录（流式上报进度 + 校验 SHA256SUMS.txt）；
//! - 校验通过后拉起安装程序并退出当前应用，避免占用可执行文件锁。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{Emitter, Manager};
use tokio::io::AsyncWriteExt;

/// 当前应用版本号（与 Cargo.toml / tauri.conf.json 同步）。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 默认更新仓库：指向官方 GitHub 仓库，支持 CI 编译期或运行时通过 `JSH_UPDATE_REPO` 覆盖。
pub const DEFAULT_UPDATE_REPO: &str = "pur3w1n3/JokerShell";

fn resolve_update_repo() -> Option<String> {
    let raw = std::env::var("JSH_UPDATE_REPO")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            option_env!("JSH_UPDATE_REPO")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| DEFAULT_UPDATE_REPO.to_string());
    let trimmed = raw
        .trim()
        .trim_start_matches("https://github.com/")
        .trim_start_matches("http://github.com/")
        .trim_end_matches(".git")
        .trim_matches('/');
    let (owner, name) = trimmed.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// 探测当前运行形态：`"installed"`（安装版，支持在线更新）或 `"portable"`（免安装版）。
pub fn detect_install_mode() -> &'static str {
    let Ok(exe) = std::env::current_exe() else {
        return "portable";
    };
    detect_install_mode_for_path(&exe)
}

fn detect_install_mode_for_path(exe: &Path) -> &'static str {
    if let Some(dir) = exe.parent() {
        // 免安装压缩包内若带 `.portable` 标记，一律按免安装版处理。
        if dir.join(".portable").is_file() {
            return "portable";
        }
        #[cfg(windows)]
        {
            // NSIS 允许用户自由选择任意安装目录（含非默认盘符），安装后会生成 uninstall*.exe。
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    if name.starts_with("uninstall") && name.ends_with(".exe") {
                        return "installed";
                    }
                }
            }
        }
    }

    let lower = exe.to_string_lossy().to_lowercase();

    #[cfg(windows)]
    {
        if lower.contains("\\appdata\\local\\programs\\")
            || lower.contains("\\appdata\\local\\jokershell\\")
            || lower.contains("\\program files\\")
            || lower.contains("\\program files (x86)\\")
        {
            return "installed";
        }
        "portable"
    }

    #[cfg(target_os = "macos")]
    {
        if lower.contains(".app/contents/macos/") {
            return "installed";
        }
        "portable"
    }

    #[cfg(target_os = "linux")]
    {
        if lower.starts_with("/usr/")
            || lower.starts_with("/opt/")
            || std::env::var_os("APPIMAGE").is_some()
        {
            return "installed";
        }
        "portable"
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = lower;
        "portable"
    }
}

/// 版本检查结果（返回给前端「关于」与启动更新提示）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_notes: String,
    pub published_at: String,
    pub release_url: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_size: u64,
    pub checksums_url: Option<String>,
    /// `"installed"` | `"portable"`
    pub install_mode: String,
    /// 仅安装版且找到对应平台安装包时支持一键下载并更新。
    pub can_auto_update: bool,
    pub repo: String,
}

/// 下载进度事件载荷（事件名：`update:progress`）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgressEvent {
    /// `"downloading"` | `"verifying"` | `"ready"` | `"error"`
    pub phase: String,
    pub downloaded: u64,
    pub total: u64,
    pub percent: u8,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(format!("JokerShell/{CURRENT_VERSION}"))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

/// 解析 semver（允许前缀 `v` 与 `-pre`），比较 `latest > current`。
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let Some(cur) = parse_semver(current) else {
        return false;
    };
    let Some(lat) = parse_semver(latest) else {
        return false;
    };
    if (lat.0, lat.1, lat.2) != (cur.0, cur.1, cur.2) {
        return (lat.0, lat.1, lat.2) > (cur.0, cur.1, cur.2);
    }
    match (&cur.3, &lat.3) {
        // 正式版高于同号预发布版（0.2.0 > 0.2.0-beta.1）。
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => false,
        (Some(a), Some(b)) => b > a,
    }
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64, Option<String>)> {
    let s = raw.trim().trim_start_matches('v').trim_start_matches('V');
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) => (c, Some(p.split('+').next().unwrap_or(p).to_string())),
        None => (s.split('+').next().unwrap_or(s), None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch, pre))
}

fn expected_installer_asset_name() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "JokerShell-windows-x86_64-setup.exe"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "JokerShell-windows-arm64-setup.exe"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "JokerShell-macos-x86_64.dmg"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "JokerShell-macos-arm64.dmg"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "JokerShell-linux-x86_64.deb"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "JokerShell-linux-arm64.deb"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        ""
    }
}

fn select_installer_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    let exact = expected_installer_asset_name();
    if !exact.is_empty() {
        if let Some(a) = assets.iter().find(|a| a.name.eq_ignore_ascii_case(exact)) {
            return Some(a);
        }
    }
    let arch_aliases: &[&str] = match std::env::consts::ARCH {
        "x86_64" => &["x86_64", "x64", "amd64"],
        "aarch64" => &["arm64", "aarch64"],
        other => &[other],
    };
    let ext = if cfg!(windows) {
        "-setup.exe"
    } else if cfg!(target_os = "macos") {
        ".dmg"
    } else {
        ".deb"
    };
    assets.iter().find(|a| {
        let lower = a.name.to_lowercase();
        lower.ends_with(ext) && arch_aliases.iter().any(|al| lower.contains(al))
    })
}

fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next().map(|s| s.trim_start_matches('*')) else {
            continue;
        };
        if name.eq_ignore_ascii_case(asset_name)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_lowercase());
        }
    }
    None
}

/// 更新校验文件地址必须是 HTTPS；缺失或非 HTTPS 一律拒绝，绝不允许跳过校验。
fn validate_update_checksums_url(checksums_url: Option<&str>) -> Result<&str, String> {
    match checksums_url.map(str::trim) {
        Some(url) if url.starts_with("https://") => Ok(url),
        Some(url) => Err(format!("更新校验文件地址必须为 HTTPS，拒绝使用: {url}")),
        None => Err("缺少 SHA-256 校验文件地址，拒绝安装未校验的更新包".into()),
    }
}

/// 用 SHA256SUMS 文本校验实际下载哈希：必须解析到目标资产的 64 位十六进制哈希且一致。
fn verify_update_sha256(actual_sha: &str, sums_text: &str, asset_name: &str) -> Result<(), String> {
    let expected = parse_sha256_for_asset(sums_text, asset_name).ok_or_else(|| {
        format!("SHA256SUMS 中未找到更新包 {asset_name} 的有效 64 位 SHA-256 校验值")
    })?;
    if actual_sha.to_ascii_lowercase() != expected {
        return Err("更新包 SHA-256 校验不匹配，已中止更新".into());
    }
    Ok(())
}

fn update_staging_dir() -> PathBuf {
    std::env::temp_dir().join("jokershell-update")
}

/// 检查 GitHub Releases 最新版本。
#[tauri::command]
pub async fn check_for_update() -> Result<UpdateCheckResult, String> {
    let repo = resolve_update_repo().ok_or_else(|| {
        "未配置更新仓库（CI 发布包会自动注入 JSH_UPDATE_REPO；本地开发可设置环境变量 JSH_UPDATE_REPO=owner/repo）".to_string()
    })?;
    let install_mode = detect_install_mode().to_string();
    let client = http_client()?;
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("检查更新失败（网络请求错误）: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("检查更新失败（GitHub API 返回 {}）", resp.status()));
    }
    let release: GhRelease = resp
        .json()
        .await
        .map_err(|e| format!("解析 Release 元数据失败: {e}"))?;

    let latest_version = release
        .tag_name
        .trim()
        .trim_start_matches('v')
        .trim_start_matches('V')
        .to_string();
    let has_update = is_newer_version(CURRENT_VERSION, &latest_version);
    let installer = select_installer_asset(&release.assets);
    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|a| a.browser_download_url.clone());

    let can_auto_update = install_mode == "installed" && installer.is_some();

    Ok(UpdateCheckResult {
        current_version: CURRENT_VERSION.to_string(),
        latest_version,
        has_update,
        release_notes: release.body.unwrap_or_default().trim().to_string(),
        published_at: release.published_at.unwrap_or_default(),
        release_url: release.html_url,
        asset_name: installer.map(|a| a.name.clone()),
        asset_url: installer.map(|a| a.browser_download_url.clone()),
        asset_size: installer.map(|a| a.size).unwrap_or(0),
        checksums_url,
        install_mode,
        can_auto_update,
        repo,
    })
}

/// 完整下载更新包到本地临时目录并校验 SHA-256；通过 `update:progress` 事件实时推送进度。
#[tauri::command]
pub async fn download_update(
    app: tauri::AppHandle,
    asset_url: String,
    asset_name: String,
    checksums_url: Option<String>,
) -> Result<String, String> {
    if !asset_url.starts_with("https://") {
        return Err("更新包地址必须为 HTTPS".into());
    }
    // 防止路径穿越：只允许单段文件名。
    let safe_name = Path::new(&asset_name)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s == asset_name)
        .ok_or_else(|| "非法更新包文件名".to_string())?;

    let dir = update_staging_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("创建更新临时目录失败: {e}"))?;

    let part_path = dir.join(format!("{safe_name}.part"));
    let final_path = dir.join(safe_name);
    let _ = tokio::fs::remove_file(&part_path).await;

    let emit_progress = |phase: &str, downloaded: u64, total: u64, message: &str| {
        let percent = (downloaded
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0))
        .min(100) as u8;
        let _ = app.emit(
            "update:progress",
            UpdateProgressEvent {
                phase: phase.to_string(),
                downloaded,
                total,
                percent,
                message: message.to_string(),
            },
        );
    };

    emit_progress("downloading", 0, 0, "正在连接下载服务器…");

    let client = http_client()?;
    let resp = client.get(&asset_url).send().await.map_err(|e| {
        emit_progress("error", 0, 0, &format!("下载失败: {e}"));
        format!("下载更新包失败: {e}")
    })?;
    if !resp.status().is_success() {
        let msg = format!("下载更新包失败（HTTP {}）", resp.status());
        emit_progress("error", 0, 0, &msg);
        return Err(msg);
    }

    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|e| format!("创建临时安装包失败: {e}"))?;

    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| {
            let msg = format!("下载流中断: {e}");
            emit_progress("error", downloaded, total, &msg);
            msg
        })?;
        hasher.update(&bytes);
        file.write_all(&bytes)
            .await
            .map_err(|e| format!("写入更新包失败: {e}"))?;
        downloaded += bytes.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(120) {
            emit_progress("downloading", downloaded, total, "正在下载更新包…");
            last_emit = Instant::now();
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("刷盘更新包失败: {e}"))?;
    drop(file);

    emit_progress(
        "verifying",
        downloaded,
        total.max(downloaded),
        "正在校验安装包完整性…",
    );

    let actual_sha = format!("{:x}", hasher.finalize());
    let checksum_result: Result<(), String> = async {
        // 校验为强制项：必须提供 HTTPS checksums URL、下载成功、解析到 64 位哈希并匹配。
        let sums_url = validate_update_checksums_url(checksums_url.as_deref())?;
        let sums_resp = client
            .get(sums_url)
            .send()
            .await
            .map_err(|e| format!("下载 SHA-256 校验文件失败: {e}"))?;
        if !sums_resp.status().is_success() {
            return Err(format!(
                "下载 SHA-256 校验文件失败（HTTP {}）",
                sums_resp.status()
            ));
        }
        let sums_text = sums_resp
            .text()
            .await
            .map_err(|e| format!("读取 SHA-256 校验文件失败: {e}"))?;
        verify_update_sha256(&actual_sha, &sums_text, safe_name)
    }
    .await;
    if let Err(msg) = checksum_result {
        let _ = tokio::fs::remove_file(&part_path).await;
        emit_progress("error", downloaded, total.max(downloaded), &msg);
        return Err(msg);
    }

    let _ = tokio::fs::remove_file(&final_path).await;
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| format!("落盘更新包失败: {e}"))?;

    emit_progress(
        "ready",
        downloaded,
        total.max(downloaded),
        "下载完成，即将退出程序并安装更新…",
    );
    Ok(final_path.to_string_lossy().into_owned())
}

/// 启动已完整下载的安装包，随后退出当前程序以完成覆盖更新。
#[tauri::command]
pub fn install_downloaded_update(app: tauri::AppHandle, file_path: String) -> Result<(), String> {
    let target = PathBuf::from(&file_path);
    let staging = update_staging_dir();
    let canon_staging =
        std::fs::canonicalize(&staging).map_err(|e| format!("更新目录不可访问: {e}"))?;
    let canon_target =
        std::fs::canonicalize(&target).map_err(|e| format!("更新包不存在或不可访问: {e}"))?;
    if !canon_target.starts_with(&canon_staging) || !canon_target.is_file() {
        return Err("拒绝执行非更新目录中的文件".into());
    }

    #[cfg(windows)]
    {
        // 延迟 ~1 秒待当前进程退出释放 app.exe 文件锁后再启动 NSIS 安装程序：
        // 1) canonicalize 在 Windows 上会带 `\\?\` 扩展前缀，cmd `start` 不识别该前缀，必须剥离；
        // 2) 通过 `/P /UPDATE /R` 直接进入被动覆盖更新模式（跳过“先卸载再安装”向导、保留用户数据并在完成后自动重启）；
        // 3) 通过 `/D=<当前安装目录>` 保证精确覆盖当前所在目录（如 D:\JokerShell），避免安装到默认路径。
        let install_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        let cmd_line = build_windows_update_command(&canon_target, install_dir.as_deref());
        spawn_windows_update_command(&cmd_line).map_err(|e| format!("启动安装程序失败: {e}"))?;
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&canon_target)
            .spawn()
            .map_err(|e| format!("打开安装包失败: {e}"))?;
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&canon_target)
            .spawn()
            .map_err(|e| format!("打开安装包失败: {e}"))?;
    }

    for (_, window) in app.webview_windows() {
        let _ = window.close();
    }
    app.exit(0);
    Ok(())
}

/// 在系统默认浏览器中打开外部 HTTPS 链接（如 GitHub Releases 页面）。
#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("仅允许打开 http(s) 链接".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .creation_flags(CREATE_NO_WINDOW)
            .raw_arg(build_windows_open_url_command(&url))
            .spawn()
            .map_err(|e| format!("打开链接失败: {e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&url)
            .spawn()
            .map_err(|e| format!("打开链接失败: {e}"))?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&url)
            .spawn()
            .map_err(|e| format!("打开链接失败: {e}"))?;
    }
    Ok(())
}

/// 构造 Windows 打开外部链接的 cmd 命令；同样用 raw_arg 避免 `&` 等 URL 字符
/// 被 cmd 当作命令分隔符，也避免 Rust 的反斜杠引号转义破坏 cmd 解析。
#[cfg(any(windows, test))]
fn build_windows_open_url_command(url: &str) -> String {
    format!("/d /c start \"\" \"{}\"", url.replace('"', "%22"))
}

/// 启动 `cmd /c <cmd_line>`。
///
/// 必须用 `raw_arg` 原样传入，不能走 [`std::process::Command::args`]：Rust 会给包含
/// 引号的参数做 CRT 反斜杠转义（如 `\"\"`），而 cmd.exe 不识别反斜杠转义，最终会把
/// `start "" "setup.exe"` 解析坏并弹出「Windows 找不到 '\' 文件」。
#[cfg(windows)]
fn spawn_windows_update_command(cmd_line: &str) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("cmd")
        .creation_flags(CREATE_NO_WINDOW)
        .raw_arg(format!("/d /c {cmd_line}"))
        .spawn()
}

/// 构造 Windows 覆盖更新启动命令：使用 `start ""`（走 ShellExecute 支持 UAC 提权）
/// 并传入 NSIS `/P /UPDATE /R` 及可选 `/D=<目录>`（NSIS 规定 `/D=` 必须位于最后且不加引号）。
#[cfg(any(windows, test))]
fn build_windows_update_command(installer_path: &Path, install_dir: Option<&Path>) -> String {
    let raw = installer_path.to_string_lossy();
    let escaped = raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('"', "");
    let safe_dir = install_dir
        .map(|d| {
            let s = d.to_string_lossy();
            s.strip_prefix(r"\\?\").unwrap_or(&s).replace('"', "")
        })
        .filter(|s| {
            !s.is_empty()
                && !s
                    .chars()
                    .any(|c| matches!(c, '&' | '|' | '<' | '>' | '^' | '%' | ';'))
        });
    match safe_dir {
        Some(dir) => {
            format!("ping -n 2 127.0.0.1 >nul && start \"\" \"{escaped}\" /P /UPDATE /R /D={dir}")
        }
        None => format!("ping -n 2 127.0.0.1 >nul && start \"\" \"{escaped}\" /P /UPDATE /R"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_stable_and_prerelease() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.2.0", "0.10.0"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0-beta.1"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("1.0.0", "0.9.9"));
        assert!(is_newer_version("v0.1.0", "v0.1.1"));
    }

    #[test]
    fn sha256sums_parser_matches_asset() {
        let sums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  JokerShell-windows-x86_64-setup.exe\n\
                    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *JokerShell-macos-arm64.dmg\n";
        assert_eq!(
            parse_sha256_for_asset(sums, "JokerShell-windows-x86_64-setup.exe").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            parse_sha256_for_asset(sums, "JokerShell-macos-arm64.dmg").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert!(parse_sha256_for_asset(sums, "missing.zip").is_none());
        // 64 字符但不是十六进制（含非 hex 字符）必须视为无效校验值。
        let bad = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz  app.exe\n";
        assert!(parse_sha256_for_asset(bad, "app.exe").is_none());
        // 前面混入损坏/不完整行不能导致后续有效条目被提前放弃解析。
        let mixed = format!("broken-single-column\n{sums}");
        assert_eq!(
            parse_sha256_for_asset(&mixed, "JokerShell-windows-x86_64-setup.exe").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn windows_open_url_command_quotes_url_for_cmd() {
        let cmd = build_windows_open_url_command("https://example.com/release?x=1&y=2");
        assert_eq!(
            cmd,
            r#"/d /c start "" "https://example.com/release?x=1&y=2""#
        );
    }

    #[test]
    fn checksum_verification_is_mandatory() {
        let actual = "a".repeat(64);
        let asset = "app.exe";
        assert!(validate_update_checksums_url(Some("https://example.com/SHA256SUMS.txt")).is_ok());
        assert!(validate_update_checksums_url(Some("http://example.com/SHA256SUMS.txt")).is_err());
        assert!(validate_update_checksums_url(None).is_err());

        let sums = format!("{actual}  {asset}\n");
        assert!(verify_update_sha256(&actual, &sums, asset).is_ok());
        assert!(verify_update_sha256(&"b".repeat(64), &sums, asset)
            .unwrap_err()
            .contains("不匹配"));
        assert!(verify_update_sha256(&actual, "", asset)
            .unwrap_err()
            .contains("未找到"));
        let bad_hash = format!("{}  {asset}\n", "z".repeat(64));
        assert!(verify_update_sha256(&actual, &bad_hash, asset).is_err());
        // URI 大小写/空白也不应让校验被静默跳过。
        assert!(validate_update_checksums_url(Some(" https://example.com/sums ")).is_ok());
    }

    #[test]
    fn default_update_repo_is_configured() {
        assert_eq!(DEFAULT_UPDATE_REPO, "pur3w1n3/JokerShell");
        assert!(resolve_update_repo().is_some());
    }

    #[test]
    fn windows_update_command_strips_unc_and_appends_overwrite_flags() {
        let cmd = build_windows_update_command(
            Path::new(r"\\?\C:\Temp\JokerShell-windows-x86_64-setup.exe"),
            Some(Path::new(r"\\?\D:\JokerShell")),
        );
        assert!(cmd.contains(r#""C:\Temp\JokerShell-windows-x86_64-setup.exe""#));
        assert!(!cmd.contains(r"\\?\"));
        assert!(cmd.ends_with(r"/P /UPDATE /R /D=D:\JokerShell"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_update_command_runs_through_cmd_with_spaces_in_paths() {
        use std::time::{Duration, Instant};
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("jsh updater cmd {}_{}", std::process::id(), stamp));
        std::fs::create_dir_all(&dir).unwrap();
        // 更新安装包是 .exe；这里只验证命令拼装，不再用 start 执行 .cmd——
        // Windows 会为 start 的 .cmd 打开可见 cmd 窗口并残留 /K 进程。
        let installer = dir.join("JokerShell test setup.exe");
        let cmd = build_windows_update_command(&installer, Some(&dir));
        let installer_text = installer.to_string_lossy().replace('"', "");
        let dir_text = dir.to_string_lossy().replace('"', "");
        assert!(
            cmd.contains(&format!("\"{installer_text}\" /P /UPDATE /R /D={dir_text}")),
            "更新命令应保留带空格路径的引号与覆盖安装参数: {cmd}"
        );
        assert!(!cmd.contains(r"\\?\"));

        // 实际通过 raw_arg 交给 cmd 解析带空格/引号的输出路径；父 cmd 使用
        // CREATE_NO_WINDOW，不会弹出可见控制台窗口，且 /c 执行完立即退出。
        let marker = dir.join("marker with spaces.txt");
        let cmd_line = format!("echo ok> \"{}\"", marker.display());
        let mut child = spawn_windows_update_command(&cmd_line).expect("spawn cmd failed");
        let _ = child.wait();
        let deadline = Instant::now() + Duration::from_secs(6);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(marker.exists(), "cmd 未能正确解析带空格路径: {cmd_line}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
