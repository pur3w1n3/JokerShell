#![windows_subsystem = "windows"] // 纯 GUI 应用：不弹出控制台黑框（重定向的 stdout/stderr 仍可用）

//! JokerShell 入口：Tauri 2 桌面壳 + tokio 核心运行时，通过 EventBus 桥接（docs 01 §4）。
//! Rust 核心承载全部业务；前端（React + xterm.js）只是视图层，经 Tauri 命令/事件通信。

mod ai_agent;
mod audit;
mod bridge;
mod clipboard_files;
mod commands;
mod ftp;
mod gfx_hub;
mod logging;
mod mcp_caps;
mod mcp_grants;
mod mcp_http;
mod mcp_server;
mod metrics;
mod preview;
mod runtime;
mod selftest;
mod server_mod;
mod settings;
mod smb;
mod state;
mod transfers;
mod updater;
mod verify;
mod window_state;

use runtime::AppRuntime;
use settings::AppSettings;

use std::sync::{Arc, Mutex};

use dashmap::DashMap;
use jsh_core::{
    ConnectionProfile, Credential, CredentialRef, CredentialStore, Protocol, Secret, TabKind,
};
use jsh_protocol::EventBus;
use jsh_session::SessionManager;
use jsh_store::{
    AppStore, InMemoryCredentialStore, KeyringCredentialStore, KnownHostsStore, SqliteStore, Vault,
};
use state::AppState;

/// 一次性迁移：旧版用户目录（`%LOCALAPPDATA%\JokerShell`，以及更早拼写的 JockerShell）
/// 的数据文件 → exe 同级的 `data/`。只在目标数据库不存在时复制，避免覆盖用户已经在
/// 新目录创建的数据。数据库配套的 `-wal`/`-shm`、`known_hosts`、`vault.key`（若存在）
/// 一并复制，保留连接配置与已知主机指纹。
/// 是否执行旧目录文件复制迁移。
///
/// 自检/冒烟使用临时数据目录；`--mcp-server` 通常由 AI 客户端在后台拉起，
/// 不得静默把用户目录里的真实旧数据复制/改写进正式数据目录
/// （需要迁移时先正常启动一次 GUI）。
fn legacy_copy_enabled(selftest_mode: bool, smoke: bool, mcp_server: bool) -> bool {
    !selftest_mode && !smoke && !mcp_server
}

/// 是否执行凭证引用/明文密码/keyring 等一次性迁移。同样在 MCP 服务端模式跳过。
fn credential_migration_enabled(selftest_mode: bool, mcp_server: bool) -> bool {
    !selftest_mode && !mcp_server
}

fn copy_legacy_files(data_dir: &std::path::Path, db_path: &std::path::Path) {
    if db_path.exists() {
        return;
    }
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let base = std::path::PathBuf::from(local_app_data);
    for legacy_dir in [base.join("JokerShell"), base.join("JockerShell")] {
        // 当前产品名为 jokershell.db；更早的 JockerShell 版本用 jockershell.db。
        for db_name in ["jokershell.db", "jockershell.db"] {
            let legacy_db = legacy_dir.join(db_name);
            if !legacy_db.is_file() {
                continue;
            }
            let wal = format!("{db_name}-wal");
            let shm = format!("{db_name}-shm");
            let mut copied_any = false;
            for (src_name, dst_name) in [
                (db_name, "jokershell.db"),
                (wal.as_str(), "jokershell.db-wal"),
                (shm.as_str(), "jokershell.db-shm"),
                ("known_hosts", "known_hosts"),
                ("vault.key", "vault.key"),
            ] {
                let src = legacy_dir.join(src_name);
                if !src.is_file() {
                    continue;
                }
                let dst = data_dir.join(dst_name);
                match std::fs::copy(&src, &dst) {
                    Ok(_) => {
                        copied_any = true;
                        tracing::info!(
                            "已从 {} 迁移 {src_name} 到 {}",
                            legacy_dir.display(),
                            data_dir.display()
                        );
                    }
                    Err(e) => tracing::warn!("迁移旧文件 {src_name} 失败: {e}",),
                }
            }
            if copied_any {
                return;
            }
        }
    }
}

/// 把旧 `jockershell:` 前缀的凭证引用 + keyring 条目一次性转成新 `jokershell:` 命名。
/// 迁移后运行时不再读取旧服务名；失败条目保持原样，下次启动仍可重试。
fn migrate_credential_refs(store: &AppStore) {
    const OLD: &str = "jockershell:";
    const NEW: &str = "jokershell:";
    let mut old_refs: Vec<String> = Vec::new();
    let mut new_refs: Vec<String> = Vec::new();
    for p in store.profiles() {
        if let Some(rest) = p.credential_ref.as_str().strip_prefix(OLD) {
            old_refs.push(p.credential_ref.as_str().to_string());
            new_refs.push(format!("{NEW}{rest}"));
        }
        for r in &p.extra_credentials {
            if let Some(rest) = r.as_str().strip_prefix(OLD) {
                old_refs.push(r.as_str().to_string());
                new_refs.push(format!("{NEW}{rest}"));
            }
        }
    }
    if old_refs.is_empty() {
        return;
    }
    let migrated = jsh_store::keyring_store::migrate_legacy_entries(&old_refs, &new_refs);
    let migrated_set: std::collections::HashSet<String> = migrated.into_iter().collect();
    let mut profiles_changed = 0usize;
    for mut p in store.profiles() {
        let mut changed = false;
        if let Some(rest) = p.credential_ref.as_str().strip_prefix(OLD) {
            let nr = format!("{NEW}{rest}");
            if migrated_set.contains(&nr) {
                p.credential_ref = CredentialRef::new(nr);
                changed = true;
            }
        }
        let mut extras = Vec::new();
        for r in &p.extra_credentials {
            if let Some(rest) = r.as_str().strip_prefix(OLD) {
                let nr = format!("{NEW}{rest}");
                if migrated_set.contains(&nr) {
                    extras.push(CredentialRef::new(nr));
                    changed = true;
                    continue;
                }
            }
            extras.push(r.clone());
        }
        p.extra_credentials = extras;
        if changed && store.upsert_profile(&p).is_ok() {
            profiles_changed += 1;
        }
    }
    if profiles_changed > 0 {
        tracing::info!("已迁移 {profiles_changed} 个连接的凭证引用到新命名");
    }
}

