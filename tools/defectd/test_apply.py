#!/usr/bin/env python3
"""Offline tests of apply.py against a fake unit.

Usage: EQAM_WORK=.../work python3 -I tools/defectd/test_apply.py
The fake unit is the emulated mux_sync of muxsim.py behind the three things the driver
uses: shell commands (sash over telnet), FTP get and FTP put. The uploaded pokeword really
runs, in the emulator, against the emulated mux_sync's RAM. The last test puts the fake
behind real sockets (a telnet and an FTP server on localhost) to exercise the transport.
Nothing here talks to a device."""
import hashlib, os, socket, struct, sys, threading

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import apply as drv                                                        # noqa: E402
from nios2emu import bflt_image                                            # noqa: E402
from muxsim import (Sim, run_tool, load_mux_sync, patched, MUX_SHA256, OLD_WORD, NEW_WORD,
                    SITE_IMAGE, RECORD)                                    # noqa: E402

RAW = load_mux_sync()
TOOL = open(os.path.join(HERE, "pokeword.bflt"), "rb").read()
PS = """  PID PORT STAT  SIZE SHARED %CPU COMMAND
    1      S     147K     0K  0.0 /init
   41      S     535K     0K  0.0 crond
   44      S     535K     0K  0.0 /bin/mux_sync
   45      S     258K     0K  0.0 /bin/web_command_monitor
  204      R     130K     0K  1.6 /bin/telnetd
  205   p0 R     147K     0K  7.3 -sh"""


class FakeUnit:
    def __init__(self, passes=20, sim=None):
        self.sim = sim or Sim(RAW)
        for _ in range(passes):
            self.sim.run_pass()
        self.files = {"/bin/mux_sync": RAW, "/tmp/config_file.dat": b"x", "/tmp/syslog.dat": b"y",
                      "/tmp/user_info.dat": b"z"}
        self.exe = set()
        self.cmds, self.puts = [], []
        self.proc_version = ("uClinux version 2.6.26-rc6 (rsv@linux2.blondertongue) (gcc version "
                             "3.4.6) #11804 PREEMPT Thu May 14 16:01:07 EDT 2015")
        self.ps = PS
        self.corrupt_put = False
        self.stuck = False                   # sleep() does not let mux_sync run
        self.wild = []

    def maps(self):
        return "\n".join(f"{lo:08x}-{hi:08x} rw-p 00000000 00:00 0" for lo, hi, _ in self.sim.p.maps)

    def sh(self, cmd, wait=8):
        self.cmds.append(cmd)
        if cmd == "cat /proc/version":
            return self.proc_version
        if cmd == "cat /etc/version":
            return "Altera/nios2 Version 3.2.0 --  Thu May 14 09:43:40 EDT 2015"
        if cmd == "ps":
            return self.ps
        if cmd == "cat /proc/44/maps":
            return self.maps()
        if cmd == "ls /tmp":
            return "\n".join(sorted(p[5:] for p in self.files if p.startswith("/tmp/")))
        if cmd.startswith("chmod 755 "):
            self.exe.add(cmd[10:])
            return ""
        if cmd.startswith("rm "):
            self.exe.discard(cmd[3:])
            return "" if self.files.pop(cmd[3:], None) is not None else "rm: No such file"
        argv = tuple(cmd.split())
        if argv[0] in self.files and argv[0] in self.exe:
            out, status, wild = run_tool(self.sim, self.files[argv[0]], argv)
            self.wild += wild
            return out
        return f"{argv[0]}: Permission denied or not found"

    def get(self, path):
        return self.files[path]

    def put(self, path, data):
        self.puts.append((path, data))
        self.files[path] = data[:-1] + b"\x01" if self.corrupt_put else data

    def sleep(self, seconds):
        if not self.stuck:
            for _ in range(int(seconds / 32.8)):
                r = self.sim.run_pass()
                self.wild_after = r["wild"]


def go(unit, command):
    log = []
    try:
        status = drv.run(unit, command, TOOL, log.append, sleep=unit.sleep)
    except drv.Refused as e:
        log.append(f"REFUSED: {e}")
        status = e.status
    return status, "\n".join(log)


def clean(u):
    return sorted(p for p in u.files if p.startswith("/tmp/")) == \
        ["/tmp/config_file.dat", "/tmp/syslog.dat", "/tmp/user_info.dat"]


def snapshot(u):
    """mux_sync's own memory: text, data, stack and the table's whole block."""
    m = u.sim.m
    return hashlib.sha256(m.ram[0xEC0000:0xF00000] + m.ram[0x3C0000:0x400000]).hexdigest()


