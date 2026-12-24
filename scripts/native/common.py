#!/usr/bin/env python3
"""Shared helpers for the JokerShell native (Rust + Slint) test channel.

Used by build.py, package.py, check_workflow.py and collect_evidence.py.
Standard library only. Python 3.9+ (CI uses 3.12, local dev uses 3.11+).

This module defines the single source of truth for:
  * the six release targets / runners (kept aligned with release.yml),
  * test-channel asset naming (JokerShell-native-<platform>-<arch>-...),
  * desktop/ workspace detection (desktop is being built by another workstream),
  * release binary lookup,
  * dependency audits (cargo tree crate names and per-OS binary imports).
"""
from __future__ import annotations

import fnmatch
import hashlib
import os
import platform
import re
import shutil
import struct
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Sequence, Tuple

try:  # Python 3.11+
    import tomllib  # type: ignore
except ImportError:  # pragma: no cover - fallback for older local Python
    tomllib = None

REPO_ROOT = Path(__file__).resolve().parents[2]
DESKTOP_DIR = REPO_ROOT / "desktop"
DESKTOP_MANIFEST = DESKTOP_DIR / "Cargo.toml"
NATIVE_TARGET_DIR = REPO_ROOT / "target" / "native"
DEFAULT_OUT_DIR = REPO_ROOT / "dist-out" / "native"
ASSET_PREFIX = "JokerShell-native"
DEFAULT_PACKAGE = "jokershell-desktop"
SCHEMA_VERSION = "1"


class NativeError(RuntimeError):
    """Expected, user-facing failure. CLI entry points print it and exit 2."""


# ---------------------------------------------------------------------------
# Six-target matrix (aligned with .github/workflows/release.yml)
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class TargetSpec:
    triple: str
    platform: str
    arch: str
    runner: str
    bundle: str
    installer_suffix: str
    portable_suffix: str
    min_macos: Optional[str] = None

    @property
    def installer_format(self) -> str:
        return self.bundle


TARGET_ORDER: Tuple[str, ...] = (
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
)

TARGETS: Dict[str, TargetSpec] = {
    "x86_64-pc-windows-msvc": TargetSpec(
        triple="x86_64-pc-windows-msvc",
        platform="windows",
        arch="x86_64",
        runner="windows-latest",
        bundle="nsis",
        installer_suffix="-setup.exe",
        portable_suffix="-portable.zip",
    ),
    "aarch64-pc-windows-msvc": TargetSpec(
        triple="aarch64-pc-windows-msvc",
        platform="windows",
        arch="arm64",
        runner="windows-11-arm",
        bundle="nsis",
        installer_suffix="-setup.exe",
        portable_suffix="-portable.zip",
    ),
    "x86_64-apple-darwin": TargetSpec(
        triple="x86_64-apple-darwin",
        platform="macos",
        arch="x86_64",
        runner="macos-15-intel",
        bundle="dmg",
        installer_suffix=".dmg",
        portable_suffix="-portable.tar.gz",
        min_macos="10.15",
    ),
    "aarch64-apple-darwin": TargetSpec(
        triple="aarch64-apple-darwin",
        platform="macos",
        arch="arm64",
        runner="macos-15",
        bundle="dmg",
        installer_suffix=".dmg",
        portable_suffix="-portable.tar.gz",
        min_macos="11.0",
    ),
    "x86_64-unknown-linux-gnu": TargetSpec(
        triple="x86_64-unknown-linux-gnu",
        platform="linux",
        arch="x86_64",
        runner="ubuntu-24.04",
        bundle="deb",
        installer_suffix=".deb",
        portable_suffix="-portable.tar.gz",
    ),
    "aarch64-unknown-linux-gnu": TargetSpec(
        triple="aarch64-unknown-linux-gnu",
        platform="linux",
        arch="arm64",
        runner="ubuntu-24.04-arm",
        bundle="deb",
        installer_suffix=".deb",
        portable_suffix="-portable.tar.gz",
    ),
}

