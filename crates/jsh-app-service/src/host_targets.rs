//! 目标主机自动发现：容器 / 虚拟机 / 终端复用器会话。
//!
//! 参考 lux-tty 的只读探测思路：向目标 `/bin/sh` 发送一段固定脚本，
//! 分别收集 Proxmox（LXC / QEMU）、Docker、Podman 容器以及 tmux / screen / herdr
//! 会话，再由 [`parse_look_output`] 解析为结构化结果。
//!
//! 安全约束：
//! - 探测脚本只读，不请求额外权限，也不执行远端输出中的任何内容；
//! - 所有名称在展示前清洗控制字符与双向文本控制符并截断；
//! - 容器 ID / 会话 ID 必须严格匹配白名单格式，进入/附加命令只由本模块构造。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 一次发现的结果（按单个主机）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostTargets {
    /// 主机系统描述（例如 `Debian GNU/Linux 12` / `Proxmox VE 9.1`）。
    pub system: String,
    /// 发现到的容器与虚拟机。
    pub containers: Vec<HostContainer>,
    /// 发现到的隐藏 Shell 会话（tmux / screen / herdr）。
    pub shells: Vec<HostShell>,
    /// 部分工具无权限/未运行等提示（不阻断其它结果）。
    pub notes: Vec<String>,
}

/// 容器 / 虚拟机类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostContainerKind {
    ProxmoxLxc,
    ProxmoxVm,
    Docker,
    Podman,
}

impl HostContainerKind {
    /// 列表徽标文本。
    pub fn label(self) -> &'static str {
        match self {
            HostContainerKind::ProxmoxLxc => "Proxmox LXC",
            HostContainerKind::ProxmoxVm => "Proxmox VM",
            HostContainerKind::Docker => "Docker",
            HostContainerKind::Podman => "Podman",
        }
    }

    /// 简短标签（标签页标题用）。
    pub fn tag(self) -> &'static str {
        match self {
            HostContainerKind::ProxmoxLxc => "LXC",
            HostContainerKind::ProxmoxVm => "VM",
            HostContainerKind::Docker => "Docker",
            HostContainerKind::Podman => "Podman",
        }
    }

    /// Slint 列表行里的颜色/图标编号：0 LXC / 1 VM / 2 Docker / 3 Podman。
    pub fn code(self) -> i32 {
        match self {
            HostContainerKind::ProxmoxLxc => 0,
            HostContainerKind::ProxmoxVm => 1,
            HostContainerKind::Docker => 2,
            HostContainerKind::Podman => 3,
        }
    }

    fn is_proxmox(self) -> bool {
        matches!(self, HostContainerKind::ProxmoxLxc | HostContainerKind::ProxmoxVm)
    }
}

/// 一个可展示的容器 / 虚拟机。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostContainer {
    pub kind: HostContainerKind,
    pub id: String,
    pub name: String,
    /// 镜像名或虚拟机系统描述。
    pub about: String,
    /// Docker/Podman 原始状态文本（例如 `Up 3 hours`）；Proxmox 为空。
    pub status: String,
    pub running: bool,
    /// 所属集群节点；非空时表示不在当前登录主机上，需要先连接到该节点。
    pub node: String,
    /// 虚拟机是否配置了串口控制台（`qm terminal` 需要）。
    pub has_serial: bool,
}

