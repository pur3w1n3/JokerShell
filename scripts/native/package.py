#!/usr/bin/env python3
"""Package JokerShell native (Rust + Slint) test-channel artifacts.

Produces the six-target installers / portable packages following the existing
release naming convention, but under the independent `JokerShell-native-...`
prefix so a test run can never overwrite production `JokerShell-...` assets:

  Windows x86_64/arm64 : JokerShell-native-windows-<arch>-setup.exe (NSIS)
                         JokerShell-native-windows-<arch>-portable.zip
  macOS   x86_64/arm64 : JokerShell-native-macos-<arch>.dmg (contains JokerShell.app)
                         JokerShell-native-macos-<arch>-portable.tar.gz
  Linux   x86_64/arm64 : JokerShell-native-linux-<arch>.deb
                         JokerShell-native-linux-<arch>-portable.tar.gz

Also emitted per target: `-LICENSE.txt`, `-build-info.json` and
`-SHA256SUMS.txt` (sha256sum-compatible format, two-space separator).

Desktop workspace (`desktop/`) is optional only when `--binary PATH` is passed
explicitly for packaging smoke tests. Otherwise a missing `desktop/Cargo.toml`
or missing release binary produces a clear ERROR and exit code 2.

Commands:
  python scripts/native/package.py names [--all] [--target T] [--format json|text]
  python scripts/native/package.py package --target T [--out-dir DIR] [--formats installer,portable]
  python scripts/native/package.py verify  --target T [--out-dir DIR] [--no-binary-deps]
  python scripts/native/package.py verify-checksums [--dir DIR]
"""
from __future__ import annotations

import argparse
import base64
import json
import os
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))

from common import (  # noqa: E402
    ASSET_PREFIX,
    DEFAULT_OUT_DIR,
    REPO_ROOT,
    TARGET_ORDER,
    NativeError,
    all_names_json,
    asset_names,
    check_binary_runtime_deps,
    get_target,
    git_commit,
    host_arch,
    host_matches_target,
    host_platform,
    inspect_desktop,
    locate_built_binary,
    native_version,
    rel,
    require_host_target,
    sha256_file,
    utc_now,
)

BUILD_INFO_SCHEMA = "jokershell-native-build-info/v1"
DEB_PACKAGE = "jokershell-native"
DEB_BINARY = "jokershell-native"
DEB_ARCH = {"x86_64": "amd64", "arm64": "arm64"}
DEB_DEPENDS = (
    "libc6, libxkbcommon0, libfontconfig1, libfreetype6, libx11-6, libxcb1, "
    "libwayland-client0, libgl1"
)
DEFAULT_MACOS_BUNDLE_ID = "com.jokershell.native.test"
NOTARY_ENV = ("MACOS_NOTARY_APPLE_ID", "MACOS_NOTARY_TEAM_ID", "MACOS_NOTARY_PASSWORD")
NOTARY_PROFILE_ENV = "MACOS_NOTARY_KEYCHAIN_PROFILE"

# Data-directory wrappers (no write inside /usr or the signed .app bundle).
LINUX_REAL_BINARY = "/usr/lib/jokershell-native/jokershell-native"
LINUX_DATA_DIR_EXPR = "${XDG_DATA_HOME:-$HOME/.local/share}/jokershell-native"
MACOS_REAL_BINARY = "JokerShell-bin"
MACOS_LAUNCHER = "JokerShell"
MACOS_DATA_DIR_EXPR = "$HOME/Library/Application Support/JokerShellNative"
WINDOWS_DATA_DIR_NSIS = r"$LOCALAPPDATA\JokerShellNative\data"


# ---------------------------------------------------------------------------
# Small utilities
# ---------------------------------------------------------------------------

def resolve_target(value: Optional[str]) -> str:
    triple = value or require_host_target()
    get_target(triple)
    return triple


def write_text_crlf_safe(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="\n") as handle:
        handle.write(text)


