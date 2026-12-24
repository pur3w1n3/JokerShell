//! 终端智能护眼着色（保守子集，对应旧版 `ui/src/lib/termColorize.ts`）。
//!
//! 只对「完整且不含控制序列的纯文本行」补充轻量 SGR 颜色：
//! - 已有 ANSI 配色 / TUI 备用缓冲 / 光标定位序列的行 100% 原样透传；
//! - 不修改任何控制序列，只给干净文本插入「立即复位」的颜色；
//! - 未完成的尾行（交互式键入）立即透传，不缓冲、不干扰光标。
//!
//! 覆盖：Shell 提示符/命令、Windows `dir`、Unix `ls -l`、日志级别、
//! HTTP 方法/版本、时间戳、URL、IPv4、UUID/MAC/哈希、key=value、
//! 路径、引号字符串、数字与常见布尔值。

const RESET: &str = "\x1b[0m";

fn paint(code: &str, text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("{code}{text}{RESET}")
    }
}

const PROMPT_USER: &str = "\x1b[1;92m";
const PROMPT_HOST: &str = "\x1b[1;96m";
const PROMPT_PATH: &str = "\x1b[1;94m";
const PROMPT_ROOT: &str = "\x1b[1;91m";
const COMMAND: &str = "\x1b[1;93m";
const SUBCOMMAND: &str = "\x1b[1;96m";
const FLAG: &str = "\x1b[95m";
const OP: &str = "\x1b[1;91m";
const STRING: &str = "\x1b[92m";
const VARIABLE: &str = "\x1b[95m";
const NUMBER: &str = "\x1b[93m";
const URL: &str = "\x1b[4;96m";
const PATH: &str = "\x1b[94m";
const KEY: &str = "\x1b[95m";
const HASH: &str = "\x1b[95m";
const DIM: &str = "\x1b[90m";
const INFO: &str = "\x1b[36m";
const ERROR: &str = "\x1b[31m";
const WARN: &str = "\x1b[33m";
const OK: &str = "\x1b[32m";
const HTTP_METHOD: &str = "\x1b[1;95m";
const LS_PERM_DIR: &str = "\x1b[1;94m";
const LS_PERM_LINK: &str = "\x1b[1;96m";
const LS_PERM_EXEC: &str = "\x1b[1;92m";
const LS_PERM_SPECIAL: &str = "\x1b[1;95m";

/// 每个终端会话一份状态：跟踪备用缓冲（TUI）与跨分块的转义序列残片。
#[derive(Default)]
pub(crate) struct SmartColorizer {
    alt_screen: bool,
    /// 结尾可能是半个转义序列时暂存（例如分块切开 `\x1b[`）。
    carry: Vec<u8>,
}

impl SmartColorizer {
    /// 喂入原始输出字节，返回应写入终端显示的字节。
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(bytes);
        if let Some(cut) = trailing_escape_prefix(&data) {
            self.carry = data[cut..].to_vec();
            data.truncate(cut);
        }
        self.update_alt_screen(&data);
        let Ok(text) = std::str::from_utf8(&data) else {
            // 非 UTF-8（二进制 / 编码中间态）：整块透传。
            return data;
        };
        if self.alt_screen {
            return data;
        }
        let mut out = String::with_capacity(text.len() + 64);
        let mut rest = text;
        let had_break = text.contains(['\n', '\r']) || find_row_sequence(text).is_some();
        loop {
            let next_line = rest.find(['\n', '\r']);
            let next_row = find_row_sequence(rest);
            let (pos, is_row) = match (next_line, next_row) {
                (None, None) => break,
                (Some(l), None) => (l, false),
                (None, Some(r)) => (r, true),
                (Some(l), Some(r)) => {
                    if r < l {
                        (r, true)
                    } else {
                        (l, false)
                    }
                }
            };
            if is_row {
                // ConPTY 行定位序列：前一屏幕行已完整，可安全着色。
                let (before, tail) = rest.split_at(pos);
                if !before.is_empty() {
                    out.push_str(&colorize_segment(before));
                }
                let len = row_sequence_len(tail);
                let (sep, tail2) = tail.split_at(len);
                out.push_str(sep);
                rest = tail2;
            } else {
                let end = if rest[pos..].starts_with("\r\n") {
                    pos + 2
                } else {
                    pos + 1
                };
                let (line, tail) = rest.split_at(end);
                out.push_str(&colorize_complete_line(line));
                rest = tail;
            }
        }
        // 尾行：有行分隔时按旧版规则着色（立即输出、不缓冲）；否则原样透传。
        if had_break {
            out.push_str(&colorize_segment(rest));
        } else {
            out.push_str(rest);
        }
        out.into_bytes()
    }

    fn update_alt_screen(&mut self, data: &[u8]) {
        let text = String::from_utf8_lossy(data);
        for marker in ["\x1b[?1049h", "\x1b[?47h", "\x1b[?1047h"] {
            if text.contains(marker) {
                self.alt_screen = true;
            }
        }
        for marker in ["\x1b[?1049l", "\x1b[?47l", "\x1b[?1047l"] {
            if text.contains(marker) {
                self.alt_screen = false;
            }
        }
    }
}

/// 数据末尾若是未完成的 CSI/OSC 前缀，返回其起始位置。
fn trailing_escape_prefix(data: &[u8]) -> Option<usize> {
    let start = data.iter().rposition(|b| *b == 0x1b)?;
    let tail = &data[start..];
    if tail.len() > 64 {
        return None;
    }
    if tail.len() == 1 {
        return Some(start);
    }
    match tail[1] {
        b'[' => {
            if tail[2..].iter().any(|b| (0x40..=0x7e).contains(b)) {
                None
            } else {
                Some(start)
            }
        }
        b']' => {
            let finished =
                tail[2..].windows(2).any(|w| w == b"\x1b\\") || tail[2..].contains(&0x07);
            if finished {
                None
            } else {
                Some(start)
            }
        }
        _ => None,
    }
}

