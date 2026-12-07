// 图形帧二进制协议（与 app/src/gfx_hub.rs 的 40 字节包头一一对应）。
//
// 前端从 Tauri Channel 收到的是 ArrayBuffer：前 40 字节是定长头，随后是紧排
// RGBA 像素。这里只做零拷贝解析（Uint8Array 视图），不做任何像素复制。

/** 包头长度（字节）。 */
export const GFX_HEADER_LEN = 40;
/** 魔数 "JGF1" 的小端 u32 读法。 */
export const GFX_MAGIC = 0x3146474a;
/** 包类型：矩形 RGBA。 */
export const GFX_KIND_RECT_RGBA = 0;
/** 像素格式：紧凑 RGBA8。 */
export const GFX_FORMAT_RGBA8 = 0;
/** 标志位：全量刷新。 */
export const GFX_FLAG_FULL_REFRESH = 0x0001;

export interface GfxFrameHeader {
  /** 会话 id（与 Workspace 的 sid 对齐）。 */
  sid: number;
  /** 每会话单调递增的序号（丢帧合并时会跳号）。 */
  seq: number;
  left: number;
  top: number;
  width: number;
  height: number;
  /** 完整帧缓冲尺寸（画布尺寸以它为准）。 */
  fbWidth: number;
  fbHeight: number;
  /** 行距（字节）；紧凑行 = width * 4。 */
  stride: number;
  format: number;
  flags: number;
  /**
   * Unix 毫秒的低 32 位；0 = 未启用延迟诊断。
   * 延迟用 `(Date.now() - atMsLo) >>> 0` 还原（模 2^32，49.7 天内精确）。
   */
  atMsLo: number;
}

export interface GfxBinaryFrame {
  header: GfxFrameHeader;
  /** 紧排 RGBA 像素（指向原始 ArrayBuffer 的零拷贝视图）。 */
  pixels: Uint8Array;
}

/**
 * 解析一个二进制帧包；协议不符（魔数/版本/尺寸不一致）时返回 null。
 *
 * 调用方应丢弃非法包并请求一次全帧，绝不能把长度不对的数据传给
 * `texSubImage2D`/`putImageData`（会抛错或画出花屏）。
 */
export function parseGfxFrame(buf: ArrayBuffer): GfxBinaryFrame | null {
  if (buf.byteLength < GFX_HEADER_LEN) return null;
  const view = new DataView(buf);
  if (view.getUint32(0, true) !== GFX_MAGIC) return null;
  if (view.getUint16(4, true) !== 1) return null; // 版本
  if (view.getUint16(6, true) !== GFX_KIND_RECT_RGBA) return null;
  const header: GfxFrameHeader = {
    sid: view.getUint32(8, true),
    seq: view.getUint32(12, true),
    left: view.getUint16(16, true),
    top: view.getUint16(18, true),
    width: view.getUint16(20, true),
    height: view.getUint16(22, true),
    fbWidth: view.getUint16(24, true),
    fbHeight: view.getUint16(26, true),
    stride: view.getUint32(28, true),
    format: view.getUint16(32, true),
    flags: view.getUint16(34, true),
    atMsLo: view.getUint32(36, true),
  };
  if (header.format !== GFX_FORMAT_RGBA8) return null;
  if (header.stride !== header.width * 4) return null;
  const payload = buf.byteLength - GFX_HEADER_LEN;
  if (payload !== header.width * header.height * 4) return null;
  return { header, pixels: new Uint8Array(buf, GFX_HEADER_LEN, payload) };
}

// ─── 上屏：WebGL1 默认，Canvas2D 兜底 ────────────────────────────────────

/** 待绘制队列上限：rAF 被节流（窗口最小化 / 被遮挡）时帧仍会到达，队列必须封顶。 */
export const MAX_QUEUED_RECTS = 256;

/**
 * 队列超限时该丢弃多少条最旧矩形（保留最新一半）。
 * 纯逻辑，Node 测试覆盖；返回 0 表示未超限。
 */
export function overflowDropCount(len: number, max = MAX_QUEUED_RECTS): number {
  if (max <= 0 || len < max) return 0;
  return len - Math.floor(max / 2);
}

interface QueuedRect {
  header: GfxFrameHeader;
  pixels: Uint8Array;
}