# Runner names in release.yml plus documented self-hosted replacements.
RUNNER_REPLACEMENTS: Dict[str, str] = {
    "windows-latest": "[self-hosted, windows, x64]",
    "windows-11-arm": "[self-hosted, windows, arm64]",
    "macos-15-intel": "[self-hosted, macOS, x64]",
    "macos-15": "[self-hosted, macOS, arm64]",
    "ubuntu-24.04": "[self-hosted, linux, x64]",
    "ubuntu-24.04-arm": "[self-hosted, linux, arm64]",
}


def get_target(triple: str) -> TargetSpec:
    spec = TARGETS.get(triple)
    if spec is None:
        known = ", ".join(TARGET_ORDER)
        raise NativeError(f"unknown target '{triple}'; expected one of: {known}")
    return spec


def target_json(triple: str) -> Dict[str, Any]:
    spec = get_target(triple)
    return {
        "triple": spec.triple,
        "platform": spec.platform,
        "arch": spec.arch,
        "runner": spec.runner,
        "bundle": spec.bundle,
        "min_macos": spec.min_macos,
    }


# ---------------------------------------------------------------------------
# Test-channel asset naming
# ---------------------------------------------------------------------------

def asset_base(triple: str, prefix: Optional[str] = None) -> str:
    spec = get_target(triple)
    return f"{prefix or ASSET_PREFIX}-{spec.platform}-{spec.arch}"


def asset_names(triple: str, prefix: Optional[str] = None) -> Dict[str, str]:
    """Return every filename used for a target.

    Defaults to the independent `JokerShell-native-` test-channel prefix; formal
    releases pass `prefix="JokerShell"` to produce `JokerShell-<platform>-<arch>...`
    assets compatible with 0.0.4+ in-app updaters.
    """
    spec = get_target(triple)
    base = asset_base(triple, prefix=prefix)
    return {
        "artifact": base,
        "installer": base + spec.installer_suffix,
        "portable": base + spec.portable_suffix,
        "checksums": base + "-SHA256SUMS.txt",
        "license": base + "-LICENSE.txt",
        "build_info": base + "-build-info.json",
    }


def all_names_json() -> Dict[str, Any]:
    return {
        "schema": "jokershell-native-asset-names/v1",
        "asset_prefix": ASSET_PREFIX,
        "targets": {
            triple: {
                "platform": TARGETS[triple].platform,
                "arch": TARGETS[triple].arch,
                "runner": TARGETS[triple].runner,
                "installer_format": TARGETS[triple].bundle,
                "portable_format": "zip" if TARGETS[triple].platform == "windows" else "tar.gz",
                "names": asset_names(triple),
            }
            for triple in TARGET_ORDER
        },
    }


# ---------------------------------------------------------------------------
# Host helpers
# ---------------------------------------------------------------------------

def host_platform() -> str:
    if sys.platform.startswith("win"):
        return "windows"
    if sys.platform == "darwin":
        return "macos"
    if sys.platform.startswith("linux"):
        return "linux"
    raise NativeError(f"unsupported host platform: {sys.platform}")


def host_arch() -> str:
    machine = platform.machine().lower()
    if machine in ("x86_64", "amd64", "x64"):
        return "x86_64"
    if machine in ("arm64", "aarch64"):
        return "arm64"
    return machine


def host_target() -> Optional[str]:
    plat, arch = host_platform(), host_arch()
    for triple in TARGET_ORDER:
        spec = TARGETS[triple]
        if spec.platform == plat and spec.arch == arch:
            return triple
    return None


def require_host_target() -> str:
    triple = host_target()
    if triple is None:
        raise NativeError(
            f"host ({host_platform()}/{host_arch()}) is not one of the six supported targets; "
            f"pass --target explicitly"
        )
    return triple


