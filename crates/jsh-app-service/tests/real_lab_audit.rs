//! Independent, from-scratch real-protocol E2E audit against the live WSL Docker
//! lab (SSH/SFTP, FTP, FTPS, SMB, Telnet, VNC, Ollama) and the live Windows RDP VM
//! (192.168.90.139:3389 & :445, administrator / 123456).
//!
//! Marked `#[ignore]` so ordinary offline `cargo test` stays hermetic.
//! Run explicitly with:
//!   cargo test --offline -p jsh-app-service --test real_lab_audit -- --ignored --nocapture

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsh_app_service::{init_service_started, AppService, NewConnection, ServiceOptions};
use jsh_core::InputEvent;
use jsh_protocol::Event;

fn fresh_service(name: &str) -> (Arc<AppService>, std::path::PathBuf) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "jsh-real-lab-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp data dir");
    let mut opts = ServiceOptions::new(dir.clone());
    opts.init_logging = false;
    opts.migrate_legacy_app_data = false;
    opts.run_legacy_migrations = false;
    opts.start_mcp_http = false;
    opts.ensure_default_local_profile = false;
    let svc = init_service_started(opts, &tokio::runtime::Handle::current())
        .expect("init_service_started");
    svc.vault_initialize("audit-pass-123").expect("vault_initialize");
    (svc, dir)
}

fn base_conn(name: &str, kind: i32, host: &str, port: u16) -> NewConnection {
    NewConnection {
        name: name.to_string(),
        kind,
        host: host.to_string(),
        port: port.to_string(),
        ..Default::default()
    }
}

async fn wait_next_session_ready(
    rx: &mut tokio::sync::broadcast::Receiver<Event>,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err("timeout waiting SessionReady".into());
        }
        match tokio::time::timeout(rem, rx.recv()).await {
            Ok(Ok(Event::SessionReady { session_id, .. })) => {
                return Ok(session_id.0.to_string());
            }
            Ok(Ok(Event::Error { error, .. })) => {
                return Err(format!("Session error: {error}"));
            }
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(e)) => return Err(format!("bus closed: {e}")),
            Err(_) => return Err("timeout waiting SessionReady".into()),
        }
    }
}

async fn wait_output_contains(
    rx: &mut tokio::sync::broadcast::Receiver<Event>,
    sid: &str,
    needle: &str,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = String::new();
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err(format!("timeout waiting output '{needle}', got: {buf:?}"));
        }
        match tokio::time::timeout(rem, rx.recv()).await {
            Ok(Ok(Event::TerminalOutput { session_id, chunk }))
                if session_id.0.to_string() == sid =>
            {
                buf.push_str(&String::from_utf8_lossy(&chunk));
                if buf.contains(needle) {
                    return Ok(buf);
                }
            }
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(e)) => return Err(format!("bus closed: {e}")),
            Err(_) => return Err(format!("timeout waiting output '{needle}', got: {buf:?}")),
        }
    }
}

async fn wait_frame(
    rx: &mut tokio::sync::broadcast::Receiver<Event>,
    sid: &str,
    timeout: Duration,
) -> Result<(u16, u16, usize, usize), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err(format!("timeout waiting FrameUpdated for sid {sid}"));
        }
        match tokio::time::timeout(rem, rx.recv()).await {
            Ok(Ok(Event::FrameUpdated {
                session_id,
                fb_width,
                fb_height,
                rgba,
                ..
            })) if session_id.0.to_string() == sid
                && fb_width > 0
                && fb_height > 0
                && !rgba.is_empty() =>
            {
                let nonzero = rgba.iter().filter(|&&b| b != 0).count();
                return Ok((fb_width, fb_height, rgba.len(), nonzero));
            }
            Ok(Ok(Event::Error { error, .. })) => {
                return Err(format!("graphics session error: {error}"));
            }
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(e)) => return Err(format!("bus closed: {e}")),
            Err(_) => return Err(format!("timeout waiting FrameUpdated for sid {sid}")),
        }
    }
}

