//! 在线更新（GitHub Releases）：检查最新版本、流式下载 + SHA-256 校验、
//! 启动已下载的安装包并退出当前进程。逻辑与旧版 `app/src/updater.rs` 对齐，
//! 去掉 Tauri 依赖，由原生桌面 UI 事件泵驱动进度显示。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// 当前应用版本号（与 Cargo.toml 同步）。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// 默认更新仓库（仅正式渠道使用）：官方 GitHub 仓库，支持运行时 `JSH_UPDATE_REPO` 覆盖。
pub const DEFAULT_UPDATE_REPO: &str = "pur3w1n3/JokerShell";
/// 显式更新渠道配置（运行时）：`stable` / `preview`。
pub const UPDATE_CHANNEL_ENV: &str = "JSH_UPDATE_CHANNEL";
/// 构建期渠道标记（`JOKERSHELL_CHANNEL=stable` 才能把包编译为正式更新渠道）。
pub const BUILD_CHANNEL_ENV: &str = "JOKERSHELL_CHANNEL";

/// 在线更新渠道：预览/测试包与正式包互相隔离，禁止跨渠道下载/安装。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseChannel {
    Stable,
    Preview,
}

impl ReleaseChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            ReleaseChannel::Stable => "stable",
            ReleaseChannel::Preview => "preview",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stable" | "release" | "prod" | "production" => Some(ReleaseChannel::Stable),
            "preview"
            | "test"
            | "native-test"
            | "native-test-channel"
            | "beta"
            | "alpha"
            | "rc" => Some(ReleaseChannel::Preview),
            _ => None,
        }
    }
}

fn version_is_prerelease(version: &str) -> bool {
    let core = version.trim().trim_start_matches(['v', 'V']);
    let without_build = core.split('+').next().unwrap_or(core);
    without_build.contains('-')
}

/// 可靠解析当前构建所属渠道：
/// 1. 显式运行时 `JSH_UPDATE_CHANNEL`（需为已知取值，否则报错拒绝更新）；
/// 2. 构建期 `JOKERSHELL_CHANNEL`（`stable` / `preview`）；
/// 3. 版本号带预发布后缀（`-preview` / `-beta` / `-rc` 等）→ Preview；
/// 4. 其余正式版本号默认 Stable（直接对接远端 GitHub Release 做原地覆盖更新）。
pub fn resolve_channel(
    version: &str,
    build_channel: Option<&str>,
    explicit_channel: Option<&str>,
) -> Result<ReleaseChannel, String> {
    if let Some(raw) = explicit_channel.map(str::trim).filter(|s| !s.is_empty()) {
        return ReleaseChannel::parse(raw).ok_or_else(|| {
            format!("无效的 {UPDATE_CHANNEL_ENV}={raw:?}（仅支持 stable / preview）")
        });
    }
    if let Some(raw) = build_channel.map(str::trim).filter(|s| !s.is_empty()) {
        return ReleaseChannel::parse(raw).ok_or_else(|| {
            format!("无效的构建渠道 {BUILD_CHANNEL_ENV}={raw:?}（仅支持 stable / preview）")
        });
    }
    if version_is_prerelease(version) {
        return Ok(ReleaseChannel::Preview);
    }
    Ok(ReleaseChannel::Stable)
}

/// 当前运行的更新渠道（读取编译期标记与显式运行时配置）。
pub fn current_channel() -> Result<ReleaseChannel, String> {
    let explicit = std::env::var(UPDATE_CHANNEL_ENV).ok();
    resolve_channel(
        CURRENT_VERSION,
        option_env!("JOKERSHELL_CHANNEL"),
        explicit.as_deref(),
    )
}

/// 预览/测试渠道的在线更新说明（手动检查/静默检查都使用这一明确文案）。
pub fn preview_channel_message(version: &str) -> String {
    format!(
        "当前为 JokerShell 原生预览/测试渠道（v{version}）；迁移预览期已禁用在线更新检查与 \
         跨渠道安装，不会查询、下载或安装正式版 Release 资产。请手动下载对应测试渠道构建包。"
    )
}

fn host_platform() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        other => other,
    }
}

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