def host_matches_target(triple: str) -> List[str]:
    """Return warnings if the host differs from the target."""
    spec = get_target(triple)
    warnings: List[str] = []
    if host_platform() != spec.platform:
        warnings.append(
            f"host platform is {host_platform()} but target platform is {spec.platform}"
        )
    elif host_arch() != spec.arch:
        warnings.append(
            f"host arch is {host_arch()} but target arch is {spec.arch} (cross packaging)"
        )
    return warnings


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def rel(path: Path) -> str:
    try:
        return str(path.resolve().relative_to(REPO_ROOT))
    except Exception:
        return str(path)


def utc_now() -> str:
    from datetime import datetime, timezone

    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def git_commit() -> str:
    env_sha = os.environ.get("GITHUB_SHA")
    if env_sha:
        return env_sha
    try:
        cp = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            timeout=10,
        )
        if cp.returncode == 0 and cp.stdout.strip():
            return cp.stdout.strip()
    except Exception:
        pass
    return "unknown"


def run_command(
    cmd: Sequence[Any],
    cwd: Optional[Path] = None,
    env: Optional[Dict[str, str]] = None,
    capture: bool = False,
    check: bool = True,
    quiet: bool = False,
) -> subprocess.CompletedProcess:
    args = [str(part) for part in cmd]
    if not quiet:
        print("+ " + " ".join(args), flush=True)
    try:
        cp = subprocess.run(
            args,
            cwd=str(cwd or REPO_ROOT),
            env=env,
            text=True,
            stdout=subprocess.PIPE if capture else None,
            stderr=subprocess.PIPE if capture else None,
        )
    except FileNotFoundError as exc:
        raise NativeError(f"required command not found: {args[0]}") from exc
    if check and cp.returncode != 0:
        msg = f"command failed with exit code {cp.returncode}: " + " ".join(args)
        if capture and cp.stderr:
            tail = cp.stderr.strip().splitlines()[-15:]
            if tail:
                msg += "\n" + "\n".join(tail)
        raise NativeError(msg)
    return cp


def cargo_env(extra: Optional[Dict[str, str]] = None) -> Dict[str, str]:
    env = dict(os.environ)
    cargo_bin = str(Path.home() / ".cargo" / "bin")
    if cargo_bin not in env.get("PATH", "").split(os.pathsep):
        env["PATH"] = cargo_bin + os.pathsep + env.get("PATH", "")
    env.setdefault("RUST_BACKTRACE", "1")
    env.setdefault("CARGO_TERM_COLOR", "always")
    if extra:
        env.update(extra)
    return env


# ---------------------------------------------------------------------------
# Minimal TOML loading (tomllib with regex fallback for older Python)
# ---------------------------------------------------------------------------

def _parse_toml_fallback(text: str) -> Dict[str, Any]:
    doc: Dict[str, Any] = {}
    section: Optional[str] = None
    current_bin: Optional[Dict[str, Any]] = None
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[[") and line.endswith("]]"):
            section = line[2:-2].strip()
            if section == "bin":
                current_bin = {}
                doc.setdefault("bin", []).append(current_bin)
            else:
                current_bin = None
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
            current_bin = None
            if section == "workspace":
                doc.setdefault("workspace", {})["present"] = True
            continue
        m = re.match(r'([A-Za-z0-9_.-]+)\s*=\s*"([^"]*)"', line)
        if m:
            key, value = m.group(1), m.group(2)
            if section == "package":
                doc.setdefault("package", {})[key] = value
            elif section == "bin" and current_bin is not None:
                current_bin[key] = value
            elif section == "workspace":
                doc.setdefault("workspace", {})[key] = value
    member_match = re.search(r"(?ms)^\[workspace\].*?^\s*members\s*=\s*\[(.*?)\]", text)
    if member_match:
        doc.setdefault("workspace", {})["members"] = re.findall(r'"([^"]+)"', member_match.group(1))
    return doc


