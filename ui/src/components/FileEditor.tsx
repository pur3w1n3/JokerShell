import { useEffect, useMemo, useRef, useState } from "react";
import {
  AlertCircle,
  Archive,
  ArrowLeft,
  Check,
  ChevronDown,
  ChevronRight,
  Code2,
  Copy,
  Eye,
  FileCode2,
  Folder,
  Loader2,
  Maximize2,
  Minimize2,
  RotateCw,
  Save,
  Search,
  Sparkles,
  Table,
  WrapText,
  X,
  ZoomIn,
  ZoomOut,
} from "lucide-react";
import { api, type ArchiveEntry, type FileInspectResult } from "../lib/bridge";
import { FileTypeIcon } from "../lib/fileIcon";
import { beginFileEditorLoad, resolveFileEditorView } from "../lib/fileEditorState";
import {
  beautifyCode,
  canBeautify,
  detectFileLang,
  formatBytes,
  formatJson,
  langLabel,
  parseDelimitedTable,
  tokenizeCodeLine,
  tryParseJson,
  type CodeToken,
  type FileLang,
} from "../lib/fileFormat";

export type EditorTarget = {
  kind: "local" | "remote" | "ftp" | "smb";
  sid: number;
  path: string;
  name: string;
};

type ViewMode = "edit" | "highlight" | "render";

/** 交互式可折叠 JSON 树节点。 */
function JsonTreeNode({
  label,
  value,
  depth,
  expandAllGen,
  expandAllState,
  onCopyValue,
}: {
  label?: string;
  value: unknown;
  depth: number;
  expandAllGen: number;
  expandAllState: boolean;
  onCopyValue: (val: unknown) => void;
}) {
  const [open, setOpen] = useState(depth < 2);
  useEffect(() => {
    if (expandAllGen > 0) setOpen(expandAllState);
  }, [expandAllGen, expandAllState]);

  const isArray = Array.isArray(value);
  const isObject = value !== null && typeof value === "object" && !isArray;

  if (!isArray && !isObject) {
    let valNode: React.ReactNode;
    if (typeof value === "string") {
      valNode = <span className="break-all text-emerald-400 dark:text-emerald-300">"{value}"</span>;
    } else if (typeof value === "number") {
      valNode = <span className="text-amber-500 dark:text-amber-300">{String(value)}</span>;
    } else if (typeof value === "boolean") {
      valNode = <span className="text-sky-500 dark:text-sky-300">{String(value)}</span>;
    } else {
      valNode = <span className="italic text-txt3">null</span>;
    }
    return (
      <div className="group flex items-start gap-1.5 rounded px-1 py-0.5 hover:bg-raised/60">
        {label !== undefined && (
          <span className="shrink-0 text-violet-500 dark:text-violet-300">"{label}":</span>
        )}
        <span className="min-w-0 flex-1">{valNode}</span>
        <button
          type="button"
          title="复制值"
          className="invisible shrink-0 rounded px-1 text-2xs text-txt3 hover:bg-linehi hover:text-txt1 group-hover:visible"
          onClick={() => onCopyValue(value)}
        >
          复制
        </button>
      </div>
    );
  }

  const entries = isArray
    ? (value as unknown[]).map((v, idx) => [String(idx), v] as const)
    : Object.entries(value as Record<string, unknown>);
  const summary = isArray ? `Array(${entries.length})` : `{${entries.length} keys}`;

  return (
    <div>
      <div className="group flex items-center gap-1 rounded px-1 py-0.5 hover:bg-raised/60">
        <button
          type="button"
          className="grid size-4 shrink-0 place-items-center rounded text-txt3 hover:bg-linehi hover:text-txt1"
          onClick={() => setOpen((o) => !o)}
        >
          {open ? <ChevronDown className="size-3" /> : <ChevronRight className="size-3" />}
        </button>
        {label !== undefined && (
          <span className="shrink-0 text-violet-500 dark:text-violet-300">"{label}":</span>
        )}
        <button
          type="button"
          className="text-txt3 hover:text-txt1"
          onClick={() => setOpen((o) => !o)}
        >
          {isArray ? "[" : "{"}
          {!open && <span className="mx-1 text-2xs text-txt3">{summary}</span>}
          {!open && (isArray ? "]" : "}")}
        </button>
        {open && <span className="ml-1 text-2xs text-txt3">{summary}</span>}
        <button
          type="button"
          title="复制此节点 JSON"
          className="invisible ml-auto shrink-0 rounded px-1 text-2xs text-txt3 hover:bg-linehi hover:text-txt1 group-hover:visible"
          onClick={() => onCopyValue(value)}
        >
          复制 JSON
        </button>
      </div>
      {open && (
        <div className="ml-4 border-l border-line/70 pl-2">
          {entries.length === 0 ? (
            <div className="px-1 py-0.5 text-2xs italic text-txt3">（空）</div>
          ) : (
            entries.map(([k, v]) => (
              <JsonTreeNode
                key={k}
                label={isArray ? undefined : k}
                value={v}
                depth={depth + 1}
                expandAllGen={expandAllGen}
                expandAllState={expandAllState}
                onCopyValue={onCopyValue}
              />
            ))
          )}
          <div className="px-1 text-txt3">{isArray ? "]" : "}"}</div>
        </div>
      )}
    </div>
  );
}

