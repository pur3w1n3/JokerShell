#!/usr/bin/env python3
"""Validate the native desktop six-target GitHub Actions workflow.

Checks (parsed with PyYAML when available, plus text fallback when PyYAML is
missing or `--no-yaml` is passed):
  * workflow YAML is parseable; workflow_dispatch / pull_request / push triggers
  * all six targets and runners are present (same matrix as release.yml)
  * strategy fail-fast is explicitly false and a job timeout is set
  * every actions/upload-artifact step explicitly sets retention-days: 1
  * asset / artifact naming is consistent with scripts/native/package.py
    (JokerShell-native-<platform>-<arch>-...), distinct from production assets
  * Linux dependency step does not install WebKitGTK/GTK3 Tauri runtime packages
  * macOS signing/notarization steps are optional, guarded by env (secrets are
    never referenced directly in `if:`), and secrets are mapped at job env
  * workflow only builds/tests/packages artifacts: no release publishing or
    contents: write permission

Exit codes: 0 = PASS, 1 = FAIL.
"""
from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))

from common import REPO_ROOT, TARGET_ORDER, TARGETS, get_target  # noqa: E402

DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "native-desktop.yml"
SCRIPTS_DIR = Path(__file__).resolve().parent

EXPECTED_MATRIX = {
    "x86_64-pc-windows-msvc": ("windows-latest", "windows", "x86_64", "nsis"),
    "aarch64-pc-windows-msvc": ("windows-11-arm", "windows", "arm64", "nsis"),
    "x86_64-apple-darwin": ("macos-15-intel", "macos", "x86_64", "dmg"),
    "aarch64-apple-darwin": ("macos-15", "macos", "arm64", "dmg"),
    "x86_64-unknown-linux-gnu": ("ubuntu-24.04", "linux", "x86_64", "deb"),
    "aarch64-unknown-linux-gnu": ("ubuntu-24.04-arm", "linux", "arm64", "deb"),
}
REQUIRED_TRIGGER_PATHS = (
    ".github/workflows/native-desktop.yml",
    "desktop/**",
    "scripts/native/**",
    "crates/**",
)
REQUIRED_SCRIPT_FILES = (
    "build.py",
    "build.sh",
    "package.py",
    "collect_evidence.py",
    "memory_sample.py",
    "check_workflow.py",
    "test_packaging.py",
    "README.md",
)
FORBIDDEN_LINUX_DEPS = (
    "libwebkit2gtk",
    "libjavascriptcoregtk",
    "libsoup",
    "libgtk-3",
    "libgtk-4",
    "libayatana-appindicator",
    "libappindicator",
    "libxdo",
    "librsvg2",
    "webkit2gtk",
    "gtk-3-dev",
)
REQUIRED_LINUX_DEPS = ("libxkbcommon-dev", "libfontconfig1-dev", "libfreetype-dev")
REQUIRED_SECRET_KEYS = (
    "MACOS_CERT_P12_B64",
    "MACOS_CERT_PASSWORD",
    "MACOS_SIGN_IDENTITY",
    "MACOS_NOTARY_APPLE_ID",
    "MACOS_NOTARY_TEAM_ID",
    "MACOS_NOTARY_PASSWORD",
)


class Report:
    def __init__(self) -> None:
        self.checks: List[Dict[str, Any]] = []

    def add(self, ok: bool, label: str, detail: str = "") -> None:
        self.checks.append({"ok": bool(ok), "label": label, "detail": detail})

    @property
    def failures(self) -> List[Dict[str, Any]]:
        return [item for item in self.checks if not item["ok"]]


def _load_yaml(text: str) -> Tuple[Optional[Any], str, bool]:
    try:
        import yaml  # type: ignore
    except ImportError:
        return None, "PyYAML not installed", False
    try:
        return yaml.safe_load(text), "", True
    except Exception as exc:  # pragma: no cover - error message depends on PyYAML
        return None, str(exc), True


def _on_block(data: Dict[str, Any]) -> Any:
    if "on" in data:
        return data.get("on")
    if True in data:  # PyYAML 1.1 parses unquoted `on` as boolean True
        return data.get(True)
    return None