def load_toml(path: Path) -> Dict[str, Any]:
    try:
        text = path.read_text(encoding="utf-8-sig")
    except OSError as exc:
        raise NativeError(f"cannot read {rel(path)}: {exc}") from exc
    if tomllib is not None:
        try:
            return tomllib.loads(text)
        except Exception as exc:
            raise NativeError(f"{rel(path)} is not valid TOML: {exc}") from exc
    return _parse_toml_fallback(text)


# ---------------------------------------------------------------------------
# Desktop workspace detection
# ---------------------------------------------------------------------------

@dataclass
class DesktopInfo:
    manifest: Path
    ready: bool
    package: Optional[str] = None
    bins: List[str] = field(default_factory=list)
    workspace: str = "none"  # root | standalone | none
    workspace_ok: bool = False
    reason: str = ""
    hint: str = ""
    version: Optional[str] = None


def inspect_desktop() -> DesktopInfo:
    if not DESKTOP_MANIFEST.is_file():
        return DesktopInfo(
            manifest=DESKTOP_MANIFEST,
            ready=False,
            reason=(
                "desktop/Cargo.toml not found: the Rust + Slint desktop entry has not "
                "landed in this commit yet"
            ),
            hint=(
                f"Expected {rel(DESKTOP_MANIFEST)} with [package] name = \"{DEFAULT_PACKAGE}\" "
                "(any package name is auto-detected). See scripts/native/README.md."
            ),
        )

    doc = load_toml(DESKTOP_MANIFEST)
    package_info = doc.get("package")
    package: Optional[str] = None
    version: Optional[str] = None
    if isinstance(package_info, dict):
        if isinstance(package_info.get("name"), str):
            package = package_info["name"]
        raw_version = package_info.get("version")
        if isinstance(raw_version, str):
            version = raw_version

    bins: List[str] = []
    raw_bins = doc.get("bin")
    if isinstance(raw_bins, list):
        for entry in raw_bins:
            if isinstance(entry, dict) and isinstance(entry.get("name"), str):
                if entry["name"] not in bins:
                    bins.append(entry["name"])
    if not bins and package:
        bins = [package]

    has_own_workspace = "workspace" in doc
    root_has_workspace = False
    member_match = False
    root_toml = REPO_ROOT / "Cargo.toml"
    if root_toml.is_file():
        root_doc = load_toml(root_toml)
        ws = root_doc.get("workspace")
        if isinstance(ws, dict):
            root_has_workspace = True
            members = ws.get("members") or []
            if isinstance(members, list):
                for pattern in members:
                    if isinstance(pattern, str):
                        pat = pattern.rstrip("/")
                        if fnmatch.fnmatchcase("desktop", pat) or pat == "desktop":
                            member_match = True
                            break
            if not version:
                pkg_ws = ws.get("package")
                if isinstance(pkg_ws, dict) and isinstance(pkg_ws.get("version"), str):
                    version = pkg_ws["version"]

    if has_own_workspace:
        workspace = "standalone"
        workspace_ok = True
    elif member_match:
        workspace = "root"
        workspace_ok = True
    elif not root_has_workspace:
        workspace = "standalone"
        workspace_ok = True
    else:
        workspace = "none"
        workspace_ok = False

    hint = ""
    if not workspace_ok:
        hint = (
            "desktop/Cargo.toml is not listed in root Cargo.toml [workspace].members and "
            "does not declare its own [workspace]; cargo will reject it until the desktop "
            "owner adds it to the workspace or adds an empty [workspace] table to desktop/Cargo.toml."
        )
    if package is None:
        hint = (hint + " " if hint else "") + "desktop/Cargo.toml has no [package].name."

    return DesktopInfo(
        manifest=DESKTOP_MANIFEST,
        ready=True,
        package=package,
        bins=bins,
        workspace=workspace,
        workspace_ok=workspace_ok,
        reason=f"desktop manifest present (package={package or 'missing'}, workspace={workspace})",
        hint=hint,
        version=version,
    )


