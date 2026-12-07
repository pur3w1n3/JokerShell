// 文件面板的纯路径工具：平铺 / 目录树共用，便于单测而不依赖 React 或 Tauri。
// 远端（SFTP/FTP/SMB）统一 POSIX 分隔符；本地 Windows 用反斜杠。

export type TreePathNode = {
  isDir: boolean;
  fullPath: string;
  parentPath: string;
};

/** 拼接父目录与条目名；父目录为空时，POSIX 自动补根 `/`。 */
export function joinEntryPath(
  parent: string,
  name: string,
  separator: "/" | "\\" = "/",
): string {
  const child = name.replace(/^[\\/]+/, "");
  if (!parent) return separator === "/" ? `/${child}` : child;
  if (parent.endsWith("/") || parent.endsWith("\\")) return parent + child;
  return `${parent}${separator}${child}`;
}

/** 返回完整路径的父目录（兼容 POSIX 与 Windows 分隔符）。 */
export function parentEntryPath(fullPath: string): string {
  const trimmed = fullPath.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  if (idx < 0) return "";
  if (idx === 0) return fullPath.startsWith("/") ? "/" : "";
  const parent = trimmed.slice(0, idx);
  // Windows 盘符根：`C:` 是“该盘当前目录”，不是根；必须补上分隔符。
  return /^[A-Za-z]:$/.test(parent) ? `${parent}\\` : parent;
}

/** 替换完整路径的最后一段（重命名用）。 */
export function replaceEntryName(fullPath: string, name: string): string {
  const idx = Math.max(fullPath.lastIndexOf("/"), fullPath.lastIndexOf("\\"));
  return idx >= 0 ? fullPath.slice(0, idx + 1) + name : name;
}

/**
 * 目录树节点的操作目标：
 * - 目录：目标就是自身；虚拟根节点 fullPath 为空时退回 parentPath（FTP 真实 cwd）。
 * - 文件：目标为其父目录。
 */
export function resolveTreeTarget(node: TreePathNode): string {
  if (node.isDir) return node.fullPath || node.parentPath;
  return node.parentPath;
}

/** 新建目录 / 文件名的轻量校验；返回 null 表示合法。 */
export function validateEntryName(raw: string): string | null {
  const name = raw.trim();
  if (!name) return "名称不能为空";
  if (name === "." || name === "..") return "名称不能是 . 或 ..";
  if (/[\\/]/.test(name)) return "名称不能包含路径分隔符";
  if (name.includes("\0")) return "名称不能包含 NUL 字节";
  return null;
}