def _triggers(parsed: Any, report: Report) -> None:
    if not isinstance(parsed, dict):
        report.add(False, "workflow root is a mapping", f"got {type(parsed).__name__}")
        return
    report.add(True, "workflow has a top-level name", str(parsed.get("name", "")))
    on_block = _on_block(parsed)
    if isinstance(on_block, str):
        triggers = {on_block}
    elif isinstance(on_block, list):
        triggers = set(str(item) for item in on_block)
    elif isinstance(on_block, dict):
        triggers = set(on_block.keys())
    else:
        triggers = set()
    for trigger in ("workflow_dispatch", "pull_request", "push"):
        report.add(trigger in triggers, f"trigger `{trigger}` present", f"found {sorted(triggers)}")
    if isinstance(on_block, dict):
        for trigger in ("pull_request", "push"):
            block = on_block.get(trigger)
            paths: List[str] = []
            if isinstance(block, dict) and isinstance(block.get("paths"), list):
                paths = [str(item) for item in block["paths"]]
            missing = [item for item in REQUIRED_TRIGGER_PATHS if item not in paths]
            report.add(
                not missing,
                f"{trigger} path filter covers native desktop inputs",
                f"missing: {missing}" if missing else f"{len(paths)} path(s)",
            )
        push_block = on_block.get("push")
        branches = push_block.get("branches") if isinstance(push_block, dict) else None
        report.add(
            isinstance(branches, list) and "main" in [str(b) for b in branches],
            "push trigger is limited to main branch",
            f"branches={branches}",
        )


def _permissions(parsed: Any, report: Report) -> None:
    if not isinstance(parsed, dict):
        return
    perms = parsed.get("permissions")
    ok = perms == {"contents": "read"} or (
        isinstance(perms, dict) and perms.get("contents") == "read" and "write" not in json.dumps(perms)
    )
    report.add(ok, "permissions are read-only (contents: read)", f"permissions={perms!r}")


def _find_main_matrix(parsed: Any, report: Report) -> Optional[Dict[str, Any]]:
    if not isinstance(parsed, dict):
        return None
    jobs = parsed.get("jobs")
    if not isinstance(jobs, dict):
        report.add(False, "workflow defines jobs", "jobs missing or not a mapping")
        return None
    candidates: List[Tuple[str, Dict[str, Any]]] = []
    for job_id, job in jobs.items():
        if not isinstance(job, dict):
            continue
        strategy = job.get("strategy")
        if isinstance(strategy, dict) and isinstance(strategy.get("matrix"), dict):
            matrix = strategy["matrix"]
            include = matrix.get("include")
            if isinstance(include, list) and any(isinstance(row, dict) and "target" in row for row in include):
                candidates.append((str(job_id), job))
    report.add(len(candidates) == 1, "exactly one six-target matrix job found", f"found {[c[0] for c in candidates]}")
    if len(candidates) != 1:
        return None
    job_id, job = candidates[0]
    strategy = job["strategy"]
    report.add(
        strategy.get("fail-fast") is False,
        "matrix strategy fail-fast is explicitly false",
        f"fail-fast={strategy.get('fail-fast')!r}",
    )
    timeout = job.get("timeout-minutes")
    report.add(
        isinstance(timeout, (int, float)) and timeout > 0,
        "matrix job has timeout-minutes",
        f"timeout-minutes={timeout!r}",
    )
    runs_on = job.get("runs-on")
    report.add(
        isinstance(runs_on, str) and "matrix.os" in runs_on,
        "matrix job runs-on uses matrix.os",
        f"runs-on={runs_on!r}",
    )

    include = strategy["matrix"]["include"]
    seen: Dict[str, Dict[str, Any]] = {}
    duplicates: List[str] = []
    for row in include:
        if not isinstance(row, dict):
            continue
        target = row.get("target")
        if not isinstance(target, str):
            continue
        if target in seen:
            duplicates.append(target)
        seen[target] = row
    missing = [triple for triple in EXPECTED_MATRIX if triple not in seen]
    extra = [triple for triple in seen if triple not in EXPECTED_MATRIX]
    report.add(
        not missing and not extra and not duplicates,
        "matrix contains exactly the six expected Rust target triples",
        f"missing={missing} extra={extra} duplicates={duplicates}",
    )
    mismatches: List[str] = []
    for triple, (runner, platform, arch, bundle) in EXPECTED_MATRIX.items():
        row = seen.get(triple)
        if not row:
            continue
        actual = (row.get("os"), row.get("platform"), row.get("arch"), row.get("bundle"))
        expected = (runner, platform, arch, bundle)
        if actual != expected:
            mismatches.append(f"{triple}: expected {expected}, got {actual}")
    report.add(
        not mismatches,
        "six-target runner/platform/arch/bundle matrix matches release.yml convention",
        "; ".join(mismatches),
    )
    # macOS deployment targets documented per arch.
    mac_rows = {t: seen.get(t) for t in ("x86_64-apple-darwin", "aarch64-apple-darwin")}
    mac_ok = all(
        isinstance(r, dict) and isinstance(r.get("macos_deployment_target"), str) and r.get("macos_deployment_target")
        for r in mac_rows.values()
    )
    report.add(mac_ok, "macOS matrix rows carry macos_deployment_target", f"rows={mac_rows}")
    return job


