# JokerShell 普通启动操作复核（2026-12-23）

**Windows x64 的主窗口无法完成最基本的终端交互，建议阻止切换默认入口，重开 D01。** 从首页点击“连接”能启动本地 Shell，SSH 也能完成握手并显示服务端主动输出；在两个终端键入命令并回车，命令均未生效。此前用 `--screenshot` 核对窗口和进程，漏掉了普通启动独有的事件处理差异。

## 一、同一程序，普通启动和截图模式得到相反结果

从首页操作，两个模式均未传 `--view`。普通启动用 `--data-dir <新目录> --seed-demo --size 1120x760 --scale 1`；对照组另加 `--screenshot <临时 PNG> --screenshot-delay <毫秒>`。两边点击同一控件、发送同一组按键，分别观察界面、进程和服务端。**发布验收以普通启动列为准。**

| 操作 | 普通启动 | 截图模式对照 |
|---|---|---|
| 首页 → Local Shell → 点击终端 → `echo jsh74319` 回车，再 `exit` 回车 | [只剩提示符](screenshots/native-interaction-local.png)，没有输入回显或命令结果，原 `cmd.exe` 仍在 | [出现命令和结果](screenshots/native-interaction-local-control.png)，`exit` 后子进程消失 |
| 首页 → 新建 SSH → 填名称并保存连接 → 点击终端 → 同一条 `echo` 回车 | [欢迎语和主动输出可见](screenshots/native-interaction-ssh.png)，服务端 Shell 通道收到 **0 字节** | [显示固定应答](screenshots/native-interaction-ssh-control.png)，服务端收到 **14 字节**，与 `echo jsh74319` 加回车完全相符 |
| 首页依次按 ↓、F2 | 画面未变，没有进入编辑 | 打开首条连接的编辑框 |
| 文件过滤框输入 `fakefilter`，再按 Esc | 输入和过滤有效，[Esc 后内容仍在](screenshots/native-interaction-filter.png) | [清空并恢复目录树](screenshots/native-interaction-filter-control.png) |
| 点击打开设置，再按 Esc | 设置仍打开 | 回到工作区 |
| 右键临时文本 → 在内置编辑器打开 → 未改动时按 Esc | 编辑器仍打开 | 回到工作区 |

**原因：普通主窗口后注册的拖放处理覆盖了键盘处理。**

