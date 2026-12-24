//! 监控面板指标采集（后端）。
//!
//! - LOCAL 会话：复用 sysinfo 采集本机指标。
//! - SSH 会话：在已认证的 SSH 会话上执行**只读** Linux /proc + coreutils 命令，
//!   解析成与本机相同的 JSON 字段（electerm 风格）。
//! - 所有指标事件 `metrics` 的 payload 都带 `sid`（number），前端按 sid 索引。
//! - 无 GUI（MCP / selftest）时未安装 AppHandle，采集任务不会启动。
//! - 仅当前端打开该会话的监控面板时采集（按 sid 订阅开关），避免后台长期轮询拖慢终端。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use jsh_core::SessionId;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::runtime::{exec_on_handle, SshHandle};

/// 指标事件出口（由桌面壳注入：Tauri emit / Slint 回调 / 原生事件队列）。
/// 参数为 `(sid, payload)`，payload 已包含 `sid` 字段。
pub type MetricsSink = Arc<dyn Fn(SessionId, Value) + Send + Sync>;

/// GUI 启动时由外壳注入；一次性写入，之后只读。
static METRICS_SINK: OnceLock<MetricsSink> = OnceLock::new();

/// 安装指标事件出口。重复调用仅首次生效。
pub fn install_sink(sink: MetricsSink) {
    let _ = METRICS_SINK.set(sink);
}

/// 是否已安装指标事件出口（无外壳/无 UI 时为 false，采集任务不会启动）。
pub fn enabled() -> bool {
    METRICS_SINK.get().is_some()
}

/// 推送带 sid 的指标事件。sid 由调用方给出，覆盖 payload 中可能存在的同名字段。
pub fn emit_metrics(sid: SessionId, mut payload: Value) {
    let Some(sink) = METRICS_SINK.get() else {
        return;
    };
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("sid".to_string(), json!(sid.get()));
    }
    sink(sid, payload);
}

// ─────────────────────────── 监视订阅开关（按 sid） ───────────────────────────

type WatchEntry = (u64, watch::Sender<bool>);
static WATCHES: OnceLock<Mutex<HashMap<SessionId, WatchEntry>>> = OnceLock::new();
static WATCH_SEQ: AtomicU64 = AtomicU64::new(1);

fn watches() -> &'static Mutex<HashMap<SessionId, WatchEntry>> {
    WATCHES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 为会话注册监控开关（新会话初始关闭；同一 sid 重连时继承旧订阅状态，
/// 避免监控面板保持打开时重连后没人再发 set_metrics_watch(true) 而停止刷新）。
/// 同步注册可避免前端打开面板时任务尚未启动的竞态。
fn register_watch(sid: SessionId) -> (u64, watch::Receiver<bool>) {
    let mut map = watches().lock().unwrap_or_else(|e| e.into_inner());
    let initial = map.get(&sid).is_some_and(|(_, tx)| *tx.borrow());
    let (tx, rx) = watch::channel(initial);
    let id = WATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    map.insert(sid, (id, tx));
    drop(map);
    (id, rx)
}

fn unregister_watch(sid: SessionId, id: u64) {
    let mut map = watches().lock().unwrap_or_else(|e| e.into_inner());
    // 重连复用同一 sid 时新任务可能已覆盖条目：只清理自己注册的那份。
    if map.get(&sid).is_some_and(|(cur, _)| *cur == id) {
        map.remove(&sid);
    }
}

/// 前端监控面板挂载/收起时调用：true 开始采集（立即出一帧），false 暂停所有后台采集。
pub fn set_session_watch(sid: SessionId, active: bool) {
    let map = watches().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, tx)) = map.get(&sid) {
        // 值未变化时不触发 watch 唤醒，避免挂载/重复 cleanup 产生无意义的 changed()。
        if *tx.borrow() != active {
            let _ = tx.send(active);
        }
    }
}

