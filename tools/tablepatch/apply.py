#!/usr/bin/env python3
"""Apply, check or take back the program-table patch on an EQAM-420B (firmware 1.1.13).

mux_sync clears only a few bytes of its program table on each pass, so the table grows until
it overruns its memory (docs/notes/corruption-48.md sections 2a and 9). The
patch changes one instruction of the running /bin/mux_sync in RAM, so that each pass
clears the whole program table (docs/notes/corruption-48.md section 10). Nothing persistent
is changed: a reboot of the box, or a restart of mux_sync, brings the original back.

Usage: EQAM_TELNET_PW=... python3 -I tools/tablepatch/apply.py COMMAND [--user Admin]
       (typically EQAM_TELNET_PW=$(rbw get 10.42.0.184 | head -n1); EQAM_HOST overrides the
       address; EQAM_FTP_PW is used for FTP if set, else the telnet password)
  check    read only: firmware version, the one mux_sync process, its address map, and the
           SHA-256 of /bin/mux_sync fetched over FTP. Nothing is uploaded or run.
  dry-run  check, then upload pokeword in check-only mode, run it, remove it. It reads the
           word at the patch site, its surroundings and the table's counters. It cannot
           write: the mode word of the uploaded file is 0.
  apply    check, dry-run, then the write, then proof that it took effect (the counters of
           the table fall back to at most 16 within two passes). A second run finds the
           patch in place and changes nothing.
  revert   the same steps with the two words exchanged: puts the original instruction back.
Exit status: 0 done (or nothing to do); 2 refused before anything was uploaded; 3 the tool
on the unit refused or failed; 4 written, but the effect was not seen; 5 could not clean up.

Guards, in the order they act:
  1. /proc/version and /etc/version are those of 1.1.13.
  2. exactly one /bin/mux_sync process; its map has exactly one 0x25000-byte region (the
     table) and exactly one other region of at least 0x2d000 bytes (text, data, stack).
  3. /bin/mux_sync on the unit has the SHA-256 of the 1.1.13 binary.
  4. the uploaded tool is read back over FTP and compared before it is made executable.
  5. on the unit, before any write: the bFLT header at the start of the text region, ten
     words around the site (three of them calls, whose encoding depends on the load
     address), the word that loads the table size, the size word in front of the table,
     and the site word itself, which must be exactly the old or the new instruction.
  6. the write needs both the mode word 1 in the uploaded file and the argument `w`.
  7. the tool is removed and /tmp is compared with its listing from before.

What a failure leaves behind:
  before the write           nothing changed; possibly /tmp/pokeword (exit 5 says so).
  the write itself           one aligned word store: the site holds the old instruction or
                             the new one, both valid; there is no state in between.
  after the write (exit 4)   the new instruction is in RAM but mux_sync was not seen to use
                             it. Run `dry-run` a minute later; `revert` puts the old one back.
  connection lost            as above, by the last line printed; run `dry-run` to see.

The password is read from the environment and is never printed, logged or stored.

The server does the same by itself while it supervises the modulator (crate tb-eqam, module
table_patch; docs/SPEC.md section 10.4). This tool stays for work by hand: it alone can revert.
The file it uploads is the one the server embeds: pokeword.bflt as Nix builds it from
pokeword.S (nix/eqam.nix; `nix build .#pokeword`). TB_POKEWORD names it, as in `nix develop`."""
import collections, hashlib, os, re, struct, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
# The tool that runs on the unit: one committed file, embedded by the server and uploaded here.


def tool_file():
    """The built pokeword.bflt (TB_POKEWORD; `nix develop` sets it, `nix build .#pokeword`
    makes it)."""
    f = os.environ.get("TB_POKEWORD")
    if not f:
        raise SystemExit("TB_POKEWORD is not set: run inside `nix develop`, or set it to "
                         "$(nix build .#pokeword --no-link --print-out-paths)/pokeword.bflt")
    return f