const VERTEX_SHADER = `
attribute vec2 a_pos;
attribute vec2 a_uv;
varying vec2 v_uv;
void main() {
  gl_Position = vec4(a_pos, 0.0, 1.0);
  v_uv = a_uv;
}`;

const FRAGMENT_SHADER = `
precision mediump float;
varying vec2 v_uv;
uniform sampler2D u_tex;
void main() {
  gl_FragColor = texture2D(u_tex, v_uv);
}`;

function compileShader(
  gl: WebGLRenderingContext,
  kind: number,
  source: string,
): WebGLShader | null {
  const sh = gl.createShader(kind);
  if (!sh) return null;
  gl.shaderSource(sh, source);
  gl.compileShader(sh);
  if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) {
    gl.deleteShader(sh);
    return null;
  }
  return sh;
}

export interface GfxSurfaceOptions {
  /** 帧缓冲尺寸变化后回调（重新计算 CSS 缩放；点击坐标换算依赖画布尺寸）。 */
  onResize?: () => void;
  /** 上下文丢失恢复/需要重建纹理时回调（请求一次完整画面）。 */
  onNeedsFullFrame?: () => void;
  /** 每次 rAF 合批绘制完成：items = 本批矩形数，ms = 上传/绘制耗时。 */
  onFlush?: (items: number, ms: number) => void;
}

/**
 * 图形上屏面：持有画布上下文、帧缓冲纹理与待绘制矩形队列。
 *
 * - 优先 WebGL1/2：整帧纹理 + 脏矩形 `texSubImage2D`，GPU 合成；
 * - WebGL 不可用时退回 Canvas2D `putImageData`；
 * - 同一动画帧内的多个矩形在 `requestAnimationFrame` 里合并成一次上传/绘制；
 * - 队列永不清空未画内容：`pending_repaint` 的最终一致性由“全部矩形按序入队”保证。
 */
export class GfxSurface {
  private canvas: HTMLCanvasElement;
  private options: GfxSurfaceOptions;
  private gl: WebGLRenderingContext | null = null;
  private ctx2d: CanvasRenderingContext2D | null = null;
  private program: WebGLProgram | null = null;
  private quad: WebGLBuffer | null = null;
  private tex: WebGLTexture | null = null;
  private aPos = -1;
  private aUv = -1;
  private fbW = 0;
  private fbH = 0;
  private queue: QueuedRect[] = [];
  private raf = 0;
  private disposed = false;
  /** 溢出后已请求过全量刷新，等下一轮 flush 再允许请求（避免每帧重复请求）。 */
  private requestedFull = false;
  /** 帧率上限（0 = 不限制）；超限时保留队列到下一个动画帧。 */
  private fps = 30;
  private lastFlush = 0;
  /** 2D 兜底时按矩形尺寸缓存 ImageData，避免每帧分配。 */
  private imageCache: ImageData | null = null;

  constructor(canvas: HTMLCanvasElement, options: GfxSurfaceOptions = {}) {
    this.canvas = canvas;
    this.options = options;
    // WebGL 与 2D 上下文互斥：先试 WebGL，失败再退 2D（顺序不能反）。
    this.initGl();
    if (!this.gl) this.ctx2d = canvas.getContext("2d");
    if (this.gl) {
      canvas.addEventListener("webglcontextlost", this.handleContextLost);
      canvas.addEventListener("webglcontextrestored", this.handleContextRestored);
    }
  }

  /** 当前是否走 WebGL（诊断/测试用）。 */
  get isWebGl(): boolean {
    return this.gl !== null;
  }

  /** 更新帧率上限（0 或负数 = 不限制）。只影响上屏节奏，不丢任何矩形。 */
  setFps(fps: number) {
    this.fps = Number.isFinite(fps) && fps > 0 ? fps : 0;
  }

