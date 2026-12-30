//! JokerShell native desktop preview — real shared-service integration.
//!
//! Stack: Rust + Slint 1.19.1 (`backend-winit` + `renderer-skia-software`) + Skia CPU,
//! driven by `jsh-app-service` (SQLite + vault + local PTY + event bus).
//!
//! Entry points / flags:
//!   jokershell-desktop                         interactive app (portable: <exe>/data; installed: user data dir)
//!   --data-dir <path>                          override data directory (JSH_DATA_DIR also honored)
//!   --seed-demo                                seed the 3 reference connections into an empty DB
//!   --import-preferences <json>                import a legacy WebView preferences export via jsh-prefs
//!   --legacy-data-dir <path>                   explicit one-shot legacy data migration source
//!   --view <name>                              startup view (see `--list-views`)
//!   --size <WxH> / --scale <f>                 window size / DPI override
//!   --theme <bg-id>                            apply a background preset for preview
//!   --screenshot <path> [--screenshot-delay]   PNG snapshot then exit (auto temp dir + demo seed)
//!   --strict                                   strict CLI/screenshot contract exit codes
//!   --local                                    force local-only mode (legacy --local)
//!   --mcp-server [--mcp-allow <v>]             headless stdio MCP server
//!   --selftest                                 real-service + UI assertions, then exit
//!   --list-views / --help

// Windows 正式版不弹出控制台黑框（调试版与命令行管道仍可输出日志）。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// 非 selftest 构建时，供 selftest.rs 调用的辅助钩子不会被编译进目标，
// 仅放行 dead_code，仍保留 unused_imports / unused_variables / deprecated 等真实告警检查；
// 开启 `--features selftest` 时严格检查全部 dead_code。
#![cfg_attr(not(feature = "selftest"), allow(dead_code))]
// UI glue code intentionally keeps wide callback/state signatures close to the
// Slint property model; allow these two style lints crate-wide.
#![allow(clippy::too_many_arguments, clippy::type_complexity)]

mod app;
mod backend;
mod cli_contract;
mod colorize;
mod file_dialog;
mod graphics;
mod input;
mod model;
mod pane;
mod presets;
#[cfg(feature = "selftest")]
mod selftest;
mod shortcuts;
mod terminal;
mod tray;
mod updater;
mod window_state;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use backend::{Backend, BackendOptions};
use cli_contract::ParsedArgs;

slint::include_modules!();

const VIEWS: &[&str] = &[
    "home",
    "workspace",
    "workspace-local",
    "workspace-tabs",
    "workspace-term-picker",
    "workspace-ssh",
    "workspace-rdp",
    "workspace-monitor",
    "workspace-ai",
    "workspace-forward",
    "workspace-transfers",
    "workspace-split-horizontal",
    "workspace-split-vertical",
    "workspace-split",
    "workspace-split-empty",
    "workspace-split-tree",
    "workspace-split-tree4",
    "command-palette",
    "connection-picker",
    "settings-appearance",
    "settings-shortcuts",
    "settings-terminal",
    "settings-graphics",
    "settings-ai",
    "settings-mcp",
    "settings-mcp-editor",
    "settings-ai-models",
    "update-modal",
    "activity-center",
    "settings-vault",
    "settings-known-hosts",
    "settings-audit",
    "settings-cleanup",
    "settings-about",
    "editor",
    "editor-file",
    "editor-json-tree",
    "editor-csv-table",
    "editor-markdown",
    "shortcuts-help",
    "home-context",
    "home-session",
    "workspace-tab-context",
];

