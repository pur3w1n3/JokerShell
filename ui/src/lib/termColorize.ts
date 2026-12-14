// 无 ANSI 色彩的纯文本目录输出（Windows cmd `dir`、无 `--color` 的 `ls -l`）轻量智能着色器。
// 仅在输出块不含已有 ANSI SGR 色彩码（\x1b[...m）且行严格匹配目录列表格式时着色，
// 绝不干扰 vim / htop / PowerShell / `ls --color` 等自带色彩或全屏控制序列的程序。

const ANSI_SGR_RE = /\x1b\[[0-9;]*m/;

const WIN_DIR_RE =
  /^(\d{4}[/-]\d{2}[/-]\d{2}\s+\d{2}:\d{2}\s+)(<DIR>|<JUNCTION>|<SYMLINKD?>|[\d,]+)(\s+)(.+)$/;

const UNIX_LS_RE =
  /^([dlcbps-][rwxstST-]{9}\S*)(\s+\d+\s+\S+\s+\S+\s+[\d.,KMGT]+\s+\S+\s+\S+\s+\S+\s+)(.+)$/;

const EXT_EXEC = /\.(?:exe|msi|bat|cmd|ps1|sh|bash|zsh|com|appimage|bin)$/i;
const EXT_ARCHIVE = /\.(?:zip|tar|gz|tgz|bz2|xz|7z|rar|zst|iso|cab|deb|rpm)$/i;
const EXT_CONFIG = /\.(?:json|jsonc|yaml|yml|toml|ini|conf|cfg|env|xml|properties|lock|bak)$/i;
const EXT_CODE =
  /\.(?:rs|ts|tsx|js|jsx|mjs|cjs|py|go|java|c|cc|cpp|h|hpp|cs|rb|php|lua|sql|css|scss|html|vue|svelte)$/i;
const EXT_MEDIA = /\.(?:png|jpe?g|gif|webp|svg|ico|bmp|mp4|mkv|avi|mov|mp3|wav|flac|ogg)$/i;
const EXT_DOC = /\.(?:md|txt|log|pdf|csv|tsv|docx?|xlsx?|pptx?)$/i;

const RESET = "\x1b[0m";

function colorizeFileName(name: string): string {
  const trimmed = name.trimEnd();
  // 柔和低疲劳层级着色：避免大面积粗体亮色刺眼，只用标准 ANSI 调色板自然区分文件类型
  if (EXT_EXEC.test(trimmed)) return `\x1b[32m${name}${RESET}`;
  if (EXT_ARCHIVE.test(trimmed)) return `\x1b[31m${name}${RESET}`;
  if (EXT_CONFIG.test(trimmed)) return `\x1b[33m${name}${RESET}`;
  if (EXT_CODE.test(trimmed)) return `\x1b[36m${name}${RESET}`;
  if (EXT_MEDIA.test(trimmed)) return `\x1b[35m${name}${RESET}`;
  if (EXT_DOC.test(trimmed)) return name;
  if (trimmed.startsWith(".")) return `\x1b[90m${name}${RESET}`;
  return name;
}

const LEADING_CSI_RE = /^((?:\x1b\[[0-9;?]*[A-Za-z])+)(.*)$/;

function colorizeLine(rawLine: string): string {
  // Windows ConPTY 常在行首附带光标定位/清行 CSI（如 \x1b[12;1H）；剥离后保留前缀再匹配正文。
  let prefix = "";
  let line = rawLine;
  const lead = LEADING_CSI_RE.exec(rawLine);
  if (lead) {
    prefix = lead[1];
    line = lead[2];
  }
  // 正文里仍有 ESC 控制序列时跳过，避免破坏特殊控制行
  if (line.includes("\x1b")) return rawLine;

  const wm = WIN_DIR_RE.exec(line);
  if (wm) {
    const [, ts, kindOrSize, gap, name] = wm;
    const dimTs = `\x1b[90m${ts}${RESET}`;
    if (kindOrSize === "<DIR>") {
      const folderColor = name.trimStart().startsWith(".") ? "\x1b[34m" : "\x1b[34m";
      return `${prefix}${dimTs}\x1b[36m${kindOrSize}${RESET}${gap}${folderColor}${name}${RESET}`;
    }
    if (kindOrSize.startsWith("<")) {
      // <JUNCTION> / <SYMLINK>
      const linkParts = /^([^\[]+)(\[.+\])$/.exec(name);
      if (linkParts) {
        return `${prefix}${dimTs}\x1b[35m${kindOrSize}${RESET}${gap}\x1b[36m${linkParts[1]}${RESET}\x1b[90m${linkParts[2]}${RESET}`;
      }
      return `${prefix}${dimTs}\x1b[35m${kindOrSize}${RESET}${gap}\x1b[36m${name}${RESET}`;
    }
    // 普通文件：时间戳灰、字节数柔和、文件名按扩展名温和区分
    return `${prefix}${dimTs}\x1b[90m${kindOrSize}${RESET}${gap}${colorizeFileName(name)}`;
  }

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

  return rawLine;
}

/** 对不含 ANSI 色彩码的纯文本目录列表输出做行级着色。 */
export function colorizePlainTerminalChunk(chunk: string): string {
  if (!chunk || ANSI_SGR_RE.test(chunk)) return chunk;
  // 快速跳过不含任何日期或 Unix 权限前缀的普通输出，几乎零开销
  if (!/\d{4}[/-]\d{2}[/-]\d{2}|[dlcbps-][rwxstST-]{9}/.test(chunk)) {
    return chunk;
  }
  return chunk
    .split(/(\r\n|\n|\r)/)
    .map((part, idx) => (idx % 2 === 1 ? part : colorizeLine(part)))
    .join("");
}
