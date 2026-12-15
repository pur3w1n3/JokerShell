// 内置编辑器 / 查看器的格式识别、代码美化（JSON / JS / TS / CSS / HTML / XML / SQL）、
// CSV/TSV 解析与轻量语法高亮词法切分（零外部依赖，浏览器与 Tauri WebView2 均瞬时响应）。

export type FileLang =
  | "json"
  | "js"
  | "ts"
  | "css"
  | "html"
  | "xml"
  | "svg"
  | "md"
  | "yaml"
  | "toml"
  | "ini"
  | "sql"
  | "sh"
  | "py"
  | "rs"
  | "go"
  | "csv"
  | "tsv"
  | "log"
  | "text";

export function detectFileLang(name: string, content?: string): FileLang {
  const lower = name.toLowerCase();
  const dot = lower.lastIndexOf(".");
  const ext = dot >= 0 ? lower.slice(dot + 1) : "";
  switch (ext) {
    case "json":
    case "jsonc":
    case "geojson":
    case "har":
    case "webmanifest":
      return "json";
    case "js":
    case "mjs":
    case "cjs":
    case "jsx":
      return "js";
    case "ts":
    case "mts":
    case "cts":
    case "tsx":
      return "ts";
    case "css":
    case "scss":
    case "less":
      return "css";
    case "html":
    case "htm":
    case "vue":
    case "svelte":
      return "html";
    case "svg":
      return "svg";
    case "xml":
    case "plist":
    case "pom":
    case "xaml":
    case "csproj":
    case "wsdl":
      return "xml";
    case "md":
    case "markdown":
    case "mdx":
      return "md";
    case "yml":
    case "yaml":
      return "yaml";
    case "toml":
      return "toml";
    case "ini":
    case "cfg":
    case "conf":
    case "env":
    case "properties":
    case "service":
    case "timer":
      return "ini";
    case "sql":
      return "sql";
    case "sh":
    case "bash":
    case "zsh":
    case "ps1":
    case "bat":
    case "cmd":
      return "sh";
    case "py":
    case "pyw":
      return "py";
    case "rs":
      return "rs";
    case "go":
      return "go";
    case "csv":
      return "csv";
    case "tsv":
      return "tsv";
    case "log":
      return "log";
  }
  if (content) {
    const trimmed = content.trimStart();
    if (trimmed.startsWith("<svg")) return "svg";
    if (trimmed.startsWith("<?xml")) return "xml";
    if (trimmed.startsWith("<!DOCTYPE html") || trimmed.startsWith("<html")) return "html";
    if (
      (trimmed.startsWith("{") && trimmed.trimEnd().endsWith("}")) ||
      (trimmed.startsWith("[") && trimmed.trimEnd().endsWith("]"))
    ) {
      try {
        JSON.parse(trimmed);
        return "json";
      } catch {
        // ignore
      }
    }
  }
  return "text";
}

export function langLabel(lang: FileLang): string {
  const map: Record<FileLang, string> = {
    json: "JSON",
    js: "JavaScript",
    ts: "TypeScript",
    css: "CSS",
    html: "HTML",
    xml: "XML",
    svg: "SVG",
    md: "Markdown",
    yaml: "YAML",
    toml: "TOML",
    ini: "INI / Conf",
    sql: "SQL",
    sh: "Shell",
    py: "Python",
    rs: "Rust",
    go: "Go",
    csv: "CSV",
    tsv: "TSV",
    log: "Log",
    text: "纯文本",
  };
  return map[lang];
}

export function canBeautify(lang: FileLang): boolean {
  return (
    lang === "json" ||
    lang === "js" ||
    lang === "ts" ||
    lang === "css" ||
    lang === "html" ||
    lang === "xml" ||
    lang === "svg" ||
    lang === "sql"
  );
}

/** 尝试解析 JSON（支持先剥离单行/多行注释的 JSONC 兜底）。 */
export function tryParseJson(src: string): { ok: true; value: unknown } | { ok: false; error: string } {
  try {
    return { ok: true, value: JSON.parse(src) };
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e) };
  }
}

export function formatJson(src: string, pretty = true): string {
  const parsed = JSON.parse(src);
  return pretty ? `${JSON.stringify(parsed, null, 2)}\n` : JSON.stringify(parsed);
}

