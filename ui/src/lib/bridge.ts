// Tauri 桥：桌面模式走 invoke/listen；浏览器预览模式用 mock（便于 UI 迭代截图）。

import { parseGfxFrame, type GfxBinaryFrame } from "./gfx";
import type { TransferTaskView } from "./transfer";

export interface Profile {
  id: string;
  name: string;
  protocol: string;
  address: string;
  username: string;
  fav: boolean;
  recent: boolean;
  /** 最近一次成功建立连接的时间（Unix ms）；从未使用为 0 / 缺省。 */
  lastUsed?: number;
  domain: string;
  authMethod: string;
  extraKeys: number;
  privacy: boolean;
  /** 本连接是否强制开启服务端登录清理（登录即清，优先于全局设置）。 */
  loginCleanup?: boolean;
  /** 主机操作系统 kind（后端 DTO 用 #[serde(rename="osKind")] 显式命名）。 */
  osKind: string;
  /** 自定义分组名；null = 未分组。内置「全部/收藏/最近」由前端单独处理。 */
  group: string | null;
  /** SSH 兼容老服务器（启用 SHA1 KEX / CBC / 3DES 等旧算法）。默认 false。 */
  legacyAlgorithms?: boolean;
  /** RDP NT hash：连接前自动经 SMB/MS-RRP 启用受限管理员。旧配置缺省 false。 */
  autoEnableRestrictedAdmin?: boolean;
  /** SSH agent 身份筛选（allowed fingerprints）；空/缺省 = 全部身份。 */
  agentAllowedFingerprints?: string[];
  /** RDP 连接级分辨率覆盖（extra）；null/缺省 = 跟随全局设置。 */
  rdpResolution?: string | null;
  /** RDP 连接级帧率上限覆盖（extra）；null/缺省 = 跟随全局设置。 */
  rdpFps?: number | null;
  /** SMB 是否启用 WMI 终端（默认 false，仅显示居中文件页面）。 */
  smbWmi?: boolean;
  // ── 编辑表单回显用的选项摘要（不含任何秘密）──
  /** VNC 是否启用「用户名 + 密码」认证。 */
  vncUsernameAuth?: boolean;
  /** SSH 登录后初始化命令。 */
  initCommands?: string[];
  /** SSH 客户端标识（隐私）。 */
  clientBanner?: string;
  /** RDP 色彩深度位数（8/16/24/32）。 */
  colorDepth?: number;
  /** FTP 显式 TLS。 */
  ftps?: boolean;
  /** FTPS 是否信任非法证书。 */
  ftpsAcceptInvalidCerts?: boolean;
  /** VNC TLS 证书策略。 */
  vncTlsPolicy?: string;
  /** 代理摘要（不含口令）；口令留空 = 保留原口令。 */
  proxy?: { kind: "socks5" | "http"; host: string; port: number; username: string } | null;
  /** 已保存的跳板机级数：表单不回填秘密，留空默认保持不变。 */
  jumpHostCount?: number;
  /** 串口参数回显（仅串口连接）。 */
  serial?: SerialConfig | null;
  /** SMB 已选共享名（空 = 连接时自动选择）。 */
  smbShare?: string;
}

export interface PrivateKeyInput {
  content: string;
  passphrase: string;
  /** OpenSSH 用户证书（-cert.pub 全文，可选）。留空则退化为裸公钥认证。 */
  certificate?: string;
}

/**
 * SSH 跳板机认证方式。Rust `JumpAuth` 是 externally tagged 枚举，序列化外形为：
 *   - 单元变体 Agent            → 字符串 "Agent"
 *   - 新类型变体 Password(String) → { Password: "..." }
 *   - 结构体变体 PrivateKey{..}   → { PrivateKey: { content, passphrase } }
 *   - 新类型变体 Ref(String)      → { Ref: "..." }
 * 切勿写成 { kind: "Agent" } 或小写键，否则后端 serde 反序列化失败。
 */
export type JumpAuthInput =
  | "Agent"
  | { Password: string }
  | { PrivateKey: { content: string; passphrase?: string | null } }
  | { Ref: string };

/** 跳板机候选项：已保存的 SSH 连接摘要（list_jump_candidates 返回）。 */
export interface JumpCandidate {
  id: string;
  name: string;
  address: string;
  username: string;
}

/** 单级 SSH 跳板机（NewConnection.jumpHosts 的元素，camelCase 契约）。 */
export interface JumpHostInput {
  host: string;
  port: number;
  username: string;
  auth: JumpAuthInput;
  /**
   * 引用已有 SSH 连接的 profile id（可选）。选中时 app 层会用被引连接的
   * host/port/username/credential_ref 展开本跳板，忽略上面的手填字段与 auth。
   */
  profileRef?: string;
  /** 跳板机自身的代理（可选）。ProxyKind 同为 Rust 枚举：Socks5 / Http。 */
  proxy?: null | {
    kind: "Socks5" | "Http";
    host: string;
    port: number;
    username?: string | null;
    password?: string | null;
  };
}

export interface NewConnection {
  name: string;
  kind: number; // 0 SSH 1 RDP 2 VNC 3 Telnet 4 FTP/FTPS 5 SMB
  host: string;
  port: string;
  username: string;
  password: string;
  domain: string;
  vncUsernameAuth: boolean;
  authMethod: number; // SSH: 0 auto 1 password 2 privatekey 3 agent；RDP: 1 password 2 NT hash
  keys: PrivateKeyInput[];
  proxy: null | {
    kind: "socks5" | "http";
    host: string;
    port: string;
    username: string;
    password: string;
  };
  initCommands: string[];
  clientBanner: string;
  /** 隐私登录（SSH）：关闭远端 shell 历史、忽略自定义标识并随机化指纹；审计来源脱敏。 */
  privacyMode: boolean;
  /** SSH：本连接强制开启服务端登录清理（登录即清），优先于全局「会话结束清理」。 */
  loginCleanup?: boolean;
  colorDepth: number; // RDP: 8/16/24/32
  /** RDP NT hash：连接前自动经 SMB/MS-RRP 启用受限管理员（直接修改目标注册表）。 */
  autoEnableRestrictedAdmin?: boolean;
  /** FTP: 显式 TLS（AUTH TLS + PBSZ 0 + PROT P），即 FTPS。 */
  ftps: boolean;
  /** FTPS: 显式信任非法/自签证书；默认 false（严格校验）。 */
  ftpsAcceptInvalidCerts: boolean;
  /** 自定义分组名（可选；空串/null = 不分组）。 */
  group?: string | null;
  /** SSH 兼容老服务器（启用 SHA1 KEX / CBC / 3DES 等旧算法）。默认 false，仅老服务器需要。 */
  legacyAlgorithms?: boolean;
  /** SSH 跳板机链，按顺序 client → jumpHosts[0] → … → 目标；仅 kind===0 有意义。 */
  jumpHosts?: JumpHostInput[];
  /** 显式清除已保存的跳板机链（编辑时跳板秘密不回填，空列表默认保持不变）。 */
  clearJumpHosts?: boolean;
  /** VNC TLS 证书策略："acceptAny"（默认，兼容自签）/ "systemRoots"（系统根 + 主机名校验）。 */
  vncTlsPolicy?: string;
  /** SSH agent 身份筛选（逗号分隔的指纹）；空 = 全部身份。 */
  agentAllowedFingerprints?: string;
  /** RDP 连接级分辨率覆盖；空串/缺省 = 跟随全局设置。 */
  rdpResolution?: string;
  /** RDP 连接级帧率上限覆盖；null/缺省 = 跟随全局设置。 */
  rdpFps?: number | null;
  /** SMB 是否启用 WMI 终端（默认 false）。 */
  smbWmi?: boolean;
  /** 串口参数（kind===6）：随连接保存，便于以后从连接列表重连。 */
  serial?: SerialConfig;
  /** SMB 共享名（可选；空 = 自动选择）。 */
  smbShare?: string;
}

/** 本机 ssh-agent 中的一个身份（不含私钥）。 */
export interface AgentIdentity {
  fingerprint: string;
  comment: string;
  algorithm: string;
  /** OpenSSH 证书身份（认证时发送完整证书）。 */
  certificate: boolean;
}

/** FTP 列目录返回的单条记录（后端 FtpEntryDto）。 */
export type FtpEntryItem = {
  name: string;
  isDir: boolean;
  size: number;
  path: string;
  permissions: string | null;
  modified: string | null;
  linkTarget: string | null;
};

/** FTP 列目录结果：cwd 为命令执行后的真实当前目录。 */
export type FtpListing = {
  cwd: string;
  entries: FtpEntryItem[];
};

/** FTP 单文件续传结果（上传 mode: full/append/rest/complete；下载 mode: resume/full）。 */
export type FtpTransferOutcome = {
  /** 实际续传起点（0 = 全量）。 */
  resumedFrom: number;
  /** 下载时服务器拒绝 REST、已回退全量。 */
  restFallback: boolean;
  /** 本次实际传输字节数。 */
  bytes: number;
  mode: string;
};

/** FTP 目录递归传输汇总。 */
export type FtpTreeReport = {
  files: number;
  directories: number;
  bytes: number;
  /** 跳过的符号链接（不跟随）。 */
  skippedLinks: number;
  /** 跳过的其它条目（特殊文件、非法名字）。 */
  skippedOther: number;
  /** 续传时 REST 不可用、回退全量的文件数。 */
  restFallbacks: number;
};

/** 本地路径元信息（不读内容）。 */
export type LocalPathInfo = {
  exists: boolean;
  isDir: boolean;
  size: number;
};

/** SMB 流式下载结果（文件 / 目录递归累计）。 */
export type SmbDownloadResult = {
  files: number;
  bytes: number;
  /** 目录下载时跳过的目录链接数（不跟随，避免循环）。 */
  skipped: number;
};

/** 拆出标签时传给新窗口的会话展示信息（主窗口与拆分窗口共用）。 */
export interface DetachedSessionInfo {
  sid: number;
  profileId: string;
  proto: string;
  name: string;
  user: string;
  addr: string;
  osKind?: string;
  /** 标签 id（拆窗/快照恢复时保留，缺失时兼容旧后端）。 */
  tabId?: number;
  /** SMB 是否启用 WMI 终端（拆窗/快照恢复时保留，缺失时兼容旧后端）。 */
  smbWmi?: boolean;
}

export interface Metrics {
  sysHost: string;
  sysOs: string;
  sysKernel?: string;
  sysUptime: string;
  cpuPct: number;
  cpuText: string;
  cpuCores?: string[];
  cpuCoreCount?: number;
  memRatio: number;
  memText: string;
  memUsed?: string;
  memCached?: string;
  memFree?: string;
  diskRatio: number;
  diskText: string;
  diskRead?: string;
  diskWrite?: string;
  diskFs?: string;
  netUp: string;
  netDown: string;
  netUpTotal?: string;
  netDownTotal?: string;
  timezone?: string;
}

export interface GfxFrame {
  sid: number;
  left: number;
  top: number;
  width: number;
  height: number;
  stride: number;
  fbWidth: number;
  fbHeight: number;
  data: string; // base64 RGBA
}

export interface SessionInfo {
  sid: number;
  profileId: string;
  proto: string;
  name: string;
  user: string;
  addr: string;
  /** 后端标签 id：原地重连时 sid 不变，但标签 id 是会话与标签的稳定关联。 */
  tabId?: number;
  /** 后端探测到的 OS kind；首次连接尚未探测到时为空（前端显示「待识别」）。 */
  osKind?: string;
  /** SMB 会话是否开启了 WMI 终端选项。 */
  smbWmi?: boolean;
}

// ─── 设置 / MCP / 传输 ──────────────────────────────────────────────────

/** 后端 AiSettings.provider.type 支持的供应商协议。 */
export type AiProviderType = "OpenAI" | "Anthropic" | "Ollama" | "Echo";

