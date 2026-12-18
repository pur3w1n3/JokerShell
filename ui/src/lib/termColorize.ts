// 终端智能护眼着色器（仅对纯文本输出做轻量层级着色，不破坏已有 ANSI 配色与 TUI）：
// 覆盖场景：
//   1. Shell 提示符与命令行/历史命令、Windows `dir`、无 `--color` 的 Unix `ls -l` / `total`；
//   2. 运维日志级别、HTTP 方法/版本/状态码、时间戳、URL、邮箱、IPv4/端口/CIDR、UUID/MAC/哈希、
//      键值对（key=value）、路径、引号字符串、数字/单位、常见布尔状态；
//   3. 已有 ANSI 样式的行原样透传；同一块输出里未着色的普通行仍可补充着色。
// 安全原则：
//   - 备用缓冲（vim/htop/less 等 TUI）或含非裸复位 SGR 的行 100% 原样透传；
//   - 不修改光标定位、擦除、回车等控制序列，只给干净文本插入立即复位的 SGR 颜色；
//   - 短回显/交互打字行（无换行且不命中结构特征）原样透传，不干扰交互式键入光标。

const SGR_RE = /\x1b\[[0-9;]*m/;
const ALT_SCREEN_RE = /\x1b\[\?(?:1049|47|1047)[hl]/;
const BARE_RESET_RE = /\x1b\[0?m/g;

const WIN_DIR_RE =
  /^(\d{4}[/-]\d{2}[/-]\d{2}(?:\s|\x1b\[\d*C)+\d{2}:\d{2}(?:\s|\x1b\[\d*C)+)(<DIR>|<JUNCTION>|<SYMLINKD?>|[\d,]+)((?:\s|\x1b\[\d*C)+)(.+)$/;

const WIN_DIR_HEADER_RE = /^(\s*)(.+?)(\s+的目录|\s*Directory of\s+)(.*)$/;
const WIN_DIR_SUMMARY_RE = /^(\s*)([\d,]+)(\s+(?:个文件|个目录|File\(s\)|Dir\(s\))\s+)([\d,]+)(\s+.*)$/;

const LS_TOTAL_RE = /^(\s*)(total)(\s+)([\d,]+)(\s*)$/i;
const UNIX_LS_RE =
  /^([dlcbps-][rwxstST-]{9}\S*)(\s+)(\d+)(\s+)(\S+)(\s+)(\S+)(\s+)([\d.,]+[KMGTP]?)(\s+)(\S+)(\s+)(\S+)(\s+)(\S+)(\s+)(.+)$/;

const EXT_EXEC = /\.(?:exe|msi|bat|cmd|ps1|sh|bash|zsh|com|appimage|bin|dll|so|dylib|run|out)$/i;
const EXT_ARCHIVE =
  /\.(?:zip|tar|gz|tgz|bz2|xz|7z|rar|zst|iso|cab|deb|rpm|dmg|img|jar|war|ear|apk|ipa)$/i;
const EXT_CONFIG =
  /\.(?:json|jsonc|yaml|yml|toml|ini|conf|cfg|env|xml|properties|lock|bak|service|timer|socket|mount|desktop|plist)$/i;
const EXT_KEY = /\.(?:pem|key|ppk|pub|crt|cer|pfx|p12|gpg|asc|kdbx)$/i;
const EXT_CODE =
  /\.(?:rs|ts|tsx|js|jsx|mjs|cjs|py|go|java|class|c|cc|cpp|h|hpp|cs|rb|php|lua|sql|css|scss|html|vue|svelte|astro|wasm)$/i;
const EXT_MEDIA =
  /\.(?:png|jpe?g|gif|webp|svg|ico|bmp|mp4|mkv|avi|mov|webm|flv|m4v|mp3|wav|flac|ogg|aac|m4a|pdf|ttf|otf|woff2?)$/i;
const EXT_DB = /\.(?:db|sqlite|sqlite3|db3|parquet|duckdb)$/i;
const EXT_DOC = /\.(?:md|markdown|txt|log|csv|tsv|docx?|xlsx?|pptx?|rtf|tex)$/i;

const RESET = "\x1b[0m";
const LEADING_CSI_RE = /^((?:\x1b\[[0-9;?]*[A-Za-z])+)(.*)$/;
const TRAILING_CSI_RE = /^(.*?)((?:\x1b\[[0-9;?]*[A-Za-z])+)$/;
// 行内仅放行 ConPTY 常见的裸复位码（\x1b[0m / \x1b[m）和光标右移（\x1b[nC），其余控制序列一律原样跳过。
const DISALLOWED_ESC_RE = /\x1b(?!\[(?:\d*C|0?m))/;
// 拆分换行以及 ConPTY 滚动重绘常用的行首定位序列（\x1b[row;1H / \x1b[rowH / \x1b[H）。
const ROW_SPLIT_RE = /(\r\n|\n|\r|\x1b\[\d+;1[Hf]|\x1b\[\d*[Hf])/;

// 颜色表：兼容常见 16 色终端主题，使用亮色/粗体让纯文本输出更丰富易读。
const C = {
  promptUser: "\x1b[1;92m",
  promptHost: "\x1b[1;96m",
  promptPath: "\x1b[1;94m",
  promptRoot: "\x1b[1;91m",
  promptUserSym: "\x1b[1;92m",
  promptPct: "\x1b[1;95m",
  venv: "\x1b[95m",
  command: "\x1b[1;93m",
  subcommand: "\x1b[1;96m",
  flag: "\x1b[95m",
  op: "\x1b[1;91m",
  string: "\x1b[92m",
  variable: "\x1b[95m",
  number: "\x1b[93m",
  url: "\x1b[4;96m",
  path: "\x1b[94m",
  key: "\x1b[95m",
  hash: "\x1b[95m",
  dim: "\x1b[90m",
  info: "\x1b[36m",
  error: "\x1b[31m",
  warn: "\x1b[33m",
  ok: "\x1b[32m",
  httpMethod: "\x1b[1;95m",
  httpVersion: "\x1b[36m",
  lsPermDir: "\x1b[1;94m",
  lsPermLink: "\x1b[1;96m",
  lsPermExec: "\x1b[1;92m",
  lsPermSpecial: "\x1b[1;95m",
  lsCount: "\x1b[36m",
  lsOwner: "\x1b[93m",
  lsGroup: "\x1b[92m",
  lsSize: "\x1b[95m",
  lsDate: "\x1b[90m",
  lsClock: "\x1b[96m",
} as const;

function paint(code: string, text: string): string {
  return text ? `${code}${text}${RESET}` : "";
}

function colorizeFileName(name: string): string {
  const trimmed = name.trimEnd();
  if (EXT_KEY.test(trimmed)) return paint("\x1b[33m", name);
  if (EXT_EXEC.test(trimmed)) return paint("\x1b[32m", name);
  if (EXT_ARCHIVE.test(trimmed)) return paint("\x1b[31m", name);
  if (EXT_CONFIG.test(trimmed)) return paint("\x1b[33m", name);
  if (EXT_CODE.test(trimmed)) return paint("\x1b[36m", name);
  if (EXT_DB.test(trimmed)) return paint("\x1b[35m", name);
  if (EXT_MEDIA.test(trimmed)) return paint("\x1b[35m", name);
  if (EXT_DOC.test(trimmed)) return paint("\x1b[92m", name);
  if (trimmed.startsWith(".")) return paint("\x1b[90m", name);
  return name;
}

/** 通用运维文本/日志/命令输出行内高亮（全部走一次正则匹配，避免互相嵌套着色）。 */
const INLINE_TOKEN_RE = new RegExp(
  [
    // URL / 邮箱
    String.raw`(?<url>(?:https?|wss?|ssh|sftp|ftp):\/\/[^\s"'<>)\]]+)`,
    String.raw`(?<email>\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b)`,
    // ISO8601 / 常规日期时间、syslog 时间
    String.raw`(?<ts>\b\d{4}[/-]\d{2}[/-]\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b)`,
    String.raw`(?<syslogTs>\b(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\b)`,
    // UUID / MAC / IPv4（含可选端口或 CIDR）
    String.raw`(?<uuid>\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b)`,
    String.raw`(?<mac>\b(?:[0-9a-fA-F]{2}[:-]){5}[0-9a-fA-F]{2}\b)`,
    String.raw`(?<ip>\b(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)(?::\d{1,5}|\/\d{1,2})?\b)`,
    // 日志级别/状态词
    String.raw`(?<err>\b(?:ERROR|FATAL|CRITICAL|CRIT|PANIC|FAILED|FAILURE|DENIED|REFUSED|UNAUTHORIZED|FORBIDDEN|EXCEPTION|ERR|SEVERE|EMERG|ALERT)\b)`,
    String.raw`(?<warn>\b(?:WARNING|WARN|DEPRECATED|TIMEOUT|TIMED OUT|RETRY|RETRYING|SKIPPED|CONFLICT|DEGRADED)\b)`,
    String.raw`(?<ok>\b(?:SUCCESS|SUCCEEDED|PASSED|PASS|ACTIVE|RUNNING|CONNECTED|ESTABLISHED|LISTENING|LISTEN|READY|HEALTHY|ONLINE|OK|STARTED|ENABLED)\b)`,
    String.raw`(?<info>\b(?:INFO|NOTICE|NOTIFICATION)\b)`,
    String.raw`(?<debug>\b(?:DEBUG|TRACE|VERBOSE)\b)`,
    // HTTP 状态码优先于 key=value，避免 status=200 被拆开
    String.raw`(?<http2>(?:HTTP\/\d(?:\.\d)?\s+|status[=:]\s*)2\d{2}\b)`,
    String.raw`(?<http4>(?:HTTP\/\d(?:\.\d)?\s+|status[=:]\s*)4\d{2}\b)`,
    String.raw`(?<http5>(?:HTTP\/\d(?:\.\d)?\s+|status[=:]\s*)5\d{2}\b)`,
    String.raw`(?<method>\b(?:GET|POST|PUT|DELETE|PATCH|HEAD|OPTIONS|CONNECT)\b)`,
    String.raw`(?<httpver>\bHTTP\/\d(?:\.\d)?\b)`,
    // key=value 的键与等号（值留给后面的数字/IP/路径等规则继续着色）
    String.raw`(?<kvkey>\b[A-Za-z_][\w.-]*)(?<kveq>=)`,
    // Unix / Windows 路径
    String.raw`(?<path>(?<![\w/:])(?:~|\.{1,2})?\/[A-Za-z0-9._@%+~-]+(?:\/[A-Za-z0-9._@%+~-]+)*\/?)`,
    String.raw`(?<winpath>\b[A-Za-z]:\\(?:[^\\\s"']+\\)*[^\\\s"']*)`,
    // 引号字符串
    String.raw`(?<dq>"(?:\\.|[^"\\])*")`,
    String.raw`(?<sq>(?<![\w])'(?:\\.|[^'\\])*')`,
    // 数字及常见单位/百分比
    String.raw`(?<num>\b\d+(?:[.,]\d+)?(?:%|(?:[KMGTPE]i?B|[kKmMgGtTpPeE]?[bB]|ms|us|µs|ns|fps|rps|[smhd])(?![A-Za-z])|(?![A-Za-z0-9_])))`,
    // 0x 十六进制 / 含数字的长哈希（如 git commit）
    String.raw`(?<hex>\b(?:0x[0-9a-fA-F]+|(?=[0-9a-fA-F]*\d)[0-9a-fA-F]{7,40})\b)`,
    // 常见布尔/开关值
    String.raw`(?<kw>\b(?:true|false|null|undefined|enabled|disabled)\b)`,
  ].join("|"),
  "g",
);

function colorizeInlineTokens(line: string): string {
  if (!line) return line;
  INLINE_TOKEN_RE.lastIndex = 0;
  return line.replace(INLINE_TOKEN_RE, (...args) => {
    const match = args[0] as string;
    const groups = args[args.length - 1] as Record<string, string | undefined>;
    if (groups.url) return paint(C.url, match);
    if (groups.email) return paint(C.key, match);
    if (groups.ts || groups.syslogTs) return paint(C.dim, match);
    if (groups.uuid || groups.mac || groups.hex) return paint(C.hash, match);
    if (groups.ip) return paint(C.info, match);
    if (groups.err || groups.http5) return paint(C.error, match);
    if (groups.warn || groups.http4) return paint(C.warn, match);
    if (groups.ok || groups.http2) return paint(C.ok, match);
    if (groups.info) return paint(C.info, match);
    if (groups.debug) return paint(C.dim, match);
    if (groups.method) return paint(C.httpMethod, match);
    if (groups.httpver) return paint(C.httpVersion, match);
    if (groups.kvkey) {
      return `${paint(C.key, groups.kvkey)}${paint(C.dim, groups.kveq ?? "=")}`;
    }
    if (groups.path || groups.winpath) return paint(C.path, match);
    if (groups.dq || groups.sq) return paint(C.string, match);
    if (groups.num) return paint(C.number, match);
    if (groups.kw) return paint(C.key, match);
    return match;
  });
}

// ─────────────────────────── Shell 提示符 / 命令行着色 ───────────────────────────

const SHELL_COMMANDS = new Set(
  (
    "ls ll la dir cd pwd pushd popd cat less more head tail grep egrep fgrep rg sed awk find locate which whereis file stat " +
    "lsblk df du free top htop ps pgrep pkill kill killall mount umount fdisk mkfs chmod chown chgrp ln cp mv rm mkdir rmdir touch " +
    "tar gzip gunzip bzip2 xz zip unzip curl wget ssh scp rsync sftp ftp ping traceroute tracepath ip ifconfig route netstat ss " +
    "iptables firewall-cmd ufw nmap nc telnet dig nslookup host wall whoami uptime uname hostname hostnamectl timedatectl locale " +
    "env export unset alias source echo printf sleep date history clear man vim vi nano emacs code make cmake gcc g++ clang clang++ " +
    "ld strip objdump strings openssl ssh-keygen useradd usermod userdel passwd groupadd su sudo do-release-upgrade lsb_release " +
    "update-grub update-initramfs tmux screen nohup supervisorctl pm2 nginx mysql psql redis-cli mongo sqlite3 java javac mvn gradle " +
    "apt apt-get apt-cache dpkg yum dnf apk pacman brew pip pip3 npm yarn pnpm node python python3 pipenv poetry cargo rustc rustup " +
    "git docker docker-compose kubectl helm systemctl service journalctl chkconfig crontab reboot shutdown poweroff halt init " +
    "strace ltrace lsof watch time nice ionice envsubst tee xargs"
  ).split(/\s+/),
);

const SHELL_WRAPPERS = new Set([
  "sudo",
  "env",
  "time",
  "nohup",
  "nice",
  "command",
  "exec",
  "stdbuf",
  "watch",
  "strace",
  "ionice",
]);

// 单条命令词法切分：保留所有空白/引号/重定向/操作符，后续逐 token 着色。
const SHELL_LEX_RE =
  /("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|&&|\|\||[|;&]|\d*(?:>>|<<|<>|[><])(?:&\d+)?|\s+|[^\s|;&<>]+)/g;

function isPathToken(tok: string): boolean {
  if (tok === "." || tok === ".." || tok === "~" || tok === "/") return true;
  if (/^[A-Za-z]:\\/.test(tok)) return true;
  if (/^(?:~|\.{1,2})?\//.test(tok)) return true;
  // 相对路径（含目录结尾斜杠），排除带 scheme 的 URL/选项
  return (
    /^[A-Za-z0-9._@%+~-]+(?:\/[A-Za-z0-9._@%+~-]+)+\/?$/.test(tok) ||
    /^[A-Za-z0-9._@%+~-]+\/$/.test(tok)
  );
}

function colorizeShellCommand(command: string): string {
  if (!command) return command;
  const state = { expectCommand: true, subcommandPending: false };
  SHELL_LEX_RE.lastIndex = 0;
  return command.replace(SHELL_LEX_RE, (tok) => {
    if (/^\s+$/.test(tok)) return tok;

    const chainOp = /^(?:&&|\|\||[|;&])$/.test(tok);
    const redirectOp = /^\d*(?:>>|<<|<>|[><])(?:&\d+)?$/.test(tok);
    if (chainOp || redirectOp) {
      state.expectCommand = chainOp;
      state.subcommandPending = false;
      return paint(C.op, tok);
    }

    if (/^"(?:\\.|[^"\\])*"$|^'(?:\\.|[^'\\])*'$/.test(tok)) {
      state.expectCommand = false;
      state.subcommandPending = false;
      return paint(C.string, tok);
    }

    const assign = /^([A-Za-z_][A-Za-z0-9_]*)=(.*)$/.exec(tok);
    if (assign) {
      // 保留 expectCommand 状态：FOO=bar cmd 中的 cmd 仍会被识别为命令。
      return `${paint(C.variable, assign[1])}${paint(C.dim, "=")}${colorizeInlineTokens(assign[2])}`;
    }

    if (/^--?[A-Za-z0-9]/.test(tok)) {
      const eq = tok.indexOf("=");
      if (eq > 0) {
        return `${paint(C.flag, tok.slice(0, eq))}${paint(C.dim, "=")}${colorizeInlineTokens(tok.slice(eq + 1))}`;
      }
      return paint(C.flag, tok);
    }

    if (state.expectCommand) {
      const base = tok.split(/[\\/]/).pop() ?? tok;
      if (SHELL_WRAPPERS.has(base)) {
        // sudo/env/nohup 等包装命令后面紧跟真正命令
        return paint(C.command, tok);
      }
      state.expectCommand = false;
      state.subcommandPending = true;
      return paint(C.command, tok);
    }

    if (state.subcommandPending) {
      state.subcommandPending = false;
      const special =
        /^[-+.\/~$]/.test(tok) ||
        /^\d/.test(tok) ||
        isPathToken(tok) ||
        /^[A-Za-z]:\\/.test(tok) ||
        /^(?:https?|wss?|ssh|sftp|ftp):\/\//i.test(tok);
      if (!special) return paint(C.subcommand, tok);
    }

    if (/^(?:https?|wss?|ssh|sftp|ftp):\/\//i.test(tok)) return paint(C.url, tok);
    if (isPathToken(tok)) return paint(C.path, tok);
    if (/^\$(?:\{[^}]+\}|\([^)]*\)|[A-Za-z_][A-Za-z0-9_]*|[?!#@$0-9])$/.test(tok)) {
      return paint(C.variable, tok);
    }
    if (/^\d+(?:\.\d+)?(?:[KMGTP]i?B|%|ms|s|m|h|d)?$/i.test(tok)) {
      return paint(C.number, tok);
    }
    const fileColored = colorizeFileName(tok);
    if (fileColored !== tok) return fileColored;
    return colorizeInlineTokens(tok);
  });
}

function promptSymbol(sym: string): string {
  const code =
    sym === "#" ? C.promptRoot : sym === "%" ? C.promptPct : C.promptUserSym;
  return paint(code, sym);
}

function colorizePromptLine(line: string): string | null {
  // PowerShell: PS C:\Users\user> Get-ChildItem
  let m = /^(\s*)(PS)(\s+)([A-Za-z]:\\[^>]*)(>)(\s*)(.*)$/.exec(line);
  if (m) {
    return `${m[1]}${paint(C.promptUser, m[2])}${m[3]}${paint(C.path, m[4])}${paint(C.op, m[5])}${m[6]}${colorizeShellCommand(m[7])}`;
  }

  // 方括号提示符: [root@host ~]# command
  m = /^(\s*)(\[)([A-Za-z0-9._-]+)(@)([A-Za-z0-9._-]+)(\s+)([^\]]*)(\])(\s*)([#$%])(\s*)(.*)$/.exec(
    line,
  );
  if (m) {
    return `${m[1]}${paint(C.dim, m[2])}${paint(C.promptUser, m[3])}${paint(C.dim, m[4])}${paint(C.promptHost, m[5])}${m[6]}${paint(C.promptPath, m[7])}${paint(C.dim, m[8])}${m[9]}${promptSymbol(m[10])}${m[11]}${colorizeShellCommand(m[12])}`;
  }

  // 常见 Bash/Zsh 提示符: user@host:path# command（支持 (venv) 前缀）
  m = /^(\s*)((?:\([^)]+\)\s*)?)([A-Za-z0-9._-]+)(@)([A-Za-z0-9._-]+)(:)([^\s#$%]*)([#$%])(\s*)(.*)$/.exec(
    line,
  );
  if (m) {
    return `${m[1]}${m[2] ? paint(C.venv, m[2]) : ""}${paint(C.promptUser, m[3])}${paint(C.dim, m[4])}${paint(C.promptHost, m[5])}${paint(C.dim, m[6])}${paint(C.promptPath, m[7])}${promptSymbol(m[8])}${m[9]}${colorizeShellCommand(m[10])}`;
  }

  // Windows cmd: C:\Users\user> command
  m = /^(\s*)([A-Za-z]:\\[^>]*)(>)(\s*)(.*)$/.exec(line);
  if (m) {
    return `${m[1]}${paint(C.path, m[2])}${paint(C.op, m[3])}${m[4]}${colorizeShellCommand(m[5])}`;
  }
  return null;
}

/** 判断历史/普通输出行是否像一条 shell 命令（用于给 bash_history 等无色命令加语法色）。 */
function looksLikeShellCommand(line: string): boolean {
  const trimmed = line.trimStart();
  if (!trimmed) return false;
  const first = trimmed.match(/^(\S+)/)?.[1] ?? "";
  if (/^(?:\.{1,2}\/|\/|~\/|[A-Za-z]:\\)/.test(first)) return true;
  if (SHELL_COMMANDS.has(first)) return true;
  const afterAssign = /^(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)+(\S+)/.exec(trimmed);
  if (afterAssign) {
    const cmd = afterAssign[1];
    if (/^(?:\.{1,2}\/|\/|~\/|[A-Za-z]:\\)/.test(cmd)) return true;
    if (SHELL_COMMANDS.has(cmd)) return true;
  }
  return false;
}

function colorizeGeneralLine(line: string): string {
  if (line.length < 2 || !line.trim()) return line;
  return colorizeInlineTokens(line);
}

function colorizeLine(rawLine: string, allowGeneral: boolean): string {
  if (!rawLine) return rawLine;
  // 已含真实 SGR 样式的行原样保留（仅放行 ConPTY 裸复位码），避免嵌套/覆盖已有配色。
  if (SGR_RE.test(rawLine.replace(BARE_RESET_RE, ""))) return rawLine;

  let prefix = "";
  let suffix = "";
  let line = rawLine;
  const lead = LEADING_CSI_RE.exec(line);
  if (lead) {
    prefix = lead[1];
    line = lead[2];
  }
  const trail = TRAILING_CSI_RE.exec(line);
  if (trail) {
    line = trail[1];
    suffix = trail[2];
  }
  // 正文里仍有非裸复位/非光标右移的 ESC 控制序列时跳过，避免破坏特殊控制行
  if (!line || DISALLOWED_ESC_RE.test(line)) return rawLine;
  const cleanLine = line.includes("\x1b") ? line.replace(BARE_RESET_RE, "") : line;

  // 1) Windows `dir` 目录项
  const wm = WIN_DIR_RE.exec(cleanLine);
  if (wm) {
    const [, ts, kindOrSize, gap, name] = wm;
    const dimTs = paint(C.dim, ts);
    if (kindOrSize === "<DIR>") {
      return `${prefix}${dimTs}${paint(C.info, kindOrSize)}${gap}${paint("\x1b[34m", name)}${suffix}`;
    }
    if (kindOrSize.startsWith("<")) {
      const linkParts = /^([^\[]+)(\[.+\])$/.exec(name);
      if (linkParts) {
        return `${prefix}${dimTs}${paint(C.hash, kindOrSize)}${gap}${paint(C.info, linkParts[1])}${paint(C.dim, linkParts[2])}${suffix}`;
      }
      return `${prefix}${dimTs}${paint(C.hash, kindOrSize)}${gap}${paint(C.info, name)}${suffix}`;
    }
    return `${prefix}${dimTs}${paint(C.dim, kindOrSize)}${gap}${colorizeFileName(name)}${suffix}`;
  }

  // 2) Windows `dir` 目录标题行与汇总行
  if (cleanLine.includes(" 的目录") || cleanLine.includes("Directory of ")) {
    const hm = WIN_DIR_HEADER_RE.exec(cleanLine);
    if (hm) {
      const [, sp, a, mid, b] = hm;
      if (mid.includes("Directory of")) {
        return `${prefix}${sp}${paint(C.dim, `${a}${mid}`)}${paint(C.info, b)}${suffix}`;
      }
      return `${prefix}${sp}${paint(C.info, a)}${paint(C.dim, `${mid}${b}`)}${suffix}`;
    }
  }
  const sm = WIN_DIR_SUMMARY_RE.exec(cleanLine);
  if (sm) {
    const [, sp, count, mid, bytes, tail] = sm;
    return `${prefix}${sp}${paint(C.info, count)}${paint(C.dim, mid)}${paint(C.lsSize, bytes)}${paint(C.dim, tail)}${suffix}`;
  }

  // 3) Unix ls -l：total 汇总与逐列彩色目录项
  const tm = LS_TOTAL_RE.exec(cleanLine);
  if (tm) {
    const [, sp, word, gap, count, tail] = tm;
    return `${prefix}${sp}${paint(C.dim, word)}${gap}${paint(C.number, count)}${tail}${suffix}`;
  }
  const um = UNIX_LS_RE.exec(cleanLine);
  if (um) {
    const [
      ,
      perms,
      s1,
      link,
      s2,
      owner,
      s3,
      group,
      s4,
      size,
      s5,
      month,
      s6,
      day,
      s7,
      timeOrYear,
      s8,
      name,
    ] = um;
    const kind = perms[0];
    const permColor =
      kind === "d"
        ? C.lsPermDir
        : kind === "l"
          ? C.lsPermLink
          : kind === "b" || kind === "c" || kind === "p" || kind === "s"
            ? C.lsPermSpecial
            : perms.includes("x")
              ? C.lsPermExec
              : C.dim;
    let coloredName: string;
    if (kind === "d") {
      coloredName = paint(C.lsPermDir, name);
    } else if (kind === "l") {
      const arrow = name.indexOf(" -> ");
      coloredName =
        arrow >= 0
          ? `${paint(C.lsPermLink, name.slice(0, arrow))}${paint(C.hash, " -> ")}${paint(C.info, name.slice(arrow + 4))}`
          : paint(C.lsPermLink, name);
    } else if (kind === "b" || kind === "c" || kind === "p" || kind === "s") {
      coloredName = paint(C.lsPermSpecial, name);
    } else if (perms.includes("x")) {
      coloredName = paint(C.lsPermExec, name);
    } else {
      coloredName = colorizeFileName(name);
    }
    return (
      `${prefix}${paint(permColor, perms)}${s1}${paint(C.lsCount, link)}${s2}` +
      `${paint(C.lsOwner, owner)}${s3}${paint(C.lsGroup, group)}${s4}${paint(C.lsSize, size)}${s5}` +
      `${paint(C.lsDate, month)}${s6}${paint(C.lsDate, day)}${s7}${paint(C.lsClock, timeOrYear)}${s8}` +
      `${coloredName}${suffix}`
    );
  }

  // 4) 提示符 / Shell 命令行 / 运维日志与普通输出
  if (allowGeneral && !cleanLine.includes("\x1b")) {
    const prompted = colorizePromptLine(cleanLine);
    if (prompted !== null) return `${prefix}${prompted}${suffix}`;
    if (looksLikeShellCommand(cleanLine)) {
      const shellColored = colorizeShellCommand(cleanLine);
      return `${prefix}${shellColored}${suffix}`;
    }
    const colored = colorizeGeneralLine(cleanLine);
    if (colored !== cleanLine) return `${prefix}${colored}${suffix}`;
  }

  return rawLine;
}

/** 对纯文本终端输出做智能着色；已有 ANSI 色彩的行与 TUI 输出保持原样。 */
export function colorizePlainTerminalChunk(chunk: string): string {
  if (!chunk || chunk.length < 4 || ALT_SCREEN_RE.test(chunk)) {
    return chunk;
  }
  const hasRowBreak =
    chunk.includes("\n") ||
    chunk.includes("\r") ||
    /\x1b\[\d+;1[Hf]|\x1b\[\d*[Hf]/.test(chunk);
  const hasDirLike =
    /\d{4}[/-]\d{2}[/-]\d{2}|[dlcbps-][rwxstST-]{9}| 的目录|Directory of /.test(chunk);
  if (!hasRowBreak && !hasDirLike) {
    return chunk;
  }
  return chunk
    .split(ROW_SPLIT_RE)
    .map((part, idx) => (idx % 2 === 1 ? part : colorizeLine(part, hasRowBreak)))
    .join("");
}
