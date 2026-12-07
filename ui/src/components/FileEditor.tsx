import { useEffect, useRef, useState } from "react";
import { AlertCircle, FileText, Loader2, Save, X } from "lucide-react";
import { api, type FileContent } from "../lib/bridge";

export type EditorTarget = {
  kind: "local" | "remote" | "ftp" | "smb";
  sid: number;
  path: string;
  name: string;
};

/** 应用内嵌文本编辑器：本地/远程文件均在此读写，不依赖外部程序。 */
export default function FileEditor({
  target,
  onClose,
  onSaved,
}: {
  target: EditorTarget;
  onClose: () => void;
  onSaved?: () => void;
}) {
  const [content, setContent] = useState("");
  const [original, setOriginal] = useState("");
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [binary, setBinary] = useState(false);
  const textRef = useRef<HTMLTextAreaElement>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError("");
    const req =
      target.kind === "local"
        ? api.readLocalFile(target.path)
        : target.kind === "ftp"
          ? api.ftpReadFile(target.sid, target.path)
          : api.readRemoteFile(target.sid, target.path);
    void req
      .then((r: FileContent) => {
        if (cancelled) return;
        setContent(r.content);
        setOriginal(r.content);
        setBinary(r.binary);
        setLoading(false);
        if (r.binary) {
          setError("二进制文件：内置编辑器仅支持文本编辑");
        } else {
          setTimeout(() => textRef.current?.focus(), 0);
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
  }, [target.kind, target.sid, target.path]);

  const dirty = content !== original;

  const save = async () => {
    if (binary || busy || !dirty) return;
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

  // 快捷键监听器只注册一次；通过 ref 调用最新的 save/close，
  // 避免每次渲染（输入即 dirty 变化）都 remove/add 监听器。
  const saveRef = useRef(save);
  saveRef.current = save;
  const closeRef = useRef(close);
  closeRef.current = close;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        closeRef.current();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
        e.preventDefault();
        void saveRef.current();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const lines = content ? content.split("\n").length : 0;

  return (
    <div className="fixed inset-0 z-[80] grid place-items-center jsh-overlay">
      <div className="animate-jsh-pop jsh-glass-card flex h-[min(640px,86vh)] w-[min(900px,92vw)] flex-col overflow-hidden rounded-2xl border border-linehi/70 bg-panel/95 backdrop-blur-md">
        {/* 标题栏 */}
        <div className="flex h-11 shrink-0 items-center gap-2 border-b border-line bg-raised px-3">
          <FileText className="size-4 text-accent" />
          <span className="truncate text-xs font-semibold">{target.name}</span>
          <span className="rounded bg-input px-1.5 py-0.5 font-mono text-2xs text-txt3">
            {target.kind === "local"
              ? "本地"
              : target.kind === "ftp"
                ? "FTP"
                : target.kind === "smb"
                  ? "SMB"
                  : "远程"}
          </span>
          <div className="min-w-0 flex-1 truncate font-mono text-2xs text-txt3">
            {target.path}
          </div>
          <button
            className="grid size-7 shrink-0 place-items-center rounded text-txt3 hover:bg-linehi hover:text-txt1"
            title="关闭 (Esc)"
            onClick={close}
          >
            <X className="size-4" />
          </button>
        </div>

        {/* 工具栏 */}
        <div className="flex h-9 shrink-0 items-center gap-2 border-b border-line px-3">
          <button
            className="flex h-7 items-center gap-1.5 rounded-md bg-accent px-2.5 text-2xs font-semibold text-onaccent disabled:opacity-40"
            disabled={binary || !dirty || busy}
            title="保存 (Ctrl+S)"
            onClick={() => void save()}
          >
            {busy ? <Loader2 className="size-3.5 animate-spin" /> : <Save className="size-3.5" />}
            保存
          </button>
          <span className={`flex items-center gap-1.5 text-2xs ${dirty ? "text-warn" : "text-txt3"}`}>
            {dirty && <span className="size-1.5 rounded-full bg-warn" />}
            {loading ? "读取中…" : binary ? "只读" : dirty ? "已修改（未保存）" : "已保存"}
          </span>
          <div className="flex-1" />
          <span className="font-mono text-2xs text-txt3">
            {lines} 行 · {content.length} 字符
          </span>
        </div>

        {/* 编辑区 */}
        {loading ? (
          <div className="grid flex-1 place-items-center text-xs text-txt3">
            <Loader2 className="mr-2 inline size-4 animate-spin" /> 正在读取文件…
          </div>
        ) : binary ? (
          <div className="grid flex-1 place-items-center px-6 text-center text-xs text-txt3">
            该文件为二进制内容，无法在内置编辑器中查看或编辑。
          </div>
        ) : (
          <textarea
            ref={textRef}
            className="min-h-0 flex-1 resize-none bg-input p-3 font-mono text-xs leading-relaxed text-txt1 outline-none"
            spellCheck={false}
            value={content}
            onChange={(e) => setContent(e.target.value)}
          />
        )}

        {/* 状态栏 */}
        <div className="flex h-7 shrink-0 items-center gap-2 border-t border-line px-3 text-2xs">
          {error ? (
            <>
              <AlertCircle className="size-3 text-danger" />
              <span className="truncate text-danger">{error}</span>
            </>
          ) : (
            <span className="text-txt3">Ctrl+S 保存 · Esc 关闭</span>
          )}
        </div>
      </div>
    </div>
  );
}