/** AI 允许执行的动作；{callTool} 为后续细粒度工具授权预留。 */
export type AiAction =
  | "readTerminal"
  | "writeTerminal"
  | "listSessions"
  | "fileList"
  | "fileRead"
  | { callTool: string };

export interface AiAccessPolicy {
  allowedHosts: string[];
  allowedActions: string[];
  requireConfirmForWrite: boolean;
}

export interface AiSettings {
  enabled: boolean;
  baseUrl: string;
  apiKey: string;
  model: string;
  systemPrompt: string;
  /** 提示词预设 ID（ops / security / script / windows / concise / ""）。 */
  promptPreset?: string;
  /** 思考/推理强度（off / low / medium / high）。 */
  thinkingEffort?: "off" | "low" | "medium" | "high";
  /** 新增供应商协议配置（旧字段 baseUrl/apiKey/model/systemPrompt 保留兼容）。 */
  provider?: { type: string; [k: string]: any };
  accessPolicy?: AiAccessPolicy;
  /** 自动工具调用（function calling）：默认关闭（与后端一致；开启后写操作仍需审批）。 */
  autoTools?: { enabled: boolean; maxRounds: number; maxCalls: number };
}

/** 串口连接配置（后端 connect_serial 使用；字段名按 camelCase 契约）。 */
export interface SerialConfig {
  /** 连接名称（后端 DTO 回显时给出）；连接参数本身不需要。 */
  name?: string;
  port: string;
  baudRate: number;
  dataBits: number;
  /** 1 / 1.5 / 2 */
  stopBits: number;
  parity: "none" | "even" | "odd";
  flowControl: "none" | "software" | "hardware";
}

export interface McpServerConfig {
  id: string;
  name: string;
  command: string;
  args: string[];
  /** 启动子进程的环境变量；后端默认 {}，UI 编辑器以 KEY=VALUE 行维护。 */
  env?: Record<string, string>;
  enabled: boolean;
  autoStart: boolean;
  /** 额外资源访问范围（主机 / 工具黑白名单 / 风险上限）；undefined = 不额外限制。 */
  scope?: {
    allowedHosts: string[];
    allowedTools: string[];
    deniedTools: string[];
    /** ReadOnly | Write | Dangerous（与后端 ToolRisk 枚举一致）。 */
    maxRisk: string;
  };
}

export interface TerminalSettings {
  fontSize: number;
  scrollback: number;
  theme: string;
  /** CSS 字体栈；空串 = 前端默认等宽栈（含中文字体 fallback）。 */
  fontFamily?: string;
  /** 行高倍数（xterm lineHeight）。 */
  lineHeight?: number;
  /** 光标样式（xterm cursorStyle）：block / bar / underline。 */
  cursorStyle?: "block" | "bar" | "underline";
  /** 粘贴包含换行的多行命令前是否提示确认（默认 true；false 时静默直接粘贴）。 */
  confirmMultilinePaste?: boolean;
}

/** 测试连接入参（覆盖全部协议）。 */
export interface TestConnectionInput {
  kind: number;
  profileId?: string;
  host: string;
  port: number;
  username?: string;
  password?: string;
  authMethod?: string;
  keyPath?: string;
  keyContent?: string;
  passphrase?: string;
  domain?: string;
  smbShare?: string;
  vncUsernameAuth?: boolean;
  vncTlsPolicy?: string;
  legacyAlgorithms?: boolean;
  /** SSH 代理（表单当前值；编辑时空密码沿用已保存代理密码）。 */
  proxy?: NewConnection["proxy"];
  /** 表单明确关闭代理时不复用已保存代理。 */
  disableProxy?: boolean;
  /** SSH 跳板机链（表单当前值；测试尚未保存的跳板配置）。 */
  jumpHosts?: JumpHostInput[];
  /** 编辑时明确清除已保存跳板机链。 */
  clearJumpHosts?: boolean;
  ftps?: boolean;
  ftpsAcceptInvalidCerts?: boolean;
  serialPort?: string;
}

/** 测试连接返回结果。 */
export interface TestConnectionResult {
  ok: boolean;
  latencyMs: number;
  message: string;
  logs: string[];
}

/** 在线更新检查结果（由后端请求 GitHub Releases API 返回）。 */
export interface UpdateCheckResult {
  currentVersion: string;
  latestVersion: string;
  hasUpdate: boolean;
  releaseNotes: string;
  publishedAt: string;
  releaseUrl: string;
  assetName: string | null;
  assetUrl: string | null;
  assetSize: number;
  checksumsUrl: string | null;
  /** "installed"（安装版，支持在线更新）| "portable"（免安装版） */
  installMode: "installed" | "portable" | string;
  canAutoUpdate: boolean;
  repo: string;
}

/** 更新包下载与校验进度事件（事件名：update:progress）。 */
export interface UpdateProgressEvent {
  phase: "downloading" | "verifying" | "ready" | "error";
  downloaded: number;
  total: number;
  percent: number;
  message: string;
}

/** RDP 共享目录（驱动器重定向）：默认关闭 + 只读。 */
export interface RdpShareSettings {
  /** 是否建立 rdpdr 驱动器重定向通道（默认关闭）。 */
  enabled: boolean;
  /** 共享根目录；空串 = 应用数据目录下的 rdp-share。 */
  directory: string;
  /** 只读（默认）或读写；读写对远端完全可写，切换需再次确认。 */
  readOnly: boolean;
}

/** 图形会话规格：分辨率档位 + 帧率上限 + 解码偏好（默认 1600×900@30/auto）。 */
export interface GraphicsSettings {
  /** "1280x720" | "1600x900" | "1920x1080" | "window"（跟随窗口）。 */
  resolution: string;
  /** 帧率上限（30 / 60）。 */
  fps: number;
  /** 视频解码偏好："auto" | "gpu" | "cpu"；旧后端缺失时按 auto。 */
  decode?: string;
  /** RDP 共享目录（驱动器重定向）；旧后端缺失时按关闭 + 只读。 */
  rdpShare?: RdpShareSettings;
}

export interface LoggingSettings {
  enabled: boolean;
  transferLog: boolean;
  commandLog: boolean;
}

/** 会话结束清理（仅客户端本机侧；不涉及目标服务器日志）。 */
export interface CleanupSettings {
  /** 总开关：会话断开时按本设置清理该会话的本机痕迹。 */
  enabled: boolean;
  /** 删除该会话写入的全局审计日志行（commands.log / transfers.log）。 */
  purgeAudit: boolean;
  /** 服务端自动清理：SSH 会话关闭时自动擦除目标侧本次登录记录（默认开启）。 */
  server: boolean;
}

export interface AppSettings {
  ai: AiSettings;
  mcpServers: McpServerConfig[];
  terminal: TerminalSettings;
  logging: LoggingSettings;
  cleanup: CleanupSettings;
  /** 界面强调色预设 id（前端内置，默认 joker）。 */
  accent: string;
  /** 界面背景配色预设 id（前端内置，默认 joker；后端字段未上线时可选兜底）。 */
  background?: string;
  /** 界面缩放百分比（90/100/110/125…）；旧后端缺失时按 100。 */
  uiScale?: number;
  /** 界面字号 px（11–16）；旧后端缺失时按 13。 */
  uiFontSize?: number;
  /** MCP 服务端授权的连接标签/分组范围（生成 `--mcp-allow tag:<名称>`）。 */
  mcpAllowedTags?: string[];
  /** MCP 服务端授权的 IP / 主机 / 连接别名范围（生成 `--mcp-allow host:<值>`）。 */
  mcpAllowedHosts?: string[];
  /** 内置 MCP HTTP 服务配置（复用当前 GUI 进程，强制 Bearer Auth）。 */
  mcpHttp?: McpHttpSettings;
  /** 全局界面密度：comfortable（默认）/ compact。旧后端缺失时按 comfortable。 */
  uiDensity?: "comfortable" | "compact";
  /** 图形会话规格（分辨率 / 帧率）；旧后端缺失时按 1600×900@30。 */
  graphics?: GraphicsSettings;
}

/** known_hosts 导入的一条冲突（同主机已有不同指纹）。 */
export interface KnownHostsConflict {
  host: string;
  /** 导入行声明的算法（仅当行内带 keytype 时可知）。 */
  algorithm: string | null;
  /** 本次要导入的指纹。 */
  incoming: string;
  /** 已信任的指纹列表。 */
  existing: string[];
}

/** known_hosts 导入结果（后端 KnownHostsImportDto）。 */
export interface KnownHostsImportResult {
  imported: number;
  skipped: number;
  conflicts: number;
  invalid: number;
  conflictDetails: KnownHostsConflict[];
}

/** 凭证保险库状态（keyring 不可用时的主口令加密兜底）。 */
export interface VaultStatus {
  /** keyring=系统密钥环 / vault=主口令保险库 / unavailable=后端不可用 */
  mode: "keyring" | "vault" | "unavailable";
  initialized: boolean;
  /** 凭证引擎就绪（内存 DK 已加载或本地 vault.key 有效）；日常连接/增删改不依赖此字段 */
  unlocked: boolean;
}

/** 会话录像状态（后端 get_session_recording 返回的 JSON）。 */
export interface RecordingStatus {
  enabled: boolean;
  active: boolean;
  path: string;
  bytes: number;
}

export interface McpToolInfo {
  name: string;
  description: string;
}

/** MCP 服务端（本程序作为 server）的工具与授权信息。 */
export interface McpServerTool {
  name: string;
  description: string;
  /** ReadOnly | Write | Dangerous */
  risk: string;
}

export interface McpHttpSettings {
  enabled: boolean;
  host: string;
  port: number;
  grantLevel: "read" | "write" | "dangerous";
  allowLocalFs: boolean;
}

export interface McpHttpStatus {
  running: boolean;
  enabled: boolean;
  host: string;
  port: number;
  bindAddr: string;
  url: string;
  hasToken: boolean;
  tokenMask: string;
  lastError?: string | null;
  grantLevel: "read" | "write" | "dangerous";
  allowLocalFs: boolean;
  allowedTags: string[];
  allowedHosts: string[];
  authRequiresVaultPassphrase: boolean;
}

export interface McpHttpApplyResult {
  status: McpHttpStatus;
  newlyGeneratedToken?: string | null;
}

export interface McpServerInfo {
  /** 真实 current_exe() 绝对路径。 */
  exePath: string;
  version: string;
  /** 当前只有 stdio。 */
  transport: string;
  runningAsServer: boolean;
  /** stdio 传输是否做 token 鉴权（恒为 false，诚实展示）。 */
  stdioAuth: boolean;
  authNote: string;
  tools: McpServerTool[];
  grants: { grantedRisks: string[]; grantedTools: string[]; grantedScopes?: string[] };
  allowFlags: string[];
  auditLogPath: string;
}

export interface McpStatus {
  id: string;
  serverInfo: string | null;
}

export interface McpToolCallResult {
  server: string;
  tool: string;
  decision: string;
  output: string;
}

const isTauri =
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

async function tauriInvoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke<T>(cmd, args);
}

function b64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

export { b64ToBytes, isTauri };

// ─── 自定义分组工具（前端与 mock 共用，统一 localStorage key 与规范化规则）───

/** 分组名规范化：trim；空串/null → null（清除分组）；最长 40 字符。 */
export function normalizeGroup(raw: string | null | undefined): string | null {
  if (raw == null) return null;
  const t = raw.trim();
  if (!t) return null;
  return t.slice(0, 40);
}

const LOCAL_GROUPS_KEY = "jokershell.groups";

/** 读取本地保存的自定义分组名（含尚无连接的空分组，后端无法持久化的那部分）。 */
export function readLocalGroups(): string[] {
  try {
    if (typeof localStorage === "undefined") return [];
    const raw = localStorage.getItem(LOCAL_GROUPS_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (x): x is string => typeof x === "string" && normalizeGroup(x) === x,
    );
  } catch {
    return [];
  }
}