/// 是否含真实 SGR 样式（裸复位 `ESC[m` / `ESC[0m` 之外）。
fn has_real_sgr(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'm' {
                let params = &text[i + 2..j];
                if !params.is_empty() && params != "0" {
                    return true;
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

/// 行首连续的 CSI 序列（原样保留）。
fn take_leading_csi(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    let mut end = 0;
    while end + 1 < bytes.len() && bytes[end] == 0x1b && bytes[end + 1] == b'[' {
        let mut j = end + 2;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';' || bytes[j] == b'?')
        {
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        end = j + 1;
    }
    (&text[..end], &text[end..])
}

/// 行尾连续的 CSI 序列。
fn take_trailing_csi(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    let mut start = bytes.len();
    while start >= 3 && bytes[start - 1].is_ascii_alphabetic() {
        let mut k = start - 1;
        while k > 0
            && (bytes[k - 1].is_ascii_digit() || bytes[k - 1] == b';' || bytes[k - 1] == b'?')
        {
            k -= 1;
        }
        if k >= 2 && bytes[k - 1] == b'[' && bytes[k - 2] == 0x1b {
            start = k - 2;
        } else {
            break;
        }
    }
    (&text[..start], &text[start..])
}

/// 正文中除 `ESC [ n C`（光标右移）与裸复位外仍有控制序列 → 跳过着色。
fn core_has_disallowed_esc(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() || bytes[i + 1] != b'[' {
            return true;
        }
        let mut j = i + 2;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
            j += 1;
        }
        if j >= bytes.len() {
            return true;
        }
        let params = &text[i + 2..j];
        match bytes[j] {
            b'm' if params.is_empty() || params == "0" => {}
            b'C' => {}
            _ => return true,
        }
        i = j + 1;
    }
    false
}

fn strip_bare_resets(text: &str) -> String {
    text.replace("\x1b[0m", "").replace("\x1b[m", "")
}

/// 分离行首/行尾 CSI，校验正文并去掉裸复位；不合格返回 None（整行透传）。
fn split_line_for_color(raw: &str) -> Option<(String, String, String)> {
    if has_real_sgr(raw) {
        return None;
    }
    let (prefix, rest) = take_leading_csi(raw);
    let (core, suffix) = take_trailing_csi(rest);
    if core.is_empty() || core_has_disallowed_esc(core) {
        return None;
    }
    let clean = strip_bare_resets(core);
    if clean.trim().is_empty() {
        return None;
    }
    Some((prefix.to_string(), clean, suffix.to_string()))
}

/// 查找 ConPTY 行定位序列（`ESC [ row ; col H/f`）的起始下标。
fn find_row_sequence(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() && matches!(bytes[j], b'H' | b'f') && j > i + 2 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// 行定位序列的长度（从起始 ESC 到终止 H/f）。
fn row_sequence_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut j = 2;
    while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
        j += 1;
    }
    (j + 1).min(bytes.len())
}

/// 无行结束符的屏幕行片段：干净则着色，否则原样。
fn colorize_segment(seg: &str) -> String {
    match split_line_for_color(seg) {
        Some((prefix, clean, suffix)) => format!("{prefix}{}{suffix}", colorize_body(&clean)),
        None => seg.to_string(),
    }
}

fn colorize_complete_line(line: &str) -> String {
    let body = line.trim_end_matches(['\r', '\n']);
    let terminator = &line[body.len()..];
    match split_line_for_color(body) {
        Some((prefix, clean, suffix)) => {
            format!("{prefix}{}{suffix}{terminator}", colorize_body(&clean))
        }
        None => line.to_string(),
    }
}

fn colorize_body(line: &str) -> String {
    if let Some(colored) = colorize_win_dir(line) {
        return colored;
    }
    if let Some(colored) = colorize_unix_ls(line) {
        return colored;
    }
    if let Some(colored) = colorize_prompt_line(line) {
        return colored;
    }
    // 旧版：过短的行不做通用着色，避免干扰单字符交互回显。
    if line.chars().count() < 2 {
        return line.to_string();
    }
    if looks_like_shell_command(line) {
        return colorize_command(line);
    }
    colorize_inline(line)
}

// ── 提示符 / 命令行 ────────────────────────────────────────────────────────

fn is_wrapper(word: &str) -> bool {
    matches!(
        word,
        "sudo" | "env" | "time" | "nohup" | "nice" | "command" | "exec" | "watch" | "strace"
    )
}

/// 识别行首提示符（Windows `C:\...>` / PowerShell `PS C:\...>` / Unix `user@host:path$`）。
fn colorize_prompt_line(line: &str) -> Option<String> {
    // 保留行首空白（旧版提示符正则的 m[1]）。
    let trimmed = line.trim_start();
    let lead = &line[..line.len() - trimmed.len()];
    let bytes = trimmed.as_bytes();
    // 虚拟环境前缀：(venv) user@host:~$
    if trimmed.starts_with('(') {
        if let Some(end) = trimmed.find(") ") {
            if end < 40 {
                if let Some(rest_colored) = colorize_prompt_line(&trimmed[end + 2..]) {
                    return Some(format!(
                        "{lead}{} {}",
                        paint(VARIABLE, &trimmed[..=end]),
                        rest_colored
                    ));
                }
            }
        }
    }
    if let Some(rest) = trimmed.strip_prefix("PS ") {
        if let Some(pos) = rest.find('>') {
            let (path, cmd) = (&rest[..pos], &rest[pos + 1..]);
            return Some(format!(
                "{lead}{}{}{} {}",
                paint(INFO, "PS"),
                paint(PROMPT_PATH, path),
                paint(PROMPT_ROOT, ">"),
                colorize_command(cmd.trim_start())
            ));
        }
    }
    if bytes.len() > 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
        if let Some(pos) = trimmed.find('>') {
            let (prompt, cmd) = trimmed.split_at(pos + 1);
            return Some(format!(
                "{lead}{} {}",
                paint(PROMPT_PATH, prompt),
                colorize_command(cmd.trim_start())
            ));
        }
    }
    // [root@host ~]# command
    if let Some(body) = trimmed.strip_prefix('[') {
        if let Some(close) = body.find(']') {
            let inside = &body[..close];
            if let Some((user, host_path)) = inside.split_once('@') {
                let after = &body[close + 1..];
                let sym = after.chars().next().unwrap_or(' ');
                if matches!(sym, '#' | '$' | '%') {
                    let (host, path) = match host_path.find(char::is_whitespace) {
                        Some(p) => (&host_path[..p], host_path[p..].trim_start()),
                        None => (host_path, ""),
                    };
                    let cmd = after[1..].trim_start();
                    return Some(format!(
                        "{lead}{}{}{}{}{}{} {}",
                        paint(DIM, "["),
                        paint(PROMPT_USER, user),
                        paint(DIM, "@"),
                        paint(PROMPT_HOST, host),
                        paint(PROMPT_PATH, &format!(" {path}]")),
                        paint(
                            if sym == '#' { PROMPT_ROOT } else { PROMPT_USER },
                            &sym.to_string()
                        ),
                        colorize_command(cmd)
                    ));
                }
            }
        }
    }
    if let Some(at) = trimmed.find('@') {
        if at > 0 && at < 40 {
            if let Some(colon) = trimmed[at..].find(':').map(|p| p + at) {
                let tail = &trimmed[colon + 1..];
                if let Some(sig) = tail.find(['$', '#', '%']) {
                    let path = &tail[..sig];
                    let sym = &tail[sig..sig + 1];
                    let cmd = tail[sig + 1..].trim_start();
                    return Some(format!(
                        "{lead}{}{}{}{} {}",
                        paint(PROMPT_USER, &trimmed[..at]),
                        paint(PROMPT_HOST, &trimmed[at..colon]),
                        paint(PROMPT_PATH, path),
                        paint(if sym == "#" { PROMPT_ROOT } else { PROMPT_USER }, sym),
                        colorize_command(cmd)
                    ));
                }
            }
        }
    }
    None
}

