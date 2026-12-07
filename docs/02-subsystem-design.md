# 02 — 子系统详细设计

> 本文给出字段级模型、状态机迁移表、trait 接口签名、Command/Event schema 与关键时序。
> 目标是让实现者能据此直接定义类型与模块边界。所有命名与结构为本项目自定，不引用任何外部实现。
>
> **v1 历史文档（已废弃）**：文中 Slint UI 绘制、RDP 双后端兜底等描述属 v1；现行路线为 Tauri 2 + 系统 WebView + IronRDP 全栈客户端（见 `00-DECISION.md` v2）。

---

## 0. 通用约定

- 所有 ID 用新类型包装（`SessionId(u64)`、`TabId(u64)`、`TransferId(u64)`），避免混用。
- 跨模块传递的数据实现 `serde::Serialize/Deserialize`，便于持久化与跨层传输。
- 时间统一 `chrono::DateTime<Utc>` 或 `std::time::Duration`（超时/退避）。
- 结果类型：`Result<T, DomainError>`，错误分三类（见 §11）。
- 所有长任务持 `CancellationToken`；取消是协作式的。

---

## 1. 领域模型（字段级）

```text
ConnectionProfile {
  id: ProfileId
  name: String
  protocol: Protocol          # Ssh | Rdp | Vnc | Telnet | Local
  host: String
  port: u16
  credential_ref: CredentialRef   # 指向 keyring 的键，不存明文
  group_id: Option<GroupId>
  color: Option<ThemeColor>
  options: ProtocolOptions        # 各协议的扩展配置（legacy 开关/后端选择等）
  tags: Vec<String>
  created_at / updated_at: DateTime
}

Session {
  id: SessionId
  profile_id: ProfileId
  state: SessionState
  tab_id: TabId
  backend: BackendHandle          # 具体协议后端的不透明句柄
  started_at: DateTime
  last_error: Option<DomainError>
}

Tab {
  id: TabId
  kind: TabKind                   # Terminal | FileManager | RdpView | VncView | Settings | Note
  title: String
  session_id: Option<SessionId>
  dirty: bool
}

TransferTask {
  id: TransferId
  direction: Upload | Download
  session_id: SessionId
  remote_path: String
  local_path: PathBuf
  bytes_total: u64
  bytes_done: u64
  state: TransferState
  conflict_policy: Overwrite | Skip | Rename
  cancel: CancellationToken
}

LayoutNode {
  kind: Split { direction: Horizontal|Vertical, ratio: f32, children: [Node;2] }
      | TabSet { tabs: Vec<TabId>, active: TabId }
      | Leaf { tab_id: TabId }
}
```

---

## 2. 状态机与迁移表

### 2.1 会话状态

| 当前 | 事件 | 下一态 | 副作用 |
|---|---|---|---|
| Disconnected | open | Connecting | 创建后端、启动连接任务 |
| Connecting | auth_ok | Authenticating→Ready | 取凭证、认证 |
| Authenticating | ready | Ready | 启动 PTY/通道 |
| Ready | activate | Active | UI 聚焦 |
| Active | lost | Suspended | 启动重连退避 |
| Suspended | reconnect_ok | Active | 恢复标签/cwd |
| Suspended | retry_exhausted | Failed | 报错误、保留标签 |
| Active/Failed | close | Disconnecting→Disconnected | 取消任务、释放后端 |

规则：非法迁移在 debug 下 panic、release 下记录并拒绝。

### 2.2 传输状态

`Queued → Running → (Paused → Running) → Completed | Failed | Cancelled`；`Failed → Queued`（Retry）。
每次状态变化发 `TransferProgress { id, state, bytes_done }` 事件。

### 2.3 SUDO 状态

`Disabled → PreAuthenticating → Enabled → Expired → Disabled`。
启用前探测远端 `sftp-server`（候选路径列表 + 命令探测）；全部失败则回 `Disabled` 并带结构化错误，禁止静默降级。

---

## 3. 核心 trait 接口（签名级）

