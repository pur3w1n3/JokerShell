FROM node:22-bookworm-slim

# 真实 VNC 测试目标：Xvfb 虚拟显示 + x11vnc（密码认证）
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        xvfb x11vnc xterm procps \
    && rm -rf /var/lib/apt/lists/*

RUN mkdir -p /root/.vnc \
    && x11vnc -storepasswd vncpass /root/.vnc/passwd

EXPOSE 5900
CMD ["sh", "-c", "Xvfb :0 -screen 0 1024x768x24 & sleep 1; exec x11vnc -display :0 -forever -shared -rfbport 5900 -rfbauth /root/.vnc/passwd -noxdamage"]
