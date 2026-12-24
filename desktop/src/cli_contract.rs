//! 原生桌面 CLI 契约（纯函数模块，无 UI / 无外部依赖）。
//!
//! 目的：在启动 Slint / Winit 窗口之前，为自动化与截图入口提供可单测的参数解析、
//! 严格模式校验与稳定退出码；同时显式识别旧版启动/运维参数，避免继续以
//! `unknown argument` 笼统失败或静默回退首页。
//!
//! 接线（由 `desktop/src/main.rs` 后续完成）：
//! 1. `mod cli_contract;`
//! 2. 用 [`parse_args`] 替换现有 `parse_args()`；解析失败打印 `CLI_ERROR [<code_str>] <msg>`
//!    并返回 [`CliError::exit_code`]（Usage=2）。
//! 3. 在 `--help` / `--list-views` 之后、创建窗口/Backend 之前调用
//!    [`validate_contract`]，传入 `VIEWS` 与背景预设 id 列表；`Err(e)` 打印并以其码退出。
//!    兼容模式保留原有 warning + 回退首页行为；`--strict` 下未知视图/主题、缺失
//!    偏好输入文件、缺失截图父目录直接失败（退出码 3），不再静默成功。
//! 4. 截图回调中若 `save_snapshot` 失败，用 [`screenshot_failure_exit`] 决定退出码
//!    （严格模式 4，旧兼容模式 0 仅保留给显式非严格调试）；保存成功后调用
//!    [`validate_screenshot_output`] 校验 PNG 签名、IHDR 尺寸与新鲜度。
//! 5. `--mcp-allow` 解析到 [`ParsedArgs::mcp_allow`]（逗号分隔已校验项），
//!    `--local` 解析到 [`ParsedArgs::local_only`]；`--smoke` / `--verify` /
//!    `--ssh-connect` 被显式识别为尚未迁移的旧运维入口，返回退出码 5 与替代提示。
//!
//! 退出码契约：
//! - 0：成功；
//! - 1：既有运行期错误（保留）；
//! - 2：参数用法错误（[`CliErrorCode::Usage`]）；
//! - 3：严格契约校验失败（未知视图/主题、缺失输入文件、缺失截图目录等）；
//! - 4：严格模式截图保存或校验失败；
//! - 5：旧版运维入口在原生桌面尚未提供。

#![allow(dead_code)]

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const EXIT_OK: i32 = 0;
pub const EXIT_RUNTIME: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_STRICT_CONTRACT: i32 = 3;
pub const EXIT_SCREENSHOT_FAILED: i32 = 4;
pub const EXIT_LEGACY_OPS_UNAVAILABLE: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliErrorCode {
    Usage,
    UnknownView,
    UnknownTheme,
    MissingInputFile,
    ScreenshotDirMissing,
    ScreenshotPathInvalid,
    ScreenshotFailed,
    LegacyOpsUnavailable,
}

impl CliErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            CliErrorCode::Usage => "CLI_USAGE",
            CliErrorCode::UnknownView => "CLI_UNKNOWN_VIEW",
            CliErrorCode::UnknownTheme => "CLI_UNKNOWN_THEME",
            CliErrorCode::MissingInputFile => "CLI_MISSING_INPUT_FILE",
            CliErrorCode::ScreenshotDirMissing => "CLI_SCREENSHOT_DIR_MISSING",
            CliErrorCode::ScreenshotPathInvalid => "CLI_SCREENSHOT_PATH_INVALID",
            CliErrorCode::ScreenshotFailed => "CLI_SCREENSHOT_FAILED",
            CliErrorCode::LegacyOpsUnavailable => "CLI_LEGACY_OPS_UNAVAILABLE",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            CliErrorCode::Usage => EXIT_USAGE,
            CliErrorCode::ScreenshotFailed => EXIT_SCREENSHOT_FAILED,
            CliErrorCode::LegacyOpsUnavailable => EXIT_LEGACY_OPS_UNAVAILABLE,
            CliErrorCode::UnknownView
            | CliErrorCode::UnknownTheme
            | CliErrorCode::MissingInputFile
            | CliErrorCode::ScreenshotDirMissing
            | CliErrorCode::ScreenshotPathInvalid => EXIT_STRICT_CONTRACT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub code: CliErrorCode,
    pub message: String,
}