  private initGl() {
    // 排障回滚：localStorage 设 gfxRenderer=canvas2d 时跳过 WebGL（画面异常时用）。
    let force2d = false;
    try {
      force2d =
        globalThis.localStorage?.getItem("jokershell.gfxRenderer") === "canvas2d";
    } catch {
      // 隐私模式可能禁用 localStorage：按默认继续用 WebGL。
    }
    if (force2d) return;
    const gl =
      (this.canvas.getContext("webgl2", {
        antialias: false,
        alpha: false,
        depth: false,
        stencil: false,
        preserveDrawingBuffer: false,
      }) as WebGLRenderingContext | null) ??
      (this.canvas.getContext("webgl", {
        antialias: false,
        alpha: false,
        depth: false,
        stencil: false,
        preserveDrawingBuffer: false,
      }) as WebGLRenderingContext | null);
    if (!gl) return;
    const vs = compileShader(gl, gl.VERTEX_SHADER, VERTEX_SHADER);
    const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAGMENT_SHADER);
    const program = gl.createProgram();
    if (!vs || !fs || !program) return;
    gl.attachShader(program, vs);
    gl.attachShader(program, fs);
    gl.linkProgram(program);
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) return;
    const quad = gl.createBuffer();
    if (!quad) return;
    gl.bindBuffer(gl.ARRAY_BUFFER, quad);
    // 两个三角形（TRIANGLE_STRIP）：位置 + 纹理坐标。
    // 纹理坐标在 V 方向翻转：帧数据是 top-down，WebGL 纹理原点在左下。
    // 不能用 UNPACK_FLIP_Y_WEBGL 做局部更新（它只翻转子矩形，会错位）。
    gl.bufferData(
      gl.ARRAY_BUFFER,
      new Float32Array([
        -1, -1, 0, 1, 1, -1, 1, 1, -1, 1, 0, 0, 1, 1, 1, 0,
      ]),
      gl.STATIC_DRAW,
    );
    gl.bindBuffer(gl.ARRAY_BUFFER, null);
    gl.disable(gl.BLEND);
    gl.disable(gl.DEPTH_TEST);
    gl.disable(gl.CULL_FACE);
    this.gl = gl;
    this.program = program;
    this.quad = quad;
    this.aPos = gl.getAttribLocation(program, "a_pos");
    this.aUv = gl.getAttribLocation(program, "a_uv");
  }

  private handleContextLost = (e: Event) => {
    // 必须 preventDefault，否则浏览器不会尝试恢复上下文。
    e.preventDefault();
    this.tex = null;
    this.program = null;
    this.quad = null;
  };

  private handleContextRestored = () => {
    this.gl = null;
    this.fbW = 0;
    this.fbH = 0;
    this.initGl();
    // 纹理已丢：请求一次完整画面重新填充。
    this.options.onNeedsFullFrame?.();
  };

  /** 入队一个矩形；同一动画帧内的多个矩形合并绘制。 */
  draw(header: GfxFrameHeader, raw: Uint8Array) {
    if (this.disposed) return;
    // 帧缓冲尺寸变化：旧尺寸下的排队内容坐标已失效，全部丢弃并重建目标。
    if (header.fbWidth !== this.fbW || header.fbHeight !== this.fbH) {
      this.fbW = header.fbWidth;
      this.fbH = header.fbHeight;
      this.queue = [];
      this.canvas.width = this.fbW;
      this.canvas.height = this.fbH;
      this.imageCache = null;
      if (this.gl) {
        this.gl.viewport(0, 0, this.fbW, this.fbH);
        // 尺寸变化必须重建纹理存储（旧纹理显式删除，不等 GC）。
        if (this.tex) {
          this.gl.deleteTexture(this.tex);
          this.tex = null;
        }
      }
      // 帧缓冲尺寸变化后重新计算显示缩放（点击坐标换算依赖画布尺寸）。
      this.options.onResize?.();
    }
    // full_refresh：清空未画队列，避免旧内容盖在新画面之上。
    if (header.flags & GFX_FLAG_FULL_REFRESH) {
      this.queue = [];
      this.clearPending();
    }
    // 非紧凑行（仅旧 JSON 路径可能出现）：先按行裁剪，WebGL1 没有 UNPACK_ROW_LENGTH。
    let pixels = raw;
    if (header.stride !== header.width * 4) {
      const rowBytes = header.width * 4;
      const packed = new Uint8Array(rowBytes * header.height);
      for (let row = 0; row < header.height; row++) {
        const src = row * header.stride;
        packed.set(raw.subarray(src, src + rowBytes), row * rowBytes);
      }
      pixels = packed;
    }
    // 队列超限（rAF 被节流时帧仍在到达）：丢弃最旧的矩形、保留最新画面，
    // 并请求一次全量刷新补齐丢失区域；不封顶会随网络速率无限涨内存。
    const drop = overflowDropCount(this.queue.length);
    if (drop > 0) {
      this.queue.splice(0, drop);
      if (!this.requestedFull) {
        this.requestedFull = true;
        this.options.onNeedsFullFrame?.();
      }
    }
    this.queue.push({ header, pixels });
    this.schedule();
  }

  private clearPending() {
    if (this.gl) {
      const gl = this.gl;
      // 纹理在 flush 时按需重建；这里只需标记，全帧矩形会覆盖整个表面。
      gl.clearColor(0, 0, 0, 1);
      gl.clear(gl.COLOR_BUFFER_BIT);
    } else if (this.ctx2d) {
      this.ctx2d.clearRect(0, 0, this.canvas.width, this.canvas.height);
    }
  }

  private flush() {
    if (this.disposed || this.queue.length === 0) return;
    // 帧率上限：未到间隔时保留队列并预约下一动画帧，绝不丢矩形。
    const now = performance.now();
    if (this.fps > 0 && now - this.lastFlush < 1000 / this.fps) {
      this.schedule();
      return;
    }
    this.lastFlush = now;
    const items = this.queue;
    this.queue = [];
    const started = performance.now();
    if (this.gl) this.flushGl(items);
    else this.flush2d(items);
    // 本轮已画完：下次再溢出时允许重新请求全量刷新。
    this.requestedFull = false;
    this.options.onFlush?.(items.length, performance.now() - started);
  }

  private schedule() {
    if (this.raf) return;
    this.raf = requestAnimationFrame(() => {
      this.raf = 0;
      this.flush();
    });
  }

  private ensureTexture(gl: WebGLRenderingContext) {
    if (this.tex) return;
    // 尺寸未就绪（首帧前/异常包）时不要分配 0 尺寸纹理。
    if (this.fbW === 0 || this.fbH === 0) return;
    const tex = gl.createTexture();
    if (!tex) return;
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    // 分配整帧存储（不透明黑），之后只用 texSubImage2D 局部更新。
    gl.texImage2D(
      gl.TEXTURE_2D,
      0,
      gl.RGBA,
      this.fbW,
      this.fbH,
      0,
      gl.RGBA,
      gl.UNSIGNED_BYTE,
      null,
    );
    this.tex = tex;
  }

  private flushGl(items: QueuedRect[]) {
    const gl = this.gl;
    if (!gl || !this.program || !this.quad) return;
    this.ensureTexture(gl);
    if (!this.tex) return;
    gl.bindTexture(gl.TEXTURE_2D, this.tex);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 4);
    gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);
    gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, false);
    for (const { header: h, pixels } of items) {
      // 紧凑行（stride == width*4）与 WebGL1 默认的 UNPACK_ROW_LENGTH=0 一致。
      gl.texSubImage2D(
        gl.TEXTURE_2D,
        0,
        h.left,
        h.top,
        h.width,
        h.height,
        gl.RGBA,
        gl.UNSIGNED_BYTE,
        pixels,
      );
    }
    gl.useProgram(this.program);
    gl.bindBuffer(gl.ARRAY_BUFFER, this.quad);
    gl.enableVertexAttribArray(this.aPos);
    gl.vertexAttribPointer(this.aPos, 2, gl.FLOAT, false, 16, 0);
    gl.enableVertexAttribArray(this.aUv);
    gl.vertexAttribPointer(this.aUv, 2, gl.FLOAT, false, 16, 8);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }

  private flush2d(items: QueuedRect[]) {
    const ctx = this.ctx2d;
    if (!ctx) return;
    for (const { header: h, pixels } of items) {
      let img = this.imageCache;
      if (!img || img.width !== h.width || img.height !== h.height) {
        img = ctx.createImageData(h.width, h.height);
        this.imageCache = img;
      }
      // pixels 是紧凑 RGBA：直接整块拷贝（同长度，无逐字节循环）。
      img.data.set(pixels);
      ctx.putImageData(img, h.left, h.top);
    }
  }

  dispose() {
    this.disposed = true;
    if (this.raf) cancelAnimationFrame(this.raf);
    this.raf = 0;
    this.queue = [];
    if (this.gl) {
      this.canvas.removeEventListener("webglcontextlost", this.handleContextLost);
      this.canvas.removeEventListener("webglcontextrestored", this.handleContextRestored);
      if (this.tex) this.gl.deleteTexture(this.tex);
      if (this.program) this.gl.deleteProgram(this.program);
      if (this.quad) this.gl.deleteBuffer(this.quad);
    }
    this.tex = null;
    this.program = null;
    this.quad = null;
    this.gl = null;
    this.ctx2d = null;
  }
}