pub(crate) fn detect_install_mode_for_path(exe: &Path) -> &'static str {
    if let Some(dir) = exe.parent() {
        if dir.join(".portable").is_file() {
            return "portable";
        }
        #[cfg(windows)]
        {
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

/// 版本检查结果（关于页 / 更新弹框 / 启动横幅共用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// 下载进度事件载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgressEvent {
    /// `"downloading"` | `"verifying"` | `"ready"` | `"error"`
    pub phase: String,
    pub downloaded: u64,
    pub total: u64,
    pub percent: u8,
    pub message: String,
}

impl UpdateProgressEvent {
    pub fn new(phase: &str, downloaded: u64, total: u64, message: &str) -> Self {
        let percent = if total > 0 {
            ((downloaded.min(total) as u128 * 100) / total as u128).min(100) as u8
        } else {
            0
        };
        Self {
            phase: phase.to_string(),
            downloaded,
            total,
            percent,
            message: message.to_string(),
        }
    }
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

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

// 仅测试/自检注入：模拟检查结果（不进入正常产品路径）。
static TEST_CHECK_RESULT: Mutex<Option<Result<UpdateCheckResult, String>>> = Mutex::new(None);

/// 自检专用：注入下一次 `check_for_update` 的返回值。
pub fn set_test_check_result(result: Option<Result<UpdateCheckResult, String>>) {
    if let Ok(mut g) = TEST_CHECK_RESULT.lock() {
        *g = result;
    }
}

/// 代理地址：优先 HTTPS_PROXY，其次 HTTP_PROXY / ALL_PROXY（大小写均接受）。
fn proxy_from_env() -> Option<String> {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .find_map(|k| std::env::var(k).ok())
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty())
}

fn http_client() -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("JokerShell/{CURRENT_VERSION}"))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600));
    // 受限网络（例如需要 127.0.0.1:7890 代理）下显式使用环境变量代理。
    if let Some(proxy) = proxy_from_env() {
        builder = builder.proxy(
            reqwest::Proxy::all(&proxy).map_err(|e| format!("代理地址无效（{proxy}）: {e}"))?,
        );
    }
    builder
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

fn compare_semver(current: &str, latest: &str) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering as Ord;
    let (cur, lat) = (parse_semver(current)?, parse_semver(latest)?);
    match (cur.0, cur.1, cur.2).cmp(&(lat.0, lat.1, lat.2)) {
        Ord::Equal => {
            // Stable release ranks above any pre-release; prerelease tags compare lexically
            // (same ordering rule as the previous updater).
            let rank = |pre: &Option<String>| if pre.is_some() { 0u8 } else { 1u8 };
            match rank(&cur.3).cmp(&rank(&lat.3)) {
                Ord::Equal => match (&cur.3, &lat.3) {
                    (Some(a), Some(b)) => Some(a.cmp(b)),
                    _ => Some(Ord::Equal),
                },
                other => Some(other),
            }
        }
        other => Some(other),
    }
}

/// 解析 semver（允许前缀 `v` 与 `-pre`），比较 `latest > current`。
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    matches!(
        compare_semver(current, latest),
        Some(std::cmp::Ordering::Less)
    )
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

/// 正式渠道安装包精确资产名（与 `package.py`/`release.yml` 约定一致）。
fn stable_installer_asset_name(platform: &str, arch: &str) -> Option<&'static str> {
    match (platform, arch) {
        ("windows", "x86_64") => Some("JokerShell-windows-x86_64-setup.exe"),
        ("windows", "arm64") => Some("JokerShell-windows-arm64-setup.exe"),
        ("macos", "x86_64") => Some("JokerShell-macos-x86_64.dmg"),
        ("macos", "arm64") => Some("JokerShell-macos-arm64.dmg"),
        ("linux", "x86_64") => Some("JokerShell-linux-x86_64.deb"),
        ("linux", "arm64") => Some("JokerShell-linux-arm64.deb"),
        _ => None,
    }
}