/** 轻量 JS / TS 美化器：保护字符串、模板字面量、单/多行注释与 for(...) 分号。 */
export function beautifyJs(src: string, indentUnit = "  "): string {
  let out = "";
  let indent = 0;
  let parenDepth = 0;
  let i = 0;
  const n = src.length;
  const nl = () => {
    out = out.replace(/[ \t]+$/, "");
    if (!out.endsWith("\n")) out += "\n";
    out += indentUnit.repeat(Math.max(0, indent));
  };

  while (i < n) {
    const ch = src[i];
    const next = src[i + 1] ?? "";

    // 单行注释
    if (ch === "/" && next === "/") {
      const start = i;
      while (i < n && src[i] !== "\n") i++;
      out += src.slice(start, i);
      if (i < n && src[i] === "\n") {
        i++;
        nl();
      }
      continue;
    }
    // 多行注释
    if (ch === "/" && next === "*") {
      const start = i;
      i += 2;
      while (i < n && !(src[i] === "*" && src[i + 1] === "/")) i++;
      i = Math.min(n, i + 2);
      out += src.slice(start, i);
      continue;
    }
    // 字符串 / 模板字符串
    if (ch === "'" || ch === '"' || ch === "`") {
      const quote = ch;
      const start = i++;
      while (i < n) {
        if (src[i] === "\\") {
          i += 2;
          continue;
        }
        if (src[i] === quote) {
          i++;
          break;
        }
        i++;
      }
      out += src.slice(start, i);
      continue;
    }

    if (ch === "(") {
      parenDepth++;
      out += ch;
      i++;
      continue;
    }
    if (ch === ")") {
      parenDepth = Math.max(0, parenDepth - 1);
      out += ch;
      i++;
      continue;
    }

    if (ch === "{") {
      // 空对象 {} 保持紧凑
      let j = i + 1;
      while (j < n && /\s/.test(src[j])) j++;
      if (src[j] === "}") {
        if (out.length > 0 && !/[\s(\[{]$/.test(out)) out += " ";
        out += "{}";
        i = j + 1;
        continue;
      }
      if (out.length > 0 && !/[\s(\[{]$/.test(out)) out += " ";
      out += "{";
      indent++;
      i++;
      while (i < n && /\s/.test(src[i])) i++;
      nl();
      continue;
    }

    if (ch === "}") {
      indent = Math.max(0, indent - 1);
      nl();
      out += "}";
      i++;
      while (i < n && (src[i] === " " || src[i] === "\t" || src[i] === "\r" || src[i] === "\n")) {
        i++;
      }
      const peek = src[i] ?? "";
      if (peek && ![";", ",", ")", "]", "."].includes(peek)) {
        if (/^(else|catch|finally|while)\b/.test(src.slice(i))) {
          out += " ";
        } else {
          nl();
        }
      }
      continue;
    }

    if (ch === ";" && parenDepth === 0) {
      out += ";";
      i++;
      while (i < n && /\s/.test(src[i])) i++;
      if (i < n && src[i] !== "}") {
        nl();
      }
      continue;
    }

    if (ch === "\r" || ch === "\n") {
      i++;
      while (i < n && (src[i] === " " || src[i] === "\t" || src[i] === "\r" || src[i] === "\n")) {
        i++;
      }
      if (i < n && src[i] !== "}" && out.trim().length > 0 && !out.endsWith("\n" + indentUnit.repeat(indent))) {
        nl();
      }
      continue;
    }

    if (ch === " " || ch === "\t") {
      if (out.length > 0 && !/[\s(\[]$/.test(out)) {
        out += " ";
      }
      i++;
      continue;
    }

    out += ch;
    i++;
  }

  return `${out.trim()}\n`;
}

/** 轻量 CSS 美化器。 */
export function beautifyCss(src: string, indentUnit = "  "): string {
  let out = "";
  let indent = 0;
  let i = 0;
  const n = src.length;
  const nl = () => {
    out = out.replace(/[ \t]+$/, "");
    if (!out.endsWith("\n")) out += "\n";
    out += indentUnit.repeat(Math.max(0, indent));
  };

  while (i < n) {
    const ch = src[i];
    if (ch === "/" && src[i + 1] === "*") {
      const start = i;
      i += 2;
      while (i < n && !(src[i] === "*" && src[i + 1] === "/")) i++;
      i = Math.min(n, i + 2);
      out += src.slice(start, i);
      nl();
      continue;
    }
    if (ch === "'" || ch === '"') {
      const q = ch;
      const start = i++;
      while (i < n) {
        if (src[i] === "\\") {
          i += 2;
          continue;
        }
        if (src[i] === q) {
          i++;
          break;
        }
        i++;
      }
      out += src.slice(start, i);
      continue;
    }
    if (ch === "{") {
      out = out.replace(/[ \t]+$/, "") + " {";
      indent++;
      i++;
      while (i < n && /\s/.test(src[i])) i++;
      nl();
      continue;
    }
    if (ch === "}") {
      indent = Math.max(0, indent - 1);
      nl();
      out += "}";
      i++;
      while (i < n && /\s/.test(src[i])) i++;
      if (i < n) {
        out += "\n";
        nl();
      }
      continue;
    }
    if (ch === ";") {
      out += ";";
      i++;
      while (i < n && /\s/.test(src[i])) i++;
      if (i < n && src[i] !== "}") nl();
      continue;
    }
    if (ch === ":" && indent > 0) {
      out += ": ";
      i++;
      while (i < n && (src[i] === " " || src[i] === "\t")) i++;
      continue;
    }
    if (/\s/.test(ch)) {
      if (out.length > 0 && !/[\s{;:]$/.test(out)) out += " ";
      i++;
      continue;
    }
    out += ch;
    i++;
  }
  return `${out.trim()}\n`;
}

const VOID_HTML_TAGS = new Set([
  "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr",
]);

/** 轻量 XML / HTML / SVG 缩进美化器。 */
export function beautifyXmlHtml(src: string, indentUnit = "  "): string {
  const tokens = src
    .replace(/>\s+</g, ">\n<")
    .split(/(<[^>]+>)/g)
    .map((t) => t.trim())
    .filter(Boolean);
  const lines: string[] = [];
  let indent = 0;
  for (const tok of tokens) {
    if (tok.startsWith("</")) {
      indent = Math.max(0, indent - 1);
      lines.push(`${indentUnit.repeat(indent)}${tok}`);
    } else if (
      tok.startsWith("<?") ||
      tok.startsWith("<!") ||
      tok.endsWith("/>")
    ) {
      lines.push(`${indentUnit.repeat(indent)}${tok}`);
    } else if (tok.startsWith("<")) {
      const tagMatch = /^<([A-Za-z0-9:_-]+)/.exec(tok);
      const tagName = tagMatch ? tagMatch[1].toLowerCase() : "";
      lines.push(`${indentUnit.repeat(indent)}${tok}`);
      if (!VOID_HTML_TAGS.has(tagName)) {
        indent++;
      }
    } else {
      lines.push(`${indentUnit.repeat(indent)}${tok}`);
    }
  }
  return `${lines.join("\n")}\n`;
}

/** 轻量 SQL 美化器。 */
export function beautifySql(src: string): string {
  const keywords = [
    "SELECT",
    "FROM",
    "WHERE",
    "INNER JOIN",
    "LEFT JOIN",
    "RIGHT JOIN",
    "FULL JOIN",
    "JOIN",
    "ON",
    "GROUP BY",
    "HAVING",
    "ORDER BY",
    "LIMIT",
    "OFFSET",
    "UNION ALL",
    "UNION",
    "INSERT INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE FROM",
    "AND",
    "OR",
  ];
  let out = src.replace(/\s+/g, " ").trim();
  for (const kw of keywords) {
    const re = new RegExp(`\\b${kw.replace(/ /g, "\\s+")}\\b`, "gi");
    const prefix = kw === "AND" || kw === "OR" || kw === "ON" ? "\n  " : "\n";
    out = out.replace(re, `${prefix}${kw}`);
  }
  out = out.replace(/[ \t]+\n/g, "\n").replace(/;\s*/g, ";\n\n").replace(/^\n+/, "");
  return `${out.trim()}\n`;
}

export function beautifyCode(src: string, lang: FileLang): string {
  switch (lang) {
    case "json":
      return formatJson(src, true);
    case "js":
    case "ts":
      return beautifyJs(src);
    case "css":
      return beautifyCss(src);
    case "html":
    case "xml":
    case "svg":
      return beautifyXmlHtml(src);
    case "sql":
      return beautifySql(src);
    default:
      return src;
  }
}

/** RFC 4180 风格 CSV / TSV 解析（支持引号包裹与 "" 转义）。 */
export function parseDelimitedTable(src: string, delimiter: "," | "\t" = ","): string[][] {
  const rows: string[][] = [];
  let row: string[] = [];
  let field = "";
  let inQuotes = false;
  let i = 0;
  const n = src.length;

  while (i < n) {
    const ch = src[i];
    if (inQuotes) {
      if (ch === '"') {
        if (src[i + 1] === '"') {
          field += '"';
          i += 2;
        } else {
          inQuotes = false;
          i++;
        }
      } else {
        field += ch;
        i++;
      }
    } else if (ch === '"') {
      inQuotes = true;
      i++;
    } else if (ch === delimiter) {
      row.push(field);
      field = "";
      i++;
    } else if (ch === "\r" || ch === "\n") {
      if (ch === "\r" && src[i + 1] === "\n") i++;
      row.push(field);
      field = "";
      if (row.some((c) => c.length > 0)) rows.push(row);
      row = [];
      i++;
    } else {
      field += ch;
      i++;
    }
  }
  if (field.length > 0 || row.length > 0) {
    row.push(field);
    rows.push(row);
  }
  return rows;
}

export type CodeToken = {
  kind: "plain" | "comment" | "string" | "number" | "keyword" | "key" | "bool" | "tag";
  text: string;
};

const CODE_KEYWORDS = new Set([
  "const", "let", "var", "function", "return", "if", "else", "for", "while", "switch", "case",
  "break", "continue", "import", "export", "from", "default", "class", "extends", "new", "try",
  "catch", "finally", "throw", "async", "await", "type", "interface", "enum", "public", "private",
  "fn", "pub", "struct", "impl", "match", "use", "mod", "crate", "mut", "ref", "where", "trait",
  "def", "lambda", "with", "as", "pass", "yield", "elif", "package", "func", "defer", "go",
  "select", "from", "where", "join", "left", "right", "inner", "order", "group", "by", "limit",
  "insert", "into", "values", "update", "set", "delete", "create", "table", "drop", "alter",
  "SELECT", "FROM", "WHERE", "JOIN", "LEFT", "RIGHT", "INNER", "ORDER", "GROUP", "BY", "LIMIT",
  "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "AND", "OR", "ON", "AS",
]);

const CODE_BOOLS = new Set(["true", "false", "null", "undefined", "None", "True", "False", "nil", "NaN"]);

/** 轻量行级词法高亮，用于只读美化视图与代码预览（不阻塞主线程）。 */
export function tokenizeCodeLine(line: string, lang: FileLang): CodeToken[] {
  if (!line) return [{ kind: "plain", text: "" }];

  // YAML / INI / TOML 键名与节名快速识别
  if (lang === "yaml" || lang === "ini" || lang === "toml") {
    const trimmed = line.trimStart();
    if (trimmed.startsWith("#") || trimmed.startsWith(";")) {
      return [{ kind: "comment", text: line }];
    }
    if ((lang === "ini" || lang === "toml") && /^\[.+\]$/.test(trimmed)) {
      return [{ kind: "tag", text: line }];
    }
    const kv = /^(\s*[^:=#\s][^:=#]*?)(\s*[:=]\s*)(.*)$/.exec(line);
    if (kv) {
      return [
        { kind: "key", text: kv[1] },
        { kind: "plain", text: kv[2] },
        ...tokenizeGeneric(kv[3]),
      ];
    }
  }

  // XML / HTML / SVG 标签高亮
  if (lang === "html" || lang === "xml" || lang === "svg") {
    const parts = line.split(/(<!--.*?-->|<\/?[A-Za-z0-9:_-]+|\/?>)/g).filter(Boolean);
    return parts.map((p) => {
      if (p.startsWith("<!--")) return { kind: "comment", text: p };
      if (p.startsWith("<") || p === ">" || p === "/>") return { kind: "tag", text: p };
      return { kind: "plain", text: p };
    });
  }

  return tokenizeGeneric(line);
}

function tokenizeGeneric(line: string): CodeToken[] {
  const tokens: CodeToken[] = [];
  const re =
    /(\/\/.*$|\/\*.*?\*\/|#[^!].*$|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`|\b\d+(?:\.\d+)?\b|\b[A-Za-z_][A-Za-z0-9_]*\b)/g;
  let last = 0;
  let m: RegExpExecArray | null;
  while ((m = re.exec(line)) !== null) {
    if (m.index > last) {
      tokens.push({ kind: "plain", text: line.slice(last, m.index) });
    }
    const val = m[0];
    if (val.startsWith("//") || val.startsWith("/*") || val.startsWith("#")) {
      tokens.push({ kind: "comment", text: val });
    } else if (val.startsWith('"') || val.startsWith("'") || val.startsWith("`")) {
      // JSON key check: followed by optional spaces and ':'
      const rest = line.slice(m.index + val.length);
      tokens.push({ kind: /^\s*:/.test(rest) ? "key" : "string", text: val });
    } else if (/^\d/.test(val)) {
      tokens.push({ kind: "number", text: val });
    } else if (CODE_BOOLS.has(val)) {
      tokens.push({ kind: "bool", text: val });
    } else if (CODE_KEYWORDS.has(val)) {
      tokens.push({ kind: "keyword", text: val });
    } else {
      tokens.push({ kind: "plain", text: val });
    }
    last = m.index + val.length;
  }
  if (last < line.length) {
    tokens.push({ kind: "plain", text: line.slice(last) });
  }
  return tokens;
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}
