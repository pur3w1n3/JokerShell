FROM node:22-bookworm-slim

# 真实 SSH/SFTP 测试目标：openssh-server + sudo + 常用归档工具
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        openssh-server sudo tar gzip procps ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /run/sshd

RUN useradd -m -s /bin/bash tester \
    && echo 'tester:testpass' | chpasswd \
    && echo 'root:rootpass' | chpasswd \
    && echo 'tester ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/tester \
    && chmod 0440 /etc/sudoers.d/tester \
    && mkdir -p /home/tester/upload /home/tester/subdir \
    && echo 'hello from jsh test lab' > /home/tester/hello.txt \
    && echo 'nested' > /home/tester/subdir/nested.txt \
    && chown -R tester:tester /home/tester

RUN sed -i 's/^#*PasswordAuthentication.*/PasswordAuthentication yes/' /etc/ssh/sshd_config \
    && sed -i 's/^#*KbdInteractiveAuthentication.*/KbdInteractiveAuthentication yes/' /etc/ssh/sshd_config \
    && sed -i 's/^#*UsePAM.*/UsePAM yes/' /etc/ssh/sshd_config \
    && echo 'session optional pam_lastlog.so' >> /etc/pam.d/sshd

EXPOSE 22
CMD ["/usr/sbin/sshd", "-D", "-e"]
