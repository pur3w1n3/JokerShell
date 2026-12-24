FROM node:22-bookworm-slim

# 真实 FTPS（显式 TLS）测试目标：pyftpdlib（Python ssl，已验证与 OpenSSL 客户端互通）
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        python3 python3-pip openssl \
    && rm -rf /var/lib/apt/lists/* \
    && pip3 install --no-cache-dir --break-system-packages pyftpdlib pyopenssl

RUN useradd -m -s /bin/bash tester \
    && echo 'tester:testpass' | chpasswd \
    && mkdir -p /srv/pyftp/upload /etc/ssl/private \
    && echo 'hello from pyftpdlib ftps lab' > /srv/pyftp/hello.txt \
    && chown -R tester:tester /srv/pyftp \
    && openssl req -x509 -nodes -newkey rsa:2048 -days 3650 \
        -keyout /etc/ssl/private/ftp.key -out /etc/ssl/certs/ftp.crt \
        -subj '/CN=localhost' >/dev/null 2>&1

COPY pyftps_server.py /usr/local/bin/pyftps_server.py
EXPOSE 21 30010-30019
CMD ["python3", "/usr/local/bin/pyftps_server.py"]