impl CliError {
    pub fn new(code: CliErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn exit_code(&self) -> i32 {
        self.code.exit_code()
    }

    pub fn format_line(&self) -> String {
        format!("CLI_ERROR [{}] {}", self.code.as_str(), self.message)
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CLI_ERROR [{}] {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for CliError {}

/// 解析后的原生桌面启动参数（与 `main.rs` 现有字段一一对应，并补齐旧版入口）。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedArgs {
    pub view: Option<String>,
    pub size: Option<(u32, u32)>,
    pub scale: Option<f32>,
    pub screenshot: Option<String>,
    pub theme: Option<String>,
    pub delay_ms: u64,
    pub list_views: bool,
    pub help: bool,
    pub version: bool,
    pub selftest: bool,
    pub data_dir: Option<String>,
    pub seed_demo: bool,
    pub fresh: bool,
    pub import_preferences: Option<String>,
    /// 显式指定的旧版数据目录（传给 `ServiceOptions::legacy_data_dir`）。
    pub legacy_data_dir: Option<String>,
    pub gfx_test_frame: bool,
    pub detach_preview: bool,
    pub mcp_server: bool,
    /// `--mcp-allow` 的逗号分隔授权项（已校验、按传入顺序展开）。
    pub mcp_allow: Vec<String>,
    /// 旧版 `--local`：强制本地模式启动。
    pub local_only: bool,
    /// 旧版运维入口（尚未迁移，显式报 `LegacyOpsUnavailable`）。
    pub smoke: bool,
    pub verify: bool,
    pub ssh_connect: bool,
    /// 严格自动化/截图契约模式。
    pub strict: bool,
}

impl Default for ParsedArgs {
    fn default() -> Self {
        Self {
            view: None,
            size: None,
            scale: None,
            screenshot: None,
            theme: None,
            delay_ms: 450,
            list_views: false,
            help: false,
            version: false,
            selftest: false,
            data_dir: None,
            seed_demo: false,
            fresh: false,
            import_preferences: None,
            legacy_data_dir: None,
            gfx_test_frame: false,
            detach_preview: false,
            mcp_server: false,
            mcp_allow: Vec::new(),
            local_only: false,
            smoke: false,
            verify: false,
            ssh_connect: false,
            strict: false,
        }
    }
}

fn usage(message: impl Into<String>) -> CliError {
    CliError::new(CliErrorCode::Usage, message)
}

fn non_empty_value(flag: &str, value: Option<String>) -> Result<String, CliError> {
    match value {
        Some(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(usage(format!("{flag} 需要非空取值"))),
    }
}

fn parse_size(raw: &str) -> Result<(u32, u32), CliError> {
    let (w, h) = raw
        .split_once('x')
        .or_else(|| raw.split_once('X'))
        .ok_or_else(|| usage(format!("invalid --size '{raw}', expected WxH")))?;
    let w: u32 = w
        .parse()
        .map_err(|_| usage(format!("invalid width in '{raw}'")))?;
    let h: u32 = h
        .parse()
        .map_err(|_| usage(format!("invalid height in '{raw}'")))?;
    Ok((w.max(960), h.max(600)))
}

/// 校验并展开 `--mcp-allow` 取值（语法与旧版 `app/src/mcp_grants.rs` 一致）。
pub fn parse_mcp_allow_values(raw_values: &[String]) -> Result<Vec<String>, CliError> {
    let mut out = Vec::new();
    for value in raw_values {
        if value.trim().is_empty() {
            return Err(usage(
                "--mcp-allow 缺少取值（read / write / dangerous / local-fs / tool:<名称> / tag:<分组> / group:<分组> / host:<IP或别名>）",
            ));
        }
        let before = out.len();
        for item in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let lower = item.to_ascii_lowercase();
            let ok = match lower.as_str() {
                "read" | "readonly" | "read-only" | "write" | "dangerous" | "danger" | "all"
                | "*" | "local-fs" | "local_fs" | "fs:local" => true,
                _ if lower.starts_with("tool:") => !item[5..].trim().is_empty(),
                _ if lower.starts_with("tag:") => !item[4..].trim().is_empty(),
                _ if lower.starts_with("group:") => !item[6..].trim().is_empty(),
                _ if lower.starts_with("host:")
                    || lower.starts_with("ip:")
                    || lower.starts_with("alias:")
                    || lower.starts_with("name:") =>
                {
                    item.find(':')
                        .map(|i| !item[i + 1..].trim().is_empty())
                        .unwrap_or(false)
                }
                _ => false,
            };
            if !ok {
                return Err(usage(format!(
                    "无效的 --mcp-allow 授权项 {item:?}（支持 read / write / dangerous / local-fs / tool:<名称> / tag:<分组> / group:<分组> / host:<IP或别名>）"
                )));
            }
            out.push(item.to_string());
        }
        if out.len() == before {
            return Err(usage("--mcp-allow 缺少有效授权项"));
        }
    }
    Ok(out)
}

/// 纯函数解析命令行参数（不含程序名）。
pub fn parse_args(args: &[String]) -> Result<ParsedArgs, CliError> {
    let mut out = ParsedArgs::default();
    let mut mcp_allow_raw: Vec<String> = Vec::new();
    let mut it = args.iter().cloned();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--help" | "-h" => out.help = true,
            "--version" | "-V" => out.version = true,
            "--list-views" => out.list_views = true,
            "--detach-preview" => out.detach_preview = true,
            "--selftest" => out.selftest = true,
            "--mcp-server" => out.mcp_server = true,
            "--gfx-test-frame" => out.gfx_test_frame = true,
            "--seed-demo" | "--demo" => out.seed_demo = true,
            "--fresh" => out.fresh = true,
            "--strict" => out.strict = true,
            "--local" => out.local_only = true,
            "--smoke" => out.smoke = true,
            "--verify" => out.verify = true,
            "--ssh-connect" => out.ssh_connect = true,
            "--mcp-allow" => {
                let v = it.next().ok_or_else(|| {
                    usage("--mcp-allow 缺少取值（read / write / dangerous / local-fs / tool:<名称> / tag:<分组> / group:<分组> / host:<IP或别名>）")
                })?;
                mcp_allow_raw.push(v);
            }
            "--data-dir" => {
                out.data_dir = Some(non_empty_value("--data-dir", it.next())?);
            }
            "--import-preferences" => {
                out.import_preferences = Some(non_empty_value("--import-preferences", it.next())?);
            }
            "--legacy-data-dir" => {
                out.legacy_data_dir = Some(non_empty_value("--legacy-data-dir", it.next())?);
            }
            "--view" => {
                out.view = Some(non_empty_value("--view", it.next())?);
            }
            "--size" => {
                let raw = it
                    .next()
                    .ok_or_else(|| usage("--size requires a value like 1440x900"))?;
                out.size = Some(parse_size(&raw)?);
            }
            "--scale" => {
                let raw = it
                    .next()
                    .ok_or_else(|| usage("--scale requires a value like 1.25"))?;
                let v: f32 = raw
                    .parse()
                    .map_err(|_| usage(format!("invalid --scale '{raw}'")))?;
                if !(0.5..=4.0).contains(&v) {
                    return Err(usage("--scale must be between 0.5 and 4.0"));
                }
                out.scale = Some(v);
            }
            "--screenshot" => {
                out.screenshot = Some(non_empty_value("--screenshot", it.next())?);
            }
            "--theme" => {
                out.theme = Some(non_empty_value("--theme", it.next())?);
            }
            "--screenshot-delay" => {
                let raw = it
                    .next()
                    .ok_or_else(|| usage("--screenshot-delay requires milliseconds"))?;
                out.delay_ms = raw
                    .parse()
                    .map_err(|_| usage(format!("invalid delay '{raw}'")))?;
            }
            other => {
                if let Some(v) = other.strip_prefix("--mcp-allow=") {
                    mcp_allow_raw.push(v.to_string());
                } else if let Some(v) = other.strip_prefix("--data-dir=") {
                    out.data_dir = Some(non_empty_value("--data-dir", Some(v.to_string()))?);
                } else if let Some(v) = other.strip_prefix("--legacy-data-dir=") {
                    out.legacy_data_dir =
                        Some(non_empty_value("--legacy-data-dir", Some(v.to_string()))?);
                } else if let Some(v) = other.strip_prefix("--view=") {
                    out.view = Some(non_empty_value("--view", Some(v.to_string()))?);
                } else if let Some(v) = other.strip_prefix("--screenshot=") {
                    out.screenshot = Some(non_empty_value("--screenshot", Some(v.to_string()))?);
                } else {
                    return Err(usage(format!("unknown argument '{other}' (try --help)")));
                }
            }
        }
    }
    out.mcp_allow = parse_mcp_allow_values(&mcp_allow_raw)?;
    Ok(out)
}

/// 兼容/严格模式下非致命问题的处理结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ValidationOutcome {
    pub view_fallback_home: bool,
    pub theme_fallback_default: bool,
    pub warnings: Vec<String>,
}

