#!/usr/bin/env python3
"""VNC 抓包中继：监听 5903，转发到 5902，双向字节落盘（诊断 RFB wire 用）。"""
import socket
import threading

LISTEN = ("127.0.0.1", 5903)
TARGET = ("127.0.0.1", 5902)


def pump(src: socket.socket, dst: socket.socket, tag: str, out) -> None:
    try:
        while True:
            data = src.recv(65536)
            if not data:
                out.write(f"[{tag}] EOF ({len(data)} bytes total)\n")
                out.flush()
                break
            out.write(f"[{tag}] {len(data)}B: {data[:48].hex()}\n")
            out.flush()
            dst.sendall(data)
    except Exception as e:  # noqa: BLE001
        out.write(f"[{tag}] err {e}\n")
        out.flush()
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def main() -> None:
    log = open("/tmp/vnc_wire.log", "w", encoding="utf-8", buffering=1)
    srv = socket.create_server(LISTEN)
    srv.settimeout(120)
    print("relay up on 5903", flush=True)
    while True:
        try:
            client, _ = srv.accept()
        except socket.timeout:
            return
        remote = socket.create_connection(TARGET, timeout=5)
        log.write(f"=== new conn {client.getpeername()} ===\n")
        log.flush()
        threading.Thread(target=pump, args=(client, remote, "C>S", log), daemon=True).start()
        threading.Thread(target=pump, args=(remote, client, "S>C", log), daemon=True).start()


if __name__ == "__main__":
    main()