fn print_help() {
    println!(
        "JokerShell native desktop (v{}) · shared jsh-app-service backend\n\n\
         USAGE:\n  jokershell-desktop [OPTIONS]\n\n\
         OPTIONS:\n\
         \x20 --data-dir <path>          data directory (explicit; overrides default / JSH_DATA_DIR)\n\
         \x20 --seed-demo                seed 3 demo connections/settings into an empty database\n\
         \x20 --fresh                    skip demo seeding for --screenshot (pristine first-run state)\n\
         \x20 --import-preferences <json>  import legacy WebView preferences export (jsh-prefs)\n\
         \x20 --legacy-data-dir <path>    explicit legacy data directory for one-shot migration\n\
         \x20 --mcp-server [--mcp-allow <v>]  run headless stdio MCP server (repeatable --mcp-allow)\n\
         \x20 --view <name>              startup view (default: home)\n\
         \x20 --size <WxH>               initial logical size, e.g. 1440x900 or 960x600\n\
         \x20 --scale <factor>           DPI scale override, e.g. 1.25 / 1.5 (sets SLINT_SCALE_FACTOR)\n\
         \x20 --theme <bg-id>            apply a background preset (joker, tokyo, lightwarm, ...)\n\
         \x20 --screenshot <path.png>    save a PNG snapshot and exit (auto temp dir + demo seed)\n\
         \x20 --screenshot-delay <ms>    wait before snapshot (default 450)\n\
         \x20 --strict                   strict CLI contract: unknown view/theme, missing pref source,\n\
         \x20                          missing screenshot dir or failed PNG validation return non-zero\n\
         \x20 --local                    force local-only mode\n\
         \x20 --gfx-test-frame           test hook: inject a synthetic RDP frame into a temp tab\n\
         \x20 --detach-preview          test hook: detach the focused pane into a second native window\n\
         \x20 --selftest                 run real-service + UI callback assertions and exit\n\
         \x20 --list-views               list demo view names\n\
         \x20 --help                     show this help\n\n\
         LEGACY OPS:\n\
         \x20 --smoke / --verify / --ssh-connect  recognized but unavailable in the native app (exit 5);\n\
         \x20                                   use --selftest or dedicated protocol probe tools.\n\n\
         EXIT CODES:\n\
         \x20 0 ok · 1 runtime error · 2 usage error · 3 strict contract failure ·\n\
         \x20 4 strict screenshot failure · 5 legacy ops unavailable\n\n\
         MODES:\n\
         \x20 --selftest / --screenshot without --data-dir and JSH_DATA_DIR use a fresh temporary\n\
         \x20 data directory seeded with demo data (real user data is never touched).\n\
         \x20 Default data dir: <exe>/data when portable (.portable marker or writable dev dir);\n\
         \x20 installed packages use %LOCALAPPDATA%/JokerShellNative/data (Windows),\n\
         \x20 ~/Library/Application Support/JokerShellNative (macOS), or\n\
         \x20 ${{XDG_DATA_HOME:-$HOME/.local/share}}/jokershell-native (Linux).\n\n\
         VIEWS:\n  {}",
        env!("CARGO_PKG_VERSION"),
        VIEWS.join(", ")
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostPlatform {
    Windows,
    Macos,
    Other,
}

fn resolve_default_data_dir(
    exe_dir: &Path,
    portable_marker: bool,
    install_like: bool,
    exe_dir_writable: bool,
    user_dir: Option<PathBuf>,
) -> PathBuf {
    if portable_marker {
        return exe_dir.join("data");
    }
    if install_like || !exe_dir_writable {
        if let Some(dir) = user_dir {
            return dir;
        }
    }
    exe_dir.join("data")
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn platform_user_data_dir(platform: HostPlatform) -> Option<PathBuf> {
    match platform {
        HostPlatform::Windows => std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                home_dir().map(|h| h.join("AppData").join("Local"))
            })
            .map(|p| p.join("JokerShellNative").join("data")),
        HostPlatform::Macos => home_dir().map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("JokerShellNative")
        }),
        HostPlatform::Other => std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".local").join("share")))
            .map(|p| p.join("jokershell-native")),
    }
}

fn host_platform() -> HostPlatform {
    if cfg!(target_os = "windows") {
        HostPlatform::Windows
    } else if cfg!(target_os = "macos") {
        HostPlatform::Macos
    } else {
        HostPlatform::Other
    }
}

