// 内置文件编辑器加载状态纯逻辑。

export interface FileEditorLoadStart {
  inspect: null;
  content: string;
  original: string;
  error: string;
  loading: true;
}

/** 开始加载新目标/嵌套条目时清空旧 inspect 与内容，避免失败时仍显示上一个文件。 */
export function beginFileEditorLoad(): FileEditorLoadStart {
  return {
    inspect: null,
    content: "",
    original: "",
    error: "",
    loading: true,
  };
}

export type FileEditorViewState = "loading" | "error" | "content";

/** 主内容区展示状态：加载失败且无 inspect 时必须进入错误视图，不能展示旧内容。 */
export function resolveFileEditorView(
  loading: boolean,
  inspect: unknown | null,
  _error: string,
): FileEditorViewState {
  if (loading) return "loading";
  if (!inspect) return "error";
  return "content";
}