/// 常见 Shell 命令（旧版 SHELL_COMMANDS 的常用子集）。
fn is_shell_command(w: &str) -> bool {
    matches!(
        w,
        "ls" | "ll"
            | "la"
            | "dir"
            | "cd"
            | "pwd"
            | "pushd"
            | "popd"
            | "cat"
            | "less"
            | "more"
            | "head"
            | "tail"
            | "grep"
            | "egrep"
            | "fgrep"
            | "rg"
            | "sed"
            | "awk"
            | "find"
            | "locate"
            | "which"
            | "whereis"
            | "file"
            | "stat"
            | "df"
            | "du"
            | "free"
            | "top"
            | "htop"
            | "ps"
            | "pgrep"
            | "pkill"
            | "kill"
            | "killall"
            | "mount"
            | "umount"
            | "fdisk"
            | "chmod"
            | "chown"
            | "chgrp"
            | "ln"
            | "cp"
            | "mv"
            | "rm"
            | "mkdir"
            | "rmdir"
            | "touch"
            | "tar"
            | "gzip"
            | "gunzip"
            | "bzip2"
            | "xz"
            | "zip"
            | "unzip"
            | "curl"
            | "wget"
            | "ssh"
            | "scp"
            | "rsync"
            | "sftp"
            | "ftp"
            | "ping"
            | "traceroute"
            | "tracepath"
            | "ip"
            | "ifconfig"
            | "route"
            | "netstat"
            | "ss"
            | "nmap"
            | "nc"
            | "telnet"
            | "dig"
            | "nslookup"
            | "host"
            | "whoami"
            | "uptime"
            | "uname"
            | "hostname"
            | "env"
            | "export"
            | "unset"
            | "alias"
            | "source"
            | "echo"
            | "printf"
            | "sleep"
            | "date"
            | "history"
            | "clear"
            | "man"
            | "vim"
            | "vi"
            | "nano"
            | "emacs"
            | "code"
            | "make"
            | "cmake"
            | "gcc"
            | "g++"
            | "clang"
            | "clang++"
            | "openssl"
            | "ssh-keygen"
            | "useradd"
            | "usermod"
            | "userdel"
            | "passwd"
            | "groupadd"
            | "su"
            | "sudo"
            | "tmux"
            | "screen"
            | "nohup"
            | "nginx"
            | "mysql"
            | "psql"
            | "redis-cli"
            | "mongo"
            | "sqlite3"
            | "java"
            | "javac"
            | "mvn"
            | "gradle"
            | "apt"
            | "apt-get"
            | "apt-cache"
            | "dpkg"
            | "yum"
            | "dnf"
            | "apk"
            | "pacman"
            | "brew"
            | "pip"
            | "pip3"
            | "npm"
            | "yarn"
            | "pnpm"
            | "node"
            | "python"
            | "python3"
            | "cargo"
            | "rustc"
            | "rustup"
            | "git"
            | "docker"
            | "docker-compose"
            | "kubectl"
            | "helm"
            | "systemctl"
            | "service"
            | "journalctl"
            | "crontab"
            | "reboot"
            | "shutdown"
            | "poweroff"
            | "halt"
            | "strace"
            | "ltrace"
            | "lsof"
            | "watch"
            | "time"
            | "nice"
            | "tee"
            | "xargs"
            | "powershell"
            | "pwsh"
            | "cmd"
            | "ipconfig"
            | "tasklist"
            | "taskkill"
            | "reg"
            | "sc"
            | "net"
            | "wsl"
    )
}

fn is_path_like(w: &str) -> bool {
    w.starts_with("./")
        || w.starts_with("../")
        || w.starts_with('/')
        || w.starts_with("~/")
        || (w.len() > 2 && w.as_bytes()[1] == b':' && matches!(w.as_bytes()[2], b'\\' | b'/'))
}

/// 普通输出行是否像一条 Shell 命令（旧版 looksLikeShellCommand）。
fn looks_like_shell_command(line: &str) -> bool {
    let trimmed = line.trim_start();
    let Some(first) = trimmed.split_whitespace().next() else {
        return false;
    };
    if is_path_like(first) || is_shell_command(first) {
        return true;
    }
    let mut it = trimmed.split_whitespace().peekable();
    while let Some(tok) = it.peek() {
        let is_assign = tok.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_')
        });
        if !is_assign {
            break;
        }
        it.next();
    }
    it.next()
        .is_some_and(|w| is_path_like(w) || is_shell_command(w) || is_wrapper(w))
}