fn exe_dir_install_like(exe_dir: &Path) -> bool {
    let text = exe_dir.to_string_lossy().to_ascii_lowercase();
    match host_platform() {
        HostPlatform::Windows => {
            let norm = text.replace('/', "\\");
            if norm.contains("\\program files\\")
                || norm.contains("\\program files (x86)\\")
                || norm.contains("\\windowsapps\\")
                || norm.contains("\\programs\\jokershellnative")
            {
                return true;
            }
            if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
                if exe_dir.starts_with(PathBuf::from(local).join("Programs")) {
                    return true;
                }
            }
            false
        }
        HostPlatform::Macos => {
            exe_dir
                .components()
                .any(|c| c.as_os_str().to_string_lossy().ends_with(".app"))
                || exe_dir.starts_with("/Applications")
                || exe_dir.starts_with("/System")
                || exe_dir.starts_with("/usr")
        }
        HostPlatform::Other => {
            exe_dir.starts_with("/usr")
                || exe_dir.starts_with("/opt")
                || exe_dir.starts_with("/app")
                || exe_dir.starts_with("/snap")
                || exe_dir.starts_with("/var/lib/flatpak")
        }
    }
}

fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".jsh-write-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn default_data_dir() -> PathBuf {
    let exe = std::env::current_exe().ok();
    let exe_dir = exe
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let portable = exe_dir.join(".portable").exists();
    let install_like = !portable && exe_dir_install_like(&exe_dir);
    let writable = !portable && !install_like && dir_writable(&exe_dir);
    resolve_default_data_dir(
        &exe_dir,
        portable,
        install_like,
        writable,
        platform_user_data_dir(host_platform()),
    )
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()))
}

