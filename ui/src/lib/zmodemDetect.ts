// 纯前端 Zmodem / trzsz「检测层」——只检测并提示，不实现传输。
//
// 与后端 crates/jsh-pty/src/zmodem.rs 的 ZmodemDetector 语义对齐：
// - 流式喂入 term:out 解码后的字节，跨 chunk 的命令 / 握手头也能识别；
// - 每个信号只上报一次（内部 Set 去重，避免同一命令反复触发）；
// - 不拦截、不修改字节流：调用方仍把原始字节原样喂给 xterm。
//
// 为什么前端要再实现一份：Rust 侧的 ZmodemDetector 只存在于后端 crate，
// 前端拿不到它的实例；而在 WebView 内实现完整 Zmodem 协议（拦截 PTY 字节流
// + 系统文件对话框）属于另一项工程。本项目文件传输的主路径是 SFTP / 压缩传输。
// 这里的目标只有一个：检测 rz/sz/trz/tsz 并给出明确、不误导的提示。

/** 检测到的传输意图信号，对应后端 TransferSignal 的四种命令。 */
export type ZmodemSignal = "rz" | "sz" | "trz" | "tsz";

/**
 * 流式检测器。每个 TerminalView（每个会话）持有一个实例。
 *
 * 典型用法：
 * ```ts
 * const d = new ZmodemDetector();
 * d.feed(new TextEncoder().encode("hello\r\n")); // []
 * d.feed(new TextEncoder().encode("rz\r"));      // ["rz"]
 * d.feed(new TextEncoder().encode("rz\r"));      // []（去重）
 * ```
 */
export class ZmodemDetector {
  /** 滚动缓冲：保留最近字节以处理跨 feed 分片的命令 / 标记。 */
  private tail = "";
  private readonly maxTail: number;
  /** stream 模式保留跨分片的多字节字符中间态；命令/握手头都是 ASCII，不受影响。 */
  private readonly decoder: TextDecoder;

  // 已见过的命令标志（持久，不随 tail 裁剪而丢失）。
  private seenSz = false;
  private seenTrz = false;
  private seenTsz = false;

  // 已上报信号（去重）。
  private readonly reported = new Set<ZmodemSignal>();

  constructor(maxTail = 64 * 1024) {
    this.maxTail = Math.max(256, maxTail);
    this.decoder = new TextDecoder("utf-8", { fatal: false });
  }

  /** 喂入一段解码前的原始字节，返回本次新产生的信号（可能为空）。 */
  feed(bytes: Uint8Array): ZmodemSignal[] {
    if (bytes.length === 0) return [];
    this.tail += this.decoder.decode(bytes, { stream: true });
    const out: ZmodemSignal[] = [];

    // 1) rz：服务端执行 rz，期待客户端发送文件（ZmodemSend）。
    if (!this.reported.has("rz") && hasCommandToken(this.tail, "rz")) {
      this.reported.add("rz");
      out.push("rz");
    }

    // 2) sz：先见 `sz <file>` 命令，再见到 ZRQINIT 头 `**B` + 十六进制（ZmodemReceive）。
    if (!this.seenSz && hasCommandToken(this.tail, "sz")) this.seenSz = true;
    if (!this.reported.has("sz") && this.seenSz && hasZmodemHeader(this.tail)) {
      this.reported.add("sz");
      out.push("sz");
    }

    // 3) trzsz：trz / tsz 命令，配合 RS(\x1e) 分隔或 TS 前缀标记。
    if (!this.seenTrz && hasCommandToken(this.tail, "trz")) this.seenTrz = true;
    if (!this.seenTsz && hasCommandToken(this.tail, "tsz")) this.seenTsz = true;
    const hasMarker = this.tail.includes("\x1e") || hasTsPrefix(this.tail);
    if (
      !this.reported.has("trz") &&
      this.seenTrz &&
      (hasMarker || hasCommandToken(this.tail, "trz"))
    ) {
      this.reported.add("trz");
      out.push("trz");
    }
    if (
      !this.reported.has("tsz") &&
      this.seenTsz &&
      (hasMarker || hasCommandToken(this.tail, "tsz"))
    ) {
      this.reported.add("tsz");
      out.push("tsz");
    }

    // 裁剪滚动缓冲：信号已确认，历史字节不再需要。
    if (this.tail.length > this.maxTail) {
      this.tail = this.tail.slice(this.tail.length - this.maxTail);
    }
    return out;
  }

  /** 清空所有状态（会话重连 / 重建时使用）。 */
  reset(): void {
    this.tail = "";
    // 丢弃 TextDecoder 内部残留的半个字符状态。
    this.decoder.decode(new Uint8Array(0), { stream: false });
    this.seenSz = false;
    this.seenTrz = false;
    this.seenTsz = false;
    this.reported.clear();
  }
}

/** 词边界：空白（含 \r / \n）、trzsz 的 RS(\x1e)，以及数据首尾。 */
function isBoundary(ch: string | undefined): boolean {
  if (ch === undefined) return true; // 数据首尾视为边界（兼容跨分片命令）
  return /\s/.test(ch) || ch === "\x1e";
}

/** token 是否作为独立命令词出现：前后都是边界。 */
function hasCommandToken(haystack: string, token: string): boolean {
  let from = 0;
  for (;;) {
    const i = haystack.indexOf(token, from);
    if (i < 0) return false;
    const before = i === 0 ? undefined : haystack[i - 1];
    const afterIdx = i + token.length;
    const after = afterIdx >= haystack.length ? undefined : haystack[afterIdx];
    if (isBoundary(before) && isBoundary(after)) return true;
    from = i + 1;
  }
}

/** ZMODEM 头：`**B` 后跟至少 4 个十六进制字符（ZRQINIT 帧等）。 */
function hasZmodemHeader(haystack: string): boolean {
  return /\*\*B[0-9a-fA-F]{4,}/.test(haystack);
}

/** TS 前缀（trzsz 特有标记，要求出现在词首）。 */
function hasTsPrefix(haystack: string): boolean {
  let from = 0;
  for (;;) {
    const i = haystack.indexOf("TS", from);
    if (i < 0) return false;
    if (isBoundary(i === 0 ? undefined : haystack[i - 1])) return true;
    from = i + 1;
  }
}

/** 检测到的信号 → 面向用户的友好提示文案（明确说明不是完整传输）。 */
export function zmodemToastText(signal: ZmodemSignal): string {
  const kind = signal === "rz" || signal === "sz" ? "Zmodem" : "trzsz";
  return (
    `检测到 ${kind} 传输（${signal}；rz/sz/trz/tsz），请在弹出的对话框中选择本地文件` +
    `（注意：当前 WebView 无法直接调起系统文件对话框，传输需依赖外部终端工具）。` +
    `传文件可改用左侧文件面板的 SFTP 上传/下载或压缩传输。`
  );
}
