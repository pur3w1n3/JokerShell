#!/usr/bin/env python3
"""真机全功能验证：起 Docker 测试服务 → 运行 app --verify 矩阵。

需要：WSL/本机 docker。服务：SSH(密码+sudo) / Telnet / VNC(密码)。
用法：python scripts/verify_live.py
"""
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
COMPOSE = ROOT / "tests" / "docker"


def docker_cmd() -> list:
    """docker 可执行前缀：Windows 侧无 docker 时走 WSL（路径经 /mnt 映射）。"""
    if shutil.which("docker"):
        return ["docker"]
    if shutil.which("wsl"):
        return ["wsl", "docker"]
    print("未找到 docker（本机或 WSL）")
    sys.exit(1)


def main() -> int:
    exe = ROOT / "target" / "debug" / ("app.exe" if sys.platform == "win32" else "app")
    if not exe.exists():
        print("先构建：cargo build -p app")
        return 1
    dc = docker_cmd()
    if dc[0] == "wsl":
        # WSL docker 需要 Linux 路径
        compose_dir = str(COMPOSE).replace("E:\\", "/mnt/e/").replace("\\", "/")
    else:
        compose_dir = str(COMPOSE)
    subprocess.run(
        [*dc, "compose", "-f", f"{compose_dir}/docker-compose.yml", "up", "-d"],
        capture_output=True,
        text=True,
    )
    subprocess.run([*dc, "restart", "nexatest-ssh"], capture_output=True)
    # sshd 初始化需要数秒；轮询端口就绪。
    import time as _t
    _t.sleep(3)
    for _ in range(20):
        probe = subprocess.run(
            [*dc, "exec", "nexatest-ssh", "sh", "-c", "nc -z 127.0.0.1 2222"],
            capture_output=True,
        )
        if probe.returncode == 0:
            _t.sleep(2)
            break
        _t.sleep(1)
    # app 输出含 UTF-8 中文；Windows 默认 GBK 解码会抛 UnicodeDecodeError。
    proc = subprocess.run(
        [str(exe), "--verify"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=300,
    )
    print(proc.stdout)
    if proc.returncode != 0:
        print("VERIFY FAILED")
    return proc.returncode


if __name__ == "__main__":
    sys.exit(main())
