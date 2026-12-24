FROM node:22-bookworm-slim

# 真实 SMB 测试目标：samba（用户 tester / 共享 jsh）
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends samba \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -s /bin/bash tester \
    && echo 'tester:testpass' | chpasswd \
    && (echo testpass; echo testpass) | smbpasswd -s -a tester \
    && mkdir -p /srv/share/upload \
    && echo 'hello from smb lab' > /srv/share/hello.txt \
    && chown -R tester:tester /srv/share

RUN printf '%s\n' \
    '[global]' \
    '   server role = standalone server' \
    '   map to guest = never' \
    '   server min protocol = SMB2' \
    '   load printers = no' \
    '   printing = bsd' \
    '   printcap name = /dev/null' \
    '   disable spoolss = yes' \
    '[jsh]' \
    '   path = /srv/share' \
    '   valid users = tester' \
    '   read only = no' \
    '   browseable = yes' \
    > /etc/samba/smb.conf

EXPOSE 445
CMD ["smbd", "-F", "--no-process-group", "--debug-stdout"]