# the driver's constants against the binary and the loader
assert drv.MUX_SHA256 == MUX_SHA256 == hashlib.sha256(RAW).hexdigest() and drv.MUX_SIZE == len(RAW)
assert drv.HEADER == struct.unpack_from("<6I", RAW, 0)
assert (drv.OLD_WORD, drv.NEW_WORD, 0x10000000 + drv.SITE) == (OLD_WORD, NEW_WORD, SITE_IMAGE)
for textpos in (0xEC0000, 0x740000):
    img, h = bflt_image(RAW, textpos)
    site, checks, probes = drv.target(textpos, 0x3C0000)
    assert struct.unpack_from("<I", img, site - textpos)[0] == OLD_WORD
    for a, w in checks[:-1]:
        assert struct.unpack_from("<I", img, a - textpos)[0] == w, hex(a)
    assert len(checks) <= drv.NCHK and len(probes) == drv.NPROBE
    for off, word, call in drv.CONTEXT:
        assert struct.unpack_from("<I", RAW, 0x40 + off)[0] == word
assert probes[0] == 0x3C0004 + 200 and probes[8] == 0x3C0004 + 8 * RECORD + 200

# check: reads only
u = FakeUnit()
before = snapshot(u)
status, log = go(u, "check")
assert status == 0 and not u.puts and snapshot(u) == before, log
assert u.cmds == ["cat /proc/version", "cat /etc/version", "ps", "cat /proc/44/maps", "ls /tmp"]

# dry-run: the tool runs but cannot write
status, log = go(u, "dry-run")
assert status == 0 and "apply would write one word" in log and clean(u), log
assert snapshot(u) == before and not u.wild and u.sim.site_word() == OLD_WORD
assert len(u.puts) == 1 and struct.unpack_from("<I", u.puts[0][1], drv.params_offset(TOOL) + 4)[0] == 0
assert "/tmp/pokeword w" not in u.cmds
image = u.puts[0][1]                         # even run by hand with the argument
u.files["/tmp/pokeword"] = image
u.exe.add("/tmp/pokeword")
assert drv.parse_line(u.sh("/tmp/pokeword w")).state == "O" and snapshot(u) == before
u.sh("rm /tmp/pokeword")

# apply: one word, effect seen, clean; then idempotent
u.cmds.clear()
status, log = go(u, "apply")
site = u.sim.site
assert status == 0 and "effect seen" in log and clean(u), log
assert u.sim.site_word() == NEW_WORD and [a for _, a, _, _ in u.wild] == [site]
assert [c for c in u.cmds if c.startswith("/tmp/pokeword")] == \
    ["/tmp/pokeword", "/tmp/pokeword w", "/tmp/pokeword", "/tmp/pokeword"]
assert u.sim.counter(0, 0) == 2 and not u.wild_after
after = u.sim.m.ram[0xEC0000:0xF00000]
u.cmds.clear()
u.wild.clear()
status, log = go(u, "apply")
assert status == 0 and "nothing to do" in log and clean(u) and not u.wild, log
assert "/tmp/pokeword w" not in u.cmds
status, log = go(u, "dry-run")
assert status == 0 and "the patch is in place" in log and "above 16" not in log, log

# revert, and apply again
status, log = go(u, "revert")
assert status == 0 and u.sim.site_word() == OLD_WORD and clean(u), log
status, log = go(u, "revert")
assert status == 0 and "nothing to do" in log
status, log = go(u, "apply")
assert status == 0 and u.sim.site_word() == NEW_WORD and "effect seen" in log

# the overrun state of the live unit (counters set as section 9 read them)
u = FakeUnit()
u.sim.set_counter(0, 0, 0x5350)
u.sim.set_counter(0, 1, 0x5371)
u.sim.set_counter(8, 0, 0x817)
status, log = go(u, "dry-run")
assert "next entry at 0x3e9b50, 22860 bytes past the table's end" in log, log
assert "next entry at 0x3e9cdc, 23256 bytes past the table's end" in log and "PAST THE" not in log
u.sim.set_counter(0, 1, 0x9000)
status, log = go(u, "dry-run")
assert "PAST THE 256 KB BLOCK" in log
status, log = go(u, "apply")
assert status == 0 and "effect seen" in log and u.sim.counter(0, 1) == 2, log

# each guard refuses, and nothing is written
def refused(mutate, expect_status, text, uploads):
    u = FakeUnit()
    mutate(u)
    before = snapshot(u)
    status, log = go(u, "apply")
    assert status == expect_status and text in log, (status, log)
    assert snapshot(u) == before and not u.wild and clean(u), log
    assert bool(u.puts) == uploads and "/tmp/pokeword w" not in u.cmds, log


def set_attr(name, value):
    return lambda u: setattr(u, name, value)


refused(set_attr("proc_version", "uClinux version 2.6.26-rc6 #11805"), 2, "kernel is not", False)
refused(set_attr("ps", PS + "\n  300      S     535K     0K  0.0 /bin/mux_sync"), 2, "found 2", False)
refused(set_attr("ps", PS.replace("/bin/mux_sync", "/bin/other")), 2, "found 0", False)
refused(lambda u: u.sim.p.maps.append([0x700000, 0x725000, 0x40000]), 2, "address map", False)
refused(lambda u: u.files.__setitem__("/bin/mux_sync", patched(RAW)), 2, "not the 1.1.13 binary", False)
refused(set_attr("corrupt_put", True), 3, "does not read back", True)


