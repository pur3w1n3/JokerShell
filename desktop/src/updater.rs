//! 在线更新（GitHub Releases）：检查最新版本、流式下载 + SHA-256 校验、
//! 启动已下载的安装包并退出当前进程。逻辑与旧版 `app/src/updater.rs` 对齐，
//! 去掉 Tauri 依赖，由原生桌面 UI 事件泵驱动进度显示。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// 更新请求允许的最大重定向次数与允许的 GitHub 域名。
const MAX_UPDATE_REDIRECTS: usize = 10;
/// 更新包下载大小上限（512 MiB）：防止磁盘/代理资源耗尽。
const MAX_UPDATE_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
/// 当前进程私有更新暂存目录（随机名；Unix 下 0700）。
static UPDATE_STAGING_DIR: OnceLock<PathBuf> = OnceLock::new();
/// 下载并校验通过的更新包记录：(规范化最终路径, 资产名, SHA-256)。
static VERIFIED_DOWNLOAD: Mutex<Option<(PathBuf, String, String)>> = Mutex::new(None);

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

fn update_url_host_allowed(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "api.github.com"
        || host == "github.com"
        || (host.ends_with(".githubusercontent.com")
            && host.len() > ".githubusercontent.com".len())
}

fn validate_update_url(raw: &str, label: &str) -> Result<reqwest::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(format!("{label}无效，拒绝使用: {raw:?}"));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|e| format!("{label}无效（{e}），拒绝使用: {raw}"))?;
    if url.scheme() != "https" {
        return Err(format!("{label}必须为 HTTPS，拒绝使用: {raw}"));
    }
    if !matches!(url.port(), None | Some(443)) {
        return Err(format!("{label}端口不受信任，拒绝使用: {raw}"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{label}不能包含凭据，拒绝使用: {raw}"));
    }
    let Some(host) = url.host_str() else {
        return Err(format!("{label}缺少主机名，拒绝使用: {raw}"));
    };
    if !update_url_host_allowed(host) {
        return Err(format!(
            "{label}主机不在允许的 GitHub 域名内，拒绝使用: {raw}"
        ));
    }
    Ok(url)
}

fn http_client() -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("JokerShell/{CURRENT_VERSION}"))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() > MAX_UPDATE_REDIRECTS {
                return attempt.error("更新请求重定向次数过多");
            }
            let url = attempt.url();
            if url.scheme() != "https" {
                return attempt.error("更新请求拒绝非 HTTPS 重定向");
            }
            if !url
                .host_str()
                .is_some_and(update_url_host_allowed)
            {
                return attempt.error("更新请求拒绝重定向到非 GitHub 域名");
            }
            attempt.follow()
        }));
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

fn validate_update_checksums_url(checksums_url: Option<&str>) -> Result<reqwest::Url, String> {
    match checksums_url.map(str::trim) {
        Some(url) if !url.is_empty() => validate_update_url(url, "更新校验文件地址"),
        Some(_) => Err("更新校验文件地址为空，拒绝安装未校验的更新包".into()),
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

fn random_u64_token() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.write_u128(nanos);
    hasher.finish()
}

fn create_private_update_staging_dir() -> Result<PathBuf, String> {
    let temp = std::env::temp_dir();
    for _ in 0..8 {
        let name = format!(
            "jokershell-update-{}-{:016x}{:016x}",
            std::process::id(),
            random_u64_token(),
            random_u64_token()
        );
        let dir = temp.join(name);
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "创建更新临时目录失败 ({}): {e}",
                    dir.display()
                ))
            }
        }
    }
    Err("创建更新临时目录失败：无法生成唯一目录".into())
}

