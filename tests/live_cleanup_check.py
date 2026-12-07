#!/usr/bin/env python3
"""实弹验证 JokerShell 自动清理命令段(真实 shell + 真实二进制 + 真实 awk/od/dd)。

数据设计(校验指纹过滤语义):
  wtmp R1 alice/pts/5/10.0.0.5  → 本次会话,应抹除
       R2 alice/pts/3/10.0.0.5  → 同账号同源其他会话,【必须保留】(OR 误抹即 FAIL)
       R3 bob  /pts/5/10.0.0.5  → 其他用户,必须保留
       R4 alice/pts/9/192.168.1.1 → 同用户其他源,必须保留
  退化场景(PTS="")→ R1+R2 抹除(host 命中),R3/R4 保留
  btmp b1 alice/10.0.0.5 → 抹;b2 alice/8.8.8.8 → 留;b3 bob/10.0.0.5 → 留
  auth sshd[4242] 行 + TTY=pts/5 行 + sudo TTY=unknown 行 → 删;
       sshd[999](bob)行与无关行 → 留
"""
import struct, subprocess, sys, os, re

EXPORT = "/mnt/e/ai/jokershell/tmp_export.log"
T = "/tmp/jsh_t"
os.makedirs(T, exist_ok=True)

# ── 从导出日志提取完整命令(elevated 版,执行前去 sudo 前缀) ──────────────
raw = open(EXPORT, encoding="utf-8", errors="replace").read()
m = re.search(r"===CLEANUP-ELEVATED===\n(.*?)(?:\n\n|$)", raw, re.S)
assert m, "导出命令未找到"
cmd = m.group(1).strip()
assert "for F in /run/utmp" in cmd and "sh -c 'for L" in cmd, "命令结构异常"
cmd = cmd.replace("sudo -n ", "")  # 以当前用户执行,提权不影响段内逻辑
# 路径隔离:命令中的目标文件路径换到测试目录(逻辑结构不变)
cmd = (cmd.replace("/run/utmp", f"{T}/utmp")
          .replace("/var/log/wtmp", f"{T}/wtmp")
          .replace("/var/log/btmp", f"{T}/btmp")
          .replace("/var/log/auth.log", f"{T}/auth.log")
          .replace("/var/log/secure", f"{T}/secure"))

# 切段:②+③ = "for F in ..." 到 ④ lastlog 之前;⑤ = sh -c auth 段
i2 = cmd.index("for F in")
i4 = cmd.index("dd if=/dev/zero of=/var/log/lastlog")  # 已替换? lastlog 路径未替换,仍原样
seg_utmp_btmp = cmd[i2:i4].rstrip().rstrip(";")
i5 = cmd.index("sh -c 'for L")
i6 = cmd.index("if command -v who")
seg_auth = cmd[i5:i6].rstrip().rstrip(";")

def mkrec(user, line, host, addr_hex=None, rtype=7):
    r = bytearray(384)
    struct.pack_into("<h", r, 0, rtype)
    struct.pack_into("<i", r, 4, 1234)
    r[8:40] = line.encode().ljust(32, b"\0")
    r[44:76] = user.encode().ljust(32, b"\0")
    r[76:332] = host.encode().ljust(256, b"\0")
    if addr_hex:
        b = bytes.fromhex(addr_hex)
        r[360:364] = b  # 64 位布局的 ut_addr_v6[0](小端 4 字节)
        r[348:352] = b  # 32 位布局兜底
    return bytes(r)

def rec_field(path, idx, off, ln):
    d = open(path, "rb").read()
    r = d[idx * 384:(idx + 1) * 384]
    return r[off:off + ln].split(b"\0")[0].decode("latin1")

fails = []

def check(name, cond):
    print(("PASS " if cond else "FAIL ") + name)
    if not cond:
        fails.append(name)

def run(seg, env):
    e = dict(os.environ)
    e.update(env)
    p = subprocess.run(["sh", "-c", seg], capture_output=True, text=True, env=e, timeout=60)
    if p.returncode != 0 or p.stderr.strip():
        print("  [shell]", p.returncode, p.stderr.strip()[:300])
    return p

# ── 场景 1:PTS 严格匹配 ──────────────────────────────────────────────────
open(f"{T}/wtmp", "wb").write(
    mkrec("alice", "pts/5", "10.0.0.5") +
    mkrec("alice", "pts/3", "10.0.0.5") +
    mkrec("bob", "pts/5", "10.0.0.5") +
    mkrec("alice", "pts/9", "192.168.1.1"))
