// 文件树异步加载上下文校验：切换会话/协议/根路径后，旧的 loadChildren 结果必须丢弃。

export interface TreeLoadContext {
  generation: number;
  sid: number;
  mode: string;
  rootPath: string;
}

export function isCurrentTreeLoad(
  captured: TreeLoadContext,
  current: TreeLoadContext,
): boolean {
  return (
    captured.generation === current.generation &&
    captured.sid === current.sid &&
    captured.mode === current.mode &&
    captured.rootPath === current.rootPath
  );
}
