#!/usr/bin/env python3
"""A fake EQAM-420B for the program-table patch: the emulated mux_sync of muxsim.py behind
the three things a driver uses (shell commands as sash runs them over telnet, FTP get, FTP
put). An uploaded pokeword really runs, in the emulator, against the emulated mux_sync's RAM.

As a module it gives test_apply.py the fake and its telnet and FTP servers. As a program it
serves both on localhost for a driver in another process (the server's own, in
crates/totalblonder/tests/table_patch.rs):

  EQAM_WORK=.../work python3 -I tools/tablepatch/fakeunit.py [PASSWORD]

It prints one line, `READY <telnet port> <ftp port>`, then takes commands on standard input,
one per line, and answers each with one line of JSON:
  state      site word, counters of records 0 and 8, the files in /tmp, the shell commands
             and uploads since the last `state`, stores the tool made outside itself,
             telnet sessions opened and still open
  pass N     let mux_sync run N passes of its main loop (a pass is about 33 s on the unit)
  reboot     a new mux_sync, unpatched, as after a boot of the unit; /tmp as at boot
  restart M  the same, loaded at another address (M is 0 or 1)
  quit
Needs the firmware files of the untracked work/ directory. Nothing here talks to a device."""
import json, os, socket, struct, sys, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from muxsim import Sim, run_tool, load_mux_sync                           # noqa: E402

RAW = load_mux_sync()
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


# ---- the fake behind real sockets ----------------------------------------------------------
PASSWORD = "not-the-real-one"


def telnet_server(sock, unit, password=None, count=None):
    """Serve telnet logins, one at a time, for ever. `unit` is the fake, or a function that
    gives the fake of the moment; `count` is told of each session's start (+1) and end (-1)."""
    while True:
        try:
            c, _ = sock.accept()
        except OSError:
            return
        if count:
            count(1)
        try:
            telnet_session(c, unit() if callable(unit) else unit, password or PASSWORD)
        except (OSError, AttributeError):       # the client went away
            pass
        finally:
            c.close()
            if count:
                count(-1)


def telnet_session(c, unit, password):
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
    ok = line() == password
    c.sendall(b"\r\n\r\nSash command shell (version 1.1.1)\r\n/> " if ok else b"\r\nLogin incorrect\r\n")
    while ok:
        cmd = line()
        if cmd in (None, "exit"):
            break
        out = unit.sh(cmd)
        c.sendall((cmd + "\r\n" + (out.rstrip("\n").replace("\n", "\r\n") + "\r\n" if out else "") + "/> ").encode())


def ftp_server(sock, unit, password=None):
    while True:
        try:
            c, _ = sock.accept()
        except OSError:
            return
        unit_now = unit() if callable(unit) else unit
        f = c.makefile("rwb", buffering=0)
        f.write(b"220 fake\r\n")
        data = None
        for raw in f:
            cmd, _, arg = raw.decode().strip().partition(" ")
            if cmd == "USER":
                f.write(b"331 ok\r\n")
            elif cmd == "PASS":
                f.write(b"230 ok\r\n" if arg == (password or PASSWORD) else b"530 no\r\n")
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
                    d.sendall(unit_now.get(arg))
                else:
                    buf = b""
                    while True:
                        x = d.recv(65536)
                        if not x:
                            break
                        buf += x
                    unit_now.put(arg, buf)
                d.close()
                data.close()
                f.write(b"226 done\r\n")
            else:
                f.write(b"221 bye\r\n")
                break
        c.close()


def serve(password):
    """The fake behind sockets, driven from standard input (see the head of this file)."""
    box = {"unit": FakeUnit(), "opened": 0, "open": 0}
    lock = threading.Lock()

    def count(n):
        with lock:
            box["open"] += n
            box["opened"] += max(n, 0)
    ts, fs = socket.socket(), socket.socket()
    for s in (ts, fs):
        s.bind(("127.0.0.1", 0))
        s.listen(4)
    current = lambda: box["unit"]
    threading.Thread(target=telnet_server, args=(ts, current, password, count), daemon=True).start()
    threading.Thread(target=ftp_server, args=(fs, current, password), daemon=True).start()
    print(f"READY {ts.getsockname()[1]} {fs.getsockname()[1]}", flush=True)
    for raw in sys.stdin:
        cmd, _, arg = raw.strip().partition(" ")
        u = box["unit"]
        if cmd == "quit":
            break
        if cmd == "pass":
            for _ in range(int(arg)):
                u.sim.run_pass()
            out = {"passes": u.sim.passes}
        elif cmd in ("reboot", "restart"):
            textpos = (0xEC0000, 0x740000)[int(arg or 0)]
            box["unit"] = FakeUnit(sim=Sim(RAW, textpos=textpos))
            out = {"passes": box["unit"].sim.passes}
        elif cmd == "state":
            for _ in range(200):             # a session that was just closed is seen closed
                if not box["open"]:
                    break
                time.sleep(0.01)
            out = {"site_word": u.sim.site_word(),
                   "counters": [u.sim.counter(0, 0), u.sim.counter(0, 1), u.sim.counter(8, 0)],
                   "tmp": sorted(p for p in u.files if p.startswith("/tmp/")),
                   "commands": list(u.cmds),
                   "uploads": [[p, len(d), struct.unpack_from("<I", d, 548)[0] if len(d) == 844 else -1]
                               for p, d in u.puts],
                   "wild": [[a, v] for _, a, _, v in u.wild],
                   "sessions_opened": box["opened"], "sessions_open": box["open"]}
            del u.cmds[:], u.puts[:], u.wild[:]
        else:
            out = {"error": f"unknown command {cmd!r}"}
        print(json.dumps(out), flush=True)


if __name__ == "__main__":
    serve(sys.argv[1] if len(sys.argv) > 1 else PASSWORD)
