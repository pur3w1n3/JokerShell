FROM node:22-bookworm-slim

# 真实 FTP 测试目标：vsftpd（本地用户 tester，可读写）
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends vsftpd \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -s /bin/bash tester \
    && echo 'tester:testpass' | chpasswd \
    && mkdir -p /srv/ftp/upload \
    && echo 'hello from ftp lab' > /srv/ftp/hello.txt \
    && chown -R tester:tester /srv/ftp \
    && mkdir -p /var/run/vsftpd/empty

RUN printf '%s\n' \
    'listen=YES' \
    'listen_ipv6=NO' \
    'anonymous_enable=NO' \
    'local_enable=YES' \
    'write_enable=YES' \
    'local_umask=022' \
    'dirmessage_enable=YES' \
    'use_localtime=YES' \
    'xferlog_enable=YES' \
    'connect_from_port_20=NO' \
    'pasv_enable=YES' \
    'pasv_min_port=30000' \
    'pasv_max_port=30009' \
    'pasv_address=127.0.0.1' \
    'local_root=/srv/ftp' \
    'chroot_local_user=YES' \
    'allow_writeable_chroot=YES' \
    'pam_service_name=vsftpd' \
    'secure_chroot_dir=/var/run/vsftpd/empty' \
    'seccomp_sandbox=NO' \
    'background=NO' \
    > /etc/vsftpd.conf

EXPOSE 21 30000-30009
CMD ["/usr/sbin/vsftpd", "/etc/vsftpd.conf"]
