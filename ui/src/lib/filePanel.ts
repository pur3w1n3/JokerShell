// FilePanel 会话隔离与列目录请求时序校验纯逻辑。

export type FilePanelContext = { sid: number; mode: string };

export function shouldResetFilePanelContext(
  prev: FilePanelContext,
  next: FilePanelContext,
): boolean {
  return prev.sid !== next.sid || prev.mode !== next.mode;
}

/** 会话切换时需要清理的临时弹框/菜单/编辑器状态。 */
export function clearedFilePanelTransientState() {
  return {
    ctx: null,
    editor: null,
    mkdirOpen: false,
    mkdirDir: "",
    newFileOpen: false,
    newFileDir: "",
    newFileError: "",
    deleteTarget: null,
    deleteError: "",
    renameEntry: null,
    propsTarget: null,
    sudoOpen: false,
    ramConfirm: false,
    dropActive: false,
    dragName: null as string | null,
  };
}

export function isFilePanelTargetCurrent(
  targetSid: number | null | undefined,
  currentSid: number,
): boolean {
  return typeof targetSid === "number" && targetSid === currentSid;
}

export interface DirLoadRequest {
  seq: number;
  sid: number;
  mode: string;
  path: string;
}

export function beginDirLoad(
  prevSeq: number,
  sid: number,
  mode: string,
  path: string,
): DirLoadRequest {
  return { seq: prevSeq + 1, sid, mode, path };
}

export function isCurrentDirLoad(
  request: DirLoadRequest | null | undefined,
  current: DirLoadRequest | null | undefined,
): boolean {
  return (
    !!request &&
    !!current &&
    request.seq === current.seq &&
    request.sid === current.sid &&
    request.mode === current.mode &&
    request.path === current.path
  );
}

export type PathJumpPlan = { target: string; switchToFlat: boolean };

/**
 * 手动路径跳转计划：
 * - 目录树视图下树根固定为虚拟根，输入路径需要切到平铺视图才能直接展示目标目录；
 * - 空输入在本地回到主目录、SMB 回到共享根，其它协议忽略；进入目录树跳转同样切平铺。
 */
export function planPathJump(
  raw: string,
  opts: { view: "flat" | "tree"; isLocal: boolean; isSmb: boolean },
): PathJumpPlan | null {
  const next = raw.trim();
  const switchToFlat = opts.view === "tree";
  if (!next) {
    if (!opts.isLocal && !opts.isSmb) return null;
    return { target: "", switchToFlat };
  }
  return { target: next, switchToFlat };
}
