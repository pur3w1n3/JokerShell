#!/usr/bin/env bash
# 构建并启动 JokerShell 原生桌面真实协议测试环境（WSL + docker）。
# 仅绑定 127.0.0.1；凭据见 README.md（一次性测试容器）。
set -euo pipefail
cd "$(dirname "$0")"

build_and_run() {
  local name="$1" port_map="$2"
  echo "== $name =="
  docker build -q -t "jsh-it-$name" -f "$name.Dockerfile" .
  docker rm -f "jsh-it-$name" >/dev/null 2>&1 || true
  # shellcheck disable=SC2086
  docker run -d --name "jsh-it-$name" $port_map "jsh-it-$name"
}

build_and_run ssh "-p 127.0.0.1:2222:22"
build_and_run ftp "-p 127.0.0.1:2121:21 -p 127.0.0.1:30000-30009:30000-30009"
build_and_run pyftps "-p 127.0.0.1:2122:21 -p 127.0.0.1:30010-30019:30010-30019"
build_and_run smb "-p 127.0.0.1:1445:445"
build_and_run vnc "-p 127.0.0.1:5901:5900"

# Telnet：直接用 busybox telnetd（无需自定义镜像）
docker pull -q busybox
docker rm -f jsh-it-telnet >/dev/null 2>&1 || true
docker run -d --name jsh-it-telnet -p 127.0.0.1:2323:23 busybox telnetd -l /bin/sh -p 23 -F

sleep 2
docker ps --filter name=jsh-it- --format '{{.Names}} {{.Ports}}'