/** 持久化本地自定义分组名；不可用时静默降级（分组仍保留在内存 state）。 */
export function writeLocalGroups(groups: string[]): void {
  try {
    if (typeof localStorage === "undefined") return;
    const normalized = Array.from(
      new Set(groups.map(normalizeGroup).filter((g): g is string => !!g)),
    );
    localStorage.setItem(LOCAL_GROUPS_KEY, JSON.stringify(normalized));
  } catch {
    // 隐私模式 / 配额不足时忽略。
  }
}

// ─── 命令 ───────────────────────────────────────────────────────────────

/** 后端所有命令的 sid 参数都是 Rust String，前端必须显式转字符串，
 *  否则 Tauri 反序列化 JSON number → String 失败，命令静默被拒绝。 */
const sidStr = (sid: number): string => String(sid);

// requestId → 发起列目录的会话。file:entries 事件本身不带 sid，
// 前端据此把结果归属到正确会话（切标签后不会把 A 的目录显示成 B 的）。
const dirRequestSessions = new Map<number, number>();

// 远端文件/文本剪贴板刚写回本机剪贴板时的去重标记：剪贴板轮询据此抑制回声，
// 避免把刚收到的远端文件或文本又当作“本地复制”宣告回远端（覆盖远端剪贴板）。
let remoteFileClipboardAt = 0;
let remoteFileClipboardKey = "";
let remoteTextClipboardAt = 0;
let remoteTextClipboardValue = "";

const RDP_DROP_DIR_RE = /[\\/](?:rdp-drop|jokershell-rdp-drop)[\\/]drop-/i;

/** 记录一次远端文件写回本机剪贴板（由 rdp:files 事件调用）。 */
export function markRemoteFileClipboard(files?: string[]): void {
  remoteFileClipboardAt = Date.now();
  if (files && files.length > 0) {
    remoteFileClipboardKey = files.join("\n");
  }
}

/** 远端文件是否刚刚写回（默认 3 秒抑制窗口）。 */
export function remoteFileClipboardRecent(ms = 3000): boolean {
  return Date.now() - remoteFileClipboardAt < ms;
}

/** 判断本机剪贴板里的文件列表是否来自远端刚落盘的文件（避免轮询回声）。 */
export function isRemoteFileClipboard(files: string[], ms = 3000): boolean {
  if (files.length === 0) return false;
  if (Date.now() - remoteFileClipboardAt < ms) return true;
  if (remoteFileClipboardKey && files.join("\n") === remoteFileClipboardKey) return true;
  return files.every((p) => RDP_DROP_DIR_RE.test(p));
}

/** 记录一次远端文本写回本机剪贴板（由 rdp:clipboard 事件调用）。 */
export function markRemoteTextClipboard(text: string): void {
  remoteTextClipboardAt = Date.now();
  remoteTextClipboardValue = text;
}

/** 判断本机剪贴板文本是否就是刚从远端写回的文本（避免轮询回声）。 */
export function isRemoteTextClipboard(text: string, ms = 5000): boolean {
  if (!text) return false;
  return text === remoteTextClipboardValue && Date.now() - remoteTextClipboardAt < ms;
}

/** 查询某个 requestId 属于哪个会话（未知时返回 undefined）。 */
export function dirRequestSession(requestId: number | undefined): number | undefined {
  return requestId == null ? undefined : dirRequestSessions.get(requestId);
}

/** 记录归属并限制 Map 大小，避免长期运行后无限增长。 */
function rememberDirRequest(requestId: number, sid: number): void {
  dirRequestSessions.set(requestId, sid);
  if (dirRequestSessions.size > 512) {
    const oldest = dirRequestSessions.keys().next().value;
    if (oldest !== undefined) dirRequestSessions.delete(oldest);
  }
}

export type LocalFileItem = { name: string; isDir: boolean; size: number; path?: string };
export type FileContent = { content: string; binary: boolean; size: number };
export type ArchiveEntry = {
  path: string;
  name: string;
  isDir: boolean;
  size: number;
  compressedSize: number;
  isArchive: boolean;
};
export type FileInspectResult = {
  kind: "text" | "image" | "archive" | "hex";
  size: number;
  mime: string;
  editable: boolean;
  content: string;
  dataUrl: string | null;
  archiveFormat: string | null;
  entries: ArchiveEntry[];
  truncated: boolean;
};

/** 浏览器预览模式下内置编辑器的内存文件系统。 */
const mockFiles: Record<string, string> = {};

// ─── MCP scope 兼容层 ───────────────────────────────────────────────────
// 后端 McpServerConfig 是 camelCase，但其内部的 jsh_mcp::McpResourceScope
// 目前仍是蛇形字段。读取时统一成前端的 camelCase，保存时同时发送两种拼写：
// serde 会忽略未知字段，因此后端改用 camelCase 后同样工作。

function pickStringArray(raw: Record<string, unknown>, camel: string, snake: string): string[] {
  const v = raw[camel] ?? raw[snake];
  return Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : [];
}

function normalizeMcpScope(raw: unknown): McpServerConfig["scope"] {
  if (!raw || typeof raw !== "object") return undefined;
  const r = raw as Record<string, unknown>;
  const maxRisk = r.maxRisk ?? r.max_risk;
  return {
    allowedHosts: pickStringArray(r, "allowedHosts", "allowed_hosts"),
    allowedTools: pickStringArray(r, "allowedTools", "allowed_tools"),
    deniedTools: pickStringArray(r, "deniedTools", "denied_tools"),
    maxRisk: typeof maxRisk === "string" ? maxRisk : "Dangerous",
  };
}

function normalizeSettings(raw: AppSettings): AppSettings {
  return {
    ...raw,
    // 旧后端可能没有 uiScale / 终端字体字段：补默认值，避免 xterm 收到 undefined。
    uiScale: raw.uiScale ?? 100,
    uiFontSize: raw.uiFontSize ?? 13,
    uiDensity: raw.uiDensity === "compact" ? "compact" : "comfortable",
    // 与 currentSettings() 的字段集保持一致，避免设置弹框的同步比较因缺键永远不相等。
    mcpAllowedTags: raw.mcpAllowedTags ?? [],
    mcpAllowedHosts: raw.mcpAllowedHosts ?? [],
    mcpHttp: {
      enabled: raw.mcpHttp?.enabled ?? false,
      host: raw.mcpHttp?.host || "127.0.0.1",
      port: raw.mcpHttp?.port ?? 18923,
      grantLevel:
        raw.mcpHttp?.grantLevel === "write" || raw.mcpHttp?.grantLevel === "dangerous"
          ? raw.mcpHttp.grantLevel
          : "read",
      allowLocalFs: raw.mcpHttp?.allowLocalFs ?? false,
    },
    // 旧后端没有自动工具调用设置：默认关闭（与后端一致）。
    ai: {
      ...raw.ai,
      autoTools: raw.ai?.autoTools ?? { enabled: false, maxRounds: 8, maxCalls: 16 },
    },
    // 旧后端没有图形规格：默认 1600×900@30（与后端一致）。
    graphics: {
      resolution: raw.graphics?.resolution || "1600x900",
      fps: raw.graphics?.fps ?? 30,
      decode: raw.graphics?.decode || "auto",
      // 共享目录安全默认：关闭 + 只读。
      rdpShare: {
        enabled: raw.graphics?.rdpShare?.enabled ?? false,
        directory: raw.graphics?.rdpShare?.directory ?? "",
        readOnly: raw.graphics?.rdpShare?.readOnly ?? true,
      },
    },
    terminal: {
      fontSize: raw.terminal?.fontSize ?? 13,
      scrollback: raw.terminal?.scrollback ?? 5000,
      theme: raw.terminal?.theme || "joker-dark",
      fontFamily: raw.terminal?.fontFamily ?? "",
      lineHeight: raw.terminal?.lineHeight ?? 1.25,
      cursorStyle: raw.terminal?.cursorStyle ?? "block",
      confirmMultilinePaste: raw.terminal?.confirmMultilinePaste ?? true,
    },
    // 旧后端可能没有 cleanup 字段：默认关闭清理（purgeAudit 默认 true 与后端一致）。
    cleanup: {
      enabled: raw.cleanup?.enabled ?? false,
      purgeAudit: raw.cleanup?.purgeAudit ?? true,
      // 旧后端没有 server 字段：与后端字段级默认一致，视为开启。
      server: raw.cleanup?.server ?? true,
    },
    mcpServers: (raw.mcpServers ?? []).map((s) => {
      const scope = normalizeMcpScope(s.scope);
      return {
        ...s,
        env: { ...(s.env ?? {}) },
        ...(scope ? { scope } : { scope: undefined }),
      };
    }),
  };
}

function settingsForBackend(settings: AppSettings): AppSettings {
  return {
    ...settings,
    mcpServers: (settings.mcpServers ?? []).map((s) => {
      if (!s.scope) return s;
      return {
        ...s,
        scope: {
          ...s.scope,
          // 兼容后端当前的蛇形 serde 命名；camelCase 字段保留给未来版本。
          allowed_hosts: s.scope.allowedHosts,
          allowed_tools: s.scope.allowedTools,
          denied_tools: s.scope.deniedTools,
          max_risk: s.scope.maxRisk,
        },
      } as McpServerConfig;
    }),
  };
}

// ─── 会话缓存（替代不存在的 list_sessions IPC）─────────────────────────

const sessionCache = new Map<number, SessionInfo>();
let sessionCacheHooked = false;

function cacheSessionEvent(name: string, payload: any): void {
  if (name === "session:ready" && payload && typeof payload.sid === "number") {
    sessionCache.set(payload.sid, { ...payload } as SessionInfo);
  } else if (name === "session:closed" || name === "session:disconnected") {
    const sid = typeof payload === "number" ? payload : payload?.sid;
    if (typeof sid === "number") sessionCache.delete(sid);
  } else if (name === "session:snapshot") {
    const list = payload?.sessions;
    if (!Array.isArray(list)) return;
    const next = new Map<number, SessionInfo>();
    for (const item of list) {
      if (!item || typeof item.sid !== "number") continue;
      // 快照可能只有 sid/proto；用 undefined 之外的字段补齐，不覆盖已缓存的详细信息。
      const patch = Object.fromEntries(
        Object.entries(item).filter(([, v]) => v !== undefined),
      );
      next.set(item.sid, {
        sid: item.sid,
        profileId: "",
        proto: "",
        name: `会话 ${item.sid}`,
        user: "",
        addr: "",
        ...(sessionCache.get(item.sid) ?? {}),
        ...patch,
      } as SessionInfo);
    }
    sessionCache.clear();
    for (const [sid, info] of next) sessionCache.set(sid, info);
  }
}

/** 首次订阅事件时顺带挂上缓存监听，确保 resync 时缓存已就绪。 */
function hookSessionCache(): void {
  if (!isTauri || sessionCacheHooked) return;
  sessionCacheHooked = true;
  void (async () => {
    try {
      const { listen } = await import("@tauri-apps/api/event");
      await Promise.all([
        listen("session:ready", (e) => cacheSessionEvent("session:ready", e.payload)),
        listen("session:closed", (e) => cacheSessionEvent("session:closed", e.payload)),
        listen("session:snapshot", (e) => cacheSessionEvent("session:snapshot", e.payload)),
      ]);
    } catch {
      // 事件订阅失败时缓存保持为空；listSessions 仍返回空数组，不会抛 IPC 错误。
      // 不重置 hooked，避免部分监听成功后重复注册。
    }
  })();
}

