# JokerShell 原生桌面真实协议测试环境（仅测试用途）
#
# 用法（在 WSL 中，仓库根目录）：
#   wsl -e bash desktop/tests/lab/build.sh
#
# 容器与端口（仅绑定 127.0.0.1，避免暴露到局域网）：
#   SSH/SFTP  jsh-it-ssh   127.0.0.1:2222  tester/testpass（sudo NOPASSWD）
#   FTP       jsh-it-ftp   127.0.0.1:2121  tester/testpass（被动模式 30000-30009）
#   FTPS      jsh-it-pyftps 127.0.0.1:2122 tester/testpass（显式 TLS，pyftpdlib 自签名证书；被动 30010-30019）
#   Telnet    jsh-it-telnet 127.0.0.1:2323  busybox telnetd（无认证）
#
# RDP 由用户提供的虚拟机承担（192.168.90.139，administrator/123456），不在本目录启动。
#
# 这些都是隔离的一次性测试容器，凭据仅供本地自动化使用。