/// 等待监控面板打开；期间定期检查会话存活，避免已关闭会话残留任务。
async fn wait_until_watched(alive: &Arc<AtomicBool>, rx: &mut watch::Receiver<bool>) -> bool {
    loop {
        if !alive.load(Ordering::Relaxed) {
            return false;
        }
        if *rx.borrow() {
            return true;
        }
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}

/// 面板保持打开时等待下一个采样周期；面板关闭会提前唤醒，外层随即挂起不再发命令。
/// 返回 false 表示会话已结束或订阅发送端被替换（任务应退出）。
async fn sleep_watched(
    alive: &Arc<AtomicBool>,
    rx: &mut watch::Receiver<bool>,
    dur: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + dur;
    loop {
        if !alive.load(Ordering::Relaxed) {
            return false;
        }
        if !*rx.borrow() {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return true;
        }
        // 每 500ms 醒来检查会话存活，避免关闭会话后任务仍被长退避 sleep 拖住。
        let slice = (deadline - now).min(Duration::from_millis(500));
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            _ = tokio::time::sleep(slice) => {}
        }
    }
}

// ─────────────────────────── 本机采集（sysinfo） ───────────────────────────

struct LocalSampler {
    sys: sysinfo::System,
    disks: sysinfo::Disks,
    nets: sysinfo::Networks,
    warmed: bool,
    /// 上次刷新的时刻：sysinfo 的网卡/磁盘计数是「自上次刷新以来的增量」，
    /// 必须除以真实间隔才是每秒速率（多个调用方共用同一采样器）。
    last_refresh: Option<std::time::Instant>,
}

fn local_sampler() -> &'static Mutex<LocalSampler> {
    static SAMPLER: OnceLock<Mutex<LocalSampler>> = OnceLock::new();
    SAMPLER.get_or_init(|| {
        Mutex::new(LocalSampler {
            sys: sysinfo::System::new_all(),
            disks: sysinfo::Disks::new_with_refreshed_list(),
            nets: sysinfo::Networks::new_with_refreshed_list(),
            warmed: false,
            last_refresh: None,
        })
    })
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn fmt_rate(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB/s", bytes as f64 / 1024.0 / 1024.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB/s", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B/s")
    }
}

/// 采集本机指标，字段与 SSH 远端采集保持一致（不含 sid）。
pub fn collect_local() -> Value {
    let sampler = local_sampler();
    let mut guard = sampler.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.warmed {
        // 首次刷新前留一个短间隔，确保 sysinfo 能算出真实的 CPU 增量。
        std::thread::sleep(Duration::from_millis(120));
        guard.warmed = true;
    }
    guard.sys.refresh_cpu_usage();
    guard.sys.refresh_memory();
    guard.disks.refresh(true);
    guard.nets.refresh(true);
    // 增量窗口 = 距上次刷新的真实时间；首次采样没有窗口，速率报 0。
    let now = std::time::Instant::now();
    let elapsed = guard
        .last_refresh
        .map(|t| now.duration_since(t).as_secs_f64())
        .filter(|s| *s > 0.0);
    guard.last_refresh = Some(now);
    let per_sec = |bytes: u64| -> u64 {
        match elapsed {
            Some(secs) => (bytes as f64 / secs).round() as u64,
            None => 0,
        }
    };

    let sys = &guard.sys;
    let cpu = sys.global_cpu_usage();
    let total = sys.total_memory();
    let used = sys.used_memory();
    let uptime = sysinfo::System::uptime();
    let up_days = uptime / 86400;
    let disk_total: u64 = guard.disks.list().iter().map(|d| d.total_space()).sum();
    let disk_avail: u64 = guard.disks.list().iter().map(|d| d.available_space()).sum();
    let disk_used = disk_total.saturating_sub(disk_avail);
    let rx: u64 = guard.nets.values().map(|d| d.received()).sum();
    let tx: u64 = guard.nets.values().map(|d| d.transmitted()).sum();
    let rx_total: u64 = guard.nets.values().map(|d| d.total_received()).sum();
    let tx_total: u64 = guard.nets.values().map(|d| d.total_transmitted()).sum();
    let per_core: Vec<String> = sys
        .cpus()
        .iter()
        .map(|c| format!("{:.0}", c.cpu_usage()))
        .collect();
    let (disk_read, disk_write) = {
        let mut r = 0u64;
        let mut w = 0u64;
        for d in guard.disks.list() {
            let usage = d.usage();
            r = r.saturating_add(usage.read_bytes);
            w = w.saturating_add(usage.written_bytes);
        }
        (r, w)
    };
    let tz = chrono::Local::now().offset().to_string();

    json!({
        "sysHost": sysinfo::System::name().unwrap_or_else(|| "LOCAL".into()),
        "sysOs": sysinfo::System::long_os_version().unwrap_or_else(|| "?".into()),
        "sysKernel": sysinfo::System::kernel_version().unwrap_or_else(|| "-".into()),
        "sysUptime": format!("up {up_days}d"),
        "cpuPct": cpu / 100.0,
        "cpuText": format!("{cpu:.0}%"),
        "cpuCores": per_core,
        "cpuCoreCount": sys.cpus().len(),
        "memRatio": if total > 0 { used as f64 / total as f64 } else { 0.0 },
        "memText": format!("{:.1} / {:.1} GB", used as f64 / 1073741824.0, total as f64 / 1073741824.0),
        "memUsed": format!("{:.2}G", used as f64 / 1073741824.0),
        "memCached": format!("{:.1}G", 0.0),
        "memFree": format!("{:.2}G", total.saturating_sub(used) as f64 / 1073741824.0),
        "diskRatio": if disk_total > 0 { disk_used as f64 / disk_total as f64 } else { 0.0 },
        "diskText": format!("{:.1} / {:.1} GB", disk_used as f64 / 1073741824.0, disk_total as f64 / 1073741824.0),
        "diskRead": fmt_rate(per_sec(disk_read)),
        "diskWrite": fmt_rate(per_sec(disk_write)),
        "diskFs": guard.disks.list().first().map(|d| d.file_system().to_string_lossy().to_string()).unwrap_or_default(),
        "netUp": fmt_rate(per_sec(tx)),
        "netDown": fmt_rate(per_sec(rx)),
        "netUpTotal": fmt_bytes(tx_total),
        "netDownTotal": fmt_bytes(rx_total),
        "timezone": tz,
    })
}

