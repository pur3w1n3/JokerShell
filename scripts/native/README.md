# JokerShell 原生桌面（Rust + Slint）测试发布基础设施

状态（2026-12-21）：**当前仅基础设施；`desktop/` 原生工程由并行工作流在交付期间落入工作树（未提交），
尚不可视为六目标可发布产物。** 本目录的脚本与 `.github/workflows/native-desktop.yml` 不修改、不调用
现有的 `.github/workflows/release.yml` Tauri 发布流程；正式版继续由 `release.yml` 构建。
`desktop/Cargo.toml` 缺失时，构建/打包命令会打印明确的 `ERROR` 并以退出码 2 结束，不会静默成功；
CI 则写入显式的 `NOT_BUILT.txt` 跳过标记。本轮在 Windows x64 本机对现存的 `desktop/` 做了只读冒烟：
fmt/clippy/test、`cargo tree` 依赖审计、Release 构建、便携包真实生成与校验、`memory_sample.py`
实测；Windows 安装包用本地 `makensis` stub 校验了生成脚本（本机未安装真实 NSIS），其余五个目标、
真实 NSIS 编译与 macOS 签名/公证均未在本地执行，详见第 7 节。

## 1. 文件

| 文件 | 作用 |
|---|---|
| `common.py` | 六目标（triple/platform/arch/runner/bundle）单一事实来源、资产命名、`desktop/` 检测、Release 二进制定位、依赖审计（`cargo tree` 禁用 crate 表；Windows PE / Linux readelf·ldd / macOS otool 运行库检查） |
| `build.py` | 跨平台构建/检查驱动：`detect` / `preflight` / `fetch` / `check` / `deps-check` / `build` / `verify-binary` |
| `build.sh` | POSIX 薄包装，调用 `build.py`（Windows Git Bash / Linux / macOS 均可用；也可直接 `python scripts/native/build.py`） |
| `package.py` | 测试渠道打包：Windows NSIS + ZIP、macOS `.app`+DMG + tar.gz、Linux deb + tar.gz；生成 `-LICENSE.txt`、`-build-info.json`、`-SHA256SUMS.txt`；`verify` / `verify-checksums` / `names` 子命令 |
| `collect_evidence.py` | 读取 `docs/11-slint-acceptance.csv` 模板字段，生成/校验六目标验收 JSON 记录，输出 Markdown/JSON 摘要；**拒绝把未测项写成通过** |
| `memory_sample.py` | 进程树内存采样：Windows 私有提交量（`GetProcessMemoryInfo.PrivateUsage`，PowerShell 备选）、Linux PSS（`/proc/<pid>/smaps_rollup`）、macOS physical footprint（`footprint` 命令，`ps` 降级并明确标注） |
| `check_workflow.py` | 校验 `.github/workflows/native-desktop.yml`：YAML 可解析（无 PyYAML 时文本回退）、六目标齐全、`fail-fast: false`、每个 `upload-artifact` 显式 `retention-days: 1`、资产命名一致、Linux 不装 WebKitGTK/GTK 旧依赖、macOS 签名/公证为 secrets 条件步骤、只读权限不发布 Release |
| `.github/workflows/native-desktop.yml`（仓库根） | 独立六目标测试渠道 workflow：`workflow_dispatch` + `pull_request` + `push(main)` 路径触发 |

依赖：Python 3.9+（CI 用 3.12；本地 3.13 已测）。仅标准库；`check_workflow.py` 有 PyYAML 时做完整
YAML 解析，没有时自动退回文本结构检查。打包还需要目标系统自带的工具：Windows `makensis`（NSIS 3），
macOS `hdiutil` / `codesign` / `xcrun`，Linux `dpkg-deb`。Rust 工具链由 `dtolnay/rust-toolchain@stable`
提供（Slint/Slint-term 实际要求 Rust 1.97+，由 `desktop/` 的 `rust-version` 决定）。

## 2. 团队如何启用