fn run() -> Result<i32, String> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let args: ParsedArgs = match cli_contract::parse_args(&raw_args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{}", e.format_line());
            return Ok(e.exit_code());
        }
    };
    if args.help {
        print_help();
        return Ok(cli_contract::EXIT_OK);
    }
    if args.version {
        println!("JokerShell {}", env!("CARGO_PKG_VERSION"));
        return Ok(cli_contract::EXIT_OK);
    }
    if args.list_views {
        for v in VIEWS {
            println!("{v}");
        }
        return Ok(cli_contract::EXIT_OK);
    }
    let theme_ids: Vec<&str> = presets::BACKGROUNDS.iter().map(|b| b.id).collect();
    let contract = match cli_contract::validate_contract(&args, VIEWS, &theme_ids) {
        Ok(outcome) => outcome,
        Err(e) => {
            eprintln!("{}", e.format_line());
            return Ok(e.exit_code());
        }
    };
    for warning in &contract.warnings {
        eprintln!("{warning}");
    }
    if args.strict {
        if let Some(src) = &args.import_preferences {
            let checked = (|| -> Result<(), String> {
                let meta = std::fs::metadata(src).map_err(|e| e.to_string())?;
                if meta.len() > jsh_prefs::MAX_INPUT_BYTES as u64 {
                    return Err(format!(
                        "偏好源文件过大（{} 字节，上限 {}）",
                        meta.len(),
                        jsh_prefs::MAX_INPUT_BYTES
                    ));
                }
                let text = std::fs::read_to_string(src).map_err(|e| e.to_string())?;
                jsh_prefs::import_from_legacy_json(&text)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })();
            if let Err(e) = checked {
                let err = cli_contract::CliError::new(
                    cli_contract::CliErrorCode::MissingInputFile,
                    format!("preferences source is invalid or unreadable: {src}: {e}"),
                );
                eprintln!("{}", err.format_line());
                return Ok(err.exit_code());
            }
        }
    }

    if let Some(scale) = args.scale {
        std::env::set_var("SLINT_SCALE_FACTOR", scale.to_string());
    }

    // Data directory resolution:
    // - explicit --data-dir wins;
    // - otherwise JSH_DATA_DIR (explicit environment override);
    // - selftest / screenshot without explicit dir: fresh temp dir + demo seed;
    // - interactive: portable <exe>/data, installed per-user dir (see default_data_dir).
    let env_dir = std::env::var("JSH_DATA_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let explicit_dir = args.data_dir.clone().or(env_dir);
    let auto_temp = explicit_dir.is_none() && (args.selftest || args.screenshot.is_some());
    let data_dir = if auto_temp {
        unique_temp_dir("jokershell-desktop-preview")
    } else if let Some(d) = &explicit_dir {
        PathBuf::from(d)
    } else {
        default_data_dir()
    };

    // MCP stdio mode: stdout only carries JSON-RPC, no window / banner.
    // Uses ServiceOptions::headless_mcp (no migration / logging / HTTP / default profile).
    if args.mcp_server {
        let env_allow = std::env::var("JSH_MCP_ALLOW").ok();
        let grants = jsh_app_service::McpGrants::parse(&raw_args, env_allow.as_deref())
            .map_err(|e| format!("解析 --mcp-allow 失败: {e}"))?;
        return backend::run_headless_mcp(&data_dir, grants).map(|()| cli_contract::EXIT_OK);
    }

    let seed_demo = args.selftest
        || (!args.fresh && (args.seed_demo || (auto_temp && args.screenshot.is_some())));
    let init_logging = true;
    // 正常交互启动自动迁移旧版 0.0.4（Tauri）的用户数据目录与保险库（仅当目标目录尚无数据库时执行）；
    // 演示/截图/自测模式保持完全隔离，不触碰真实用户数据。
    let migrate_legacy_app_data = !auto_temp
        && args.screenshot.is_none()
        && !args.seed_demo
        && !args.fresh
        && !args.selftest;

    // Explicit backend choice: Winit windowing + Skia CPU rasterizer.
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("skia-software".into())
        .select()
        .map_err(|e| format!("failed to select winit + skia-software backend: {e}"))?;

    println!(
        "JokerShell desktop starting · data-dir={} · mode={} · seed-demo={}",
        data_dir.display(),
        if args.selftest {
            "selftest"
        } else if args.screenshot.is_some() {
            "screenshot"
        } else {
            "interactive"
        },
        seed_demo
    );

    let backend = Backend::start_with_legacy_dir(
        BackendOptions {
            data_dir: data_dir.clone(),
            init_logging,
            seed_demo,
            migrate_legacy_app_data,
            local_only: args.local_only,
        },
        args.legacy_data_dir.clone().map(PathBuf::from),
    )?;

    // Optional one-shot legacy preferences import (runs before UI wiring).
    let mut import_notice: Option<String> = None;
    if let Some(p) = &args.import_preferences {
        if !Path::new(p).is_file() && !args.strict {
            // Compat mode: validate_contract already printed a warning; current
            // behavior continues startup after reporting the import error.
        }
        match backend.import_legacy_preferences(Path::new(p)) {
            Ok(report) => {
                for l in backend::describe_migration_report(&report) {
                    println!("{l}");
                }
                import_notice = Some(format!(
                    "旧端偏好已导入：接受 {} 项 / 缺失 {} 项 / 丢弃 {} 项",
                    report.import.imported_keys.len(),
                    report.import.missing_keys.len(),
                    report.import.discarded.len()
                ));
            }
            Err(e) => {
                if args.strict {
                    let err = cli_contract::CliError::new(
                        cli_contract::CliErrorCode::MissingInputFile,
                        format!("preferences import failed: {e}"),
                    );
                    eprintln!("{}", err.format_line());
                    backend.shutdown(&[]);
                    return Ok(err.exit_code());
                }
                eprintln!("warning: {e}（继续启动）");
                import_notice = Some(e);
            }
        }
    }

    let ui = AppWindow::new().map_err(|e| format!("failed to create window: {e}"))?;
    let inner = app::wire_ui(&ui, backend.clone());
    app::register_main_window(&ui, &inner);
    app::set_headless_for_test(args.selftest);
    if let Some(n) = import_notice {
        app::set_startup_notice(&inner, n);
    }

    if args.selftest {
        #[cfg(feature = "selftest")]
        {
            println!("JokerShell desktop selftest: real shared service + Slint callbacks");
            let res = selftest::run(&ui, &inner);
            app::shutdown_app(&ui, &inner);
            return match res {
                Ok(()) => {
                    println!("SELFTEST_OK");
                    Ok(cli_contract::EXIT_OK)
                }
                Err(e) => {
                    eprintln!("{e}");
                    Err("selftest failed".into())
                }
            };
        }
        #[cfg(not(feature = "selftest"))]
        {
            app::shutdown_app(&ui, &inner);
            return Err(
                "当前正式包未编入 selftest 模块；如需运行自测请使用 `cargo build --features selftest`"
                    .into(),
            );
        }
    }

    if let Some(view) = &args.view {
        if !contract.view_fallback_home && !app::apply_view(&ui, &inner, view) {
            eprintln!("warning: view '{view}' could not be opened, keeping current view");
        }
    }
    if let Some(bg) = &args.theme {
        if !contract.theme_fallback_default && !app::apply_theme_preset(&ui, &inner, bg) {
            eprintln!(
                "warning: unknown background preset '{bg}', keeping default"
            );
        }
    }

    let geometry_restore = args.size.is_none();
    if geometry_restore {
        app::restore_window_geometry(&ui, &inner);
    }
    if let Some((w, h)) = args.size {
        ui.window()
            .set_size(slint::LogicalSize::new(w as f32, h as f32));
    }

    // Test-only hook: inject a synthetic RDP frame through the real service bridge
    // (EventBus FrameUpdated → GfxHub JGF1 → FrameSurface → Slint Image). Never active
    // without the explicit `--gfx-test-frame` flag; normal product data stays untouched.
    if args.gfx_test_frame {
        let tab = app::inject_graphics_preview(&ui, &inner);
        let frame = graphics::synthetic_test_frame(1280, 720);
        backend
            .service()
            .publish_event(jsh_protocol::Event::FrameUpdated {
                session_id: jsh_core::SessionId(990001),
                left: 0,
                top: 0,
                width: 1280,
                height: 720,
                stride: 1280 * 4,
                fb_width: 1280,
                fb_height: 720,
                rgba: frame,
                at_ms: 0,
            });
        for _ in 0..200 {
            app::process_backend_events(&ui, &inner);
            if ui.get_gfx_has_frame() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        println!(
            "GFX_TEST_FRAME tab={} has_frame={} size={}x{}",
            tab,
            ui.get_gfx_has_frame(),
            ui.get_gfx_fb_width(),
            ui.get_gfx_fb_height()
        );
    }

    if let Some(path) = args.screenshot.clone() {
        // Workspace views wait for the real local session + listing to settle
        // before showing the window, then the pump timer keeps the UI fresh.
        if ui.get_page() == 1 && !args.gfx_test_frame {
            let ok = app::wait_for_view_ready(&ui, &inner, 7000);
            if !ok {
                eprintln!("warning: session not fully settled before screenshot");
            }
        }
        if args.detach_preview && !app::detach_preview_leaf(&ui, &inner) {
            eprintln!("warning: detach preview failed");
        }
        ui.show().map_err(|e| format!("show failed: {e}"))?;
        let _ = app::apply_saved_window_opacity(&ui, &inner);
        let _pump = app::start_ui_pump(&ui, &inner);
        if geometry_restore {
            let weak = ui.as_weak();
            let inner_sync = inner.clone();
            slint::Timer::single_shot(Duration::from_millis(0), move || {
                if let Some(ui) = weak.upgrade() {
                    app::sync_window_geometry_with_winit(&ui, &inner_sync);
                }
            });
        }
        let exit_code = Rc::new(Cell::new(cli_contract::EXIT_OK));
        let weak = ui.as_weak();
        let exit_code_timer = exit_code.clone();
        let strict = args.strict;
        let delay = args.delay_ms.max(50);
        slint::Timer::single_shot(Duration::from_millis(delay), move || {
            let mut failed = false;
            if let Some(ui) = weak.upgrade() {
                let started = SystemTime::now();
                let main_size = {
                    let sz = ui.window().size();
                    (sz.width > 0 && sz.height > 0).then_some((sz.width, sz.height))
                };
                match app::save_snapshot(&ui, &path) {
                    Ok(()) => match cli_contract::validate_screenshot_output(
                        Path::new(&path),
                        main_size,
                        Some(started),
                    ) {
                        Ok(dims) => println!(
                            "SCREENSHOT_SAVED {path} {}x{}",
                            dims.width, dims.height
                        ),
                        Err(e) => {
                            failed = true;
                            eprintln!("SCREENSHOT_FAILED {}", e.message);
                        }
                    },
                    Err(e) => {
                        failed = true;
                        eprintln!("SCREENSHOT_FAILED {e}");
                    }
                }
                // 同时为独立窗口保存一张快照，便于验收跨窗口显示。
                if let Some((dui, _)) = app::detached_test_handles(0) {
                    let dpath = if let Some(stem) = path.strip_suffix(".png") {
                        format!("{stem}-detached.png")
                    } else {
                        format!("{path}-detached.png")
                    };
                    let dst = {
                        let sz = dui.window().size();
                        (sz.width > 0 && sz.height > 0).then_some((sz.width, sz.height))
                    };
                    let dstart = SystemTime::now();
                    match app::save_snapshot(&dui, &dpath) {
                        Ok(()) => match cli_contract::validate_screenshot_output(
                            Path::new(&dpath),
                            dst,
                            Some(dstart),
                        ) {
                            Ok(dims) => println!(
                                "SCREENSHOT_SAVED {dpath} {}x{}",
                                dims.width, dims.height
                            ),
                            Err(e) => {
                                failed = true;
                                eprintln!("SCREENSHOT_FAILED {}", e.message);
                            }
                        },
                        Err(e) => {
                            failed = true;
                            eprintln!("SCREENSHOT_FAILED {e}");
                        }
                    }
                }
            } else {
                failed = true;
                eprintln!("SCREENSHOT_FAILED window closed before snapshot");
            }
            if failed {
                exit_code_timer.set(if strict {
                    cli_contract::screenshot_failure_exit(&args)
                } else {
                    cli_contract::EXIT_OK
                });
            }
            let _ = slint::quit_event_loop();
        });
        let loop_res = slint::run_event_loop().map_err(|e| format!("event loop failed: {e}"));
        app::shutdown_app(&ui, &inner);
        loop_res?;
        return Ok(exit_code.get());
    }

    // Interactive mode.
    {
        let weak_close = ui.as_weak();
        let inner_close = inner.clone();
        ui.window().on_close_requested(move || {
            if let Some(ui) = weak_close.upgrade() {
                if let Ok(mut st) = inner_close.try_borrow_mut() {
                    return app::handle_window_close_requested(&ui, &mut st);
                }
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    ui.show().map_err(|e| format!("show failed: {e}"))?;
    // 交互启动后立即注册右下角系统托盘图标（使用内嵌 JokerShell 图标，支持单击/双击恢复与右键退出）。
    let _ = app::apply_saved_window_opacity(&ui, &inner);
    let _ = tray::ensure_started();
    let _pump = app::start_ui_pump(&ui, &inner);
    if geometry_restore {
        let weak = ui.as_weak();
        let inner_sync = inner.clone();
        slint::Timer::single_shot(Duration::from_millis(0), move || {
            if let Some(ui) = weak.upgrade() {
                app::sync_window_geometry_with_winit(&ui, &inner_sync);
            }
        });
    }
    app::show_startup_notice(&ui, &inner);
    app::start_startup_update_check(&ui, &inner);
    // Keep the event loop alive when the main window is hidden to the tray
    // (hiding the last window otherwise releases Slint's keepalive and exits).
    // Real shutdown goes through `perform_quit` -> `slint::quit_event_loop()`.
    let loop_res = slint::run_event_loop_until_quit()
        .map_err(|e| format!("event loop failed: {e}"));
    app::shutdown_app(&ui, &inner);
    loop_res.map(|()| cli_contract::EXIT_OK)
}

fn main() {
    // Keep the console attached for logs/diagnostics on all platforms.
    match run() {
        Ok(code) => {
            if code != cli_contract::EXIT_OK {
                std::process::exit(code);
            }
        }
        Err(err) => {
            eprintln!("fatal: {err}");
            std::process::exit(cli_contract::EXIT_RUNTIME);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_data_dir_policy_respects_portable_and_installed_paths() {
        let exe_dir = Path::new("C:/app");
        let user = Some(PathBuf::from("C:/Users/u/AppData/Local/JokerShellNative/data"));

        // Portable marker always wins, even when install-like / not writable.
        assert_eq!(
            resolve_default_data_dir(exe_dir, true, true, false, user.clone()),
            PathBuf::from("C:/app/data")
        );
        // Writable dev dir keeps <exe>/data.
        assert_eq!(
            resolve_default_data_dir(exe_dir, false, false, true, user.clone()),
            PathBuf::from("C:/app/data")
        );
        // Installed/read-only non-portable dir falls back to the per-user dir.
        assert_eq!(
            resolve_default_data_dir(exe_dir, false, true, true, user.clone()),
            user.clone().unwrap()
        );
        assert_eq!(
            resolve_default_data_dir(exe_dir, false, false, false, user.clone()),
            user.clone().unwrap()
        );
        // Without platform user dir the exe-adjacent path is the last resort.
        assert_eq!(
            resolve_default_data_dir(exe_dir, false, true, false, None),
            PathBuf::from("C:/app/data")
        );
    }

    #[test]
    fn cli_contract_is_wired_to_all_existing_flags() {
        let parsed = cli_contract::parse_args(
            &[
                "--data-dir",
                "iso",
                "--legacy-data-dir",
                "old",
                "--mcp-server",
                "--mcp-allow",
                "read,tag:Demo",
                "--local",
                "--fresh",
                "--strict",
                "--view",
                "home",
                "--theme",
                "joker",
                "--size",
                "960x600",
                "--scale",
                "1",
                "--screenshot",
                "out.png",
                "--screenshot-delay",
                "50",
                "--seed-demo",
                "--detach-preview",
                "--gfx-test-frame",
                "--import-preferences",
                "prefs.json",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        )
        .expect("all existing flags parse");
        assert_eq!(parsed.data_dir.as_deref(), Some("iso"));
        assert_eq!(parsed.legacy_data_dir.as_deref(), Some("old"));
        assert!(parsed.mcp_server && parsed.local_only && parsed.strict && parsed.detach_preview);
        assert_eq!(parsed.mcp_allow, vec!["read", "tag:Demo"]);
    }

    #[test]
    fn unknown_view_strict_screenshot_dir_missing_and_legacy_ops_exit_codes() {
        let themes: Vec<&str> = presets::BACKGROUNDS.iter().map(|b| b.id).collect();
        let parse = |list: &[&str]| {
            cli_contract::parse_args(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .unwrap()
        };
        let bad_view = parse(&["--strict", "--view", "nope"]);
        let err = cli_contract::validate_contract(&bad_view, VIEWS, &themes).unwrap_err();
        assert_eq!(err.exit_code(), cli_contract::EXIT_STRICT_CONTRACT);

        let bad_theme = parse(&["--strict", "--theme", "nope"]);
        let err = cli_contract::validate_contract(&bad_theme, VIEWS, &themes).unwrap_err();
        assert_eq!(err.exit_code(), cli_contract::EXIT_STRICT_CONTRACT);

        let shot_dir = std::env::temp_dir().join(format!(
            "jsh-missing-parent-{}/missing/shot.png",
            std::process::id()
        ));
        let shot_arg = shot_dir.to_string_lossy().into_owned();
        let bad_shot = parse(&["--strict", "--screenshot", &shot_arg]);
        let err = cli_contract::validate_contract(&bad_shot, VIEWS, &themes).unwrap_err();
        assert_eq!(err.exit_code(), cli_contract::EXIT_STRICT_CONTRACT);

        for flag in ["--smoke", "--verify", "--ssh-connect"] {
            let parsed = parse(&[flag]);
            let err = cli_contract::validate_contract(&parsed, VIEWS, &themes).unwrap_err();
            assert_eq!(err.exit_code(), cli_contract::EXIT_LEGACY_OPS_UNAVAILABLE);
        }
    }
}