# ---- the target: /bin/mux_sync of firmware 1.1.13 ----------------------------------------
MUX_SIZE = 114000
MUX_SHA256 = "30e63ff3b1566657586ee6fcfff64530274854483961d048a6296788e4b54c61"
PROC_VERSION = "2.6.26-rc6 (rsv@linux2.blondertongue) (gcc version 3.4.6) #11804 PREEMPT Thu May 14 16:01:07 EDT 2015"
ETC_VERSION = "Altera/nios2 Version 3.2.0 --  Thu May 14 09:43:40 EDT 2015"
OLD_WORD = 0x100C90BA                   # slli r6,r2,2      size = count*4
NEW_WORD = 0x11824224                   # muli r6,r2,2312   size = count*0x908
SITE = 0x1494                           # offset in the text (file offset 0x40 + SITE)
HEADER = (0x544C4662, 0x04000000, 0x50000000, 0x40220100, 0xB09F0100, 0xB0C40100)
# (text offset, word in the file, call target or None). A call is relocated at load:
# its word in RAM is ((start of text + target) >> 2) << 6.
CONTEXT = ((0x053C, 0x21108004, None),      # addi r4,r4,16896   the table's size, low half
           (0x1484, 0x000141C0, 0x141C),    # call mode()
           (0x1488, 0xD8800005, None),
           (0x148C, 0x8009883A, None),
           (0x1490, 0x00014240, 0x1424),    # call count()
           (0x1498, 0x1023883A, None),
           (0x149C, 0xB809883A, None),
           (0x14A0, 0x000B883A, None),
           (0x14A4, 0x0025883A, None),
           (0x14A8, 0x000C3200, 0xC320))    # call memset()
TABLE_MAP = 0x25000                     # the mapping of malloc(0x24200)
TABLE_HDR = 0x24204                     # the allocator's size word in front of the records
TEXT_MIN = 0x2D000
RECORD, SLOT0, SLOT = 0x908, 200, 0x84
BLOCK = 0x40000                         # the kmalloc block that holds the table

# ---- the tool's parameter block (pokeword.S) ---------------------------------------------
MAGIC, NCHK, NPROBE = 0x504B5744, 20, 24
TOOL_PATH = "/tmp/pokeword"
Line = collections.namedtuple("Line", "state site_word aux probes")


class Refused(Exception):
    """A guard did not hold. Carries the exit status."""
    def __init__(self, msg, status=2):
        Exception.__init__(self, msg)
        self.status = status


def params_offset(tool):
    m = struct.pack("<I", MAGIC)
    o = tool.index(m)
    if tool.count(m) != 1 or o % 4:
        raise Refused("pokeword.bflt is not the expected file")
    return o


def fill(tool, mode, site, old, new, checks, probes):
    """pokeword.bflt with its parameter block filled in."""
    if len(checks) > NCHK or len(probes) > NPROBE or mode not in (0, 1) or site % 4:
        raise Refused("bad parameters for pokeword")
    o = params_offset(tool)
    words = [MAGIC, mode, site, old, new, len(checks), len(probes)]
    pairs = [w for c in checks for w in c] + [0] * (2 * (NCHK - len(checks)))
    words += pairs + list(probes) + [0] * (NPROBE - len(probes))
    blob = struct.pack(f"<{len(words)}I", *words)
    if any(tool[o + 4:o + len(blob)]):
        raise Refused("pokeword.bflt already has parameters")
    return tool[:o] + blob + tool[o + len(blob):]


def parse_line(text):
    """The tool's one output line, or None."""
    for line in text.replace("\r", "").split("\n"):
        m = re.fullmatch(r"PKWD ([A-Z])((?: [0-9a-f]{8}){2,})", line.strip())
        if m:
            w = [int(x, 16) for x in m.group(2).split()]
            return Line(m.group(1), w[0], w[1], w[2:])
    return None