```text
trait Connectable {
  async fn connect(&mut self, profile: &ConnectionProfile) -> Result<SessionHandle>;
  async fn disconnect(&mut self, handle: SessionHandle) -> Result<()>;
  fn status(&self, handle: SessionHandle) -> SessionState;
}

trait FileSystem {
  async fn readdir(&self, path: &str) -> Result<Vec<FileEntry>>;
  async fn stat(&self, path: &str) -> Result<FileMeta>;
  async fn read(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>>;
  async fn write(&self, path: &str, offset: u64, data: &[u8]) -> Result<()>;
  async fn mkdir(&self, path: &str) -> Result<()>;
  async fn rename(&self, from: &str, to: &str) -> Result<()>;
  async fn remove(&self, path: &str) -> Result<()>;
}

trait RdpBackend {
  async fn connect(&mut self, cfg: &RdpConfig) -> Result<FrameSink>;
  fn send_input(&mut self, ev: InputEvent) -> Result<()>;
  fn set_clipboard(&mut self, text: &str) -> Result<()>;
  async fn close(&mut self) -> Result<()>;
}
# 实现：ModernRdpBackend（纯 Rust） / LegacyRdpBackend（老协议，可选 feature）

trait CredentialStore {
  fn get(&self, key: &CredentialRef) -> Result<Credential>;
  fn put(&self, key: &CredentialRef, value: &Credential) -> Result<()>;
  fn delete(&self, key: &CredentialRef) -> Result<()>;
}

trait LayoutOps {
  fn split(node: LayoutNode, tab: TabId, dir: Direction) -> LayoutNode;
  fn close(node: LayoutNode, tab: TabId) -> LayoutNode;
  fn move_tab(node: LayoutNode, from: TabId, to: TabId) -> LayoutNode;
  fn serialize(&self) -> String;
  fn deserialize(s: &str) -> Result<LayoutNode>;
}
# 全部为纯函数，可独立单测
```

---

## 4. Command / Event Schema（UI ↔ Core）

```text
enum Command {
  OpenSession { profile_id, tab_id },
  CloseSession { session_id },
  WritePty { session_id, data: Vec<u8> },
  ResizePty { session_id, cols: u16, rows: u16 },
  ListDir { session_id, path },
  StartTransfer { task: TransferTask },
  CancelTransfer { id: TransferId },
  SetLayout { root: LayoutNode },
  SendRdpInput { session_id, event: InputEvent },
  AiPrompt { text, context: Option<SessionId> },
  ...
}
# 每个 Command 带 request_id: u64

enum Event {
  SessionStateChanged { session_id, state },
  TerminalOutput { session_id, chunk: Vec<u8> },
  ShellCwdChanged { session_id, path },      # 来自 OSC 7
  CommandBlock { session_id, marker },       # 来自 OSC 133
  TransferProgress { id, state, bytes_done },
  DirListing { request_id, entries },
  RdpFrame { session_id, pixels },
  AiToken { request_id, token },
  Error { request_id, error: DomainError },
}
```

规则：Command 用 request_id 关联响应；Event 单向广播；UI 订阅关心的事件类型。

---

## 5. 关键时序

### 5.1 打开 SSH 终端
```text
UI → Core: OpenSession(profile_id, tab_id, req)
Core: keyring 取凭证 → russh connect → 开 session channel → 请求 PTY
Core → UI: SessionStateChanged(Ready) + req 响应
PTY reader 线程 → mpsc → vte 解析 → 终端网格
Core → UI: TerminalOutput(chunk) → Slint 脏行重绘
```

### 5.2 上传文件（含续作）
```text
UI → Core: StartTransfer(task)
调度器检查并发上限 → 入队
Running: read(local, offset) → sftp.write(remote, offset)
每块 → TransferProgress
中断/失败 → 记录 bytes_done → Failed（可 Retry 从 offset 继续）
完成 → Completed → 通知文件管理器刷新
```

---

## 6. 各子系统要点（补充）

### 6.1 SSH / SFTP / SUDO
- 认证策略 trait：Password / PrivateKey(passphrase) / Agent / Interactive，按 profile 选择。
- legacy 算法（旧 host key/KEX）作为可选 feature，开启以兼容老服务器。
- 同 profile 多标签复用连接、多路 channel；SFTP 与终端 channel 隔离。
- SUDO 见 §2.3；密码仅会话内存，禁用时清除并广播。