/// LOCAL 会话：仅当监控面板打开时每 3s 推送一条带 sid 的本机指标；
/// 面板关闭即暂停采集，会话关闭（alive=false）任务退出。
pub fn spawn_local_session_metrics(sid: SessionId, alive: Arc<AtomicBool>) {
    if !enabled() {
        return;
    }
    let (watch_id, mut watch_rx) = register_watch(sid);
    tokio::spawn(async move {
        loop {
            if !wait_until_watched(&alive, &mut watch_rx).await {
                break;
            }
            // 打开面板立即采一帧，随后每 3s 刷新。
            match tokio::task::spawn_blocking(collect_local).await {
                Ok(payload) => {
                    if *watch_rx.borrow() && alive.load(Ordering::Relaxed) {
                        emit_metrics(sid, payload);
                    }
                }
                Err(e) => tracing::debug!("本机指标采集任务失败 sid={sid}: {e}"),
            }
            if !sleep_watched(&alive, &mut watch_rx, Duration::from_secs(3)).await {
                break;
            }
        }
        unregister_watch(sid, watch_id);
    });
}

// ─────────────────────────── SSH 远端采集（只读 /proc） ───────────────────────────

/// 远端命令统一包装：固定 4s 超时，退出码非 0 或空输出视为失败。
/// 命令字符串全部是写死的只读命令，不含凭证，可安全记录。
async fn remote_cmd(handle: &SshHandle, command: &str) -> Option<String> {
    match tokio::time::timeout(Duration::from_secs(4), exec_on_handle(handle, command)).await {
        Ok(Ok((0, output))) if !output.trim().is_empty() => Some(output),
        Ok(Ok((code, _))) => {
            tracing::debug!("远端监控命令退出码 {code}（{command}）");
            None
        }
        Ok(Err(e)) => {
            tracing::debug!("远端监控命令执行失败（{command}）: {e}");
            None
        }
        Err(_) => {
            tracing::debug!("远端监控命令超时（{command}）");
            None
        }
    }
}

const STATIC_MARK_OS: &str = "__JSH_METRIC_OS__";
const STATIC_MARK_CORES: &str = "__JSH_METRIC_CORES__";
const STATIC_MARK_TZ: &str = "__JSH_METRIC_TZ__";

/// 静态信息合并为一次只读 exec，避免每次连接开 5 个 SSH 通道/远端进程。
fn remote_static_command() -> String {
    format!(
        "printf '{STATIC_MARK_OS}\\n'; grep PRETTY_NAME= /etc/os-release 2>/dev/null || echo; \
         printf '{STATIC_MARK_CORES}\\n'; nproc 2>/dev/null || grep -c ^processor /proc/cpuinfo 2>/dev/null; \
         printf '{STATIC_MARK_TZ}\\n'; date +%z 2>/dev/null"
    )
}