def target(textpos, table):
    """(site address, check pairs, probe addresses) for a mux_sync loaded at textpos."""
    code = textpos + 0x40
    checks = [(textpos + 4 * i, w) for i, w in enumerate(HEADER)]
    for off, word, call in CONTEXT:
        if call is not None:
            assert word == (call >> 2) << 6
            word = (((code + call) >> 2) << 6) & 0xFFFFFFFF
        checks.append((code + off, word))
    checks.append((table, TABLE_HDR))
    rec0 = table + 4
    probes = [rec0 + r * RECORD + SLOT0 for r in range(16)]
    probes += [rec0 + SLOT0 + k * SLOT for k in range(1, 8)] + [rec0 + 8 * RECORD + SLOT0 + SLOT]
    return code + SITE, checks, probes


def front(probe_addr, count):
    """Where the program slot whose counter is at probe_addr writes its next entry."""
    return probe_addr + 4 + 8 * count


# ---- the unit ------------------------------------------------------------------------------
class TelnetFtpUnit:
    """The real thing: one telnet session (sash), FTP for files."""

    def __init__(self, host, user, telnet_pw, ftp_pw, log, telnet_port=23, ftp_port=21):
        import socket
        self.host, self.user, self.ftp_pw, self.log = host, user, ftp_pw, log
        self.ftp_port = ftp_port
        self.s = socket.create_connection((host, telnet_port), timeout=10)
        self.s.settimeout(0.5)
        self._read(until=b"login:", wait=6)
        self._send(user)
        self._read(until=b"assword:", wait=6)
        self._send(telnet_pw)
        banner = self._read(until=b"> ", wait=8)
        if not banner.rstrip().endswith(">"):
            raise Refused("telnet login failed")
        log(f"telnet: logged in as {user}")

    def _send(self, line):
        self.s.sendall(line.encode() + b"\r\n")

    def _read(self, until, wait):
        import socket
        buf, end = b"", time.time() + wait
        while time.time() < end:
            try:
                d = self.s.recv(4096)
            except socket.timeout:
                if buf.rstrip(b" ").endswith(until.rstrip(b" ")):
                    break
                continue
            if d == b"":
                break
            i, out = 0, b""
            while i < len(d):
                if d[i] == 255 and i + 2 < len(d) and d[i + 1] in (251, 252, 253, 254):
                    cmd, opt = d[i + 1], d[i + 2]
                    if cmd == 251 and opt in (1, 3):
                        out += bytes([255, 253, opt])
                    elif cmd in (251, 252):
                        out += bytes([255, 254, opt])
                    else:
                        out += bytes([255, 252, opt])
                    i += 3
                elif d[i] == 255 and i + 1 < len(d):
                    i += 2
                else:
                    buf += d[i:i + 1]
                    i += 1
            if out:
                self.s.sendall(out)
        return buf.decode("latin-1")

    def sh(self, cmd, wait=8):
        """Run one shell command; its output without the echo and the next prompt."""
        self._send(cmd)
        text = self._read(until=b"> ", wait=wait).replace("\r", "")
        lines = text.split("\n")
        if lines and cmd in lines[0]:
            lines = lines[1:]
        if lines and lines[-1].rstrip().endswith(">"):
            lines = lines[:-1]
        else:
            raise Refused(f"no prompt after `{cmd}`", 5)
        out = "\n".join(lines)
        self.log(f"telnet: {cmd}\n" + "".join(f"    {x}\n" for x in out.split("\n") if x))
        return out

    def _ftp(self):
        import ftplib
        f = ftplib.FTP()
        f.connect(self.host, self.ftp_port, timeout=20)
        f.login(self.user, self.ftp_pw)
        f.voidcmd("TYPE I")
        return f

    def get(self, path):
        import io
        f, b = self._ftp(), io.BytesIO()
        try:
            f.retrbinary(f"RETR {path}", b.write)
        finally:
            f.close()
        self.log(f"ftp: fetched {path}, {b.tell()} bytes")
        return b.getvalue()

    def put(self, path, data):
        import io
        f = self._ftp()
        try:
            f.storbinary(f"STOR {path}", io.BytesIO(data))
        finally:
            f.close()
        self.log(f"ftp: stored {path}, {len(data)} bytes")

    def close(self):
        try:
            self._send("exit")
            self.s.close()
        except OSError:
            pass