/// 一次性迁移：旧 profile 里明文保存的代理密码转存 keyring，profile 只留引用。
/// 已是引用、空密码或写入失败则原样保留，下次启动可重试。
pub fn migrate_plaintext_proxy_passwords(store: &AppStore) {
    let mut migrated = 0usize;
    for mut p in store.profiles() {
        let Some(px) = p.options.proxy.as_mut() else {
            continue;
        };
        let Some(pw) = px.password.as_deref() else {
            continue;
        };
        if pw.is_empty() || pw.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX) {
            continue;
        }
        let pw_owned = pw.to_string();
        let username = px.username.clone().unwrap_or_default();
        let r = CredentialRef::new(format!(
            "{}{}",
            jsh_core::PROXY_PASSWORD_REF_PREFIX,
            p.id.get()
        ));
        if store
            .put_credential(
                &r,
                &Credential {
                    username,
                    secret: Secret::Password(pw_owned),
                },
            )
            .is_ok()
        {
            px.password = Some(r.as_str().to_string());
            if store.upsert_profile(&p).is_ok() {
                migrated += 1;
            }
        }
    }
    if migrated > 0 {
        tracing::info!("已迁移 {migrated} 个连接的代理密码到加密凭证后端");
    }
}

/// 一次性迁移：老版本存在系统 keyring 的凭证复制到默认保险库。
/// 默认后端改为保险库后，若不做这一步，升级用户会看到「所有密码都丢了」。
/// 只复制不删除 keyring 条目，迁移可逆；已存在于保险库的引用不覆盖。
/// 返回成功迁移的条目数。
pub fn migrate_keyring_credentials_to_vault(store: &AppStore, vault: &Vault) -> usize {
    // 懒加载模型下启动时不预解锁：只要凭证引擎就绪（内存 DK 或本地 vault.key 有效），
    // 首次 vault.get 会按需加载 DK；此守卫只排除确实不可用/未初始化的保险库。
    if !vault.is_ready() {
        return 0;
    }
    let keyring = KeyringCredentialStore::new();
    let mut refs: Vec<CredentialRef> = Vec::new();
    for p in store.profiles() {
        refs.push(p.credential_ref.clone());
        refs.extend(p.extra_credentials.iter().cloned());
        if let Some(pw) = p
            .options
            .proxy
            .as_ref()
            .and_then(|px| px.password.as_deref())
        {
            if pw.starts_with(jsh_core::PROXY_PASSWORD_REF_PREFIX) {
                refs.push(CredentialRef::new(pw));
            }
        }
    }
    let mut migrated = 0usize;
    for r in refs {
        // 保险库已有该引用（用户新建/已迁移过）时不覆盖。
        if vault.get(&r).is_ok() {
            continue;
        }
        if let Ok(cred) = keyring.get(&r) {
            if vault.put(&r, &cred).is_ok() {
                migrated += 1;
            }
        }
    }
    if migrated > 0 {
        tracing::info!("已从系统密钥环迁移 {migrated} 条凭证到保险库（原条目保留）");
    }
    migrated
}