fn update_staging_dir() -> Result<PathBuf, String> {
    if let Some(dir) = UPDATE_STAGING_DIR.get() {
        return Ok(dir.clone());
    }
    let created = create_private_update_staging_dir()?;
    match UPDATE_STAGING_DIR.set(created.clone()) {
        Ok(()) => Ok(created),
        Err(_) => {
            let _ = std::fs::remove_dir(&created);
            UPDATE_STAGING_DIR
                .get()
                .cloned()
                .ok_or_else(|| "更新临时目录初始化失败".to_string())
        }
    }
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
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
            .filter(|u| validate_update_url(u, "更新校验文件地址").is_ok())
    };
    let installer_url_ok = installer.is_some_and(|a| {
        validate_update_url(&a.browser_download_url, "更新包地址").is_ok()
    });
    let can_auto_update = install_mode == "installed"
        && decision.has_update
        && installer.is_some()
        && checksums_url.is_some()
        && installer_url_ok;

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
    let asset_url = validate_update_url(asset_url, "更新包地址")?;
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
    let dir = update_staging_dir()?;
    let part_path = dir.join(format!("{safe_name}.part"));
    let final_path = dir.join(safe_name);
    let _ = tokio::fs::remove_file(&part_path).await;

    emit(UpdateProgressEvent::new(
        "downloading",
        0,
        0,
        "正在连接下载服务器…",
    ));

    let mut downloaded: u64 = 0;
    let mut total: u64 = 0;
    let verify_result: Result<String, String> = async {
        let client = http_client()?;
        let resp = client
            .get(asset_url.clone())
            .send()
            .await
            .map_err(|e| format!("下载更新包失败: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载更新包失败（HTTP {}）", resp.status()));
        }
        total = resp.content_length().unwrap_or(0);
        if total > MAX_UPDATE_DOWNLOAD_BYTES {
            return Err(format!(
                "更新包大小（{total} 字节）超过最大允许值（{MAX_UPDATE_DOWNLOAD_BYTES} 字节），已拒绝下载"
            ));
        }
        let mut file = {
            let mut opts = tokio::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(&part_path)
                .await
                .map_err(|e| format!("创建临时安装包失败: {e}"))?
        };
        let mut hasher = Sha256::new();
        let mut last_emit = Instant::now();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| format!("下载流中断: {e}"))?;
            let next_downloaded = downloaded.saturating_add(bytes.len() as u64);
            if next_downloaded > MAX_UPDATE_DOWNLOAD_BYTES {
                return Err(format!(
                    "更新包超过最大允许大小（{MAX_UPDATE_DOWNLOAD_BYTES} 字节），已中止下载"
                ));
            }
            hasher.update(&bytes);
            file.write_all(&bytes)
                .await
                .map_err(|e| format!("写入更新包失败: {e}"))?;
            downloaded = next_downloaded;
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
        file.sync_all()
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
        verify_update_sha256(&actual_sha, &sums_text, safe_name)?;
        Ok(actual_sha)
    }
    .await;

    let actual_sha = match verify_result {
        Ok(sha) => sha,
        Err(msg) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            emit(UpdateProgressEvent::new(
                "error",
                downloaded,
                total.max(downloaded),
                &msg,
            ));
            return Err(msg);
        }
    };

    let _ = tokio::fs::remove_file(&final_path).await;
    if let Err(e) = tokio::fs::rename(&part_path, &final_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        let msg = format!("落盘更新包失败: {e}");
        emit(UpdateProgressEvent::new(
            "error",
            downloaded,
            total.max(downloaded),
            &msg,
        ));
        return Err(msg);
    }
    let canon_final = match tokio::fs::canonicalize(&final_path).await {
        Ok(path) => path,
        Err(e) => {
            let _ = tokio::fs::remove_file(&final_path).await;
            let msg = format!("落盘更新包失败: {e}");
            emit(UpdateProgressEvent::new(
                "error",
                downloaded,
                total.max(downloaded),
                &msg,
            ));
            return Err(msg);
        }
    };
    let record_result = match VERIFIED_DOWNLOAD.lock() {
        Ok(mut guard) => {
            *guard = Some((
                canon_final,
                safe_name.to_string(),
                actual_sha.to_ascii_lowercase(),
            ));
            Ok(())
        }
        Err(_) => Err("记录更新包校验结果失败".to_string()),
    };
    if let Err(msg) = record_result {
        let _ = tokio::fs::remove_file(&final_path).await;
        emit(UpdateProgressEvent::new(
            "error",
            downloaded,
            total.max(downloaded),
            &msg,
        ));
        return Err(msg);
    }
    emit(UpdateProgressEvent::new(
        "ready",
        downloaded,
        total.max(downloaded),
        "下载完成，即将退出程序并安装更新…",
    ));
    Ok(final_path.to_string_lossy().into_owned())
}