### 6.2 端口转发
- `ForwardRule { kind: Local|Remote|Dynamic, listen, target, session_id, auto_reconnect }`。
- 三种 Forwarder 实现：本地/远程各开对应 SSH channel；动态解析 SOCKS5 握手取目标。
- 双向 copy 用 `tokio::io::copy_bidirectional`，任一端关闭即清理；状态（监听/活跃数/错误）上报。

### 6.3 PTY 与终端
- 分层：PTY(portable-pty) → reader 线程+mpsc → vte/alacritty_terminal 解析 → cell 网格 → Slint 自绘。
- 网格含 scrollback 环形缓冲；resize 时 reflow；UTF-8 宽字符（unicode-width）。
- Shell Integration：OSC 7 → cwd（新标签继承）；OSC 133 → 命令块（状态/错误跳转）；OSC 1337 → 用户变量。
- 终端状态为纯数据，喂入转义序列即可单测，不依赖 UI。

### 6.4 RDP（双后端）/ VNC / Telnet
- RDP：`RdpBackend` 双实现——Modern（纯 Rust，NLA/CredSSP/TLS）与 Legacy（老协议，可选 feature / 独立进程）；按 profile 或探测选择。帧交 Slint 渲染，输入事件反送。
- VNC：RFB 握手/安全类型/帧更新，多编码回退（Raw/Hextile/Tight 等），像素更新推 Slint。
- Telnet：IAC 协商 + 复用终端解析器，天然适配老设备。
- 三者实现统一 `Connectable`；凭证统一从密钥环取。

### 6.5 存储与配置
- 密钥环：凭证；SQLite（rusqlite + 版本化迁移）：连接/分组/笔记/传输记录；TOML/JSON：主题/布局/偏好。
- 仓储层封装 DB，领域层通过 trait 访问；导入导出用版本化 DTO。

### 6.6 AI 与 MCP
- `LLMProvider` trait，多供应商、流式输出 → `AiToken` 事件；上下文仅脱敏元信息。
- MCP 用官方 SDK 做客户端；工具按需授权；危险调用需确认；AI 不接触明文凭证。

### 6.7 布局与多标签
- 布局树见 §1；变换全是纯函数可单测；先恢复树再建会话（或标"待重连"），避免"布局先到会话未就绪"竞态。
- 浮动窗口独立承载 Leaf，主/浮窗通过事件同步。

### 6.8 传输队列
- 全局调度限并发；每任务独立 cancel；断点续作记录 offset；冲突策略建模为枚举；进度/失败原因分类供 UI 展示。

---

## 7. 安全与审计
- 凭证只入密钥环；内存用后清零；不写日志；主机密钥校验（首次信任 + 变更告警防中间人）。
- SUDO 显式启用 + 确认；敏感操作（提权/删除/转发变更）记审计事件（不含密钥）。
- AI/MCP 最小权限；无账号、无遥测、无云依赖亦可完整运行。

## 8. 横切关注点
- 错误分类见 §11；日志 `tracing` 且敏感字段脱敏；i18n 文案外置；主题颜色 token 化。

## 9. 并发与失败处理约定
- 阻塞 I/O（PTY、老协议后端）放专用线程 + channel 喂 tokio，不阻塞事件循环。
- 跨 await 不持锁；共享状态用 DashMap/RwLock。
- 网络失败：指数退避重连；传输失败：可重试且从 offset 续作；每类失败有明确用户提示。

## 10. 可测试性
- 领域层与终端网格纯逻辑：单测覆盖状态机迁移、布局变换、转义序列解析、路径规范化。
- 协议层：契约测试（模拟服务器回放）；传输层用本地临时目录做集成测试。
- UI：软件渲染下的冒烟测试（启动/布局/截图）。

## 11. 错误分类
```text
DomainError =
  | UserError { message }          # 用户输入/配置错误，可直接展示
  | NetworkError { kind, retryable }
  | AuthError { reason }
  | ProtocolError { backend, detail }
  | StorageError { detail }
  | Cancelled
```
每类映射到 UI 的可读提示与恢复动作（重试/重新认证/检查配置）。