export const api = {
  listProfiles(): Promise<Profile[]> {
    if (!isTauri) return mock.listProfiles();
    return tauriInvoke("list_profiles");
  },
  /** 可作跳板机的已保存 SSH 连接列表（按名称/地址/用户名展示）。 */
  listJumpCandidates(): Promise<JumpCandidate[]> {
    if (!isTauri) return mock.listJumpCandidates();
    return tauriInvoke("list_jump_candidates");
  },
  createProfile(conn: NewConnection): Promise<Profile> {
    if (!isTauri) return mock.createProfile(conn);
    return tauriInvoke("create_profile", { conn });
  },
  /**
   * 编辑连接：只传表单字段与 id。密码/私钥留空时后端保留原凭证（不会回传前端）。
   * 返回的 Profile id 与原 id 相同。
   */
  updateProfile(id: string, conn: NewConnection): Promise<Profile> {
    if (!isTauri) return mock.updateProfile(id, conn);
    return tauriInvoke("update_profile", { id, conn });
  },
  /** 给连接设置/清除自定义分组；group 为 null 或空串表示清除。 */
  setProfileGroup(id: string, group: string | null): Promise<Profile> {
    if (!isTauri) return mock.setProfileGroup(id, group);
    return tauriInvoke("set_profile_group", { id, group: normalizeGroup(group) });
  },
  /** 后端只返回「已关联连接」的自定义分组；空分组由前端 localStorage 合并。 */
  listGroups(): Promise<string[]> {
    if (!isTauri) return mock.listGroups();
    return tauriInvoke("list_groups");
  },
  deleteProfile(id: string): Promise<void> {
    if (!isTauri) return mock.deleteProfile(id);
    return tauriInvoke("delete_profile", { id });
  },
  /**
   * 复制连接：后端克隆 profile 与凭证（保险库内复制，前端不接触明文），
   * 新 id、名称加「副本」。group 省略/为 null 时沿用原分组；传空串表示不分组。
   */
  duplicateProfile(id: string, group?: string | null): Promise<Profile> {
    if (!isTauri) return mock.duplicateProfile(id, group ?? null);
    return tauriInvoke("duplicate_profile", {
      id,
      // null/缺省 = 沿用原分组；空串 = 显式复制到「未分组」（后端按清除处理）。
      group: group == null ? null : group === "" ? "" : normalizeGroup(group),
    });
  },
  /** 退出应用：关闭全部窗口（含拆分窗口）并结束进程。 */
  quitApp(): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("quit_app");
  },
  hideToTray(): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("hide_to_tray");
  },
  toggleFav(id: string): Promise<boolean> {
    if (!isTauri) return mock.toggleFav(id);
    return tauriInvoke("toggle_fav", { id });
  },
  connect(id: string): Promise<void> {
    if (!isTauri) return mock.connect(id);
    return tauriInvoke("connect", { id });
  },
  /** 会话真正 ready 后记录最近使用时间；失败不影响连接本身。 */
  markProfileUsed(id: string): Promise<number> {
    if (!id) return Promise.resolve(0);
    if (!isTauri) return mock.markProfileUsed(id);
    return tauriInvoke("mark_profile_used", { id });
  },
  /**
   * 会话快照：后端没有 list_sessions 命令，桌面模式返回由
   * session:ready / session:closed / session:snapshot 维护的本地缓存。
   * App.tsx 的 Lagged resync 同时以 session:snapshot 事件为准，二者互补。
   * @deprecated 新代码请直接订阅 session:snapshot / session:ready 事件。
   */
  async listSessions(): Promise<SessionInfo[]> {
    if (!isTauri) return mock.listSessions();
    return Array.from(sessionCache.values()).map((s) => ({ ...s }));
  },
  /** 切换标签时同步后端「当前活动会话」（AI/MCP 省略 sid 时的默认目标）。 */
  async setActiveSession(sid: number | null): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("set_active_session", {
      sid: sid == null ? null : sidStr(sid),
    });
  },
  closeSession(sid: number): Promise<void> {
    if (!isTauri) return mock.closeSession(sid);
    return tauriInvoke("close_session", { sid: sidStr(sid) }).then(() => {
      sessionCache.delete(sid);
    });
  },
  /**
   * 原地重连：复用同一 sid 重开会话，标签 / 终端缓冲 / 分屏引用都不失效。
   * profileId 与 tabId 只在后端旧会话已不存在时使用（失败后的重试）。
   */
  reconnectSession(sid: number, profileId: string, tabId: number): Promise<void> {
    if (!isTauri) return mock.reconnectSession(sid);
    return tauriInvoke("reconnect_session", {
      sid: sidStr(sid),
      profileId,
      tabId: String(tabId),
    }).then(() => undefined);
  },
  terminalInput(sid: number, data: string): Promise<void> {
    if (!isTauri) return mock.terminalInput(sid, data);
    return tauriInvoke("terminal_input", { sid: sidStr(sid), data });
  },
  resizeTerminal(sid: number, cols: number, rows: number): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("resize_terminal", { sid: sidStr(sid), cols, rows });
  },
  /** 监控面板采集开关：仅面板打开时采集，关闭即停止远端 /proc 轮询。 */
  setMetricsWatch(sid: number, active: boolean): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("set_metrics_watch", { sid: sidStr(sid), active });
  },
  /** 会话录像：默认关闭，开启后按会话写二进制流到用户数据目录 sessions/。 */
  async setSessionRecording(enabled: boolean): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("set_session_recording", { enabled });
  },
  async getSessionRecordingEnabled(): Promise<boolean> {
    if (!isTauri) return false;
    return tauriInvoke("get_session_recording_enabled");
  },
  async getSessionRecording(sid: number): Promise<RecordingStatus> {
    if (!isTauri) return { enabled: false, active: false, path: "", bytes: 0 };
    const raw = await tauriInvoke<string>("get_session_recording", { sid: sidStr(sid) });
    try {
      return JSON.parse(raw) as RecordingStatus;
    } catch {
      return { enabled: false, active: false, path: "", bytes: 0 };
    }
  },
  /**
   * SSH keyboard-interactive 一次性 OTP（多因素认证第二个提示用）。
   * 后端存为进程级变量 JSH_SSH_OTP，KI 分支读取后立即清除；设置后本次连接使用，用完即清。
   * 传空串可主动清除（避免未被 KI 消费时残留）。
   */
  async setSshOtp(otp: string): Promise<void> {
    if (!isTauri) return; // 浏览器预览模式无真实 SSH 握手，静默忽略
    return tauriInvoke("set_ssh_otp", { otp });
  },
  /** SSH agent forwarding：默认关闭，需本机存在 ssh-agent 才真正可用。 */
  async setAgentForwarding(enabled: boolean): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("set_agent_forwarding", { enabled });
  },
  async getAgentForwarding(): Promise<boolean> {
    if (!isTauri) return false;
    return tauriInvoke("get_agent_forwarding");
  },
  /** 列出本机 ssh-agent 身份（指纹/注释/算法），供 SSH Agent 认证多选筛选。 */
  async listAgentIdentities(): Promise<AgentIdentity[]> {
    if (!isTauri) return [];
    return tauriInvoke("list_agent_identities");
  },
  /** 凭证保险库：仅在系统 keyring 不可用时启用。 */
  async vaultStatus(): Promise<VaultStatus> {
    if (!isTauri) return { mode: "keyring", initialized: false, unlocked: false };
    return tauriInvoke("vault_status");
  },
  async vaultInitialize(passphrase: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("vault_initialize", { passphrase });
  },
  async vaultUnlock(passphrase: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("vault_unlock", { passphrase });
  },
  async vaultLock(): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("vault_lock");
  },
  async vaultChangePassphrase(oldPassphrase: string, newPassphrase: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("vault_change_passphrase", { oldPassphrase, newPassphrase });
  },
  /** 导出凭证：必须重新输入主口令验证；返回 JSON 文本由前端保存为文件。 */
  async vaultExport(passphrase: string): Promise<string> {
    if (!isTauri) return "";
    return tauriInvoke("vault_export", { passphrase });
  },
  /** 列目录；返回后端分配的 requestId，file:entries 事件会携带同一 id 用于关联。 */
  async listDir(sid: number, path: string): Promise<number> {
    const requestId = isTauri
      ? await tauriInvoke<number>("list_dir", { sid: sidStr(sid), path })
      : await mock.listDir(sid, path);
    // 事件到达前先登记归属；file:entries 处理方按 requestId 反查会话。
    rememberDirRequest(requestId, sid);
    return requestId;
  },
  /** SMB 文件面板：列目录（返回共享与条目）。 */
  async smbListDir(sid: number, path: string): Promise<{
    share: string;
    path: string;
    shares: string[];
    entries: { name: string; path: string; isDir: boolean; size: number }[];
  }> {
    return tauriInvoke("smb_list_dir", { sid: sidStr(sid), path });
  },
  /** SMB：新建目录。 */
  async smbMkdir(sid: number, path: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("smb_mkdir", { sid: sidStr(sid), path });
  },
  /** SMB：重命名 / 同共享内移动。 */
  async smbRename(sid: number, from: string, to: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("smb_rename", { sid: sidStr(sid), from, to });
  },
  /** SMB：删除文件 / 空目录 / 目录（递归，后端执行）。 */
  async smbRemove(sid: number, path: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("smb_remove", { sid: sidStr(sid), path });
  },
  /** SMB：单文件流式下载到本地路径（分块读 → 分块写，不整文件入内存）。 */
  async smbDownloadFile(
    sid: number,
    remotePath: string,
    localPath: string,
  ): Promise<SmbDownloadResult> {
    if (!isTauri) return { files: 0, bytes: 0, skipped: 0 };
    return tauriInvoke("smb_download_file", {
      sid: sidStr(sid),
      remotePath,
      localPath,
    });
  },
  /** SMB：目录递归下载到本地目录（逐文件流式写盘）。 */
  async smbDownloadDir(
    sid: number,
    remotePath: string,
    localDir: string,
  ): Promise<SmbDownloadResult> {
    if (!isTauri) return { files: 0, bytes: 0, skipped: 0 };
    return tauriInvoke("smb_download_dir", {
      sid: sidStr(sid),
      remotePath,
      localDir,
    });
  },
  /** SMB：单文件上传到远端路径。 */
  async smbUploadFile(
    sid: number,
    localPath: string,
    remotePath: string,
  ): Promise<SmbDownloadResult> {
    if (!isTauri) return { files: 0, bytes: 0, skipped: 0 };
    return tauriInvoke("smb_upload_file", {
      sid: sidStr(sid),
      localPath,
      remotePath,
    });
  },
  /** SMB：本地目录递归上传到远端父目录。 */
  async smbUploadDir(
    sid: number,
    localDir: string,
    remoteParent: string,
  ): Promise<SmbDownloadResult> {
    if (!isTauri) return { files: 0, bytes: 0, skipped: 0 };
    return tauriInvoke("smb_upload_dir", {
      sid: sidStr(sid),
      localDir,
      remoteParent,
    });
  },
  /** SMB 服务端修改：查询 RDP 受限管理员开关（只读目标注册表，不写入）。 */
  smbRestrictedAdminStatus(sid: number): Promise<{ status: string; label: string }> {
    return tauriInvoke("smb_restricted_admin_status", { sid: sidStr(sid) });
  },
  /** SMB 服务端修改：直接写目标注册表启用受限管理员（DisableRestrictedAdmin=0，回读验证）。 */
  smbEnableRestrictedAdmin(sid: number): Promise<{
    before: string;
    beforeLabel: string;
    after: string;
    afterLabel: string;
    changed: boolean;
  }> {
    return tauriInvoke("smb_enable_restricted_admin", { sid: sidStr(sid) });
  },
  /** SSH 服务端修改：只读查询目标登录审计面（uid/sudo/pam_lastlog/auditd 规则）。 */
  sshServerAuditStatus(sid: number): Promise<{
    uid: number | null;
    username: string;
    sudo: boolean;
    pamSshdPresent: boolean;
    lastlogLines: string[];
    lastlogActive: boolean;
    auditctl: boolean;
    auditRules: string[];
    auditExcludeSelf: boolean;
  }> {
    return tauriInvoke("ssh_server_audit_status", { sid: sidStr(sid) });
  },
  /** SSH 服务端修改：执行动作（disable_lastlog / audit_exclude_self / restore），回读验证。 */
  sshServerModify(sid: number, action: string): Promise<string> {
    return tauriInvoke("ssh_server_modify", { sid: sidStr(sid), action });
  },
  probeSftp(sid: number): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("probe_sftp", { sid: sidStr(sid) });
  },
  sendInput(
    sid: number,
    event: Record<string, unknown>,
    target: string,
  ): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("send_input", { sid: sidStr(sid), event, target });
  },
  /** 把会话标签拆出到独立窗口（会话保持连接，主窗口移除标签）。 */
  detachSession(info: DetachedSessionInfo): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("detach_session", { info });
  },
  /** 请求重发完整画面（拆分窗口重新挂载后恢复显示）。 */
  requestFullFrame(sid: number): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("request_full_frame", { sid: sidStr(sid) });
  },
  /**
   * 上报图形画布尺寸（CSS 像素）。仅「跟随窗口」分辨率会改变会话规格；
   * 返回非空表示规格已变化，调用方应随后调用 resizeSessionDisplay。
   * 传 sid 时按该连接的会话规格（连接级覆盖优先）计算。
   */
  setGfxViewport(
    width: number,
    height: number,
    sid?: number,
  ): Promise<{ width: number; height: number; fps: number } | null> {
    if (!isTauri) return Promise.resolve(null);
    return tauriInvoke("set_gfx_viewport", {
      width,
      height,
      sid: sid == null ? null : sidStr(sid),
    });
  },
  /** 某个会话的有效图形规格（连接级分辨率/帧率覆盖优先，否则全局）。 */
  gfxSessionSpec(
    sid: number,
  ): Promise<{ width: number; height: number; fps: number }> {
    if (!isTauri) return Promise.resolve({ width: 1600, height: 900, fps: 30 });
    return tauriInvoke("gfx_session_spec", { sid: sidStr(sid) });
  },
  /** 动态调整 RDP 桌面分辨率（DisplayControl；服务器不支持时静默保持原尺寸）。 */
  resizeSessionDisplay(
    sid: number,
    width: number,
    height: number,
  ): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("resize_session_display", {
      sid: sidStr(sid),
      width,
      height,
    });
  },
  /** 读取终端网格文本（拆分窗口移动标签时恢复历史画面）。 */
  terminalText(sid: number): Promise<string> {
    if (!isTauri) return Promise.resolve("");
    return tauriInvoke("terminal_text", { sid: sidStr(sid) });
  },
  /**
   * RDP 本地 → 远端剪贴板：复用 send_input 的 Clipboard 变体。
   * 后端在会话循环里缓存文本并宣告 CF_UNICODETEXT，远端 Ctrl+V 时延迟渲染。
   */
  sendRdpClipboard(sid: number, text: string): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("send_input", {
      sid: sidStr(sid),
      event: { Clipboard: text },
      target: "rdp",
    });
  },
  /** 读取本机剪贴板文件列表（Windows CF_HDROP）；无文件返回空数组。 */
  clipboardReadFiles(): Promise<string[]> {
    if (!isTauri) return Promise.resolve([]);
    return tauriInvoke("clipboard_read_files");
  },
  /** 把文件列表写入本机剪贴板；返回实际写入数量。 */
  clipboardWriteFiles(paths: string[]): Promise<number> {
    if (!isTauri) return Promise.resolve(0);
    return tauriInvoke("clipboard_write_files", { paths });
  },
  /** 读取本机剪贴板文本；无文本返回 null。 */
  clipboardReadText(): Promise<string | null> {
    if (!isTauri) return Promise.resolve(null);
    return tauriInvoke("clipboard_read_text");
  },
  /** 写入本机剪贴板文本（Rust 侧，窗口失焦时也能写）。 */
  clipboardWriteText(text: string): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("clipboard_write_text", { text });
  },
  /**
   * RDP 画布拖入：把本机路径（含目录，递归且不跟随链接）展开成文件列表。
   * 后端有深度/数量上限；不存在的路径与链接本身被跳过。
   */
  rdpExpandPaths(paths: string[]): Promise<string[]> {
    if (!isTauri) return Promise.resolve(paths);
    return tauriInvoke("rdp_share_expand_paths", { paths });
  },
  /**
   * RDP 画布拖入：校验顶层路径并保留目录本身（不压平），由 CLIPRDR 按目录树传输。
   */
  rdpValidateDropPaths(paths: string[]): Promise<string[]> {
    if (!isTauri) return Promise.resolve(paths);
    return tauriInvoke("rdp_validate_drop_paths", { paths });
  },
  /**
   * 发起系统原生文件拖出（Windows OLE DoDragDrop），把本地文件/目录拖出到外部资源管理器或桌面。
   */
  clipboardStartFileDrag(paths: string[], onlyIfButtonDown = false): Promise<boolean> {
    if (!isTauri) return Promise.resolve(false);
    return tauriInvoke("clipboard_start_file_drag", {
      paths,
      onlyIfButtonDown,
    });
  },
  aiPrompt(
    text: string,
    sid?: number | null,
    images?: { mimeType: string; base64: string }[],
  ): Promise<void> {
    if (!isTauri) return mock.aiPrompt(text);
    return tauriInvoke("ai_prompt", {
      text,
      sid: sid == null ? null : sidStr(sid),
      images: images && images.length > 0 ? images : null,
    });
  },
  /** 对 AI 工具调用确认卡片作答（allow=false 即拒绝，拒绝结果会回填给模型）。 */
  aiConfirmTool(requestId: number, callId: string, allow: boolean): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("ai_confirm_tool", { requestId, callId, allow });
  },
  /** 取消自动工具调用（含在途工具与待确认）；sid 为空取消全部。返回取消的请求数。 */
  aiCancel(sid?: number | null): Promise<number> {
    if (!isTauri) return Promise.resolve(0);
    return tauriInvoke("ai_cancel", { sid: sid == null ? null : sidStr(sid) });
  },
  /** 测试连接可达性与协议握手（不保存配置、不打开标签）。 */
  testConnection(input: TestConnectionInput): Promise<TestConnectionResult> {
    if (!isTauri) {
      return Promise.resolve({
        ok: true,
        latencyMs: 12,
        message: "浏览器预览模拟认证成功（12 ms）",
        logs: [
          "[+   0ms] 开始测试连接…",
          "[+   5ms] TCP 端口连通",
          "[+  12ms] 模拟凭据认证通过",
        ],
      });
    }
    return tauriInvoke("test_connection", { input });
  },
  /** 检查 GitHub Releases 最新版本与更新说明。 */
  checkForUpdate(): Promise<UpdateCheckResult> {
    if (!isTauri) {
      return Promise.resolve({
        currentVersion: "0.1.0",
        latestVersion: "0.1.0",
        hasUpdate: false,
        releaseNotes: "浏览器预览模式不支持在线更新，请在 Tauri 桌面客户端中检查更新。",
        publishedAt: "",
        releaseUrl: "",
        assetName: null,
        assetUrl: null,
        assetSize: 0,
        checksumsUrl: null,
        installMode: "portable",
        canAutoUpdate: false,
        repo: "",
      });
    }
    return tauriInvoke("check_for_update");
  },
  /** 先完整下载更新包到本地临时目录并校验 SHA-256，返回本地安装包路径。 */
  downloadUpdate(
    assetUrl: string,
    assetName: string,
    checksumsUrl?: string | null,
  ): Promise<string> {
    if (!isTauri) return Promise.reject(new Error("浏览器预览不支持下载更新"));
    return tauriInvoke("download_update", {
      assetUrl,
      assetName,
      checksumsUrl: checksumsUrl ?? null,
    });
  },
  /** 启动已完整下载的安装包并退出当前应用以完成更新。 */
  installDownloadedUpdate(filePath: string): Promise<void> {
    if (!isTauri) return Promise.reject(new Error("浏览器预览不支持安装更新"));
    return tauriInvoke("install_downloaded_update", { filePath });
  },
  /** 在系统默认浏览器打开外部链接（如 Release 页面）。 */
  openExternalUrl(url: string): Promise<void> {
    if (!isTauri) {
      window.open(url, "_blank", "noopener,noreferrer");
      return Promise.resolve();
    }
    return tauriInvoke("open_external_url", { url });
  },
  async getSettings(): Promise<AppSettings> {
    if (!isTauri) return normalizeSettings(mock.settings);
    // 后端 scope 内部字段仍为蛇形，读取时统一成前端 camelCase，避免保存时丢失。
    return normalizeSettings(await tauriInvoke<AppSettings>("get_settings"));
  },
  saveSettings(settings: AppSettings): Promise<void> {
    if (!isTauri) {
      mock.settings = settings;
      // 与真实行为一致：广播 settings:changed（终端主题/界面缩放/图形即时生效）
      mock.emit("settings:changed", {
        terminal: settings.terminal,
        uiScale: settings.uiScale,
        uiFontSize: settings.uiFontSize,
        uiDensity: settings.uiDensity,
        graphics: settings.graphics,
        accent: settings.accent,
        background: settings.background,
      });
      return Promise.resolve();
    }
    return tauriInvoke("save_settings", { settings: settingsForBackend(settings) });
  },
  /** 导入 OpenSSH known_hosts（文件路径或粘贴文本）；appendConflicts 需用户确认后传 true。 */
  async importKnownHosts(
    source: { path?: string; text?: string },
    appendConflicts = false,
  ): Promise<KnownHostsImportResult> {
    if (!isTauri) {
      return { imported: 0, skipped: 0, conflicts: 0, invalid: 0, conflictDetails: [] };
    }
    return tauriInvoke("import_known_hosts", {
      path: source.path ?? null,
      text: source.text ?? null,
      appendConflicts,
    });
  },
  async testAi(settings: AppSettings): Promise<string> {
    if (!isTauri) return "浏览器预览模式：无法测试 AI 连接";
    return tauriInvoke("test_ai", { settings });
  },
  async listAiModels(settings: AppSettings): Promise<string[]> {
    if (!isTauri) return ["gpt-4o-mini", "gpt-4o"];
    return tauriInvoke("list_ai_models", { settings });
  },
  /** MCP 服务端对外信息：真实 exe 路径 / 版本 / 工具清单 / 授权策略（stdio 无 token）。 */
  async mcpServerInfo(): Promise<McpServerInfo> {
    if (!isTauri) return mock.mcpServerInfo();
    return tauriInvoke("mcp_server_info");
  },
  /** 读取内置 MCP HTTP 服务实时状态（不含明文 Token）。 */
  async mcpHttpStatus(): Promise<McpHttpStatus> {
    if (!isTauri) {
      return {
        running: false,
        enabled: false,
        host: "127.0.0.1",
        port: 18923,
        bindAddr: "127.0.0.1:18923",
        url: "http://127.0.0.1:18923/mcp",
        hasToken: false,
        tokenMask: "",
        lastError: null,
        grantLevel: "read",
        allowLocalFs: false,
        allowedTags: [],
        allowedHosts: [],
        authRequiresVaultPassphrase: false,
      };
    }
    return tauriInvoke("mcp_http_status");
  },
  /** 实时应用内置 MCP HTTP 配置（立即启停或热更新策略，首次启用返回一次性明文 Token）。 */
  async mcpHttpApply(params: {
    enabled: boolean;
    host: string;
    port: number;
    grantLevel: "read" | "write" | "dangerous";
    allowLocalFs: boolean;
    allowedTags: string[];
    allowedHosts: string[];
  }): Promise<McpHttpApplyResult> {
    if (!isTauri) {
      const status = await this.mcpHttpStatus();
      return { status: { ...status, ...params, running: params.enabled }, newlyGeneratedToken: null };
    }
    return tauriInvoke("mcp_http_apply", params);
  },
  /** 重置内置 MCP HTTP Bearer Token（立即生效并返回一次性明文 Token）。 */
  async mcpHttpRotateToken(): Promise<McpHttpApplyResult> {
    if (!isTauri) {
      const status = await this.mcpHttpStatus();
      return { status, newlyGeneratedToken: "jsh_mcp_mock_token" };
    }
    return tauriInvoke("mcp_http_rotate_token");
  },
  /** 校验保险库主口令后查看历史 MCP Auth Token（keyring 后端无需主口令）。 */
  async mcpHttpRevealToken(passphrase?: string): Promise<string> {
    if (!isTauri) return "jsh_mcp_mock_token";
    return tauriInvoke("mcp_http_reveal_token", { passphrase: passphrase ?? null });
  },
  /** MCP 审计文件末尾若干行（GUI 内查看；MCP 进程写入同一文件）。 */
  async mcpAuditTail(limit = 100): Promise<string[]> {
    if (!isTauri) return [];
    return tauriInvoke("mcp_audit_tail", { limit });
  },
  /** 导出连接为 JSON（后端保证不含明文密码）。 */
  async exportProfiles(): Promise<string> {
    if (!isTauri) return mock.exportProfiles();
    return tauriInvoke("export_profiles");
  },
  /** 导出旧版 WebView 界面偏好迁移文件（仅九项白名单 UI 键，不含凭证）；返回写入字节数。 */
  async exportLegacyUiPreferences(
    entries: Record<string, string>,
    path: string,
  ): Promise<number> {
    if (!isTauri) return mock.exportLegacyUiPreferences(entries, path);
    return tauriInvoke("export_legacy_ui_preferences", { entries, path });
  },
  /** 导入连接：mode=merge 保留现有，replace 先清空；返回导入条数。 */
  async importProfiles(json: string, mode: "merge" | "replace"): Promise<number> {
    if (!isTauri) return mock.importProfiles(json, mode);
    return tauriInvoke("import_profiles", { json, mode });
  },
  /** 工作区（保存的连接管理 / 终端布局）。 */
  async listWorkspaces(): Promise<string[]> {
    if (!isTauri) return mock.listWorkspaces();
    return tauriInvoke("list_workspaces");
  },
  async saveWorkspace(name: string): Promise<void> {
    if (!isTauri) return mock.saveWorkspace(name);
    return tauriInvoke("save_workspace", { name });
  },
  async loadWorkspace(name: string): Promise<void> {
    if (!isTauri) return mock.loadWorkspace(name);
    return tauriInvoke("load_workspace", { name });
  },
  /** 串口：枚举本机可用端口并直连（kind=6）。 */
  async listSerialPorts(): Promise<string[]> {
    if (!isTauri) return mock.listSerialPorts();
    return tauriInvoke("list_serial_ports");
  },
  async connectSerial(config: SerialConfig): Promise<void> {
    if (!isTauri) return mock.connectSerial(config);
    return tauriInvoke("connect_serial", { config });
  },
  async readLocalDir(path: string): Promise<LocalFileItem[]> {
    if (!isTauri) {
      // mock 模式返回示例本地文件（按扩展名分发，便于预览文件类型图标）
      return [
        { name: "Documents", isDir: true, size: 0 },
        { name: "Downloads", isDir: true, size: 0 },
        { name: "Projects", isDir: true, size: 0 },
        { name: "README.md", isDir: false, size: 2048 },
        { name: "photo.png", isDir: false, size: 512 * 1024 },
        { name: "notes.txt", isDir: false, size: 512 },
      ];
    }
    return tauriInvoke("read_local_dir", { path });
  },
  /** 本机用户主目录（Home 按钮以空路径表示主目录，操作目标需要真实路径）。 */
  async localHomeDir(): Promise<string> {
    if (!isTauri) return "";
    return tauriInvoke("local_home_dir");
  },
  /** “此电脑”：Windows 列出所有盘符，其他平台返回根目录。 */
  async listLocalDrives(): Promise<LocalFileItem[]> {
    if (!isTauri) {
      return [
        { name: "C:\\", isDir: true, size: 0, path: "C:\\" },
        { name: "D:\\", isDir: true, size: 0, path: "D:\\" },
      ];
    }
    return tauriInvoke("list_local_drives");
  },
  /** 本机会话文件面板：新建目录。 */
  async localMkdir(path: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("local_mkdir", { path });
  },
  /** 本机会话文件面板：重命名 / 移动（目标已存在时后端拒绝）。 */
  async localRename(from: string, to: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("local_rename", { from, to });
  },
  /** 本机会话文件面板：删除（目录递归；符号链接 / junction 只删自身）。 */
  async localRemove(
    path: string,
  ): Promise<{ files: number; directories: number }> {
    if (!isTauri) return { files: 0, directories: 0 };
    return tauriInvoke("local_remove", { path });
  },
  /** 用系统默认程序打开本地文件/目录（右键菜单备用）。 */
  async openLocalPath(path: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("open_local_path", { path });
  },
  async openLogDir(): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("open_log_dir");
  },
  /** 内置编辑器：读取本地 / 远程文本文件。 */
  async inspectFile(
    kind: "local" | "remote" | "ftp" | "smb",
    sid: number,
    path: string,
    nestedPath: string[] = [],
  ): Promise<FileInspectResult> {
    if (!isTauri) {
      const content = mockFiles[path] ?? `// ${path}\n{"ok": true, "mode": "preview"}\n`;
      return {
        kind: "text",
        size: content.length,
        mime: "text/plain",
        editable: nestedPath.length === 0,
        content,
        dataUrl: null,
        archiveFormat: null,
        entries: [],
        truncated: false,
      };
    }
    return tauriInvoke("inspect_file", {
      kind,
      sid: String(sid),
      path,
      nestedPath,
    });
  },
  async readLocalFile(path: string): Promise<FileContent> {
    if (!isTauri) {
      return { content: mockFiles[path] ?? `// ${path}\n（浏览器预览模式示例内容）\n`, binary: false, size: 128 };
    }
    return tauriInvoke("read_local_file", { path });
  },
  async writeLocalFile(path: string, content: string): Promise<void> {
    if (!isTauri) {
      mockFiles[path] = content;
      return;
    }
    return tauriInvoke("write_local_file", { path, content });
  },
  async readRemoteFile(sid: number, path: string): Promise<FileContent> {
    if (!isTauri) {
      return { content: mockFiles[path] ?? `# ${path}\n（浏览器预览模式示例内容）\n`, binary: false, size: 128 };
    }
    return tauriInvoke("read_remote_file", { sid: sidStr(sid), path });
  },
  async writeRemoteFile(sid: number, path: string, content: string): Promise<void> {
    if (!isTauri) {
      mockFiles[path] = content;
      return;
    }
    return tauriInvoke("write_remote_file", { sid: sidStr(sid), path, content });
  },
  async startUpload(sid: number, remoteDir: string, localPath: string): Promise<string> {
    if (!isTauri) return "mock-transfer";
    return tauriInvoke("start_upload", { sid: sidStr(sid), remoteDir, localPath });
  },
  async startDownload(sid: number, remotePath: string, localPath: string): Promise<string> {
    if (!isTauri) return "mock-transfer";
    return tauriInvoke("start_download", { sid: sidStr(sid), remotePath, localPath });
  },
  // ─── 统一传输中心（SFTP/FTP/SMB/本地共用）────────────────────────────
  /** 全部传输任务（含本会话历史）。 */
  async listTransfers(): Promise<TransferTaskView[]> {
    if (!isTauri) return [];
    return tauriInvoke("list_transfers");
  },
  async pauseTransfer(taskId: number): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("pause_transfer", { taskId });
  },
  async resumeTransfer(taskId: number): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("resume_transfer", { taskId });
  },
  async cancelTransfer(taskId: number): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("cancel_transfer", { taskId });
  },
  async retryTransfer(taskId: number): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("retry_transfer", { taskId });
  },
  /** 清空终态任务（进行中/暂停的保留），返回清除数量。 */
  async clearTransfers(): Promise<number> {
    if (!isTauri) return 0;
    return tauriInvoke("clear_transfers");
  },
  /** 本地文件复制（分块 + 进度，纳入统一传输中心）。 */
  async localCopy(from: string, to: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("local_copy", { from, to });
  },
  async mcpConnect(id: string): Promise<string> {
    if (!isTauri) return "mock-server 1.0";
    return tauriInvoke("mcp_connect", { id });
  },
  async mcpDisconnect(id: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("mcp_disconnect", { id });
  },
  async mcpListTools(id: string): Promise<McpToolInfo[]> {
    if (!isTauri) return [];
    return tauriInvoke("mcp_list_tools", { id });
  },
  async mcpStatus(): Promise<McpStatus[]> {
    if (!isTauri) return [];
    return tauriInvoke("mcp_status");
  },
  /** 手动调用 MCP 工具；写/危险工具由 Rust 侧弹原生确认框，绝不静默执行。 */
  async mcpCallTool(
    server: string,
    tool: string,
    args: Record<string, unknown>,
  ): Promise<McpToolCallResult> {
    if (!isTauri) {
      return {
        server,
        tool,
        decision: "Allowed",
        output: `（浏览器预览模式）模拟调用 ${tool}\n参数：${JSON.stringify(args)}`,
      };
    }
    return tauriInvoke("mcp_call_tool", { server, tool, args });
  },
  async addForward(sid: number, kind: number, listen: string, target: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("add_forward", { sid: sidStr(sid), kind, listen, target });
  },
  async removeForward(sid: number, forwardId: number): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("remove_forward", { sid: sidStr(sid), forwardId });
  },
  async listForwards(
    sid: number,
  ): Promise<{ id: number; kind: string; desc: string }[]> {
    if (!isTauri) return [];
    return tauriInvoke("list_forwards", { sid: sidStr(sid) });
  },
  async uploadCompressed(
    sid: number,
    localPath: string,
    remoteDir: string,
  ): Promise<string> {
    if (!isTauri) return "浏览器预览模式不支持压缩上传";
    return tauriInvoke("upload_compressed", { sid: sidStr(sid), localPath, remoteDir });
  },
  async downloadCompressed(
    sid: number,
    remotePath: string,
    localDir: string,
  ): Promise<string> {
    if (!isTauri) return "浏览器预览模式不支持压缩下载";
    return tauriInvoke("download_compressed", { sid: sidStr(sid), remotePath, localDir });
  },
  async fileMkdir(sid: number, path: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("file_mkdir", { sid: sidStr(sid), path });
  },
  async fileRename(sid: number, from: string, to: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("file_rename", { sid: sidStr(sid), from, to });
  },
  async fileRemove(sid: number, path: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("file_remove", { sid: sidStr(sid), path });
  },
  // ─── FTP / FTPS（不经 EventBus，命令直接返回数据）──────────────────────
  /** path 为空表示登录后当前目录；非空会先 CWD 再列目录。 */
  async ftpListDir(sid: number, path: string): Promise<FtpListing> {
    if (!isTauri) return mock.ftpListDir(path);
    return tauriInvoke("ftp_list_dir", { sid: sidStr(sid), path: path || null });
  },
  async ftpReadFile(sid: number, path: string): Promise<FileContent> {
    if (!isTauri) {
      return { content: mockFiles[path] ?? `# ${path}\n（浏览器预览模式示例内容）\n`, binary: false, size: 128 };
    }
    return tauriInvoke("ftp_read_file", { sid: sidStr(sid), path });
  },
  async ftpWriteFile(sid: number, path: string, content: string): Promise<void> {
    if (!isTauri) {
      mockFiles[path] = content;
      return;
    }
    return tauriInvoke("ftp_write_file", { sid: sidStr(sid), path, content });
  },
  async ftpRemove(sid: number, path: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("ftp_remove", { sid: sidStr(sid), path });
  },
  /** FTP 目录递归删除：逐项 DELE + RMD，符号链接只删自身。 */
  async ftpRemoveTree(sid: number, path: string): Promise<{ files: number; directories: number }> {
    if (!isTauri) return { files: 0, directories: 0 };
    return tauriInvoke("ftp_remove_tree", { sid: sidStr(sid), path });
  },
  async ftpMkdir(sid: number, path: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("ftp_mkdir", { sid: sidStr(sid), path });
  },
  async ftpRename(sid: number, from: string, to: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("ftp_rename", { sid: sidStr(sid), from, to });
  },
  /** FTP 单文件上传：localPath 由 dialog 选择，remotePath 为完整远端目标路径。
   *  单文件 ≤64MB；不支持目录递归/断点续传。进度经后端 "transfer" 事件上报。 */
  async ftpUpload(sid: number, localPath: string, remotePath: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("ftp_upload", { sid: sidStr(sid), localPath, remotePath });
  },
  /** FTP 单文件下载：remotePath 为完整远端路径，localPath 由 dialog 选择。 */
  async ftpDownload(sid: number, remotePath: string, localPath: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("ftp_download", { sid: sidStr(sid), remotePath, localPath });
  },
  /** FTP 单文件流式上传；resume=true 时按远端 SIZE 尝试 APPE / REST 续传，失败自动回退全量。 */
  async ftpUploadResume(
    sid: number,
    localPath: string,
    remotePath: string,
    resume = true,
  ): Promise<FtpTransferOutcome> {
    if (!isTauri) return { resumedFrom: 0, restFallback: false, bytes: 0, mode: "full" };
    return tauriInvoke("ftp_upload_resume", {
      sid: sidStr(sid),
      localPath,
      remotePath,
      resume,
    });
  },
  /** FTP 单文件流式下载；本地已有同名文件时可从该长度续传，服务器不支持 REST 自动回退全量。 */
  async ftpDownloadResume(
    sid: number,
    remotePath: string,
    localPath: string,
    resume = true,
  ): Promise<FtpTransferOutcome> {
    if (!isTauri) return { resumedFrom: 0, restFallback: false, bytes: 0, mode: "full" };
    return tauriInvoke("ftp_download_resume", {
      sid: sidStr(sid),
      remotePath,
      localPath,
      resume,
    });
  },
  /** FTP 目录递归上传（逐项建目录 + 流式上传，符号链接不跟随）。 */
  async ftpUploadTree(
    sid: number,
    localPath: string,
    remoteDir: string,
  ): Promise<FtpTreeReport> {
    if (!isTauri) {
      return { files: 0, directories: 0, bytes: 0, skippedLinks: 0, skippedOther: 0, restFallbacks: 0 };
    }
    return tauriInvoke("ftp_upload_tree", { sid: sidStr(sid), localPath, remoteDir });
  },
  /** FTP 目录递归下载（逐项建本地目录 + 流式写盘，符号链接不跟随）。 */
  async ftpDownloadTree(
    sid: number,
    remotePath: string,
    localDir: string,
  ): Promise<FtpTreeReport> {
    if (!isTauri) {
      return { files: 0, directories: 0, bytes: 0, skippedLinks: 0, skippedOther: 0, restFallbacks: 0 };
    }
    return tauriInvoke("ftp_download_tree", { sid: sidStr(sid), remotePath, localDir });
  },
  /** 本地路径元信息：用于下载前判断是否需要提示断点续传。 */
  async localPathInfo(path: string): Promise<LocalPathInfo> {
    if (!isTauri) return { exists: false, isDir: false, size: 0 };
    return tauriInvoke("local_path_info", { path });
  },
  /** 显式退出 FTP 会话（正常关闭会话用 closeSession 即可，内部会分派 QUIT）。 */
  async ftpQuit(sid: number): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("ftp_quit", { sid: sidStr(sid) });
  },
  async newLocalSession(): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("new_local_session");
  },
  /** 探测 SFTP/SUDO 状态：后端命令名为 probe_sftp（内部发 Command::ProbeSudo），
   *  结果经 "sftp:state" 事件推送（kind: 1=Enabled 2=Disabled 3=其它）。
   *  probeSudo 为该能力的语义化别名；probeSftp 保留兼容旧调用。 */
  probeSudo(sid: number): Promise<void> {
    if (!isTauri) return Promise.resolve();
    return tauriInvoke("probe_sftp", { sid: sidStr(sid) });
  },
  async enableSudo(sid: number, password?: string): Promise<void> {
    if (!isTauri) return;
    return tauriInvoke("enable_sudo", { sid: sidStr(sid), password: password ?? null });
  },
};