1. **接入 `desktop/` 工程**：`desktop/Cargo.toml` 需要 `[package].name`（默认按 `jokershell-desktop`
   文档约定，也自动读取实际名称与 `[[bin]]` 名称），并且满足以下任一条件，否则 Cargo 会拒绝：
   - `desktop/` 被加入根 `Cargo.toml` 的 `[workspace] members`；或
   - `desktop/Cargo.toml` 声明自己的 `[workspace]`。
   脚本通过 `--manifest-path desktop/Cargo.toml` 兼容两种布局，构建产物统一放在 `target/native/<triple>/release/`。
2. **更新锁文件**：CI 的 `fetch` 使用 `--locked` 模式在线拉取依赖，后续 fmt/clippy/test/deps-check/build
   全部 `--offline --locked`。`desktop/` 的依赖变更必须提交对应 `Cargo.lock`（作为 workspace 成员时为根
   `Cargo.lock`；独立 workspace 时为 `desktop/Cargo.lock`），否则 `fetch --locked` 会明确失败。
3. **推送到 GitHub 后自动运行**：修改 `desktop/**`、`scripts/native/**`、`crates/**`、`Cargo.toml`、
   `Cargo.lock`、`.cargo/**`、`assets/**` 等路径会触发 PR/push(main)；也可在 Actions 页
   `workflow_dispatch` 手动触发。六目标并行、`fail-fast: false`、单目标超时 120 分钟。
4. **Runner 可用性**：矩阵沿用 `release.yml` 的托管 runner 名称；公共仓库或具备 Teams/Enterprise
   arm64 runner 的私有仓库可直接用。不可用时把 matrix 的 `os` 改成自托管标签：

   | 目标 | 默认 runner | 不可用时替换为 |
   |---|---|---|
   | Windows x86_64 | `windows-latest` | `[self-hosted, windows, x64]` |
   | Windows arm64 | `windows-11-arm` | `[self-hosted, windows, arm64]` |
   | macOS Intel x86_64 | `macos-15-intel` | `[self-hosted, macOS, x64]` |
   | macOS Apple Silicon arm64 | `macos-15` | `[self-hosted, macOS, arm64]` |
   | Linux x86_64 | `ubuntu-24.04` | `[self-hosted, linux, x64]` |
   | Linux arm64 | `ubuntu-24.04-arm` | `[self-hosted, linux, arm64]` |

5. **GitHub 仓库设置**：Settings → Actions → General → Artifact and log retention 需设为 **1 天**
   （与全局规则一致）。推送前在仓库根执行：

   ```powershell
   pwsh -NoProfile -File "$env:USERPROFILE\.config\opencode\bin\check-github-artifact-retention.ps1" -RepoPath E:\ai\jokershell
   ```

## 3. 六目标命令

所有命令在仓库根执行，`<triple>` 取以下之一：
`x86_64-pc-windows-msvc`、`aarch64-pc-windows-msvc`、`x86_64-apple-darwin`、`aarch64-apple-darwin`、
`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`。省略 `--target` 时默认本机 host target。

```bash
# 0) 检测 desktop/ 是否就绪（缺失时 ready=no，不报错；check/build/package 缺失时报错退出码 2）
python scripts/native/build.py detect
python scripts/native/build.py preflight --target <triple>   # CI 用 --github-output 写 GITHUB_OUTPUT

# 1) 本机/CI 构建流程（与 workflow 一致）
python scripts/native/build.py fetch  --target <triple> --locked
python scripts/native/build.py check  --target <triple> --locked --offline   # fmt + clippy -D warnings + tests
python scripts/native/build.py deps-check --target <triple> --locked --offline  # cargo tree 禁用 crate 审计
python scripts/native/build.py build  --target <triple> --locked --offline   # release，输出 target/native/<triple>/release/*
python scripts/native/build.py verify-binary --binary target/native/<triple>/release/JokerShell.exe

# 也支持 POSIX 包装（参数原样传给 build.py）
bash scripts/native/build.sh check --target <triple> --locked --offline

# 2) 打包与校验（必须在与目标平台一致的机器上执行；打包工具是平台专属的）
python scripts/native/package.py package --target <triple> --out-dir dist-out/native
python scripts/native/package.py verify  --target <triple> --out-dir dist-out/native
python scripts/native/package.py verify-checksums --dir dist-out/native
python scripts/native/package.py names --all --format json

# 3) 验收记录（六目标）
python scripts/native/collect_evidence.py list
python scripts/native/collect_evidence.py init --out-dir evidence/native
# 按实机证据编辑 evidence/native/<triple>.json（未测项保持 status=未测 / 结论=待验收）
python scripts/native/collect_evidence.py validate --dir evidence/native --require-all-six
python scripts/native/collect_evidence.py summary --dir evidence/native --format both --out evidence/native/summary --require-all-six

# 4) 内存采样（进程树；输出 JSON Lines；选项必须放在 --launch 之前，-- 之后是子进程命令）
python scripts/native/memory_sample.py --pid 1234 --json
python scripts/native/memory_sample.py --samples 3 --interval 2 --json --launch -- ./JokerShell
python scripts/native/memory_sample.py --selftest

# 5) 本地门禁（不依赖 push）
python scripts/native/check_workflow.py
python scripts/native/check_workflow.py --no-yaml   # 模拟没有 PyYAML 的文本回退
python scripts/native/test_packaging.py             # 六安装包/六便携包清单 + 数据目录包装 + 归档结构
```