def _upload_steps_parsed(parsed: Any, report: Report) -> List[Dict[str, Any]]:
    jobs = parsed.get("jobs") if isinstance(parsed, dict) else None
    uploads: List[Dict[str, Any]] = []
    if not isinstance(jobs, dict):
        report.add(False, "jobs available for upload-artifact scan", "jobs missing")
        return uploads
    for job_id, job in jobs.items():
        if not isinstance(job, dict):
            continue
        steps = job.get("steps")
        if not isinstance(steps, list):
            continue
        for step in steps:
            if not isinstance(step, dict):
                continue
            uses = str(step.get("uses") or "")
            if not re.match(r"actions/upload-artifact(@|\s|$)", uses):
                continue
            if "actions/upload-artifact/" in uses:
                continue
            uploads.append(step)
    report.add(len(uploads) >= 1, "at least one actions/upload-artifact step present", f"found {len(uploads)}")
    for index, step in enumerate(uploads, 1):
        with_block = step.get("with")
        value = None
        has_key = False
        if isinstance(with_block, dict) and "retention-days" in with_block:
            has_key = True
            value = with_block.get("retention-days")
        ok = has_key and str(value).strip() == "1"
        report.add(
            ok,
            f"upload-artifact step #{index} ({step.get('name', 'unnamed')}) sets retention-days: 1",
            f"retention-days={value!r}",
        )
        if isinstance(with_block, dict):
            name_expr = str(with_block.get("name", ""))
            report.add(
                name_expr == f"{'JokerShell-native-'}${{{{ matrix.platform }}}}-${{{{ matrix.arch }}}}" or (
                    name_expr.startswith("JokerShell-native-")
                    and "matrix.platform" in name_expr
                    and "matrix.arch" in name_expr
                ),
                f"upload-artifact step #{index} artifact name uses JokerShell-native-<platform>-<arch>",
                f"name={name_expr!r}",
            )
            path_expr = str(with_block.get("path", ""))
            report.add(
                "dist-out/native" in path_expr,
                f"upload-artifact step #{index} uploads from dist-out/native",
                f"path={path_expr!r}",
            )
            report.add(
                str(with_block.get("if-no-files-found", "")) == "error",
                f"upload-artifact step #{index} sets if-no-files-found: error",
                f"if-no-files-found={with_block.get('if-no-files-found')!r}",
            )
        else:
            report.add(False, f"upload-artifact step #{index} has a with mapping", f"with={with_block!r}")
    return uploads


def _steps_parsed(parsed: Any) -> List[Dict[str, Any]]:
    steps: List[Dict[str, Any]] = []
    jobs = parsed.get("jobs") if isinstance(parsed, dict) else None
    if not isinstance(jobs, dict):
        return steps
    for job in jobs.values():
        if isinstance(job, dict) and isinstance(job.get("steps"), list):
            for step in job["steps"]:
                if isinstance(step, dict):
                    steps.append(step)
    return steps


def _linux_deps_parsed(parsed: Any, report: Report) -> None:
    found_step = False
    offending: List[str] = []
    missing_required: List[str] = []
    for step in _steps_parsed(parsed):
        name = str(step.get("name", ""))
        run = step.get("run")
        if not isinstance(run, str):
            continue
        if "apt-get install" not in run:
            continue
        found_step = True
        command_lines: List[str] = []
        for raw in run.splitlines():
            line = raw.split("#", 1)[0]
            # join line continuations for token checks
            command_lines.append(line)
        joined = " ".join(command_lines)
        for dep in FORBIDDEN_LINUX_DEPS:
            if dep in joined:
                offending.append(dep)
        for dep in REQUIRED_LINUX_DEPS:
            if dep not in joined:
                missing_required.append(dep)
    report.add(found_step, "Linux apt-get dependency install step present", "")
    if found_step:
        report.add(
            not offending,
            "Linux dependency install excludes WebKitGTK/GTK3/AppIndicator/xdo (Tauri legacy deps)",
            f"forbidden tokens in install command: {sorted(set(offending))}",
        )
        report.add(
            not missing_required,
            "Linux dependency install includes core Slint/Winit build deps (xkbcommon/fontconfig/freetype)",
            f"missing: {missing_required}",
        )