fn split_static_output(raw: &str) -> Option<(&str, &str, &str)> {
    let (_, rest) = raw.split_once(STATIC_MARK_OS)?;
    let (os, rest) = rest.split_once(STATIC_MARK_CORES)?;
    let (cores, tz) = rest.split_once(STATIC_MARK_TZ)?;
    Some((os, cores, tz))
}

/// 不随采样周期变化的静态信息，只在首次打开监控面板时取一次。
#[derive(Default)]
struct RemoteStatic {
    host: String,
    os: String,
    kernel: String,
    #[allow(dead_code)]
    arch: String,
    cores: usize,
    timezone: String,
}

impl RemoteStatic {
    /// 只支持 Linux /proc；uname 失败或内核非 Linux 时返回 None，避免后续
    /// 在 Windows OpenSSH（cmd.exe）上执行 `date` 等命令时挂起。
    async fn load(handle: &SshHandle) -> Option<Self> {
        let out = remote_cmd(handle, "uname -s -n -r -m 2>/dev/null").await?;
        let f: Vec<&str> = out.split_whitespace().collect();
        if f.is_empty() || !f[0].eq_ignore_ascii_case("linux") {
            return None;
        }
        let mut me = Self {
            host: f
                .get(1)
                .map(|s| s.to_string())
                .unwrap_or_else(|| "REMOTE".into()),
            kernel: f.get(2).map(|s| s.to_string()).unwrap_or_default(),
            arch: f.get(3).map(|s| s.to_string()).unwrap_or_default(),
            ..Self::default()
        };
        if let Some(out) = remote_cmd(handle, &remote_static_command()).await {
            if let Some((os, cores, tz)) = split_static_output(&out) {
                me.os = parse_os_pretty(os);
                me.cores = cores.trim().parse().unwrap_or(0);
                me.timezone = parse_timezone(tz);
            }
        }
        if me.os.is_empty() {
            me.os = if me.kernel.is_empty() {
                "?".to_string()
            } else {
                me.kernel.clone()
            };
        }
        if me.timezone.is_empty() {
            me.timezone = "UTC".to_string();
        }
        Some(me)
    }
}

/// 两次 /proc/stat 采样之间的 CPU 计数（jiffies）。
#[derive(Clone, Copy)]
struct CpuLine {
    total: u64,
    idle: u64,
}

struct RemoteSample {
    cpu: CpuLine,
    per_core: Vec<CpuLine>,
    rx: Option<u64>,
    tx: Option<u64>,
    /// 采样时刻：网卡计数是累计值，速率必须按真实间隔求差。
    at: std::time::Instant,
}

const SAMPLE_STAT1: &str = "__JSH_STAT1__";
const SAMPLE_NET1: &str = "__JSH_NET1__";
const SAMPLE_STAT2: &str = "__JSH_STAT2__";
const SAMPLE_NET2: &str = "__JSH_NET2__";
const SAMPLE_MEM: &str = "__JSH_MEM__";
const SAMPLE_DF: &str = "__JSH_DF__";
const SAMPLE_UP: &str = "__JSH_UP__";

/// 一次 exec 内完成两次采样（间隔 120ms）与内存/磁盘/uptime 读取：
/// 从 10 个串行 SSH exec 通道降为 1 个，避免给远端和会话通道制造周期卡顿。
fn remote_sample_command() -> String {
    format!(
        "printf '{SAMPLE_STAT1}\\n'; cat /proc/stat 2>/dev/null; \
         printf '{SAMPLE_NET1}\\n'; cat /proc/net/dev 2>/dev/null; \
         sleep 0.12; \
         printf '{SAMPLE_STAT2}\\n'; cat /proc/stat 2>/dev/null; \
         printf '{SAMPLE_NET2}\\n'; cat /proc/net/dev 2>/dev/null; \
         printf '{SAMPLE_MEM}\\n'; cat /proc/meminfo 2>/dev/null; \
         printf '{SAMPLE_DF}\\n'; df -Pk / 2>/dev/null; \
         printf '{SAMPLE_UP}\\n'; cat /proc/uptime 2>/dev/null"
    )
}

struct RemoteSampleSections<'a> {
    stat1: &'a str,
    net1: &'a str,
    stat2: &'a str,
    net2: &'a str,
    meminfo: &'a str,
    df: &'a str,
    uptime: &'a str,
}