def ram_word(image_addr, value):
    return lambda u: u.sim.m.wr32(u.sim.p.addr(image_addr), value)


refused(ram_word(SITE_IMAGE, 0x0001883A), 3, "pokeword says X", True)          # a nop at the site
refused(ram_word(SITE_IMAGE + 4, 0x0001883A), 3, "context check", True)
refused(ram_word(0x100014A8, 0x00323000), 3, "context check", True)            # the call, unrelocated
refused(lambda u: u.sim.m.wr32(0xEC0000, 0), 3, "context check 0 failed", True)
refused(lambda u: u.sim.m.wr32(0x3C0000, 0x24208), 3, "context check", True)   # not the table

# written but not seen to act
u = FakeUnit()
u.stuck = True
status, log = go(u, "apply")
assert status == 4 and "NOT CONFIRMED" in log and u.sim.site_word() == NEW_WORD and clean(u)
status, log = go(u, "revert")
assert status == 0 and u.sim.site_word() == OLD_WORD
print("driver logic: all cases passed")


# ---- the transport, against the fake behind real sockets ---------------------------------
PASSWORD = "not-the-real-one"


def telnet_server(sock, unit):
    c, _ = sock.accept()
    f = c.makefile("rwb", buffering=0)
    c.sendall(bytes([255, 251, 1, 255, 251, 3]) + b"\r\nuClinux login: ")

    def line():
        buf = b""
        while not buf.endswith(b"\n"):
            d = c.recv(1)
            if not d:
                return None
            if d[0] == 255:
                c.recv(2)
                continue
            buf += d
        return buf.strip().decode()
    user = line()
    c.sendall(user.encode() + b"\r\nPassword: ")
    ok = line() == PASSWORD
    c.sendall(b"\r\n\r\nSash command shell (version 1.1.1)\r\n/> " if ok else b"\r\nLogin incorrect\r\n")
    while ok:
        cmd = line()
        if cmd in (None, "exit"):
            break
        out = unit.sh(cmd)
        c.sendall((cmd + "\r\n" + (out.rstrip("\n").replace("\n", "\r\n") + "\r\n" if out else "") + "/> ").encode())
    c.close()


def ftp_server(sock, unit):
    while True:
        try:
            c, _ = sock.accept()
        except OSError:
            return
        f = c.makefile("rwb", buffering=0)
        f.write(b"220 fake\r\n")
        data = None
        for raw in f:
            cmd, _, arg = raw.decode().strip().partition(" ")
            if cmd == "USER":
                f.write(b"331 ok\r\n")
            elif cmd == "PASS":
                f.write(b"230 ok\r\n" if arg == PASSWORD else b"530 no\r\n")
            elif cmd == "TYPE":
                f.write(b"200 ok\r\n")
            elif cmd == "PASV":
                data = socket.socket()
                data.bind(("127.0.0.1", 0))
                data.listen(1)
                p = data.getsockname()[1]
                f.write(f"227 ok (127,0,0,1,{p >> 8},{p & 255})\r\n".encode())
            elif cmd in ("RETR", "STOR"):
                f.write(b"150 ok\r\n")
                d, _ = data.accept()
                if cmd == "RETR":
                    d.sendall(unit.get(arg))
                else:
                    buf = b""
                    while True:
                        x = d.recv(65536)
                        if not x:
                            break
                        buf += x
                    unit.put(arg, buf)
                d.close()
                data.close()
                f.write(b"226 done\r\n")
            else:
                f.write(b"221 bye\r\n")
                break
        c.close()


def over_sockets(password):
    unit = FakeUnit()
    ts, fs = socket.socket(), socket.socket()
    for s in (ts, fs):
        s.bind(("127.0.0.1", 0))
        s.listen(4)
    threading.Thread(target=telnet_server, args=(ts, unit), daemon=True).start()
    threading.Thread(target=ftp_server, args=(fs, unit), daemon=True).start()
    log = []
    try:
        real = drv.TelnetFtpUnit("127.0.0.1", "Admin", password, password, log.append,
                                 telnet_port=ts.getsockname()[1], ftp_port=fs.getsockname()[1])
        status = drv.run(real, "apply", TOOL, log.append, sleep=unit.sleep)
        real.close()
    except drv.Refused as e:
        status = e.status
        log.append(f"REFUSED: {e}")
    fs.close()
    return unit, status, "\n".join(log)


unit, status, log = over_sockets(PASSWORD)
assert status == 0 and "effect seen" in log and unit.sim.site_word() == NEW_WORD and clean(unit), log
assert PASSWORD not in log
unit, status, log = over_sockets("wrong")
assert status == 2 and "login failed" in log and not unit.puts and unit.sim.site_word() == OLD_WORD
print("transport over localhost sockets: apply passed, a wrong password is refused")