/// 测试渠道安装包精确资产名（`JokerShell-native-<platform>-<arch>...`）。
fn preview_installer_asset_name(platform: &str, arch: &str) -> Option<&'static str> {
    match (platform, arch) {
        ("windows", "x86_64") => Some("JokerShell-native-windows-x86_64-setup.exe"),
        ("windows", "arm64") => Some("JokerShell-native-windows-arm64-setup.exe"),
        ("macos", "x86_64") => Some("JokerShell-native-macos-x86_64.dmg"),
        ("macos", "arm64") => Some("JokerShell-native-macos-arm64.dmg"),
        ("linux", "x86_64") => Some("JokerShell-native-linux-x86_64.deb"),
        ("linux", "arm64") => Some("JokerShell-native-linux-arm64.deb"),
        _ => None,
    }
}

/// 仅按当前渠道 + 平台 + 架构精确匹配安装包：禁止跨渠道或按后缀模糊回退选中旧资产/错架构资产。
fn select_installer_asset<'a>(
    channel: ReleaseChannel,
    platform: &str,
    arch: &str,
    assets: &'a [GhAsset],
) -> Option<&'a GhAsset> {
    let expected = match channel {
        ReleaseChannel::Stable => stable_installer_asset_name(platform, arch)?.to_string(),
        ReleaseChannel::Preview => preview_installer_asset_name(platform, arch)?.to_string(),
    };
    assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected))
}

/// 针对某个 Release 的渠道/平台/架构/版本判定结果（纯逻辑，便于单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseDecision<'a> {
    has_update: bool,
    /// 最新 Release 版本低于当前版本：拒绝降级，且不提供任何资产。
    downgrade: bool,
    /// 正式渠道遇到预发布版本：拒绝自动更新与资产选择。
    prerelease_blocked: bool,
    installer: Option<&'a GhAsset>,
}

fn evaluate_release<'a>(
    channel: ReleaseChannel,
    platform: &str,
    arch: &str,
    current_version: &str,
    latest_version: &str,
    assets: &'a [GhAsset],
) -> ReleaseDecision<'a> {
    let Some(ordering) = compare_semver(current_version, latest_version) else {
        return ReleaseDecision {
            has_update: false,
            downgrade: false,
            prerelease_blocked: false,
            installer: None,
        };
    };
    if channel == ReleaseChannel::Stable && version_is_prerelease(latest_version) {
        return ReleaseDecision {
            has_update: false,
            downgrade: false,
            prerelease_blocked: true,
            installer: None,
        };
    }
    match ordering {
        std::cmp::Ordering::Greater => ReleaseDecision {
            has_update: false,
            downgrade: true,
            prerelease_blocked: false,
            installer: None,
        },
        std::cmp::Ordering::Less => ReleaseDecision {
            has_update: is_newer_version(current_version, latest_version),
            downgrade: false,
            prerelease_blocked: false,
            installer: select_installer_asset(channel, platform, arch, assets),
        },
        std::cmp::Ordering::Equal => ReleaseDecision {
            has_update: false,
            downgrade: false,
            prerelease_blocked: false,
            // 同版本保留匹配渠道的资产元数据（用于手动下载/验证），但 can_auto_update 必须为 false。
            installer: select_installer_asset(channel, platform, arch, assets),
        },
    }
}

fn find_checksums_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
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

fn validate_update_checksums_url(checksums_url: Option<&str>) -> Result<&str, String> {
    match checksums_url.map(str::trim) {
        Some(url) if url.starts_with("https://") => Ok(url),
        Some(url) => Err(format!("更新校验文件地址必须为 HTTPS，拒绝使用: {url}")),
        None => Err("缺少 SHA-256 校验文件地址，拒绝安装未校验的更新包".into()),
    }
}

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

fn asset_name_matches_channel(channel: ReleaseChannel, asset_name: &str) -> bool {
    let expected = match channel {
        ReleaseChannel::Stable => stable_installer_asset_name(host_platform(), host_arch()),
        ReleaseChannel::Preview => preview_installer_asset_name(host_platform(), host_arch()),
    };
    expected.is_some_and(|name| asset_name.eq_ignore_ascii_case(name))
}