fn colorize_command(cmd: &str) -> String {
    if cmd.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut expect_command = true;
    let mut subcommand_pending = false;
    for token in cmd.split_inclusive(char::is_whitespace) {
        let trimmed = token.trim();
        let trailing = &token[trimmed.len()..];
        if trimmed.is_empty() {
            out.push_str(token);
            continue;
        }
        if matches!(
            trimmed,
            "|" | "||" | "&&" | ";" | "&" | ">" | ">>" | "<" | "2>" | "2>&1"
        ) {
            let chain = matches!(trimmed, "|" | "||" | "&&" | ";" | "&");
            expect_command = chain;
            subcommand_pending = false;
            out.push_str(&paint(OP, trimmed));
        } else if trimmed.starts_with('"') || trimmed.starts_with('\'') {
            expect_command = false;
            subcommand_pending = false;
            out.push_str(&paint(STRING, trimmed));
        } else if trimmed.starts_with('-') {
            if let Some((k, v)) = trimmed.split_once('=') {
                out.push_str(&format!(
                    "{}{}{}",
                    paint(FLAG, k),
                    paint(DIM, "="),
                    colorize_inline(v)
                ));
            } else {
                out.push_str(&paint(FLAG, trimmed));
            }
        } else if trimmed.contains('=')
            && !trimmed.starts_with('=')
            && trimmed.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty()
                    && k.chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
            })
        {
            // 环境变量赋值：不改变 expectCommand（FOO=bar cmd 中的 cmd 仍是命令）。
            let (k, v) = trimmed.split_once('=').unwrap();
            out.push_str(&format!(
                "{}{}{}",
                paint(VARIABLE, k),
                paint(DIM, "="),
                colorize_inline(v)
            ));
        } else if expect_command {
            let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
            out.push_str(&paint(COMMAND, trimmed));
            if !is_wrapper(base) {
                expect_command = false;
                subcommand_pending = true;
            }
        } else if subcommand_pending {
            subcommand_pending = false;
            let special = trimmed.starts_with(['-', '+', '.', '/', '~', '$'])
                || trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
                || is_path_token(trimmed)
                || ["http://", "https://", "ssh://", "sftp://", "ftp://"]
                    .iter()
                    .any(|p| trimmed.starts_with(p));
            if special {
                out.push_str(&colorize_inline(trimmed));
            } else {
                out.push_str(&paint(SUBCOMMAND, trimmed));
            }
        } else if is_path_token(trimmed) {
            out.push_str(&paint(PATH, trimmed));
        } else if trimmed.chars().all(|c| c.is_ascii_digit()) {
            out.push_str(&paint(NUMBER, trimmed));
        } else {
            let file_colored = colorize_file_name(trimmed);
            if file_colored != trimmed {
                out.push_str(&file_colored);
            } else {
                out.push_str(&colorize_inline(trimmed));
            }
        }
        out.push_str(trailing);
    }
    out
}

fn is_path_token(tok: &str) -> bool {
    if matches!(tok, "." | ".." | "~" | "/") {
        return true;
    }
    if tok.len() > 2 && tok.as_bytes()[1] == b':' && matches!(tok.as_bytes()[2], b'\\' | b'/') {
        return true;
    }
    if tok.starts_with('/')
        || tok.starts_with("~/")
        || tok.starts_with("./")
        || tok.starts_with("../")
    {
        return true;
    }
    tok.contains('/')
        && !tok.contains("://")
        && tok
            .chars()
            .all(|c| c.is_alphanumeric() || "_./-@%+~".contains(c))
}

// ── Windows dir ───────────────────────────────────────────────────────────