CI 的环境策略：`RUST_BACKTRACE=1`、`CARGO_INCREMENTAL=0`、`CARGO_NET_RETRY=2`；先
`build.py fetch --locked` 在线抓取，再对 check/deps-check/build 使用 `--offline --locked`。
Linux 只安装 Slint + winit + Skia CPU 构建依赖（`libxkbcommon-dev`、`libxkbcommon-x11-dev`、
`libfontconfig1-dev`、`libfreetype-dev`、X11/xcb/Wayland/GL 头文件等），**不再安装**
`libwebkit2gtk-4.1-dev`、`libgtk-3-dev`、`libsoup-3.0-dev`、`libjavascriptcoregtk-4.1-dev`、
`libayatana-appindicator3-dev`、`librsvg2-dev`、`libxdo-dev` 等 Tauri 旧依赖。

### 本机构建命令（开发者）

```powershell
# Windows x64（在 x64 主机；ARM64 请在 ARM64 主机使用 aarch64-pc-windows-msvc）
python scripts/native/build.py detect
python scripts/native/build.py check --target x86_64-pc-windows-msvc --offline
python scripts/native/build.py build --target x86_64-pc-windows-msvc --offline
python scripts/native/build.py verify-binary --binary target/native/x86_64-pc-windows-msvc/release/JokerShell.exe
python scripts/native/package.py package --target x86_64-pc-windows-msvc --out-dir dist-out/native
python scripts/native/package.py verify  --target x86_64-pc-windows-msvc --out-dir dist-out/native
```

Linux/macOS 将 `--target` 换成对应 triple 即可；`package.py` 会拒绝在 Windows 主机上打包 Linux/macOS
目标（缺少 `dpkg-deb` / `hdiutil` / `codesign` 等平台工具）。仅做打包冒烟测试时可显式传
`--binary <path>` 并使用 `--formats portable`，但 `verify` 默认仍要求安装版与便携版齐全；本地无 NSIS
（`makensis`）时安装版打包会报明确错误。

## 4. 资产命名与打包约定

每个目标生成以下文件（`platform ∈ windows|macos|linux`，`arch ∈ x86_64|arm64`），artifact 名与
资产前缀同为 `JokerShell-native-<platform>-<arch>`：

| 平台/架构 | 安装包 | 便携包 | 其他 |
|---|---|---|---|
| Windows x86_64/arm64 | `JokerShell-native-windows-<arch>-setup.exe`（NSIS，当前用户安装，可选目录，创建开始菜单/桌面快捷方式与卸载项） | `JokerShell-native-windows-<arch>-portable.zip` | `-LICENSE.txt`、`-build-info.json`、`-SHA256SUMS.txt` |
| macOS Intel/Apple Silicon | `JokerShell-native-macos-<arch>.dmg`（内含 `JokerShell.app` + `Applications` 链接 + `LICENSE.txt`） | `JokerShell-native-macos-<arch>-portable.tar.gz` | 同上 |
| Linux x86_64/arm64 | `JokerShell-native-linux-<arch>.deb`（包名 `jokershell-native`；真实二进制 `/usr/lib/jokershell-native/jokershell-native`，`/usr/bin/jokershell-native` 为启动包装脚本） | `JokerShell-native-linux-<arch>-portable.tar.gz` | 同上 |