/// 去掉 `printf '<marker>\n'` 跟随的分隔换行，使分段内容与直接执行命令的输出一致。
fn strip_section_newline(s: &str) -> &str {
    s.strip_prefix("\r\n")
        .or_else(|| s.strip_prefix('\n'))
        .unwrap_or(s)
}

fn split_sample_output(raw: &str) -> Option<RemoteSampleSections<'_>> {
    let (_, rest) = raw.split_once(SAMPLE_STAT1)?;
    let (stat1, rest) = rest.split_once(SAMPLE_NET1)?;
    let (net1, rest) = rest.split_once(SAMPLE_STAT2)?;
    let (stat2, rest) = rest.split_once(SAMPLE_NET2)?;
    let (net2, rest) = rest.split_once(SAMPLE_MEM)?;
    let (meminfo, rest) = rest.split_once(SAMPLE_DF)?;
    let (df, rest) = rest.split_once(SAMPLE_UP)?;
    Some(RemoteSampleSections {
        stat1: strip_section_newline(stat1),
        net1: strip_section_newline(net1),
        stat2: strip_section_newline(stat2),
        net2: strip_section_newline(net2),
        meminfo: strip_section_newline(meminfo),
        df: strip_section_newline(df),
        uptime: strip_section_newline(rest),
    })
}

/// SSH 会话：仅当监控面板打开时，每 3s 用 1 个只读 exec 采集指标；失败退避到 30s，
/// 连续失败 5 次后停止任务（Windows OpenSSH 等无 /proc 场景在静态探测即停止）。
pub fn spawn_ssh_session_metrics(sid: SessionId, handle: Arc<SshHandle>, alive: Arc<AtomicBool>) {
    if !enabled() {
        return;
    }
    let (watch_id, mut watch_rx) = register_watch(sid);
    tokio::spawn(async move {
        let mut static_info: Option<RemoteStatic> = None;
        let mut last: Option<RemoteSample> = None;
        let mut failures = 0u32;
        loop {
            if !wait_until_watched(&alive, &mut watch_rx).await {
                break;
            }
            if static_info.is_none() {
                match RemoteStatic::load(&handle).await {
                    Some(info) => static_info = Some(info),
                    None => {
                        tracing::warn!(
                            "远端监控采集不可用（仅支持 Linux /proc，可能是 Windows OpenSSH），停止 sid={sid}"
                        );
                        break;
                    }
                }
            }
            let info = static_info.as_ref().expect("static_info checked above");
            let mut failed = false;
            if *watch_rx.borrow() && alive.load(Ordering::Relaxed) {
                match collect_remote_once(&handle, info, &mut last).await {
                    Some(payload) => {
                        failures = 0;
                        if *watch_rx.borrow() && alive.load(Ordering::Relaxed) {
                            emit_metrics(sid, payload);
                        }
                    }
                    None => {
                        failed = true;
                        failures += 1;
                        if failures == 1 {
                            tracing::warn!(
                                "远端监控采集失败（sid={sid}），退避到 30s 后重试；命令需 Linux /proc 支持"
                            );
                        }
                        if failures >= 5 {
                            tracing::warn!(
                                "远端监控采集连续失败 {failures} 次，停止任务 sid={sid}"
                            );
                            break;
                        }
                    }
                }
            }
            let interval = if failed {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(3)
            };
            if !sleep_watched(&alive, &mut watch_rx, interval).await {
                break;
            }
            // 面板关闭一段时间后重置失败计数，下次打开可立即重试。
            if !*watch_rx.borrow() {
                failures = 0;
            }
        }
        unregister_watch(sid, watch_id);
        tracing::debug!("SSH 指标采集任务结束 sid={sid:?}");
    });
}