def _signing_checks_parsed(parsed: Any, report: Report, text: str) -> None:
    steps = _steps_parsed(parsed)
    bad_if: List[str] = []
    for step in steps:
        cond = step.get("if")
        if isinstance(cond, str) and re.search(r"\bsecrets\.", cond):
            bad_if.append(str(step.get("name", "unnamed")))
    report.add(
        not bad_if,
        "no secrets.* referenced directly in step `if:` conditions",
        f"steps: {bad_if}",
    )
    cert_steps = [
        step
        for step in steps
        if isinstance(step.get("run"), str)
        and "security create-keychain" in str(step.get("run"))
    ]
    report.add(len(cert_steps) == 1, "macOS keychain import step present once", f"found {len(cert_steps)}")
    if cert_steps:
        cond = str(cert_steps[0].get("if", ""))
        report.add(
            "runner.os == 'macOS'" in cond and "env.MACOS_CERT_P12_B64 != ''" in cond,
            "macOS keychain import is conditional on macOS + protected env secret",
            f"if={cond!r}",
        )
    jobs = parsed.get("jobs") if isinstance(parsed, dict) else {}
    env_values: Dict[str, str] = {}
    if isinstance(jobs, dict):
        for job in jobs.values():
            if isinstance(job, dict) and isinstance(job.get("env"), dict):
                for key, value in job["env"].items():
                    env_values[str(key)] = str(value)
    missing_env = [
        key
        for key in REQUIRED_SECRET_KEYS
        if key not in env_values or f"secrets.{key}" not in env_values[key]
    ]
    report.add(
        not missing_env,
        "macOS signing/notarization secrets are mapped through job-level env",
        f"missing/unmapped: {missing_env}",
    )
    report.add(
        "notarytool" in text or ("MACOS_NOTARY_APPLE_ID" in text and "MACOS_NOTARY_TEAM_ID" in text),
        "macOS notarization path is wired (notarytool via package.py env or workflow step)",
        "",
    )
    report.add(
        "codesign" in text or "codesign" in (SCRIPTS_DIR / "package.py").read_text(encoding="utf-8"),
        "macOS codesign path is wired",
        "",
    )
    report.add(
        "package.py" in text and "MACOS_SIGN_IDENTITY" in text,
        "package step receives macOS signing env conditionally (empty env -> unsigned, recorded)",
        "",
    )


def _publish_forbidden_checks(text: str, report: Report) -> None:
    for token, label in (
        ("softprops/action-gh-release", "no GitHub Release publishing action"),
        ("contents: write", "no contents: write permission in workflow"),
        ("gh release", "no gh release command"),
        ("git push", "no git push in workflow"),
    ):
        report.add(token not in text, label, f"found forbidden token: {token}")
    report.add(
        re.search(r"(?m)^\s{2}release:\s*$", text) is None,
        "workflow has no release publishing job (independent from release.yml)",
        "",
    )