impl HostContainer {
    /// 构造在新标签页中进入该容器/虚拟机的启动命令。
    pub fn enter_command(&self) -> Result<String, String> {
        let name = if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        };
        if !self.node.is_empty() {
            return Err(format!(
                "{name} 运行在节点 {}，请先连接到该节点再进入",
                self.node
            ));
        }
        if !self.running {
            return Err(format!("{name} 未在运行，无法进入"));
        }
        if !is_container_id(self.kind, &self.id) {
            return Err(format!("{name} 的 ID 格式无效"));
        }
        match self.kind {
            HostContainerKind::ProxmoxLxc => Ok(format!(
                "/usr/sbin/pct exec {} -- env TERM=xterm-256color su -l root",
                self.id
            )),
            HostContainerKind::ProxmoxVm => {
                if self.has_serial {
                    Ok(format!("/usr/sbin/qm terminal {}", self.id))
                } else {
                    Err(format!(
                        "{name} 未配置串口控制台，无法直接打开终端；可将其作为 SSH 主机添加"
                    ))
                }
            }
            HostContainerKind::Docker => Ok(format!(
                "docker exec -it -e TERM=xterm-256color {} /bin/sh -c 'command -v bash >/dev/null 2>&1 && exec bash; exec sh'",
                self.id
            )),
            HostContainerKind::Podman => Ok(format!(
                "podman exec -it -e TERM=xterm-256color {} /bin/sh -c 'command -v bash >/dev/null 2>&1 && exec bash; exec sh'",
                self.id
            )),
        }
    }

    /// 列表里的状态标签。
    pub fn status_label(&self) -> &'static str {
        if self.running {
            "运行中"
        } else if self.status.to_ascii_lowercase().contains("paused") {
            "已暂停"
        } else {
            "已停止"
        }
    }
}

/// 隐藏 Shell 的终端复用器类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostMux {
    Tmux,
    Screen,
    Herdr,
}

impl HostMux {
    pub fn label(self) -> &'static str {
        match self {
            HostMux::Tmux => "tmux",
            HostMux::Screen => "screen",
            HostMux::Herdr => "herdr",
        }
    }

    /// Slint 列表行里的编号：0 tmux / 1 screen / 2 herdr。
    pub fn code(self) -> i32 {
        match self {
            HostMux::Tmux => 0,
            HostMux::Screen => 1,
            HostMux::Herdr => 2,
        }
    }
}

/// 一个隐藏的终端复用器会话。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostShell {
    pub mux: HostMux,
    /// tmux 为 `$N`，screen 为纯数字 PID，herdr 为会话名。
    pub id: String,
    pub name: String,
}

impl HostShell {
    /// 构造在新标签页中附加该会话的启动命令。
    pub fn attach_command(&self) -> Result<String, String> {
        let name = if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        };
        if !is_shell_id(self.mux, &self.id) {
            return Err(format!("{name} 的会话 ID 无效"));
        }
        match self.mux {
            HostMux::Tmux => Ok(format!("tmux -u attach-session -t '{}'", self.id)),
            HostMux::Screen => Ok(format!("screen -U -x {}.", self.id)),
            HostMux::Herdr => Ok(format!(
                "/bin/sh -c 'PATH=\"$PATH:$HOME/.local/bin\"; exec herdr session attach {}'",
                self.id
            )),
        }
    }
}

// ───────────────────────────── 远端只读探测脚本 ─────────────────────────────