/// 仅清除指向该更新包的校验记录（清理失败或校验拒绝后不得留下可复用的旧记录）。
fn clear_verified_download(path: &Path) {
    if let Ok(mut guard) = VERIFIED_DOWNLOAD.lock() {
        let matches = guard
            .as_ref()
            .is_some_and(|(verified_path, _, _)| verified_path == path);
        if matches {
            *guard = None;
        }
    }
}

/// 拒绝并尽力删除更新包；即使删除失败也必须清除校验记录，避免留下无效/陈旧状态。
fn reject_verified_download(path: &Path) {
    let _ = std::fs::remove_file(path);
    clear_verified_download(path);
}

/// 启动已完整下载的安装包。Windows 上安装程序会继承 `JOKERSHELL_WAIT_PID`，
/// 在 PID 退出前只等待不强制安装/结束进程，因此调用方仍需走正常的退出流程。
pub fn install_downloaded_update(file_path: &str) -> Result<(), String> {
    let channel = current_channel()?;
    let install_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    install_downloaded_update_with(
        file_path,
        channel,
        install_dir.as_deref(),
        launch_downloaded_installer,
    )
}

/// 可测试的安装流程核心：只有启动安装程序成功后才消费 `VERIFIED_DOWNLOAD`；
/// 启动失败时保留校验记录，允许用户重试而无需重新下载。
fn install_downloaded_update_with<F>(
    file_path: &str,
    channel: ReleaseChannel,
    install_dir: Option<&Path>,
    spawn_installer: F,
) -> Result<(), String>
where
    F: FnOnce(&Path, Option<&Path>) -> Result<(), String>,
{
    let target = PathBuf::from(file_path);
    let staging = update_staging_dir()?;
    let canon_staging =
        std::fs::canonicalize(&staging).map_err(|e| format!("更新目录不可访问: {e}"))?;
    let canon_target =
        std::fs::canonicalize(&target).map_err(|e| format!("更新包不存在或不可访问: {e}"))?;
    if !canon_target.starts_with(&canon_staging)
        || canon_target.parent() != Some(canon_staging.as_path())
        || !canon_target.is_file()
    {
        return Err("拒绝执行非更新目录中的文件".into());
    }
    let link_meta = std::fs::symlink_metadata(&target)
        .map_err(|e| format!("更新包不存在或不可访问: {e}"))?;
    if !link_meta.file_type().is_file() {
        return Err("拒绝执行非普通文件的更新包".into());
    }
    if channel != ReleaseChannel::Stable {
        return Err(preview_channel_message(CURRENT_VERSION));
    }
    let Some(file_name) = canon_target.file_name().and_then(|n| n.to_str()) else {
        return Err("非法更新包文件名".into());
    };
    if !asset_name_matches_channel(channel, file_name) {
        reject_verified_download(&canon_target);
        return Err(format!(
            "更新包 {file_name} 不属于当前 {} 渠道或平台/架构，拒绝安装",
            channel.as_str()
        ));
    }
    let expected_sha = {
        let guard = VERIFIED_DOWNLOAD
            .lock()
            .map_err(|_| "读取更新包校验记录失败".to_string())?;
        match guard.as_ref() {
            Some((path, name, sha))
                if path == &canon_target && name.eq_ignore_ascii_case(file_name) =>
            {
                sha.clone()
            }
            _ => {
                return Err("未找到该更新包的 SHA-256 校验记录，拒绝安装".into());
            }
        }
    };
    let actual_sha = sha256_file_hex(&canon_target).map_err(|e| format!("校验更新包失败: {e}"))?;
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        reject_verified_download(&canon_target);
        return Err("更新包 SHA-256 与下载校验记录不一致，已删除并拒绝安装".into());
    }
    spawn_installer(&canon_target, install_dir)?;
    clear_verified_download(&canon_target);
    Ok(())
}