# ---- the procedure -------------------------------------------------------------------------
Survey = collections.namedtuple("Survey", "pid textpos text_end table tmp")


def survey(unit, log):
    """Guards 1 to 3. Read only."""
    if PROC_VERSION not in " ".join(unit.sh("cat /proc/version").split()):
        raise Refused("kernel is not the 1.1.13 build")
    if " ".join(ETC_VERSION.split()) not in " ".join(unit.sh("cat /etc/version").split()):
        raise Refused("/etc/version is not that of 1.1.13")
    pids = [int(m.group(1)) for m in re.finditer(r"^\s*(\d+)\s.*\s/bin/mux_sync\s*$",
                                                 unit.sh("ps"), re.M)]
    if len(pids) != 1:
        raise Refused(f"expected one /bin/mux_sync process, found {len(pids)}")
    maps = [(int(a, 16), int(b, 16)) for a, b in
            re.findall(r"^([0-9a-f]{8})-([0-9a-f]{8})\s", unit.sh(f"cat /proc/{pids[0]}/maps"), re.M)]
    tables = [r for r in maps if r[1] - r[0] == TABLE_MAP]
    texts = [r for r in maps if r[1] - r[0] >= TEXT_MIN and r[1] - r[0] != TABLE_MAP]
    if len(tables) != 1 or len(texts) != 1:
        raise Refused(f"address map of mux_sync not as expected: {[(hex(a), hex(b)) for a, b in maps]}")
    raw = unit.get("/bin/mux_sync")
    if len(raw) != MUX_SIZE or hashlib.sha256(raw).hexdigest() != MUX_SHA256:
        raise Refused("/bin/mux_sync is not the 1.1.13 binary")
    tmp = sorted(unit.sh("ls /tmp").split())
    log(f"mux_sync is pid {pids[0]}: text region {texts[0][0]:#x}-{texts[0][1]:#x}, "
        f"table {tables[0][0]:#x}-{tables[0][1]:#x}; /bin/mux_sync matches 1.1.13")
    return Survey(pids[0], texts[0][0], texts[0][1], tables[0][0], tmp)


def describe(sv, line, probes, log):
    """Say what the counters mean. Returns the largest counter."""
    worst = 0
    for addr, count in zip(probes, line.probes):
        worst = max(worst, count)
        if count > 16:
            f = front(addr, count)
            where = ("inside the table" if f < sv.table + 4 + 64 * RECORD else
                     f"{f - (sv.table + TABLE_HDR)} bytes past the table's end" +
                     ("" if f < sv.table + BLOCK else ", PAST THE 256 KB BLOCK"))
            log(f"  counter at {addr:#x} is {count}: next entry at {f:#x}, {where}")
    return worst