**数据目录与启动包装（2026-12-23 修复）**：

- 安装版不再写只读安装目录（Linux `/usr/bin/data`、macOS `Contents/MacOS/data`）：
  - Linux `.deb` 的 `/usr/bin/jokershell-native` 包装脚本默认传
    `--data-dir "${XDG_DATA_HOME:-$HOME/.local/share}/jokershell-native"`；
  - macOS `.app/Contents/MacOS/JokerShell` 为启动脚本，真实二进制为同目录
    `JokerShell-bin`，默认传 `--data-dir "$HOME/Library/Application Support/JokerShellNative"`；
    （未在 macOS 上实机验证 codesign/notarytool 对脚本主入口的处理，需 macOS runner 首跑复核）
  - Windows NSIS 开始菜单/桌面快捷方式传
    `--data-dir=$LOCALAPPDATA\JokerShellNative\data`（与旧版安装目录旁 `data/` 区分；卸载保留用户数据）。
- 三种包装都保留 `JSH_DATA_DIR`，且显式用户参数排在默认 `--data-dir` 之后
  （`main.rs` 解析后者覆盖前者），所以手动 `--data-dir` 仍然生效。
- 便携包（zip / tar.gz）布局、文件名和 `.portable` 标记保持不变，默认沿用可执行文件旁
  `data/`；显式 `--data-dir` 仍可用。`build-info.json` 新增 `data_dir_policy` 记录策略。
- 在线更新渠道隔离（`desktop/src/updater.rs`）：未标记的原生构建默认 `preview`，
  不访问正式 Release、`can_auto_update=false`；只有构建期 `JOKERSHELL_CHANNEL=stable`
  或显式运行时 `JSH_UPDATE_CHANNEL=stable` 才查询正式仓库，且只接受精确匹配
  `JokerShell-<platform>-<arch>...`、版本高于当前版本、平台/架构/渠道一致、
  HTTPS `SHA256SUMS.txt` 与 SHA-256 校验通过的资产（拒绝降级与预发布）。

- 便携包沿用旧版约定：内含可执行文件（Windows `JokerShell.exe`，macOS/Linux `JokerShell`）、
  `README.md`、`LICENSE`、可选的 `THIRD-PARTY-NOTICES*`/`NOTICE*` 以及 `.portable` 标记文件。
- 校验文件 `JokerShell-native-<platform>-<arch>-SHA256SUMS.txt` 为 `sha256sum` 兼容格式
  （`<64位hex><两空格><文件名>`），覆盖安装包、便携包、`-LICENSE.txt`、`-build-info.json`。可用
  `python scripts/native/package.py verify-checksums --dir dist-out/native` 或
  `sha256sum -c JokerShell-native-...-SHA256SUMS.txt` 校验。
- 与旧版 `release.yml` 资产名 `JokerShell-<platform>-<arch>-...` / `SHA256SUMS.txt` 兼容但互不覆盖；
  测试渠道不发布 GitHub Release，只上传 `retention-days: 1` 的 workflow artifact。
- `verify` 还会：检查安装包 magic（Windows `MZ`；macOS DMG 尾部 `koly`；Linux `!<arch>\n`）、
  便携包内必需文件与路径安全、便携包内二进制运行库导入不含 WebKit/WebView2/GTK/libsoup/
  JavaScriptCore（Windows 纯 Python PE 导入表解析；Linux `readelf -d` / `ldd`；macOS `otool -L`），
  以及 `deps-check` 用 `cargo tree` 确认依赖树没有 `tauri*`、`wry`、`tao`、`webkit2gtk*`、
  `javascriptcore-rs*`、`soup3*`、`gtk*`、`gdk*`、`webview2-com*` 等 crate。

## 5. macOS 签名 / 公证（可选，受保护 secrets）