#[tokio::test]
#[ignore]
async fn real_lab_all_protocols_e2e() {
    let (svc, dir) = fresh_service("all");
    let mut rx = svc.subscribe_events();

    // 1. SSH + SFTP + concurrent duplicate + in-place reconnect
    println!("=== 1. SSH + SFTP + Duplicate + Reconnect ===");
    let mut ssh_c = base_conn("lab-ssh", 0, "127.0.0.1", 2222);
    ssh_c.username = "tester".into();
    ssh_c.password = "testpass".into();
    let ssh_p = svc.create_profile(ssh_c).expect("create ssh");
    svc.connect(&ssh_p.id).await.expect("connect ssh 1");
    let sid1 = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("ssh 1 ready");
    svc.terminal_input(&sid1, "echo JSH_AUDIT_SSH1 && whoami\n")
        .await
        .expect("send ssh1");
    wait_output_contains(&mut rx, &sid1, "JSH_AUDIT_SSH1", Duration::from_secs(10))
        .await
        .expect("ssh1 output");
    // Open duplicate concurrent SSH session
    svc.connect(&ssh_p.id).await.expect("connect ssh 2");
    let sid2 = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("ssh 2 ready");
    assert_ne!(sid1, sid2, "duplicate SSH must have distinct SID");
    // Verify BOTH sessions remain alive and responsive
    svc.terminal_input(&sid1, "echo STILL_ALIVE_1\n")
        .await
        .expect("send ssh1 after dup");
    wait_output_contains(&mut rx, &sid1, "STILL_ALIVE_1", Duration::from_secs(10))
        .await
        .expect("ssh1 still alive");
    svc.terminal_input(&sid2, "echo STILL_ALIVE_2\n")
        .await
        .expect("send ssh2");
    wait_output_contains(&mut rx, &sid2, "STILL_ALIVE_2", Duration::from_secs(10))
        .await
        .expect("ssh2 alive");
    // SFTP write + read
    svc.write_remote_file(&sid1, "/tmp/jsh_real_audit.txt", "hello_sftp_audit")
        .await
        .expect("sftp write");
    let fc = svc
        .read_remote_file(&sid1, "/tmp/jsh_real_audit.txt")
        .await
        .expect("sftp read");
    assert_eq!(fc.content.trim(), "hello_sftp_audit");
    // Reconnect sid1 in-place
    svc.reconnect_session(&sid1, &ssh_p.id, "1")
        .await
        .expect("reconnect ssh1");
    let sid1_re = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("ssh1 reconnected");
    assert_eq!(sid1, sid1_re, "reconnect must reuse SID");
    println!("[PASS] SSH/SFTP + Duplicate + Reconnect (sid1={sid1}, sid2={sid2})");

    // 2. FTP + download resume
    println!("=== 2. FTP + Download Resume ===");
    let mut ftp_c = base_conn("lab-ftp", 4, "127.0.0.1", 2121);
    ftp_c.username = "tester".into();
    ftp_c.password = "testpass".into();
    let ftp_p = svc.create_profile(ftp_c).expect("create ftp");
    svc.connect(&ftp_p.id).await.expect("connect ftp");
    let ftp_sid = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("ftp ready");
    let entries = svc.ftp_list_dir(&ftp_sid, Some("/")).await.expect("ftp list");
    println!("  FTP root entries: {}", entries.entries.len());
    let payload = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\n".repeat(40);
    svc.ftp_write_file(&ftp_sid, "/jsh_resume_test.txt", &payload)
        .await
        .expect("ftp write");
    let local_partial = dir.join("ftp_partial.txt");
    std::fs::write(&local_partial, &payload.as_bytes()[..100]).expect("write partial");
    let dl = svc
        .ftp_download_resume(
            &ftp_sid,
            "/jsh_resume_test.txt",
            local_partial.to_str().unwrap(),
            Some(true),
        )
        .await
        .expect("ftp download resume");
    let got = std::fs::read_to_string(&local_partial).expect("read resumed");
    assert_eq!(got, payload, "FTP resumed file content mismatch");
    assert_eq!(dl.resumed_from, 100, "FTP should resume from 100 bytes");
    let _ = svc.ftp_remove(&ftp_sid, "/jsh_resume_test.txt").await;
    println!("[PASS] FTP + Download Resume (resumed_from={})", dl.resumed_from);

    // 3. FTPS (explicit TLS)
    println!("=== 3. FTPS Explicit TLS ===");
    let mut ftps_c = base_conn("lab-ftps", 4, "127.0.0.1", 2122);
    ftps_c.username = "tester".into();
    ftps_c.password = "testpass".into();
    ftps_c.ftps = true;
    ftps_c.ftps_accept_invalid_certs = true;
    let ftps_p = svc.create_profile(ftps_c).expect("create ftps");
    svc.connect(&ftps_p.id).await.expect("connect ftps");
    let ftps_sid = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("ftps ready");
    let ftps_entries = svc.ftp_list_dir(&ftps_sid, Some("/")).await.expect("ftps list");
    println!("[PASS] FTPS Explicit TLS (entries={})", ftps_entries.entries.len());

    // 4. SMB Docker (127.0.0.1:1445, share jsh)
    println!("=== 4. SMB Docker ===");
    let mut smb_c = base_conn("lab-smb", 5, "127.0.0.1", 1445);
    smb_c.username = "tester".into();
    smb_c.password = "testpass".into();
    smb_c.smb_share = "jsh".into();
    let smb_p = svc.create_profile(smb_c).expect("create smb");
    svc.connect(&smb_p.id).await.expect("connect smb");
    let smb_sid = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("smb ready");
    let hello = svc
        .smb_read_file(&smb_sid, "hello.txt")
        .await
        .expect("smb read hello.txt");
    assert!(
        hello.content.contains("hello from smb lab"),
        "smb content: {}",
        hello.content
    );
    svc.smb_write_file(&smb_sid, "upload/audit_smb.txt", "smb_ok_123")
        .await
        .expect("smb write");
    let back = svc
        .smb_read_file(&smb_sid, "upload/audit_smb.txt")
        .await
        .expect("smb read back");
    assert_eq!(back.content.trim(), "smb_ok_123");
    let _ = svc.smb_remove(&smb_sid, "upload/audit_smb.txt").await;
    println!("[PASS] SMB Docker read/write/remove");

    // 5. SMB on RDP VM (192.168.90.139:445) Restricted Admin query
    println!("=== 5. SMB RDP VM Restricted Admin ===");
    let mut smb_vm = base_conn("vm-smb", 5, "192.168.90.139", 445);
    smb_vm.username = "administrator".into();
    smb_vm.password = "123456".into();
    smb_vm.smb_share = "C$".into();
    let smb_vm_p = svc.create_profile(smb_vm).expect("create smb vm");
    svc.connect(&smb_vm_p.id).await.expect("connect smb vm");
    let smb_vm_sid = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("smb vm ready");
    let ram = svc
        .smb_restricted_admin_status(&smb_vm_sid)
        .await
        .expect("smb restricted admin status");
    println!("[PASS] SMB VM Restricted Admin status: {:?}", ram);

    // 6. Telnet (127.0.0.1:2323)
    println!("=== 6. Telnet ===");
    let tel_c = base_conn("lab-telnet", 3, "127.0.0.1", 2323);
    let tel_p = svc.create_profile(tel_c).expect("create telnet");
    svc.connect(&tel_p.id).await.expect("connect telnet");
    let tel_sid = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("telnet ready");
    svc.terminal_input(&tel_sid, "echo JSH_TELNET_E2E_OK\n")
        .await
        .expect("send telnet");
    wait_output_contains(&mut rx, &tel_sid, "JSH_TELNET_E2E_OK", Duration::from_secs(10))
        .await
        .expect("telnet output");
    println!("[PASS] Telnet echo");

    // 7. VNC (127.0.0.1:5901, vncpass)
    println!("=== 7. VNC ===");
    let mut vnc_c = base_conn("lab-vnc", 2, "127.0.0.1", 5901);
    vnc_c.password = "vncpass".into();
    let vnc_p = svc.create_profile(vnc_c).expect("create vnc");
    svc.connect(&vnc_p.id).await.expect("connect vnc");
    let vnc_sid = wait_next_session_ready(&mut rx, Duration::from_secs(15))
        .await
        .expect("vnc ready");
    let (vw, vh, vlen, _vnz) = wait_frame(&mut rx, &vnc_sid, Duration::from_secs(15))
        .await
        .expect("vnc frame");
    svc.send_input(
        &vnc_sid,
        InputEvent::KeyDown {
            code: 0x0061,
            modifiers: 0,
            extended: false,
        },
        "vnc",
    )
    .await
    .expect("vnc key");
    println!("[PASS] VNC real frame {vw}x{vh} ({vlen}B) + key");

    // 8. RDP VM (192.168.90.139:3389, administrator/123456)
    println!("=== 8. RDP VM (192.168.90.139:3389) ===");
    let mut rdp_c = base_conn("vm-rdp", 1, "192.168.90.139", 3389);
    rdp_c.username = "administrator".into();
    rdp_c.password = "123456".into();
    let rdp_p = svc.create_profile(rdp_c).expect("create rdp");
    svc.connect(&rdp_p.id).await.expect("connect rdp");
    let rdp_sid = wait_next_session_ready(&mut rx, Duration::from_secs(20))
        .await
        .expect("rdp ready");
    let (rw, rh, rlen, rnz) = wait_frame(&mut rx, &rdp_sid, Duration::from_secs(20))
        .await
        .expect("rdp frame");
    assert!(rnz > 0, "RDP frame must contain non-zero pixels");
    svc.send_input(
        &rdp_sid,
        InputEvent::MouseMove { x: 100, y: 100 },
        "rdp",
    )
    .await
    .expect("rdp pointer");
    svc.send_input(
        &rdp_sid,
        InputEvent::Clipboard("jsh_rdp_clip_test".into()),
        "rdp",
    )
    .await
    .expect("rdp clipboard");
    println!("[PASS] RDP VM real frame {rw}x{rh} ({rlen}B, nonzero={rnz}) + pointer + clipboard");

    // 9. Ollama AI (127.0.0.1:11434)
    println!("=== 9. Ollama AI ===");
    let mut settings = svc.get_settings();
    settings.ai.enabled = true;
    settings.ai.provider = Some(jsh_ai::AiProviderConfig::Ollama(jsh_ai::OllamaConfig {
        base_url: "http://127.0.0.1:11434".into(),
        model: "qwen2.5:0.5b".into(),
        ..Default::default()
    }));
    let ai_res = svc.test_ai(settings).await;
    println!("[INFO] Ollama test_ai result: {:?}", ai_res);
    assert!(ai_res.is_ok(), "Ollama test_ai failed: {:?}", ai_res);
    println!("[PASS] Ollama AI test connection");

    // Cleanly disconnect all open sessions before shutting down service
    for sid in [&sid1, &sid2, &ftp_sid, &ftps_sid, &smb_sid, &smb_vm_sid, &tel_sid, &vnc_sid, &rdp_sid] {
        let _ = svc.close_session(sid).await;
    }
    svc.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