def tool_run(cmd: Sequence[Any], quiet: bool = False) -> subprocess.CompletedProcess:
    args = [str(part) for part in cmd]
    if not quiet:
        print("+ " + " ".join(args), flush=True)
    try:
        cp = subprocess.run(
            args,
            cwd=str(REPO_ROOT),
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
    except FileNotFoundError as exc:
        raise NativeError(f"required packaging tool not found: {args[0]}") from exc
    if cp.returncode != 0:
        combined = ((cp.stdout or "") + "\n" + (cp.stderr or "")).strip()
        tail = "\n".join(combined.splitlines()[-20:])
        label = " ".join(args[:3]) if quiet else " ".join(args)
        raise NativeError(f"tool failed (exit {cp.returncode}): {label}\n{tail}")
    return cp


def portable_binary_name(spec: Any) -> str:
    return "JokerShell.exe" if spec.platform == "windows" else "JokerShell"


def linux_launcher_script() -> str:
    """POSIX launcher installed at /usr/bin/jokershell-native for the .deb.

    Keeps the legacy `--data-dir`/`JSH_DATA_DIR` override semantics, but defaults
    installed runs to the per-user XDG data directory so the app never writes to
    `/usr/bin/data` (unwritable for normal users). Explicit user arguments come
    after the default `--data-dir`, so a later `--data-dir` in "$@" wins.
    """
    return (
        "#!/bin/sh\n"
        "# JokerShell native test channel launcher (installed .deb).\n"
        "set -eu\n"
        f'exec_bin="{LINUX_REAL_BINARY}"\n'
        'if [ ! -x "$exec_bin" ]; then\n'
        '  echo "jokershell-native: missing $exec_bin" >&2\n'
        "  exit 127\n"
        "fi\n"
        'if [ -n "${JSH_DATA_DIR:-}" ]; then\n'
        '  exec "$exec_bin" "$@"\n'
        "fi\n"
        'if [ -n "${XDG_DATA_HOME:-}" ]; then\n'
        '  data_root="$XDG_DATA_HOME"\n'
        'elif [ -n "${HOME:-}" ]; then\n'
        '  data_root="$HOME/.local/share"\n'
        "else\n"
        '  echo "jokershell-native: HOME is unset; set XDG_DATA_HOME, JSH_DATA_DIR or pass --data-dir" >&2\n'
        "  exit 2\n"
        "fi\n"
        'exec "$exec_bin" --data-dir "$data_root/jokershell-native" "$@"\n'
    )


def macos_launcher_script() -> str:
    """Launcher script placed at JokerShell.app/Contents/MacOS/JokerShell.

    The real Mach-O binary is `JokerShell-bin` in the same directory. Installed
    runs default to `~/Library/Application Support/JokerShellNative` instead of
    the read-only signed bundle (`Contents/MacOS/data`). `JSH_DATA_DIR` and an
    explicit trailing `--data-dir` keep working (portable archives still ship the
    raw `JokerShell` binary next to `.portable`).
    """
    return (
        "#!/bin/sh\n"
        "# JokerShell native test channel launcher (installed .app bundle).\n"
        "set -eu\n"
        'here="$(cd "$(dirname "$0")" && pwd)"\n'
        f'real="$here/{MACOS_REAL_BINARY}"\n'
        'if [ ! -x "$real" ]; then\n'
        '  echo "JokerShell: missing executable $real" >&2\n'
        "  exit 127\n"
        "fi\n"
        'if [ -n "${JSH_DATA_DIR:-}" ]; then\n'
        '  exec "$real" "$@"\n'
        "fi\n"
        'if [ -n "${HOME:-}" ]; then\n'
        '  exec "$real" --data-dir "$HOME/Library/Application Support/JokerShellNative" "$@"\n'
        "fi\n"
        'if [ -n "${TMPDIR:-}" ]; then\n'
        '  exec "$real" --data-dir "${TMPDIR%/}/JokerShellNative" "$@"\n'
        "fi\n"
        'echo "JokerShell: HOME is unset; set JSH_DATA_DIR or pass --data-dir" >&2\n'
        "exit 2\n"
    )


def data_dir_policy(spec: Any) -> Dict[str, str]:
    """Documented per-target data directory policy (recorded in build-info.json)."""
    if spec.platform == "windows":
        return {
            "installed": r"shortcut passes --data-dir=%LOCALAPPDATA%\JokerShellNative\data",
            "portable": "exe-adjacent data/ in extracted .portable archive; --data-dir override",
        }
    if spec.platform == "macos":
        return {
            "installed": "~/" + "Library/Application Support/JokerShellNative",
            "portable": "exe-adjacent data/ in extracted .portable archive; --data-dir override",
        }
    return {
        "installed": "${XDG_DATA_HOME:-$HOME/.local/share}/jokershell-native",
        "portable": "exe-adjacent data/ in extracted .portable archive; --data-dir override",
    }


def collect_docs() -> Dict[str, Any]:
    license_path = REPO_ROOT / "LICENSE"
    readme_path = REPO_ROOT / "README.md"
    if not license_path.is_file():
        raise NativeError(f"required license file missing: {rel(license_path)}")
    if not readme_path.is_file():
        raise NativeError(f"required README missing: {rel(readme_path)}")
    notices: List[Path] = []
    for pattern in ("THIRD-PARTY-NOTICES*", "NOTICE*"):
        for path in sorted(REPO_ROOT.glob(pattern)):
            if path.is_file() and path not in notices:
                notices.append(path)
    return {"license": license_path, "readme": readme_path, "notices": notices}


def collect_signing_config(no_sign: bool, platform_name: str) -> Dict[str, Any]:
    cfg: Dict[str, Any] = {
        "sign_identity": None,
        "notarize": False,
        "notary": {},
        "signed": False,
        "notarized": False,
        "requested": False,
        "note": "",
    }
    if platform_name != "macos":
        cfg["note"] = "not applicable (non-macOS target)"
        return cfg
    if no_sign:
        cfg["note"] = "signing/notarization disabled by --no-sign"
        return cfg
    identity = os.environ.get("MACOS_SIGN_IDENTITY", "").strip()
    notary = {key: os.environ.get(key, "").strip() for key in NOTARY_ENV}
    present = [key for key in NOTARY_ENV if notary[key]]
    profile = os.environ.get(NOTARY_PROFILE_ENV, "").strip()
    if not identity:
        if present or profile:
            extra = present + ([NOTARY_PROFILE_ENV] if profile else [])
            raise NativeError(
                "macOS notarization secrets are set without MACOS_SIGN_IDENTITY: "
                + ", ".join(extra)
            )
        cfg["note"] = (
            "MACOS_SIGN_IDENTITY not set; unsigned test-channel artifact "
            "(not for production or Gatekeeper-trusted distribution)"
        )
        return cfg
    if profile:
        notarize = True
        notary_payload: Dict[str, Any] = {"keychain_profile": profile}
    else:
        if present and len(present) != len(NOTARY_ENV):
            missing = [key for key in NOTARY_ENV if not notary[key]]
            raise NativeError(
                "incomplete macOS notarization secrets; set all of "
                + ", ".join(NOTARY_ENV)
                + " or none; missing: "
                + ", ".join(missing)
            )
        notarize = bool(present)
        notary_payload = notary
    cfg.update(
        sign_identity=identity,
        notarize=notarize,
        notary=notary_payload,
        requested=True,
        note="signed" + (" and notarized" if notarize else " (notarization secrets absent)"),
    )
    return cfg


def signing_for_build_info(signing: Dict[str, Any]) -> Dict[str, Any]:
    """Copy signing config for build-info.json without leaking notary passwords."""
    redacted: Dict[str, Any] = dict(signing)
    notary = signing.get("notary")
    if isinstance(notary, dict):
        redacted["notary"] = {
            key: ("<redacted>" if key == "MACOS_NOTARY_PASSWORD" else value)
            for key, value in notary.items()
        }
    return redacted


def find_optional_icon(arg_value: Optional[str], suffix: str) -> Optional[Path]:
    if arg_value:
        path = Path(arg_value)
        if not path.is_file():
            raise NativeError(f"--icon file not found: {arg_value}")
        return path
    candidates = [
        REPO_ROOT / "assets" / "icons" / f"icon{suffix}",
        REPO_ROOT / "assets" / "native" / f"icon{suffix}",
        REPO_ROOT / "assets" / "icons" / f"jokershell{suffix}",
        REPO_ROOT / "desktop" / "icons" / f"icon{suffix}",
    ]
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def copy_notices(notices: Sequence[Path], dest_dir: Path) -> List[str]:
    names: List[str] = []
    for notice in notices:
        target = dest_dir / notice.name
        shutil.copy2(notice, target)
        names.append(notice.name)
    return names


# ---------------------------------------------------------------------------
# Portable archives
# ---------------------------------------------------------------------------

def build_portable(spec: Any, binary: Path, docs: Dict[str, Any], out_path: Path, tmp_root: Path) -> None:
    stage = tmp_root / "portable"
    stage.mkdir(parents=True, exist_ok=True)
    binary_name = portable_binary_name(spec)
    shutil.copy2(binary, stage / binary_name)
    if spec.platform != "windows":
        os.chmod(stage / binary_name, 0o755)
    shutil.copy2(docs["readme"], stage / "README.md")
    shutil.copy2(docs["license"], stage / "LICENSE")
    copy_notices(docs["notices"], stage)
    (stage / ".portable").write_bytes(b"")

    items = sorted(stage.iterdir(), key=lambda p: p.name)
    if spec.platform == "windows":
        with zipfile.ZipFile(out_path, "w", compression=zipfile.ZIP_DEFLATED) as archive:
            for item in items:
                archive.write(item, arcname=item.name)
    else:
        with tarfile.open(out_path, "w:gz") as archive:
            for item in items:
                archive.add(str(item), arcname=item.name, recursive=False)
    if not out_path.is_file() or out_path.stat().st_size == 0:
        raise NativeError(f"failed to create portable archive: {out_path}")


# ---------------------------------------------------------------------------
# Windows NSIS installer
# ---------------------------------------------------------------------------

def find_makensis() -> str:
    found = shutil.which("makensis")
    if found:
        return found
    candidates: List[Path] = []
    for env_key in ("ProgramFiles(x86)", "ProgramFiles"):
        base = os.environ.get(env_key)
        if base:
            candidates.append(Path(base) / "NSIS" / "makensis.exe")
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    raise NativeError(
        "makensis (NSIS 3.x) not found on PATH or in Program Files\\NSIS. "
        "Install NSIS (e.g. `choco install nsis -y`) before packaging on Windows."
    )


def nsis_str(value: str) -> str:
    return '"' + str(value).replace("$", "$$").replace('"', '$\\"') + '"'


WAIT_PID_ENV = "JOKERSHELL_WAIT_PID"
STOP_IMAGE_ENV = "JOKERSHELL_STOP_IMAGE"
STOP_DIR_ENV = "JOKERSHELL_STOP_DIR"
NSIS_WAIT_PID_TICKS = 180  # 45s: wait for the updater's own PID to exit after user confirms quit.
NSIS_WAIT_POLITE_TICKS = 24  # 6s: let an already-exiting app finish before taskkill.
NSIS_WAIT_CLOSE_TICKS = 12  # 3s: wait after graceful taskkill before forced fallback.


def nsis_scoped_stop_script() -> str:
    """PowerShell helper that stops only processes whose executable lives in $INSTDIR.

    Legacy 0.0.4 used a generic image name `app.exe`; matching by full directory
    prevents killing unrelated third-party processes with the same name.
    """
    return "\n".join(
        [
            "$ErrorActionPreference = 'SilentlyContinue'",
            "$dir = $env:JOKERSHELL_STOP_DIR",
            "$name = $env:JOKERSHELL_STOP_IMAGE",
            "if (-not $dir -or -not $name) { exit 0 }",
            "$dir = $dir.TrimEnd('\\')",
            "function Get-JshTargets {",
            "  Get-Process | Where-Object {",
            "    ($_.ProcessName + '.exe') -ieq $name -and $_.Path -and",
            "    ([IO.Path]::GetDirectoryName($_.Path).TrimEnd('\\') -ieq $dir)",
            "  }",
            "}",
            "$targets = @(Get-JshTargets)",
            "foreach ($p in $targets) { try { [void]$p.CloseMainWindow() } catch {} }",
            "if ($targets.Count -gt 0) { Start-Sleep -Milliseconds 1500 }",
            "$targets = @(Get-JshTargets)",
            "foreach ($p in $targets) { try { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } catch {} }",
            "exit 0",
        ]
    )


def nsis_scoped_stop_encoded_command() -> str:
    return base64.b64encode(nsis_scoped_stop_script().encode("utf-16-le")).decode("ascii")


SCOPED_STOP_MACRO = f"""
!macro ScopedStopProcessBody
  System::Call 'Kernel32::SetEnvironmentVariableW(t "{STOP_DIR_ENV}", t "$INSTDIR")'
  System::Call 'Kernel32::SetEnvironmentVariableW(t "{STOP_IMAGE_ENV}", t "$StopImage")'
  nsExec::ExecToStack 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -EncodedCommand {nsis_scoped_stop_encoded_command()}'
  Pop $0
  Pop $1
!macroend
"""


def nsis_script(
    version: str,
    out_path: Path,
    stage: Path,
    install_files: Sequence[str],
) -> str:
    """Generate the NSIS installer script with in-place overwrite & /P /UPDATE /R support."""
    file_lines = "\n".join(f"  File {nsis_str(str(stage / name))}" for name in install_files)
    delete_lines = "\n".join(f'  Delete "$INSTDIR\\{name}"' for name in install_files)
    uninstall_key = "JokerShell"
    app_key = "Software\\JokerShell"
    return f"""Unicode true
SetCompressor /SOLID lzma
!include "MUI2.nsh"
!include "FileFunc.nsh"
!insertmacro GetParameters
!insertmacro GetOptions

Var IsUpdateMode
Var IsPassiveMode
Var ShouldRelaunch
Var WaitPid
Var LoopCount
Var StopImage
Var WaitTicks

Name "JokerShell"
OutFile {nsis_str(str(out_path))}
InstallDir "$LOCALAPPDATA\\Programs\\JokerShell"
InstallDirRegKey HKCU {nsis_str(app_key)} "InstallDir"
RequestExecutionLevel user

{SCOPED_STOP_MACRO}
Function StopScopedProcess
  !insertmacro ScopedStopProcessBody
FunctionEnd

Function un.StopScopedProcess
  !insertmacro ScopedStopProcessBody
FunctionEnd

; 等待更新器传入的旧应用 PID 自然退出（最多 45 秒）。超时说明用户取消了退出或
; 退出流程卡住：直接中止安装，绝不强制结束进程或覆盖安装。
Function WaitForPidExit
  StrCpy $LoopCount 0
  wait_pid_loop:
    nsExec::ExecToStack 'cmd /c tasklist /FI "PID eq $WaitPid" /FI "IMAGENAME eq JokerShell.exe" /NH /FO CSV | findstr /I /C:"JokerShell.exe" >nul'
    Pop $0
    Pop $1
    StrCmp $0 "0" 0 wait_pid_done
    IntOp $LoopCount $LoopCount + 1
    IntCmp $LoopCount {NSIS_WAIT_PID_TICKS} wait_pid_timeout wait_pid_sleep wait_pid_timeout
  wait_pid_sleep:
    Sleep 250
    Goto wait_pid_loop
  wait_pid_timeout:
    StrCpy $WaitPid "TIMEOUT"
  wait_pid_done:
FunctionEnd

; 按镜像名等待进程自然退出，最多 $WaitTicks * 250ms。
Function WaitForImageExit
  StrCpy $LoopCount 0
  wait_image_loop:
    nsExec::ExecToStack 'cmd /c tasklist /FI "IMAGENAME eq $StopImage" /NH /FO CSV | findstr /I /C:"$StopImage" >nul'
    Pop $0
    Pop $1
    StrCmp $0 "0" 0 wait_image_done
    IntOp $LoopCount $LoopCount + 1
    IntCmp $LoopCount $WaitTicks wait_image_done wait_image_sleep wait_image_done
  wait_image_sleep:
    Sleep 250
    Goto wait_image_loop
  wait_image_done:
FunctionEnd

Function .onInit
  SetShellVarContext current
  StrCpy $IsUpdateMode "0"
  StrCpy $IsPassiveMode "0"
  StrCpy $ShouldRelaunch "0"
  ${{GetParameters}} $0
  ClearErrors
  ${{GetOptions}} $0 "/UPDATE" $1
  IfErrors +2 0
    StrCpy $IsUpdateMode "1"
  ClearErrors
  ${{GetOptions}} $0 "/P" $1
  IfErrors +2 0
    StrCpy $IsPassiveMode "1"
  ClearErrors
  ${{GetOptions}} $0 "/R" $1
  IfErrors +2 0
    StrCpy $ShouldRelaunch "1"
  StrCpy $WaitPid ""
  ReadEnvStr $WaitPid "{WAIT_PID_ENV}"
  StrCmp $WaitPid "" init_wait_done 0
  IntOp $0 $WaitPid + 0
  StrCmp $0 $WaitPid init_wait_pid_valid 0
    StrCpy $WaitPid ""
    Goto init_wait_done
  init_wait_pid_valid:
    Call WaitForPidExit
    StrCmp $WaitPid "TIMEOUT" 0 init_wait_done
      Abort
  init_wait_done:
FunctionEnd

Function SkipIfUpdateOrPassive
  StrCmp $IsUpdateMode "1" skip_page
  StrCmp $IsPassiveMode "1" skip_page
  Return
  skip_page:
    Abort
FunctionEnd

!define MUI_ABORTWARNING
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfUpdateOrPassive
!insertmacro MUI_PAGE_WELCOME
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfUpdateOrPassive
!insertmacro MUI_PAGE_LICENSE {nsis_str(str(stage / "LICENSE"))}
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfUpdateOrPassive
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfUpdateOrPassive
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "JokerShell" SecMain
  SetShellVarContext current
  ; 原地覆盖安装：绝不先卸载旧版，完整保留用户数据目录。
  SetOverwrite on
  ; 先等待旧 JokerShell.exe 自然退出（最多 6 秒），避免打断正在保存/确认退出的应用；
  ; 若仍占用文件，先礼貌请求关闭并再等 3 秒，最后才强制结束。
  StrCpy $StopImage "JokerShell.exe"
  StrCpy $WaitTicks {NSIS_WAIT_POLITE_TICKS}
  Call WaitForImageExit
  nsExec::ExecToStack 'taskkill /IM JokerShell.exe /T'
  Pop $0
  Pop $1
  StrCpy $WaitTicks {NSIS_WAIT_CLOSE_TICKS}
  Call WaitForImageExit
  nsExec::ExecToStack 'taskkill /F /IM JokerShell.exe /T'
  Pop $0
  Pop $1
  Sleep 200
  ; 旧版 0.0.4 的 app.exe：仅结束安装目录内的旧进程（按可执行文件目录精确匹配），
  ; 绝不按通用镜像名 app.exe 全机 taskkill，避免误杀其它软件进程。
  StrCpy $StopImage "app.exe"
  Call StopScopedProcess

  SetOutPath "$INSTDIR"
  ; 清理旧版 0.0.4 安装目录残留的 app.exe，统一保留 JokerShell.exe。
  Delete "$INSTDIR\\app.exe"
{file_lines}
  WriteUninstaller "$INSTDIR\\Uninstall.exe"
  CreateDirectory "$LOCALAPPDATA\\JokerShellNative\\data"
  WriteRegStr HKCU {nsis_str(app_key)} "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{uninstall_key}" "DisplayName" "JokerShell"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{uninstall_key}" "DisplayVersion" {nsis_str(version)}
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{uninstall_key}" "Publisher" "JokerShell"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{uninstall_key}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{uninstall_key}" "UninstallString" '"$INSTDIR\\Uninstall.exe"'
  WriteRegDWORD HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{uninstall_key}" "NoModify" 1
  WriteRegDWORD HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{uninstall_key}" "NoRepair" 1
  CreateDirectory "$SMPROGRAMS\\JokerShell"
  CreateShortCut "$SMPROGRAMS\\JokerShell\\JokerShell.lnk" "$INSTDIR\\JokerShell.exe" '"--data-dir={WINDOWS_DATA_DIR_NSIS}"'
  CreateShortCut "$DESKTOP\\JokerShell.lnk" "$INSTDIR\\JokerShell.exe" '"--data-dir={WINDOWS_DATA_DIR_NSIS}"'

  ; 在线覆盖更新带 /R 时自动拉起新版；/UPDATE 或 /P 时自动关闭安装窗口。
  StrCmp $IsUpdateMode "1" 0 +2
    SetAutoClose true
  StrCmp $IsPassiveMode "1" 0 +2
    SetAutoClose true
  StrCmp $ShouldRelaunch "1" 0 +2
    Exec '"$INSTDIR\\JokerShell.exe" "--data-dir={WINDOWS_DATA_DIR_NSIS}"'
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  ; 卸载前仅结束安装目录内正在运行的本产品进程（含旧版 app.exe），
  ; 避免文件占用或误杀其它目录/第三方的同名进程。
  StrCpy $StopImage "JokerShell.exe"
  Call un.StopScopedProcess
  StrCpy $StopImage "app.exe"
  Call un.StopScopedProcess
{delete_lines}
  Delete "$INSTDIR\\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\\JokerShell\\JokerShell.lnk"
  RMDir "$SMPROGRAMS\\JokerShell"
  Delete "$DESKTOP\\JokerShell.lnk"
  DeleteRegKey HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{uninstall_key}"
  DeleteRegKey HKCU {nsis_str(app_key)}
  ; User data under $LOCALAPPDATA\\JokerShellNative\\data is intentionally retained on uninstall.
SectionEnd
"""


def build_nsis(
    spec: Any,
    binary: Path,
    version: str,
    docs: Dict[str, Any],
    out_path: Path,
    tmp_root: Path,
) -> Dict[str, Any]:
    makensis = find_makensis()
    stage = tmp_root / "nsis-stage"
    stage.mkdir(parents=True, exist_ok=True)
    shutil.copy2(binary, stage / "JokerShell.exe")
    shutil.copy2(docs["readme"], stage / "README.md")
    shutil.copy2(docs["license"], stage / "LICENSE")
    notice_names = copy_notices(docs["notices"], stage)

    install_files = ["JokerShell.exe", "README.md", "LICENSE"] + notice_names
    script = nsis_script(version, out_path, stage, install_files)
    script_path = tmp_root / "installer.nsi"
    write_text_crlf_safe(script_path, script)
    tool_run([makensis, "/V2", str(script_path)])
    if not out_path.is_file() or out_path.stat().st_size == 0:
        raise NativeError(f"NSIS did not produce expected installer: {out_path}")
    return {
        "tool": "makensis",
        "license_page": True,
        "uninstaller": True,
        "shortcut_data_dir": WINDOWS_DATA_DIR_NSIS,
    }


# ---------------------------------------------------------------------------
# macOS .app + DMG (+ optional signing/notarization)
# ---------------------------------------------------------------------------

def build_dmg(
    spec: Any,
    binary: Path,
    version: str,
    docs: Dict[str, Any],
    out_path: Path,
    tmp_root: Path,
    bundle_id: str,
    icon_arg: Optional[str],
    signing: Dict[str, Any],
    is_release: bool = False,
) -> Dict[str, Any]:
    hdiutil = shutil.which("hdiutil")
    if not hdiutil:
        raise NativeError("hdiutil not found: DMG packaging must run on a macOS host")
    app_dir = tmp_root / "dmg-stage" / "JokerShell.app"
    contents = app_dir / "Contents"
    macos_dir = contents / "MacOS"
    resources = contents / "Resources"
    macos_dir.mkdir(parents=True, exist_ok=True)
    resources.mkdir(parents=True, exist_ok=True)

    # Real Mach-O binary stays inside Contents/MacOS; a small launcher script
    # named by CFBundleExecutable passes a writable Application Support data dir.
    app_binary = macos_dir / MACOS_REAL_BINARY
    shutil.copy2(binary, app_binary)
    os.chmod(app_binary, 0o755)
    launcher = macos_dir / MACOS_LAUNCHER
    write_text_crlf_safe(launcher, macos_launcher_script())
    os.chmod(launcher, 0o755)
    shutil.copy2(docs["readme"], resources / "README.md")
    shutil.copy2(docs["license"], resources / "LICENSE")
    copy_notices(docs["notices"], resources)

    plist: Dict[str, Any] = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": "JokerShell" if is_release else "JokerShell Native (Test)",
        "CFBundleExecutable": "JokerShell",
        "CFBundleIdentifier": bundle_id,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "JokerShell" if is_release else "JokerShell Native",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "LSMinimumSystemVersion": spec.min_macos or "11.0",
        "NSHighResolutionCapable": True,
        "NSPrincipalClass": "NSApplication",
    }
    icon_path = find_optional_icon(icon_arg, ".icns")
    if icon_path:
        shutil.copy2(icon_path, resources / "AppIcon.icns")
        plist["CFBundleIconFile"] = "AppIcon"
    with (contents / "Info.plist").open("wb") as handle:
        plistlib.dump(plist, handle, fmt=plistlib.FMT_XML, sort_keys=True)

    identity = signing.get("sign_identity")
    signed = False
    notarized = False
    if identity:
        if not shutil.which("codesign"):
            raise NativeError("codesign not found: signing requires a macOS host")
        tool_run(
            [
                "codesign",
                "--force",
                "--timestamp",
                "--options",
                "runtime",
                "--sign",
                identity,
                str(app_binary),
            ]
        )
        tool_run(
            [
                "codesign",
                "--force",
                "--timestamp",
                "--options",
                "runtime",
                "--sign",
                identity,
                str(app_dir),
            ]
        )
        tool_run(["codesign", "--verify", "--deep", "--strict", "--verbose=2", str(app_dir)])
        signed = True
    else:
        print(
            "WARNING: macOS signing skipped ("
            + (signing.get("note") or "no MACOS_SIGN_IDENTITY")
            + "); producing an unsigned test-channel DMG"
        )

    dmg_stage = tmp_root / "dmg-root"
    dmg_stage.mkdir(parents=True, exist_ok=True)
    shutil.copytree(app_dir, dmg_stage / "JokerShell.app", symlinks=True)
    shutil.copy2(docs["license"], dmg_stage / "LICENSE.txt")
    applications_link = dmg_stage / "Applications"
    if not applications_link.exists():
        os.symlink("/Applications", str(applications_link))

    tool_run(
        [
            hdiutil,
            "create",
            "-volname",
            "JokerShell" if is_release else "JokerShell Native Test",
            "-srcfolder",
            str(dmg_stage),
            "-ov",
            "-format",
            "UDZO",
            str(out_path),
        ]
    )
    if not out_path.is_file() or out_path.stat().st_size == 0:
        raise NativeError(f"hdiutil did not produce expected DMG: {out_path}")

    if signed:
        tool_run(["codesign", "--force", "--sign", str(identity), str(out_path)])

    if signing.get("notarize"):
        if not signed:
            raise NativeError("macOS notarization requested but the app was not signed")
        xcrun = shutil.which("xcrun")
        if not xcrun:
            raise NativeError("xcrun not found: notarization requires Xcode command line tools")
        notary = signing["notary"]
        if notary.get("keychain_profile"):
            submit_cmd = [
                xcrun,
                "notarytool",
                "submit",
                str(out_path),
                "--keychain-profile",
                notary["keychain_profile"],
                "--wait",
            ]
        else:
            submit_cmd = [
                xcrun,
                "notarytool",
                "submit",
                str(out_path),
                "--apple-id",
                notary["MACOS_NOTARY_APPLE_ID"],
                "--team-id",
                notary["MACOS_NOTARY_TEAM_ID"],
                "--password",
                notary["MACOS_NOTARY_PASSWORD"],
                "--wait",
            ]
        cp = subprocess.run(submit_cmd, cwd=str(REPO_ROOT), text=True, capture_output=True)
        if cp.returncode != 0:
            combined = ((cp.stdout or "") + "\n" + (cp.stderr or "")).strip()
            raise NativeError(
                "macOS notarization failed (notarytool exit "
                f"{cp.returncode}):\n" + "\n".join(combined.splitlines()[-20:])
            )
        tool_run(["xcrun", "stapler", "staple", str(out_path)])
        notarized = True

    signing["signed"] = signed
    signing["notarized"] = notarized
    return {
        "tool": "hdiutil",
        "bundle_id": bundle_id,
        "app_bundle": "JokerShell.app",
        "launcher": f"Contents/MacOS/{MACOS_LAUNCHER}",
        "real_binary": f"Contents/MacOS/{MACOS_REAL_BINARY}",
        "data_dir": MACOS_DATA_DIR_EXPR,
    }