#[cfg(windows)]
fn launch_downloaded_installer(target: &Path, install_dir: Option<&Path>) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut cmd = std::process::Command::new(target);
    // NSIS 要求 `/D=` 必须是最后一个参数且完全不能加引号（即使路径含空格）。
    // 使用 raw_arg 追加原始命令行片段；std 只负责给可执行文件路径加引号。
    cmd.raw_arg(windows_installer_raw_args(install_dir));
    // 让安装程序等待当前应用 PID 自然退出后再落盘；用户取消退出时安装程序超时中止。
    cmd.env("JOKERSHELL_WAIT_PID", std::process::id().to_string());
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    cmd.spawn()
        .map(|_child| ())
        .map_err(|e| format!("启动安装程序失败: {e}"))
}

#[cfg(target_os = "macos")]
fn launch_downloaded_installer(target: &Path, _install_dir: Option<&Path>) -> Result<(), String> {
    std::process::Command::new("open")
        .arg(target)
        .spawn()
        .map(|_child| ())
        .map_err(|e| format!("打开安装包失败: {e}"))
}

#[cfg(target_os = "linux")]
fn launch_downloaded_installer(target: &Path, _install_dir: Option<&Path>) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(target)
        .spawn()
        .map(|_child| ())
        .map_err(|e| format!("打开安装包失败: {e}"))
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn launch_downloaded_installer(_target: &Path, _install_dir: Option<&Path>) -> Result<(), String> {
    Err("当前平台不支持自动安装更新".into())
}