/// 检查 GitHub Releases 最新版本。
///
/// 渠道隔离规则（迁移预览期）：
/// - Preview（默认构建）：不访问正式更新源，直接返回明确说明；`can_auto_update=false`。
/// - Stable（显式构建/配置的正式渠道）：只接受正式资产命名、精确匹配当前平台/架构、
///   版本必须高于当前版本；降级 Release、预发布版本、缺少 HTTPS `SHA256SUMS.txt` 的
///   Release 均不提供自动更新（`can_auto_update=false`）。下载后仍强制校验 SHA-256。
pub async fn check_for_update() -> Result<UpdateCheckResult, String> {
    if let Ok(mut guard) = TEST_CHECK_RESULT.lock() {
        if let Some(mock) = guard.take() {
            return mock;
        }
    }
    let channel = current_channel()?;
    if channel != ReleaseChannel::Stable {
        return Err(preview_channel_message(CURRENT_VERSION));
    }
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
    let decision = evaluate_release(
        channel,
        host_platform(),
        host_arch(),
        CURRENT_VERSION,
        &latest_version,
        &release.assets,
    );
    let installer = decision.installer;
    let checksums_url = if decision.downgrade || decision.prerelease_blocked {
        None
    } else {
        find_checksums_asset(&release.assets)
            .map(|a| a.browser_download_url.clone())
            .filter(|u| u.starts_with("https://"))
    };
    let installer_url_https =
        installer.is_some_and(|a| a.browser_download_url.starts_with("https://"));
    let can_auto_update = install_mode == "installed"
        && decision.has_update
        && installer.is_some()
        && checksums_url.is_some()
        && installer_url_https;

    Ok(UpdateCheckResult {
        current_version: CURRENT_VERSION.to_string(),
        latest_version,
        has_update: decision.has_update,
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

/// 下载更新包到临时目录并强制校验 SHA-256；进度通过 `emit` 上报。
pub async fn download_update<F: Fn(UpdateProgressEvent) + Send + Sync>(
    asset_url: &str,
    asset_name: &str,
    checksums_url: Option<&str>,
    emit: F,
) -> Result<String, String> {
    if !asset_url.starts_with("https://") {
        return Err("更新包地址必须为 HTTPS".into());
    }
    let channel = current_channel()?;
    if !asset_name_matches_channel(channel, asset_name) {
        return Err(format!(
            "更新包 {asset_name} 不属于当前 {} 渠道或平台/架构，拒绝下载",
            channel.as_str()
        ));
    }
    let safe_name = Path::new(asset_name)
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

    emit(UpdateProgressEvent::new(
        "downloading",
        0,
        0,
        "正在连接下载服务器…",
    ));
    let client = http_client()?;
    let resp = client.get(asset_url).send().await.map_err(|e| {
        let msg = format!("下载更新包失败: {e}");
        emit(UpdateProgressEvent::new("error", 0, 0, &msg));
        msg
    })?;
    if !resp.status().is_success() {
        let msg = format!("下载更新包失败（HTTP {}）", resp.status());
        emit(UpdateProgressEvent::new("error", 0, 0, &msg));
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
            emit(UpdateProgressEvent::new("error", downloaded, total, &msg));
            msg
        })?;
        hasher.update(&bytes);
        file.write_all(&bytes)
            .await
            .map_err(|e| format!("写入更新包失败: {e}"))?;
        downloaded += bytes.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(120) {
            emit(UpdateProgressEvent::new(
                "downloading",
                downloaded,
                total,
                "正在下载更新包…",
            ));
            last_emit = Instant::now();
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("刷盘更新包失败: {e}"))?;
    drop(file);
    emit(UpdateProgressEvent::new(
        "verifying",
        downloaded,
        total.max(downloaded),
        "正在校验安装包完整性…",
    ));
    let actual_sha = format!("{:x}", hasher.finalize());
    let checksum_result: Result<(), String> = async {
        let sums_url = validate_update_checksums_url(checksums_url)?;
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
        emit(UpdateProgressEvent::new(
            "error",
            downloaded,
            total.max(downloaded),
            &msg,
        ));
        return Err(msg);
    }
    let _ = tokio::fs::remove_file(&final_path).await;
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| format!("落盘更新包失败: {e}"))?;
    emit(UpdateProgressEvent::new(
        "ready",
        downloaded,
        total.max(downloaded),
        "下载完成，即将退出程序并安装更新…",
    ));
    Ok(final_path.to_string_lossy().into_owned())
}

/// 启动已完整下载的安装包（调用方随后退出当前应用）。
pub fn install_downloaded_update(file_path: &str) -> Result<(), String> {
    let target = PathBuf::from(file_path);
    let staging = update_staging_dir();
    let canon_staging =
        std::fs::canonicalize(&staging).map_err(|e| format!("更新目录不可访问: {e}"))?;
    let canon_target =
        std::fs::canonicalize(&target).map_err(|e| format!("更新包不存在或不可访问: {e}"))?;
    if !canon_target.starts_with(&canon_staging) || !canon_target.is_file() {
        return Err("拒绝执行非更新目录中的文件".into());
    }
    let channel = current_channel()?;
    if channel != ReleaseChannel::Stable {
        return Err(preview_channel_message(CURRENT_VERSION));
    }
    #[cfg(windows)]
    {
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
    Ok(())
}

/// 在系统默认浏览器中打开外部 http(s) 链接。
pub fn open_external_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("仅允许打开 http(s) 链接".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .creation_flags(CREATE_NO_WINDOW)
            .raw_arg(build_windows_open_url_command(url))
            .spawn()
            .map_err(|e| format!("打开链接失败: {e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("打开链接失败: {e}"))?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("打开链接失败: {e}"))?;
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn build_windows_open_url_command(url: &str) -> String {
    format!("/d /c start \"\" \"{}\"", url.replace('"', "%22"))
}

#[cfg(windows)]
fn spawn_windows_update_command(cmd_line: &str) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("cmd")
        .creation_flags(CREATE_NO_WINDOW)
        .raw_arg(format!("/d /c {cmd_line}"))
        .spawn()
}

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
    fn sha256sums_parser_and_verify() {
        let sums = "# comment\nABC  other.zip\n*deadbeef  JokerShell-windows-x86_64-setup.exe\n";
        assert!(parse_sha256_for_asset(sums, "JokerShell-windows-x86_64-setup.exe").is_none());
        let hash = "a".repeat(64);
        let sums = format!("{hash} *JokerShell-windows-x86_64-setup.exe\n");
        assert_eq!(
            parse_sha256_for_asset(&sums, "JokerShell-windows-x86_64-setup.exe").as_deref(),
            Some(hash.as_str())
        );
        assert!(verify_update_sha256(&hash, &sums, "JokerShell-windows-x86_64-setup.exe").is_ok());
        assert!(verify_update_sha256(
            &"b".repeat(64),
            &sums,
            "JokerShell-windows-x86_64-setup.exe"
        )
        .is_err());
    }

    #[test]
    fn checksums_url_must_be_https() {
        assert!(validate_update_checksums_url(None).is_err());
        assert!(validate_update_checksums_url(Some("http://example.com/SHA256SUMS.txt")).is_err());
        assert!(validate_update_checksums_url(Some("https://example.com/SHA256SUMS.txt")).is_ok());
    }

    #[test]
    fn windows_update_command_keeps_switch_quotes() {
        let cmd = build_windows_update_command(
            Path::new(r"\\?\C:\Temp\jokershell-update\setup.exe"),
            Some(Path::new(r"\\?\D:\Joker Shell")),
        );
        assert!(cmd.contains(r#"start "" "C:\Temp\jokershell-update\setup.exe""#));
        assert!(cmd.ends_with(r#"/P /UPDATE /R /D=D:\Joker Shell"#));
    }

    #[test]
    fn channel_resolution_is_fail_safe() {
        // Formal (non-prerelease) versions default to Stable so GitHub Release updates work out of the box;
        // prerelease versions (e.g. -preview.1) default to Preview.
        assert_eq!(
            resolve_channel("0.0.4", None, None),
            Ok(ReleaseChannel::Stable)
        );
        assert_eq!(
            resolve_channel("0.0.4", Some("stable"), None),
            Ok(ReleaseChannel::Stable)
        );
        assert_eq!(
            resolve_channel("0.0.4", Some(" stable "), None),
            Ok(ReleaseChannel::Stable)
        );
        assert_eq!(
            resolve_channel("0.0.4-preview.1", None, None),
            Ok(ReleaseChannel::Preview)
        );
        assert_eq!(
            resolve_channel("0.0.4", Some("stable"), Some("preview")),
            Ok(ReleaseChannel::Preview)
        );
        assert_eq!(
            resolve_channel("0.0.4", Some("preview"), Some("stable")),
            Ok(ReleaseChannel::Stable)
        );
        assert!(resolve_channel("0.0.4", None, Some("nightly")).is_err());
        assert!(resolve_channel("0.0.4", Some("bogus"), None).is_err());
        // Preview check/install path must be explicitly disabled with a clear message.
        let msg = preview_channel_message("0.0.4");
        assert!(msg.contains("预览") || msg.contains("测试"));
        assert!(msg.contains("禁用") || msg.contains("已禁用"));
    }

    fn asset(name: &str) -> GhAsset {
        GhAsset {
            name: name.to_string(),
            browser_download_url: format!("https://example.test/{name}"),
            size: 123,
        }
    }

    #[test]
    fn mixed_assets_select_only_matching_channel_platform_arch() {
        let assets = vec![
            asset("JokerShell-native-windows-x86_64-setup.exe"),
            asset("JokerShell-windows-x86_64-setup.exe"),
            asset("JokerShell-windows-arm64-setup.exe"),
            asset("JokerShell-native-windows-arm64-setup.exe"),
            asset("JokerShell-macos-x86_64.dmg"),
        ];
        let stable_x64 = evaluate_release(
            ReleaseChannel::Stable,
            "windows",
            "x86_64",
            "0.1.0",
            "0.2.0",
            &assets,
        );
        assert!(stable_x64.has_update && !stable_x64.downgrade);
        assert_eq!(
            stable_x64.installer.map(|a| a.name.as_str()),
            Some("JokerShell-windows-x86_64-setup.exe")
        );
        let preview_x64 = evaluate_release(
            ReleaseChannel::Preview,
            "windows",
            "x86_64",
            "0.1.0",
            "0.2.0",
            &assets,
        );
        assert_eq!(
            preview_x64.installer.map(|a| a.name.as_str()),
            Some("JokerShell-native-windows-x86_64-setup.exe")
        );
        let stable_arm = evaluate_release(
            ReleaseChannel::Stable,
            "windows",
            "arm64",
            "0.1.0",
            "0.2.0",
            &assets,
        );
        assert_eq!(
            stable_arm.installer.map(|a| a.name.as_str()),
            Some("JokerShell-windows-arm64-setup.exe")
        );
        // Platform/arch without an exact asset selects nothing.
        let stable_linux = evaluate_release(
            ReleaseChannel::Stable,
            "linux",
            "x86_64",
            "0.1.0",
            "0.2.0",
            &assets,
        );
        assert!(stable_linux.has_update);
        assert!(stable_linux.installer.is_none());
    }

    #[test]
    fn old_only_assets_are_never_selected_cross_channel() {
        let production_only = vec![asset("JokerShell-windows-x86_64-setup.exe")];
        let preview = evaluate_release(
            ReleaseChannel::Preview,
            "windows",
            "x86_64",
            "0.1.0",
            "0.2.0",
            &production_only,
        );
        assert!(preview.installer.is_none());
        assert!(select_installer_asset(
            ReleaseChannel::Preview,
            "windows",
            "x86_64",
            &production_only
        )
        .is_none());

        let native_only = vec![asset("JokerShell-native-windows-x86_64-setup.exe")];
        let stable = evaluate_release(
            ReleaseChannel::Stable,
            "windows",
            "x86_64",
            "0.1.0",
            "0.2.0",
            &native_only,
        );
        assert!(stable.installer.is_none());
        assert!(
            select_installer_asset(ReleaseChannel::Stable, "windows", "x86_64", &native_only)
                .is_none()
        );
    }

    #[test]
    fn architecture_mismatch_and_legacy_aliases_are_rejected() {
        let weird = vec![
            asset("JokerShell-windows-x64-setup.exe"),
            asset("JokerShell-windows-aarch64-setup.exe"),
            asset("JokerShell-linux-amd64.deb"),
            asset("JokerShell-macos-x64.dmg"),
        ];
        for (platform, arch) in [
            ("windows", "x86_64"),
            ("windows", "arm64"),
            ("linux", "x86_64"),
            ("linux", "arm64"),
            ("macos", "x86_64"),
            ("macos", "arm64"),
        ] {
            assert!(
                select_installer_asset(ReleaseChannel::Stable, platform, arch, &weird).is_none(),
                "unexpected match for {platform}/{arch}"
            );
        }
        // Wrong architecture only.
        let arm_only = vec![asset("JokerShell-windows-arm64-setup.exe")];
        assert!(
            select_installer_asset(ReleaseChannel::Stable, "windows", "x86_64", &arm_only)
                .is_none()
        );
    }

    #[test]
    fn version_rollback_and_prerelease_are_not_offered() {
        let assets = vec![
            asset("JokerShell-windows-x86_64-setup.exe"),
            asset("JokerShell-native-windows-x86_64-setup.exe"),
        ];
        // Latest release older than current: downgrade must be refused, no asset/auto-update.
        let downgrade = evaluate_release(
            ReleaseChannel::Stable,
            "windows",
            "x86_64",
            "0.3.0",
            "0.2.9",
            &assets,
        );
        assert!(downgrade.downgrade);
        assert!(!downgrade.has_update);
        assert!(downgrade.installer.is_none());
        // Same version is not an update (asset metadata may remain for manual download).
        let same = evaluate_release(
            ReleaseChannel::Stable,
            "windows",
            "x86_64",
            "0.3.0",
            "0.3.0",
            &assets,
        );
        assert!(!same.has_update && !same.downgrade);
        // Stable channel must not offer a prerelease version.
        let stable_pre = evaluate_release(
            ReleaseChannel::Stable,
            "windows",
            "x86_64",
            "0.3.0",
            "0.4.0-beta.1",
            &assets,
        );
        assert!(stable_pre.prerelease_blocked);
        assert!(!stable_pre.has_update);
        assert!(stable_pre.installer.is_none());
        // Preview channel can evaluate its own native prerelease asset.
        let preview_pre = evaluate_release(
            ReleaseChannel::Preview,
            "windows",
            "x86_64",
            "0.3.0",
            "0.4.0-preview.1",
            &assets,
        );
        assert!(preview_pre.has_update);
        assert_eq!(
            preview_pre.installer.map(|a| a.name.as_str()),
            Some("JokerShell-native-windows-x86_64-setup.exe")
        );
        // Unparseable version fails closed.
        let invalid = evaluate_release(
            ReleaseChannel::Stable,
            "windows",
            "x86_64",
            "0.3.0",
            "not-a-version",
            &assets,
        );
        assert!(!invalid.has_update && invalid.installer.is_none());
    }

    #[test]
    fn download_asset_name_must_match_channel_and_host() {
        let stable = stable_installer_asset_name(host_platform(), host_arch()).unwrap();
        let preview = preview_installer_asset_name(host_platform(), host_arch()).unwrap();
        assert!(asset_name_matches_channel(ReleaseChannel::Stable, stable));
        assert!(!asset_name_matches_channel(ReleaseChannel::Stable, preview));
        assert!(asset_name_matches_channel(ReleaseChannel::Preview, preview));
        assert!(!asset_name_matches_channel(ReleaseChannel::Preview, stable));
        assert!(!asset_name_matches_channel(
            ReleaseChannel::Stable,
            "JokerShell.exe"
        ));
    }

    #[test]
    fn install_rejects_file_outside_staging() {
        let target = std::env::temp_dir().join("joker-not-staged.exe");
        let _ = std::fs::write(&target, b"x");
        let err = install_downloaded_update(&target.to_string_lossy()).unwrap_err();
        let _ = std::fs::remove_file(&target);
        assert!(
            err.contains("拒绝执行")
                || err.contains("更新包不存在")
                || err.contains("更新目录不可访问")
        );
    }
}