# ---------------------------------------------------------------------------
# Linux .deb
# ---------------------------------------------------------------------------

def sanitize_deb_version(version: str) -> str:
    cleaned = re.sub(r"[^0-9A-Za-z.+~-]", "-", version).strip("-")
    if not cleaned:
        raise NativeError(f"invalid package version for .deb: {version!r}")
    if cleaned[0].isdigit():
        return cleaned
    return "0" + cleaned


def build_deb(
    spec: Any,
    binary: Path,
    version: str,
    docs: Dict[str, Any],
    out_path: Path,
    tmp_root: Path,
    icon_arg: Optional[str],
    is_release: bool = False,
) -> Dict[str, Any]:
    dpkg_deb = shutil.which("dpkg-deb")
    if not dpkg_deb:
        raise NativeError("dpkg-deb not found: .deb packaging must run on a Debian/Ubuntu host")
    if spec.arch not in DEB_ARCH:
        raise NativeError(f"no Debian architecture mapping for {spec.arch}")

    root = tmp_root / "deb-root"
    debian_dir = root / "DEBIAN"
    bin_dir = root / "usr" / "bin"
    lib_dir = root / "usr" / "lib" / DEB_PACKAGE
    doc_dir = root / "usr" / "share" / "doc" / DEB_PACKAGE
    app_dir = root / "usr" / "share" / "applications"
    for directory in (debian_dir, bin_dir, lib_dir, doc_dir, app_dir):
        directory.mkdir(parents=True, exist_ok=True)

    # Real binary lives under /usr/lib (read-only); /usr/bin/<name> is a POSIX
    # launcher that defaults --data-dir to the per-user XDG data directory.
    real_bin = lib_dir / DEB_BINARY
    shutil.copy2(binary, real_bin)
    os.chmod(real_bin, 0o755)
    launcher_path = bin_dir / DEB_BINARY
    write_text_crlf_safe(launcher_path, linux_launcher_script())
    os.chmod(launcher_path, 0o755)
    shutil.copy2(docs["license"], doc_dir / "copyright")
    shutil.copy2(docs["readme"], doc_dir / "README.md")
    copy_notices(docs["notices"], doc_dir)

    icon_png = find_optional_icon(icon_arg, ".png")
    if icon_png:
        icon_dir = root / "usr" / "share" / "icons" / "hicolor" / "256x256" / "apps"
        icon_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(icon_png, icon_dir / f"{DEB_PACKAGE}.png")

    desktop_lines = [
        "[Desktop Entry]",
        "Type=Application",
        "Name=JokerShell" if is_release else "Name=JokerShell Native (Test)",
        "Comment=JokerShell cross-platform remote workspace (Rust + Slint)"
        if is_release
        else "Comment=JokerShell native test channel (Rust + Slint)",
        f"Exec={DEB_BINARY}",
    ]
    if icon_png:
        desktop_lines.append(f"Icon={DEB_PACKAGE}")
    desktop_lines += ["Terminal=false", "Categories=Network;Utility;", ""]
    write_text_crlf_safe(app_dir / f"{DEB_PACKAGE}.desktop", "\n".join(desktop_lines))

    installed_bytes = sum(p.stat().st_size for p in root.rglob("*") if p.is_file())
    installed_kib = max(1, (installed_bytes + 1023) // 1024)
    control = "\n".join(
        [
            f"Package: {DEB_PACKAGE}",
            f"Version: {sanitize_deb_version(version)}",
            "Section: utils",
            "Priority: optional",
            f"Architecture: {DEB_ARCH[spec.arch]}",
            "Maintainer: JokerShell Test Channel <noreply@localhost>",
            f"Installed-Size: {installed_kib}",
            f"Depends: {DEB_DEPENDS}",
            "Description: JokerShell native desktop (test channel)",
            " Independent Rust + Slint test-channel build of JokerShell.",
            " Uses native UI toolkits instead of WebKitGTK/GTK3 Tauri runtime.",
            " Not a production release or update source.",
            "",
        ]
    )
    write_text_crlf_safe(debian_dir / "control", control)
    os.chmod(debian_dir / "control", 0o644)

    tool_run([dpkg_deb, "--root-owner-group", "--build", str(root), str(out_path)])
    if not out_path.is_file() or out_path.stat().st_size == 0:
        raise NativeError(f"dpkg-deb did not produce expected package: {out_path}")
    with out_path.open("rb") as handle:
        magic = handle.read(8)
    if magic != b"!<arch>\n":
        raise NativeError(f"output is not a Debian ar archive: {out_path}")
    return {
        "tool": "dpkg-deb",
        "package": DEB_PACKAGE,
        "architecture": DEB_ARCH[spec.arch],
        "launcher": f"/usr/bin/{DEB_BINARY}",
        "real_binary": f"/usr/lib/{DEB_PACKAGE}/{DEB_BINARY}",
        "data_dir": LINUX_DATA_DIR_EXPR,
    }


# ---------------------------------------------------------------------------
# package command
# ---------------------------------------------------------------------------

def parse_formats(value: str) -> List[str]:
    requested = [part.strip().lower() for part in value.split(",") if part.strip()]
    unknown = [part for part in requested if part not in ("installer", "portable")]
    if unknown:
        raise NativeError(
            f"unknown --formats value(s): {', '.join(unknown)}; allowed: installer, portable"
        )
    formats: List[str] = []
    for name in ("installer", "portable"):
        if name in requested and name not in formats:
            formats.append(name)
    if not formats:
        raise NativeError("--formats must include at least one of: installer, portable")
    return formats


def cmd_package(args: argparse.Namespace) -> int:
    triple = resolve_target(args.target)
    spec = get_target(triple)
    if host_platform() != spec.platform:
        raise NativeError(
            f"cannot package {triple} on a {host_platform()} host: installer tooling "
            f"({spec.bundle}) is platform-specific. Run this step on a {spec.platform} runner "
            f"(matrix runner: {spec.runner}) or use a matching host."
        )
    for warning in host_matches_target(triple):
        print(f"WARNING: {warning}")
    formats = parse_formats(args.formats)

    if args.binary:
        binary = Path(args.binary).resolve()
        if not binary.is_file():
            raise NativeError(f"--binary not found: {args.binary}")
    else:
        binary = locate_built_binary(triple)
    if binary.stat().st_size == 0:
        raise NativeError(f"binary is empty: {binary}")

    docs = collect_docs()
    signing = collect_signing_config(args.no_sign, spec.platform)

    version = (args.version or native_version()).strip()
    if version.lower().startswith("v"):
        version = version[1:]
    if not version:
        raise NativeError("package version is empty; pass --version")

    out_dir = Path(args.out_dir)
    prefix = getattr(args, "asset_prefix", None) or ASSET_PREFIX
    names = asset_names(triple, prefix=prefix)

    if args.dry_run:
        print(f"DRY RUN: target={triple} version={version} binary={binary}")
        print(f"DRY RUN: out_dir={out_dir} formats={','.join(formats)}")
        for role in ("installer", "portable", "checksums", "license", "build_info"):
            print(f"DRY RUN: {role}: {names[role]}")
        print(f"DRY RUN: data dir policy: {data_dir_policy(spec)}")
        print(f"DRY RUN: macOS signing: {signing['note']}")
        return 0

    # Build everything in a temporary staging directory first; publish to out_dir
    # only after every requested format succeeded (no partial artifacts on failure).
    installer_info: Dict[str, Any] = {"built": False}
    with tempfile.TemporaryDirectory(prefix="jokershell-native-pkg-") as tmp_name:
        tmp_root = Path(tmp_name)
        build_dir = tmp_root / "out"
        build_dir.mkdir()
        if "portable" in formats:
            portable_path = build_dir / names["portable"]
            build_portable(spec, binary, docs, portable_path, tmp_root)
            print(f"[OK] portable: {portable_path.name} ({portable_path.stat().st_size} bytes)")
        if "installer" in formats:
            installer_path = build_dir / names["installer"]
            if spec.platform == "windows":
                info = build_nsis(spec, binary, version, docs, installer_path, tmp_root)
            elif spec.platform == "macos":
                info = build_dmg(
                    spec,
                    binary,
                    version,
                    docs,
                    installer_path,
                    tmp_root,
                    args.macos_bundle_id,
                    args.icon,
                    signing,
                    is_release=(prefix == "JokerShell"),
                )
            elif spec.platform == "linux":
                info = build_deb(
                    spec,
                    binary,
                    version,
                    docs,
                    installer_path,
                    tmp_root,
                    args.icon,
                    is_release=(prefix == "JokerShell"),
                )
            else:  # pragma: no cover - get_target only returns the three platforms
                raise NativeError(f"unsupported platform: {spec.platform}")
            installer_info = {"built": True, **info}
            print(f"[OK] installer: {installer_path.name} ({installer_path.stat().st_size} bytes)")

        shutil.copy2(docs["license"], build_dir / names["license"])
        build_info: Dict[str, Any] = {
            "schema": BUILD_INFO_SCHEMA,
            "channel": "release" if prefix == "JokerShell" else "native-test-channel",
            "asset_prefix": prefix,
            "target": triple,
            "platform": spec.platform,
            "arch": spec.arch,
            "version": version,
            "commit": git_commit(),
            "generated_at": utc_now(),
            "host": {"platform": host_platform(), "arch": host_arch(), "python": sys.version.split()[0]},
            "source_binary": {
                "name": binary.name,
                "bytes": binary.stat().st_size,
                "sha256": sha256_file(binary),
            },
            "desktop_ready": inspect_desktop().ready,
            "formats_built": list(formats),
            "installer": installer_info,
            "portable_binary_name": portable_binary_name(spec),
            "data_dir_policy": data_dir_policy(spec),
            "macos_signing": signing_for_build_info(signing),
            "docs_included": {
                "license": "LICENSE",
                "readme": "README.md",
                "third_party_notices": [notice.name for notice in docs["notices"]],
            },
            "notes": [
                "Independent test channel; assets use JokerShell-native-... names and are not a "
                "production release or production update source.",
                "desktop_ready=false means the binary was supplied explicitly with --binary for "
                "packaging verification.",
                "Installed targets launch through a per-platform wrapper/shortcut that passes a "
                "writable per-user --data-dir; portable archives keep their legacy layout and "
                "explicit --data-dir/JSH_DATA_DIR overrides still take precedence.",
            ],
            "checksums_file": names["checksums"],
        }
        write_text_crlf_safe(
            build_dir / names["build_info"],
            json.dumps(build_info, indent=2, ensure_ascii=False) + "\n",
        )

        checksum_targets = [names["license"], names["build_info"]]
        if "installer" in formats:
            checksum_targets.append(names["installer"])
        if "portable" in formats:
            checksum_targets.append(names["portable"])
        checksum_lines = [
            f"{sha256_file(build_dir / name)}  {name}" for name in sorted(checksum_targets)
        ]
        write_text_crlf_safe(build_dir / names["checksums"], "\n".join(checksum_lines) + "\n")

        out_dir.mkdir(parents=True, exist_ok=True)
        for role in ("installer", "portable", "checksums", "license", "build_info"):
            stale = out_dir / names[role]
            if stale.exists():
                stale.unlink()
        stale_marker = out_dir / "NOT_BUILT.txt"
        if stale_marker.exists():
            stale_marker.unlink()
        for path in sorted(build_dir.iterdir()):
            if path.is_file():
                shutil.copy2(path, out_dir / path.name)

    print(f"[OK] packaged {triple} into {out_dir}")
    for path in sorted(out_dir.iterdir()):
        if path.is_file():
            print(f"  {path.name}  {path.stat().st_size} bytes")
    return 0


# ---------------------------------------------------------------------------
# Verification
# ---------------------------------------------------------------------------

def parse_checksum_file(path: Path) -> Tuple[List[Tuple[str, str]], List[str]]:
    entries: List[Tuple[str, str]] = []
    errors: List[str] = []
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        return [], [f"cannot read checksum file {path.name}: {exc}"]
    for lineno, raw in enumerate(text.splitlines(), 1):
        if not raw.strip():
            continue
        match = re.match(r"^([0-9a-fA-F]{64}) [ *](.+)$", raw)
        if not match:
            errors.append(f"{path.name}:{lineno}: malformed checksum line")
            continue
        entries.append((match.group(1).lower(), match.group(2)))
    return entries, errors


def verify_checksum_file(path: Path) -> Tuple[List[Tuple[str, str]], List[str]]:
    entries, errors = parse_checksum_file(path)
    seen = set()
    for digest, name in entries:
        if name in seen:
            errors.append(f"{path.name}: duplicate entry for {name}")
        seen.add(name)
        if (
            "/" in name
            or "\\" in name
            or name in (".", "..")
            or (len(name) > 1 and name[1] == ":")
        ):
            errors.append(f"{path.name}: unsafe relative path in checksum entry: {name}")
            continue
        target = path.parent / name
        if not target.is_file():
            errors.append(f"{path.name}: referenced file missing: {name}")
            continue
        actual = sha256_file(target)
        if actual != digest:
            errors.append(f"{path.name}: checksum mismatch for {name} (expected {digest}, got {actual})")
    return entries, errors


def _archive_name_unsafe(name: str) -> bool:
    """Reject absolute, drive-prefixed, traversal, and control/NUL archive paths."""
    if not name or "\x00" in name:
        return True
    normalized = name.replace("\\", "/")
    if normalized.startswith("/"):
        return True
    if len(name) >= 2 and name[1] == ":":
        return True
    parts = normalized.split("/")
    if ".." in parts:
        return True
    return False


def _zip_entry_is_symlink(info: zipfile.ZipInfo) -> bool:
    mode = (info.external_attr >> 16) & 0xFFFF
    return stat.S_ISLNK(mode)


def _inspect_portable(spec: Any, archive_path: Path, binary_name: str) -> Tuple[List[str], List[str]]:
    errors: List[str] = []
    members: List[str] = []
    required = {binary_name, "README.md", "LICENSE", ".portable"}
    if spec.platform == "windows":
        try:
            with zipfile.ZipFile(archive_path) as archive:
                for info in archive.infolist():
                    if _archive_name_unsafe(info.filename):
                        errors.append(f"portable archive contains unsafe path: {info.filename}")
                    if _zip_entry_is_symlink(info):
                        errors.append(f"portable archive contains symlink entry: {info.filename}")
                        continue
                    if not info.is_dir():
                        members.append(info.filename)
        except (OSError, zipfile.BadZipFile) as exc:
            return [], [f"portable zip unreadable ({archive_path.name}): {exc}"]
    else:
        try:
            with tarfile.open(archive_path, "r:gz") as archive:
                for member in archive.getmembers():
                    if _archive_name_unsafe(member.name):
                        errors.append(f"portable archive contains unsafe path: {member.name}")
                    if member.issym() or member.islnk():
                        errors.append(f"portable archive contains link entry: {member.name}")
                        continue
                    if member.isfile():
                        members.append(member.name)
                    elif not member.isdir():
                        errors.append(
                            f"portable archive contains unsupported entry type: {member.name}"
                        )
        except (OSError, tarfile.TarError) as exc:
            return [], [f"portable tar.gz unreadable ({archive_path.name}): {exc}"]
    missing = sorted(required - set(members))
    if missing:
        errors.append(f"portable archive missing required entries: {', '.join(missing)}")
    return members, errors


def _extract_portable_member(spec: Any, archive_path: Path, member_name: str, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if spec.platform == "windows":
        with zipfile.ZipFile(archive_path) as archive:
            with archive.open(member_name) as src, dest.open("wb") as out:
                shutil.copyfileobj(src, out)
    else:
        with tarfile.open(archive_path, "r:gz") as archive:
            member = archive.getmember(member_name)
            if not member.isfile():
                raise NativeError(f"portable entry is not a regular file: {member_name}")
            src = archive.extractfile(member)
            if src is None:
                raise NativeError(f"cannot read portable entry: {member_name}")
            with src, dest.open("wb") as out:
                shutil.copyfileobj(src, out)


def _verify_installer_magic(spec: Any, installer_path: Path) -> List[str]:
    try:
        data = installer_path.read_bytes()
    except OSError as exc:
        return [f"cannot read installer {installer_path.name}: {exc}"]
    if spec.platform == "windows":
        if not data.startswith(b"MZ"):
            return [f"Windows installer does not start with MZ (not a PE executable): {installer_path.name}"]
    elif spec.platform == "macos":
        if b"koly" not in data[-512:]:
            return [f"macOS DMG trailer missing koly magic: {installer_path.name}"]
    elif spec.platform == "linux":
        if not data.startswith(b"!<arch>\n"):
            return [f"Linux package is not a Debian ar archive: {installer_path.name}"]
    return []


def cmd_verify(args: argparse.Namespace) -> int:
    triple = resolve_target(args.target)
    spec = get_target(triple)
    out_dir = Path(args.out_dir)
    prefix = getattr(args, "asset_prefix", None) or ASSET_PREFIX
    names = asset_names(triple, prefix=prefix)
    errors: List[str] = []

    required_roles = ("installer", "portable", "license", "build_info", "checksums")
    for role in required_roles:
        path = out_dir / names[role]
        if not path.is_file():
            errors.append(f"missing required artifact ({role}): {path}")
        elif path.stat().st_size == 0:
            errors.append(f"empty artifact ({role}): {path}")
    if errors:
        for item in errors:
            print(f"[FAIL] {item}")
        return 1

    # build-info metadata
    try:
        build_info = json.loads((out_dir / names["build_info"]).read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        errors.append(f"build-info unreadable: {exc}")
        build_info = {}
    if build_info:
        expected_meta = {
            "schema": BUILD_INFO_SCHEMA,
            "target": triple,
            "platform": spec.platform,
            "arch": spec.arch,
            "channel": "release" if prefix == "JokerShell" else "native-test-channel",
            "asset_prefix": prefix,
        }
        for key, expected in expected_meta.items():
            if build_info.get(key) != expected:
                errors.append(
                    f"build-info {key} mismatch: expected {expected!r}, got {build_info.get(key)!r}"
                )
        formats_built = build_info.get("formats_built") or []
        if "installer" not in formats_built or "portable" not in formats_built:
            errors.append(f"build-info formats_built must list installer and portable: {formats_built!r}")

    # checksums
    entries, checksum_errors = verify_checksum_file(out_dir / names["checksums"])
    errors.extend(checksum_errors)
    covered = {name for _, name in entries}
    for role in ("installer", "portable", "license", "build_info"):
        if names[role] not in covered:
            errors.append(f"{names['checksums']} does not cover {names[role]}")

    # license
    if (out_dir / names["license"]).stat().st_size == 0:
        errors.append(f"license file is empty: {names['license']}")

    # installer sanity
    errors.extend(_verify_installer_magic(spec, out_dir / names["installer"]))

    # portable archive contents + binary dependency audit
    binary_name = portable_binary_name(spec)
    portable_path = out_dir / names["portable"]
    _members, portable_errors = _inspect_portable(spec, portable_path, binary_name)
    errors.extend(portable_errors)

    if not args.no_binary_deps:
        if host_platform() != spec.platform:
            errors.append(
                f"cannot audit binary runtime imports for {triple} on a {host_platform()} host; "
                "run verification on the target platform or pass --no-binary-deps to skip explicitly"
            )
        elif not portable_errors:
            with tempfile.TemporaryDirectory(prefix="jokershell-native-verify-") as tmp_name:
                extracted = Path(tmp_name) / binary_name
                try:
                    _extract_portable_member(spec, portable_path, binary_name, extracted)
                    report = check_binary_runtime_deps(extracted, spec.platform)
                except NativeError as exc:
                    errors.append(f"binary dependency audit failed: {exc}")
                else:
                    if report["forbidden"]:
                        for item in report["forbidden"]:
                            errors.append(
                                f"portable binary imports forbidden runtime dependency: "
                                f"{item['name']} (matched {item['pattern']})"
                            )

    if errors:
        for item in errors:
            print(f"[FAIL] {item}")
        print(f"[FAIL] verification failed for {triple} ({len(errors)} issue(s))")
        return 1
    print(
        f"[OK] verified {triple}: installer, portable, license, build-info and "
        f"{names['checksums']} ({len(entries)} checksum entries)"
    )
    if args.no_binary_deps:
        print("[OK] binary runtime dependency audit skipped explicitly (--no-binary-deps)")
    else:
        print("[OK] portable binary runtime imports contain no Tauri/WebKit/GTK libraries")
    return 0


def cmd_verify_checksums(args: argparse.Namespace) -> int:
    files: List[Path] = []
    if args.file:
        files = [Path(args.file)]
    else:
        directory = Path(args.dir)
        files = sorted(directory.glob(args.pattern))
    if not files:
        raise NativeError(
            f"no checksum files found (dir={args.dir!r}, pattern={args.pattern!r})"
        )
    bad = 0
    total_entries = 0
    for path in files:
        entries, errors = verify_checksum_file(path)
        total_entries += len(entries)
        if errors:
            bad += 1
            print(f"[FAIL] {path} ({len(errors)} issue(s))")
            for item in errors:
                print(f"  - {item}")
        else:
            print(f"[OK] {path} ({len(entries)} file(s))")
    print(f"checksums checked: {len(files)} file(s), {total_entries} entries, {bad} failing")
    return 1 if bad else 0


def cmd_names(args: argparse.Namespace) -> int:
    payload_all = all_names_json()
    if args.target:
        triple = resolve_target(args.target)
        payload: Any = {"triple": triple, **payload_all["targets"][triple]}
    else:
        payload = payload_all
    if args.format == "json":
        print(json.dumps(payload, indent=2, ensure_ascii=False))
        return 0
    if args.target:
        print(f"{payload['triple']}  runner={payload['runner']}  installer={payload['installer_format']}")
        for key, value in payload["names"].items():
            print(f"  {key}: {value}")
        return 0
    for triple in TARGET_ORDER:
        item = payload_all["targets"][triple]
        print(f"{triple}  (runner={item['runner']}, installer={item['installer_format']})")
        for key, value in item["names"].items():
            print(f"  {key}: {value}")
    return 0


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def add_target_arg(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--target",
        default=None,
        help="Rust target triple (default: host target; one of the six matrix targets)",
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="JokerShell native test-channel packaging (six targets)",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="Targets: " + ", ".join(TARGET_ORDER),
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("names", help="print test-channel asset names")
    add_target_arg(p)
    p.add_argument("--all", action="store_true", help="print all six targets (default)")
    p.add_argument("--format", choices=["text", "json"], default="text")
    p.set_defaults(func=cmd_names)

    p = sub.add_parser("package", help="build installer + portable + checksums for one target")
    add_target_arg(p)
    p.add_argument("--out-dir", default=str(DEFAULT_OUT_DIR), help="output directory (default: dist-out/native)")
    p.add_argument("--asset-prefix", default=ASSET_PREFIX, help="output asset filename prefix (default: JokerShell-native; use JokerShell for formal releases)")
    p.add_argument("--binary", default=None, help="explicit native binary (bypasses desktop/ auto-location; smoke tests)")
    p.add_argument("--version", default=None, help="package version (default: desktop Cargo.toml / workspace version)")
    p.add_argument("--formats", default="installer,portable", help="comma list: installer,portable")
    p.add_argument("--macos-bundle-id", default=DEFAULT_MACOS_BUNDLE_ID, help="macOS test-channel bundle identifier")
    p.add_argument("--icon", default=None, help="optional icon path (.icns on macOS, .png on Linux)")
    p.add_argument("--no-sign", action="store_true", help="force macOS unsigned packaging even if env secrets exist")
    p.add_argument("--dry-run", action="store_true", help="resolve binary/target/names and print the plan only")
    p.set_defaults(func=cmd_package)

    p = sub.add_parser("verify", help="verify packaged artifacts, checksums and runtime imports")
    add_target_arg(p)
    p.add_argument("--out-dir", default=str(DEFAULT_OUT_DIR), help="artifact directory (default: dist-out/native)")
    p.add_argument("--no-binary-deps", action="store_true", help="skip runtime import audit (explicit; e.g. cross-host inspection)")
    p.set_defaults(func=cmd_verify)

    p = sub.add_parser("verify-checksums", help="verify SHA256SUMS file(s) in a directory")
    p.add_argument("--dir", default=str(DEFAULT_OUT_DIR))
    p.add_argument("--pattern", default="*SHA256SUMS.txt")
    p.add_argument("--file", default=None, help="verify one specific checksum file")
    p.set_defaults(func=cmd_verify_checksums)
    return parser


def main(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return int(args.func(args))
    except NativeError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        print("ERROR: interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())
