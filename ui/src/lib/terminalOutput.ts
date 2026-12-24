type Listener = (data: string) => void;

// 仅在会话建立与首个终端挂载之间暂存输出。之后直接分发给同一 sid 的各个窗格。
export class TerminalOutput {
  private waiting = new Map<number, { chunks: string[]; size: number }>();
  private listeners = new Map<number, Set<Listener>>();

  prepare(sid: number) {
    if (this.listeners.has(sid) || this.waiting.has(sid)) return;
    this.waiting.set(sid, { chunks: [], size: 0 });
  }

  publish(sid: number, data: string) {
    const pending = this.waiting.get(sid);
    if (pending) {
      // 超过上限交由已有的网格快照恢复，避免回放不完整的转义序列。
      pending.size += data.length;
      if (pending.size > 256 * 1024 || pending.chunks.length >= 512) this.discard(sid);
      else pending.chunks.push(data);
    }
    this.listeners.get(sid)?.forEach((listener) => listener(data));
  }

  subscribe(sid: number, listener: Listener) {
    const group = this.listeners.get(sid) ?? new Set<Listener>();
    this.listeners.set(sid, group);
    group.add(listener);
    const pending = this.waiting.get(sid);
    this.discard(sid);
    pending?.chunks.forEach(listener);
    return () => {
      group.delete(listener);
      if (!group.size && this.listeners.get(sid) === group) this.listeners.delete(sid);
    };
  }

  discard(sid: number) {
    this.waiting.delete(sid);
  }
}

export const terminalOutput = new TerminalOutput();