fn colorize_win_dir(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if (trimmed.contains("个文件") || trimmed.contains("File(s)"))
        && (trimmed.contains("字节") || trimmed.contains("bytes"))
    {
        // 旧版：文件数 info、说明文字 dim、字节数 lsSize（品红）、尾部 dim。
        let mut numbers = 0;
        return Some(
            trimmed
                .split_whitespace()
                .map(|t| {
                    let is_num = t.chars().all(|c| c.is_ascii_digit()) || t.contains(',');
                    if is_num {
                        numbers += 1;
                        if numbers == 1 {
                            paint(INFO, t)
                        } else {
                            paint(KEY, t)
                        }
                    } else if t.contains("个文件")
                        || t.contains("File(s)")
                        || t.contains("字节")
                        || t.contains("bytes")
                    {
                        paint(DIM, t)
                    } else {
                        t.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    if let Some(pos) = trimmed.find("Directory of ") {
        let (prefix, rest) = trimmed.split_at(pos);
        let path = &rest["Directory of ".len()..];
        return Some(format!(
            "{}{}{}",
            paint(DIM, prefix),
            paint(DIM, "Directory of "),
            paint(PATH, path)
        ));
    }
    if trimmed.starts_with("Volume in drive")
        || trimmed.starts_with("Volume Serial Number")
        || trimmed.contains("中的卷")
        || trimmed.contains("卷的序列号")
    {
        return Some(paint(DIM, line));
    }
    if let Some(pos) = trimmed.find("的目录") {
        let (path, suffix) = trimmed.split_at(pos);
        return Some(format!("{}{}", paint(PATH, path), paint(DIM, suffix)));
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    // 严格要求「纯数字日期 + HH:MM 时间 + 大小/<DIR>」，避免把日志时间戳误判成 dir 行。
    if parts.len() < 3
        || parts[0].len() < 8
        || !parts[0].contains(['/', '-'])
        || !parts[0]
            .chars()
            .all(|c| c.is_ascii_digit() || c == '/' || c == '-')
        || !parts[1].contains(':')
    {
        return None;
    }
    let size_ok =
        parts[2].starts_with('<') || parts[2].chars().all(|c| c.is_ascii_digit() || c == ',');
    if !size_ok {
        return None;
    }
    let (date, time, size) = (parts[0], parts[1], parts[2]);
    let name = parts[3..].join(" ");
    let size_painted = if size.starts_with('<') {
        paint(LS_PERM_DIR, size)
    } else {
        paint(NUMBER, size)
    };
    // 链接/junction 显示为 `name [target]`：名称 info、目标 dim（旧版行为）。
    let name_painted = if size.starts_with('<') {
        match name.split_once(" [") {
            Some((link, target)) if target.ends_with(']') => {
                format!(
                    "{}{}",
                    paint(INFO, link),
                    paint(DIM, &format!(" [{target}"))
                )
            }
            _ => paint(PATH, &name),
        }
    } else {
        colorize_file_name(&name)
    };
    Some(format!(
        "{}{}  {}  {}",
        paint(DIM, date),
        paint(DIM, time),
        size_painted,
        name_painted
    ))
}

fn colorize_file_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    let code = match ext {
        "exe" | "msi" | "bat" | "cmd" | "ps1" | "sh" | "dll" | "so" | "dylib" | "bin" => {
            PROMPT_USER
        }
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "iso" | "cab"
        | "deb" | "rpm" | "dmg" | "jar" | "war" | "apk" | "ipa" => ERROR,
        "json" | "jsonc" | "yaml" | "yml" | "toml" | "ini" | "conf" | "cfg" | "xml" | "env"
        | "lock" | "plist" => WARN,
        "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "java" | "c" | "cc" | "cpp" | "h"
        | "hpp" | "cs" | "rb" | "php" | "lua" | "sql" | "css" | "html" | "vue" => INFO,
        "db" | "sqlite" | "sqlite3" | "parquet" | "duckdb" => KEY,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "bmp" | "mp4" | "mkv" | "mp3"
        | "wav" | "pdf" | "ttf" | "otf" => KEY,
        "md" | "txt" | "log" | "csv" | "tsv" | "doc" | "docx" | "xlsx" | "pptx" | "rtf" => OK,
        _ if name.starts_with('.') => DIM,
        _ => "",
    };
    if code.is_empty() {
        name.to_string()
    } else {
        paint(code, name)
    }
}

// ── Unix ls -l ───────────────────────────────────────────────────────────

fn colorize_unix_ls(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("total ") {
        if rest.trim().chars().all(|c| c.is_ascii_digit()) {
            return Some(format!(
                "{}{}",
                paint(DIM, "total "),
                paint(NUMBER, rest.trim())
            ));
        }
    }
    let mut it = trimmed.split_whitespace();
    let perm = it.next()?;
    if perm.len() < 10 || !perm.starts_with(['-', 'd', 'l', 'c', 'b', 'p', 's']) {
        return None;
    }
    let rest = &trimmed[perm.len()..];
    let pcode = if perm.starts_with('d') {
        LS_PERM_DIR
    } else if perm.starts_with('l') {
        LS_PERM_LINK
    } else if perm.chars().skip(1).take(9).any(|c| c == 'x') {
        LS_PERM_EXEC
    } else {
        ""
    };
    let mut out = paint(pcode, perm);
    let mut fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.len() >= 8 {
        // 前 7 列：links owner group size month day time，其余为文件名（可能含 -> 目标）。
        let name = fields.split_off(7).join(" ");
        out.push(' ');
        out.push_str(&paint(INFO, fields[0]));
        out.push(' ');
        out.push_str(&paint(NUMBER, fields[1]));
        out.push(' ');
        out.push_str(&paint(OK, fields[2]));
        out.push(' ');
        out.push_str(&paint(KEY, fields[3]));
        out.push(' ');
        out.push_str(&paint(DIM, &format!("{} {}", fields[4], fields[5])));
        out.push(' ');
        out.push_str(&paint(INFO, fields[6]));
        out.push(' ');
        let kind = perm.chars().next().unwrap_or('-');
        if kind == 'd' {
            out.push_str(&paint(LS_PERM_DIR, &name));
        } else if kind == 'l' {
            if let Some((link, target)) = name.split_once(" -> ") {
                out.push_str(&paint(LS_PERM_LINK, link));
                out.push_str(&paint(HASH, " -> "));
                out.push_str(&paint(INFO, target));
            } else {
                out.push_str(&paint(LS_PERM_LINK, &name));
            }
        } else if matches!(kind, 'b' | 'c' | 'p' | 's') {
            out.push_str(&paint(LS_PERM_SPECIAL, &name));
        } else if perm.contains('x') {
            out.push_str(&paint(LS_PERM_EXEC, &name));
        } else {
            out.push_str(&colorize_file_name(&name));
        }
        return Some(out);
    }
    Some(out + &colorize_inline(rest))
}

// ── 行内 token ───────────────────────────────────────────────────────────

fn is_boundary(c: Option<char>) -> bool {
    c.is_none_or(|c| c.is_whitespace() || "\"'<>()[]{};,".contains(c))
}

fn colorize_inline(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len() + 16);
    let mut i = 0;
    let mut http_pending = false;
    while i < chars.len() {
        let rest: String = chars[i..].iter().collect();
        // URL
        if [
            "http://", "https://", "ws://", "wss://", "ssh://", "sftp://", "ftp://",
        ]
        .iter()
        .any(|s| rest.starts_with(*s) && is_boundary(chars.get(i.wrapping_sub(1)).copied()))
        {
            let mut j = i;
            while j < chars.len() && !chars[j].is_whitespace() && !"\"'<>)]".contains(chars[j]) {
                j += 1;
            }
            out.push_str(&paint(URL, &chars[i..j].iter().collect::<String>()));
            i = j;
            continue;
        }
        // syslog 时间戳：Dec 22 10:00:00（日可为空格补齐）
        if is_boundary(chars.get(i.wrapping_sub(1)).copied()) {
            if let Some(end) = scan_syslog(&chars, i) {
                out.push_str(&paint(DIM, &chars[i..end].iter().collect::<String>()));
                i = end;
                continue;
            }
        }
        // 时间戳
        if i + 19 <= chars.len()
            && chars[i].is_ascii_digit()
            && (chars[i + 4] == '-' || chars[i + 4] == '/')
            && (chars[i + 7] == '-' || chars[i + 7] == '/')
            && (chars[i + 10] == 'T' || chars[i + 10] == ' ')
            && chars[i + 13] == ':'
            && chars[i + 16] == ':'
        {
            let mut j = i + 19;
            while j < chars.len()
                && (chars[j].is_ascii_digit()
                    || matches!(chars[j], '.' | ',' | 'Z' | '+' | '-' | ':'))
            {
                j += 1;
            }
            out.push_str(&paint(DIM, &chars[i..j].iter().collect::<String>()));
            i = j;
            continue;
        }
        // IPv4（可带端口 / CIDR）
        if chars[i].is_ascii_digit() && is_boundary(chars.get(i.wrapping_sub(1)).copied()) {
            if let Some((mut j, groups)) = scan_ipv4(&chars, i) {
                if groups == 4 {
                    if j < chars.len() && chars[j] == ':' {
                        let mut k = j + 1;
                        while k < chars.len() && chars[k].is_ascii_digit() {
                            k += 1;
                        }
                        if k > j + 1 {
                            j = k;
                        }
                    }
                    if j < chars.len() && chars[j] == '/' {
                        let mut k = j + 1;
                        while k < chars.len() && chars[k].is_ascii_digit() {
                            k += 1;
                        }
                        j = k;
                    }
                    out.push_str(&paint(INFO, &chars[i..j].iter().collect::<String>()));
                    i = j;
                    continue;
                }
            }
        }
        // MAC 地址（aa:bb:cc:dd:ee:ff / aa-bb-...）
        if chars[i].is_ascii_hexdigit() && is_boundary(chars.get(i.wrapping_sub(1)).copied()) {
            if let Some(end) = scan_mac(&chars, i) {
                out.push_str(&paint(HASH, &chars[i..end].iter().collect::<String>()));
                i = end;
                continue;
            }
        }
        // 常见拒绝/错误短语
        {
            let lower = rest.to_lowercase();
            let mut painted = false;
            for (phrase, code) in [
                ("permission denied", ERROR),
                ("access denied", ERROR),
                ("no such file or directory", WARN),
                ("command not found", WARN),
                ("拒绝访问", ERROR),
                ("没有那个文件或目录", WARN),
            ] {
                if lower.starts_with(phrase) {
                    let end = (i + phrase.chars().count()).min(chars.len());
                    out.push_str(&paint(code, &chars[i..end].iter().collect::<String>()));
                    i = end;
                    painted = true;
                    break;
                }
            }
            if painted {
                continue;
            }
        }
        // 0x 十六进制
        if i + 2 < chars.len()
            && chars[i] == '0'
            && matches!(chars[i + 1], 'x' | 'X')
            && chars[i + 2].is_ascii_hexdigit()
        {
            let mut j = i + 2;
            while j < chars.len() && chars[j].is_ascii_hexdigit() {
                j += 1;
            }
            out.push_str(&paint(HASH, &chars[i..j].iter().collect::<String>()));
            i = j;
            continue;
        }
        // UUID / MAC / 十六进制哈希
        if chars[i].is_ascii_hexdigit() && is_boundary(chars.get(i.wrapping_sub(1)).copied()) {
            let mut j = i;
            let mut has_digit = false;
            while j < chars.len() && (chars[j].is_ascii_hexdigit() || chars[j] == '-') {
                has_digit |= chars[j].is_ascii_digit();
                j += 1;
            }
            let dashes = chars[i..j].iter().filter(|c| **c == '-').count();
            if has_digit && j - i >= 7 && matches!(dashes, 0 | 4 | 5) {
                out.push_str(&paint(HASH, &chars[i..j].iter().collect::<String>()));
                i = j;
                continue;
            }
        }
        // 引号字符串
        if matches!(chars[i], '"' | '\'') {
            let quote = chars[i];
            let mut j = i + 1;
            while j < chars.len() {
                if chars[j] == '\\' && j + 1 < chars.len() {
                    j += 2;
                    continue;
                }
                if chars[j] == quote {
                    j += 1;
                    break;
                }
                j += 1;
            }
            out.push_str(&paint(STRING, &chars[i..j].iter().collect::<String>()));
            i = j;
            continue;
        }
        // $VAR / ${VAR} / $? 变量
        if chars[i] == '$' {
            let mut j = i + 1;
            if j < chars.len() && chars[j] == '{' {
                while j < chars.len() && chars[j] != '}' {
                    j += 1;
                }
                if j < chars.len() {
                    j += 1;
                }
            } else {
                while j < chars.len()
                    && (chars[j].is_alphanumeric()
                        || matches!(chars[j], '_' | '?' | '!' | '#' | '@' | '$'))
                {
                    j += 1;
                }
            }
            if j > i + 1 {
                out.push_str(&paint(VARIABLE, &chars[i..j].iter().collect::<String>()));
                i = j;
                continue;
            }
        }
        // 单词 / 数字 / 键值 / 路径
        if chars[i].is_alphanumeric() || "_~/.-+@%\\:".contains(chars[i]) {
            let mut j = i;
            while j < chars.len()
                && (chars[j].is_alphanumeric() || "_~/.-+@%\\:".contains(chars[j]))
            {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            let upper = word.to_ascii_uppercase();
            let is_key_eq = j < chars.len() && chars[j] == '=';
            // 上下文：HTTP 版本或 status= 之后的 3 位状态码按类别着色。
            let http_ctx = std::mem::take(&mut http_pending);
            let colored = if let Some(c) = level_color(&upper) {
                Some(paint(c, &word))
            } else if word == "HTTP" || word.starts_with("HTTP/") || is_http_method(&word) {
                http_pending = word.starts_with("HTTP/");
                Some(paint(HTTP_METHOD, &word))
            } else if http_ctx && word.len() == 3 && word.chars().all(|c| c.is_ascii_digit()) {
                let code = match word.as_bytes()[0] {
                    b'2' => OK,
                    b'4' => WARN,
                    b'5' => ERROR,
                    _ => NUMBER,
                };
                Some(paint(code, &word))
            } else if j < chars.len() && chars[j] == '=' {
                if word.eq_ignore_ascii_case("status") {
                    http_pending = true;
                }
                Some(format!("{}{}", paint(KEY, &word), paint(DIM, "=")))
            } else if word.contains('@') && word.rsplit('@').next().is_some_and(|d| d.contains('.'))
            {
                Some(paint(KEY, &word))
            } else if is_path_token(&word) && word.contains(['/', '\\']) {
                Some(paint(PATH, &word))
            } else if let Some((num, unit)) = split_number_unit(&word) {
                Some(format!("{NUMBER}{num}{DIM}{unit}{RESET}"))
            } else if matches!(
                word.as_str(),
                "true" | "false" | "null" | "undefined" | "enabled" | "disabled"
            ) {
                Some(paint(KEY, &word))
            } else {
                None
            };
            match colored {
                Some(c) => out.push_str(&c),
                None => out.push_str(&word),
            }
            // key=value 的等号已由 key 分支着色输出，跳过它避免重复。
            i = if is_key_eq { j + 1 } else { j };
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// MAC 地址：6 组 2 位十六进制，分隔符一致（: 或 -）。
fn scan_mac(chars: &[char], start: usize) -> Option<usize> {
    if start + 17 > chars.len() {
        return None;
    }
    let sep = chars[start + 2];
    if sep != ':' && sep != '-' {
        return None;
    }
    for g in 0..6 {
        let base = start + g * 3;
        if !chars[base].is_ascii_hexdigit() || !chars[base + 1].is_ascii_hexdigit() {
            return None;
        }
        if g < 5 && chars[base + 2] != sep {
            return None;
        }
    }
    let end = start + 17;
    if chars
        .get(end)
        .is_some_and(|c| c.is_ascii_hexdigit() || *c == ':' || *c == '-')
    {
        return None;
    }
    Some(end)
}

/// syslog 时间戳 `Dec 22 10:00:00` / `Dec  2 10:00:00`，返回结束下标。
fn scan_syslog(chars: &[char], start: usize) -> Option<usize> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if start + 15 > chars.len() {
        return None;
    }
    let mon: String = chars[start..start + 3].iter().collect();
    if !MONTHS.contains(&mon.as_str()) || chars[start + 3] != ' ' {
        return None;
    }
    let day_ok = (chars[start + 4].is_ascii_digit() && chars[start + 5].is_ascii_digit())
        || (chars[start + 4] == ' ' && chars[start + 5].is_ascii_digit());
    if !day_ok || chars[start + 6] != ' ' {
        return None;
    }
    if !(chars[start + 7].is_ascii_digit()
        && chars[start + 8].is_ascii_digit()
        && chars[start + 9] == ':'
        && chars[start + 10].is_ascii_digit()
        && chars[start + 11].is_ascii_digit()
        && chars[start + 12] == ':'
        && chars[start + 13].is_ascii_digit()
        && chars[start + 14].is_ascii_digit())
    {
        return None;
    }
    Some(start + 15)
}

/// 拆出数字与单位（10ms / 1.5KB / 80%），两者都非空才算匹配。
fn split_number_unit(word: &str) -> Option<(&str, &str)> {
    let split = word
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || *c == '.' || *c == ','))
        .map(|(i, _)| i)
        .unwrap_or(word.len());
    let (num, unit) = word.split_at(split);
    if num.is_empty() || unit.is_empty() || !num.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    if unit
        .chars()
        .all(|c| c.is_alphabetic() || c == '%' || c == 'µ')
    {
        Some((num, unit))
    } else {
        None
    }
}

fn scan_ipv4(chars: &[char], start: usize) -> Option<(usize, u32)> {
    let mut i = start;
    let mut groups = 0;
    loop {
        let begin = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i == begin || i - begin > 3 {
            return None;
        }
        let val: u32 = chars[begin..i].iter().collect::<String>().parse().ok()?;
        if val > 255 {
            return None;
        }
        groups += 1;
        if i < chars.len() && chars[i] == '.' && groups < 4 {
            i += 1;
            continue;
        }
        return Some((i, groups));
    }
}

fn is_http_method(word: &str) -> bool {
    matches!(
        word,
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS" | "CONNECT"
    )
}

fn level_color(u: &str) -> Option<&'static str> {
    match u {
        "ERROR" | "FATAL" | "CRITICAL" | "CRIT" | "PANIC" | "FAILED" | "FAILURE" | "DENIED"
        | "REFUSED" | "UNAUTHORIZED" | "FORBIDDEN" | "EXCEPTION" | "ERR" | "SEVERE" => Some(ERROR),
        "WARNING" | "WARN" | "DEPRECATED" | "TIMEOUT" | "RETRY" | "SKIPPED" | "CONFLICT"
        | "DEGRADED" => Some(WARN),
        "SUCCESS" | "SUCCEEDED" | "PASSED" | "PASS" | "ACTIVE" | "RUNNING" | "CONNECTED"
        | "ESTABLISHED" | "LISTENING" | "READY" | "HEALTHY" | "ONLINE" | "OK" | "STARTED"
        | "ENABLED" => Some(OK),
        "INFO" | "NOTICE" => Some(INFO),
        "DEBUG" | "TRACE" | "VERBOSE" => Some(DIM),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn colorized(line: &str) -> String {
        let mut c = SmartColorizer::default();
        String::from_utf8(c.feed(format!("{line}\r\n").as_bytes())).unwrap()
    }

    #[test]
    fn log_line_tokens_are_colored() {
        let out = colorized("2026-12-22T10:00:00Z INFO connect 192.168.1.2:22 ok");
        assert!(out.contains(DIM), "timestamp dim: {out:?}");
        assert!(out.contains(INFO), "INFO cyan: {out:?}");
        assert!(out.contains("\x1b[36m192.168.1.2:22"), "ip cyan: {out:?}");
        assert!(out.contains(OK), "ok green: {out:?}");
    }

    fn strip_sgr(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for n in chars.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn spaces_are_preserved() {
        for line in [
            "a INFO b",
            "x 10.1.2.3 y",
            "q colorize-probe r",
            "2026-12-22T10:00:00Z INFO z",
        ] {
            let out = colorize_inline(line);
            assert_eq!(strip_sgr(&out), line);
        }
    }

    #[test]
    fn probe_line_preserves_text() {
        let out = colorized("2026-12-22T10:00:00Z INFO colorize-probe 10.1.2.3");
        assert_eq!(
            strip_sgr(&out),
            "2026-12-22T10:00:00Z INFO colorize-probe 10.1.2.3\r\n"
        );
    }

    #[test]
    fn ansi_and_alt_screen_pass_through() {
        let mut c = SmartColorizer::default();
        let ansi = b"\x1b[31mred\x1b[0m\r\n";
        assert_eq!(c.feed(ansi), ansi.to_vec());
        let mut c = SmartColorizer::default();
        let tui = b"\x1b[?1049halt\r\ntext\r\n";
        assert_eq!(c.feed(tui), tui.to_vec(), "备用缓冲整体透传");
        let more = b"still tui\r\n";
        assert_eq!(c.feed(more), more.to_vec());
        let back = b"\x1b[?1049lplain line\r\n";
        let out = String::from_utf8(c.feed(back)).unwrap();
        assert!(out.starts_with("\x1b[?1049l"));
    }

    #[test]
    fn conpty_row_sequences_are_preserved_and_colorized() {
        let mut c = SmartColorizer::default();
        let input = b"\x1b[1;1Hhello\r\n\x1b[2;1HERROR something\r\n";
        let out = String::from_utf8(c.feed(input)).unwrap();
        assert!(out.contains("\x1b[1;1H"), "{out:?}");
        assert!(out.contains("\x1b[2;1H"), "{out:?}");
        assert!(out.contains(ERROR), "error row colored: {out:?}");
    }

    #[test]
    fn incomplete_line_passes_through_without_buffering() {
        let mut c = SmartColorizer::default();
        assert_eq!(c.feed(b"typed-"), b"typed-".to_vec());
        assert_eq!(c.feed(b"more"), b"more".to_vec());
    }

    #[test]
    fn trailing_line_is_colored_only_after_a_row_break() {
        let mut c = SmartColorizer::default();
        let plain = b"user@host:~$ ls";
        assert_eq!(c.feed(plain), plain.to_vec(), "无行分隔尾行不着色");
        let mut c = SmartColorizer::default();
        let out = String::from_utf8(c.feed(b"first\r\nuser@host:~$ ls")).unwrap();
        assert!(out.contains(&format!("{COMMAND}ls")), "{out:?}");
    }

    #[test]
    fn split_escape_sequence_is_rejoined() {
        let mut c = SmartColorizer::default();
        assert_eq!(c.feed(b"abc\x1b["), b"abc".to_vec());
        assert_eq!(c.feed(b"31mdef\r\n"), b"\x1b[31mdef\r\n".to_vec());
    }

    #[test]
    fn shell_prompt_and_command_are_colored() {
        let out = colorized("user@host:~$ ls -la /tmp");
        assert!(out.contains(PROMPT_USER), "{out:?}");
        assert!(out.contains(PROMPT_HOST), "{out:?}");
        assert!(out.contains(COMMAND), "{out:?}");
        assert!(out.contains(FLAG), "{out:?}");
        assert!(out.contains(PATH), "{out:?}");
        let out = colorized("user@host:~$ git status");
        assert!(out.contains(&format!("{COMMAND}git")), "{out:?}");
        assert!(out.contains(&format!("{SUBCOMMAND}status")), "{out:?}");
        let out = colorized("user@host:~$ docker run -it nginx:latest");
        assert!(out.contains(&format!("{COMMAND}docker")), "{out:?}");
        assert!(out.contains(&format!("{SUBCOMMAND}run")), "{out:?}");
        assert!(out.contains(&format!("{FLAG}-it")), "{out:?}");
        let out = colorized("[root@host ~]# cat /etc/hosts");
        assert!(
            out.contains(&format!("{PROMPT_USER}root")),
            "bracket prompt: {out:?}"
        );
        assert!(out.contains(&format!("{PROMPT_HOST}host")), "{out:?}");
        assert!(out.contains(&format!("{PROMPT_ROOT}#")), "{out:?}");
        let out = colorized("PS C:\\Users\\me> echo $HOME");
        assert!(out.contains(PROMPT_PATH), "ps prompt: {out:?}");
        assert!(out.contains(&format!("{VARIABLE}$HOME")), "{out:?}");
        let out = colorized("  PS C:\\Users\\me> cmd");
        assert!(out.starts_with("  \x1b["), "leading spaces kept: {out:?}");
        let out = colorized("   C:\\Users\\me> dir");
        assert!(
            out.starts_with("   \x1b["),
            "cmd leading spaces kept: {out:?}"
        );
    }

    #[test]
    fn syslog_email_http_and_units() {
        let out = colorized("Dec 22 10:00:00 host sshd[1]: Accepted user@example.com");
        assert!(out.contains(&format!("{DIM}Dec 22 10:00:00")), "{out:?}");
        assert!(out.contains(&format!("{KEY}user@example.com")), "{out:?}");
        let out =
            colorized("HTTP/1.1 503 Service Unavailable status=404 latency=12ms token=0xdeadbeef");
        assert!(out.contains(&format!("{ERROR}503")), "{out:?}");
        assert!(out.contains(&format!("{WARN}404")), "{out:?}");
        assert!(out.contains(&format!("{NUMBER}12{DIM}ms")), "{out:?}");
        assert!(out.contains(&format!("{HASH}0xdeadbeef")), "{out:?}");
    }

    #[test]
    fn mac_denied_phrases_and_venv_prompt() {
        let out = colorized("peer 00:1a:2b:3c:4d:5e connected");
        assert!(out.contains(&format!("{HASH}00:1a:2b:3c:4d:5e")), "{out:?}");
        let out = colorized("bash: /root/x: Permission denied");
        assert!(out.contains(ERROR), "{out:?}");
        let out = colorized("ls: cannot access y: No such file or directory");
        assert!(out.contains(WARN), "{out:?}");
        let out = colorized("(venv) user@host:~$ python main.py");
        assert!(out.contains(&format!("{VARIABLE}(venv)")), "{out:?}");
        assert!(out.contains(PROMPT_USER), "{out:?}");
    }

    #[test]
    fn ls_symlink_target_is_path_colored() {
        let out = colorized("lrwxrwxrwx 1 root root 11 Dec 22 10:00 link -> /etc/hosts");
        assert!(out.contains(LS_PERM_LINK), "{out:?}");
        assert!(out.contains(&format!("{INFO}/etc/hosts")), "{out:?}");
    }

    #[test]
    fn bare_resets_and_leading_csi_are_handled() {
        let mut c = SmartColorizer::default();
        let out = String::from_utf8(c.feed(b"\x1b[2CER\x1b[0mROR happened\r\n")).unwrap();
        assert!(out.starts_with("\x1b[2C"), "leading CSI kept: {out:?}");
        assert!(
            out.contains(ERROR),
            "word across bare reset colored: {out:?}"
        );
        assert!(
            !out.contains("ER\x1b[0mROR"),
            "bare reset stripped: {out:?}"
        );
    }

    #[test]
    fn plain_shell_command_lines_are_colored() {
        let out = colorized("ls -la /tmp");
        assert!(out.contains(&format!("{COMMAND}ls")), "{out:?}");
        assert!(out.contains(&format!("{FLAG}-la")), "{out:?}");
        let out = colorized("git status");
        assert!(out.contains(&format!("{COMMAND}git")), "{out:?}");
        assert!(out.contains(&format!("{SUBCOMMAND}status")), "{out:?}");
        let out = colorized("value is 123");
        assert!(!out.contains(COMMAND), "not a command: {out:?}");
    }

    #[test]
    fn single_char_lines_stay_plain() {
        let mut c = SmartColorizer::default();
        assert_eq!(c.feed(b"1\r\n"), b"1\r\n".to_vec());
    }

    #[test]
    fn windows_dir_and_unix_ls_are_colored() {
        let out = colorized("2026/12/22  10:00    <DIR>          sub");
        assert!(out.contains(LS_PERM_DIR), "{out:?}");
        let out = colorized(" Directory of C:\\Windows");
        assert!(out.contains(PATH), "{out:?}");
        let out = colorized("drwxr-xr-x 2 root root 4096 Dec 22 10:00 bin");
        assert!(out.contains(LS_PERM_DIR), "{out:?}");
        assert!(
            out.contains(&format!("{LS_PERM_DIR}bin")),
            "dir name blue: {out:?}"
        );
        assert!(out.contains(&format!("{DIM}Dec 22")), "date dim: {out:?}");
        assert!(out.contains(&format!("{INFO}10:00")), "clock cyan: {out:?}");
        let out = colorized("-rwxr-xr-x 1 root root 4096 Dec 22 10:00 run.sh");
        assert!(
            out.contains(&format!("{LS_PERM_EXEC}run.sh")),
            "exec name: {out:?}"
        );
        let out = colorized("2026/12/22  10:00    <DIR>          sub");
        assert!(
            out.contains(&format!("{PATH}sub")),
            "win dir name blue: {out:?}"
        );
        let out = colorized("    12 个文件   34,567 字节");
        assert!(out.contains(&format!("{INFO}12")), "count info: {out:?}");
        assert!(out.contains(&format!("{KEY}34,567")), "bytes key: {out:?}");
    }
}