def _text_checks(text: str, report: Report) -> None:
    # Triggers (text fallback / complementary token checks).
    for token in ("workflow_dispatch:", "pull_request:", "push:"):
        report.add(token in text, f"text: trigger token {token!r} present", "")
    for path_token in REQUIRED_TRIGGER_PATHS:
        report.add(
            f'"{path_token}"' in text or f"'{path_token}'" in text or f"- {path_token}" in text,
            f"text: path filter includes {path_token}",
            "",
        )
    report.add("pull_request:" in text and "push:" in text, "text: both PR and push triggers present", "")
    report.add(
        re.search(r"(?m)^\s*fail-fast:\s*false\s*$", text) is not None,
        "text: strategy fail-fast: false present",
        "",
    )
    # Six targets and runners by literal token.
    missing_tokens = [
        triple for triple in TARGET_ORDER if not re.search(rf"(?m)^\s*(?:-\s+)?target:\s*{re.escape(triple)}\s*$", text)
    ]
    report.add(not missing_tokens, "text: six target triples present in matrix", f"missing: {missing_tokens}")
    missing_runners = []
    for triple in TARGET_ORDER:
        runner = EXPECTED_MATRIX[triple][0]
        if not re.search(rf"(?m)^\s*(?:-\s+)?os:\s*{re.escape(runner)}\s*$", text):
            missing_runners.append(runner)
    report.add(not missing_runners, "text: six runner names present in matrix", f"missing: {missing_runners}")
    # Upload-artifact retention scan (works without PyYAML).
    uploads = _scan_upload_steps_text(text)
    report.add(len(uploads) >= 1, "text: at least one upload-artifact step found", f"found {len(uploads)}")
    for index, block in enumerate(uploads, 1):
        has_retention = (
            re.search(r"(?m)^\s*retention-days:\s*['\"]?1['\"]?\s*(?:#.*)?$", block) is not None
        )
        report.add(
            has_retention,
            f"text: upload-artifact step #{index} explicitly has retention-days: 1",
            "missing or non-1 retention-days in step block",
        )
    # Linux dependency step: comments are allowed to mention legacy deps; only
    # install command lines are inspected.
    linux_step = _extract_step_run_by_name(text, "Install Linux build dependencies")
    if linux_step is not None:
        joined = " ".join(line.split("#", 1)[0] for line in linux_step.splitlines())
        offending = [dep for dep in FORBIDDEN_LINUX_DEPS if dep in joined]
        report.add(
            not offending,
            "text: Linux apt install excludes WebKitGTK/GTK3 legacy deps (comments excluded)",
            f"forbidden in run: {offending}",
        )
    else:
        report.add(False, "text: Linux dependency install step found", "missing step name")
    # Build/check/offline policy tokens.
    for token, label in (
        ("scripts/native/build.py fetch", "locked fetch step present"),
        ("--locked", "cargo --locked policy present"),
        ("--offline", "cargo --offline policy present"),
        ("scripts/native/build.py check", "fmt/clippy/test check step present"),
        ("scripts/native/build.py deps-check", "cargo tree dependency audit step present"),
        ("scripts/native/build.py build", "Release build step present"),
        ("RUST_BACKTRACE", "RUST_BACKTRACE set in workflow env"),
        ("scripts/native/package.py package", "package.py package step present"),
        ("scripts/native/package.py verify", "package.py verify step present"),
        ("scripts/native/check_workflow.py", "workflow self-check runs in CI"),
    ):
        report.add(token in text, f"text: {label}", f"token {token!r} not found")


def _scan_upload_steps_text(text: str) -> List[str]:
    lines = text.splitlines()
    blocks: List[str] = []
    for i, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("#"):
            continue
        if not re.search(r"uses:\s*actions/upload-artifact(?:@|\s|$)", line):
            continue
        if "actions/upload-artifact/" in line:
            continue
        uses_indent = len(line) - len(line.lstrip(" \t"))
        inline_step = re.search(r"^\s*-\s+uses:", line) is not None
        if inline_step:
            step_start = i
            step_indent = uses_indent
        else:
            step_start = 0
            step_indent = uses_indent
            for k in range(i - 1, -1, -1):
                prev = lines[k]
                if not prev.strip() or prev.lstrip().startswith("#"):
                    continue
                match = re.match(r"^([ \t]*)-\s+", prev)
                if match and len(match.group(1)) < uses_indent:
                    step_start = k
                    step_indent = len(match.group(1))
                    break
        step_end = len(lines) - 1
        for k in range(step_start + 1, len(lines)):
            candidate = lines[k]
            if not candidate.strip() or candidate.lstrip().startswith("#"):
                continue
            match = re.match(r"^([ \t]*)-\s+", candidate)
            if match and len(match.group(1)) <= step_indent:
                step_end = k - 1
                break
        blocks.append("\n".join(lines[step_start : step_end + 1]))
    return blocks