1. [main.rs:352–355](../desktop/src/main.rs#L352) 调用 `wire_ui`。[app.rs:19612–19640](../desktop/src/app.rs#L19612) 经 `slint-term 0.1.0-alpha.3` 的 `src/window.rs:42–49,63–95` 注册 `on_winit_window_event`，负责终端输入、修饰键、IME、焦点和应用按键分派。
2. [main.rs:427–466,482–487](../desktop/src/main.rs#L427) 截图分支运行后直接返回，普通分支另调 [install_os_drag_drop](../desktop/src/app.rs#L11848)。后者在同一窗口再次注册 `on_winit_window_event`，只处理移动和文件拖放。`i-slint-backend-winit 1.19.1` 的 `lib.rs:1299–1312` 对唯一的 `window_event_filter` 执行 `set(Some(...))`；`winitwindowadapter.rs:1470–1472` 只调用当前处理器。返回 `Propagate` 也不会恢复被覆盖的处理器。
3. 原生文本框仍能输入。受阻的是依赖 [terminal.rs:1465–1485](../desktop/src/terminal.rs#L1465) 和 [app.rs:8466–8825](../desktop/src/app.rs#L8466) 的路径。命令面板、标签切换、查找、保存快捷键、输入法和窗口失焦处理应一并复验，尚未逐个实测。独立窗口另走 `wire_ui`，本结论限定主窗口。

**P0 · D01/D02/B03/B05/D03/E02**：每个窗口只安装一个统一的事件处理入口，分发给键盘、输入法、焦点和拖放。调换两个注册的顺序仍会覆盖其中一个。普通启动须同时通过本表、输入法组合、切换窗格、拖入文件和关闭再打开；在表单打字时核对终端未收到内容。

## 二、SSH 测试、保存和会话复制

| 优先级 · 工单 | 普通启动实测 | 原因与通过条件 |
|---|---|---|
| P0 · B04 测试反馈 | 点击“测试连接”，本机服务确认认证及 Shell 请求成功。[原视口看不到结果](screenshots/native-interaction-test.png)，手动滚到底才见[成功和日志](screenshots/native-interaction-result.png)。空主机校验提示也在底部。 | [dialogs.slint:286–294,955–1042](../desktop/ui/components/dialogs.slint#L955) 把结果置于长表单末端，按钮固定在外部。旧端 [Connections.tsx:3735–3788](../ui/src/components/Connections.tsx#L3735) 单列反馈。测试中、成功、失败、校验错误须在当前视口可见，详细日志可展开。 |
| P0 · B04 保存并连接 | 界面写“留空默认以主机命名”，未填名称时保存停在表单，滚到底才见[名称不能为空](screenshots/native-interaction-save-error.png)。只补名称即可建立会话。 | 旧端 [Connections.tsx:2363–2370](../ui/src/components/Connections.tsx#L2363) 补默认名；[app.rs:15067,15352–15356](../desktop/src/app.rs#L15352) 直接传空串，[commands.rs:541–544](../crates/jsh-app-service/src/commands.rs#L541) 拒绝。补齐分协议默认名，空白字符也要覆盖，保存后核对持久化和实际连接。 |
| P1 · B04 结果过期 | SSH 成功后切到 LOCAL，未重新测试，底部仍有[上一次 SSH 成功信息](screenshots/native-interaction-stale.png)。 | [app.rs:18755–18808](../desktop/src/app.rs#L18755) 切换协议或认证方式未重置测试状态，完成事件仅对比请求号。关键字段变化应使旧结果失效，迟到结果也不得覆盖。另有 [backend.rs:989–994](../desktop/src/backend.rs#L989) 外层超时 25 秒却提示 60 秒的源码差异。 |
| P0 · D02/D04 复制 SSH | 点击“复制当前会话”一次。服务端先观察到原通道关闭，再接受第二次连接。[新标签空白、底栏会话 2](screenshots/native-interaction-duplicate.png)，切回[原标签能看到两轮输出](screenshots/native-interaction-original.png)。在允许并发接入的本机服务上也复现。 | 复制必须保持原通道和原任务存活，创建独立会话；重连成功不得多出标签。向两路分别推送不同文字，逐个核对显示、输入和关闭归属。 |

复制和重连都调 [app.rs:18616–18630](../desktop/src/app.rs#L18616) 的同一函数，SSH 走 [原地重连](../desktop/src/app.rs#L14167)。[共享运行时](../crates/jsh-app-service/src/runtime.rs#L3347) 先关闭旧会话，再复用同一 SID。源码还解释了两个标签的现象：重连设置 `reconnect_token`，而 [SessionReady](../desktop/src/app.rs#L10732) 查找带 `pending_token` 的连接；未匹配时 [新增标签](../desktop/src/app.rs#L10836)。[feed_output](../desktop/src/terminal.rs#L381) 按 SID 找第一个匹配项。**SID 重复为源码推断**，通道断开、两个标签及输出位置为实测。

## 三、文件操作必须核对实际落盘

- **P0 · E01/E03**：在本轮临时工作目录中准备 `folderb/example.txt`，将文件面板路径改为 `.`，在树中[选中并展开 folderb](screenshots/native-interaction-selection.png)，点击工具栏“新建文件”。提示框显示位置仍为 `.`。确认后磁盘上新增的是 `./jsh74319.txt`，与 `folderb` [同级](screenshots/native-interaction-created.png)，子目录内仍只有原文件。见 [app.rs:16413–16421](../desktop/src/app.rs#L16413) 和 [16731–16745](../desktop/src/app.rs#L16731)。本次验证了本地新建，远端上传仍属待验。选中目录、文件及空白时，要核对提示、请求路径和落盘位置三者。
- **P1 · E02**：右键打开内容为 `jsh example` 的临时文本。点[第一行文字右侧空白](screenshots/native-interaction-blank.png)后输入 `first`，界面仍显示已保存；点[已有文字内部](screenshots/native-interaction-text.png)再输入 `second`，鼠标保存后磁盘内容是 `jsh esecondxample`。空文件点 `(240,144)` 后输入 `first`，再点 `(120,144)` 输入 `second`，保存后只有 `second`。坐标基于 1120×760 客户区。重点核对 [dialogs.slint:2509–2556](../desktop/ui/components/dialogs.slint#L2509) 的输入框实际宽高和焦点；根因待确认。另有窗口消息模拟双击仅选中行的现象，需用实体鼠标复核。

## 验证边界

- 本轮使用独立编译的 Windows x64 Release，SHA-256 `AF4113C4A066438EEB3DAEA757B50FD6A012A9EA0A689BFD6BE2E543F1BC193E`。隔离目录、演示数据、临时文本，未调用现有测试或 `--selftest`。普通模式的图片由外部 `PrintWindow` 取得，所附 PNG 为原图裁片。按进程限定 HWND 投递鼠标、滚轮和按键消息，未直接调用应用回调。未用实体键盘、前台输入法或其他平台复核。
- SSH 只连接本机 `127.0.0.1` 临时服务，使用虚构账号。完成 SSH 协议和 PTY 请求，服务端仅发送固定文本、匹配固定输入，不执行远端命令，也未提供 SFTP。图片中的 SFTP 提示不计入产品缺陷。本地 `cmd.exe` 才用于验证命令实际执行与退出。生产主机、其他认证方式、外部协议及安装包仍需独立验收。
- 对照[迁移缺口](14-native-migration-gaps.md)第 03、08、18 项及[第一轮复核](13-native-migration-review.md)。先恢复普通启动下的输入与会话归属，保证保存、测试及文件目标正确，再做其他入口的逐项验收。原始工单状态保留作历史记录。