// ─── 事件订阅 ───────────────────────────────────────────────────────────

export type Unlisten = () => void;

export async function onEvent(
  name: string,
  handler: (payload: any) => void,
): Promise<Unlisten> {
  if (!isTauri) return mock.onEvent(name, handler);
  hookSessionCache();
  const { listen } = await import("@tauri-apps/api/event");
  const un = await listen(name, (e) => {
    cacheSessionEvent(name, e.payload);
    handler(e.payload);
  });
  return un;
}

/**
 * 订阅图形帧二进制通道（P0.1）：后端把「40 字节包头 + 紧凑 RGBA」作为
 * ArrayBuffer 推入 Channel，前端不再 base64/atob/逐字节拷贝。
 *
 * 成功返回注销函数；浏览器预览、后端未注册命令或 `JSH_GFX_TRANSPORT=legacy`
 * 时返回 null，调用方继续使用 `gfx:frame` JSON 事件（回退，不是半迁移）。
 */
export async function subscribeGfxFrames(
  sid: number,
  onFrame: (frame: GfxBinaryFrame) => void,
): Promise<Unlisten | null> {
  if (!isTauri) return null;
  try {
    const { Channel } = await import("@tauri-apps/api/core");
    const channel = new Channel<ArrayBuffer>();
    channel.onmessage = (buf) => {
      const frame = parseGfxFrame(buf);
      if (frame) onFrame(frame);
    };
    const sub = await tauriInvoke<number>("gfx_subscribe", {
      sid: sidStr(sid),
      channel,
    });
    return () => {
      void tauriInvoke("gfx_unsubscribe", { sid: sidStr(sid), sub }).catch(
        () => {},
      );
    };
  } catch (e) {
    console.info("[gfx] 二进制帧通道不可用，回退 gfx:frame:", String(e));
    return null;
  }
}