/** 轻量安全 Markdown 渲染器（纯 React 元素，不使用 dangerouslySetInnerHTML）。 */
function MarkdownPreview({ text }: { text: string }) {
  const blocks = useMemo(() => {
    const lines = text.replace(/\r\n/g, "\n").split("\n");
    const out: React.ReactNode[] = [];
    let i = 0;
    let key = 0;

    const renderInline = (line: string): React.ReactNode[] => {
      const parts = line.split(/(`[^`]+`|\*\*[^*]+\*\*|\*[^*]+\*|\[[^\]]+\]\([^)]+\))/g);
      return parts.map((p, idx) => {
        if (p.startsWith("`") && p.endsWith("`") && p.length >= 2) {
          return (
            <code
              key={idx}
              className="rounded bg-raised px-1.5 py-0.5 font-mono text-[11px] text-accent"
            >
              {p.slice(1, -1)}
            </code>
          );
        }
        if (p.startsWith("**") && p.endsWith("**") && p.length >= 4) {
          return (
            <strong key={idx} className="font-semibold text-txt1">
              {p.slice(2, -2)}
            </strong>
          );
        }
        if (p.startsWith("*") && p.endsWith("*") && p.length >= 2) {
          return (
            <em key={idx} className="italic">
              {p.slice(1, -1)}
            </em>
          );
        }
        const link = /^\[([^\]]+)\]\(([^)]+)\)$/.exec(p);
        if (link) {
          return (
            <span key={idx} className="text-accent underline decoration-accent/50" title={link[2]}>
              {link[1]}
            </span>
          );
        }
        return p;
      });
    };

    while (i < lines.length) {
      const line = lines[i];
      if (line.trim().startsWith("```")) {
        const lang = line.trim().slice(3).trim();
        const codeLines: string[] = [];
        i++;
        while (i < lines.length && !lines[i].trim().startsWith("```")) {
          codeLines.push(lines[i]);
          i++;
        }
        i++;
        out.push(
          <div key={key++} className="my-3 overflow-hidden rounded-lg border border-line bg-input">
            {lang && (
              <div className="border-b border-line bg-raised px-3 py-1 font-mono text-2xs text-txt3">
                {lang}
              </div>
            )}
            <pre className="overflow-x-auto p-3 font-mono text-xs leading-relaxed text-txt1">
              {codeLines.join("\n")}
            </pre>
          </div>,
        );
        continue;
      }
      const h = /^(#{1,6})\s+(.*)$/.exec(line);
      if (h) {
        const lvl = h[1].length;
        const cls =
          lvl === 1
            ? "mt-5 mb-2 border-b border-line pb-1.5 text-lg font-bold text-txt1"
            : lvl === 2
              ? "mt-4 mb-2 text-base font-semibold text-txt1"
              : "mt-3 mb-1.5 text-sm font-semibold text-txt1";
        out.push(
          <div key={key++} className={cls}>
            {renderInline(h[2])}
          </div>,
        );
        i++;
        continue;
      }
      if (/^[-*_]{3,}\s*$/.test(line.trim())) {
        out.push(<hr key={key++} className="my-4 border-line" />);
        i++;
        continue;
      }
      if (line.trim().startsWith(">")) {
        const qLines: string[] = [];
        while (i < lines.length && lines[i].trim().startsWith(">")) {
          qLines.push(lines[i].trim().replace(/^>\s?/, ""));
          i++;
        }
        out.push(
          <blockquote
            key={key++}
            className="my-2 border-l-2 border-accent/60 bg-raised/40 px-3 py-1.5 text-xs text-txt2"
          >
            {qLines.map((ql, idx) => (
              <div key={idx}>{renderInline(ql)}</div>
            ))}
          </blockquote>,
        );
        continue;
      }
      if (/^\s*[-*+]\s+/.test(line)) {
        const items: string[] = [];
        while (i < lines.length && /^\s*[-*+]\s+/.test(lines[i])) {
          items.push(lines[i].replace(/^\s*[-*+]\s+/, ""));
          i++;
        }
        out.push(
          <ul key={key++} className="my-2 list-disc space-y-1 pl-5 text-xs text-txt1">
            {items.map((it, idx) => (
              <li key={idx}>{renderInline(it)}</li>
            ))}
          </ul>,
        );
        continue;
      }
      if (!line.trim()) {
        i++;
        continue;
      }
      out.push(
        <p key={key++} className="my-1.5 text-xs leading-relaxed text-txt1">
          {renderInline(line)}
        </p>,
      );
      i++;
    }
    return out;
  }, [text]);

  return <div className="min-h-0 flex-1 overflow-auto bg-panel px-6 py-4">{blocks}</div>;
}

function tokenClass(kind: CodeToken["kind"]): string {
  switch (kind) {
    case "comment":
      return "text-txt3 italic";
    case "string":
      return "text-emerald-500 dark:text-emerald-300";
    case "number":
      return "text-amber-500 dark:text-amber-300";
    case "keyword":
      return "text-sky-500 dark:text-sky-300 font-medium";
    case "key":
      return "text-violet-500 dark:text-violet-300";
    case "bool":
      return "text-orange-500 dark:text-orange-300";
    case "tag":
      return "text-cyan-500 dark:text-cyan-300";
    default:
      return "text-txt1";
  }
}

/** 带行号的轻量语法高亮视图。 */
function HighlightedCodeView({
  content,
  lang,
  wrap,
  searchQuery,
}: {
  content: string;
  lang: FileLang;
  wrap: boolean;
  searchQuery: string;
}) {
  const lines = useMemo(() => content.replace(/\r\n/g, "\n").split("\n"), [content]);
  const qLower = searchQuery.trim().toLowerCase();
  return (
    <div className="min-h-0 flex-1 overflow-auto bg-input font-mono text-xs leading-relaxed">
      <div className="min-w-max py-2">
        {lines.map((line, idx) => {
          const hit = qLower.length > 0 && line.toLowerCase().includes(qLower);
          const tokens = tokenizeCodeLine(line, lang);
          return (
            <div
              key={idx}
              className={`flex px-3 ${hit ? "bg-accent/15" : "hover:bg-raised/40"}`}
            >
              <span className="mr-4 w-10 shrink-0 select-none text-right tabular-nums text-txt3/70">
                {idx + 1}
              </span>
              <span className={wrap ? "whitespace-pre-wrap break-all" : "whitespace-pre"}>
                {tokens.map((t, ti) => (
                  <span key={ti} className={tokenClass(t.kind)}>
                    {t.text}
                  </span>
                ))}
              </span>
            </div>
          );
        })}
      </div>
    </div>
  );
}

/** 十六进制 + ASCII 视图（用于任意未知二进制文件）。 */
function HexViewer({ content, truncated }: { content: string; truncated: boolean }) {
  const rows = useMemo(() => content.split("\n").filter(Boolean), [content]);
  return (
    <div className="flex min-h-0 flex-1 flex-col bg-input">
      {truncated && (
        <div className="border-b border-line bg-warn/10 px-3 py-1.5 text-2xs text-warn">
          文件较大，当前展示前 32 KB 十六进制与 ASCII 视图。
        </div>
      )}
      <div className="min-h-0 flex-1 overflow-auto px-3 py-2 font-mono text-xs leading-relaxed">
        {rows.map((row, idx) => {
          const offset = row.slice(0, 8);
          const pipeIdx = row.indexOf("|");
          const hexPart = pipeIdx > 10 ? row.slice(10, pipeIdx) : row.slice(10);
          const asciiPart = pipeIdx >= 0 ? row.slice(pipeIdx) : "";
          return (
            <div key={idx} className="whitespace-pre hover:bg-raised/50">
              <span className="text-accent/80">{offset}</span>
              <span className="text-txt1">  {hexPart}</span>
              <span className="text-emerald-500 dark:text-emerald-300">{asciiPart}</span>
            </div>
          );
        })}
      </div>
    </div>
  );
}

/** 应用内嵌多模态文件查看器 / 编辑器：支持文本编辑、图片预览、嵌套压缩包浏览、JSON 树、JS/CSS/HTML/XML/SQL 美化、Markdown/CSV/SVG 渲染及 Hex 视图。 */
export default function FileEditor({
  target,
  onClose,
  onSaved,
}: {
  target: EditorTarget;
  onClose: () => void;
  onSaved?: () => void;
}) {
  const [nestedPath, setNestedPath] = useState<string[]>([]);
  const [inspect, setInspect] = useState<FileInspectResult | null>(null);
  const [content, setContent] = useState("");
  const [original, setOriginal] = useState("");
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [statusNote, setStatusNote] = useState("");
  const [maximized, setMaximized] = useState(false);
  const [viewMode, setViewMode] = useState<ViewMode>("edit");
  const [wrap, setWrap] = useState(false);
  const [copied, setCopied] = useState(false);
  const [pathCopied, setPathCopied] = useState(false);

  // 搜索状态
  const [showSearch, setShowSearch] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");

  // 图片视图状态
  const [imgZoom, setImgZoom] = useState(1);
  const [imgRotate, setImgRotate] = useState(0);
  const [imgBg, setImgBg] = useState<"checker" | "dark" | "light">("checker");
  const [imgDims, setImgDims] = useState<{ w: number; h: number } | null>(null);

  // 压缩包过滤状态
  const [archiveFilter, setArchiveFilter] = useState("");

  // JSON 树全局展开/折叠信号
  const [jsonExpandGen, setJsonExpandGen] = useState(0);
  const [jsonExpandState, setJsonExpandState] = useState(true);

  const textRef = useRef<HTMLTextAreaElement>(null);

  // 当前展示的文件名（外层或嵌套压缩包内当前条目）
  const activeName = useMemo(() => {
    if (nestedPath.length === 0) return target.name;
    const last = nestedPath[nestedPath.length - 1];
    const parts = last.split("/");
    return parts[parts.length - 1] || last;
  }, [target.name, nestedPath]);

  const lang = useMemo<FileLang>(
    () => (inspect?.kind === "text" ? detectFileLang(activeName, content) : "text"),
    [inspect?.kind, activeName, content],
  );

  // 切换外层目标时重置嵌套栈
  useEffect(() => {
    setNestedPath([]);
  }, [target.kind, target.sid, target.path]);

  // 加载当前层文件内容
  useEffect(() => {
    let cancelled = false;
    // 切换目标/嵌套条目时立即清空旧 inspect 与内容：加载失败只能显示错误视图，
    // 不能继续展示上一个文件的内容。
    const start = beginFileEditorLoad();
    setInspect(start.inspect);
    setContent(start.content);
    setOriginal(start.original);
    setError(start.error);
    setLoading(start.loading);
    setStatusNote("");
    setImgZoom(1);
    setImgRotate(0);
    setImgDims(null);
    setArchiveFilter("");

    void api
      .inspectFile(target.kind, target.sid, target.path, nestedPath)
      .then((res) => {
        if (cancelled) return;
        setInspect(res);
        setContent(res.content);
        setOriginal(res.content);
        setLoading(false);

        if (res.kind === "text") {
          const detected = detectFileLang(activeName, res.content);
          if (!res.editable) {
            // 压缩包内只读文件：JSON/MD/CSV/SVG 默认走渲染视图，其他走语法高亮视图
            if (
              detected === "json" ||
              detected === "md" ||
              detected === "csv" ||
              detected === "tsv" ||
              detected === "svg"
            ) {
              setViewMode("render");
            } else {
              setViewMode("highlight");
            }
          } else {
            // 外层可编辑文件：SVG 默认渲染预览，其余默认编辑模式（工具栏可一键切换 JSON 树/高亮/渲染）
            setViewMode(detected === "svg" ? "render" : "edit");
            if (detected !== "svg") {
              setTimeout(() => textRef.current?.focus(), 0);
            }
          }
        }
      })
      .catch((e) => {
        if (cancelled) return;
        setError(String(e));
        setLoading(false);
      });

    return () => {
      cancelled = true;
    };
  }, [target.kind, target.sid, target.path, nestedPath, activeName]);

  const editable = Boolean(inspect?.kind === "text" && inspect.editable && nestedPath.length === 0);
  const dirty = editable && content !== original;
  const viewState = resolveFileEditorView(loading, inspect, error);

  const save = async () => {
    if (!editable || busy || !dirty) return;
    setBusy(true);
    setError("");
    try {
      if (target.kind === "local") {
        await api.writeLocalFile(target.path, content);
      } else if (target.kind === "ftp") {
        await api.ftpWriteFile(target.sid, target.path, content);
      } else {
        await api.writeRemoteFile(target.sid, target.path, content);
      }
      setOriginal(content);
      setStatusNote("已保存");
      onSaved?.();
    } catch (e) {
      setError(`保存失败：${String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const close = () => {
    if (dirty && !window.confirm("文件已修改，确定放弃更改并关闭？")) return;
    onClose();
  };

  const saveRef = useRef(save);
  saveRef.current = save;
  const closeRef = useRef(close);
  closeRef.current = close;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (showSearch) {
          e.preventDefault();
          setShowSearch(false);
          return;
        }
        e.preventDefault();
        closeRef.current();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
        e.preventDefault();
        void saveRef.current();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
        e.preventDefault();
        setShowSearch((s) => !s);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [showSearch]);

  const copyText = (txt: string, note = "已复制到剪贴板") => {
    void navigator.clipboard.writeText(txt).then(() => {
      setCopied(true);
      setStatusNote(note);
      setTimeout(() => setCopied(false), 1400);
    });
  };

  const copyFilePath = () => {
    void navigator.clipboard.writeText(target.path).then(() => {
      setPathCopied(true);
      setStatusNote("已复制文件地址");
      setTimeout(() => setPathCopied(false), 1400);
    });
  };

  const handleBeautify = () => {
    try {
      const formatted = beautifyCode(content, lang);
      setContent(formatted);
      setError("");
      setStatusNote(`已按 ${langLabel(lang)} 美化格式`);
    } catch (e) {
      setError(`格式化失败：${e instanceof Error ? e.message : String(e)}`);
    }
  };

  const handleMinifyJson = () => {
    try {
      const mini = formatJson(content, false);
      setContent(mini);
      setError("");
      setStatusNote("已压缩为单行 JSON");
    } catch (e) {
      setError(`JSON 压缩失败：${e instanceof Error ? e.message : String(e)}`);
    }
  };

  const openArchiveEntry = (entry: ArchiveEntry) => {
    if (entry.isDir) return;
    setNestedPath((prev) => [...prev, entry.path]);
  };

  const popNestedTo = (index: number) => {
    // index = -1 表示回到最外层文件
    if (index < 0) {
      setNestedPath([]);
    } else {
      setNestedPath((prev) => prev.slice(0, index + 1));
    }
  };

  const lines = content ? content.split("\n").length : 0;
  const hasRenderView =
    inspect?.kind === "text" &&
    (lang === "json" || lang === "md" || lang === "csv" || lang === "tsv" || lang === "svg");

  const jsonParsed = useMemo(() => {
    if (inspect?.kind !== "text" || lang !== "json") return null;
    return tryParseJson(content);
  }, [inspect?.kind, lang, content]);

  const tableRows = useMemo(() => {
    if (inspect?.kind !== "text" || (lang !== "csv" && lang !== "tsv")) return [];
    return parseDelimitedTable(content, lang === "tsv" ? "\t" : ",");
  }, [inspect?.kind, lang, content]);

  const svgDataUrl = useMemo(() => {
    if (inspect?.kind !== "text" || lang !== "svg") return null;
    return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(content)}`;
  }, [inspect?.kind, lang, content]);

  const filteredEntries = useMemo(() => {
    const entries = inspect?.entries ?? [];
    const q = archiveFilter.trim().toLowerCase();
    if (!q) return entries;
    return entries.filter((e) => e.path.toLowerCase().includes(q));
  }, [inspect?.entries, archiveFilter]);

  const searchHits = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q || !content) return 0;
    let count = 0;
    let idx = 0;
    const lower = content.toLowerCase();
    while ((idx = lower.indexOf(q, idx)) !== -1) {
      count++;
      idx += q.length;
    }
    return count;
  }, [searchQuery, content]);

  const imgBgStyle =
    imgBg === "dark"
      ? { background: "#0d1117" }
      : imgBg === "light"
        ? { background: "#f8fafc" }
        : {
            backgroundImage:
              "linear-gradient(45deg, rgba(128,128,128,0.14) 25%, transparent 25%), linear-gradient(-45deg, rgba(128,128,128,0.14) 25%, transparent 25%), linear-gradient(45deg, transparent 75%, rgba(128,128,128,0.14) 75%), linear-gradient(-45deg, transparent 75%, rgba(128,128,128,0.14) 75%)",
            backgroundSize: "16px 16px",
            backgroundPosition: "0 0, 0 8px, 8px -8px, -8px 0px",
          };

  const renderImageStage = (src: string, mimeLabel: string) => (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex h-9 shrink-0 items-center gap-1.5 border-b border-line bg-panel/60 px-3 text-2xs">
        <button
          type="button"
          className="flex h-6 items-center gap-1 rounded border border-line bg-raised px-2 text-txt2 hover:text-txt1"
          onClick={() => setImgZoom((z) => Math.max(0.1, Number((z - 0.25).toFixed(2))))}
          title="缩小"
        >
          <ZoomOut className="size-3.5" />
        </button>
        <span className="w-12 text-center font-mono tabular-nums text-txt2">
          {Math.round(imgZoom * 100)}%
        </span>
        <button
          type="button"
          className="flex h-6 items-center gap-1 rounded border border-line bg-raised px-2 text-txt2 hover:text-txt1"
          onClick={() => setImgZoom((z) => Math.min(8, Number((z + 0.25).toFixed(2))))}
          title="放大"
        >
          <ZoomIn className="size-3.5" />
        </button>
        <button
          type="button"
          className="h-6 rounded border border-line bg-raised px-2 text-txt2 hover:text-txt1"
          onClick={() => setImgZoom(1)}
          title="原始比例 100%"
        >
          1:1
        </button>
        <button
          type="button"
          className="flex h-6 items-center gap-1 rounded border border-line bg-raised px-2 text-txt2 hover:text-txt1"
          onClick={() => setImgRotate((r) => (r + 90) % 360)}
          title="顺时针旋转 90°"
        >
          <RotateCw className="size-3.5" />
          旋转
        </button>
        <span className="mx-1 h-4 w-px bg-line" />
        <span className="text-txt3">背景:</span>
        {(
          [
            ["checker", "棋盘"],
            ["dark", "深色"],
            ["light", "浅色"],
          ] as const
        ).map(([k, lbl]) => (
          <button
            key={k}
            type="button"
            className={`h-6 rounded px-2 ${
              imgBg === k
                ? "bg-accent/18 font-medium text-accent"
                : "text-txt3 hover:bg-raised hover:text-txt1"
            }`}
            onClick={() => setImgBg(k)}
          >
            {lbl}
          </button>
        ))}
        <div className="flex-1" />
        <span className="font-mono text-txt3">
          {imgDims ? `${imgDims.w} × ${imgDims.h} · ` : ""}
          {mimeLabel} · {formatBytes(inspect?.size ?? 0)}
        </span>
      </div>
      <div
        className="grid min-h-0 flex-1 place-items-center overflow-auto p-6"
        style={imgBgStyle}
        onWheel={(e) => {
          if (e.ctrlKey || Math.abs(e.deltaY) > 0) {
            e.preventDefault();
            setImgZoom((z) => {
              const delta = e.deltaY < 0 ? 0.15 : -0.15;
              return Math.min(8, Math.max(0.1, Number((z + delta).toFixed(2))));
            });
          }
        }}
      >
        <img
          src={src}
          alt={activeName}
          className="max-w-none select-none rounded shadow-lg transition-transform duration-100"
          style={{
            transform: `scale(${imgZoom}) rotate(${imgRotate}deg)`,
            transformOrigin: "center center",
          }}
          onLoad={(e) => {
            const el = e.currentTarget;
            setImgDims({ w: el.naturalWidth, h: el.naturalHeight });
          }}
        />
      </div>
    </div>
  );

  return (
    <div
      data-file-editor="true"
      data-modal="true"
      className="fixed inset-0 z-[80] grid place-items-center jsh-overlay"
    >
      <div
        className={`animate-jsh-pop jsh-glass-card flex flex-col overflow-hidden border border-linehi/70 bg-panel/95 backdrop-blur-md transition-all ${
          maximized
            ? "h-[96vh] w-[96vw] rounded-xl"
            : "h-[min(760px,90vh)] w-[min(1120px,94vw)] rounded-2xl"
        }`}
      >
        {/* 标题栏 */}
        <div className="flex h-11 shrink-0 items-center gap-2 border-b border-line bg-raised px-3">
          <FileTypeIcon name={activeName} isDir={false} className="size-4 shrink-0" />
          <span className="truncate text-xs font-semibold text-txt1">{activeName}</span>
          <span className="rounded bg-input px-1.5 py-0.5 font-mono text-2xs text-txt3">
            {target.kind === "local"
              ? "本地"
              : target.kind === "ftp"
                ? "FTP"
                : target.kind === "smb"
                  ? "SMB"
                  : "远程"}
          </span>
          {inspect && (
            <span className="rounded bg-accent/15 px-1.5 py-0.5 font-mono text-2xs font-medium text-accent">
              {inspect.kind === "archive"
                ? inspect.archiveFormat ?? "ARCHIVE"
                : inspect.kind === "image"
                  ? inspect.mime.replace("image/", "").toUpperCase()
                  : inspect.kind === "hex"
                    ? "HEX 二进制"
                    : langLabel(lang)}
            </span>
          )}
          <div
            className="min-w-0 flex-1 truncate font-mono text-2xs text-txt3"
            title={target.path}
          >
            {target.path}
          </div>
          <button
            type="button"
            className="flex h-7 shrink-0 items-center gap-1 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 transition hover:border-accent/50 hover:text-txt1"
            title="复制文件地址"
            aria-label="复制文件地址"
            onClick={copyFilePath}
          >
            {pathCopied ? (
              <Check className="size-3 text-emerald-400" />
            ) : (
              <Copy className="size-3" />
            )}
            复制地址
          </button>
          <button
            type="button"
            className="grid size-7 shrink-0 place-items-center rounded text-txt3 hover:bg-linehi hover:text-txt1"
            title={maximized ? "还原窗口" : "最大化预览"}
            onClick={() => setMaximized((m) => !m)}
          >
            {maximized ? <Minimize2 className="size-3.5" /> : <Maximize2 className="size-3.5" />}
          </button>
          <button
            type="button"
            className="grid size-7 shrink-0 place-items-center rounded text-txt3 hover:bg-linehi hover:text-txt1"
            title="关闭 (Esc)"
            onClick={close}
          >
            <X className="size-4" />
          </button>
        </div>

        {/* 嵌套压缩包面包屑导航栏 */}
        {nestedPath.length > 0 && (
          <div className="flex h-8 shrink-0 items-center gap-1 overflow-x-auto border-b border-line bg-input/70 px-3 text-2xs">
            <button
              type="button"
              className="mr-1 flex h-6 shrink-0 items-center gap-1 rounded border border-line bg-raised px-2 text-txt2 hover:text-txt1"
              onClick={() => popNestedTo(nestedPath.length - 2)}
            >
              <ArrowLeft className="size-3" />
              返回上一层
            </button>
            <button
              type="button"
              className="flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 font-mono text-txt2 hover:bg-raised hover:text-txt1"
              onClick={() => popNestedTo(-1)}
            >
              <Archive className="size-3 text-amber-400" />
              {target.name}
            </button>
            {nestedPath.map((seg, idx) => (
              <div key={`${seg}-${idx}`} className="flex shrink-0 items-center gap-1">
                <ChevronRight className="size-3 text-txt3" />
                <button
                  type="button"
                  className={`rounded px-1.5 py-0.5 font-mono ${
                    idx === nestedPath.length - 1
                      ? "bg-accent/15 font-medium text-accent"
                      : "text-txt2 hover:bg-raised hover:text-txt1"
                  }`}
                  onClick={() => popNestedTo(idx)}
                >
                  {seg}
                </button>
              </div>
            ))}
          </div>
        )}

        {/* 主工具栏（文本/代码模式） */}
        {inspect?.kind === "text" && (
          <div className="flex h-10 shrink-0 flex-wrap items-center gap-1.5 border-b border-line px-3">
            {editable && (
              <button
                type="button"
                className="flex h-7 items-center gap-1.5 rounded-md bg-accent px-2.5 text-2xs font-semibold text-onaccent disabled:opacity-40"
                disabled={!dirty || busy}
                title="保存 (Ctrl+S)"
                onClick={() => void save()}
              >
                {busy ? <Loader2 className="size-3.5 animate-spin" /> : <Save className="size-3.5" />}
                保存
              </button>
            )}
            <span className={`flex items-center gap-1.5 text-2xs ${dirty ? "text-warn" : "text-txt3"}`}>
              {dirty && <span className="size-1.5 rounded-full bg-warn" />}
              {!editable ? "只读（压缩包内）" : dirty ? "已修改（未保存）" : "已保存"}
            </span>

            <span className="mx-1 h-4 w-px bg-line" />

            {/* 视图模式切换：编辑 / 语法高亮 / 渲染视图 */}
            <div className="flex items-center rounded-md border border-line bg-input p-0.5 text-2xs">
              {editable && (
                <button
                  type="button"
                  className={`flex h-6 items-center gap-1 rounded px-2 ${
                    viewMode === "edit"
                      ? "bg-accent/18 font-medium text-accent"
                      : "text-txt3 hover:text-txt1"
                  }`}
                  onClick={() => setViewMode("edit")}
                >
                  <Code2 className="size-3" />
                  编辑
                </button>
              )}
              <button
                type="button"
                className={`flex h-6 items-center gap-1 rounded px-2 ${
                  viewMode === "highlight"
                    ? "bg-accent/18 font-medium text-accent"
                    : "text-txt3 hover:text-txt1"
                }`}
                onClick={() => setViewMode("highlight")}
              >
                <FileCode2 className="size-3" />
                高亮
              </button>
              {hasRenderView && (
                <button
                  type="button"
                  className={`flex h-6 items-center gap-1 rounded px-2 ${
                    viewMode === "render"
                      ? "bg-accent/18 font-medium text-accent"
                      : "text-txt3 hover:text-txt1"
                  }`}
                  onClick={() => setViewMode("render")}
                >
                  {lang === "csv" || lang === "tsv" ? (
                    <Table className="size-3" />
                  ) : (
                    <Eye className="size-3" />
                  )}
                  {lang === "json"
                    ? "JSON 树"
                    : lang === "md"
                      ? "Markdown 渲染"
                      : lang === "svg"
                        ? "SVG 预览"
                        : "表格视图"}
                </button>
              )}
            </div>

            {/* 代码美化 / JSON 压缩 */}
            {canBeautify(lang) && (
              <>
                <button
                  type="button"
                  className="flex h-7 items-center gap-1 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:border-accent/50 hover:text-txt1"
                  title={`美化 ${langLabel(lang)} 代码`}
                  onClick={handleBeautify}
                >
                  <Sparkles className="size-3 text-accent" />
                  美化
                </button>
                {lang === "json" && (
                  <button
                    type="button"
                    className="h-7 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:border-accent/50 hover:text-txt1"
                    title="压缩为单行 JSON"
                    onClick={handleMinifyJson}
                  >
                    压缩
                  </button>
                )}
              </>
            )}

            {/* JSON 树展开/折叠 */}
            {lang === "json" && viewMode === "render" && jsonParsed?.ok && (
              <>
                <button
                  type="button"
                  className="h-7 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:text-txt1"
                  onClick={() => {
                    setJsonExpandState(true);
                    setJsonExpandGen((g) => g + 1);
                  }}
                >
                  展开全部
                </button>
                <button
                  type="button"
                  className="h-7 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:text-txt1"
                  onClick={() => {
                    setJsonExpandState(false);
                    setJsonExpandGen((g) => g + 1);
                  }}
                >
                  折叠全部
                </button>
              </>
            )}

            <div className="flex-1" />

            <button
              type="button"
              className={`grid size-7 place-items-center rounded border border-transparent ${
                wrap
                  ? "border-accent/40 bg-accent/15 text-accent"
                  : "text-txt3 hover:bg-raised hover:text-txt1"
              }`}
              title="切换自动换行"
              onClick={() => setWrap((w) => !w)}
            >
              <WrapText className="size-3.5" />
            </button>
            <button
              type="button"
              className={`grid size-7 place-items-center rounded border border-transparent ${
                showSearch
                  ? "border-accent/40 bg-accent/15 text-accent"
                  : "text-txt3 hover:bg-raised hover:text-txt1"
              }`}
              title="查找内容 (Ctrl+F)"
              onClick={() => setShowSearch((s) => !s)}
            >
              <Search className="size-3.5" />
            </button>
            <button
              type="button"
              className="flex h-7 items-center gap-1 rounded-md border border-line bg-raised px-2 text-2xs text-txt2 hover:text-txt1"
              title="复制全文"
              onClick={() => copyText(content)}
            >
              {copied ? <Check className="size-3 text-emerald-400" /> : <Copy className="size-3" />}
              复制
            </button>
            <span className="ml-1 font-mono text-2xs text-txt3">
              {lines} 行 · {formatBytes(inspect.size)}
            </span>
          </div>
        )}

        {/* 页内查找条 */}
        {showSearch && inspect?.kind === "text" && (
          <div className="flex h-9 shrink-0 items-center gap-2 border-b border-line bg-raised/70 px-3 text-2xs">
            <Search className="size-3.5 text-accent" />
            <input
              autoFocus
              className="w-64 rounded border border-line bg-input px-2 py-1 text-xs text-txt1 outline-none focus:border-accent"
              placeholder="输入关键字过滤高亮…"
              value={searchQuery}
              onChange={(e) => {
                setSearchQuery(e.target.value);
                if (e.target.value && viewMode === "edit") {
                  setViewMode("highlight");
                }
              }}
            />
            <span className="tabular-nums text-txt3">
              {searchQuery.trim() ? `命中 ${searchHits} 处` : "输入关键字自动高亮匹配行"}
            </span>
            <button
              type="button"
              className="ml-auto rounded p-1 text-txt3 hover:bg-linehi hover:text-txt1"
              onClick={() => {
                setShowSearch(false);
                setSearchQuery("");
              }}
            >
              <X className="size-3.5" />
            </button>
          </div>
        )}

        {/* 主内容区 */}
        {viewState === "loading" ? (
          <div className="grid flex-1 place-items-center text-xs text-txt3">
            <div className="flex items-center gap-2">
              <Loader2 className="size-4 animate-spin text-accent" />
              正在解析文件内容…
            </div>
          </div>
        ) : viewState === "error" || !inspect ? (
          <div className="grid flex-1 place-items-center px-6 text-center text-xs text-danger">
            {error || "无法读取文件"}
          </div>
        ) : inspect.kind === "image" && inspect.dataUrl ? (
          renderImageStage(inspect.dataUrl, inspect.mime)
        ) : inspect.kind === "archive" ? (
          <div className="flex min-h-0 flex-1 flex-col">
            <div className="flex h-10 shrink-0 items-center gap-2 border-b border-line bg-panel/60 px-3 text-2xs">
              <Search className="size-3.5 text-txt3" />
              <input
                className="w-64 rounded border border-line bg-input px-2 py-1 text-xs text-txt1 outline-none focus:border-accent"
                placeholder="搜索压缩包内文件名或路径…"
                value={archiveFilter}
                onChange={(e) => setArchiveFilter(e.target.value)}
              />
              <span className="text-txt3">
                共 {filteredEntries.length} / {inspect.entries.length} 项
                {inspect.truncated ? "（已截断前 2000 项）" : ""}
              </span>
              <div className="flex-1" />
              <span className="font-mono text-txt3">
                {inspect.archiveFormat} · {formatBytes(inspect.size)} · 点击文件可直接预览或继续展开嵌套压缩包
              </span>
            </div>
            <div className="min-h-0 flex-1 overflow-auto bg-input">
              <table className="w-full border-collapse text-left text-xs">
                <thead className="sticky top-0 z-10 border-b border-line bg-raised text-2xs text-txt3">
                  <tr>
                    <th className="px-3 py-2 font-medium">路径 / 文件名</th>
                    <th className="w-28 px-3 py-2 text-right font-medium">原始大小</th>
                    <th className="w-28 px-3 py-2 text-right font-medium">压缩大小</th>
                    <th className="w-24 px-3 py-2 text-right font-medium">压缩率</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-line/50">
                  {filteredEntries.length === 0 ? (
                    <tr>
                      <td colSpan={4} className="px-3 py-8 text-center text-txt3">
                        没有匹配的条目
                      </td>
                    </tr>
                  ) : (
                    filteredEntries.map((entry) => {
                      const ratio =
                        !entry.isDir && entry.size > 0
                          ? `${Math.max(0, Math.round((1 - entry.compressedSize / entry.size) * 100))}%`
                          : "-";
                      return (
                        <tr
                          key={entry.path}
                          className={
                            entry.isDir
                              ? "text-txt3"
                              : "cursor-pointer transition-colors hover:bg-accent/10"
                          }
                          onClick={() => openArchiveEntry(entry)}
                        >
                          <td className="px-3 py-1.5">
                            <div className="flex items-center gap-2">
                              {entry.isDir ? (
                                <Folder className="size-3.5 shrink-0 text-amber-400" />
                              ) : (
                                <FileTypeIcon
                                  name={entry.name}
                                  isDir={false}
                                  className="size-3.5 shrink-0"
                                />
                              )}
                              <span className="truncate font-mono text-xs text-txt1">
                                {entry.path}
                              </span>
                              {entry.isArchive && (
                                <span className="shrink-0 rounded bg-amber-500/15 px-1.5 py-0.5 text-2xs font-medium text-amber-400">
                                  嵌套压缩包 · 点击展开
                                </span>
                              )}
                            </div>
                          </td>
                          <td className="px-3 py-1.5 text-right font-mono text-2xs tabular-nums text-txt2">
                            {entry.isDir ? "-" : formatBytes(entry.size)}
                          </td>
                          <td className="px-3 py-1.5 text-right font-mono text-2xs tabular-nums text-txt3">
                            {entry.isDir ? "-" : formatBytes(entry.compressedSize)}
                          </td>
                          <td className="px-3 py-1.5 text-right font-mono text-2xs tabular-nums text-txt3">
                            {ratio}
                          </td>
                        </tr>
                      );
                    })
                  )}
                </tbody>
              </table>
            </div>
          </div>
        ) : inspect.kind === "hex" ? (
          <HexViewer content={inspect.content} truncated={inspect.truncated} />
        ) : viewMode === "render" && lang === "svg" && svgDataUrl ? (
          renderImageStage(svgDataUrl, "image/svg+xml")
        ) : viewMode === "render" && lang === "json" ? (
          jsonParsed?.ok ? (
            <div className="min-h-0 flex-1 overflow-auto bg-input p-3 font-mono text-xs leading-relaxed">
              <JsonTreeNode
                value={jsonParsed.value}
                depth={0}
                expandAllGen={jsonExpandGen}
                expandAllState={jsonExpandState}
                onCopyValue={(v) =>
                  copyText(
                    typeof v === "string" ? v : JSON.stringify(v, null, 2),
                    "已复制 JSON 节点",
                  )
                }
              />
            </div>
          ) : (
            <div className="flex min-h-0 flex-1 flex-col bg-input p-4">
              <div className="mb-3 rounded-lg border border-danger/40 bg-danger/10 px-3 py-2 text-xs text-danger">
                JSON 语法解析失败：{jsonParsed?.error ?? "格式不正确"}（已自动展示源码，可切回编辑修正）
              </div>
              <HighlightedCodeView
                content={content}
                lang="json"
                wrap={wrap}
                searchQuery={searchQuery}
              />
            </div>
          )
        ) : viewMode === "render" && lang === "md" ? (
          <MarkdownPreview text={content} />
        ) : viewMode === "render" && (lang === "csv" || lang === "tsv") ? (
          <div className="min-h-0 flex-1 overflow-auto bg-input">
            <table className="w-full border-collapse text-left font-mono text-xs">
              {tableRows.length > 0 && (
                <thead className="sticky top-0 z-10 border-b border-line bg-raised text-txt2">
                  <tr>
                    <th className="w-10 border-r border-line px-2 py-1.5 text-right text-2xs text-txt3">
                      #
                    </th>
                    {tableRows[0].map((col, ci) => (
                      <th key={ci} className="border-r border-line px-3 py-1.5 font-semibold">
                        {col}
                      </th>
                    ))}
                  </tr>
                </thead>
              )}
              <tbody className="divide-y divide-line/50">
                {tableRows.slice(1).map((r, ri) => (
                  <tr key={ri} className="hover:bg-raised/40">
                    <td className="border-r border-line px-2 py-1 text-right text-2xs tabular-nums text-txt3">
                      {ri + 1}
                    </td>
                    {r.map((cell, ci) => (
                      <td key={ci} className="border-r border-line/50 px-3 py-1 text-txt1">
                        {cell}
                      </td>
                    ))}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : viewMode === "highlight" || !editable ? (
          <HighlightedCodeView
            content={content}
            lang={lang}
            wrap={wrap}
            searchQuery={searchQuery}
          />
        ) : (
          <textarea
            ref={textRef}
            className={`min-h-0 flex-1 resize-none bg-input p-3 font-mono text-xs leading-relaxed text-txt1 outline-none ${
              wrap ? "whitespace-pre-wrap break-all" : "whitespace-pre overflow-x-auto"
            }`}
            spellCheck={false}
            value={content}
            onChange={(e) => setContent(e.target.value)}
          />
        )}

        {/* 状态栏 */}
        <div className="flex h-7 shrink-0 items-center gap-2 border-t border-line px-3 text-2xs">
          {error ? (
            <>
              <AlertCircle className="size-3 shrink-0 text-danger" />
              <span className="truncate text-danger">{error}</span>
            </>
          ) : statusNote ? (
            <span className="truncate text-accent">{statusNote}</span>
          ) : (
            <span className="text-txt3">
              {inspect?.kind === "image"
                ? "滚轮缩放 · 支持 PNG / JPG / GIF / WebP / BMP / ICO / SVG · Esc 关闭"
                : inspect?.kind === "archive"
                  ? "点击任意条目预览，支持 ZIP / JAR / APK / TAR / TAR.GZ / GZ 多层嵌套展开 · Esc 关闭"
                  : "Ctrl+S 保存 · Ctrl+F 查找 · Esc 关闭"}
            </span>
          )}
        </div>
      </div>
    </div>
  );
}
