"""JokerShell 测试用 FTPS（显式 TLS）服务：pyftpdlib。

仅用于本地自动化测试：用户 tester/testpass，根目录 /srv/pyftp，
被动端口 30010-30019，对外地址 127.0.0.1。
"""

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers import TLS_FTPHandler
from pyftpdlib.servers import FTPServer


def main() -> None:
    authorizer = DummyAuthorizer()
    authorizer.add_user("tester", "testpass", "/srv/pyftp", perm="elradfmwMT")

    handler = TLS_FTPHandler
    handler.certfile = "/etc/ssl/certs/ftp.crt"
    handler.keyfile = "/etc/ssl/private/ftp.key"
    handler.authorizer = authorizer
    handler.passive_ports = range(30010, 30020)
    handler.masquerade_address = "127.0.0.1"

    server = FTPServer(("0.0.0.0", 21), handler)
    server.serve_forever()


if __name__ == "__main__":
    main()