// ─── 浏览器 mock（仅用于 UI 开发预览；桌面模式不会加载）────────────────

const mock = (() => {
  let profiles: Profile[] = [
    {
      id: "1",
      name: "Local Shell",
      protocol: "LOCAL",
      address: "127.0.0.1",
      username: "local",
      fav: false,
      recent: false,
      domain: "",
      authMethod: "password",
      extraKeys: 0,
      privacy: false,
      osKind: "windows11",
      group: null,
    },
    {
      id: "2",
      name: "prod-web-01",
      protocol: "SSH",
      address: "192.168.31.20:22",
      username: "deploy",
      fav: true,
      recent: true,
      domain: "",
      authMethod: "publickey",
      extraKeys: 1,
      privacy: false,
      osKind: "ubuntu",
      group: "生产环境",
    },
    {
      id: "3",
      name: "win-dc01",
      protocol: "RDP",
      address: "10.0.0.5:3389",
      username: "CORP\\admin",
      fav: false,
      recent: false,
      domain: "CORP",
      authMethod: "password",
      extraKeys: 0,
      privacy: false,
      osKind: "windowsserver",
      group: "生产环境",
    },
  ];
  let nextSid = 100;
  let nextProfileSeq = 100;
  const handlers = new Map<string, Set<(p: any) => void>>();
  let sid = 0;
  let nextRequestId = 1;
  const workspaces = new Set<string>(["示例布局"]);
  const liveSessions = new Map<number, SessionInfo>();

  function emit(name: string, payload: unknown) {
    setTimeout(() => handlers.get(name)?.forEach((h) => h(payload)), 0);
  }

  const fakeFs: Record<string, { name: string; isDir: boolean; size: number }[]> = {
    "/": [
      { name: "bin", isDir: true, size: 0 },
      { name: "etc", isDir: true, size: 0 },
      { name: "home", isDir: true, size: 0 },
      { name: "var", isDir: true, size: 0 },
      { name: "hosts", isDir: false, size: 512 },
      { name: "hostname", isDir: false, size: 24 },
    ],
    "/home/deploy": [
      { name: ".bashrc", isDir: false, size: 3771 },
      { name: "app", isDir: true, size: 0 },
      { name: "logs", isDir: true, size: 0 },
      { name: "notes.md", isDir: false, size: 1182 },
    ],
  };
  let cwd = "/home/deploy";
  let settings: AppSettings = {
    ai: { enabled: false, baseUrl: "https://api.openai.com/v1", apiKey: "", model: "gpt-4o-mini", systemPrompt: "" },
    mcpServers: [
      { id: "mcp-fs", name: "filesystem", command: "npx", args: ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"], env: {}, enabled: true, autoStart: false },
    ],
    terminal: {
      fontSize: 13,
      scrollback: 5000,
      theme: "joker-dark",
      fontFamily: "",
      lineHeight: 1.25,
      cursorStyle: "block",
      confirmMultilinePaste: true,
    },
    logging: { enabled: false, transferLog: true, commandLog: true },
    cleanup: { enabled: false, purgeAudit: true, server: true },
    accent: "joker",
    background: "joker",
    uiScale: 100,
    uiFontSize: 13,
    uiDensity: "comfortable",
    graphics: {
      resolution: "1600x900",
      fps: 30,
      decode: "auto",
      rdpShare: { enabled: false, directory: "", readOnly: true },
    },
  };

  return {
    settings,
    emit(name: string, payload: unknown) {
      setTimeout(() => handlers.get(name)?.forEach((h: (p: unknown) => void) => h(payload)), 0);
    },
    async listProfiles() {
      return [...profiles];
    },
    async listJumpCandidates(): Promise<JumpCandidate[]> {
      return profiles
        .filter((p) => p.protocol === "SSH")
        .map((p) => ({ id: p.id, name: p.name, address: p.address, username: p.username }));
    },
    async createProfile(conn: NewConnection) {
      const p: Profile = {
        id: String(900 + profiles.length),
        name: conn.name,
        protocol: ["SSH", "RDP", "VNC", "TELNET", "FTP", "SMB"][conn.kind] ?? "SSH",
        address: `${conn.host}:${conn.port}`,
        username: conn.username,
        fav: false,
        recent: false,
        domain: conn.domain,
        authMethod:
          conn.kind === 1
            ? conn.authMethod === 2
              ? "nthash"
              : "password"
            : (["auto", "password", "publickey", "agent"][conn.authMethod] ?? "auto"),
        extraKeys: conn.keys.length,
        privacy: conn.privacyMode,
        loginCleanup: conn.loginCleanup ?? false,
        // 新建连接不手动选 OS：后端连接后自动探测，探测前为空（前端显示「待识别」）。
        osKind: "",
        group: normalizeGroup(conn.group),
        legacyAlgorithms: conn.legacyAlgorithms ?? false,
        rdpResolution: conn.kind === 1 ? conn.rdpResolution || null : null,
        rdpFps: conn.kind === 1 ? conn.rdpFps ?? null : null,
      };
      profiles.push(p);
      return p;
    },
    async updateProfile(id: string, conn: NewConnection) {
      const idx = profiles.findIndex((x) => x.id === id);
      if (idx < 0) throw new Error(`找不到连接：${id}`);
      const old = profiles[idx];
      const p: Profile = {
        ...old,
        id: old.id, // 编辑不得更换 id（凭证引用与会话都依赖它）
        name: conn.name,
        protocol: ["SSH", "RDP", "VNC", "TELNET", "FTP", "SMB", "SERIAL"][conn.kind] ?? "SSH",
        address: `${conn.host}:${conn.port}`,
        username: conn.username,
        domain: conn.domain,
        authMethod:
          conn.kind === 1 || conn.kind === 5
            ? conn.authMethod === 2
              ? "nthash"
              : "password"
            : (["auto", "password", "publickey", "agent"][conn.authMethod] ?? "auto"),
        extraKeys: conn.keys.length,
        privacy: conn.privacyMode,
        loginCleanup: conn.loginCleanup ?? false,
        group: normalizeGroup(conn.group),
        legacyAlgorithms: conn.legacyAlgorithms ?? false,
        rdpResolution: conn.kind === 1 ? conn.rdpResolution || null : null,
        rdpFps: conn.kind === 1 ? conn.rdpFps ?? null : null,
      };
      profiles[idx] = p;
      return { ...p };
    },
    async setProfileGroup(id: string, group: string | null) {
      const p = profiles.find((x) => x.id === id);
      if (!p) throw new Error(`找不到连接：${id}`);
      p.group = normalizeGroup(group);
      return { ...p };
    },
    async listGroups() {
      // 与真实后端一致：返回已打标签的分组，再并入 localStorage 里的空分组。
      const tagged = profiles
        .map((p) => p.group)
        .filter((g): g is string => !!g);
      return Array.from(new Set([...tagged, ...readLocalGroups()]));
    },
    async deleteProfile(id: string) {
      profiles = profiles.filter((p) => p.id !== id);
    },
    async duplicateProfile(id: string, group: string | null) {
      const src = profiles.find((x) => x.id === id);
      if (!src) throw new Error(`找不到连接：${id}`);
      const p: Profile = {
        ...src,
        id: String(++nextProfileSeq),
        name: `${src.name} 副本`,
        // 副本是新连接：不继承「最近使用」；空串 = 显式复制到未分组。
        recent: false,
        lastUsed: 0,
        group: group === "" ? null : group ? normalizeGroup(group) : src.group,
      };
      profiles.push(p);
      return { ...p };
    },
    async toggleFav(id: string) {
      const p = profiles.find((x) => x.id === id);
      if (p) p.fav = !p.fav;
      return !!p?.fav;
    },
    async markProfileUsed(id: string) {
      const p = profiles.find((x) => x.id === id);
      const now = Date.now();
      if (p) {
        p.recent = true;
        p.lastUsed = now;
      }
      return now;
    },
    async connect(id: string) {
      const p = profiles.find((x) => x.id === id);
      sid = ++nextSid;
      const info: SessionInfo = {
        sid,
        profileId: p?.id ?? "",
        proto: p?.protocol ?? "LOCAL",
        name: p?.name ?? "Local Shell",
        user: p?.username ?? "local",
        addr: p?.address ?? "127.0.0.1",
        osKind: p?.osKind ?? "",
      };
      liveSessions.set(sid, info);
      setTimeout(() => {
        emit("session:ready", info);
        const banner = [
          "Welcome to Ubuntu 24.04 LTS (GNU/Linux 6.8.0-45-generic x86_64)\r\n\r\n",
          " * Documentation:  https://help.ubuntu.com\r\n",
          "Last login: Tue Nov 18 09:32:11 2026 from 192.168.31.7\r\n",
          "\x1b[32mdeploy@prod-web-01\x1b[0m:\x1b[34m~\x1b[0m$ ",
        ].join("");
        emit("term:out", { sid: info.sid, data: btoa(unescape(encodeURIComponent(banner))) });
      }, 400);
    },
    async closeSession(s: number) {
      liveSessions.delete(s);
      emit("session:closed", { sid: s });
    },
    async reconnectSession(s: number) {
      // 浏览器预览：同一 sid 走“连接中 → 就绪”，不新建标签。
      emit("session:state", { sid: s, state: "Connecting" });
      setTimeout(() => {
        emit("session:state", { sid: s, state: "Active" });
        emit("session:ready", liveSessions.get(s) ?? { sid: s });
      }, 300);
    },
    async listSessions(): Promise<SessionInfo[]> {
      return [...liveSessions.values()];
    },
    async terminalInput(s: number, data: string) {
      const text = data.endsWith("\r") ? data.slice(0, -1) : data;
      let out = "\r\n";
      if (text === "ls") {
        out =
          "app  logs  notes.md  .bashrc\r\n\x1b[32mdeploy@prod-web-01\x1b[0m:\x1b[34m~\x1b[0m$ ";
      } else if (text.startsWith("echo")) {
        out = `${text.slice(5)}\r\n\x1b[32mdeploy@prod-web-01\x1b[0m:\x1b[34m~\x1b[0m$ `;
      } else if (text === "pwd") {
        out = `${cwd}\r\n\x1b[32mdeploy@prod-web-01\x1b[0m:\x1b[34m~\x1b[0m$ `;
      } else if (text) {
        out = `${text}: command not found\r\n\x1b[32mdeploy@prod-web-01\x1b[0m:\x1b[34m~\x1b[0m$ `;
      } else {
        out = "\x1b[32mdeploy@prod-web-01\x1b[0m:\x1b[34m~\x1b[0m$ ";
      }
      setTimeout(() => {
        emit("term:out", { sid: s, data: btoa(unescape(encodeURIComponent(out))) });
      }, 120);
    },
    async listDir(s: number, path: string): Promise<number> {
      void s;
      const requestId = nextRequestId++;
      setTimeout(() => {
        emit("file:entries", {
          requestId,
          entries: (fakeFs[path] ?? []).map((e) => ({ name: e.name, isDir: e.isDir, size: e.size })),
        });
      }, 150);
      return requestId;
    },
    async ftpListDir(path: string) {
      const entries = (fakeFs[path || "/"] ?? []);
      return {
        cwd: path || "/",
        entries: entries.map((e) => ({
          name: e.name,
          isDir: e.isDir,
          size: e.size,
          path: `${path || ""}/${e.name}`,
          permissions: null,
          modified: null,
          linkTarget: null,
        })),
      };
    },
    async aiPrompt(text: string) {
      const reply = `已收到问题：「${text}」。\n\n根据当前会话上下文（脱敏），建议检查最近一次输出中的错误行，并优先确认服务状态。`;
      for (const chunk of reply.match(/.{1,6}/gs) ?? []) {
        setTimeout(() => emit("ai:token", { text: chunk }), 40);
      }
      // 累积式：mock 直接发整段
      setTimeout(() => emit("ai:token", { text: reply }), 60);
      // 与真实后端一致：流结束发 ai:done，前端据此清除忙碌状态。
      setTimeout(() => emit("ai:done", { reason: "completed" }), 120);
    },
    mcpServerInfo(): McpServerInfo {
      return {
        exePath: "C:\\mock\\jokershell\\target\\debug\\app.exe",
        version: "0.1.0",
        transport: "stdio",
        runningAsServer: false,
        stdioAuth: false,
        authNote:
          "浏览器预览模式：stdio 传输不校验 token；访问控制由启动参数授权（默认只读）决定。",
        tools: [
          { name: "list_profiles", description: "列出已保存的连接", risk: "ReadOnly" },
          { name: "list_sessions", description: "列出当前会话", risk: "ReadOnly" },
          { name: "read_terminal", description: "读取终端文本（可选 sid / tail）", risk: "ReadOnly" },
          { name: "run_command", description: "执行命令并等待输出", risk: "Dangerous" },
          { name: "write_file", description: "写入文件", risk: "Write" },
        ],
        grants: { grantedRisks: [], grantedTools: [], grantedScopes: [] },
        allowFlags: [
          "--mcp-allow read",
          "--mcp-allow write",
          "--mcp-allow dangerous",
          "--mcp-allow local-fs",
          "--mcp-allow tool:<工具名>",
        ],
        auditLogPath: "data/logs/mcp-audit.log",
      };
    },
    async exportProfiles(): Promise<string> {
      return JSON.stringify(
        {
          version: 1,
          exportedAt: new Date().toISOString(),
          profiles: profiles.map((p) => ({ ...p })),
        },
        null,
        2,
      );
    },
    async exportLegacyUiPreferences(
      entries: Record<string, string>,
      path: string,
    ): Promise<number> {
      if (!path.trim()) throw new Error("导出路径不能为空");
      // 浏览器预览无本地文件系统：按迁移条目 JSON 的 UTF-8 字节数模拟写入结果。
      return new TextEncoder().encode(JSON.stringify(entries)).length;
    },
    async importProfiles(json: string, mode: "merge" | "replace"): Promise<number> {
      const parsed: unknown = JSON.parse(json);
      const raw: unknown = Array.isArray(parsed)
        ? parsed
        : parsed && typeof parsed === "object"
          ? (parsed as { profiles?: unknown }).profiles
          : [];
      const incoming = (Array.isArray(raw) ? raw : []).filter(
        (x): x is Profile =>
          !!x && typeof x === "object" && typeof (x as Profile).id === "string",
      );
      if (mode === "replace") {
        profiles = [...incoming];
        return incoming.length;
      }
      let added = 0;
      for (const p of incoming) {
        if (!profiles.some((x) => x.id === p.id)) {
          profiles.push(p);
          added++;
        }
      }
      return added;
    },
    async listWorkspaces(): Promise<string[]> {
      return [...workspaces];
    },
    async saveWorkspace(name: string): Promise<void> {
      const n = name.trim();
      if (n) workspaces.add(n);
    },
    async loadWorkspace(_name: string): Promise<void> {
      // 浏览器预览模式没有可恢复的真实布局，仅静默成功。
    },
    async listSerialPorts(): Promise<string[]> {
      return ["COM1", "COM3", "/dev/ttyUSB0"];
    },
    async connectSerial(_config: SerialConfig): Promise<void> {
      // 浏览器预览模式不打开真实串口。
    },
    onEvent(name: string, handler: (p: any) => void): Unlisten {
      if (!handlers.has(name)) handlers.set(name, new Set());
      handlers.get(name)!.add(handler);
      if (name === "metrics") {
        // 模拟监控数据流
        const t = setInterval(() => {
          const cpu = 20 + Math.random() * 55;
          const mem = 0.42 + Math.random() * 0.3;
          handler({
            // 与真实后端契约一致：指标必须带 sid，前端按 sid 索引。
            // 未连接时 sid 为 0（不会展示），连接后自动归属当前 mock 会话。
            sid,
            sysHost: "prod-web-01",
            sysOs: "Ubuntu 24.04 LTS",
            sysKernel: "6.8.0-45-generic",
            sysUptime: "up 92d",
            cpuPct: cpu / 100,
            cpuText: `${cpu.toFixed(0)}%`,
            cpuCores: ["12", "31", "45", "8", "22", "17", "3", "51"],
            cpuCoreCount: 8,
            memRatio: mem,
            memText: `${(mem * 16).toFixed(1)} / 16.0 GB`,
            memUsed: `${(mem * 16).toFixed(1)}G`,
            memCached: "1.3G",
            memFree: `${((1 - mem) * 16).toFixed(1)}G`,
            diskRatio: 0.62,
            diskText: "41.3 / 43.0 GB",
            diskRead: "27.0 KB/s",
            diskWrite: "21.9 KB/s",
            diskFs: "ext4",
            netUp: "24.9 KB/s",
            netDown: "1.0 KB/s",
            netUpTotal: "972.8 MB",
            netDownTotal: "39.2 MB",
            timezone: "UTC+00:00",
          });
        }, 2000);
        // 不要额外注册包装函数：original 已在 handlers 集合中，包装函数会让
        // emit 重复触发，且 cleanup 只 delete(original) 时包装函数永久泄漏。
        return () => {
          clearInterval(t);
          handlers.get(name)?.delete(handler);
        };
      }
      return () => handlers.get(name)?.delete(handler);
    },
  };
})();