def require_desktop() -> DesktopInfo:
    info = inspect_desktop()
    if not info.ready:
        raise NativeError(
            f"{info.reason}. {info.hint} "
            "The native desktop entry is being implemented by another workstream; "
            "no binary, installer or portable package was produced."
        )
    if not info.package:
        raise NativeError(
            "desktop/Cargo.toml exists but has no [package].name; cannot build or package it."
        )
    return info


def candidate_binary_names(info: DesktopInfo, triple: str) -> List[str]:
    spec = get_target(triple)
    raw: List[str] = []
    raw.extend(info.bins)
    if info.package:
        raw.append(info.package)
        if info.package.endswith("-desktop"):
            raw.append(info.package[: -len("-desktop")])
    raw.extend(["JokerShell", "jokershell"])
    suffix = ".exe" if spec.platform == "windows" else ""
    seen = set()
    names: List[str] = []
    for name in raw:
        candidate = name if name.lower().endswith(suffix.lower()) else name + suffix
        key = candidate.lower() if spec.platform == "windows" else candidate
        if key not in seen:
            seen.add(key)
            names.append(candidate)
    return names


def locate_built_binary(triple: str) -> Path:
    info = require_desktop()
    search_dirs = [NATIVE_TARGET_DIR / triple / "release"]
    legacy_dir = REPO_ROOT / "target" / triple / "release"
    if legacy_dir not in search_dirs:
        search_dirs.append(legacy_dir)
    if info.workspace == "standalone":
        search_dirs.append(DESKTOP_DIR / "target" / triple / "release")
    names = candidate_binary_names(info, triple)
    searched: List[str] = []
    for directory in search_dirs:
        for name in names:
            candidate = directory / name
            if candidate.is_file():
                return candidate
            searched.append(rel(candidate))
    shown = ", ".join(searched[:12])
    raise NativeError(
        f"no release binary found for target {triple}. "
        f"Searched candidate names {names} under {[rel(d) for d in search_dirs]} "
        f"(first paths checked: {shown}). "
        f"Run `python scripts/native/build.py build --target {triple} --release` first."
    )


def native_version() -> str:
    info = inspect_desktop()
    if info.ready and info.version:
        return info.version
    root_toml = REPO_ROOT / "Cargo.toml"
    if root_toml.is_file():
        try:
            doc = load_toml(root_toml)
            ws = doc.get("workspace")
            if isinstance(ws, dict):
                pkg = ws.get("package")
                if isinstance(pkg, dict) and isinstance(pkg.get("version"), str):
                    return pkg["version"]
        except NativeError:
            pass
    return "0.0.0"


def read_github_output(value: Optional[str]) -> Optional[Path]:
    """Handle `--github-output [PATH]`: no value -> $GITHUB_OUTPUT."""
    if value is None:
        return None
    if value == "@env":
        target = os.environ.get("GITHUB_OUTPUT")
        if not target:
            raise NativeError("--github-output was passed but GITHUB_OUTPUT is not set")
        return Path(target)
    return Path(value)


def write_github_output(handle: Any, pairs: Dict[str, Any]) -> None:
    with handle.open("a", encoding="utf-8") as fh:
        for key, value in pairs.items():
            text = str(value).replace("\r", " ").replace("\n", " ").strip()
            fh.write(f"{key}={text}\n")


# ---------------------------------------------------------------------------
# Dependency audits
# ---------------------------------------------------------------------------

# Crate names (exact or prefix rules) that must not appear in the native tree.
FORBIDDEN_CRATE_EXACT = {
    "tauri",
    "wry",
    "tao",
    "webkit2gtk",
    "webkit2gtk-sys",
    "javascriptcore-rs",
    "javascriptcore-rs-sys",
    "soup3",
    "soup3-sys",
    "gtk",
    "gtk-sys",
    "gdk",
    "gdk-sys",
    "webview2-com",
    "webview2-com-sys",
    "libappindicator",
    "libappindicator-sys",
}
FORBIDDEN_CRATE_PREFIXES = (
    "tauri-",
    "webkit2gtk",
    "javascriptcore-rs",
    "soup3",
    "webview2-com",
    "gtk-",
    "gdk-",
)