open(f"{T}/utmp", "wb").write(mkrec("alice", "pts/5", "10.0.0.5"))
os.remove(f"{T}/btmp") if os.path.exists(f"{T}/btmp") else None
run(seg_utmp_btmp, {"U": "alice", "PTS": "pts/5", "SRC": "10.0.0.5", "SRCH": "0500000a"})
check("S1 R1(alice/pts/5)user 已抹", rec_field(f"{T}/wtmp", 0, 44, 32) == "")
check("S1 R1 line 已抹", rec_field(f"{T}/wtmp", 0, 8, 40) == "")
check("S1 R2(同账号同源其他 pts)保留", rec_field(f"{T}/wtmp", 1, 44, 32) == "alice")
check("S1 R3(其他用户)保留", rec_field(f"{T}/wtmp", 2, 44, 32) == "bob")
check("S1 R4(同用户其他源)保留", rec_field(f"{T}/wtmp", 3, 44, 32) == "alice")
check("S1 utmp 中本会话已抹", rec_field(f"{T}/utmp", 0, 44, 32) == "")

# ── 场景 2:PTS 反查失败 → host/addr 退化 ─────────────────────────────────
open(f"{T}/wtmp", "wb").write(
    mkrec("alice", "pts/5", "10.0.0.5") +
    mkrec("alice", "pts/3", "10.0.0.5") +
    mkrec("bob", "pts/5", "10.0.0.5") +
    mkrec("alice", "pts/9", "192.168.1.1"))
run(seg_utmp_btmp, {"U": "alice", "PTS": "", "SRC": "10.0.0.5", "SRCH": "0500000a"})
check("S2 R1 抹(host 退化)", rec_field(f"{T}/wtmp", 0, 44, 32) == "")
check("S2 R2 抹(host 命中)", rec_field(f"{T}/wtmp", 1, 44, 32) == "")
check("S2 R3 保留(其他用户)", rec_field(f"{T}/wtmp", 2, 44, 32) == "bob")
check("S2 R4 保留(其他源)", rec_field(f"{T}/wtmp", 3, 44, 32) == "alice")

# ── 场景 3:host 为 FQDN 时靠 addr_v6 匹配 ──────────────────────────────────
open(f"{T}/wtmp", "wb").write(mkrec("alice", "pts/7", "jump.example.lan", addr_hex="0500000a"))
run(seg_utmp_btmp, {"U": "alice", "PTS": "", "SRC": "10.0.0.5", "SRCH": "0500000a"})
check("S3 FQDN 场景 addr 兜底抹除", rec_field(f"{T}/wtmp", 0, 44, 32) == "")

# ── 场景 4:btmp(无 pts 维度)──────────────────────────────────────────────
open(f"{T}/btmp", "wb").write(
    mkrec("alice", "ssh:notty", "10.0.0.5", rtype=6) +
    mkrec("alice", "ssh:notty", "8.8.8.8", rtype=6) +
    mkrec("bob", "ssh:notty", "10.0.0.5", rtype=6))
run(seg_utmp_btmp, {"U": "alice", "PTS": "", "SRC": "10.0.0.5", "SRCH": "0500000a"})
check("S4 b1(本会话试错)抹", rec_field(f"{T}/btmp", 0, 44, 32) == "")
check("S4 b2(其他源试错)保留", rec_field(f"{T}/btmp", 1, 44, 32) == "alice")
check("S4 b3(其他用户试错)保留", rec_field(f"{T}/btmp", 2, 44, 32) == "bob")

# ── 场景 5:auth 行级过滤 ──────────────────────────────────────────────────
auth = """Nov 30 10:00:01 host sshd[4242]: Accepted password for alice from 10.0.0.5 port 1 ssh2
Nov 30 10:00:02 host sudo:   alice : TTY=pts/5 ; PWD=/home ; USER=root ; COMMAND=/bin/ls
Nov 30 10:00:03 host sudo:   alice : TTY=unknown ; PWD=/ ; USER=root ; COMMAND=/usr/bin/true
Nov 30 10:00:04 host sshd[999]: Accepted password for bob from 8.8.8.8 port 2 ssh2
Nov 30 10:00:05 host sshd[4242]: Disconnected from user alice 10.0.0.5 port 1
Nov 30 10:00:06 host anacron[7]: Job `cron.daily' terminated
"""
open(f"{T}/auth.log", "w").write(auth)
open(f"{T}/secure", "w").write("Nov 30 09:00:00 host sshd[1]: unrelated-keep\n")
run(seg_auth, {"SPID": "4242", "PTS": "pts/5", "U": "alice"})
out = open(f"{T}/auth.log").read()
check("S5 本会话 sshd[4242] 行已删", "sshd[4242]" not in out)
check("S5 本会话 TTY=pts/5 sudo 行已删", "TTY=pts/5" not in out)
check("S5 工具 sudo TTY=unknown 行已删", "TTY=unknown" not in out)
check("S5 bob 的 sshd[999] 行保留", "sshd[999]" in out)
check("S5 无关行保留", "anacron[7]" in out)
check("S5 secure 无关行保留", "unrelated-keep" in open(f"{T}/secure").read())

print()
print("LIVE_RESULT: " + ("PASS" if not fails else f"FAIL({len(fails)}) - " + ", ".join(fails)))
sys.exit(1 if fails else 0)