def _extract_step_run_by_name(text: str, name_prefix: str) -> Optional[str]:
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if f"name: {name_prefix}" not in line and f'name: "{name_prefix}' not in line:
            continue
        step_indent = len(line) - len(line.lstrip(" "))
        run_lines: List[str] = []
        in_run = False
        run_indent = 0
        for k in range(i + 1, len(lines)):
            current = lines[k]
            if not current.strip():
                continue
            indent = len(current) - len(current.lstrip(" "))
            if indent <= step_indent and re.match(r"^\s*-\s+", current):
                break
            if re.match(r"^\s*-\s+name:", current) and indent <= step_indent:
                break
            if in_run:
                if indent <= run_indent:
                    break
                run_lines.append(current)
            else:
                match = re.match(r"^(\s*)run:\s*(.*)$", current)
                if match:
                    run_indent = len(match.group(1))
                    inline = match.group(2).strip()
                    if inline and inline not in ("|", ">", "|-", ">-"):
                        run_lines.append(inline)
                    else:
                        in_run = True
        return "\n".join(run_lines)
    return None


def _naming_checks(text: str, report: Report) -> None:
    package_py = SCRIPTS_DIR / "package.py"
    if not package_py.is_file():
        report.add(False, "package.py exists for naming cross-check", str(package_py))
        return
    cp = subprocess.run(
        [sys.executable, str(package_py), "names", "--format", "json"],
        cwd=str(REPO_ROOT),
        capture_output=True,
        text=True,
    )
    if cp.returncode != 0:
        report.add(False, "package.py names --format json succeeds", (cp.stderr or cp.stdout).strip()[:300])
        return
    try:
        payload = json.loads(cp.stdout)
    except ValueError as exc:
        report.add(False, "package.py names output is valid JSON", str(exc))
        return
    report.add(
        payload.get("schema") == "jokershell-native-asset-names/v1"
        and payload.get("asset_prefix") == "JokerShell-native",
        "asset prefix is independently namespaced JokerShell-native",
        f"prefix={payload.get('asset_prefix')!r}",
    )
    targets = payload.get("targets") or {}
    report.add(
        sorted(targets.keys()) == sorted(TARGET_ORDER),
        "package.py defines names for all six targets",
        f"targets={sorted(targets.keys())}",
    )
    naming_errors: List[str] = []
    all_names: List[str] = []
    for triple in TARGET_ORDER:
        spec = get_target(triple)
        entry = targets.get(triple) or {}
        base = f"JokerShell-native-{spec.platform}-{spec.arch}"
        names = entry.get("names") or {}
        expected = {
            "artifact": base,
            "installer": base + spec.installer_suffix,
            "portable": base + spec.portable_suffix,
            "checksums": base + "-SHA256SUMS.txt",
            "license": base + "-LICENSE.txt",
            "build_info": base + "-build-info.json",
        }
        for role, expected_name in expected.items():
            actual = names.get(role)
            if actual != expected_name:
                naming_errors.append(f"{triple}.{role}: expected {expected_name}, got {actual}")
            elif not (actual == base or actual.startswith(base + "-") or actual.startswith(base + ".")):
                naming_errors.append(f"{triple}.{role}: unexpected prefix {actual}")
        # Old production names must never be emitted for this test channel.
        for role in ("installer", "portable"):
            value = str(names.get(role, ""))
            if re.match(r"^JokerShell-(windows|macos|linux)-", value):
                naming_errors.append(f"{triple}.{role}: production-like name {value}")
        all_names.extend(str(v) for v in names.values())
    duplicates = sorted({name for name in all_names if all_names.count(name) > 1})
    report.add(not naming_errors, "per-target asset names follow JokerShell-native-<platform>-<arch> convention", "; ".join(naming_errors))
    report.add(not duplicates, "asset names are unique across all six targets/roles", f"duplicates={duplicates}")
    expected_artifact_expr = "JokerShell-native-${{ matrix.platform }}-${{ matrix.arch }}"
    normalized = re.sub(r"\s+", " ", text)
    report.add(
        expected_artifact_expr in text or expected_artifact_expr in normalized,
        "workflow upload artifact name matches JokerShell-native-<platform>-<arch>",
        f"expected expression {expected_artifact_expr!r}",
    )
    report.add(
        "JokerShell-native-" in text and "dist-out/native" in text,
        "workflow references test-channel prefix and dist-out/native output dir",
        "",
    )
    package_text = package_py.read_text(encoding="utf-8")
    report.add(
        "SHA256SUMS" in package_text and "sha256_file" in package_text,
        "package.py computes SHA-256 checksums for artifacts",
        "",
    )


