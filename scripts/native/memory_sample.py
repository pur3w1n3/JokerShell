#!/usr/bin/env python3
"""Process-tree memory sampler for the JokerShell native acceptance matrix.

Metric by platform (aligned with docs/11-slint-migration-roadmap.md section 7):
  * Windows : private commit bytes  -> PSAPI GetProcessMemoryInfo(PrivateUsage),
                                         PowerShell Get-Process.PrivateMemorySize64 fallback
  * Linux   : PSS bytes             -> /proc/<pid>/smaps_rollup (Pss:, kB),
                                         fallback /proc/<pid>/smaps sum(Pss:) if rollup missing
  * macOS   : physical footprint    -> `footprint -p <pid>` phys_footprint,
                                         best-effort fallback `ps -o rss=` (explicitly marked
                                         as RSS fallback, NOT physical footprint)

Sampling is strict: if the requested metric cannot be obtained for the root
process or any live descendant, SamplingError is raised and the CLI exits 2
with a clear message. Partial sums are never silently reported as the total.

CLI:
  python scripts/native/memory_sample.py --pid <PID> [--samples N] [--interval SEC] [--json] [--out FILE]
  python scripts/native/memory_sample.py --launch -- <CMD> [ARGS...] [--startup-delay SEC] [options]
  python scripts/native/memory_sample.py --selftest

Importable API:
  sample_tree(root_pid) -> dict
  sample_repeated(root_pid, samples, interval) -> list[dict]
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))

from common import NativeError, utc_now  # noqa: E402

SCHEMA = "jokershell-native-memory-sample/v1"
LINUX_METRIC = "pss_bytes"
WINDOWS_METRIC = "private_commit_bytes"
MACOS_METRIC = "physical_footprint_bytes"
MACOS_FALLBACK_METRIC = "rss_fallback_bytes"


class SamplingError(RuntimeError):
    """Raised when the requested platform memory metric cannot be obtained."""


# ---------------------------------------------------------------------------
# Pure parsing helpers (also exercised by --selftest on every OS)
# ---------------------------------------------------------------------------

def parse_proc_stat(text: str) -> Tuple[int, str, int]:
    """Parse /proc/<pid>/stat -> (pid, comm, ppid)."""
    line = text.strip()
    if not line:
        raise SamplingError("empty /proc/<pid>/stat")
    lparen = line.find("(")
    rparen = line.rfind(")")
    if lparen <= 0 or rparen <= lparen:
        raise SamplingError(f"malformed /proc/<pid>/stat: {line[:80]!r}")
    pid = int(line[:lparen].strip())
    comm = line[lparen + 1 : rparen]
    rest = line[rparen + 1 :].strip().split()
    if len(rest) < 2:
        raise SamplingError(f"malformed /proc/<pid>/stat fields: {line[:80]!r}")
    return pid, comm, int(rest[1])


def parse_linux_pss(text: str, rolled_up: bool = True) -> Tuple[int, Optional[int]]:
    """Parse PSS (and optional RSS) in bytes from smaps_rollup or smaps text."""
    if rolled_up:
        pss_match = re.search(r"(?m)^Pss:\s+(\d+)\s+kB\s*$", text)
        if not pss_match:
            raise SamplingError("no 'Pss:' line in /proc/<pid>/smaps_rollup")
        pss_kb = int(pss_match.group(1))
        rss_match = re.search(r"(?m)^VmRSS:\s+(\d+)\s+kB\s*$", text)
        rss_kb = int(rss_match.group(1)) if rss_match else None
        return pss_kb * 1024, (rss_kb * 1024 if rss_kb is not None else None)
    pss_entries = re.findall(r"(?m)^Pss:\s+(\d+)\s+kB\s*$", text)
    if not pss_entries:
        raise SamplingError("no 'Pss:' lines in /proc/<pid>/smaps")
    pss_kb = sum(int(value) for value in pss_entries)
    rss_match = re.search(r"(?m)^VmRSS:\s+(\d+)\s+kB\s*$", text)
    rss_kb = int(rss_match.group(1)) if rss_match else None
    return pss_kb * 1024, (rss_kb * 1024 if rss_kb is not None else None)


def parse_macos_footprint(text: str, page_size: Optional[int] = None) -> int:
    """Parse `footprint -p <pid>` output for phys_footprint in bytes."""
    match = re.search(
        r"phys_footprint:\s*([0-9][0-9,]*(?:\.[0-9]+)?)\s*([A-Za-z]*)", text, re.IGNORECASE
    )
    if not match:
        raise SamplingError("no phys_footprint value in footprint output")
    number = float(match.group(1).replace(",", ""))
    unit = match.group(2).lower()
    if unit in ("", "b", "byte", "bytes"):
        return int(number)
    if unit in ("kb", "kib"):
        return int(number * 1024)
    if unit in ("mb", "mib"):
        return int(number * 1024 * 1024)
    if unit in ("gb", "gib"):
        return int(number * 1024 * 1024 * 1024)
    if unit in ("page", "pages"):
        size = page_size or (os.sysconf("SC_PAGE_SIZE") if hasattr(os, "sysconf") else 4096)
        return int(number * int(size))
    raise SamplingError(f"unrecognised phys_footprint unit: {match.group(2)!r}")


def parse_ps_rss(text: str) -> Dict[int, int]:
    """Parse `ps -o pid=,rss= -p ...` -> {pid: rss_bytes} (ps rss is KiB on macOS/Linux)."""
    result: Dict[int, int] = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) < 2:
            continue
        try:
            pid = int(parts[0])
            rss_kb = int(parts[1])
        except ValueError:
            continue
        result[pid] = rss_kb * 1024
    return result


def parse_ps_tree(text: str) -> List[Tuple[int, int, str]]:
    """Parse `ps -axo pid=,ppid=,comm=` -> [(pid, ppid, comm)]."""
    rows: List[Tuple[int, int, str]] = []
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        parts = stripped.split(None, 2)
        if len(parts) < 2:
            continue
        try:
            pid = int(parts[0])
            ppid = int(parts[1])
        except ValueError:
            continue
        comm = parts[2] if len(parts) > 2 else ""
        rows.append((pid, ppid, comm))
    return rows


def _children_map(table: Dict[int, Tuple[int, str]]) -> Dict[int, List[int]]:
    children: Dict[int, List[int]] = {}
    for pid, (ppid, _name) in table.items():
        children.setdefault(ppid, []).append(pid)
    for values in children.values():
        values.sort()
    return children


def _tree_pids(root_pid: int, table: Dict[int, Tuple[int, str]]) -> List[int]:
    if root_pid not in table:
        raise SamplingError(
            f"root pid {root_pid} not found in process table (process exited or permission denied)"
        )
    children = _children_map(table)
    ordered: List[int] = []
    queue = [root_pid]
    seen = set()
    while queue:
        pid = queue.pop(0)
        if pid in seen:
            continue
        seen.add(pid)
        ordered.append(pid)
        queue.extend(children.get(pid, []))
    return ordered


def _assemble(
    platform_name: str,
    metric: str,
    method: str,
    root_pid: int,
    processes: List[Dict[str, Any]],
    warnings: Optional[List[str]] = None,
    fallback: bool = False,
) -> Dict[str, Any]:
    if not processes:
        raise SamplingError(f"no processes sampled for root pid {root_pid}")
    total = sum(int(item["metric_bytes"]) for item in processes)
    return {
        "schema": SCHEMA,
        "platform": platform_name,
        "metric": metric,
        "method": method,
        "timestamp": utc_now(),
        "root_pid": root_pid,
        "process_count": len(processes),
        "total_bytes": total,
        "total_mib": round(total / (1024 * 1024), 3),
        "fallback": fallback,
        "warnings": list(warnings or []),
        "processes": processes,
    }


def _process_entry(
    pid: int,
    ppid: int,
    name: str,
    metric_bytes: int,
    method: str,
    rss_bytes: Optional[int] = None,
) -> Dict[str, Any]:
    entry: Dict[str, Any] = {
        "pid": pid,
        "ppid": ppid,
        "name": name,
        "metric_bytes": int(metric_bytes),
        "metric_mib": round(int(metric_bytes) / (1024 * 1024), 3),
        "method": method,
    }
    if rss_bytes is not None:
        entry["rss_bytes"] = int(rss_bytes)
        entry["rss_mib"] = round(int(rss_bytes) / (1024 * 1024), 3)
    return entry


# ---------------------------------------------------------------------------
# Linux: PSS from /proc/<pid>/smaps_rollup (fallback smaps)
# ---------------------------------------------------------------------------

def _linux_process_table() -> Dict[int, Tuple[int, str]]:
    table: Dict[int, Tuple[int, str]] = {}
    proc = Path("/proc")
    try:
        entries = list(proc.iterdir())
    except OSError as exc:
        raise SamplingError(f"cannot list /proc: {exc}") from exc
    for entry in entries:
        if not entry.name.isdigit():
            continue
        try:
            stat_text = (entry / "stat").read_text(encoding="utf-8", errors="replace")
            pid, comm, ppid = parse_proc_stat(stat_text)
            table[pid] = (ppid, comm)
        except (OSError, SamplingError, ValueError):
            continue
    return table


def _read_linux_process_mem(pid: int) -> Tuple[int, Optional[int], str]:
    rollup = Path(f"/proc/{pid}/smaps_rollup")
    try:
        text = rollup.read_text(encoding="utf-8", errors="replace")
        pss, rss = parse_linux_pss(text, rolled_up=True)
        return pss, rss, f"/proc/{pid}/smaps_rollup"
    except FileNotFoundError:
        pass
    except PermissionError as exc:
        raise SamplingError(f"permission denied reading {rollup}: {exc}") from exc
    except SamplingError:
        pass
    except OSError as exc:
        raise SamplingError(f"cannot read {rollup}: {exc}") from exc

    smaps = Path(f"/proc/{pid}/smaps")
    try:
        text = smaps.read_text(encoding="utf-8", errors="replace")
        pss, rss = parse_linux_pss(text, rolled_up=False)
        return pss, rss, f"/proc/{pid}/smaps (fallback sum)"
    except FileNotFoundError as exc:
        raise SamplingError(f"process {pid} vanished while reading memory maps") from exc
    except PermissionError as exc:
        raise SamplingError(f"permission denied reading {smaps}: {exc}") from exc
    except OSError as exc:
        raise SamplingError(f"cannot read {smaps}: {exc}") from exc


def sample_linux(root_pid: int) -> Dict[str, Any]:
    table = _linux_process_table()
    pids = _tree_pids(root_pid, table)
    processes: List[Dict[str, Any]] = []
    warnings: List[str] = []
    methods = set()
    for pid in pids:
        try:
            pss, rss, method = _read_linux_process_mem(pid)
        except SamplingError as exc:
            if pid == root_pid:
                raise SamplingError(f"cannot sample PSS for root pid {root_pid}: {exc}") from exc
            if "vanished" in str(exc):
                warnings.append(f"child pid {pid} exited during sampling; skipped")
                continue
            raise SamplingError(f"cannot sample PSS for child pid {pid}: {exc}") from exc
        methods.add("rollup" if "fallback" not in method else "smaps-fallback")
        ppid, comm = table.get(pid, (0, ""))
        processes.append(_process_entry(pid, ppid, comm, pss, method, rss_bytes=rss))
    fallback = any("fallback" in item["method"] for item in processes)
    method = (
        "Linux /proc/<pid>/smaps sum(Pss:) fallback (smaps_rollup unavailable)"
        if fallback
        else "Linux /proc/<pid>/smaps_rollup Pss"
    )
    if fallback:
        warnings.append("smaps_rollup was unavailable for at least one pid; used sum(Pss:) from /proc/<pid>/smaps")
    return _assemble(
        "linux", LINUX_METRIC, method, root_pid, processes, warnings=warnings, fallback=fallback
    )


# ---------------------------------------------------------------------------
# Windows: GetProcessMemoryInfo(PrivateUsage) with PowerShell fallback
# ---------------------------------------------------------------------------

_WIN_API: Optional[Dict[str, Any]] = None


def _windows_api() -> Dict[str, Any]:
    global _WIN_API
    if _WIN_API is not None:
        return _WIN_API
    import ctypes
    from ctypes import wintypes

    class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("PageFaultCount", wintypes.DWORD),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
        ]

    class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
        _fields_ = PROCESS_MEMORY_COUNTERS._fields_ + [("PrivateUsage", ctypes.c_size_t)]

    class PROCESSENTRY32W(ctypes.Structure):
        _fields_ = [
            ("dwSize", wintypes.DWORD),
            ("cntUsage", wintypes.DWORD),
            ("th32ProcessID", wintypes.DWORD),
            ("th32DefaultHeapID", ctypes.c_size_t),
            ("th32ModuleID", wintypes.DWORD),
            ("cntThreads", wintypes.DWORD),
            ("th32ParentProcessID", wintypes.DWORD),
            ("pcPriClassBase", ctypes.c_long),
            ("dwFlags", wintypes.DWORD),
            ("szExeFile", wintypes.WCHAR * 260),
        ]

    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    get_info = psapi.GetProcessMemoryInfo
    get_info.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(PROCESS_MEMORY_COUNTERS_EX),
        wintypes.DWORD,
    ]
    get_info.restype = wintypes.BOOL

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    open_process = kernel32.OpenProcess
    open_process.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    open_process.restype = wintypes.HANDLE
    close_handle = kernel32.CloseHandle
    close_handle.argtypes = [wintypes.HANDLE]
    close_handle.restype = wintypes.BOOL
    create_snapshot = kernel32.CreateToolhelp32Snapshot
    create_snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    create_snapshot.restype = wintypes.HANDLE
    process_first = kernel32.Process32FirstW
    process_first.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
    process_first.restype = wintypes.BOOL
    process_next = kernel32.Process32NextW
    process_next.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
    process_next.restype = wintypes.BOOL

    _WIN_API = {
        "ctypes": ctypes,
        "wintypes": wintypes,
        "PROCESS_MEMORY_COUNTERS_EX": PROCESS_MEMORY_COUNTERS_EX,
        "PROCESSENTRY32W": PROCESSENTRY32W,
        "get_info": get_info,
        "open_process": open_process,
        "close_handle": close_handle,
        "create_snapshot": create_snapshot,
        "process_first": process_first,
        "process_next": process_next,
    }
    return _WIN_API


def _windows_process_table() -> Dict[int, Tuple[int, str]]:
    api = _windows_api()
    ctypes = api["ctypes"]
    TH32CS_SNAPPROCESS = 0x00000002
    snapshot = api["create_snapshot"](TH32CS_SNAPPROCESS, 0)
    invalid = ctypes.c_void_p(-1).value
    if not snapshot or snapshot == invalid:
        err = ctypes.get_last_error()
        raise SamplingError(f"CreateToolhelp32Snapshot failed (winerror {err})")
    table: Dict[int, Tuple[int, str]] = {}
    try:
        entry = api["PROCESSENTRY32W"]()
        entry.dwSize = ctypes.sizeof(entry)
        ok = api["process_first"](snapshot, ctypes.byref(entry))
        while ok:
            table[int(entry.th32ProcessID)] = (int(entry.th32ParentProcessID), str(entry.szExeFile))
            ok = api["process_next"](snapshot, ctypes.byref(entry))
    finally:
        api["close_handle"](snapshot)
    return table


def _windows_process_mem(pid: int) -> Tuple[int, int]:
    api = _windows_api()
    ctypes = api["ctypes"]
    PROCESS_QUERY_INFORMATION = 0x0400
    PROCESS_VM_READ = 0x0010
    handle = api["open_process"](PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, False, pid)
    if not handle:
        err = ctypes.get_last_error()
        raise SamplingError(f"OpenProcess failed for pid {pid} (winerror {err})")
    try:
        counters = api["PROCESS_MEMORY_COUNTERS_EX"]()
        counters.cb = ctypes.sizeof(counters)
        if not api["get_info"](handle, ctypes.byref(counters), counters.cb):
            err = ctypes.get_last_error()
            raise SamplingError(f"GetProcessMemoryInfo failed for pid {pid} (winerror {err})")
        return int(counters.PrivateUsage), int(counters.WorkingSetSize)
    finally:
        api["close_handle"](handle)


def _sample_windows_powershell(root_pid: int, reason: str) -> Dict[str, Any]:
    script = (
        "$ErrorActionPreference='Stop';"
        "$procs = Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name;"
        "$out = foreach ($p in $procs) {"
        "  $gp = Get-Process -Id $p.ProcessId -ErrorAction SilentlyContinue;"
        "  if ($null -ne $gp) {"
        "    [pscustomobject]@{ProcessId=[int]$p.ProcessId;ParentProcessId=[int]$p.ParentProcessId;"
        "Name=[string]$p.Name;PrivateBytes=[int64]$gp.PrivateMemorySize64;"
        "WorkingSetBytes=[int64]$gp.WorkingSet64}"
        "  }"
        "};"
        "$out | ConvertTo-Json -Compress"
    )
    shell = shutil.which("powershell.exe") or shutil.which("powershell") or shutil.which("pwsh")
    if not shell:
        raise SamplingError(
            f"Windows private commit sampling failed ({reason}); PowerShell fallback unavailable"
        )
    try:
        cp = subprocess.run(
            [shell, "-NoProfile", "-NonInteractive", "-Command", script],
            capture_output=True,
            text=True,
            timeout=60,
        )
    except Exception as exc:
        raise SamplingError(
            f"Windows private commit sampling failed ({reason}); PowerShell fallback error: {exc}"
        ) from exc
    if cp.returncode != 0:
        raise SamplingError(
            f"Windows private commit sampling failed ({reason}); PowerShell fallback exit "
            f"{cp.returncode}: {(cp.stderr or cp.stdout or '').strip()[:400]}"
        )
    text = (cp.stdout or "").strip()
    if not text:
        raise SamplingError(
            f"Windows private commit sampling failed ({reason}); PowerShell fallback returned no data"
        )
    try:
        parsed = json.loads(text)
    except ValueError as exc:
        raise SamplingError(
            f"Windows private commit sampling failed ({reason}); cannot parse PowerShell JSON: {exc}"
        ) from exc
    rows = parsed if isinstance(parsed, list) else [parsed]
    table: Dict[int, Tuple[int, str]] = {}
    memory: Dict[int, Tuple[int, int]] = {}
    for row in rows:
        if not isinstance(row, dict):
            continue
        try:
            pid = int(row["ProcessId"])
            ppid = int(row["ParentProcessId"])
            private = int(row["PrivateBytes"])
            working_set = int(row.get("WorkingSetBytes") or 0)
        except (KeyError, TypeError, ValueError):
            continue
        table[pid] = (ppid, str(row.get("Name") or ""))
        memory[pid] = (private, working_set)
    pids = _tree_pids(root_pid, table)
    processes: List[Dict[str, Any]] = []
    for pid in pids:
        if pid not in memory:
            raise SamplingError(
                f"Windows private commit sampling failed ({reason}); PowerShell fallback "
                f"could not read pid {pid}"
            )
        ppid, name = table[pid]
        private, working_set = memory[pid]
        processes.append(
            _process_entry(
                pid,
                ppid,
                name,
                private,
                "PowerShell Get-Process.PrivateMemorySize64 (fallback)",
                rss_bytes=working_set,
            )
        )
    warnings = [
        f"GetProcessMemoryInfo(PrivateUsage) unavailable ({reason}); "
        "used PowerShell Get-Process.PrivateMemorySize64 fallback for the whole tree"
    ]
    return _assemble(
        "windows",
        WINDOWS_METRIC,
        "Windows PowerShell Get-Process.PrivateMemorySize64 fallback",
        root_pid,
        processes,
        warnings=warnings,
        fallback=True,
    )


def sample_windows(root_pid: int) -> Dict[str, Any]:
    table = _windows_process_table()
    pids = _tree_pids(root_pid, table)
    processes: List[Dict[str, Any]] = []
    failure_reason: Optional[str] = None
    for pid in pids:
        try:
            private, working_set = _windows_process_mem(pid)
        except SamplingError as exc:
            failure_reason = str(exc)
            break
        ppid, name = table.get(pid, (0, ""))
        processes.append(
            _process_entry(
                pid,
                ppid,
                name,
                private,
                "GetProcessMemoryInfo.PrivateUsage",
                rss_bytes=working_set,
            )
        )
    if failure_reason is not None or not processes:
        return _sample_windows_powershell(root_pid, failure_reason or "no processes sampled")
    return _assemble(
        "windows",
        WINDOWS_METRIC,
        "Windows PSAPI GetProcessMemoryInfo(PROCESS_MEMORY_COUNTERS_EX).PrivateUsage",
        root_pid,
        processes,
    )


# ---------------------------------------------------------------------------
# macOS: footprint command, best-effort ps RSS fallback
# ---------------------------------------------------------------------------

def _macos_process_table() -> Dict[int, Tuple[int, str]]:
    try:
        cp = subprocess.run(
            ["ps", "-axo", "pid=,ppid=,comm="],
            capture_output=True,
            text=True,
            timeout=20,
        )
    except FileNotFoundError as exc:
        raise SamplingError("macOS process list unavailable: ps command not found") from exc
    except Exception as exc:
        raise SamplingError(f"macOS process list unavailable: {exc}") from exc
    if cp.returncode != 0:
        raise SamplingError(f"ps process list failed (exit {cp.returncode}): {(cp.stderr or '').strip()}")
    table: Dict[int, Tuple[int, str]] = {}
    for pid, ppid, comm in parse_ps_tree(cp.stdout):
        table[pid] = (ppid, comm)
    return table


def _macos_footprint(pid: int) -> Optional[int]:
    exe = shutil.which("footprint")
    if not exe:
        return None
    try:
        cp = subprocess.run([exe, "-p", str(pid)], capture_output=True, text=True, timeout=20)
    except Exception:
        return None
    if cp.returncode != 0:
        return None
    try:
        return parse_macos_footprint((cp.stdout or "") + "\n" + (cp.stderr or ""))
    except SamplingError:
        return None


def _macos_ps_rss(pids: Sequence[int]) -> Dict[int, int]:
    ps = shutil.which("ps")
    if not ps:
        raise SamplingError("macOS ps RSS fallback unavailable: ps command not found")
    pid_arg = ",".join(str(pid) for pid in pids)
    try:
        cp = subprocess.run(
            [ps, "-o", "pid=,rss=", "-p", pid_arg],
            capture_output=True,
            text=True,
            timeout=20,
        )
    except Exception as exc:
        raise SamplingError(f"macOS ps RSS fallback failed: {exc}") from exc
    if cp.returncode != 0:
        raise SamplingError(
            f"macOS ps RSS fallback failed (exit {cp.returncode}): {(cp.stderr or '').strip()}"
        )
    values = parse_ps_rss(cp.stdout)
    missing = [pid for pid in pids if pid not in values]
    if missing:
        raise SamplingError(
            "macOS ps RSS fallback missing pid(s): " + ", ".join(str(pid) for pid in missing)
        )
    return values


def sample_macos(root_pid: int) -> Dict[str, Any]:
    table = _macos_process_table()
    pids = _tree_pids(root_pid, table)

    footprint_values: Dict[int, int] = {}
    footprint_ok = True
    for pid in pids:
        value = _macos_footprint(pid)
        if value is None:
            footprint_ok = False
            break
        footprint_values[pid] = value

    if footprint_ok:
        processes = []
        for pid in pids:
            ppid, comm = table[pid]
            name = os.path.basename(comm) or comm
            processes.append(
                _process_entry(pid, ppid, name, footprint_values[pid], "footprint -p <pid> phys_footprint")
            )
        return _assemble(
            "macos",
            MACOS_METRIC,
            "macOS footprint -p <pid> phys_footprint",
            root_pid,
            processes,
        )

    rss_values = _macos_ps_rss(pids)
    processes = []
    for pid in pids:
        ppid, comm = table[pid]
        name = os.path.basename(comm) or comm
        processes.append(
            _process_entry(pid, ppid, name, rss_values[pid], "ps -o rss= (KiB) fallback")
        )
    warnings = [
        "footprint command unavailable or phys_footprint unparseable; fell back to ps RSS "
        "(KiB) which is NOT equivalent to macOS physical footprint"
    ]
    return _assemble(
        "macos",
        MACOS_FALLBACK_METRIC,
        "macOS ps RSS fallback (best effort, not physical footprint)",
        root_pid,
        processes,
        warnings=warnings,
        fallback=True,
    )


# ---------------------------------------------------------------------------
# Public API + CLI
# ---------------------------------------------------------------------------

def sample_tree(root_pid: int) -> Dict[str, Any]:
    """Sample the memory metric of root_pid and all live descendants."""
    try:
        root_pid = int(root_pid)
    except (TypeError, ValueError) as exc:
        raise SamplingError(f"invalid pid: {root_pid!r}") from exc
    if root_pid <= 0:
        raise SamplingError(f"invalid pid: {root_pid}")
    if sys.platform.startswith("linux"):
        return sample_linux(root_pid)
    if sys.platform == "win32":
        return sample_windows(root_pid)
    if sys.platform == "darwin":
        return sample_macos(root_pid)
    raise SamplingError(f"unsupported platform for memory sampling: {sys.platform}")


def sample_repeated(root_pid: int, samples: int, interval: float) -> List[Dict[str, Any]]:
    if samples < 1:
        raise SamplingError("--samples must be >= 1")
    if interval < 0:
        raise SamplingError("--interval must be >= 0")
    results: List[Dict[str, Any]] = []
    for index in range(samples):
        if index > 0 and interval > 0:
            time.sleep(interval)
        results.append(sample_tree(root_pid))
    return results


def _terminate_process_tree(proc: subprocess.Popen) -> None:
    if proc.poll() is not None:
        return
    if sys.platform == "win32":
        try:
            subprocess.run(
                ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                capture_output=True,
                timeout=15,
            )
        except Exception:
            pass
        try:
            proc.wait(timeout=5)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass
    else:
        try:
            proc.terminate()
        except Exception:
            pass
        try:
            proc.wait(timeout=5)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


def launch_and_sample(
    cmd: Sequence[str], startup_delay: float, samples: int, interval: float
) -> List[Dict[str, Any]]:
    if not cmd:
        raise SamplingError("--launch requires a command after `--`")
    if startup_delay < 0 or interval < 0:
        raise SamplingError("startup delay and interval must be >= 0")
    if samples < 1:
        raise SamplingError("--samples must be >= 1")
    prepared = [part for part in cmd]
    if prepared and prepared[0] == "--":
        prepared = prepared[1:]
    if not prepared:
        raise SamplingError("--launch requires a command after `--`")
    try:
        proc = subprocess.Popen(prepared, stdin=subprocess.DEVNULL)
    except FileNotFoundError as exc:
        raise SamplingError(f"launch command not found: {prepared[0]}") from exc
    try:
        if startup_delay > 0:
            time.sleep(startup_delay)
        if proc.poll() is not None:
            raise SamplingError(
                f"launched process exited before sampling (exit code {proc.returncode})"
            )
        results: List[Dict[str, Any]] = []
        for index in range(samples):
            if index > 0 and interval > 0:
                time.sleep(interval)
            if proc.poll() is not None:
                raise SamplingError(
                    f"launched process exited during sampling (exit code {proc.returncode})"
                )
            results.append(sample_tree(proc.pid))
        return results
    finally:
        _terminate_process_tree(proc)


def _emit_samples(samples: Sequence[Dict[str, Any]], as_json: bool, out_path: Optional[str]) -> None:
    if out_path:
        Path(out_path).write_text(
            "\n".join(json.dumps(sample, ensure_ascii=False) for sample in samples) + "\n",
            encoding="utf-8",
            newline="\n",
        )
    if as_json:
        for sample in samples:
            print(json.dumps(sample, ensure_ascii=False))
        return
    for sample in samples:
        print(
            f"[{sample['platform']}] pid={sample['root_pid']} metric={sample['metric']} "
            f"total={sample['total_mib']:.3f} MiB ({sample['total_bytes']} bytes) "
            f"processes={sample['process_count']} fallback={sample['fallback']}"
        )
        print(f"  method: {sample['method']}")
        for item in sample["processes"]:
            print(
                f"  pid={item['pid']} ppid={item['ppid']} name={item['name']} "
                f"metric={item['metric_mib']:.3f} MiB ({item['metric_bytes']} bytes) "
                f"via {item['method']}"
            )
        for warning in sample["warnings"]:
            print(f"  WARNING: {warning}")


def run_selftest() -> int:
    failures: List[str] = []

    def check(label: str, condition: bool, detail: str = "") -> None:
        if condition:
            print(f"[OK] {label}")
        else:
            failures.append(f"{label} {detail}".strip())
            print(f"[FAIL] {label} {detail}".strip())

    pid, comm, ppid = parse_proc_stat("1234 (my app (x)) S 4321 1234 1234 0 -1 4194304")
    check("proc_stat pid", pid == 1234, str(pid))
    check("proc_stat comm with spaces/parens", comm == "my app (x)", comm)
    check("proc_stat ppid", ppid == 4321, str(ppid))

    pss, rss = parse_linux_pss(
        "Rss: 10 kB\nPss: 4096 kB\nPss_Anon: 100 kB\nVmRSS: 10 kB\n", rolled_up=True
    )
    check("linux smaps_rollup Pss", pss == 4096 * 1024, str(pss))
    check("linux smaps_rollup VmRSS", rss == 10 * 1024, str(rss))

    pss2, rss2 = parse_linux_pss(
        "7f00-7f10 rw-p 00000000 00:00 0\nPss: 1024 kB\n\n7f10-7f20 rw-p 00000000 00:00 0\nPss: 2048 kB\nVmRSS: 4096 kB\n",
        rolled_up=False,
    )
    check("linux smaps sum(Pss)", pss2 == 3072 * 1024, str(pss2))
    check("linux smaps VmRSS", rss2 == 4096 * 1024, str(rss2))

    mb = parse_macos_footprint("...\nphys_footprint: 12 MB\n...", page_size=4096)
    check("macos footprint MB", mb == 12 * 1024 * 1024, str(mb))
    pages = parse_macos_footprint("phys_footprint: 4096 pages\n", page_size=4096)
    check("macos footprint pages", pages == 4096 * 4096, str(pages))
    raw = parse_macos_footprint("phys_footprint: 123456\n", page_size=4096)
    check("macos footprint bytes", raw == 123456, str(raw))

    rss_map = parse_ps_rss(" 111 2048\n 222 4096\n")
    check("ps rss parse", rss_map.get(111) == 2 * 1024 * 1024 and rss_map.get(222) == 4 * 1024 * 1024, str(rss_map))

    tree = parse_ps_tree("    1     0 /sbin/launchd\n   42     1 /usr/bin/app --flag\n")
    check("ps tree parse", tree == [(1, 0, "/sbin/launchd"), (42, 1, "/usr/bin/app --flag")], str(tree))

    if sys.platform == "win32":
        try:
            sample = sample_tree(os.getpid())
        except SamplingError as exc:
            check("windows self sample", False, str(exc))
        else:
            check(
                "windows self sample",
                sample["platform"] == "windows"
                and sample["metric"] == WINDOWS_METRIC
                and sample["root_pid"] == os.getpid()
                and sample["total_bytes"] > 0,
                f"metric={sample['metric']} total={sample['total_bytes']} fallback={sample['fallback']}",
            )
    else:
        print(f"[SKIP] live platform sample not run on {sys.platform} (parser selftest only)")

    if failures:
        print(f"RESULT: FAIL ({len(failures)} failure(s))")
        return 1
    print("RESULT: PASS")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Sample process-tree memory (Windows private commit / Linux PSS / macOS footprint)",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=(
            "Examples (options must precede --launch; everything after -- is the child command):\n"
            "  python scripts/native/memory_sample.py --pid 1234 --json\n"
            "  python scripts/native/memory_sample.py --samples 3 --interval 2 --json --launch -- ./JokerShell\n"
            "  python scripts/native/memory_sample.py --selftest\n"
        ),
    )
    parser.add_argument("--pid", type=int, default=None, help="root process id")
    parser.add_argument(
        "--launch",
        action="store_true",
        help="launch COMMAND, sample its process tree, then terminate it (put options before --launch)",
    )
    parser.add_argument(
        "command",
        nargs=argparse.REMAINDER,
        metavar="-- CMD [ARGS...]",
        help="child command for --launch (everything after --)",
    )
    parser.add_argument("--startup-delay", type=float, default=1.0, help="seconds to wait after launch (default 1.0)")
    parser.add_argument("--samples", type=int, default=1, help="number of samples (default 1)")
    parser.add_argument("--interval", type=float, default=1.0, help="seconds between samples (default 1.0)")
    parser.add_argument("--json", action="store_true", help="print one JSON object per sample (JSON Lines)")
    parser.add_argument("--out", default=None, help="write JSON Lines to this file")
    parser.add_argument("--selftest", action="store_true", help="run parser selftests (and a live sample on Windows)")
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.selftest:
            return run_selftest()
        if args.pid is not None and args.launch:
            parser.error("use either --pid or --launch, not both")
        if not args.launch and args.command:
            parser.error("unexpected arguments before --launch: " + " ".join(args.command))
        if args.pid is None and not args.launch:
            parser.error("specify --pid PID, --launch -- COMMAND ..., or --selftest")
        if args.pid is not None:
            samples = sample_repeated(args.pid, args.samples, args.interval)
        else:
            samples = launch_and_sample(args.command, args.startup_delay, args.samples, args.interval)
        _emit_samples(samples, args.json, args.out)
        return 0
    except SamplingError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    except NativeError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        print("ERROR: interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())
