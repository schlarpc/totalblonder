#!/usr/bin/env python3
"""mux_sync 1.1.13 in the emulator, with the hardware it touches faked.

Shared by prove.py (the evidence for corruption-48 section 10), build.py and test_apply.py.
Needs the firmware files of the untracked work/ directory; set EQAM_WORK if it is not at the
repository root. Nothing here talks to a device.

What the fake hardware is (FakeHw)
  EEPROM mirror 0x13010000  the saved 8 KB dump with streams 1 and 9 given an address, MPTS.
  Mailbox 0x12000808/0810   always ready; writes recorded.
  Input FPGAs 0x10000000 (carriers 1-8) and 0x10020000 (9-16): a register file. The program
           tables mux_sync walks (0x1000 program, 0x1080 PCR PID, 0x1800 elementary streams,
           MPTS offsets) hold the line-up; "streaming" bits (register 199) are set for the
           streams that have programs; every other register reads 0. Writes are recorded
           and do not read back.
  Modulator boards (byte ports 0x100a0048/4c, 0x12000800/04): answer the two status
           queries (0x89, 0x8a) with "channel as the EEPROM says, locked".
  Anything else: reads 0, writes recorded.
The fake is far simpler than the FPGAs. It is good for what mux_sync does with its own
memory and for comparing what two builds of mux_sync send to the hardware under the same
inputs; it says nothing about what the hardware does with it."""
import hashlib, os, struct, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from nios2emu import Machine, Kernel, Process, Stop, EmuError, enc_i, enc_r   # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))

# The binary and the patch (docs/notes/corruption-48.md 2a and 10).
MUX_SIZE = 114000
MUX_SHA256 = "30e63ff3b1566657586ee6fcfff64530274854483961d048a6296788e4b54c61"
SITE_IMAGE = 0x10001494                 # address as in tools/bflt.py images
SITE_FILE = 0x40 + 0x1494               # offset in /bin/mux_sync
OLD_WORD = enc_r(0x12, 2, 0, 6, 2)      # slli r6,r2,2
NEW_WORD = enc_i(0x24, 2, 6, 2312)      # muli r6,r2,2312
assert (OLD_WORD, NEW_WORD) == (0x100C90BA, 0x11824224)

RECORD, NRECORDS = 0x908, 64
TABLE_BYTES = RECORD * NRECORDS         # 0x24200, the malloc
SLOT0, SLOT = 200, 0x84                 # ES counter of program slot k at 200 + k*0x84
# The live unit's /proc/44/maps (corruption-48 section 9).
LIVE_TEXTPOS = 0xEC0000
LIVE_MMAPS = (0x624000, 0x3C0000, 0x5F5000)     # in the order mux_sync asks for them
LIVE_TABLE = 0x3C0000                   # mapping; a size word, then the records at +4


def work_dir():
    for d in (os.environ.get("EQAM_WORK"), os.path.join(HERE, "..", "..", "work")):
        if d and os.path.isdir(d):
            return d
    raise SystemExit("firmware files not found: set EQAM_WORK to the work/ directory")


def load_mux_sync():
    raw = open(os.path.join(work_dir(), "device/ftp/mirror/fs/bin/mux_sync"), "rb").read()
    check_mux_sync(raw)
    return raw


def check_mux_sync(raw):
    if len(raw) != MUX_SIZE or hashlib.sha256(raw).hexdigest() != MUX_SHA256:
        raise SystemExit("mux_sync is not the 1.1.13 binary this patch was made for")


def patched(raw):
    """/bin/mux_sync with the one word changed."""
    assert struct.unpack_from("<I", raw, SITE_FILE)[0] == OLD_WORD
    return raw[:SITE_FILE] + struct.pack("<I", NEW_WORD) + raw[SITE_FILE + 4:]


def load_eeprom():
    ee = bytearray(open(os.path.join(work_dir(), "device/eeprom.bin"), "rb").read())
    assert len(ee) == 0x2000 and ee[0x7B] == 1          # MPTS
    return ee


# One program: (program number, PMT PID, PCR PID, ((ES PID, stream type), ...)).
BARS = ((0x31, 0x02), (0x34, 0x81))
LIVE_LINEUP = {0: ((1, 0x30, 0x31, ((0x31, 0x02), (0x34, 0x81))),
                   (2, 0x40, 0x41, ((0x41, 0x02), (0x44, 0x81)))),
               8: ((1, 0x30, 0x31, ((0x31, 0x02), (0x34, 0x81))),)}