/// 固定探测脚本（仅使用 POSIX sh；每个工具最多运行 10 秒）。
/// 输出以 `==look 1` 开始、`==done` 结束，各段以 `==<name>` /
/// `==end <exit-code>` 包裹，供 [`parse_look_output`] 解析。
pub const LOOK_SCRIPT: &str = r#"
PATH="$PATH:/usr/sbin:/sbin"
LC_ALL=C
export PATH LC_ALL
have() { command -v "$1" >/dev/null 2>&1; }
run() { if have timeout; then timeout 10 "$@"; else "$@"; fi; }
part() { name="$1"; shift; echo; echo "==$name"; run "$@"; code=$?; echo; echo "==end $code"; }
echo "==look 1"
part system cat /etc/os-release
if have pvesh && have pct; then
  part node hostname
  part proxmox pveversion
  part guests run pvesh get /cluster/resources --type vm --output-format json
  for f in /etc/pve/lxc/*.conf /etc/pve/qemu-server/*.conf; do
    if [ -r "$f" ]; then
      part "config $f" sed -n '/^\[/q;/^ostype:/p;/^serial[0-9]:/p' "$f"
    fi
  done
fi
store="${XDG_DATA_HOME:-$HOME/.local/share}/containers/storage"
[ "$(id -u)" = 0 ] && store=/var/lib/containers
list='{{.ID}}|{{.Names}}|{{.Image}}|{{.Status}}'
if have podman && [ -d "$store" ]; then
  part podman run podman ps -a --format "$list"
fi
if have docker && ! run docker --version 2>/dev/null | grep -qi podman; then
  part docker run docker ps -a --format "$list"
fi
if have tmux; then
  part tmux run tmux -u list-sessions -F '#{session_id} #{session_name}'
fi
if have screen; then
  part screen run screen -ls
fi
PATH="$PATH:$HOME/.local/bin"
if have herdr; then
  part herdr run herdr session list --json
fi
echo "==done"
"#;

/// 供 SSH exec 通道执行的完整命令（经 `/bin/sh -c` 单引号转义）。
pub fn discovery_command() -> String {
    format!("/bin/sh -c {}", shell_quote(LOOK_SCRIPT))
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

// ──────────────────────────────── 解析 ────────────────────────────────

const LONGEST: usize = 80;
const MOST: usize = 500;
const MOST_SESSIONS: usize = 50;

fn is_short_number(text: &str) -> bool {
    (1..=9).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_container_id(kind: HostContainerKind, id: &str) -> bool {
    match kind {
        HostContainerKind::ProxmoxLxc | HostContainerKind::ProxmoxVm => is_short_number(id),
        HostContainerKind::Docker | HostContainerKind::Podman => {
            (12..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
        }
    }
}

fn is_shell_id(mux: HostMux, id: &str) -> bool {
    match mux {
        HostMux::Tmux => id.strip_prefix('$').is_some_and(is_short_number),
        HostMux::Screen => is_short_number(id),
        HostMux::Herdr => {
            (1..=64).contains(&id.len())
                && !id.starts_with('-')
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }
    }
}

/// 清洗展示文本：去掉控制字符、零宽/双向控制字符并截断。
pub(crate) fn clean_text(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|c| !hides(*c))
        .take(LONGEST)
        .collect()
}

fn hides(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

fn named(name: &str, fallback: &str) -> String {
    let cleaned = clean_text(name);
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

struct Part {
    name: String,
    code: String,
    body: Vec<String>,
}

fn split_parts(text: &str) -> Option<Vec<Part>> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let (_, rest) = normalized.split_once("==look 1\n")?;
    let mut lines = rest.lines();
    let mut parts = Vec::new();
    loop {
        let line = lines.next()?;
        if line.trim() == "==done" {
            return Some(parts);
        }
        let Some(name) = line.strip_prefix("==") else {
            continue;
        };
        let mut body = Vec::new();
        let mut code = String::new();
        let mut closed = false;
        for line in lines.by_ref() {
            if let Some(end) = line.strip_prefix("==end ") {
                code = end.trim().to_string();
                closed = true;
                break;
            }
            body.push(line.to_string());
        }
        if !closed {
            return Some(parts);
        }
        parts.push(Part {
            name: name.to_string(),
            code,
            body,
        });
    }
}

fn parse_system(lines: &[String]) -> (String, String) {
    let value = |key: &str| -> String {
        lines
            .iter()
            .filter_map(|l| l.strip_prefix(key))
            .find_map(|l| l.strip_prefix('='))
            .unwrap_or("")
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .to_string()
    };
    let name = clean_text(&value("NAME"));
    let pretty = clean_text(&value("PRETTY_NAME"));
    let short = match value("ID").as_str() {
        "rhel" => "RHEL".to_string(),
        "ol" => "Oracle Linux".to_string(),
        _ => {
            let base = name
                .strip_suffix(" GNU/Linux")
                .or_else(|| name.strip_suffix(" Linux"))
                .unwrap_or(&name);
            let version = value("VERSION_ID");
            if version.is_empty() {
                base.to_string()
            } else {
                format!("{base} {version}")
            }
        }
    };
    let full = if pretty.is_empty() { short.clone() } else { pretty };
    (short, full)
}

fn parse_containers(kind: HostContainerKind, lines: &[String]) -> Vec<HostContainer> {
    let mut out = Vec::new();
    for line in lines {
        let mut fields = line.split('|');
        let (Some(id), Some(names), Some(image), Some(status)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let id = id.trim();
        let image_clean = clean_text(image);
        if image_clean.contains("podman-pause") || image_clean.contains("/pause:") {
            continue;
        }
        if !is_container_id(kind, id) {
            continue;
        }
        let name = named(names.split(',').next().unwrap_or(""), id);
        let status_clean = clean_text(status);
        let running =
            status_clean.starts_with("Up") && !status_clean.contains("Paused");
        out.push(HostContainer {
            kind,
            id: id.to_string(),
            name,
            about: image_clean,
            status: status_clean,
            running,
            node: String::new(),
            has_serial: false,
        });
    }
    out
}

fn parse_proxmox_guests(json: &str, current_node: &str) -> Vec<HostContainer> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in list {
        let word = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or("");
        let kind = match word("type") {
            "lxc" => HostContainerKind::ProxmoxLxc,
            "qemu" => HostContainerKind::ProxmoxVm,
            _ => continue,
        };
        if entry.get("template").and_then(Value::as_u64) == Some(1) {
            continue;
        }
        let id = match entry
            .get("vmid")
            .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_string)))
        {
            Some(id) => id,
            None => continue,
        };
        if !is_container_id(kind, &id) {
            continue;
        }
        let node = clean_text(word("node"));
        out.push(HostContainer {
            kind,
            name: named(word("name"), &id),
            about: String::new(),
            status: String::new(),
            running: word("status") == "running",
            node: if node == current_node { String::new() } else { node },
            has_serial: false,
            id,
        });
    }
    out
}

fn ostype_label(raw: &str) -> String {
    let clean = clean_text(raw);
    match clean.as_str() {
        "" | "unmanaged" | "other" => String::new(),
        "l24" | "l26" => "Linux".to_string(),
        "win10" => "Windows 10, 2016 or 2019".to_string(),
        "win11" => "Windows 11, 2022 or 2025".to_string(),
        other if other.starts_with('w') => "Windows".to_string(),
        "nixos" => "NixOS".to_string(),
        "opensuse" => "openSUSE".to_string(),
        "centos" => "CentOS".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

fn parse_tmux(lines: &[String]) -> Vec<HostShell> {
    let mut out = Vec::new();
    for line in lines {
        let Some((id, name)) = line.split_once(' ') else {
            continue;
        };
        let id = id.trim();
        if !is_shell_id(HostMux::Tmux, id) {
            continue;
        }
        out.push(HostShell {
            mux: HostMux::Tmux,
            name: named(name, id),
            id: id.to_string(),
        });
    }
    out
}

fn parse_screen(lines: &[String]) -> Vec<HostShell> {
    let mut out = Vec::new();
    for line in lines {
        let Some(rest) = line.strip_prefix('\t') else {
            continue;
        };
        let Some((whole, state)) = rest.split_once('\t') else {
            continue;
        };
        let Some((id, name)) = whole.split_once('.') else {
            continue;
        };
        let id = id.trim();
        let state = state.to_ascii_lowercase();
        if state.contains("dead") || state.contains("removed") || !is_shell_id(HostMux::Screen, id) {
            continue;
        }
        out.push(HostShell {
            mux: HostMux::Screen,
            name: named(name, id),
            id: id.to_string(),
        });
    }
    out
}

fn parse_herdr(json: &str) -> Vec<HostShell> {
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let list = value
        .get("sessions")
        .unwrap_or(&value)
        .as_array();
    let Some(list) = list else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in list {
        let Some(id) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let stopped = item.get("running").and_then(Value::as_bool) == Some(false);
        if stopped || !is_shell_id(HostMux::Herdr, id) {
            continue;
        }
        out.push(HostShell {
            mux: HostMux::Herdr,
            name: clean_text(id),
            id: id.to_string(),
        });
    }
    out
}

fn silent_code(code: &str) -> bool {
    code.parse::<u32>().map_or(true, |c| c >= 124)
}

fn looks_like_no_server(kind: &str, lines: &[String]) -> bool {
    let joined = lines.join("\n").to_ascii_lowercase();
    match kind {
        "tmux" => {
            joined.contains("no server running")
                || joined.contains("failed to connect to server")
                || joined.contains("no sessions")
        }
        "screen" => joined.contains("no sockets found"),
        _ => false,
    }
}

/// 解析探测脚本输出。未完整结束（目标不是 POSIX 环境 / 超时 / 无 `/bin/sh`）返回 `None`。
pub fn parse_look_output(output: &str) -> Option<HostTargets> {
    let parts = split_parts(output)?;
    let mut found = HostTargets::default();
    let mut short_system = String::new();
    let mut node = String::new();
    let mut proxmox_version = String::new();
    let mut notes: Vec<String> = Vec::new();

    for part in &parts {
        match part.name.as_str() {
            "system" => {
                let (short, full) = parse_system(&part.body);
                short_system = short;
                found.system = full;
            }
            "node" => {
                let line = part.body.first().map(String::as_str).unwrap_or("").trim();
                node = clean_text(line.split('.').next().unwrap_or(""));
            }
            "proxmox" => {
                let line = part.body.first().map(String::as_str).unwrap_or("");
                proxmox_version = clean_text(line.split('/').nth(1).unwrap_or(""));
            }
            "guests" => {
                if part.code == "0" {
                    let guests = parse_proxmox_guests(&part.body.join("\n"), &node);
                    for guest in guests {
                        let exists = found
                            .containers
                            .iter()
                            .any(|c| c.kind == guest.kind && c.id == guest.id);
                        if !exists {
                            found.containers.push(guest);
                        }
                    }
                } else if !silent_code(&part.code) {
                    notes.push("Proxmox 列表获取失败（权限不足或集群未就绪）".to_string());
                }
            }
            "podman" | "docker" => {
                let kind = if part.name == "podman" {
                    HostContainerKind::Podman
                } else {
                    HostContainerKind::Docker
                };
                if part.code == "0" {
                    found.containers.extend(parse_containers(kind, &part.body));
                } else if !silent_code(&part.code) {
                    notes.push(format!("{} 无权限或未运行，无法列出容器", kind.label()));
                }
            }
            "tmux" | "screen" | "herdr" => {
                let mux = match part.name.as_str() {
                    "tmux" => HostMux::Tmux,
                    "screen" => HostMux::Screen,
                    _ => HostMux::Herdr,
                };
                if part.code == "0" {
                    let list = match mux {
                        HostMux::Tmux => parse_tmux(&part.body),
                        HostMux::Screen => parse_screen(&part.body),
                        HostMux::Herdr => parse_herdr(&part.body.join("\n")),
                    };
                    found.shells.extend(list);
                } else if !silent_code(&part.code)
                    && !looks_like_no_server(&part.name, &part.body)
                {
                    notes.push(format!("{} 会话列表获取失败", mux.label()));
                }
            }
            other => {
                // Proxmox 配置文件段：`config /etc/pve/lxc/100.conf` 等。
                if let Some(path) = other.strip_prefix("config /etc/pve/") {
                    let (folder, file) = match path.split_once('/') {
                        Some(v) => v,
                        None => continue,
                    };
                    let kind = match folder {
                        "lxc" => HostContainerKind::ProxmoxLxc,
                        "qemu-server" => HostContainerKind::ProxmoxVm,
                        _ => continue,
                    };
                    let Some(id) = file.strip_suffix(".conf") else {
                        continue;
                    };
                    let about = part
                        .body
                        .iter()
                        .filter_map(|l| l.strip_prefix("ostype:"))
                        .next()
                        .map(|v| ostype_label(v.trim()))
                        .unwrap_or_default();
                    let serial = part.body.iter().any(|l| l.starts_with("serial"));
                    for guest in &mut found.containers {
                        if guest.kind == kind && guest.id == id {
                            if guest.about.is_empty() {
                                guest.about = about.clone();
                            }
                            if serial {
                                guest.has_serial = true;
                            }
                        }
                    }
                }
                // 其它未知段忽略：绝不把远端内容解释为命令。
            }
        }
    }

    if !proxmox_version.is_empty() || found.containers.iter().any(|c| c.kind.is_proxmox()) {
        let pve = if proxmox_version.is_empty() {
            "Proxmox VE".to_string()
        } else {
            format!("Proxmox VE {proxmox_version}")
        };
        let system_base = if found.system.is_empty() {
            short_system
        } else {
            found.system
        };
        found.system = if system_base.is_empty() {
            pve
        } else {
            format!("{pve} on {system_base}")
        };
    } else if found.system.is_empty() {
        found.system = short_system;
    }

    for text in notes {
        if !found.notes.contains(&text) {
            found.notes.push(text);
        }
    }

    // 排序 + 去重 + 截断展示上限，避免恶意/异常主机撑爆 UI。
    found.containers.sort_by(|a, b| {
        let a_num = if a.kind.is_proxmox() {
            a.id.parse::<u64>().unwrap_or(u64::MAX)
        } else {
            0
        };
        let b_num = if b.kind.is_proxmox() {
            b.id.parse::<u64>().unwrap_or(u64::MAX)
        } else {
            0
        };
        let a_name = a.name.to_lowercase();
        let b_name = b.name.to_lowercase();
        ((!a.kind.is_proxmox()), a_num, a.kind.code(), a_name)
            .cmp(&((!b.kind.is_proxmox()), b_num, b.kind.code(), b_name))
    });
    found
        .containers
        .dedup_by(|a, b| a.kind == b.kind && a.id == b.id);
    found.containers.truncate(MOST);

    found.shells.sort_by(|a, b| {
        let key = |s: &HostShell| (s.mux.code(), s.name.to_lowercase(), s.id.clone());
        key(a).cmp(&key(b))
    });
    found.shells.dedup_by(|a, b| a.mux == b.mux && a.id == b.id);
    found.shells.truncate(MOST_SESSIONS);
    Some(found)
}

// ───────────────────────────────── 测试 ─────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"==look 1

==system
NAME="Debian GNU/Linux"
VERSION_ID="12"
PRETTY_NAME="Debian GNU/Linux 12 (bookworm)"
==end 0

==node
pve01.example.com
==end 0

==proxmox
pve-manager/9.1.6/0123abcd (running kernel: 6.17.2-1-pve)
==end 0

==guests
[{"vmid":100,"name":"web","type":"lxc","status":"running","node":"pve01"},{"vmid":101,"name":"db","type":"lxc","status":"stopped","node":"pve01"},{"vmid":200,"name":"win","type":"qemu","status":"running","node":"pve02"},{"vmid":9000,"name":"tmpl","type":"qemu","status":"stopped","node":"pve01","template":1}]
==end 0

==config /etc/pve/lxc/100.conf
ostype: debian
==end 0

==config /etc/pve/qemu-server/200.conf
ostype: win11
serial0: socket
==end 0

==podman
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef|podman-db|docker.io/library/postgres:16|Up 2 hours
==end 0

==docker
abcdef012345|nginx,web|nginx:latest|Up 3 days
deadbeef0123|paused|alpine:3|Up 1 hour (Paused)
0123456789ab|podpause|k8s.gcr.io/pause:3.9|Up 1 hour
zzzz|badid|img|Up
==end 0

==tmux
$1 work
$2 logs
==end 0

==screen
There is a screen on:
	1234.api	(Detached)
	5678.dead	(Dead ???)
1 Socket in /run/screen/S-root.
==end 0

==herdr
{"sessions":[{"name":"build","running":true},{"name":"old","running":false}]}
==end 0

==done
"#;

    #[test]
    fn parses_full_look_output() {
        let found = parse_look_output(SAMPLE).expect("sample must parse");
        assert!(found.system.contains("Proxmox VE 9.1.6"));
        let names: Vec<_> = found
            .containers
            .iter()
            .map(|c| (c.kind, c.id.as_str(), c.name.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                (HostContainerKind::ProxmoxLxc, "100", "web"),
                (HostContainerKind::ProxmoxLxc, "101", "db"),
                (HostContainerKind::ProxmoxVm, "200", "win"),
                (HostContainerKind::Docker, "abcdef012345", "nginx"),
                (HostContainerKind::Docker, "deadbeef0123", "paused"),
                (HostContainerKind::Podman, "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", "podman-db"),
            ]
        );
        let web = &found.containers[0];
        assert!(web.running);
        assert_eq!(web.about, "Debian");
        let win = &found.containers[2];
        assert_eq!(win.node, "pve02");
        assert!(win.has_serial);
        assert_eq!(win.about, "Windows 11, 2022 or 2025");
        assert!(win.enter_command().is_err()); // on another node

        let docker = &found.containers[3];
        assert_eq!(docker.name, "nginx");
        assert!(docker.running);
        assert_eq!(docker.about, "nginx:latest");
        let paused = &found.containers[4];
        assert_eq!(paused.kind, HostContainerKind::Docker);
        assert_eq!(paused.status_label(), "已暂停");
        assert!(!paused.running);
        let podman = &found.containers[5];
        assert_eq!(podman.kind, HostContainerKind::Podman);
        assert!(podman.enter_command().is_ok());

        let shells: Vec<_> = found
            .shells
            .iter()
            .map(|s| (s.mux, s.id.as_str(), s.name.as_str()))
            .collect();
        assert_eq!(
            shells,
            vec![
                (HostMux::Tmux, "$2", "logs"),
                (HostMux::Tmux, "$1", "work"),
                (HostMux::Screen, "1234", "api"),
                (HostMux::Herdr, "build", "build"),
            ]
        );
    }

    #[test]
    fn enter_and_attach_commands_are_safe() {
        let lxc = HostContainer {
            kind: HostContainerKind::ProxmoxLxc,
            id: "100".into(),
            name: "web".into(),
            about: String::new(),
            status: String::new(),
            running: true,
            node: String::new(),
            has_serial: false,
        };
        assert_eq!(
            lxc.enter_command().unwrap(),
            "/usr/sbin/pct exec 100 -- env TERM=xterm-256color su -l root"
        );
        let stopped = HostContainer {
            running: false,
            ..lxc.clone()
        };
        assert!(stopped.enter_command().is_err());

        let vm = HostContainer {
            kind: HostContainerKind::ProxmoxVm,
            id: "200".into(),
            name: "win".into(),
            about: String::new(),
            status: String::new(),
            running: true,
            node: String::new(),
            has_serial: false,
        };
        assert!(vm.enter_command().unwrap_err().contains("串口"));
        let vm_serial = HostContainer {
            has_serial: true,
            ..vm
        };
        assert_eq!(vm_serial.enter_command().unwrap(), "/usr/sbin/qm terminal 200");

        let docker = HostContainer {
            kind: HostContainerKind::Docker,
            id: "abcdef012345".into(),
            name: "nginx".into(),
            about: String::new(),
            status: "Up 1 minute".into(),
            running: true,
            node: String::new(),
            has_serial: false,
        };
        let cmd = docker.enter_command().unwrap();
        assert!(cmd.starts_with("docker exec -it -e TERM=xterm-256color abcdef012345 "));

        let bad = HostContainer {
            id: "abc; rm -rf /".into(),
            ..docker
        };
        assert!(bad.enter_command().unwrap_err().contains("ID"));

        let tmux = HostShell {
            mux: HostMux::Tmux,
            id: "$3".into(),
            name: "ops".into(),
        };
        assert_eq!(tmux.attach_command().unwrap(), "tmux -u attach-session -t '$3'");
        let screen = HostShell {
            mux: HostMux::Screen,
            id: "1234".into(),
            name: "api".into(),
        };
        assert_eq!(screen.attach_command().unwrap(), "screen -U -x 1234.");
        let herdr = HostShell {
            mux: HostMux::Herdr,
            id: "build".into(),
            name: "build".into(),
        };
        assert!(herdr.attach_command().unwrap().contains("herdr session attach build"));
        let bad_tmux = HostShell {
            id: "$1; id".into(),
            ..HostShell {
                mux: HostMux::Tmux,
                id: "$1".into(),
                name: "x".into(),
            }
        };
        assert!(bad_tmux.attach_command().is_err());
    }

    #[test]
    fn rejects_truncated_output_and_cleans_names() {
        assert!(parse_look_output("==look 1\n==system\nNAME=x\n==end 0\n").is_none());
        assert!(parse_look_output("No /bin/sh here").is_none());

        let raw = "\u{202e}evil\u{0007}\n";
        assert_eq!(clean_text(raw), "evil");
    }

    #[test]
    fn missing_tools_without_server_are_not_notes() {
        let text = r#"
==look 1
==screen
No Sockets found in /run/screen/S-root.

==end 1
==tmux
no server running on /tmp/tmux-0/default
==end 1
==done
"#;
        let found = parse_look_output(text).unwrap();
        assert!(found.containers.is_empty());
        assert!(found.shells.is_empty());
        assert!(found.notes.is_empty());
    }
}