workflow 中签名/公证全部为条件步骤：secrets 映射到 job 级 env（GitHub 不允许在 `if:` 里直接引用
secrets），未配置或 fork PR 时 env 为空，步骤跳过并生成未签名测试包，`build-info.json` 记录
`signed: false` / `notarized: false`。启用请在仓库 Settings → Secrets and variables → Actions 配置：

| Secret | 说明 |
|---|---|
| `MACOS_CERT_P12_B64` | Developer ID Application 证书 + 私钥 `.p12` 的 base64 |
| `MACOS_CERT_PASSWORD` | `.p12` 导出密码 |
| `MACOS_SIGN_IDENTITY` | `security find-identity` 中的签名身份名称，如 `Developer ID Application: ...` |
| `MACOS_NOTARY_APPLE_ID` | Apple ID（公证；需与下面两项同时配置） |
| `MACOS_NOTARY_TEAM_ID` | Apple Developer Team ID |
| `MACOS_NOTARY_PASSWORD` | App 专用密码（app-specific password） |

配置后 `package.py` 依次：导入临时 keychain（workflow 步骤）→ `codesign` 签二进制与 `.app` →
生成 DMG → `codesign` 签 DMG → 若三项公证 secrets 齐全则 `xcrun notarytool submit --wait` 并
`xcrun stapler staple`。只配置部分公证 secrets 会明确报错，不会静默跳过。完成后 workflow 清理 keychain。
本地可用 `--no-sign` 强制不签名；本地 `MACOS_SIGN_IDENTITY`/`MACOS_NOTARY_*` 直接读环境变量。

## 6. 验收记录与内存采样口径

- `docs/11-slint-acceptance.csv` 是字段模板与六目标行来源；`collect_evidence.py init` 每个目标生成
  `<triple>.json`，默认 `结论=待验收`、六个验证项（`build-startup`、`platform-matrix`、`input-visual`、
  `performance`、`install-upgrade-rollback`、`stability`）状态全部为 `未测`。
- 校验规则：`结论=通过` 时必须填满所有必填模板字段（里程碑、平台负责人、基线包、候选提交与锁文件、
  系统与设备、显示环境、渲染器、双版本构建与启动、本轮功能、视觉对照、输入与终端、性能原始记录、
  安装升级与回退、证据链接、测试签字、产品签字），且验证项必须全部是 `通过`（带 evidence）或
  `不适用`（带 note 理由）；任何 `未测/失败/阻塞`、占位符（空、`待填`、`TBD` 等）或缺少签字都会
  判为违规。即便结论仍是 `待验收`，把验证项标成 `通过` 却没有 evidence 也会被拒绝。
  `结论=失败/阻塞` 或 `不适用` 必须填写 `差异或阻塞原因`。`init` 默认拒绝覆盖已存在记录（需 `--force`）。
- `summary` 只在存在违规或 `--require-all-six` 且缺目标时返回非零；摘要明确区分缺失、待验收与通过。
- 内存采样口径（对应路线图 §7）：
  - Windows：进程树私有提交量，`GetProcessMemoryInfo(PrivateUsage)` 字节；失败时整体退回
    PowerShell `Get-Process.PrivateMemorySize64`，输出 `fallback: true` 与 warnings。
  - Linux：`/proc/<pid>/smaps_rollup` 的 `Pss:`（kB→bytes）；内核缺少 rollup 时退回
    `/proc/<pid>/smaps` 逐段求和 `Pss:`（同口径，标注 fallback）。权限不足或进程消失会明确报错。
  - macOS：优先 `footprint -p <pid>` 的 `phys_footprint`；命令不可用/解析失败时退回
    `ps -o rss=`（KiB），此时 `metric` 变为 `rss_fallback_bytes`、`fallback: true` 并带显式警告——
    **RSS 不等于 physical footprint，不能与前两者直接混用**；两者都失败则报错退出码 2。
  - 工具不提供统一的“自动换算”，采样结果以 bytes 为准并在摘要中给出 MiB；8 小时稳定性与多会话
    场景需要按路线图重复采样并保存原始输出。

