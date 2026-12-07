#!/usr/bin/env python3
"""JokerShell 真实连接测试驱动（WSL / Docker）。

流程：
1. 读取 docker-compose.yml 里的服务器地址（默认 localhost:2222 SSH）。
2. 等待 SSH 端口就绪。
3. 通过环境变量把连接信息传给 app 的 --ssh-connect 模式，验证：
   profile → keyring(内存凭证) → russh → session channel → PTY → 网格 → 命令回显。
4. 可选：VNC/Telnet 端口连通性检查。

用法（WSL 内）：
    cd tests/docker
    docker compose up -d
    python3 run_connection_tests.py
"""
import os
import socket
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXE = ROOT / "target" / "debug" / ("app.exe" if sys.platform == "win32" else "app")

SSH_HOST = os.environ.get("NEXATERM_TEST_SSH_HOST", "127.0.0.1")
SSH_PORT = int(os.environ.get("NEXATERM_TEST_SSH_PORT", "2222"))
SSH_USER = os.environ.get("NEXATERM_TEST_SSH_USER", "testuser")
SSH_PASS = os.environ.get("NEXATERM_TEST_SSH_PASS", "testpass")


def wait_port(host: str, port: int, timeout: float = 60.0) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection((host, port), timeout=1):
                return True
        except OSError:
            time.sleep(0.5)
    return False


def main() -> int:
    if not EXE.exists():
        print(f"BUILD_REQUIRED: {EXE} 不存在，请先 cargo build -p app")
        return 2

    print(f"等待 SSH 服务器 {SSH_HOST}:{SSH_PORT} ...")
    if not wait_port(SSH_HOST, SSH_PORT):
        print(f"CONNECT_FAIL: SSH 端口 {SSH_HOST}:{SSH_PORT} 未就绪")
        return 1
    print("SSH_OK: 端口就绪")

    env = os.environ.copy()
    env["NEXATERM_TEST_SSH_HOST"] = SSH_HOST
    env["NEXATERM_TEST_SSH_PORT"] = str(SSH_PORT)
    env["NEXATERM_TEST_SSH_USER"] = SSH_USER
    env["NEXATERM_TEST_SSH_PASS"] = SSH_PASS

    proc = subprocess.run(
        [str(EXE), "--ssh-connect"],
        cwd=ROOT,
        env=env,
        capture_output=True,
        timeout=40,
    )
    out = proc.stdout.decode("utf-8", errors="replace")
    err = proc.stderr.decode("utf-8", errors="replace")
    print(out)
    if err:
        print(err[-1500:])

    ok = "SSH_CONNECT_RESULT: PASS" in out and proc.returncode == 0
    print(f"RESULT: {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