def is_forbidden_crate(name: str) -> bool:
    lower = name.lower()
    if lower in FORBIDDEN_CRATE_EXACT:
        return True
    return any(lower.startswith(prefix) for prefix in FORBIDDEN_CRATE_PREFIXES)


# Substrings that must not appear in imported DLLs / shared libraries.
FORBIDDEN_RUNTIME_PATTERNS = (
    "webkit",
    "webview2",
    "javascriptcore",
    "libsoup",
    "soup-3",
    "libgtk",
    "gtk-3",
    "gtk-4",
    "libgdk",
    "gdk-3",
    "libappindicator",
)


def forbidden_runtime_matches(names: Iterable[str]) -> List[Dict[str, str]]:
    matches: List[Dict[str, str]] = []
    for name in names:
        lower = name.lower()
        for pattern in FORBIDDEN_RUNTIME_PATTERNS:
            if pattern in lower:
                matches.append({"name": name, "pattern": pattern})
                break
    return matches


def _pe_imports(path: Path) -> List[str]:
    """Parse the PE import table with the standard library (no dumpbin)."""
    data = path.read_bytes()
    size = len(data)
    if size < 0x40 or data[:2] != b"MZ":
        raise NativeError(f"{rel(path)} is not a PE file (missing MZ header)")
    pe_off = struct.unpack_from("<I", data, 0x3C)[0]
    if pe_off + 24 > size or data[pe_off : pe_off + 4] != b"PE\x00\x00":
        raise NativeError(f"{rel(path)} is not a PE file (missing PE signature)")
    coff_off = pe_off + 4
    _machine, nsections, _ts, _sym, _nsym, opt_size, _chars = struct.unpack_from(
        "<HHIIIHH", data, coff_off
    )
    opt_off = coff_off + 20
    if opt_off + 2 > size:
        raise NativeError(f"{rel(path)}: truncated PE optional header")
    magic = struct.unpack_from("<H", data, opt_off)[0]
    if magic == 0x20B:
        dd_off = opt_off + 112
    elif magic == 0x10B:
        dd_off = opt_off + 96
    else:
        raise NativeError(f"{rel(path)}: unsupported PE optional header magic 0x{magic:x}")
    if dd_off + 16 > size:
        raise NativeError(f"{rel(path)}: truncated PE data directory")
    size_of_headers = struct.unpack_from("<I", data, opt_off + 60)[0]
    import_rva, import_size = struct.unpack_from("<II", data, dd_off + 8)
    if import_rva == 0 or import_size == 0:
        return []

    sec_off = opt_off + opt_size
    sections: List[Tuple[int, int, int, int]] = []
    for idx in range(nsections):
        off = sec_off + idx * 40
        if off + 40 > size:
            raise NativeError(f"{rel(path)}: truncated PE section table")
        _name, vsize, vaddr, rawsize, rawptr, _reloc, _line, _nr, _nl, _ch = struct.unpack_from(
            "<8sIIIIIIHHI", data, off
        )
        sections.append((vaddr, vsize, rawptr, rawsize))

    def rva_to_off(rva: int) -> Optional[int]:
        if rva == 0:
            return None
        if rva < size_of_headers:
            return rva if rva < size else None
        for vaddr, vsize, rawptr, rawsize in sections:
            span = max(vsize, rawsize)
            if vaddr <= rva < vaddr + span:
                delta = rva - vaddr
                if delta >= rawsize:
                    return None
                return rawptr + delta
        return None

    def read_cstr(rva: int, limit: int = 260) -> str:
        off = rva_to_off(rva)
        if off is None or off >= size:
            return ""
        end = data.find(b"\x00", off, min(size, off + limit))
        if end < 0:
            end = min(size, off + limit)
        return data[off:end].decode("ascii", errors="replace")

    desc_off = rva_to_off(import_rva)
    if desc_off is None:
        raise NativeError(f"{rel(path)}: cannot map PE import directory RVA 0x{import_rva:x}")
    deps: List[str] = []
    seen = set()
    for index in range(4096):
        off = desc_off + index * 20
        if off + 20 > size:
            break
        _ilt, _ts, _fwd, name_rva, _ft = struct.unpack_from("<IIIII", data, off)
        if name_rva == 0:
            break
        dll = read_cstr(name_rva)
        if dll and dll.lower() not in seen:
            seen.add(dll.lower())
            deps.append(dll)
    return deps