/// 校验参数与运行环境的契约。
///
/// 兼容模式（`strict == false`）：未知视图/主题、缺失偏好文件仅给出 warning 并保留旧回退，
/// 返回值记录回退标志供调用方打印。
/// 严格模式（`strict == true`）：同类问题返回带稳定错误码的 [`CliError`]（退出码 3），
/// 自动化和截图不会在错误视图/缺失目录下“成功”。
pub fn validate_contract(
    args: &ParsedArgs,
    known_views: &[&str],
    known_themes: &[&str],
) -> Result<ValidationOutcome, CliError> {
    let mut outcome = ValidationOutcome::default();
    if args.help || args.list_views {
        return Ok(outcome);
    }

    if args.smoke || args.verify || args.ssh_connect {
        let flag = if args.smoke {
            "--smoke"
        } else if args.verify {
            "--verify"
        } else {
            "--ssh-connect"
        };
        let replacement = match flag {
            "--smoke" => "`--selftest` 或独立探针工具",
            "--verify" => "独立协议验证工具（原生桌面当前仅提供 `--selftest`）",
            _ => "独立 SSH 连接探针工具",
        };
        return Err(CliError::new(
            CliErrorCode::LegacyOpsUnavailable,
            format!("旧版运维入口 {flag} 在原生桌面尚未提供；请改用 {replacement}"),
        ));
    }

    if let Some(view) = &args.view {
        if !known_views.iter().any(|v| v == view) {
            if args.strict {
                return Err(CliError::new(
                    CliErrorCode::UnknownView,
                    format!("unknown view '{view}' (use --list-views)"),
                ));
            }
            outcome.view_fallback_home = true;
            outcome.warnings.push(format!(
                "warning: unknown view '{view}', falling back to home"
            ));
        }
    }

    if let Some(theme) = &args.theme {
        if !known_themes.iter().any(|t| t == theme) {
            if args.strict {
                return Err(CliError::new(
                    CliErrorCode::UnknownTheme,
                    format!("unknown background preset '{theme}'"),
                ));
            }
            outcome.theme_fallback_default = true;
            outcome.warnings.push(format!(
                "warning: unknown background preset '{theme}', keeping default"
            ));
        }
    }

    if let Some(src) = &args.import_preferences {
        let path = Path::new(src);
        if !path.is_file() {
            let msg = format!("preferences source not found or not a file: {src}");
            if args.strict {
                return Err(CliError::new(CliErrorCode::MissingInputFile, msg));
            }
            outcome.warnings.push(format!("warning: {msg}"));
        }
    }

    if let Some(target) = &args.screenshot {
        let path = Path::new(target);
        if path.is_dir() || target.ends_with('/') || target.ends_with('\\') {
            return Err(CliError::new(
                CliErrorCode::ScreenshotPathInvalid,
                format!("screenshot path must be a file path: {target}"),
            ));
        }
        if path.file_name().is_none() {
            return Err(CliError::new(
                CliErrorCode::ScreenshotPathInvalid,
                format!("screenshot path has no file name: {target}"),
            ));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.is_dir() {
            let msg = format!(
                "screenshot output directory does not exist: {}",
                parent.display()
            );
            if args.strict {
                return Err(CliError::new(CliErrorCode::ScreenshotDirMissing, msg));
            }
            outcome.warnings.push(format!("warning: {msg}"));
        }
    }

    Ok(outcome)
}

/// 截图保存失败时应使用的退出码：严格模式非零（4），兼容模式维持旧行为 0。
pub fn screenshot_failure_exit(args: &ParsedArgs) -> i32 {
    if args.strict {
        EXIT_SCREENSHOT_FAILED
    } else {
        EXIT_OK
    }
}

/// PNG 头解析结果（仅 IHDR 尺寸，不依赖图像库）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngDimensions {
    pub width: u32,
    pub height: u32,
}