fn validate_external_url(url: &str) -> Result<reqwest::Url, String> {
    if url.is_empty() || url.chars().any(char::is_control) {
        return Err("链接为空或包含控制字符".into());
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("链接无效: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("仅允许打开 http(s) 链接".into());
    }
    if parsed.host_str().map_or(true, str::is_empty) {
        return Err("链接缺少主机名".into());
    }
    Ok(parsed)
}

/// 在系统默认浏览器中打开外部 http(s) 链接。
pub fn open_external_url(url: &str) -> Result<(), String> {
    let parsed = validate_external_url(url)?;
    let url = parsed.as_str();
    #[cfg(windows)]
    {
        open_url_windows(url)?;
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

#[cfg(windows)]
fn open_url_windows(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let operation = wide_null("open");
    let file = wide_null(url);
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if result > 32 {
        Ok(())
    } else {
        Err(format!("打开链接失败（ShellExecuteW 返回 {result}）"))
    }
}

#[cfg(any(windows, test))]
fn is_windows_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if path.starts_with(r"\\") || path.starts_with("//") {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

#[cfg(any(windows, test))]
fn windows_update_install_dir_arg(install_dir: &Path) -> Option<String> {
    let raw = install_dir.to_string_lossy();
    let dir = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    if dir.is_empty()
        || dir.chars().any(|c| c.is_control() || c == '"')
        || !is_windows_absolute_path(dir)
    {
        return None;
    }
    Some(format!("/D={dir}"))
}

/// 传给 Windows `CommandExt::raw_arg` 的原始参数串：
/// `/P /UPDATE /R` 之后的原样 `/D=...` 必须位于末尾且绝不能带引号。
#[cfg(any(windows, test))]
fn windows_installer_raw_args(install_dir: Option<&Path>) -> String {
    let mut raw = String::from("/P /UPDATE /R");
    if let Some(dir_arg) = install_dir.and_then(windows_update_install_dir_arg) {
        raw.push(' ');
        raw.push_str(&dir_arg);
    }
    raw
}

/// 构造与实际 `Command::new(installer).raw_arg(raw_args)` 等价的 Windows 命令行，
/// 供单元测试断言含空格安装目录不会被引号包裹。
#[cfg(test)]
fn windows_installer_command_line(installer: &Path, install_dir: Option<&Path>) -> String {
    format!(
        "\"{}\" {}",
        installer.to_string_lossy(),
        windows_installer_raw_args(install_dir)
    )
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
    fn checksums_url_must_be_https_and_github_host() {
        assert!(validate_update_checksums_url(None).is_err());
        assert!(validate_update_checksums_url(Some("http://github.com/SHA256SUMS.txt")).is_err());
        assert!(
            validate_update_checksums_url(Some("https://example.com/SHA256SUMS.txt")).is_err()
        );
        assert!(validate_update_checksums_url(Some(
            "https://github.com/pur3w1n3/JokerShell/releases/download/v1/SHA256SUMS.txt"
        ))
        .is_ok());
        assert!(validate_update_checksums_url(Some(
            "https://objects.githubusercontent.com/github-production-release-asset/x"
        ))
        .is_ok());
        assert!(validate_update_checksums_url(Some(
            "https://evilgithubusercontent.com/x"
        ))
        .is_err());
        assert!(validate_update_checksums_url(Some(
            "https://github.com:8443/x"
        ))
        .is_err());
    }

    #[test]
    fn update_url_validation_blocks_downgrade_and_control_chars() {
        assert!(validate_update_url("https://api.github.com/repos/a/b/releases/latest", "API")
            .is_ok());
        assert!(validate_update_url("http://github.com/a/b", "x").is_err());
        assert!(validate_update_url("https://github.com/a\nb", "x").is_err());
        assert!(validate_update_url("https://user:pass@github.com/a", "x").is_err());
        assert!(validate_update_url("https://sub.github.com/a", "x").is_err());
    }

    #[test]
    fn external_url_validation_rejects_non_http_and_control_chars() {
        assert!(validate_external_url("https://example.com/p?q=1").is_ok());
        assert!(validate_external_url("http://example.com").is_ok());
        assert!(validate_external_url("javascript:alert(1)").is_err());
        assert!(validate_external_url("file:///C:/Windows/System32/cmd.exe").is_err());
        assert!(validate_external_url("https://example.com/\r\ncmd").is_err());
        assert!(validate_external_url("").is_err());
    }

    #[test]
    fn windows_installer_dir_arg_is_last_and_rejects_unsafe_values() {
        assert_eq!(
            windows_update_install_dir_arg(Path::new(r"\\?\C:\Program Files\Joker Shell")),
            Some(r"/D=C:\Program Files\Joker Shell".to_string())
        );
        assert_eq!(
            windows_update_install_dir_arg(Path::new(r"D:\Joker Shell")),
            Some(r"/D=D:\Joker Shell".to_string())
        );
        assert_eq!(
            windows_update_install_dir_arg(Path::new(r"relative\dir")),
            None
        );
        assert_eq!(
            windows_update_install_dir_arg(Path::new(r#"C:\bad"quoted"#)),
            None
        );
    }

    #[test]
    fn windows_installer_command_line_keeps_unquoted_d_last() {
        let installer = Path::new(r"C:\Users\me\AppData\Local\Temp\update\JokerShell-windows-x86_64-setup.exe");
        let dir = Path::new(r"\\?\C:\Program Files\Joker Shell");
        let line = windows_installer_command_line(installer, Some(dir));
        assert_eq!(
            line,
            "\"C:\\Users\\me\\AppData\\Local\\Temp\\update\\JokerShell-windows-x86_64-setup.exe\" /P /UPDATE /R /D=C:\\Program Files\\Joker Shell"
        );
        assert!(line.ends_with("/D=C:\\Program Files\\Joker Shell"));
        assert!(!line.contains("\"/D="));
        assert_eq!(
            windows_installer_raw_args(Some(dir)),
            "/P /UPDATE /R /D=C:\\Program Files\\Joker Shell"
        );
        assert_eq!(windows_installer_raw_args(None), "/P /UPDATE /R");
        // 相对路径/含引号路径不生成 /D，避免破坏 NSIS 命令行。
        assert_eq!(
            windows_installer_raw_args(Some(Path::new(r"relative\dir"))),
            "/P /UPDATE /R"
        );
        assert_eq!(
            windows_installer_raw_args(Some(Path::new(r#"C:\bad"dir"#))),
            "/P /UPDATE /R"
        );
    }

    #[test]
    fn verified_download_survives_spawn_failure_and_clears_after_success() {
        let name = stable_installer_asset_name(host_platform(), host_arch())
            .expect("stable installer asset name for host")
            .to_string();
        let dir = update_staging_dir().unwrap();
        let target = dir.join(&name);
        let _ = std::fs::remove_file(&target);
        std::fs::write(&target, b"update-binary-fixture").unwrap();
        let sha = sha256_file_hex(&target).unwrap();
        let canon = std::fs::canonicalize(&target).unwrap();
        *VERIFIED_DOWNLOAD.lock().unwrap() = Some((canon.clone(), name.clone(), sha.clone()));
        let install_dir = Path::new(r"C:\Program Files\Joker Shell");

        let mut attempts = 0usize;
        let err = install_downloaded_update_with(
            &target.to_string_lossy(),
            ReleaseChannel::Stable,
            Some(install_dir),
            |path, received_install_dir| {
                attempts += 1;
                assert_eq!(path, canon.as_path());
                assert_eq!(received_install_dir, Some(install_dir));
                Err("simulated spawn failure".to_string())
            },
        )
        .unwrap_err();
        assert!(err.contains("simulated spawn failure"));
        assert_eq!(attempts, 1);
        {
            let guard = VERIFIED_DOWNLOAD.lock().unwrap();
            let (path, recorded_name, recorded_sha) =
                guard.as_ref().expect("verified record must remain after spawn failure");
            assert_eq!(path, &canon);
            assert_eq!(recorded_name, &name);
            assert_eq!(recorded_sha, &sha);
        }

        // 同一文件可直接重试，启动成功后才消费校验记录。
        install_downloaded_update_with(
            &target.to_string_lossy(),
            ReleaseChannel::Stable,
            Some(install_dir),
            |path, received_install_dir| {
                assert_eq!(path, canon.as_path());
                assert_eq!(received_install_dir, Some(install_dir));
                Ok(())
            },
        )
        .unwrap();
        assert!(VERIFIED_DOWNLOAD.lock().unwrap().is_none());

        // 校验失败时必须清除旧记录，不得留下可复用状态。
        std::fs::write(&target, b"tampered-update-binary").unwrap();
        let canon_tampered = std::fs::canonicalize(&target).unwrap();
        *VERIFIED_DOWNLOAD.lock().unwrap() =
            Some((canon_tampered, name.clone(), "0".repeat(64)));
        let err = install_downloaded_update_with(
            &target.to_string_lossy(),
            ReleaseChannel::Stable,
            Some(install_dir),
            |_, _| panic!("tampered update must never be spawned"),
        )
        .unwrap_err();
        assert!(err.contains("SHA-256"));
        assert!(VERIFIED_DOWNLOAD.lock().unwrap().is_none());
        let _ = std::fs::remove_file(&target);

        // 删除文件本身失败时也必须清除记录的校验状态，避免残留可复用记录。
        let missing = dir.join("already-removed-update.bin");
        let _ = std::fs::remove_file(&missing);
        assert!(std::fs::remove_file(&missing).is_err());
        *VERIFIED_DOWNLOAD.lock().unwrap() =
            Some((missing.clone(), name.clone(), "0".repeat(64)));
        reject_verified_download(&missing);
        assert!(VERIFIED_DOWNLOAD.lock().unwrap().is_none());
    }

    #[test]
    fn staging_dir_is_private_and_unique() {
        let dir = create_private_update_staging_dir().unwrap();
        let second = create_private_update_staging_dir().unwrap();
        assert_ne!(dir, second);
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&second);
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
