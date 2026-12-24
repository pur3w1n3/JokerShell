#!/usr/bin/env python3
"""Cross-platform build/check driver for the JokerShell native (Rust + Slint) entry.

The native desktop workspace (`desktop/`) is being implemented separately. When it
is absent, `check`, `build`, `fetch`, `deps-check` and `verify-package` fail with a
clear error (exit 2) instead of silently succeeding. CI calls `preflight`, which
emits an explicit skip signal (`ready=false` + NOT_BUILT.txt) so the six-target
matrix can run before desktop/ lands without pretending anything was built.

Usage:
  python scripts/native/build.py detect
  python scripts/native/build.py preflight --target <triple> [--github-output [PATH]]
  python scripts/native/build.py fetch       --target <triple> --locked
  python scripts/native/build.py check       --target <triple> [--locked] [--offline]
  python scripts/native/build.py deps-check  --target <triple> [--locked] [--offline]
  python scripts/native/build.py build       --target <triple> [--locked] [--offline]
  python scripts/native/build.py verify-binary --binary <path> [--platform windows|macos|linux]
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent))

from common import (  # noqa: E402
    DEFAULT_OUT_DIR,
    NATIVE_TARGET_DIR,
    TARGET_ORDER,
    NativeError,
    cargo_env,
    check_binary_runtime_deps,
    get_target,
    git_commit,
    host_arch,
    host_matches_target,
    host_platform,
    inspect_desktop,
    is_forbidden_crate,
    locate_built_binary,
    read_github_output,
    rel,
    require_desktop,
    require_host_target,
    run_command,
    sha256_file,
    utc_now,
    write_github_output,
)


def resolve_target(value: Optional[str]) -> str:
    triple = value or require_host_target()
    get_target(triple)  # validate
    return triple


def cargo_common(info: Any, triple: str, args: argparse.Namespace) -> List[str]:
    cmd = [
        "cargo",
        "--manifest-path",
        str(info.manifest),
        "--package",
        str(info.package),
        "--target",
        triple,
        "--target-dir",
        str(NATIVE_TARGET_DIR),
    ]
    if getattr(args, "locked", False):
        cmd.append("--locked")
    if getattr(args, "offline", False):
        cmd.append("--offline")
    return cmd


def emit_github_output(args: argparse.Namespace, pairs: Dict[str, Any]) -> None:
    output = read_github_output(getattr(args, "github_output", None))
    if output is not None:
        write_github_output(output, pairs)


def cmd_detect(args: argparse.Namespace) -> int:
    info = inspect_desktop()
    print(f"desktop_ready: {'yes' if info.ready else 'no'}")
    print(f"manifest: {rel(info.manifest)}")
    print(f"package: {info.package or '(not detected)'}")
    print(f"binaries: {', '.join(info.bins) if info.bins else '(not detected)'}")
    print(f"workspace: {info.workspace}")
    print(f"reason: {info.reason}")
    if info.hint:
        print(f"hint: {info.hint}")
    emit_github_output(
        args,
        {
            "ready": "true" if info.ready else "false",
            "package": info.package or "",
            "manifest": rel(info.manifest),
            "workspace": info.workspace,
            "reason": info.reason,
        },
    )
    return 0


def _tool_version(cmd: Sequence[str]) -> str:
    import shutil
    import subprocess

    if shutil.which(cmd[0]) is None:
        return "not found"
    try:
        cp = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
        if cp.returncode == 0:
            return cp.stdout.strip().splitlines()[0] if cp.stdout.strip() else "ok"
        return f"error (exit {cp.returncode})"
    except Exception as exc:  # pragma: no cover - best effort diagnostics
        return f"error ({exc})"


def cmd_preflight(args: argparse.Namespace) -> int:
    triple = resolve_target(args.target)
    spec = get_target(triple)
    if host_platform() != spec.platform:
        raise NativeError(
            f"runner/target mismatch: host platform is {host_platform()} ({host_arch()}) "
            f"but target {triple} requires a {spec.platform} runner ({spec.runner}); "
            "refusing to run a misleading cross-platform preflight"
        )
    for warning in host_matches_target(triple):
        print(f"WARNING: {warning}")

    print(f"target: {triple}")
    print(f"runner: {spec.runner}")
    print(f"python: {sys.version.split()[0]}")
    print(f"rustc: {_tool_version(['rustc', '--version'])}")
    print(f"cargo: {_tool_version(['cargo', '--version'])}")
    print(f"commit: {git_commit()}")

    info = inspect_desktop()
    out_dir = Path(args.out_dir)
    print(f"desktop manifest: {rel(info.manifest)} ({'present' if info.ready else 'absent'})")

    if not info.ready:
        out_dir.mkdir(parents=True, exist_ok=True)
        marker = out_dir / "NOT_BUILT.txt"
        marker.write_text(
            "\n".join(
                [
                    "JokerShell native test channel - NOT BUILT",
                    f"target: {spec.triple}",
                    f"platform: {spec.platform} / {spec.arch}",
                    f"commit: {git_commit()}",
                    f"generated_at: {utc_now()}",
                    "status: skipped (desktop workspace not present at this commit)",
                    f"reason: {info.reason}",
                    "hint: " + info.hint,
                    "note: This artifact is an explicit skip marker, not a build or acceptance pass.",
                    "",
                ]
            ),
            encoding="utf-8",
        )
        print(f"SKIP: {info.reason}")
        print(f"SKIP: wrote explicit status marker {rel(marker)}")
        print("SKIP: no native binary, installer or portable package was produced.")
        emit_github_output(
            args,
            {
                "ready": "false",
                "package": "",
                "manifest": rel(info.manifest),
                "workspace": info.workspace,
                "reason": info.reason,
            },
        )
        return 0

    if not info.package:
        raise NativeError(
            "desktop/Cargo.toml exists but has no [package].name; cannot determine the native package."
        )
    if not info.workspace_ok:
        print(f"WARNING: {info.hint}")
    stale_marker = out_dir / "NOT_BUILT.txt"
    if stale_marker.exists():
        stale_marker.unlink()
    print(f"READY: package={info.package} bins={info.bins} workspace={info.workspace}")
    emit_github_output(
        args,
        {
            "ready": "true",
            "package": info.package,
            "manifest": rel(info.manifest),
            "workspace": info.workspace,
            "reason": info.reason,
        },
    )
    return 0


def cmd_fetch(args: argparse.Namespace) -> int:
    triple = resolve_target(args.target)
    info = require_desktop()
    cmd = [
        "cargo",
        "fetch",
        "--manifest-path",
        str(info.manifest),
        "--target",
        triple,
    ]
    if args.locked:
        cmd.append("--locked")
    run_command(cmd, env=cargo_env())
    print(f"[OK] fetched locked dependencies for {triple}")
    return 0


def cmd_check(args: argparse.Namespace) -> int:
    triple = resolve_target(args.target)
    info = require_desktop()
    base_env = cargo_env()

    if not args.no_fmt:
        fmt_cmd = [
            "cargo",
            "fmt",
            "--manifest-path",
            str(info.manifest),
            "--package",
            str(info.package),
            "--",
            "--check",
        ]
        run_command(fmt_cmd, env=base_env)

    if not args.no_clippy:
        clippy_cmd = ["cargo", "clippy"] + cargo_common(info, triple, args)[1:]
        clippy_cmd += ["--all-targets", "--", "-D", "warnings"]
        run_command(clippy_cmd, env=base_env)

    if not args.no_test:
        test_cmd = ["cargo", "test"] + cargo_common(info, triple, args)[1:]
        run_command(test_cmd, env=base_env)

    print(f"[OK] check passed for {triple} (package={info.package})")
    return 0


def cmd_build(args: argparse.Namespace) -> int:
    triple = resolve_target(args.target)
    info = require_desktop()
    cmd = ["cargo", "build"] + cargo_common(info, triple, args)[1:] + ["--release"]
    run_command(cmd, env=cargo_env())
    binary = locate_built_binary(triple)
    size_mib = binary.stat().st_size / (1024 * 1024)
    digest = sha256_file(binary)
    print(f"[OK] release binary: {rel(binary)}")
    print(f"     size: {size_mib:.2f} MiB, sha256: {digest}")
    return 0


def cmd_deps_check(args: argparse.Namespace) -> int:
    triple = resolve_target(args.target)
    info = require_desktop()
    # `cargo tree` does not accept cargo build options such as --target-dir.
    cmd = [
        "cargo",
        "tree",
        "--manifest-path",
        str(info.manifest),
        "--package",
        str(info.package),
        "--target",
        triple,
    ]
    if args.locked:
        cmd.append("--locked")
    if args.offline:
        cmd.append("--offline")
    cmd += ["--prefix", "none", "--no-dedupe", "--format", "{p}"]
    cp = run_command(cmd, env=cargo_env(), capture=True, quiet=args.json)

    crates: List[str] = []
    seen = set()

    for line in cp.stdout.splitlines():
        text = line.strip()
        if not text:
            continue
        match = re.match(r"^([A-Za-z0-9_-]+)\s+v\d", text)
        if match:
            name = match.group(1)
            if name not in seen:
                seen.add(name)
                crates.append(name)

    if not crates:
        raise NativeError(
            "could not parse `cargo tree` output for dependency audit; "
            f"unexpected output: {(cp.stdout or '')[:400]!r}"
        )

    forbidden = sorted(name for name in crates if is_forbidden_crate(name))
    report = {
        "schema": "jokershell-native-deps-check/v1",
        "target": triple,
        "package": info.package,
        "crates_checked": len(crates),
        "forbidden_crates": forbidden,
        "ok": len(forbidden) == 0,
    }
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    if forbidden:
        print(
            "[FAIL] dependency tree contains Tauri/WebKit/GTK crates: "
            + ", ".join(forbidden),
            file=sys.stderr,
        )
        return 1
    if not args.json:
        print(
            f"[OK] cargo tree ({triple}): {len(crates)} crates inspected; "
            "no Tauri/WebKit/GTK runtime crates found"
        )
    return 0


def cmd_verify_binary(args: argparse.Namespace) -> int:
    binary = Path(args.binary)
    report = check_binary_runtime_deps(binary, args.platform)
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
    if report["forbidden"]:
        print(f"[FAIL] forbidden runtime dependencies in {rel(binary)}:", file=sys.stderr)
        for item in report["forbidden"]:
            print(f"  - {item['name']} (matched {item['pattern']})", file=sys.stderr)
        return 1
    if not args.json:
        print(
            f"[OK] {rel(binary)} ({report['platform']}, {report['method']}): "
            f"{len(report['dependencies'])} runtime dependencies, none forbidden"
        )
    return 0


def add_target_arg(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--target",
        default=None,
        help="Rust target triple (default: host target; must be one of the six matrix targets)",
    )


def add_cargo_flags(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--offline", action="store_true", help="pass --offline to cargo")
    parser.add_argument("--locked", action="store_true", help="pass --locked to cargo")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="JokerShell native desktop build/check driver (test channel)",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="Targets: " + ", ".join(TARGET_ORDER),
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("detect", help="report whether desktop/Cargo.toml is present")
    p.add_argument(
        "--github-output",
        nargs="?",
        const="@env",
        default=None,
        metavar="PATH",
        help="also write ready/package/manifest/reason to GITHUB_OUTPUT (or PATH)",
    )
    p.set_defaults(func=cmd_detect)

    p = sub.add_parser("preflight", help="CI preflight: tool versions, target/host check, desktop detection")
    add_target_arg(p)
    p.add_argument("--out-dir", default=str(DEFAULT_OUT_DIR), help="where NOT_BUILT.txt is written when desktop is absent")
    p.add_argument(
        "--github-output",
        nargs="?",
        const="@env",
        default=None,
        metavar="PATH",
        help="write ready/package/manifest/workspace/reason to GITHUB_OUTPUT (or PATH)",
    )
    p.set_defaults(func=cmd_preflight)

    p = sub.add_parser("fetch", help="fetch locked dependencies while the network is allowed")
    add_target_arg(p)
    p.add_argument("--locked", action="store_true", help="require Cargo.lock to be up to date")
    p.set_defaults(func=cmd_fetch)

    p = sub.add_parser("check", help="run cargo fmt --check, clippy -D warnings and tests for desktop")
    add_target_arg(p)
    add_cargo_flags(p)
    p.add_argument("--no-fmt", action="store_true")
    p.add_argument("--no-clippy", action="store_true")
    p.add_argument("--no-test", action="store_true")
    p.set_defaults(func=cmd_check)

    p = sub.add_parser("build", help="build the desktop package in release mode")
    add_target_arg(p)
    add_cargo_flags(p)
    p.set_defaults(func=cmd_build)

    p = sub.add_parser("deps-check", help="audit cargo tree for Tauri/WebKit/GTK crates")
    add_target_arg(p)
    add_cargo_flags(p)
    p.add_argument("--json", action="store_true", help="print JSON report")
    p.set_defaults(func=cmd_deps_check)

    p = sub.add_parser("verify-binary", help="audit a built binary's runtime imports (PE/ELF/Mach-O)")
    p.add_argument("--binary", required=True)
    p.add_argument("--platform", choices=["windows", "macos", "linux"], default=None)
    p.add_argument("--json", action="store_true", help="print JSON report")
    p.set_defaults(func=cmd_verify_binary)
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