fn screenshot_error(msg: impl Into<String>) -> CliError {
    CliError::new(CliErrorCode::ScreenshotFailed, msg)
}

/// 只读取 PNG 签名与 IHDR，验证输出文件确实是非空 PNG。
pub fn inspect_png(path: &Path) -> Result<PngDimensions, CliError> {
    let data = std::fs::read(path)
        .map_err(|e| screenshot_error(format!("cannot read screenshot {}: {e}", path.display())))?;
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 24 || &data[..8] != SIG {
        return Err(screenshot_error(format!(
            "screenshot is not a PNG file: {}",
            path.display()
        )));
    }
    if &data[12..16] != b"IHDR" {
        return Err(screenshot_error(format!(
            "screenshot PNG is missing IHDR: {}",
            path.display()
        )));
    }
    let width = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let height = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    if width == 0 || height == 0 {
        return Err(screenshot_error(format!(
            "screenshot PNG has zero dimensions: {}",
            path.display()
        )));
    }
    Ok(PngDimensions { width, height })
}

/// 校验截图落盘结果：PNG 签名/尺寸、可选预期尺寸，以及可选的文件新鲜度
/// （`modified >= not_before`，用于拒绝上一次运行遗留的旧文件）。
pub fn validate_screenshot_output(
    path: &Path,
    expected_size: Option<(u32, u32)>,
    not_before: Option<SystemTime>,
) -> Result<PngDimensions, CliError> {
    if !path.is_file() {
        return Err(screenshot_error(format!(
            "screenshot file was not written: {}",
            path.display()
        )));
    }
    if let Some(threshold) = not_before {
        let modified = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .map_err(|e| screenshot_error(format!("cannot stat screenshot: {e}")))?;
        if modified < threshold {
            return Err(screenshot_error(format!(
                "screenshot file is stale (older than this run): {}",
                path.display()
            )));
        }
    }
    let dims = inspect_png(path)?;
    if let Some((w, h)) = expected_size {
        if dims.width != w || dims.height != h {
            return Err(screenshot_error(format!(
                "screenshot size mismatch: expected {w}x{h}, got {}x{}",
                dims.width, dims.height
            )));
        }
    }
    Ok(dims)
}

