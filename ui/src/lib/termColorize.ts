// 终端智能护眼着色器（仅对不含已有 ANSI SGR 色彩码的纯文本输出做轻量层级着色）：
// 覆盖场景：
//   1. Windows `dir`（目录标题行、目录/链接/文件行、汇总行）与无 `--color` 的 Unix `ls -l`；
//   2. 运维日志级别（ERROR/FATAL/FAIL/DENIED 红、WARN/TIMEOUT 黄、OK/ACTIVE/RUNNING/LISTEN 绿、INFO 青、DEBUG/TRACE 灰）；
//   3. 关键实体（ISO/syslog 时间戳灰、IPv4/端口/CIDR 青、HTTP(S)/SSH/WS URL 蓝下划线、HTTP 状态码 2xx/4xx/5xx）。
// 安全原则：
//   - 任何已含 ANSI SGR 色彩码（\x1b[...m）或备用缓冲（\x1b[?1049h）的输出 100% 原样透传；
//   - 短回显/交互打字行（无换行且不命中结构特征）原样透传，绝不干扰 vim / htop / PowerShell / 键入光标；
//   - 全程使用标准柔和 ANSI 色（不滥用粗体亮色），配合护眼主题长时间阅读不疲劳。

const ANSI_SGR_RE = /\x1b\[[0-9;]*m/;
const ALT_SCREEN_RE = /\x1b\[\?(?:1049|47|1047)[hl]/;

const WIN_DIR_RE =
  /^(\d{4}[/-]\d{2}[/-]\d{2}\s+\d{2}:\d{2}\s+)(<DIR>|<JUNCTION>|<SYMLINKD?>|[\d,]+)(\s+)(.+)$/;

const WIN_DIR_HEADER_RE = /^(\s*)(.+?)(\s+的目录|\s*Directory of\s+)(.*)$/;
const WIN_DIR_SUMMARY_RE = /^(\s*)([\d,]+)(\s+(?:个文件|个目录|File\(s\)|Dir\(s\))\s+)([\d,]+)(\s+.*)$/;

const UNIX_LS_RE =
  /^([dlcbps-][rwxstST-]{9}\S*)(\s+\d+\s+\S+\s+\S+\s+[\d.,KMGT]+\s+\S+\s+\S+\s+\S+\s+)(.+)$/;

const EXT_EXEC = /\.(?:exe|msi|bat|cmd|ps1|sh|bash|zsh|com|appimage|bin|dll|so|dylib)$/i;
const EXT_ARCHIVE = /\.(?:zip|tar|gz|tgz|bz2|xz|7z|rar|zst|iso|cab|deb|rpm|dmg|img)$/i;
const EXT_CONFIG = /\.(?:json|jsonc|yaml|yml|toml|ini|conf|cfg|env|xml|properties|lock|bak|service|timer)$/i;
const EXT_KEY = /\.(?:pem|key|ppk|pub|crt|cer|pfx|p12|gpg|asc|kdbx)$/i;
const EXT_CODE =
  /\.(?:rs|ts|tsx|js|jsx|mjs|cjs|py|go|java|c|cc|cpp|h|hpp|cs|rb|php|lua|sql|css|scss|html|vue|svelte|astro|wasm)$/i;
const EXT_MEDIA = /\.(?:png|jpe?g|gif|webp|svg|ico|bmp|mp4|mkv|avi|mov|mp3|wav|flac|ogg|pdf)$/i;
const EXT_DB = /\.(?:db|sqlite|sqlite3|db3|sql|parquet|duckdb)$/i;
const EXT_DOC = /\.(?:md|txt|log|csv|tsv|docx?|xlsx?|pptx?)$/i;

const RESET = "\x1b[0m";
const LEADING_CSI_RE = /^((?:\x1b\[[0-9;?]*[A-Za-z])+)(.*)$/;

function colorizeFileName(name: string): string {
  const trimmed = name.trimEnd();
  if (EXT_KEY.test(trimmed)) return `\x1b[33m${name}${RESET}`;
  if (EXT_EXEC.test(trimmed)) return `\x1b[32m${name}${RESET}`;
  if (EXT_ARCHIVE.test(trimmed)) return `\x1b[31m${name}${RESET}`;
  if (EXT_CONFIG.test(trimmed)) return `\x1b[33m${name}${RESET}`;
  if (EXT_CODE.test(trimmed)) return `\x1b[36m${name}${RESET}`;
  if (EXT_DB.test(trimmed)) return `\x1b[35m${name}${RESET}`;
  if (EXT_MEDIA.test(trimmed)) return `\x1b[35m${name}${RESET}`;
  if (EXT_DOC.test(trimmed)) return name;
  if (trimmed.startsWith(".")) return `\x1b[90m${name}${RESET}`;
  return name;
}

/** 通用运维文本/日志/命令输出行内高亮（时间戳、URL、IPv4/端口、日志级别、状态词、HTTP 状态码）。 */
const INLINE_TOKEN_RE = new RegExp(
  [
    // 1) URL
    String.raw`(?<url>(?:https?|wss?|ssh|sftp|ftp):\/\/[^\s"'<>)\]]+)`,
    // 2) ISO8601 / 常规日期时间
    String.raw`(?<ts>\b\d{4}[/-]\d{2}[/-]\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b)`,
    // 3) IPv4（含可选端口或 CIDR）
    String.raw`(?<ip>\b(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)(?::\d{1,5}|\/\d{1,2})?\b)`,
    // 4) 严重错误关键词
    String.raw`(?<err>\b(?:ERROR|FATAL|CRITICAL|CRIT|PANIC|FAILED|FAILURE|DENIED|REFUSED|UNAUTHORIZED|FORBIDDEN|EXCEPTION|ERR)\b)`,
    // 5) 警告关键词
    String.raw`(?<warn>\b(?:WARNING|WARN|DEPRECATED|TIMEOUT|TIMED OUT|RETRY|RETRYING|SKIPPED|CONFLICT)\b)`,
    // 6) 成功/活跃状态关键词
    String.raw`(?<ok>\b(?:SUCCESS|SUCCEEDED|PASSED|PASS|ACTIVE|RUNNING|CONNECTED|ESTABLISHED|LISTENING|LISTEN|READY|HEALTHY|ONLINE|OK)\b)`,
    // 7) 信息/调试级别
    String.raw`(?<info>\b(?:INFO|NOTICE)\b)`,
    String.raw`(?<debug>\b(?:DEBUG|TRACE|VERBOSE)\b)`,
    // 8) HTTP 状态码上下文（如 HTTP/1.1 200 / status=404）
    String.raw`(?<http2>(?:HTTP\/\d(?:\.\d)?\s+|status[=:]\s*)2\d{2}\b)`,
    String.raw`(?<http4>(?:HTTP\/\d(?:\.\d)?\s+|status[=:]\s*)4\d{2}\b)`,
    String.raw`(?<http5>(?:HTTP\/\d(?:\.\d)?\s+|status[=:]\s*)5\d{2}\b)`,
  ].join("|"),
  "g",
);

function colorizeGeneralLine(line: string): string {
  // 跳过过短行或交互提示符输入行（如 C:\Users\user> 或 user@host:~$ ）
  if (line.length < 6) return line;
  if (/^[A-Za-z]:\\[^>]*>\s*$/.test(line) || /^[\w.-]+@[\w.-]+:[^\s]*[$#]\s*$/.test(line)) {
    return line;
  }
  INLINE_TOKEN_RE.lastIndex = 0;
  let changed = false;
  const out = line.replace(INLINE_TOKEN_RE, (...args) => {
    const match = args[0] as string;
    const groups = args[args.length - 1] as Record<string, string | undefined>;
    changed = true;
    if (groups.url) return `\x1b[4;34m${match}${RESET}`;
    if (groups.ts) return `\x1b[90m${match}${RESET}`;
    if (groups.ip) return `\x1b[36m${match}${RESET}`;
    if (groups.err || groups.http5) return `\x1b[31m${match}${RESET}`;
    if (groups.warn || groups.http4) return `\x1b[33m${match}${RESET}`;
    if (groups.ok || groups.http2) return `\x1b[32m${match}${RESET}`;
    if (groups.info) return `\x1b[36m${match}${RESET}`;
    if (groups.debug) return `\x1b[90m${match}${RESET}`;
    return match;
  });
  return changed ? out : line;
}

function colorizeLine(rawLine: string, allowGeneral: boolean): string {
  let prefix = "";
  let line = rawLine;
  const lead = LEADING_CSI_RE.exec(rawLine);
  if (lead) {
    prefix = lead[1];
    line = lead[2];
  }
  // 正文里仍有 ESC 控制序列时跳过，避免破坏特殊控制行
  if (line.includes("\x1b")) return rawLine;

  // 1) Windows `dir` 目录项
  const wm = WIN_DIR_RE.exec(line);
  if (wm) {
    const [, ts, kindOrSize, gap, name] = wm;
    const dimTs = `\x1b[90m${ts}${RESET}`;
    if (kindOrSize === "<DIR>") {
      return `${prefix}${dimTs}\x1b[36m${kindOrSize}${RESET}${gap}\x1b[34m${name}${RESET}`;
    }
    if (kindOrSize.startsWith("<")) {
      const linkParts = /^([^\[]+)(\[.+\])$/.exec(name);
      if (linkParts) {
        return `${prefix}${dimTs}\x1b[35m${kindOrSize}${RESET}${gap}\x1b[36m${linkParts[1]}${RESET}\x1b[90m${linkParts[2]}${RESET}`;
      }
      return `${prefix}${dimTs}\x1b[35m${kindOrSize}${RESET}${gap}\x1b[36m${name}${RESET}`;
    }
    return `${prefix}${dimTs}\x1b[90m${kindOrSize}${RESET}${gap}${colorizeFileName(name)}`;
  }

  // 2) Windows `dir` 目录标题行与汇总行
  if (line.includes(" 的目录") || line.includes("Directory of ")) {
    const hm = WIN_DIR_HEADER_RE.exec(line);
    if (hm) {
      const [, sp, a, mid, b] = hm;
      if (mid.includes("Directory of")) {
        return `${prefix}${sp}\x1b[90m${a}${mid}${RESET}\x1b[36m${b}${RESET}`;
      }
      return `${prefix}${sp}\x1b[36m${a}${RESET}\x1b[90m${mid}${b}${RESET}`;
    }
  }
  const sm = WIN_DIR_SUMMARY_RE.exec(line);
  if (sm) {
    const [, sp, count, mid, bytes, tail] = sm;
    return `${prefix}${sp}\x1b[36m${count}${RESET}\x1b[90m${mid}${RESET}\x1b[36m${bytes}${RESET}\x1b[90m${tail}${RESET}`;
  }

  // 3) Unix 无色 `ls -l` 目录项
  const um = UNIX_LS_RE.exec(line);
  if (um) {
    const [, perms, meta, name] = um;
    const kind = perms[0];
    const permColor =
      kind === "d"
        ? "\x1b[34m"
        : kind === "l"
          ? "\x1b[36m"
          : perms.includes("x")
            ? "\x1b[32m"
            : "\x1b[90m";
    let coloredName = name;
    if (kind === "d") {
      coloredName = `\x1b[34m${name}${RESET}`;
    } else if (kind === "l") {
      const arrow = name.indexOf(" -> ");
      coloredName =
        arrow >= 0
          ? `\x1b[36m${name.slice(0, arrow)}${RESET}\x1b[90m -> ${name.slice(arrow + 4)}${RESET}`
          : `\x1b[36m${name}${RESET}`;
    } else if (perms.includes("x")) {
      coloredName = `\x1b[32m${name}${RESET}`;
    } else {
      coloredName = colorizeFileName(name);
    }
    return `${prefix}${permColor}${perms}${RESET}\x1b[90m${meta}${RESET}${coloredName}`;
  }

  // 4) 通用运维日志 / 网络 / 状态高亮（仅在含换行的输出块中启用，避免干扰交互式键入回显）
  if (allowGeneral) {
    const colored = colorizeGeneralLine(line);
    if (colored !== line) return `${prefix}${colored}`;
  }

  return rawLine;
}

/** 对不含 ANSI 色彩码的纯文本输出做轻量护眼着色。 */
export function colorizePlainTerminalChunk(chunk: string): string {
  if (!chunk || chunk.length < 4 || ANSI_SGR_RE.test(chunk) || ALT_SCREEN_RE.test(chunk)) {
    return chunk;
  }
  const hasNewline = chunk.includes("\n") || chunk.includes("\r");
  const hasDirLike =
    /\d{4}[/-]\d{2}[/-]\d{2}|[dlcbps-][rwxstST-]{9}| 的目录|Directory of /.test(chunk);
  if (!hasNewline && !hasDirLike) {
    return chunk;
  }
  return chunk
    .split(/(\r\n|\n|\r)/)
    .map((part, idx) => (idx % 2 === 1 ? part : colorizeLine(part, hasNewline)))
    .join("");
}