def check_binary_runtime_deps(binary: Path, platform_name: Optional[str] = None) -> Dict[str, Any]:
    """Inspect a built binary for Tauri/WebKit/GTK runtime imports.

    Returns a JSON-serialisable report. Raises NativeError if the binary cannot
    be inspected (missing tooling, unreadable format) instead of silently passing.
    """
    if not binary.is_file():
        raise NativeError(f"binary not found: {binary}")
    if binary.stat().st_size == 0:
        raise NativeError(f"binary is empty: {binary}")
    platform_name = platform_name or host_platform()
    host_mismatch = host_platform() != platform_name
    method = ""
    deps: List[str] = []

    if platform_name == "windows":
        deps = _pe_imports(binary)
        method = "PE import table (pure Python)"
    elif platform_name == "linux":
        readelf = shutil.which("readelf")
        ldd = shutil.which("ldd")
        if readelf:
            cp = run_command([readelf, "-d", str(binary)], capture=True, check=False, quiet=True)
            if cp.returncode != 0:
                raise NativeError(
                    f"readelf -d failed for {rel(binary)}: {(cp.stderr or '').strip()}"
                )
            for line in cp.stdout.splitlines():
                if "(NEEDED)" in line:
                    match = re.search(r"\[([^\]]+)\]", line)
                    if match:
                        deps.append(match.group(1))
            method = "readelf -d NEEDED"
        elif ldd and not host_mismatch:
            cp = run_command([ldd, str(binary)], capture=True, check=False, quiet=True)
            output = (cp.stdout or "") + "\n" + (cp.stderr or "")
            if cp.returncode != 0 and "not a dynamic executable" not in output and "statically linked" not in output:
                raise NativeError(f"ldd failed for {rel(binary)}: {output.strip()}")
            for line in output.splitlines():
                text = line.strip()
                if not text or "not a dynamic executable" in text or "statically linked" in text:
                    continue
                if "=>" in text:
                    name = text.split("=>", 1)[0].strip()
                else:
                    name = text.split(" ", 1)[0].strip()
                if name and not name.startswith("/") and name not in deps:
                    deps.append(name)
            method = "ldd"
        else:
            raise NativeError(
                "cannot inspect Linux binary dependencies: neither readelf nor ldd is available"
                + (" on this non-Linux host" if host_mismatch else "")
            )
    elif platform_name == "macos":
        otool = shutil.which("otool")
        if not otool or host_mismatch:
            raise NativeError(
                "cannot inspect macOS binary dependencies: otool is unavailable"
                + (" on this non-macOS host" if host_mismatch else "")
            )
        cp = run_command([otool, "-L", str(binary)], capture=True, check=False, quiet=True)
        if cp.returncode != 0:
            raise NativeError(f"otool -L failed for {rel(binary)}: {(cp.stderr or '').strip()}")
        lines = [line for line in cp.stdout.splitlines() if line.strip()]
        for line in lines[1:]:
            token = line.strip().split(" (", 1)[0].strip()
            if token:
                deps.append(token)
        method = "otool -L"
    else:
        raise NativeError(f"unsupported platform for binary dependency audit: {platform_name}")

    forbidden = forbidden_runtime_matches(deps)
    return {
        "schema": "jokershell-native-binary-deps/v1",
        "binary": str(binary),
        "platform": platform_name,
        "method": method,
        "dependencies": sorted(deps, key=str.lower),
        "forbidden": forbidden,
        "ok": len(forbidden) == 0,
    }