def _repo_checks(report: Report) -> None:
    for name in REQUIRED_SCRIPT_FILES:
        path = SCRIPTS_DIR / name
        report.add(path.is_file(), f"required script exists: scripts/native/{name}", str(path))
    for name in ("build.py", "package.py", "collect_evidence.py", "memory_sample.py", "check_workflow.py", "test_packaging.py"):
        path = SCRIPTS_DIR / name
        if path.is_file():
            try:
                compile(path.read_text(encoding="utf-8"), str(path), "exec")
            except SyntaxError as exc:
                report.add(False, f"scripts/native/{name} compiles as Python", str(exc))
            else:
                report.add(True, f"scripts/native/{name} compiles as Python", "")
    package_py = SCRIPTS_DIR / "package.py"
    if package_py.is_file():
        package_text = package_py.read_text(encoding="utf-8")
        report.add(
            "notarytool" in package_text and "codesign" in package_text,
            "package.py implements macOS codesign + notarytool (conditional on env)",
            "",
        )
        report.add(
            "NSIS" in package_text and "makensis" in package_text,
            "package.py implements Windows NSIS installer",
            "",
        )
        report.add(
            "dpkg-deb" in package_text and "hdiutil" in package_text,
            "package.py implements Linux deb + macOS dmg packaging",
            "",
        )


def run_checks(workflow_path: Path, force_no_yaml: bool = False) -> Dict[str, Any]:
    report = Report()
    if not workflow_path.is_file():
        report.add(False, f"workflow file exists: {workflow_path}", "")
        return {"file": str(workflow_path), "checks": report.checks, "failures": report.failures}
    text = workflow_path.read_text(encoding="utf-8")

    parsed: Any = None
    if force_no_yaml:
        report.add(True, "YAML structure checked with text fallback", "forced by --no-yaml")
    else:
        parsed, yaml_note, yaml_available = _load_yaml(text)
        if parsed is None and yaml_available:
            report.add(False, "workflow YAML parses with PyYAML", yaml_note)
        elif parsed is None:
            report.add(True, "YAML structure checked with text fallback", yaml_note or "PyYAML unavailable")
        else:
            report.add(True, "workflow YAML parses with PyYAML", "")
    if parsed is not None:
        _triggers(parsed, report)
        _permissions(parsed, report)
        main_job = _find_main_matrix(parsed, report)
        _upload_steps_parsed(parsed, report)
        _linux_deps_parsed(parsed, report)
        _signing_checks_parsed(parsed, report, text)
        if main_job is not None:
            steps = main_job.get("steps") or []
            report.add(len(steps) >= 8, "matrix job has full check/build/package steps", f"steps={len(steps)}")

    _text_checks(text, report)
    _publish_forbidden_checks(text, report)
    _naming_checks(text, report)
    _repo_checks(report)
    return {"file": str(workflow_path), "checks": report.checks, "failures": report.failures}


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Validate .github/workflows/native-desktop.yml")
    parser.add_argument("--file", default=str(DEFAULT_WORKFLOW), help="workflow file path")
    parser.add_argument("--no-yaml", action="store_true", help="force text-only checks (simulate missing PyYAML)")
    parser.add_argument("--json", action="store_true", help="print JSON report instead of human lines")
    parser.add_argument("--quiet", action="store_true", help="only print failures and summary")
    args = parser.parse_args(argv)

    result = run_checks(Path(args.file), force_no_yaml=args.no_yaml)
    failures = result["failures"]
    checks = result["checks"]
    ok = len(failures) == 0
    if args.json:
        print(
            json.dumps(
                {
                    "file": result["file"],
                    "ok": ok,
                    "checks_total": len(checks),
                    "checks_failed": len(failures),
                    "failures": failures,
                    "checks": checks,
                },
                ensure_ascii=False,
                indent=2,
            )
        )
    else:
        print(f"check_workflow: {result['file']}")
        for item in checks:
            if not item["ok"]:
                print(f"[FAIL] {item['label']}" + (f" — {item['detail']}" if item["detail"] else ""))
            elif not args.quiet:
                print(f"[OK]   {item['label']}" + (f" ({item['detail']})" if item["detail"] else ""))
        if ok:
            print(f"RESULT: PASS ({len(checks)} checks)")
        else:
            print(f"RESULT: FAIL ({len(failures)} failed / {len(checks)} checks)")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