/// 无 UI 环境模拟前端 xterm.js 的 DSR（`ESC[6n`）应答：
/// 本地 PTY/cmd.exe 启动时会请求光标位置，收不到应答就一直不输出提示符。
/// 生产 GUI 仍由 xterm.js 自行应答，Rust 侧不抢答。
fn spawn_dsr_responder(bus: Arc<EventBus>, handle: &tokio::runtime::Handle) {
    handle.spawn(async move {
        let mut rx = bus.subscribe();
        loop {
            match rx.recv().await {
                Ok(jsh_protocol::Event::TerminalOutput { session_id, chunk }) => {
                    if let Some(resp) = jsh_pty::dsr_response(&chunk) {
                        let _ = bus.try_send_command(jsh_protocol::Command::WritePty {
                            session_id,
                            data: resp,
                        });
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
    let force_local = args.iter().any(|a| a == "--local");
    let smoke = args.iter().any(|a| a == "--smoke");
    let ssh_connect = args.iter().any(|a| a == "--ssh-connect");
    let verify = args.iter().any(|a| a == "--verify");
    let selftest_mode = args.iter().any(|a| a == "--selftest");
    let mcp_server = args.iter().any(|a| a == "--mcp-server");
    // MCP 启动授权：默认只读；--mcp-allow / JSH_MCP_ALLOW 显式放行写/危险工具。
    // 参数错误直接退出（stdout 是 JSON-RPC 协议流，错误只写 stderr）。
    let mcp_grants =
        match mcp_grants::McpGrants::parse(&args, std::env::var("JSH_MCP_ALLOW").ok().as_deref()) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("MCP 授权参数错误: {e}");
                std::process::exit(2);
            }
        };

    // 程序自身目录（exe 同级）：所有数据统一放在其下的 data/，不再写用户目录。
    let program_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    // 持久化：SQLite 存配置/连接；凭证优先入系统 keyring，
    // keyring 不可用时入主口令保险库（Argon2id + AES-GCM 加密落盘）。
    // smoke / selftest 仍用临时目录，避免污染真实数据。
    let data_dir = if selftest_mode {
        std::env::temp_dir().join(format!("jokershell-selftest-{}", std::process::id()))
    } else if smoke {
        std::env::temp_dir().join(format!("jokershell-smoke-{}", std::process::id()))
    } else {
        program_dir.join("data")
    };
    let _ = std::fs::create_dir_all(&data_dir);
    // RDP 剪贴板文件落地目录（jsh-rdp 后端读取该环境变量，默认系统临时目录）。
    std::env::set_var("JSH_RDP_DROP_DIR", data_dir.join("rdp-drop"));
    // 全局日志：默认 ERROR 级别；从 cmd 启动会自动附加父控制台打印，
    // 同时按日期写文件日志（ERROR 另存一份），panic 也会被记录。
    let log_filter = logging::init(&data_dir);
    tracing::info!("JokerShell 启动（Tauri 2 + WebView），日志级别={log_filter}");
    let db_path = data_dir.join("jokershell.db");
    // 审计日志放在程序自身目录下的 logs/yyyy-mm-dd/hh/，不写数据目录。
    let audit = Arc::new(audit::AuditLogger::new(program_dir.join("logs")));

    // 旧版数据迁移：先把用户目录下的旧库/known_hosts/DK 拷到 data/，再做凭证引用/keyring
    // 改名（不覆盖已存在的新库）。自检/冒烟用临时目录，MCP 服务端模式不做隐式迁移。
    if legacy_copy_enabled(selftest_mode, smoke, mcp_server) {
        copy_legacy_files(&data_dir, &db_path);
    }

    // 凭证后端选择：
    // 1) 自检模式：SQLite + 内存凭证，绝不碰系统 keyring / 用户保险库；
    // 2) 默认：主口令保险库（Argon2id + AES-GCM 加密落盘 SQLite），首次启动前端强制弹框设主口令；
    // 3) 显式 JSH_CREDENTIAL_BACKEND=keyring 且系统 keyring 可用时，才走 OS 凭据库（兼容旧数据）。
    let (store, vault): (Option<Arc<AppStore>>, Option<Arc<Vault>>) = if selftest_mode {
        let store = match SqliteStore::open(&db_path) {
            Ok(sqlite) => {
                let sqlite = Arc::new(sqlite);
                Some(Arc::new(AppStore::new(
                    sqlite.clone(),
                    sqlite,
                    Arc::new(InMemoryCredentialStore::default()),
                )))
            }
            Err(e) => {
                tracing::warn!("自检打开 SQLite 失败: {e}");
                None
            }
        };
        (store, None)
    } else {
        let sqlite = match SqliteStore::open(&db_path) {
            Ok(s) => Some(Arc::new(s)),
            Err(e) => {
                tracing::warn!("打开主数据库失败: {e}");
                None
            }
        };
        if let Some(sqlite) = sqlite {
            // 默认走保险库；仅显式 JSH_CREDENTIAL_BACKEND=keyring 时才尝试 OS 凭据库。
            let prefer_keyring = std::env::var("JSH_CREDENTIAL_BACKEND")
                .map(|v| v.eq_ignore_ascii_case("keyring"))
                .unwrap_or(false);
            if prefer_keyring && KeyringCredentialStore::available() {
                let creds: Arc<dyn jsh_core::CredentialStore> =
                    Arc::new(KeyringCredentialStore::new());
                (
                    Some(Arc::new(AppStore::new(sqlite.clone(), sqlite, creds))),
                    None,
                )
            } else {
                // 凭证按需解密：DK 存在本地 data/vault.key，首次 get/put 时自动加载并校验，
                // 启动时不再全局解锁；只有首次设置、改主口令、导出凭证才需要主口令。
                // JSH_VAULT_NO_AUTOUNLOCK=1 保留旧语义：禁用懒加载，退回主口令显式解锁。
                let no_auto_unlock = std::env::var("JSH_VAULT_NO_AUTOUNLOCK").is_ok();
                let opened = if no_auto_unlock {
                    Vault::open(&db_path)
                } else {
                    Vault::open_with_dk_file(&db_path, data_dir.join("vault.key"))
                };
                match opened {
                    Ok(v) => {
                        let vault = Arc::new(v);
                        if !vault.is_initialized() {
                            tracing::warn!(
                                "凭证保险库尚未设置主口令：首次启动请在弹框中完成初始化"
                            );
                        } else {
                            // 一次性迁移：老版本把自动解锁 DK 存在 OS keyring。若本地
                            // vault.key 还不存在，尝试采纳 keyring 里的旧 DK——校验通过后
                            // 写入本地密钥文件，之后按需解密，不再需要主口令。
                            if !vault.is_ready() {
                                if let Some(old_key) =
                                    jsh_store::keyring_store::load_auto_unlock_key()
                                {
                                    match vault.try_adopt_key(old_key) {
                                        Ok(true) => tracing::info!(
                                            "已从系统凭据库迁移保险库密钥到本地 data/vault.key"
                                        ),
                                        Ok(false) => tracing::warn!(
                                            "系统凭据库中的旧密钥与保险库不匹配，已忽略"
                                        ),
                                        Err(e) => tracing::warn!("迁移旧密钥失败: {e}"),
                                    }
                                }
                            }
                        }
                        if let Ok(pass) = std::env::var("JSH_VAULT_PASS") {
                            // CI/headless 可用环境变量显式解锁；口令错误仅告警，不阻断启动。
                            if let Err(e) = vault.unlock(&pass) {
                                tracing::warn!("JSH_VAULT_PASS 解锁失败: {e}");
                            }
                        }
                        let creds: Arc<dyn jsh_core::CredentialStore> = vault.clone();
                        (
                            Some(Arc::new(AppStore::new(sqlite.clone(), sqlite, creds))),
                            Some(vault),
                        )
                    }
                    Err(e) => {
                        tracing::warn!("打开主口令保险库失败: {e}");
                        (None, None)
                    }
                }
            }
        } else {
            (None, None)
        }
    };

    // 一次性把旧命名的凭证引用/keyring 条目迁到新命名；运行中不再兼容旧服务。
    // 自检用全新临时库，跳过 keyring 迁移。
    if let Some(s) = &store {
        if credential_migration_enabled(selftest_mode, mcp_server) {
            migrate_credential_refs(s);
            migrate_plaintext_proxy_passwords(s);
            // 默认保险库：把老版本留在系统 keyring 的凭证复制过来，避免升级后「密码全丢」。
            if let Some(v) = &vault {
                migrate_keyring_credentials_to_vault(s, v);
            }
        }
    }

    // 已知主机指纹持久化（TOFU + 变更告警）。
    let verifier = Arc::new(
        KnownHostsStore::open(data_dir.join("known_hosts")).expect("打开已知主机文件失败"),
    );

    // 若有持久化 store 且没有任何 profile，插入一条本地 shell profile（保证首启可用）。
    if let Some(s) = &store {
        if s.profiles().is_empty() {
            let mut p = ConnectionProfile::new("Local Shell", Protocol::Local, "localhost", 0);
            if let Ok(id) = s.allocate_profile_id() {
                p.id = id;
            }
            p.credential_ref = CredentialRef::new("jokershell:local");
            let _ = s.upsert_profile(&p);
            let _ = s.put_credential(
                &p.credential_ref,
                &Credential {
                    username: "local".into(),
                    secret: Secret::Password(String::new()),
                },
            );
        }
    }

    // local_only 现在只表示显式的 --local 强制本地模式。
    // 是否对 SSH 降级不再在启动时按“是否已有 SSH profile”算一次（那样运行中新建 SSH
    // profile 后立即连接仍会被降级成本机 shell）；判断下沉到 runtime::open_session，
    // 基于该 profile 实际配置的 host/port 动态决定。
    let local_only = force_local;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("创建 tokio 运行时失败");
    let bus = Arc::new(EventBus::new(256));

    // ── 公共初始化：GUI 与 --mcp-server 共享同一套 Store / Bus / SessionManager / Runtime ──
    // 关键：MCP 模式也必须有完整的 AppRuntime，否则 mcp_server.rs 经 EventBus 投递的
    // OpenSession / WritePty / CloseSession 命令没有任何消费者（原实现的根本缺陷）。
    let sessions = Arc::new(SessionManager::new());
    let runtime = Arc::new(AppRuntime::new(
        bus.clone(),
        store.clone(),
        verifier.clone(),
        sessions.clone(),
        shell.to_string(),
        local_only,
        data_dir.clone(),
        audit.clone(),
    ));
    runtime.restore_layout();

    // 加载设置：AI 供应商热更新（日志也走 stderr，不污染 MCP 的 stdout）。
    let app_settings = AppSettings::load(store.as_deref());
    audit.configure(&app_settings.logging);
    audit.configure_cleanup(&app_settings.cleanup);
    runtime.reload_ai(&app_settings.ai);
    runtime.reload_graphics(&app_settings.graphics);

    // --mcp-server：作为 MCP 服务端被外部 AI 客户端（Claude/Cursor 等）以 stdio 启动。
    // 无 GUI，但需要与 GUI 等价的 AppState（store / runtime / vault / 会话表），
    // 这样 mcp_caps 才能直接复用命令层的 *_impl。
    if mcp_server {
        // 无 GUI 时必须模拟前端 DSR 应答，否则本地 shell 会卡在等光标位置。
        spawn_dsr_responder(bus.clone(), rt.handle());
        // 与 GUI 一样启动命令消费循环；命令处理在独立 tokio task 中执行。
        let loop_rt = runtime.clone();
        rt.spawn(async move { loop_rt.run().await });
        // 本地 PTY 输出泵：read_terminal 读取的网格文本依赖它持续填充。
        let pump = runtime.clone();
        rt.spawn(async move {
            loop {
                pump.pump_local().await;
                pump.reap_dead_sessions().await;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let mcp_state = Arc::new(AppState {
            bus: bus.clone(),
            runtime: runtime.clone(),
            store: store.clone(),
            vault: vault.clone(),
            data_dir: data_dir.clone(),
            active_sid: Arc::new(Mutex::new(None)),
            audit: audit.clone(),
            ftp_sessions: Arc::new(DashMap::new()),
            smb_sessions: Arc::new(DashMap::new()),
            gfx_hub: Arc::new(gfx_hub::GfxHub::default()),
            known_hosts: verifier.clone(),
            transfers: runtime.transfers(),
            mcp_http: Arc::new(mcp_http::McpHttpManager::default()),
        });
        let server = Arc::new(jsh_mcp::server::JshMcpServer::new(Arc::new(
            mcp_server::AppBackend::new(mcp_state),
        )));
        mcp_grants.apply(&server);
        // 审计落盘：MCP 进程没有 GUI，独立 JSONL 文件是主要审计出口。
        let audit_path = data_dir.join("logs").join("mcp-audit.log");
        if let Err(e) = server.set_audit_file(&audit_path) {
            tracing::warn!("无法写入 MCP 审计文件 {}: {e}", audit_path.display());
        }
        // 授权决定本身也要可审计（不只是工具调用）。
        server.record_audit(
            "server.startup",
            jsh_mcp::AuthDecision::Allowed,
            &mcp_grants.describe(),
        );
        tracing::info!(
            "MCP 服务端授权: {}；审计文件 {}",
            mcp_grants.describe(),
            audit_path.display()
        );
        // stdout 只用于 JSON-RPC，日志已在开头重定向到 stderr。
        let code = rt.block_on(server.run_stdio());
        std::process::exit(if code.is_ok() { 0 } else { 1 });
    }

    // GUI 模式：设置里的 MCP 自动连接（MCP 服务端模式自身不需要再连别的 MCP）。
    {
        let runtime = runtime.clone();
        let servers = app_settings.mcp_servers.clone();
        rt.spawn(async move { runtime.mcp_autostart(&servers).await });
    }

    // --selftest：无 UI 应用层全功能自检（先跑协议级 verify，再跑应用层矩阵）。
    // 与 GUI 完全相同的命令消费循环 + 本地 PTY 输出泵，因此覆盖 UI 实际走的同一条链路；
    // 全程不注入鼠标/键盘事件，不会抢占用户光标。
    if selftest_mode {
        let state = AppState {
            bus: bus.clone(),
            runtime: runtime.clone(),
            store: store.clone(),
            vault: vault.clone(),
            data_dir: data_dir.clone(),
            active_sid: Arc::new(Mutex::new(None)),
            audit: audit.clone(),
            ftp_sessions: Arc::new(DashMap::new()),
            smb_sessions: Arc::new(DashMap::new()),
            gfx_hub: Arc::new(gfx_hub::GfxHub::default()),
            known_hosts: verifier.clone(),
            transfers: runtime.transfers(),
            mcp_http: Arc::new(mcp_http::McpHttpManager::default()),
        };
        let rt_loop = runtime.clone();
        rt.spawn(async move { rt_loop.run().await });
        let rt_pump = runtime.clone();
        rt.spawn(async move {
            loop {
                rt_pump.pump_local().await;
                rt_pump.reap_dead_sessions().await;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let dir = data_dir.clone();
        let code = rt.block_on(async move {
            println!("===== 第一阶段：协议 / 传输 / 转发级验证 =====");
            let verify_code = verify::run().await;
            println!();
            println!("===== 第二阶段：应用层全功能自检 =====");
            let st_code = selftest::run(state, dir).await;
            if verify_code == 0 && st_code == 0 {
                0
            } else {
                1
            }
        });
        std::process::exit(code);
    }

    // --verify：真机全功能验证（Docker 服务矩阵，无 UI 交互）。
    if verify {
        let rt2 = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let code = rt2.block_on(verify::run());
        std::process::exit(code);
    }

    // --ssh-connect：真实 SSH 连接自检（供 Docker 测试脚本调用，无 UI 交互）。
    if ssh_connect {
        let host = std::env::var("NEXATERM_TEST_SSH_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let port: u16 = std::env::var("NEXATERM_TEST_SSH_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2222);
        let user = std::env::var("NEXATERM_TEST_SSH_USER").unwrap_or_else(|_| "testuser".into());
        let pass = std::env::var("NEXATERM_TEST_SSH_PASS").unwrap_or_else(|_| "testpass".into());
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ok = rt2.block_on(async { ssh_connect_probe(&host, port, &user, &pass).await });
        println!("SSH_CONNECT_RESULT: {}", if ok { "PASS" } else { "FAIL" });
        std::process::exit(if ok { 0 } else { 6 });
    }

    let rt_loop = runtime.clone();
    rt.spawn(async move { rt_loop.run().await });

    // 本地 PTY 输出泵：每 20ms 轮询一次。
    let rt_pump = runtime.clone();
    rt.spawn(async move {
        loop {
            rt_pump.pump_local().await;
            rt_pump.reap_dead_sessions().await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    });

    // --smoke：自动驱动本地 shell → PTY → 网格链路（无 UI 窗口的端到端自检）。
    if smoke {
        spawn_dsr_responder(bus.clone(), rt.handle());
        let bus = bus.clone();
        let rt = runtime.clone();
        let tab = rt.add_tab(TabKind::Terminal, "Local Shell");
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _ = bus.try_send_command(jsh_protocol::Command::OpenSession {
                profile_id: jsh_core::ProfileId(1),
                tab_id: tab,
            });
            std::thread::sleep(std::time::Duration::from_millis(800));
            let cmd = if cfg!(windows) {
                b"echo NEXATERM_SMOKE_OK\r\n".to_vec()
            } else {
                b"echo NEXATERM_SMOKE_OK\n".to_vec()
            };
            let start = std::time::Instant::now();
            let mut sid = None;
            while start.elapsed() < std::time::Duration::from_secs(3) {
                let list = rt.sessions_snapshot();
                if let Some(s) = list.last() {
                    sid = Some(s.id);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if let Some(sid) = sid {
                let _ = bus.try_send_command(jsh_protocol::Command::WritePty {
                    session_id: sid,
                    data: cmd,
                });
            }
            let start = std::time::Instant::now();
            let mut ok = false;
            while start.elapsed() < std::time::Duration::from_secs(5) {
                let text = rt.blocking_terminal_text();
                if text.contains("NEXATERM_SMOKE_OK") {
                    ok = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            println!(
                "SMOKE_RESULT: {}",
                if ok {
                    "PASS - PTY→网格链路正常"
                } else {
                    "FAIL"
                }
            );
            std::process::exit(if ok { 0 } else { 3 });
        });
        // 等待 smoke 线程以进程退出结束（不开窗口）。
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }

    let active_sid: Arc<Mutex<Option<jsh_core::SessionId>>> = Arc::new(Mutex::new(None));
    // 图形帧二进制通道枢纽：命令层注册订阅，事件桥负责推送。
    let gfx_hub = Arc::new(gfx_hub::GfxHub::default());
    let state = AppState {
        bus: bus.clone(),
        runtime: runtime.clone(),
        store: store.clone(),
        vault,
        data_dir: data_dir.clone(),
        // 必须与事件桥共享同一个句柄，否则 AI 命令层读到的永远是 None。
        active_sid: active_sid.clone(),
        audit: audit.clone(),
        ftp_sessions: Arc::new(DashMap::new()),
        smb_sessions: Arc::new(DashMap::new()),
        gfx_hub: gfx_hub.clone(),
        known_hosts: verifier,
        transfers: runtime.transfers(),
        mcp_http: Arc::new(mcp_http::McpHttpManager::default()),
    };

    // GUI 启动时若上次开启了内置 MCP HTTP 服务，自动在当前进程内拉起（复用同一客户端）。
    if app_settings.mcp_http.enabled {
        let state_for_mcp = Arc::new(state.clone());
        let settings_for_mcp = app_settings.clone();
        rt.spawn(async move {
            if let Err(e) = state_for_mcp
                .mcp_http
                .reconcile(state_for_mcp.clone(), &settings_for_mcp)
                .await
            {
                tracing::warn!("启动时自动拉起内置 MCP HTTP 服务失败: {e}");
            }
        });
    }

    // Windows WebView2 内存瘦身：关闭用不到的 Chromium 后台服务/扩展/同步/SmartScreen，
    // 并限制 V8 老生代堆上限，降低空闲与长时间使用时的渲染内存占用（不覆盖用户自定义参数）。
    #[cfg(windows)]
    if std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_none() {
        std::env::set_var(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "--disable-features=msEdgeSmartScreen,Translate,MediaRouter,CalculateNativeWinOcclusion \
             --disable-background-networking --disable-component-update --disable-extensions \
             --disable-sync --js-flags=--max-old-space-size=256",
        );
    }

    let runtime_for_persist = runtime.clone();
    // 主窗口几何持久化：启动恢复大小/位置/最大化，移动/缩放时跟踪，关闭前落盘。
    let window_state = Arc::new(window_state::WindowState::new(&data_dir));
    let window_state_for_events = window_state.clone();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(state)
        .on_window_event(move |window, event| {
            // 拆分窗口被关闭：通知所有窗口把标签接回主窗口（会话本身不关闭）。
            use tauri::{Emitter, Manager};
            if matches!(
                event,
                tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed
            ) {
                tracing::info!(
                    "窗口事件: label={} event={:?} 剩余窗口={}",
                    window.label(),
                    event,
                    window.app_handle().webview_windows().len()
                );
            }
            if matches!(event, tauri::WindowEvent::Destroyed) {
                if let Some(sid) = window.label().strip_prefix("detached-") {
                    if let Ok(sid) = sid.parse::<u32>() {
                        let _ = window
                            .app_handle()
                            .emit("session:reattached", serde_json::json!({ "sid": sid }));
                    }
                }
            }
            // 主窗口：Resized/Moved 跟踪普通几何；关闭前连同最大化标记写盘。
            if window.label() == "main" {
                match event {
                    tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) => {
                        window_state_for_events.track(window);
                    }
                    tauri::WindowEvent::CloseRequested { .. } => {
                        window_state_for_events.save(window);
                    }
                    _ => {}
                }
            }
        })
        // 窗口先隐藏（tauri.conf.json visible=false），页面加载完成后再显示，避免白屏闪烁。
        .on_page_load(|webview, payload| {
            // 只处理主窗口：拆分窗口创建时就是可见的，不能在加载完成时抢焦点。
            if webview.label() == "main"
                && payload.event() == tauri::webview::PageLoadEvent::Finished
            {
                let window = webview.window();
                let _ = window.show();
                let _ = window.set_focus();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_profiles,
            commands::list_jump_candidates,
            commands::read_local_dir,
            commands::local_home_dir,
            commands::list_local_drives,
            commands::open_local_path,
            commands::open_log_dir,
            commands::test_connection,
            commands::quit_app,
            commands::hide_to_tray,
            updater::check_for_update,
            updater::download_update,
            updater::install_downloaded_update,
            updater::open_external_url,
            commands::read_local_file,
            preview::inspect_file,
            commands::write_local_file,
            commands::local_mkdir,
            commands::local_rename,
            commands::local_remove,
            commands::read_remote_file,
            commands::write_remote_file,
            commands::new_local_session,
            commands::create_profile,
            commands::update_profile,
            commands::delete_profile,
            commands::duplicate_profile,
            commands::export_profiles,
            commands::export_legacy_ui_preferences,
            commands::import_profiles,
            commands::save_workspace,
            commands::list_workspaces,
            commands::load_workspace,
            commands::list_serial_ports,
            commands::connect_serial,
            commands::toggle_fav,
            commands::mark_profile_used,
            commands::set_profile_group,
            commands::list_groups,
            commands::connect,
            commands::set_active_session,
            commands::close_session,
            commands::reconnect_session,
            commands::terminal_input,
            commands::resize_terminal,
            commands::set_session_recording,
            commands::get_session_recording_enabled,
            commands::get_session_recording,
            commands::set_metrics_watch,
            commands::set_agent_forwarding,
            commands::get_agent_forwarding,
            commands::list_agent_identities,
            commands::set_ssh_otp,
            commands::list_dir,
            commands::probe_sftp,
            commands::send_input,
            clipboard_files::clipboard_read_files,
            clipboard_files::clipboard_write_files,
            clipboard_files::clipboard_read_text,
            clipboard_files::clipboard_write_text,
            clipboard_files::clipboard_start_file_drag,
            clipboard_files::rdp_share_expand_paths,
            clipboard_files::rdp_validate_drop_paths,
            commands::detach_session,
            commands::request_full_frame,
            commands::gfx_subscribe,
            commands::gfx_unsubscribe,
            commands::set_gfx_viewport,
            commands::gfx_session_spec,
            commands::resize_session_display,
            commands::terminal_text,
            commands::ai_prompt,
            commands::ai_confirm_tool,
            commands::ai_cancel,
            commands::get_settings,
            commands::save_settings,
            commands::import_known_hosts,
            commands::vault_status,
            commands::vault_initialize,
            commands::vault_unlock,
            commands::vault_lock,
            commands::vault_change_passphrase,
            commands::vault_export,
            commands::test_ai,
            commands::list_ai_models,
            commands::start_upload,
            commands::start_download,
            commands::list_transfers,
            commands::pause_transfer,
            commands::resume_transfer,
            commands::cancel_transfer,
            commands::retry_transfer,
            commands::clear_transfers,
            commands::local_copy,
            commands::mcp_connect,
            commands::mcp_disconnect,
            commands::mcp_list_tools,
            commands::mcp_status,
            commands::mcp_call_tool,
            commands::mcp_server_info,
            commands::mcp_http_status,
            commands::mcp_http_apply,
            commands::mcp_http_rotate_token,
            commands::mcp_http_reveal_token,
            commands::mcp_audit_tail,
            commands::add_forward,
            commands::remove_forward,
            commands::list_forwards,
            commands::enable_sudo,
            commands::file_mkdir,
            commands::file_rename,
            commands::file_remove,
            commands::upload_compressed,
            commands::download_compressed,
            ftp::ftp_list_dir,
            ftp::ftp_read_file,
            ftp::ftp_write_file,
            ftp::ftp_remove,
            ftp::ftp_remove_tree,
            ftp::ftp_mkdir,
            ftp::ftp_rename,
            ftp::ftp_quit,
            ftp::ftp_upload,
            ftp::ftp_download,
            ftp::ftp_upload_resume,
            ftp::ftp_download_resume,
            ftp::ftp_upload_tree,
            ftp::ftp_download_tree,
            commands::local_path_info,
            smb::smb_list_shares,
            smb::smb_list_dir,
            smb::smb_read_file,
            smb::smb_write_file,
            smb::smb_mkdir,
            smb::smb_rename,
            smb::smb_remove,
            smb::smb_download_file,
            smb::smb_download_dir,
            smb::smb_upload_file,
            smb::smb_upload_dir,
            smb::smb_restricted_admin_status,
            smb::smb_enable_restricted_admin,
            server_mod::ssh_server_audit_status,
            server_mod::ssh_server_modify,
        ])
        .setup(move |app| {
            use tauri::Manager;
            // 恢复上次的窗口几何；没有记录时按当前屏幕工作区自适应（不超过 90%）。
            if let Some(main) = app.get_webview_window("main") {
                window_state.restore(&main.as_ref().window());
            }
            // 注册系统托盘图标：支持左键恢复主窗口，右键菜单「显示主窗口 / 退出 JokerShell」。
            {
                use tauri::menu::{Menu, MenuItem};
                // 托盘退出不经过窗口 CloseRequested（否则会弹“最小化到托盘/退出”确认），
                // 退出前主动落盘一次主窗口几何，避免丢失大小/位置。
                let window_state_for_tray = window_state.clone();
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
                if let (Ok(show_item), Ok(quit_item)) = (
                    MenuItem::with_id(app, "tray_show", "显示 JokerShell", true, None::<&str>),
                    MenuItem::with_id(app, "tray_quit", "退出 JokerShell", true, None::<&str>),
                ) {
                    if let Ok(menu) = Menu::with_items(app, &[&show_item, &quit_item]) {
                        let mut builder = TrayIconBuilder::with_id("main-tray")
                            .tooltip("JokerShell — 远程连接工作台")
                            .menu(&menu)
                            // Linux AppIndicator 仅支持点击弹出菜单；Windows/macOS 左键直接恢复主窗口。
                            .show_menu_on_left_click(cfg!(target_os = "linux"))
                            .on_menu_event(move |app, ev| match ev.id().as_ref() {
                                "tray_show" => {
                                    if let Some(w) = app.get_webview_window("main") {
                                        let _ = w.unminimize();
                                        let _ = w.show();
                                        let _ = w.set_focus();
                                    }
                                }
                                "tray_quit" => {
                                    if let Some(w) = app.get_webview_window("main") {
                                        let win = w.as_ref().window();
                                        window_state_for_tray.save(&win);
                                    }
                                    app.exit(0);
                                }
                                _ => {}
                            })
                            .on_tray_icon_event(|tray, ev| {
                                if let TrayIconEvent::Click {
                                    button: MouseButton::Left,
                                    button_state: MouseButtonState::Up,
                                    ..
                                } = ev
                                {
                                    let app = tray.app_handle();
                                    if let Some(w) = app.get_webview_window("main") {
                                        let _ = w.unminimize();
                                        let _ = w.show();
                                        let _ = w.set_focus();
                                    }
                                }
                            });
                        if let Some(icon) = app.default_window_icon() {
                            builder = builder.icon(icon.clone());
                        }
                        if let Err(e) = builder.build(app) {
                            tracing::warn!("创建系统托盘图标失败: {e}");
                        }
                    }
                }
            }
            // 兜底：页面加载失败时窗口保持隐藏会变成“无界面进程”，8 秒后强制显示。
            let fallback = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(8));
                let h = fallback.clone();
                let inside = h.clone();
                let _ = h.run_on_main_thread(move || {
                    if let Some(win) = inside.get_webview_window("main") {
                        let _ = win.show();
                    }
                });
            });
            let handle = app.handle().clone();
            // 事件桥：EventBus → 前端。
            bridge::spawn_event_bridge(
                handle.clone(),
                bus.clone(),
                runtime.clone(),
                store.clone(),
                active_sid.clone(),
                audit.clone(),
                gfx_hub.clone(),
            );
            // 监控采样线程。
            bridge::spawn_metrics_thread(handle);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("JokerShell 构建失败");

    // 显式接管 RunEvent：诊断“窗口全关但进程不退出”时能区分
    // “事件循环没有请求退出”与“退出后清理阶段卡住”。
    tracing::info!("Tauri 事件循环启动");
    app.run(|_app, event| match event {
        tauri::RunEvent::ExitRequested { code, .. } => {
            tracing::info!("Tauri ExitRequested: code={code:?}");
        }
        tauri::RunEvent::Exit => tracing::info!("Tauri RunEvent::Exit"),
        _ => {}
    });
    tracing::info!("Tauri 事件循环已退出，开始持久化布局");
    runtime_for_persist.persist_layout();
    tracing::info!("退出流程完成");
}
/// 真实 SSH 连接自检：profile → 内存凭证 → russh → PTY → 执行命令 → 校验回显。
async fn ssh_connect_probe(host: &str, port: u16, user: &str, pass: &str) -> bool {
    use jsh_core::Credential;
    use jsh_pty::TerminalGrid;
    use jsh_ssh::SshEvent;

    let mut profile = ConnectionProfile::new("docker-ssh", Protocol::Ssh, host, port);
    profile.credential_ref = CredentialRef::new("docker-ssh");
    let cred = Credential {
        username: user.into(),
        secret: Secret::Password(pass.into()),
    };

    let mut session = match jsh_ssh::SshSession::connect(&profile, &cred, 80, 24).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("SSH 连接失败: {e}");
            return false;
        }
    };
    let mut events = session.take_event_stream();
    let mut grid = TerminalGrid::new(80, 24);

    // 写入探测命令（等 shell 就绪片刻）。
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    if session
        .write(b"echo NEXATERM_SSH_PROBE_OK\n")
        .await
        .is_err()
    {
        return false;
    }

    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(10) {
        if session.pump().await.unwrap_or(false) {
            if let Ok(SshEvent::Data(bytes)) = events.try_recv() {
                grid.advance(&bytes);
            }
        } else {
            break;
        }
        if grid.to_plain_text().contains("NEXATERM_SSH_PROBE_OK") {
            let _ = session.close().await;
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let _ = session.close().await;
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_mode_skips_implicit_legacy_migrations() {
        // 回归 BUG-8：--mcp-server 不得复制旧数据或改写凭证引用。
        assert!(!legacy_copy_enabled(false, false, true));
        assert!(!credential_migration_enabled(false, true));
        // GUI 正常启动仍迁移；自检/冒烟保持隔离。
        assert!(legacy_copy_enabled(false, false, false));
        assert!(credential_migration_enabled(false, false));
        assert!(!legacy_copy_enabled(true, false, false));
        assert!(!legacy_copy_enabled(false, true, false));
        assert!(!credential_migration_enabled(true, false));
    }
}