def run(unit, command, tool, log, sleep=time.sleep):
    """The whole procedure for one command. Returns the exit status."""
    sv = survey(unit, log)
    if command == "check":
        log("check: all guards hold; nothing was uploaded")
        return 0
    old, new = (NEW_WORD, OLD_WORD) if command == "revert" else (OLD_WORD, NEW_WORD)
    site, checks, probes = target(sv.textpos, sv.table)
    if not sv.textpos + 0x40 <= site < sv.text_end:
        raise Refused("site outside the text region")
    if TOOL_PATH.rsplit("/", 1)[1] in sv.tmp:
        log(f"note: {TOOL_PATH} was already there (a leftover); it is replaced and removed")
    mode = 0 if command == "dry-run" else 1
    image = fill(tool, mode, site, old, new, checks, probes)
    status = 0

    def tool_run(arg=""):
        line = parse_line(unit.sh(TOOL_PATH + arg, wait=15))
        if line is None or len(line.probes) != len(probes):
            raise Refused("no answer from pokeword", 3)
        return line

    try:
        unit.put(TOOL_PATH, image)
        if unit.get(TOOL_PATH) != image:
            raise Refused("the uploaded tool does not read back the same", 3)
        unit.sh(f"chmod 755 {TOOL_PATH}")
        line = tool_run()
        if line.state == "C":
            a, w = checks[line.aux] if line.aux < len(checks) else (0, 0)
            raise Refused(f"context check {line.aux} failed: {a:#x} holds {line.site_word:#010x}, "
                          f"expected {w:#010x}; nothing was written", 3)
        if line.state not in "OA":
            raise Refused(f"pokeword says {line.state}: site {site:#x} holds "
                          f"{line.site_word:#010x}; nothing was written", 3)
        log(f"site {site:#x} holds {line.site_word:#010x}: " +
            ("the instruction to replace" if line.state == "O" else "already the wanted instruction"))
        worst = describe(sv, line, probes, log)
        if command == "dry-run":
            log("dry-run: " + ("apply would write one word" if line.state == "O" else
                               "the patch is in place" + ("" if worst <= 16 else
                                                          ", but a counter is above 16")))
        elif line.state == "A":
            log(f"{command}: nothing to do")
            if command == "apply" and worst > 16:
                status = 4
        else:
            line = tool_run(" w")
            if line.state != "W" or line.aux != old or line.site_word != new:
                raise Refused(f"the write did not report success: {line}", 3)
            log(f"wrote {new:#010x} over {old:#010x} at {site:#x}")
            line = tool_run()
            if line.state != "A":
                raise Refused(f"after the write pokeword says {line.state}", 3)
            if command == "apply":
                status = 4
                for attempt in (1, 2):
                    sleep(75)                    # two passes of mux_sync and some
                    line = tool_run()
                    worst = describe(sv, line, probes, log)
                    if line.state == "A" and worst <= 16:
                        log("effect seen: every probed counter is at most 16")
                        status = 0
                        break
                if status:
                    log("NOT CONFIRMED: the word is written but a counter is still above 16")
    finally:
        try:
            unit.sh(f"rm {TOOL_PATH}")
            after = sorted(unit.sh("ls /tmp").split())
            expect = [x for x in sv.tmp if x != TOOL_PATH.rsplit("/", 1)[1]]
            if after != expect:
                log(f"CLEANUP: /tmp is {after}, was {sv.tmp}")
                status = status or 5
        except Exception as e:                   # the connection may be gone
            log(f"CLEANUP FAILED ({e}): remove {TOOL_PATH} by hand")
            status = status or 5
    return status


def main(argv):
    user = "Admin"
    if "--user" in argv:
        i = argv.index("--user")
        user = argv[i + 1]
        del argv[i:i + 2]
    if len(argv) != 2 or argv[1] not in ("check", "dry-run", "apply", "revert"):
        raise SystemExit(__doc__)
    pw = os.environ.get("EQAM_TELNET_PW")
    if not pw:
        raise SystemExit("set EQAM_TELNET_PW")
    tool = open(tool_file(), "rb").read()
    log = lambda s: print(s.replace(pw, "<password redacted>"), flush=True)
    unit = None
    try:
        unit = TelnetFtpUnit(os.environ.get("EQAM_HOST", "10.42.0.184"), user, pw,
                             os.environ.get("EQAM_FTP_PW", pw), log)
        return run(unit, argv[1], tool, log)
    except Refused as e:
        log(f"REFUSED: {e}")
        return e.status
    finally:
        if unit:
            unit.close()


if __name__ == "__main__":
    sys.exit(main(sys.argv))
