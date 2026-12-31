#!/usr/bin/env python3
"""Static + archive-structure tests for scripts/native/package.py (stdlib only).

These tests do not need platform packaging tools (makensis/dpkg-deb/hdiutil) and
never execute installers. They verify:
  * the exact 6-installer + 6-portable test-channel asset list and names;
  * portable archive layout for all six targets (zip/tar.gz) is unchanged;
  * installed launch wrappers default to writable per-user data directories and
    keep explicit --data-dir / JSH_DATA_DIR overrides working;
  * workflow upload names/retention stay aligned with package.py.
"""
from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import package  # noqa: E402
from common import ASSET_PREFIX, TARGET_ORDER, TARGETS, asset_names  # noqa: E402

EXPECTED_INSTALLERS = {
    "x86_64-pc-windows-msvc": "JokerShell-native-windows-x86_64-setup.exe",
    "aarch64-pc-windows-msvc": "JokerShell-native-windows-arm64-setup.exe",
    "x86_64-apple-darwin": "JokerShell-native-macos-x86_64.dmg",
    "aarch64-apple-darwin": "JokerShell-native-macos-arm64.dmg",
    "x86_64-unknown-linux-gnu": "JokerShell-native-linux-x86_64.deb",
    "aarch64-unknown-linux-gnu": "JokerShell-native-linux-arm64.deb",
}
EXPECTED_PORTABLES = {
    "x86_64-pc-windows-msvc": "JokerShell-native-windows-x86_64-portable.zip",
    "aarch64-pc-windows-msvc": "JokerShell-native-windows-arm64-portable.zip",
    "x86_64-apple-darwin": "JokerShell-native-macos-x86_64-portable.tar.gz",
    "aarch64-apple-darwin": "JokerShell-native-macos-arm64-portable.tar.gz",
    "x86_64-unknown-linux-gnu": "JokerShell-native-linux-x86_64-portable.tar.gz",
    "aarch64-unknown-linux-gnu": "JokerShell-native-linux-arm64-portable.tar.gz",
}