/// 构造严格模式预期的 PNG 输出路径（保留调用方文件名）。
pub fn screenshot_output_path(raw: &str) -> PathBuf {
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    const VIEWS: &[&str] = &["home", "workspace-local", "settings-appearance"];
    const THEMES: &[&str] = &["joker", "tokyo"];

    #[test]
    fn parses_existing_flags_and_defaults() {
        let parsed = parse_args(&args(&[
            "--view",
            "workspace-local",
            "--size",
            "800x500",
            "--scale",
            "1.25",
            "--screenshot",
            "out/shot.png",
            "--screenshot-delay",
            "5100",
            "--theme",
            "tokyo",
            "--data-dir",
            "C:/tmp/data",
            "--seed-demo",
            "--fresh",
            "--strict",
        ]))
        .unwrap();
        assert_eq!(parsed.view.as_deref(), Some("workspace-local"));
        assert_eq!(parsed.size, Some((960, 600)));
        assert_eq!(parsed.scale, Some(1.25));
        assert_eq!(parsed.screenshot.as_deref(), Some("out/shot.png"));
        assert_eq!(parsed.delay_ms, 5100);
        assert_eq!(parsed.theme.as_deref(), Some("tokyo"));
        assert_eq!(parsed.data_dir.as_deref(), Some("C:/tmp/data"));
        assert!(parsed.seed_demo && parsed.fresh && parsed.strict);
        assert!(!parsed.local_only && !parsed.mcp_server);

        let legacy = parse_args(&args(&["--legacy-data-dir", "C:/old data"])).unwrap();
        assert_eq!(legacy.legacy_data_dir.as_deref(), Some("C:/old data"));
        let legacy_eq = parse_args(&args(&["--legacy-data-dir=old"])).unwrap();
        assert_eq!(legacy_eq.legacy_data_dir.as_deref(), Some("old"));
        assert_eq!(
            parse_args(&args(&["--legacy-data-dir"])).unwrap_err().code,
            CliErrorCode::Usage
        );

        let defaults = parse_args(&[]).unwrap();
        assert_eq!(defaults.delay_ms, 450);
        assert!(defaults.view.is_none() && defaults.screenshot.is_none());
        assert!(defaults.mcp_allow.is_empty());
    }

    #[test]
    fn mcp_allow_is_parsed_and_validated() {
        let parsed = parse_args(&args(&[
            "--mcp-server",
            "--mcp-allow",
            "read,tag:Demo,group:Ops,write",
            "--mcp-allow=tool:list_sessions",
            "--mcp-allow",
            "host:192.0.2.10",
        ]))
        .unwrap();
        assert!(parsed.mcp_server);
        assert_eq!(
            parsed.mcp_allow,
            vec![
                "read",
                "tag:Demo",
                "group:Ops",
                "write",
                "tool:list_sessions",
                "host:192.0.2.10"
            ]
        );
        // Missing value / empty / unknown level are usage errors (exit 2).
        for bad in [
            vec!["--mcp-allow"],
            vec!["--mcp-allow", "root"],
            vec!["--mcp-allow", "tool:"],
            vec!["--mcp-allow", "tag:  "],
            vec!["--mcp-allow", "host:"],
            vec!["--mcp-allow=write,unknown"],
            vec!["--mcp-allow", ""],
        ] {
            let err = parse_args(&args(&bad)).unwrap_err();
            assert_eq!(err.code, CliErrorCode::Usage, "args={bad:?}");
            assert_eq!(err.exit_code(), EXIT_USAGE);
        }
    }

    #[test]
    fn legacy_and_missing_flags_are_classified() {
        let local = parse_args(&args(&["--local", "--view", "home"])).unwrap();
        assert!(local.local_only);

        for (flag, field) in [("--smoke", 0), ("--verify", 1), ("--ssh-connect", 2)] {
            let parsed = parse_args(&args(&[flag])).unwrap();
            match field {
                0 => assert!(parsed.smoke),
                1 => assert!(parsed.verify),
                _ => assert!(parsed.ssh_connect),
            }
            let err = validate_contract(&parsed, VIEWS, THEMES).unwrap_err();
            assert_eq!(err.code, CliErrorCode::LegacyOpsUnavailable, "flag={flag}");
            assert_eq!(err.exit_code(), EXIT_LEGACY_OPS_UNAVAILABLE);
            assert!(err.message.contains(flag));
        }

        let unknown = parse_args(&args(&["--definitely-unknown"])).unwrap_err();
        assert_eq!(unknown.code, CliErrorCode::Usage);
        assert_eq!(unknown.exit_code(), EXIT_USAGE);

        assert_eq!(
            parse_args(&args(&["--view"])).unwrap_err().code,
            CliErrorCode::Usage
        );
        assert_eq!(
            parse_args(&args(&["--scale", "9"])).unwrap_err().code,
            CliErrorCode::Usage
        );
        assert_eq!(
            parse_args(&args(&["--data-dir", "  "])).unwrap_err().code,
            CliErrorCode::Usage
        );
    }

    #[test]
    fn strict_mode_rejects_unknown_view_and_theme_with_stable_codes() {
        let bad_view = parse_args(&args(&[
            "--strict",
            "--view",
            "does-not-exist",
            "--screenshot",
            "shot.png",
        ]))
        .unwrap();
        let err = validate_contract(&bad_view, VIEWS, THEMES).unwrap_err();
        assert_eq!(err.code, CliErrorCode::UnknownView);
        assert_eq!(err.code.as_str(), "CLI_UNKNOWN_VIEW");
        assert_eq!(err.exit_code(), EXIT_STRICT_CONTRACT);
        assert_eq!(
            err.format_line().split_whitespace().nth(1),
            Some("[CLI_UNKNOWN_VIEW]")
        );

        let bad_theme = parse_args(&args(&["--strict", "--theme", "nope"])).unwrap();
        let err = validate_contract(&bad_theme, VIEWS, THEMES).unwrap_err();
        assert_eq!(err.code, CliErrorCode::UnknownTheme);
        assert_eq!(err.exit_code(), EXIT_STRICT_CONTRACT);

        // Compatibility mode keeps old warning + fallback home behavior.
        let compat = parse_args(&args(&["--view", "does-not-exist", "--theme", "nope"])).unwrap();
        let outcome = validate_contract(&compat, VIEWS, THEMES).unwrap();
        assert!(outcome.view_fallback_home);
        assert!(outcome.theme_fallback_default);
        assert_eq!(outcome.warnings.len(), 2);
    }

    #[test]
    fn strict_mode_rejects_missing_screenshot_parent_and_prefs_source() {
        let missing_dir = std::env::temp_dir().join(format!(
            "jsh-cli-contract-missing-{}-{}",
            std::process::id(),
            "shot.png"
        ));
        let shot = missing_dir.join("nested").join("shot.png");
        let shot_s = shot.to_string_lossy().into_owned();
        let strict = parse_args(&args(&[
            "--strict",
            "--view",
            "home",
            "--screenshot",
            &shot_s,
        ]))
        .unwrap();
        let err = validate_contract(&strict, VIEWS, THEMES).unwrap_err();
        assert_eq!(err.code, CliErrorCode::ScreenshotDirMissing);
        assert_eq!(err.exit_code(), EXIT_STRICT_CONTRACT);
        assert_eq!(screenshot_failure_exit(&strict), EXIT_SCREENSHOT_FAILED);

        // Compat: warning only; screenshot failure exit remains 0 by legacy contract.
        let compat = parse_args(&args(&["--open-nothing", "--screenshot", &shot_s]));
        assert!(compat.is_err());
        let compat = parse_args(&args(&["--screenshot", &shot_s])).unwrap();
        let outcome = validate_contract(&compat, VIEWS, THEMES).unwrap();
        assert_eq!(outcome.warnings.len(), 1);
        assert!(!outcome.view_fallback_home);
        assert_eq!(screenshot_failure_exit(&compat), EXIT_OK);

        // Existing parent directory passes; path pointing at a directory is invalid.
        let dir = std::env::temp_dir();
        let ok_path = dir.join(format!("jsh-cli-contract-{}.png", std::process::id()));
        let ok = parse_args(&args(&[
            "--strict",
            "--screenshot",
            &ok_path.to_string_lossy(),
        ]))
        .unwrap();
        validate_contract(&ok, VIEWS, THEMES).unwrap();
        let dir_as_shot =
            parse_args(&args(&["--strict", "--screenshot", &dir.to_string_lossy()])).unwrap();
        assert_eq!(
            validate_contract(&dir_as_shot, VIEWS, THEMES)
                .unwrap_err()
                .code,
            CliErrorCode::ScreenshotPathInvalid
        );

        let missing_src = std::env::temp_dir().join(format!(
            "jsh-cli-contract-missing-{}.json",
            std::process::id()
        ));
        let src_s = missing_src.to_string_lossy().into_owned();
        let strict_prefs =
            parse_args(&args(&["--strict", "--import-preferences", &src_s])).unwrap();
        let err = validate_contract(&strict_prefs, VIEWS, THEMES).unwrap_err();
        assert_eq!(err.code, CliErrorCode::MissingInputFile);
        assert_eq!(err.exit_code(), EXIT_STRICT_CONTRACT);
        // Compat still starts with warning, matching existing behavior.
        let compat_prefs = parse_args(&args(&["--import-preferences", &src_s])).unwrap();
        let outcome = validate_contract(&compat_prefs, VIEWS, THEMES).unwrap();
        assert_eq!(outcome.warnings.len(), 1);
    }

    #[test]
    fn png_output_validation_checks_signature_dimensions_and_freshness() {
        let dir = std::env::temp_dir().join(format!(
            "jsh-cli-contract-png-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("shot.png");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1440u32.to_be_bytes());
        bytes.extend_from_slice(&900u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        std::fs::write(&png, &bytes).unwrap();

        let dims = inspect_png(&png).unwrap();
        assert_eq!(
            dims,
            PngDimensions {
                width: 1440,
                height: 900
            }
        );
        assert_eq!(
            validate_screenshot_output(&png, Some((1440, 900)), Some(SystemTime::UNIX_EPOCH))
                .unwrap(),
            dims
        );
        let mismatch =
            validate_screenshot_output(&png, Some((960, 600)), Some(SystemTime::UNIX_EPOCH))
                .unwrap_err();
        assert_eq!(mismatch.code, CliErrorCode::ScreenshotFailed);
        assert_eq!(mismatch.exit_code(), EXIT_SCREENSHOT_FAILED);

        // Stale file (modified before threshold) is rejected.
        let future = SystemTime::now() + std::time::Duration::from_secs(3600);
        assert_eq!(
            validate_screenshot_output(&png, Some((1440, 900)), Some(future))
                .unwrap_err()
                .code,
            CliErrorCode::ScreenshotFailed
        );

        // Missing file / non-PNG / zero dimensions all fail with screenshot code 4.
        assert_eq!(
            inspect_png(&dir.join("missing.png")).unwrap_err().code,
            CliErrorCode::ScreenshotFailed
        );
        let bad = dir.join("bad.png");
        std::fs::write(&bad, b"not a png at all and too short").unwrap();
        assert_eq!(
            inspect_png(&bad).unwrap_err().exit_code(),
            EXIT_SCREENSHOT_FAILED
        );
        let zero = dir.join("zero.png");
        let mut zero_bytes = bytes.clone();
        zero_bytes[16..24].fill(0);
        std::fs::write(&zero, zero_bytes).unwrap();
        assert_eq!(
            inspect_png(&zero).unwrap_err().code,
            CliErrorCode::ScreenshotFailed
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
