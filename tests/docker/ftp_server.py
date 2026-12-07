#!/usr/bin/env python3
"""JokerShell FTP 测试服务器（pyftpdlib）。

被动模式端口 50000-50010，测试账号 testuser / testpass，
读写权限，分享目录 /home/testuser/ftp。
"""
from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.servers import FTPServer

ROOT = "/home/testuser/ftp"

authorizer = DummyAuthorizer()
authorizer.add_user("testuser", "testpass", ROOT, perm="elradfmwMT")

handler = FTPHandler
handler.authorizer = authorizer
handler.passive_ports = range(50000, 50011)
handler.banner = "JokerShell test FTP server"
# 容器在 NAT 后面，PASV 必须回环回 127.0.0.1，Windows 客户端才能连被动数据端口。
handler.masquerade_address = "127.0.0.1"

server = FTPServer(("0.0.0.0", 21), handler)
server.serve_forever()