async fn collect_remote_once(
    handle: &SshHandle,
    static_info: &RemoteStatic,
    last: &mut Option<RemoteSample>,
) -> Option<Value> {
    let out = remote_cmd(handle, &remote_sample_command()).await?;
    let finished = std::time::Instant::now();
    let sections = split_sample_output(&out)?;
    if sections.meminfo.trim().is_empty()
        || sections.df.trim().is_empty()
        || sections.uptime.trim().is_empty()
    {
        return None;
    }
    let meminfo = sections.meminfo;
    let df = sections.df;
    let uptime_raw = sections.uptime;
    let (agg1, cores1) = parse_cpu_lines(sections.stat1);
    let (agg2, cores2) = parse_cpu_lines(sections.stat2);
    let net1_parsed = (!sections.net1.trim().is_empty()).then(|| parse_net_dev(sections.net1));
    let net2_parsed = (!sections.net2.trim().is_empty()).then(|| parse_net_dev(sections.net2));
    let (rx, tx) = net2_parsed.unwrap_or((0, 0));
    // 远端两次采样之间固定 sleep 0.12s；首次样本以完成时刻倒推 120ms 作为第一采样时刻，
    // 稳态样本则用两次命令完成时刻的真实间隔，避免把 SSH 往返时间算进速率。
    let first_at = finished
        .checked_sub(Duration::from_millis(120))
        .unwrap_or(finished);
    let first_sample = RemoteSample {
        cpu: agg1?,
        per_core: cores1,
        rx: net1_parsed.map(|v| v.0),
        tx: net1_parsed.map(|v| v.1),
        at: first_at,
    };
    let current = RemoteSample {
        cpu: agg2?,
        per_core: cores2,
        rx: net2_parsed.map(|v| v.0),
        tx: net2_parsed.map(|v| v.1),
        at: finished,
    };
    let prev = last.as_ref().unwrap_or(&first_sample);
    let cpu_pct = cpu_usage(prev.cpu, current.cpu);
    // 网卡计数是累计值：增量 / 真实间隔 = 每秒速率。
    let elapsed = current
        .at
        .saturating_duration_since(prev.at)
        .as_secs_f64()
        .max(0.001);
    let per_core_pct: Vec<String> = prev
        .per_core
        .iter()
        .zip(current.per_core.iter())
        .map(|(p, c)| format!("{:.0}", cpu_usage(*p, *c) * 100.0))
        .collect();
    let core_count = if current.per_core.is_empty() {
        static_info.cores.max(1)
    } else {
        current.per_core.len()
    };
    let (rx_rate, tx_rate) = match (prev.rx, current.rx, prev.tx, current.tx) {
        (Some(r1), Some(r2), Some(t1), Some(t2)) => (
            ((r2.saturating_sub(r1)) as f64 / elapsed).round() as u64,
            ((t2.saturating_sub(t1)) as f64 / elapsed).round() as u64,
        ),
        _ => (0, 0),
    };

    let (mem_total_kb, mem_avail_kb, mem_free_kb, mem_cached_kb) = parse_meminfo(meminfo);
    let mem_used_kb = mem_total_kb.saturating_sub(if mem_avail_kb > 0 {
        mem_avail_kb
    } else {
        mem_free_kb
    });
    let mem_free_kb = if mem_avail_kb > 0 {
        mem_avail_kb
    } else {
        mem_free_kb
    };
    let gb = 1024.0 * 1024.0;
    let mem_ratio = if mem_total_kb > 0 {
        mem_used_kb as f64 / mem_total_kb as f64
    } else {
        0.0
    };

    let (disk_fs, disk_total_kb, disk_used_kb, _disk_avail_kb) = parse_df(df).unwrap_or_default();
    let disk_ratio = if disk_total_kb > 0 {
        disk_used_kb as f64 / disk_total_kb as f64
    } else {
        0.0
    };
    let disk_gb = 1024.0 * 1024.0;

    let uptime_secs = parse_uptime(uptime_raw);
    let up_days = uptime_secs / 86400;

    // 保留当前采样供下一轮计算差值。
    *last = Some(current);

    Some(json!({
        "sysHost": static_info.host,
        "sysOs": static_info.os,
        "sysKernel": if static_info.kernel.is_empty() { "-".to_string() } else { static_info.kernel.clone() },
        "sysUptime": format!("up {up_days}d"),
        "cpuPct": cpu_pct,
        "cpuText": format!("{:.0}%", cpu_pct * 100.0),
        "cpuCores": per_core_pct,
        "cpuCoreCount": core_count,
        "memRatio": mem_ratio,
        "memText": format!("{:.1} / {:.1} GB", mem_used_kb as f64 / gb, mem_total_kb as f64 / gb),
        "memUsed": format!("{:.2}G", mem_used_kb as f64 / gb),
        "memCached": format!("{:.1}G", mem_cached_kb as f64 / gb),
        "memFree": format!("{:.2}G", mem_free_kb as f64 / gb),
        "diskRatio": disk_ratio,
        "diskText": format!("{:.1} / {:.1} GB", disk_used_kb as f64 / disk_gb, disk_total_kb as f64 / disk_gb),
        "diskRead": "0 B/s",
        "diskWrite": "0 B/s",
        "diskFs": disk_fs,
        "netUp": fmt_rate(tx_rate),
        "netDown": fmt_rate(rx_rate),
        "netUpTotal": fmt_bytes(tx),
        "netDownTotal": fmt_bytes(rx),
        "timezone": static_info.timezone,
    }))
}