## 7. 已知限制与本地验证边界

- **六目标未在 GitHub runner 上实跑**：本轮只在 Windows x64 本机验证了脚本逻辑与现存 `desktop/`
  的冒烟（fmt/clippy/test、`deps-check` 266 个 crate 无禁用项、Release 构建、便携 ZIP、校验和、
  `verify-binary` 29 个 PE 导入无禁用项、`memory_sample.py` 单进程/进程树采样），其余五目标
  （Windows ARM64、macOS 双架构、Linux 双架构）未在本机运行。
- **原生入口合入后**，`build.py check` 的 Release/测试可能需要额外系统库或显示环境（Slint 窗口测试），
  需按实际报错补充 CI 依赖；Linux `deb` 的 `Depends` 当前为静态清单
  （`libc6, libxkbcommon0, libfontconfig1, libfreetype6, libx11-6, libxcb1, libwayland-client0, libgl1`），
  应由 G02/平台负责人结合 `readelf` 结果复核；Linux 最低 glibc/发行版、macOS 最低系统（暂沿用
  10.15/11.0）待 M0 实机确认。
- 安装包为测试渠道简化实现：Windows NSIS 仅当前用户安装（`$LOCALAPPDATA\Programs\JokerShellNative`，
  可选目录 + 卸载项）；macOS `.app` bundle id 为 `com.jokershell.native.test`；Linux 包名/二进制为
  `jokershell-native`，与正式版安装路径隔离。正式版兼容标识（`com.jokershell.app`、在线更新器资产
  约定、防降级/错误架构拒绝安装）属于路线图 G02，尚未实现；测试渠道不写正式更新源。
- **签名/公证未实测**：仓库/本机没有签名 secrets；macOS `codesign`/`notarytool` 路径代码已写但未在
  macOS 上执行，需在配置 secrets 的 macOS runner 上首次验证。Windows ARM64 原生运行、macOS 双架构、
  Linux X11/Wayland 与 ARM64 runner 均未在本机验证。
- 打包工具依赖：本机 Windows 未安装真实 `makensis`，NSIS 安装器仅通过临时 fake `makensis` stub
  校验了生成脚本（OutFile、MUI license 页、卸载器/注册表项、`File` 路径）并走通
  `package.py package`→`verify`→`verify-checksums`；真实 NSIS 编译由 CI 的 `Ensure NSIS` 步骤保证
  （runner 已装 NSIS 或 `choco`，否则尝试 `winget`，再否则明确失败）。`dpkg-deb` / `hdiutil` /
  `codesign` 路径未在本机执行，首次在对应 runner 运行时需复核。
- **Runner 镜像首次运行注意**：`actions/setup-python@v5` 在 `windows-11-arm` 等较新 arm64 runner 上
  是否可用需首次运行确认；不可用时改用已预装 Python 3.9+ 的自托管 runner（确保 `python` 在 PATH）
  或移除 setup-python 步骤依赖镜像预装 Python。Windows ARM64 runner 若既无 NSIS 也无 `choco`/`winget`，
  会明确失败，需要自托管 runner 预装 NSIS 3.x。
- 许可证：当前仅打包仓库根 `LICENSE`（MIT）；Slint 商业/GPL/ royalty-free 许可与第三方字体/图标
  `THIRD-PARTY-NOTICES` 尚未落地（路线图 M0 核查项），`copy_notices` 会在文件出现后自动打入包内。
- 验收记录与内存采样脚本不会自动启动被测应用或生成真实性能数字；所有 `通过` 必须由平台负责人
  在对应架构实机/图形会话取证后填写。Windows 私有提交量已在本机实测；Linux PSS 与 macOS
  physical footprint 仅通过 `--selftest` 的解析用例验证，未在真实 Linux/macOS 上运行。
- 运行过 `check-github-artifact-retention.ps1`：工作流文件通过（2 个 workflow 共 2 个 upload 步骤、
  0 违规），但因本机无 `GITHUB_TOKEN`/`GH_TOKEN`，仓库默认 artifact retention 是否为 1 天需在
  GitHub 仓库 Settings 手动确认/设置。