class FakeHw:
    def __init__(self, eeprom, lineup, mpts=True):
        self.ee = bytearray(eeprom)
        self.regs = {}
        self.io = []                    # this pass: ("r"|"w", address, value)
        self.fifo = {0x100A0048: [], 0x100A004C: [], 0x12000800: [], 0x12000804: []}
        self.reply = {a: [] for a in self.fifo}
        self.set_lineup(lineup, mpts)

    def set_lineup(self, lineup, mpts=True):
        self.regs.clear()
        self.ee[0x7B] = 1 if mpts else 0
        nstreams = 16 if mpts else 64
        pcr, es = (0x1080, 0x1800) if mpts else (0x1200, 0x2000)
        ent = 0x880 if mpts else 0x80
        for i in range(nstreams):
            self.ee[ent + i * 0x20:ent + i * 0x20 + 7] = bytes(7)
        for s, progs in lineup.items():
            base = 0x10000000 if s < nstreams // 2 else 0x10020000
            t = s % (nstreams // 2)
            for p, (num, pmt, pcrpid, streams) in enumerate(progs):
                self.regs[base + 4 * (0x1000 + t * 16 + p)] = (pmt << 16) | num
                self.regs[base + 4 * (pcr + t * 16 + p)] = pcrpid
                for e, (pid, typ) in enumerate(streams):
                    self.regs[base + 4 * (es + (t * 16 + p) * 16 + e)] = (typ << 13) | pid
            self.regs[base + 4 * 199] = self.regs.get(base + 4 * 199, 0) | (1 << t)
            # an assigned stream: address 239.1.1.(s+1), port 5000 (an assumption; the
            # bytes are only copied to FPGA registers)
            self.ee[ent + s * 0x20:ent + s * 0x20 + 6] = bytes((239, 1, 1, s + 1, 0x13, 0x88))

    def read(self, addr, n, pc):
        if 0x13010000 <= addr < 0x13012000:
            o = addr - 0x13010000
            return int.from_bytes(self.ee[o:o + n], "little")
        if addr == 0x12000810:
            return 1
        if addr in self.reply:
            v = self.reply[addr].pop(0) if self.reply[addr] else 0
        else:
            v = self.regs.get(addr, 0)
        self.io.append(("r", addr, v))
        return v

    def write(self, addr, n, v, pc):
        self.io.append(("w", addr, v))
        q = self.fifo.get(addr)
        if q is not None:
            q.append(v & 0xFF)
            if len(q) == 9:             # a whole command: command byte first
                module = list(self.fifo).index(addr)
                cmd = q[0]
                del q[:]
                rep = [cmd] + [0] * 8
                if cmd == 0x89:         # status: RF channel digits at bytes 2..4
                    mpts = self.ee[0x7B] == 1
                    ch = self.ee[(0x891 if mpts else 0x91) + module * (4 if mpts else 16) * 0x20]
                    rep[2:5] = [ch // 100, ch // 10 % 10, ch % 10]
                self.reply[addr] = rep


class Sim:
    """mux_sync loaded as on the live unit. run_pass() runs one pass of its main loop."""

    def __init__(self, raw, lineup=LIVE_LINEUP, mpts=True, preload=None, textpos=LIVE_TEXTPOS,
                 mmaps=LIVE_MMAPS):
        self.hw = FakeHw(load_eeprom(), lineup, mpts)
        self.m = Machine(self.hw)
        if preload:                      # e.g. the kernel image, as RAM holds it after boot
            self.m.ram[:len(preload)] = preload
        self.k = Kernel(self.m, mmap_at=mmaps)
        self.p = Process(self.m, self.k, raw, textpos, argv=("/bin/mux_sync",))
        self.m.text.append(self.p.text)
        self.passes = 0
        self.es_writes = []              # this pass: address of each ES PID store
        self.p.cpu.hook(self.p.addr(0x10001628),
                        lambda c: self.es_writes.append((c.R[2] + 204) & 0xFFFFFFFF))
        self.site = self.p.addr(SITE_IMAGE)

    def _table(self):
        """Address of record 0 (the malloc result)."""
        for lo, hi, block in self.p.maps:
            if hi - lo == (TABLE_BYTES + 4 + 4095) & ~4095:
                return lo + 4
        raise EmuError("no table mapping yet")

    def run_pass(self, limit=20_000_000):
        """Run to the end of the next pass (the sleep(30)). Returns what the pass did:
        io = the hardware accesses in order, es = ES store addresses, wild = stores outside
        the process's own mappings."""
        del self.hw.io[:]
        del self.es_writes[:]
        del self.p.wild[:]
        while True:
            s = self.p.run(limit)
            if s.why != "sleep":
                raise EmuError(f"mux_sync stopped: {s.why} {s.value}")
            if s.value == 30:
                break
        self.passes += 1
        return dict(io=list(self.hw.io), es=list(self.es_writes), wild=list(self.p.wild))

    def counter(self, record, slot):
        return self.m.rd32(self._table() + record * RECORD + SLOT0 + slot * SLOT)

    def set_counter(self, record, slot, v):
        self.m.wr32(self._table() + record * RECORD + SLOT0 + slot * SLOT, v)

    def front(self, record, slot):
        """Where the next ES entry of this program slot goes."""
        return self._table() + record * RECORD + SLOT0 + slot * SLOT + 4 + 8 * self.counter(record, slot)

    def table_bytes(self, nrecords=16):
        t = self._table()
        return bytes(self.m.ram[t:t + nrecords * RECORD])

    def site_word(self):
        return self.m.rd32(self.site)


def io_digest(io):
    h = hashlib.sha256()
    for kind, addr, v in io:
        h.update(struct.pack("<cII", kind.encode(), addr, v & 0xFFFFFFFF))
    return h.digest()[:12]


def clone(sim):
    """An independent copy of a simulation at a pass boundary (or at a run_to stop)."""
    from nios2emu import Cpu
    c = Sim.__new__(Sim)
    c.hw = FakeHw(sim.hw.ee, {}, sim.hw.ee[0x7B] == 1)
    c.hw.ee = bytearray(sim.hw.ee)
    c.hw.regs = dict(sim.hw.regs)
    c.hw.fifo = {a: list(q) for a, q in sim.hw.fifo.items()}
    c.hw.reply = {a: list(q) for a, q in sim.hw.reply.items()}
    c.m = Machine(c.hw)
    c.m.ram[:] = sim.m.ram
    c.m.dirty = dict(sim.m.dirty)
    c.m.text = list(sim.m.text)
    c.k = Kernel(c.m)
    c.k.now, c.k.calls, c.k.log = sim.k.now, dict(sim.k.calls), list(sim.k.log)
    c.k.bump, c.k.mmap_at = sim.k.bump, list(sim.k.mmap_at)
    p = Process.__new__(Process)
    p.__dict__.update({k: v for k, v in sim.p.__dict__.items() if k not in ("cpu", "m", "k")})
    p.m, p.k = c.m, c.k
    p.regions, p.maps, p.wild = list(sim.p.regions), [list(x) for x in sim.p.maps], []
    p.cpu = Cpu(c.m, p)
    p.cpu.R[:] = sim.p.cpu.R
    p.cpu.pc, p.cpu.steps = sim.p.cpu.pc, sim.p.cpu.steps
    c.p, c.passes, c.es_writes, c.site = p, sim.passes, [], sim.site
    p.cpu.hook(p.addr(0x10001628), lambda cpu: c.es_writes.append((cpu.R[2] + 204) & 0xFFFFFFFF))
    return c


def run_to(sim, image_addr, limit=20_000_000):
    """Run mux_sync until it is about to execute the instruction at image_addr (as if it
    were preempted there)."""
    cpu, a = sim.p.cpu, sim.p.addr(image_addr)

    def h(c):
        del c.hooks[a]
        c.code.pop(a, None)
        c.pc = a
        raise Stop("break")
    cpu.hook(a, h)
    while True:
        s = sim.p.run(limit)
        if s.why == "break":
            return
        if s.why != "sleep":
            raise EmuError(f"mux_sync stopped: {s.why}")


TOOLPOS = 0x500000


def run_tool(sim, image, argv=("/tmp/pokeword",)):
    """Run an uploaded pokeword image as another process on the same RAM. Returns
    (output text, exit status, the tool's stores outside its own block)."""
    k = Kernel(sim.m)
    t = Process(sim.m, k, image, TOOLPOS, argv=argv, pid=300)
    try:
        s = t.run(200000)
    finally:
        sim.m.cpus.remove(t.cpu)
    if s.why != "exit":
        raise EmuError("the tool did not exit")
    return bytes(k.out).decode(), s.value, list(t.wild)


def poke(sim, write=True, revert=False, noflush=False):
    """What apply.py does on the unit, without the transport: pokeword with the parameters
    apply.target() computes from the process's map. Returns the parsed line."""
    import apply as drv
    tool = open(os.path.join(HERE, "pokeword.bflt"), "rb").read()
    site, checks, probes = drv.target(sim.p.textpos, sim._table() - 4)
    old, new = (NEW_WORD, OLD_WORD) if revert else (OLD_WORD, NEW_WORD)
    image = bytearray(drv.fill(tool, 1 if write else 0, site, old, new, checks, probes))
    if noflush:                          # negative control: the three flushes as nops
        i = image.index(struct.pack("<I", 0x2000001B))
        image[i:i + 12] = struct.pack("<I", 0x0001883A) * 3
    out, status, wild = run_tool(sim, bytes(image),
                                 ("/tmp/pokeword", "w") if write else ("/tmp/pokeword",))
    assert all(a == site for _, a, _, _ in wild), wild
    return drv.parse_line(out)