class SixTargetManifestTests(unittest.TestCase):
    def test_exactly_six_installers_and_six_portables(self) -> None:
        installers = [asset_names(t)["installer"] for t in TARGET_ORDER]
        portables = [asset_names(t)["portable"] for t in TARGET_ORDER]
        self.assertEqual(len(installers), 6)
        self.assertEqual(len(portables), 6)
        self.assertEqual(set(installers), set(EXPECTED_INSTALLERS.values()))
        self.assertEqual(set(portables), set(EXPECTED_PORTABLES.values()))
        for triple in TARGET_ORDER:
            names = asset_names(triple)
            self.assertEqual(names["installer"], EXPECTED_INSTALLERS[triple])
            self.assertEqual(names["portable"], EXPECTED_PORTABLES[triple])
            self.assertTrue(names["installer"].startswith(ASSET_PREFIX + "-"))
            self.assertTrue(names["portable"].startswith(ASSET_PREFIX + "-"))
            self.assertTrue(names["checksums"].endswith("-SHA256SUMS.txt"))
            self.assertTrue(names["license"].endswith("-LICENSE.txt"))
            self.assertTrue(names["build_info"].endswith("-build-info.json"))
        all_names = [n for t in TARGET_ORDER for n in asset_names(t).values()]
        self.assertEqual(len(all_names), len(set(all_names)))

    def test_names_cli_json_still_matches_manifest(self) -> None:
        cp = subprocess.run(
            [sys.executable, str(Path(__file__).resolve().parent / "package.py"), "names", "--all", "--format", "json"],
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(cp.returncode, 0, cp.stderr)
        payload = json.loads(cp.stdout)
        self.assertEqual(payload["asset_prefix"], "JokerShell-native")
        self.assertEqual(set(payload["targets"]), set(TARGET_ORDER))
        for triple in TARGET_ORDER:
            names = payload["targets"][triple]["names"]
            self.assertEqual(names["installer"], EXPECTED_INSTALLERS[triple])
            self.assertEqual(names["portable"], EXPECTED_PORTABLES[triple])

    def test_portable_archives_have_legacy_layout_for_all_six_targets(self) -> None:
        tmp = Path(tempfile.mkdtemp(prefix="jsh-native-test-portable-"))
        try:
            fake_bin = tmp / "fake-binary"
            fake_bin.write_bytes(b"MZ-fake-binary")
            readme = tmp / "README.md"
            readme.write_text("readme", encoding="utf-8")
            license_file = tmp / "LICENSE"
            license_file.write_text("license", encoding="utf-8")
            notice = tmp / "THIRD-PARTY-NOTICES.txt"
            notice.write_text("notices", encoding="utf-8")
            docs = {
                "license": license_file,
                "readme": readme,
                "notices": [notice],
            }
            for triple in TARGET_ORDER:
                spec = TARGETS[triple]
                out = tmp / EXPECTED_PORTABLES[triple]
                work = tmp / f"work-{spec.platform}-{spec.arch}"
                work.mkdir()
                package.build_portable(spec, fake_bin, docs, out, work)
                self.assertTrue(out.is_file() and out.stat().st_size > 0)
                expected_members = {
                    package.portable_binary_name(spec),
                    "README.md",
                    "LICENSE",
                    "THIRD-PARTY-NOTICES.txt",
                    ".portable",
                }
                if spec.platform == "windows":
                    with zipfile.ZipFile(out) as archive:
                        names = {i.filename for i in archive.infolist() if not i.is_dir()}
                else:
                    with tarfile.open(out, "r:gz") as archive:
                        names = {m.name for m in archive.getmembers() if m.isfile()}
                self.assertEqual(names, expected_members, f"target={triple}")
            # `build_portable` must not mutate/replace installer tooling files.
            self.assertTrue((tmp / "fake-binary").is_file())
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    def test_installed_launchers_use_writable_user_data_dirs(self) -> None:
        linux = package.linux_launcher_script()
        self.assertTrue(linux.startswith("#!/bin/sh\n"))
        self.assertIn("/usr/lib/jokershell-native/jokershell-native", linux)
        self.assertIn("XDG_DATA_HOME", linux)
        self.assertIn("$HOME/.local/share", linux)
        self.assertIn('--data-dir "$data_root/jokershell-native" "$@"', linux)
        self.assertNotIn("/usr/bin/data", linux)
        # Explicit JSH_DATA_DIR passes through without injecting a default.
        self.assertIn('if [ -n "${JSH_DATA_DIR:-}" ]; then\n  exec "$exec_bin" "$@"', linux)
        # User-provided --data-dir comes after the default so main.rs (last wins) overrides it.
        self.assertLess(
            linux.index("--data-dir \"$data_root/jokershell-native\""),
            linux.rindex('"$@"'),
        )

        macos = package.macos_launcher_script()
        self.assertTrue(macos.startswith("#!/bin/sh\n"))
        self.assertIn('JokerShell-bin', macos)
        self.assertIn("Library/Application Support/JokerShellNative", macos)
        self.assertIn('if [ -n "${JSH_DATA_DIR:-}" ]; then\n  exec "$real" "$@"', macos)
        self.assertNotIn("Contents/MacOS/data", macos)

        for triple in TARGET_ORDER:
            spec = TARGETS[triple]
            policy = package.data_dir_policy(spec)
            if spec.platform == "windows":
                self.assertIn("JokerShellNative", policy["installed"])
                self.assertIn(".portable", policy["portable"])
            elif spec.platform == "macos":
                self.assertIn("Application Support/JokerShellNative", policy["installed"])
                self.assertIn(".portable", policy["portable"])
            else:
                self.assertIn("jokershell-native", policy["installed"])
                self.assertIn(".portable", policy["portable"])

    def test_installer_scripts_reference_writable_data_dirs(self) -> None:
        src = (Path(__file__).resolve().parent / "package.py").read_text(encoding="utf-8")
        # Windows NSIS shortcuts pass an explicit per-user --data-dir.
        self.assertEqual(package.WINDOWS_DATA_DIR_NSIS, r"$LOCALAPPDATA\JokerShellNative\data")
        self.assertIn('CreateShortCut "$DESKTOP\\\\JokerShell.lnk" "$INSTDIR\\\\JokerShell.exe" \'"--data-dir={WINDOWS_DATA_DIR_NSIS}"\'', src)
        # No installer shortcut launches without a data-dir argument.
        for line in src.splitlines():
            if "CreateShortCut" in line and ".lnk" in line:
                self.assertIn("--data-dir=", line)
        self.assertIn("MACOS_REAL_BINARY", src)
        self.assertIn("linux_launcher_script()", src)

    def test_nsis_script_structure_uses_writable_user_data_dir(self) -> None:
        script = package.nsis_script(
            "0.0.4",
            Path(r"C:\out\JokerShell-native-windows-x86_64-setup.exe"),
            Path(r"C:\stage"),
            ["JokerShell.exe", "README.md", "LICENSE", "THIRD-PARTY-NOTICES.txt"],
        )
        self.assertIn(r'InstallDir "$LOCALAPPDATA\Programs\JokerShell"', script)
        self.assertIn(r'CreateShortCut "$SMPROGRAMS\JokerShell\JokerShell.lnk"', script)
        self.assertIn(r'CreateShortCut "$DESKTOP\JokerShell.lnk"', script)
        shortcuts = [line for line in script.splitlines() if "CreateShortCut" in line]
        self.assertEqual(len(shortcuts), 2)
        for line in shortcuts:
            self.assertIn(r'"--data-dir=$LOCALAPPDATA\JokerShellNative\data"', line)
        # In-place overwrite update without uninstalling first
        self.assertIn("SetOverwrite on", script)
        self.assertIn('"/UPDATE"', script)
        self.assertIn('"/P"', script)
        self.assertIn('"/R"', script)
        self.assertIn("SkipIfUpdateOrPassive", script)
        self.assertIn("MUI_PAGE_LICENSE", script)
        self.assertIn("WriteUninstaller", script)
        self.assertIn("User data under $LOCALAPPDATA\\JokerShellNative\\data is intentionally retained", script)
        # SetShellVarContext is only valid inside Function / Section blocks in NSIS.
        in_block = False
        shell_ctx_count = 0
        for raw_line in script.splitlines():
            line = raw_line.strip()
            if line.startswith(("Function ", "Section ")):
                in_block = True
            elif line in ("FunctionEnd", "SectionEnd"):
                in_block = False
            elif line.startswith("SetShellVarContext"):
                self.assertTrue(in_block, f"SetShellVarContext outside Section/Function: {raw_line}")
                shell_ctx_count += 1
        self.assertGreaterEqual(shell_ctx_count, 3)

    def test_nsis_waits_for_old_process_and_scopes_legacy_cleanup(self) -> None:
        script = package.nsis_script(
            "0.0.6",
            Path(r"C:\out\JokerShell-windows-x86_64-setup.exe"),
            Path(r"C:\stage"),
            ["JokerShell.exe", "README.md", "LICENSE"],
        )
        # New updater passes its PID; installer waits politely and aborts on timeout
        # (user canceled quit) instead of force-killing or force-installing.
        self.assertIn("JOKERSHELL_WAIT_PID", script)
        self.assertIn("ReadEnvStr $WaitPid", script)
        self.assertIn("Function WaitForPidExit", script)
        self.assertIn("Call WaitForPidExit", script)
        self.assertIn(f"IntCmp $LoopCount {package.NSIS_WAIT_PID_TICKS}", script)
        self.assertIn('StrCmp $WaitPid "TIMEOUT" 0 init_wait_done', script)
        self.assertLess(script.index("Call WaitForPidExit"), script.index('StrCmp $WaitPid "TIMEOUT"'))
        self.assertIn("Abort", script)
        # No short hardcoded 400ms sleep-then-kill before installing.
        self.assertNotIn("Sleep 400", script)
        # Section waits for old JokerShell.exe to exit naturally, then graceful
        # taskkill, then another wait, and only then forced taskkill.
        wait_image = script.index("Call WaitForImageExit")
        graceful = script.index("taskkill /IM JokerShell.exe /T")
        forced = script.index("taskkill /F /IM JokerShell.exe /T")
        self.assertLess(wait_image, graceful)
        self.assertLess(graceful, forced)
        self.assertIn("StrCpy $StopImage \"JokerShell.exe\"", script)
        # Legacy app.exe is stopped only when its executable is under $INSTDIR.
        self.assertIn('StrCpy $StopImage "app.exe"', script)
        self.assertNotIn("taskkill /IM app.exe", script)
        self.assertNotIn("taskkill /F /IM app.exe", script)
        self.assertIn("StopScopedProcess", script)
        self.assertIn("JOKERSHELL_STOP_DIR", script)
        self.assertIn("JOKERSHELL_STOP_IMAGE", script)
        self.assertIn(
            'System::Call \'Kernel32::SetEnvironmentVariableW(t "JOKERSHELL_STOP_DIR", t "$INSTDIR")\'',
            script,
        )
        self.assertIn(
            'System::Call \'Kernel32::SetEnvironmentVariableW(t "JOKERSHELL_STOP_IMAGE", t "$StopImage")\'',
            script,
        )
        decoded = __import__("base64").b64decode(
            package.nsis_scoped_stop_encoded_command()
        ).decode("utf-16-le")
        self.assertIn("GetDirectoryName($_.Path)", decoded)
        self.assertIn("-ieq $dir", decoded)
        self.assertIn("CloseMainWindow", decoded)
        self.assertIn("Stop-Process", decoded)
        # Uninstall stops running JokerShell.exe (and legacy app.exe) in $INSTDIR.
        uninstall = script[script.index('Section "Uninstall"') :]
        self.assertIn('StrCpy $StopImage "JokerShell.exe"', uninstall)
        self.assertIn("Call un.StopScopedProcess", uninstall)
        self.assertIn("Function un.StopScopedProcess", script)
        self.assertIn('StrCpy $StopImage "app.exe"', uninstall)

    def test_workflow_uploads_retention_and_names(self) -> None:
        wf = (Path(__file__).resolve().parents[2] / ".github" / "workflows" / "native-desktop.yml").read_text(encoding="utf-8")
        self.assertGreaterEqual(wf.count("actions/upload-artifact"), 1)
        # Every upload-artifact block must explicitly set retention-days: 1.
        lines = wf.splitlines()
        for i, line in enumerate(lines):
            if "actions/upload-artifact" in line and not line.lstrip().startswith("#"):
                block = "\n".join(lines[i : i + 20])
                self.assertRegex(block, r"(?m)^\s*retention-days:\s*1\s*$")
        self.assertIn("JokerShell-native-${{ matrix.platform }}-${{ matrix.arch }}", wf)
        self.assertIn('JOKERSHELL_CHANNEL: "preview"', wf)
        self.assertNotIn("softprops/action-gh-release", wf)
        self.assertNotIn("contents: write", wf)

    def test_release_workflow_uses_compile_time_channel_and_retention(self) -> None:
        wf = (Path(__file__).resolve().parents[2] / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        self.assertIn("JOKERSHELL_CHANNEL: stable", wf)
        self.assertNotIn("JSH_RELEASE_CHANNEL", wf)
        upload_count = 0
        lines = wf.splitlines()
        for i, line in enumerate(lines):
            if "actions/upload-artifact" in line and not line.lstrip().startswith("#"):
                upload_count += 1
                block = "\n".join(lines[i : i + 20])
                self.assertRegex(block, r"(?m)^\s*retention-days:\s*1\s*$")
        self.assertGreaterEqual(upload_count, 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)