// ─────────────────────────── 远端输出解析（纯函数） ───────────────────────────

fn parse_os_pretty(s: &str) -> String {
    for line in s.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("PRETTY_NAME=") {
            return rest.trim().trim_matches('"').trim().to_string();
        }
    }
    String::new()
}

fn parse_cpu_lines(stat: &str) -> (Option<CpuLine>, Vec<CpuLine>) {
    let mut aggregate = None;
    let mut cores = Vec::new();
    for line in stat.lines() {
        let mut it = line.split_whitespace();
        let name = it.next().unwrap_or("");
        let values: Vec<u64> = it.filter_map(|v| v.parse::<u64>().ok()).collect();
        if values.len() < 5 {
            continue;
        }
        let line = CpuLine {
            total: values.iter().sum(),
            // /proc/stat: user nice system idle iowait ...
            idle: values[3] + values[4],
        };
        if name == "cpu" {
            aggregate = Some(line);
        } else if name
            .strip_prefix("cpu")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        {
            cores.push(line);
        }
    }
    (aggregate, cores)
}

fn cpu_usage(before: CpuLine, after: CpuLine) -> f64 {
    let dt = after.total.saturating_sub(before.total);
    let di = after.idle.saturating_sub(before.idle);
    if dt == 0 {
        0.0
    } else {
        (1.0 - di as f64 / dt as f64).clamp(0.0, 1.0)
    }
}

fn parse_meminfo(s: &str) -> (u64, u64, u64, u64) {
    let (mut total, mut avail, mut free, mut cached) = (0u64, 0u64, 0u64, 0u64);
    for line in s.lines() {
        let mut it = line.split_whitespace();
        let key = it.next().unwrap_or("");
        let value = it.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        match key {
            "MemTotal:" => total = value,
            "MemAvailable:" => avail = value,
            "MemFree:" => free = value,
            "Cached:" => cached = value,
            _ => {}
        }
    }
    (total, avail, free, cached)
}

fn parse_df(s: &str) -> Option<(String, u64, u64, u64)> {
    let line = s.lines().skip(1).find(|l| !l.trim().is_empty())?;
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() < 5 {
        return None;
    }
    Some((
        f[0].to_string(),
        f[1].parse().ok()?,
        f[2].parse().ok()?,
        f[3].parse().ok()?,
    ))
}

fn parse_uptime(s: &str) -> u64 {
    s.split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .map(|v| v.max(0.0) as u64)
        .unwrap_or(0)
}

fn parse_net_dev(s: &str) -> (u64, u64) {
    let (mut rx, mut tx) = (0u64, 0u64);
    for line in s.lines() {
        let mut halves = line.splitn(2, ':');
        let name = halves.next().unwrap_or("").trim();
        if name.is_empty() || name == "lo" {
            continue;
        }
        let rest = halves.next().unwrap_or("");
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 9 {
            continue;
        }
        rx = rx.saturating_add(fields[0].parse().unwrap_or(0));
        tx = tx.saturating_add(fields[8].parse().unwrap_or(0));
    }
    (rx, tx)
}

