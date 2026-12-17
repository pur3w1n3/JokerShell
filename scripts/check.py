#!/usr/bin/env python3
"""Cross-platform full verification for JokerShell (Windows / macOS / Linux).

Runs: fmt, clippy, workspace tests, legacy feature, zero-plaintext audit,
VNC/RDP wire tests, telnet negotiation, frontend (Tauri UI) build, and the
app's end-to-end self-checks. No Windows-only API is used.

Usage: python scripts/check.py
"""
import os
import shutil
import subprocess
import sys
from pathlib import Path

# Ensure cargo is discoverable (rustup installs to ~/.cargo/bin on all platforms).
_cargo_bin = str(Path.home() / ".cargo" / "bin")
if _cargo_bin not in os.environ.get("PATH", ""):
    os.environ["PATH"] = _cargo_bin + os.pathsep + os.environ.get("PATH", "")

ROOT = Path(__file__).resolve().parent.parent
EXE_NAME = "app.exe" if sys.platform == "win32" else "app"


def run(label, args):
    print("=== %s ===" % label, flush=True)
    proc = subprocess.run(args, cwd=ROOT, capture_output=True)
    sout = proc.stdout.decode("utf-8", errors="replace")
    serr = proc.stderr.decode("utf-8", errors="replace")
    tail = [l for l in (sout + serr).splitlines()
            if any(k in l for k in ("test result:", "Finished", "error[", "error:", "PASSED", "RESULT"))]
    for line in tail[:8]:
        print("  " + line)
    if proc.returncode != 0:
        print("%s FAILED (exit %d)" % (label, proc.returncode))
        print(sout[-1500:])
        print(serr[-1500:])
        sys.exit(proc.returncode)


def run_app_mode(mode, expect):
    exe = ROOT / "target" / "debug" / EXE_NAME
    # Decode explicitly as UTF-8 (Windows default locale is GBK and would fail on CJK logs).
    proc = subprocess.run([str(exe), mode], cwd=ROOT, capture_output=True, timeout=30)
    out = proc.stdout.decode("utf-8", errors="replace")
    ok = expect in out and proc.returncode == 0
    print("  mode=%s exit=%d %s" % (mode, proc.returncode, "PASS" if ok else "FAIL"))
    if not ok:
        print(out[-1000:])
        sys.exit(1)


def main():
    if shutil.which("cargo") is None:
        print("cargo not found; ensure Rust toolchain is on PATH")
        sys.exit(1)

    run("1. fmt", ["cargo", "fmt", "--all", "--", "--check"])
    run("2. clippy", ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"])
    run("3. tests", ["cargo", "test", "--workspace"])
    run("4. rdp legacy", ["cargo", "test", "-p", "jsh-rdp", "--features", "legacy-rdp"])
    run("5. zero-plaintext audit", ["cargo", "test", "-p", "jsh-store", "--test", "zero_plaintext_audit"])
    run("6. VNC wire", ["cargo", "test", "-p", "jsh-vnc", "--test", "rfb_wire"])
    run("7. RDP wire", ["cargo", "test", "-p", "jsh-rdp", "--test", "rdp_nego_wire"])
    run("7b. SSH wire", ["cargo", "test", "-p", "jsh-ssh", "--test", "ssh_wire"])
    run("8. telnet negotiation", ["cargo", "test", "-p", "jsh-telnet"])
    run("8b. vnc auth unit", ["cargo", "test", "-p", "jsh-vnc", "--lib"])

    print("=== 9. frontend build (Tauri UI) ===", flush=True)
    npm = shutil.which("npm")
    if npm is None:
        print("npm not found; ensure Node.js is on PATH")
        sys.exit(1)
    run("9a. frontend install", [npm, "--prefix", str(ROOT / "ui"), "install", "--no-audit", "--no-fund"])
    run("9b. frontend build", [npm, "--prefix", str(ROOT / "ui"), "run", "build"])
    node = shutil.which("node")
    if node is None:
        print("node not found; ensure Node.js is on PATH")
        sys.exit(1)
    ui_tests = sorted(str(p) for p in (ROOT / "ui" / "tests").glob("*.test.ts"))
    run("9c. frontend tests", [node, "--test", *ui_tests])

    print("=== 10. e2e self-check ===", flush=True)
    subprocess.run(["cargo", "build", "-p", "app"], cwd=ROOT, check=True)
    run_app_mode("--smoke", "SMOKE_RESULT: PASS")
    print("=== ALL CHECKS PASSED ===", flush=True)


if __name__ == "__main__":
    main()