fn parse_timezone(s: &str) -> String {
    let t = s.trim();
    if t.len() == 5 && (t.starts_with('+') || t.starts_with('-')) {
        format!("{}:{}", &t[..3], &t[3..])
    } else {
        t.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_remote_commands_split_sections() {
        let static_raw = format!(
            "{STATIC_MARK_OS}\nPRETTY_NAME=\"Ubuntu 24.04 LTS\"\n{STATIC_MARK_CORES}\n8\n{STATIC_MARK_TZ}\n+0800\n"
        );
        let (os, cores, tz) = split_static_output(&static_raw).expect("static markers");
        assert_eq!(parse_os_pretty(os), "Ubuntu 24.04 LTS");
        assert_eq!(cores.trim(), "8");
        assert_eq!(parse_timezone(tz), "+08:00");
        assert!(split_static_output("uname: Linux\n").is_none());

        let sample_raw = format!(
            "{SAMPLE_STAT1}\ncpu 1 0 1 8 0 0 0 0 0 0\n{SAMPLE_NET1}\neth0: 10 1 0 0 0 0 0 0 20 2 0 0 0 0 0 0\n\
             {SAMPLE_STAT2}\ncpu 2 0 2 16 0 0 0 0 0 0\n{SAMPLE_NET2}\neth0: 30 3 0 0 0 0 0 0 50 5 0 0 0 0 0 0\n\
             {SAMPLE_MEM}\nMemTotal: 1000 kB\nMemAvailable: 500 kB\n{SAMPLE_DF}\nFilesystem 1024-blocks Used Available Capacity Mounted on\n/dev/sda1 100 40 60 40% /\n\
             {SAMPLE_UP}\n12345.67 678.90\n"
        );
        let sections = split_sample_output(&sample_raw).expect("sample markers");
        let (agg1, _) = parse_cpu_lines(sections.stat1);
        let (agg2, _) = parse_cpu_lines(sections.stat2);
        assert_eq!(agg1.unwrap().total, 10);
        assert_eq!(agg2.unwrap().total, 20);
        assert_eq!(parse_net_dev(sections.net1), (10, 20));
        assert_eq!(parse_net_dev(sections.net2), (30, 50));
        assert_eq!(parse_meminfo(sections.meminfo).0, 1000);
        assert_eq!(parse_df(sections.df).unwrap().1, 100);
        assert_eq!(parse_uptime(sections.uptime), 12345);
        assert!(split_sample_output(&format!("{SAMPLE_STAT1}\nonly-first")).is_none());
    }

    #[test]
    fn os_pretty_is_unquoted() {
        let out = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 22.04.1 LTS\"\nVERSION_ID=\"22.04\"\n";
        assert_eq!(parse_os_pretty(out), "Ubuntu 22.04.1 LTS");
        assert_eq!(parse_os_pretty("no pretty name\n"), "");
    }

    #[test]
    fn cpu_stat_parses_aggregate_and_cores() {
        let stat = "cpu  100 0 50 850 10 0 0 0 0 0\ncpu0 50 0 25 425 5 0 0 0 0 0\ncpu1 50 0 25 425 5 0 0 0 0 0\nintr 123 4 5\n";
        let (agg, cores) = parse_cpu_lines(stat);
        let agg = agg.expect("cpu aggregate");
        assert_eq!(agg.total, 1010);
        assert_eq!(agg.idle, 860);
        assert_eq!(cores.len(), 2);
        assert_eq!(cores[0].total, 505);
        assert_eq!(cores[1].idle, 430);
    }

    #[test]
    fn cpu_usage_from_two_samples() {
        let before = CpuLine {
            total: 1000,
            idle: 900,
        };
        let after = CpuLine {
            total: 1100,
            idle: 950,
        };
        // 有 100 jiffies 增量，其中 50 idle → 50% 占用。
        assert!((cpu_usage(before, after) - 0.5).abs() < 1e-6);
        assert_eq!(cpu_usage(before, before), 0.0);
    }

    #[test]
    fn meminfo_and_df_parse() {
        let mem = "MemTotal:       16384256 kB\nMemFree:         1234567 kB\nMemAvailable:    7654321 kB\nCached:          2345678 kB\nBuffers:          123456 kB\n";
        assert_eq!(parse_meminfo(mem), (16384256, 7654321, 1234567, 2345678));
        let df = "Filesystem     1024-blocks    Used Available Capacity Mounted on\n/dev/sda1        102400000 51200000  51200000      50% /\n";
        assert_eq!(
            parse_df(df),
            Some(("/dev/sda1".into(), 102400000, 51200000, 51200000))
        );
    }

    #[test]
    fn net_and_uptime_and_tz_parse() {
        let net = "Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    lo: 99999999 100 0 0 0 0 0 0 99999999 100 0 0 0 0 0 0\n  eth0: 123456789 1000 0 0 0 0 0 0 987654321 900 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(net), (123456789, 987654321));
        assert_eq!(parse_uptime("12345.67 67890.12\n"), 12345);
        assert_eq!(parse_timezone("+0800\n"), "+08:00");
        assert_eq!(parse_timezone("-0500"), "-05:00");
    }
}
