//! One program's packets out of a carrier, for a viewer of the virtual tuner (SPEC §13.6).
//!
//! The mux thread shows every packet it makes to a [`Port`] (through
//! [`crate::pacer::Feeder::pump_tap`], beside the self-check). The port keeps one [`Viewer`]
//! per stream being watched: a [`ProgramFilter`] that keeps the program's packets, and the
//! producing half of a [`Ring`] that a viewer's thread empties into its socket.
//!
//! What the mux thread does here is bounded and never waits:
//!
//! - **No lock, no wait.** The ring is single-producer, single-consumer over atomics: a push
//!   reads the consumer's position, writes one slot and publishes it, or counts a drop when the
//!   ring is full. There is no loop that depends on the other side, no lock, no system call.
//!   A viewer that never reads costs the mux thread a drop count per packet and nothing else.
//! - **No allocation per packet.** A ring's slots and a filter's buffers are allocated when the
//!   viewer is made, on the viewer's thread. Joining (a bounded channel's `try_recv`) and
//!   leaving (the viewer list's `retain`) happen once per viewer. A test with a counting
//!   allocator pins it (`tests/tap_alloc.rs`).
//!
//! The filter follows the tables on the wire, as a receiver does (H.222.0 §2.4.4): the
//! program's PMT PID is the one the PAT on the wire gives it, its elementary streams and PCR
//! PID are those its PMT on the wire lists, both at the packet they arrive in. A reload that
//! moves the program's PIDs, or a PMT that changes, is followed without anything told to the
//! tap. Kept: a single-program PAT made from the carrier's (below), the PMT PID, the PCR PID,
//! the elementary streams, and the PSIP base PID 0x1FFB (MGT, CVCT, STT, RRT: A/65 §6.1).
//! Everything else (other programs, nulls, the EIT and ETT PIDs) is left out. Each kept PID's
//! packets begin at a packet that starts a section or a PES packet
//! (`payload_unit_start_indicator`), and nothing of a PID goes before it (a PCR alone would
//! carry the continuity counter of a packet left out, H.222.0 §2.4.3.3); every kept packet but the PAT goes out byte for byte
//! as it was made for the cable.
//!
//! **The PAT is rewritten** to list the program alone: same `transport_stream_id`, same
//! `version_number`, one section, the CRC made anew, and the PAT's continuity counter the
//! tap's own. A player given the carrier's PAT would look for the other programs' PMTs and
//! streams, which never come (ffmpeg probes every program the PAT lists before it plays;
//! VLC offers them as programs to choose). With a single-program PAT the stream is a
//! single-program transport stream that any player plays.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};

use tb_ts::PACKET_LEN;

/// The words of a ring slot: a packet in 8-byte words, the last one padded.
const WORDS: usize = PACKET_LEN.div_ceil(8);

/// The PSIP base PID (A/65 §6.1).
pub const PSIP_BASE_PID: u16 = 0x1FFB;

/// A bounded ring of packets with one producer and one consumer, over atomics only (no
/// lock): what one viewer has been given and has not yet taken.
#[derive(Debug)]
struct Ring {
    /// The slots, [`WORDS`] words each.
    words: Box<[AtomicU64]>,
    /// Its capacity in packets.
    cap: usize,
    /// Packets pushed (the producer's position; written by the producer only).
    head: AtomicUsize,
    /// Packets taken (the consumer's position; written by the consumer only).
    tail: AtomicUsize,
    /// Packets refused because the ring was full.
    dropped: AtomicU64,
    /// The producer is gone: nothing more comes.
    closed: AtomicBool,
    /// The consumer is gone: what is pushed is never read.
    abandoned: AtomicBool,
}

/// The producing half of a viewer's ring: on the mux thread.
#[derive(Debug)]
pub struct Producer(Arc<Ring>);

/// The consuming half of a viewer's ring: on the viewer's thread.
#[derive(Debug)]
pub struct Consumer(Arc<Ring>);

/// A ring of `packets` packets (at least 1), as its two halves.
pub fn ring(packets: usize) -> (Producer, Consumer) {
    let cap = packets.max(1);
    let r = Arc::new(Ring {
        words: (0..cap * WORDS).map(|_| AtomicU64::new(0)).collect(),
        cap,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
        dropped: AtomicU64::new(0),
        closed: AtomicBool::new(false),
        abandoned: AtomicBool::new(false),
    });
    (Producer(r.clone()), Consumer(r))
}

impl Producer {
    /// Puts `p` in the ring, or counts it dropped when the ring is full: `false`. Never waits,
    /// never allocates: one load of the consumer's position, [`WORDS`] stores, one store of
    /// its own.
    pub fn push(&mut self, p: &[u8; PACKET_LEN]) -> bool {
        let r = &*self.0;
        let head = r.head.load(Ordering::Relaxed);
        // (Acquire: the consumer's reads of the slots it gave back happened before)
        let tail = r.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= r.cap {
            r.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let base = (head % r.cap) * WORDS;
        for (w, chunk) in r.words[base..base + WORDS].iter().zip(p.chunks(8)) {
            let mut b = [0u8; 8];
            b[..chunk.len()].copy_from_slice(chunk);
            w.store(u64::from_ne_bytes(b), Ordering::Relaxed);
        }
        // (Release: the slot's words are visible to the consumer that sees the new head)
        r.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    /// The consumer is gone: nobody reads what is pushed.
    pub fn abandoned(&self) -> bool {
        self.0.abandoned.load(Ordering::Relaxed)
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
    }
}

impl Consumer {
    /// Moves up to `max` packets out of the ring onto the end of `out`, oldest first; how many.
    pub fn pop(&mut self, out: &mut Vec<u8>, max: usize) -> usize {
        let r = &*self.0;
        let tail = r.tail.load(Ordering::Relaxed);
        let head = r.head.load(Ordering::Acquire);
        let n = head.wrapping_sub(tail).min(max);
        out.reserve(n * PACKET_LEN);
        for k in 0..n {
            let base = (tail.wrapping_add(k) % r.cap) * WORDS;
            let mut left = PACKET_LEN;
            for w in &r.words[base..base + WORDS] {
                let b = w.load(Ordering::Relaxed).to_ne_bytes();
                let take = left.min(8);
                out.extend_from_slice(&b[..take]);
                left -= take;
            }
        }
        r.tail.store(tail.wrapping_add(n), Ordering::Release);
        n
    }

    /// Packets the producer had to drop because the ring was full, so far.
    pub fn dropped(&self) -> u64 {
        self.0.dropped.load(Ordering::Relaxed)
    }

    /// Packets waiting.
    pub fn len(&self) -> usize {
        let r = &*self.0;
        r.head
            .load(Ordering::Acquire)
            .wrapping_sub(r.tail.load(Ordering::Relaxed))
    }

    /// Nothing waits.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The producer is gone and everything it pushed has been taken: the stream has ended.
    pub fn ended(&self) -> bool {
        // (closed first: a push before the close is then seen by `is_empty`)
        self.0.closed.load(Ordering::Acquire) && self.is_empty()
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        self.0.abandoned.store(true, Ordering::Relaxed);
    }
}

/// A 1024-byte section in the making (a PSI section is at most 1024 bytes, H.222.0 §2.4.4.10).
#[derive(Debug)]
struct Sections {
    buf: [u8; 1024],
    len: usize,
    active: bool,
}

impl Default for Sections {
    fn default() -> Self {
        Sections {
            buf: [0; 1024],
            len: 0,
            active: false,
        }
    }
}

impl Sections {
    fn reset(&mut self) {
        self.len = 0;
        self.active = false;
    }

    /// Takes one packet's payload of a PSI PID; `f` sees each section completed.
    fn push(&mut self, pusi: bool, payload: &[u8], f: &mut impl FnMut(&[u8])) {
        if !pusi {
            if self.active {
                self.append(payload, f);
            }
            return;
        }
        let Some((&pointer, rest)) = payload.split_first() else {
            self.reset();
            return;
        };
        let pointer = usize::from(pointer);
        if pointer > rest.len() {
            self.reset();
            return;
        }
        if self.active {
            self.append(&rest[..pointer], f);
        }
        self.reset();
        let mut data = &rest[pointer..];
        // (sections one after another, until stuffing or the end of the packet)
        while let Some(&b) = data.first() {
            if b == 0xFF {
                break;
            }
            self.active = true;
            let used = self.append(data, f);
            if self.active {
                break;
            }
            data = &data[used..];
        }
    }

    /// Appends to the section in the making; `f` sees it when it is whole. The bytes used.
    fn append(&mut self, data: &[u8], f: &mut impl FnMut(&[u8])) -> usize {
        let mut used = 0;
        while used < data.len() {
            let want = if self.len < 3 {
                3
            } else {
                let sl = usize::from(u16::from_be_bytes([self.buf[1], self.buf[2]]) & 0x0FFF);
                if sl > 1021 {
                    self.reset();
                    return data.len();
                }
                3 + sl
            };
            let take = (want - self.len).min(data.len() - used);
            self.buf[self.len..self.len + take].copy_from_slice(&data[used..used + take]);
            self.len += take;
            used += take;
            if want > 3 && self.len == want {
                f(&self.buf[..self.len]);
                self.reset();
                return used;
            }
        }
        used
    }
}

/// A packet's PID, `payload_unit_start_indicator` and payload; `None` for a packet with no
/// sync byte or with `transport_error_indicator` set.
fn parse(p: &[u8; PACKET_LEN]) -> Option<(u16, bool, &[u8])> {
    if p[0] != 0x47 || p[1] & 0x80 != 0 {
        return None;
    }
    let pid = u16::from_be_bytes([p[1] & 0x1F, p[2]]);
    let pusi = p[1] & 0x40 != 0;
    let start = match (p[3] >> 4) & 3 {
        1 => 4,
        3 => 5 + usize::from(p[4]),
        _ => PACKET_LEN,
    };
    Some((pid, pusi, p.get(start..).unwrap_or(&[])))
}

/// A whole PSI section with section syntax whose CRC holds: `Some(its length)`.
fn whole(s: &[u8], table_id: u8) -> Option<usize> {
    if s.len() < 12 || s[0] != table_id || s[1] & 0x80 == 0 {
        return None;
    }
    let len = 3 + usize::from(u16::from_be_bytes([s[1], s[2]]) & 0x0FFF);
    // (current_next_indicator: a section not yet in force is not followed)
    (len == s.len() && tb_ts::crc32_mpeg2(s) == 0 && s[5] & 1 == 1).then_some(len)
}

/// What a PAT section says of one program.
#[derive(Debug, Clone, Copy)]
struct PatSays {
    tsid: u16,
    version: u8,
    /// The program's PMT PID, if this section lists it.
    pmt: Option<u16>,
    /// The section is the whole PAT (`last_section_number` 0).
    alone: bool,
}

fn pat_says(s: &[u8], program: u16) -> Option<PatSays> {
    let len = whole(s, 0x00)?;
    let pmt = s[8..len - 4].as_chunks::<4>().0.iter().find_map(|e| {
        (u16::from_be_bytes([e[0], e[1]]) == program)
            .then(|| u16::from_be_bytes([e[2], e[3]]) & 0x1FFF)
    });
    Some(PatSays {
        tsid: u16::from_be_bytes([s[3], s[4]]),
        version: (s[5] >> 1) & 0x1F,
        pmt,
        alone: s[7] == 0,
    })
}

/// The most elementary streams a PMT is followed for (with the PCR PID).
const MAX_STREAMS: usize = 64;

/// The PIDs a PMT section of the program lists: its PCR PID and elementary streams.
#[derive(Debug, Clone, Copy)]
struct PmtSays {
    pids: [u16; MAX_STREAMS],
    n: usize,
}

fn pmt_says(s: &[u8], program: u16) -> Option<PmtSays> {
    let len = whole(s, 0x02)?;
    if u16::from_be_bytes([s[3], s[4]]) != program {
        return None;
    }
    let mut out = PmtSays {
        pids: [0; MAX_STREAMS],
        n: 0,
    };
    let mut add = |pid: u16| {
        if pid != 0x1FFF && out.n < MAX_STREAMS {
            out.pids[out.n] = pid;
            out.n += 1;
        }
    };
    add(u16::from_be_bytes([s[8], s[9]]) & 0x1FFF);
    let info = usize::from(u16::from_be_bytes([s[10], s[11]]) & 0x0FFF);
    let mut i = 12 + info;
    while i + 5 <= len - 4 {
        add(u16::from_be_bytes([s[i + 1], s[i + 2]]) & 0x1FFF);
        i += 5 + usize::from(u16::from_be_bytes([s[i + 3], s[i + 4]]) & 0x0FFF);
    }
    Some(out)
}

/// A set of PIDs.
#[derive(Debug, Clone, Copy)]
struct PidSet([u64; 128]);

impl PidSet {
    const EMPTY: PidSet = PidSet([0; 128]);
    fn has(&self, pid: u16) -> bool {
        self.0[usize::from(pid >> 6) & 127] & (1 << (pid & 63)) != 0
    }
    fn set(&mut self, pid: u16, on: bool) {
        let w = &mut self.0[usize::from(pid >> 6) & 127];
        if on {
            *w |= 1 << (pid & 63);
        } else {
            *w &= !(1 << (pid & 63));
        }
    }
}

/// What the filter makes of a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// The stream goes on.
    Going,
    /// The program has left the carrier: a PAT that is whole without it came after one that
    /// listed it. The viewer's stream ends.
    Gone,
}

/// The packets of one program of a carrier, as the tables on the wire describe it (see the
/// module's documentation).
#[derive(Debug)]
pub struct ProgramFilter {
    program: u16,
    pat: Sections,
    pmt: Sections,
    /// The program's PMT PID, from the last PAT that listed it.
    pmt_pid: Option<u16>,
    /// Its PCR PID and elementary streams, from its last PMT.
    streams: PidSet,
    /// The PIDs whose first packet starting a unit has gone out.
    started: PidSet,
    /// The continuity counter of the PATs it makes.
    pat_cc: u8,
}

impl ProgramFilter {
    /// A filter for `program_number` `program`.
    pub fn new(program: u16) -> Self {
        ProgramFilter {
            program,
            pat: Sections::default(),
            pmt: Sections::default(),
            pmt_pid: None,
            streams: PidSet::EMPTY,
            started: PidSet::EMPTY,
            pat_cc: 0,
        }
    }

    /// The program it keeps.
    pub fn program(&self) -> u16 {
        self.program
    }

    /// Takes one packet of the carrier, in the carrier's order; `out` gets what goes to the
    /// viewer (this packet, a PAT made for the program, or nothing).
    pub fn feed(&mut self, p: &[u8; PACKET_LEN], out: &mut impl FnMut(&[u8; PACKET_LEN])) -> Fate {
        let Some((pid, pusi, payload)) = parse(p) else {
            return Fate::Going;
        };
        if pid == 0 {
            let mut said = None;
            let program = self.program;
            self.pat.push(pusi, payload, &mut |s| {
                if let Some(x) = pat_says(s, program) {
                    said = Some(x);
                }
            });
            return match said {
                Some(PatSays {
                    tsid,
                    version,
                    pmt: Some(pmt),
                    ..
                }) => {
                    if self.pmt_pid != Some(pmt) {
                        // (a new PMT PID: its streams are not known until its PMT comes)
                        self.pmt_pid = Some(pmt);
                        self.streams = PidSet::EMPTY;
                        self.started = PidSet::EMPTY;
                        self.pmt.reset();
                    }
                    out(&self.single_pat(tsid, version, pmt));
                    Fate::Going
                }
                Some(PatSays {
                    pmt: None,
                    alone: true,
                    ..
                }) if self.pmt_pid.is_some() => Fate::Gone,
                _ => Fate::Going,
            };
        }
        let Some(pmt_pid) = self.pmt_pid else {
            return Fate::Going;
        };
        let kept = pid == pmt_pid || pid == PSIP_BASE_PID || self.streams.has(pid);
        if !kept {
            return Fate::Going;
        }
        // Each PID begins at a unit's start, and nothing of it goes before: a packet with no
        // payload (a PCR alone) carries the continuity_counter of the last payload packet of
        // its PID (the counter does not move without payload, H.222.0 §2.4.3.3), which before
        // the PID's first unit is a packet left out, so the viewer's first payload packet would
        // follow it with a jump. From the first unit on, the counters the viewer sees are the
        // cable's, continuous. (A discontinuity_indicator instead would announce a new time
        // base on a PCR PID, §2.4.3.5. The player takes no time from the PCR; the first PCR
        // comes with or after the PID's first unit, at most one PES later.)
        if !self.started.has(pid) {
            if !pusi || payload.is_empty() {
                return Fate::Going;
            }
            self.started.set(pid, true);
        }
        out(p);
        if pid == pmt_pid {
            let mut said = None;
            let program = self.program;
            self.pmt.push(pusi, payload, &mut |s| {
                if let Some(x) = pmt_says(s, program) {
                    said = Some(x);
                }
            });
            if let Some(m) = said {
                let mut streams = PidSet::EMPTY;
                for &pid in &m.pids[..m.n] {
                    streams.set(pid, true);
                }
                // (a stream the PMT no longer lists begins again at a unit's start if it
                // comes back; the PMT PID and PSIP go on)
                let mut keep = streams;
                keep.set(pmt_pid, true);
                keep.set(PSIP_BASE_PID, true);
                for (s, k) in self.started.0.iter_mut().zip(keep.0) {
                    *s &= k;
                }
                self.streams = streams;
            }
        }
        Fate::Going
    }

    /// A PAT that lists the program alone (H.222.0 §2.4.4.3), in one packet.
    fn single_pat(&mut self, tsid: u16, version: u8, pmt: u16) -> [u8; PACKET_LEN] {
        let mut p = [0xFF; PACKET_LEN];
        p[..5].copy_from_slice(&[0x47, 0x40, 0x00, 0x10 | self.pat_cc, 0x00]);
        self.pat_cc = (self.pat_cc + 1) & 0x0F;
        let [t0, t1] = tsid.to_be_bytes();
        let [n0, n1] = self.program.to_be_bytes();
        let [m0, m1] = (0xE000 | pmt).to_be_bytes();
        // (section_length 13: 5 bytes of header after it, one program, the CRC)
        let s = [
            0x00,
            0xB0,
            13,
            t0,
            t1,
            0xC1 | (version << 1),
            0,
            0,
            n0,
            n1,
            m0,
            m1,
        ];
        p[5..17].copy_from_slice(&s);
        p[17..21].copy_from_slice(&tb_ts::crc32_mpeg2(&s).to_be_bytes());
        p
    }
}

/// One stream being watched, on the mux thread: its filter and its ring's producing half.
#[derive(Debug)]
pub struct Viewer {
    /// (boxed: its section buffers are a few KiB, and a viewer is moved through a channel)
    filter: Box<ProgramFilter>,
    out: Producer,
    gone: bool,
}

impl Viewer {
    /// A viewer of `program` with a ring of `ring_packets` packets, and the ring's consuming
    /// half for the viewer's thread. Allocates the ring here.
    pub fn new(program: u16, ring_packets: usize) -> (Viewer, Consumer) {
        let (out, c) = ring(ring_packets);
        (
            Viewer {
                filter: Box::new(ProgramFilter::new(program)),
                out,
                gone: false,
            },
            c,
        )
    }

    fn feed(&mut self, p: &[u8; PACKET_LEN]) {
        if self.gone {
            return;
        }
        let out = &mut self.out;
        if self.filter.feed(p, &mut |q| {
            out.push(q);
        }) == Fate::Gone
        {
            self.gone = true;
        }
    }
}

/// The most viewers a port takes in one [`Port::poll`] (the rest wait in the channel).
const JOINS_PER_POLL: usize = 8;

/// A carrier's tap, on its mux thread: the viewers of its programs.
#[derive(Debug)]
pub struct Port {
    rx: Receiver<Viewer>,
    viewers: Vec<Viewer>,
}

/// Where a viewer joins a carrier's [`Port`]: on any thread.
#[derive(Debug, Clone)]
pub struct Joiner(SyncSender<Viewer>);

/// Why a viewer could not join.
#[derive(Debug)]
pub enum JoinError {
    /// The port has viewers waiting to be taken: try again.
    Busy(Viewer),
    /// The carrier's mux thread is gone.
    Gone(Viewer),
}

/// A port and its joiner. Up to `waiting` viewers may wait to join between two polls.
pub fn port(waiting: usize) -> (Joiner, Port) {
    let (tx, rx) = sync_channel(waiting.max(1));
    (
        Joiner(tx),
        Port {
            rx,
            viewers: Vec::new(),
        },
    )
}

impl Joiner {
    /// Hands `v` to the port's mux thread, without waiting.
    pub fn join(&self, v: Viewer) -> Result<(), JoinError> {
        self.0.try_send(v).map_err(|e| match e {
            TrySendError::Full(v) => JoinError::Busy(v),
            TrySendError::Disconnected(v) => JoinError::Gone(v),
        })
    }
}

impl Port {
    /// Takes the viewers that joined, lets go of those that ended (their program left the
    /// carrier, or their reader is gone); whether any viewer is left. Once per pump, not per
    /// packet. Never waits.
    pub fn poll(&mut self) -> bool {
        for _ in 0..JOINS_PER_POLL {
            match self.rx.try_recv() {
                Ok(v) => self.viewers.push(v),
                Err(_) => break,
            }
        }
        self.viewers.retain(|v| !v.gone && !v.out.abandoned());
        !self.viewers.is_empty()
    }

    /// Shows one packet of the carrier to every viewer. Never waits, never allocates.
    pub fn feed(&mut self, p: &[u8; PACKET_LEN]) {
        for v in &mut self.viewers {
            v.feed(p);
        }
    }

    /// Viewers now.
    pub fn viewers(&self) -> usize {
        self.viewers.len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;

    /// A packet of `pid` with `payload` (stuffed with 0xFF), `pusi` and continuity `cc`.
    pub(crate) fn packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> [u8; PACKET_LEN] {
        let mut p = [0xFF; PACKET_LEN];
        let [a, b] = pid.to_be_bytes();
        p[0] = 0x47;
        p[1] = a | if pusi { 0x40 } else { 0 };
        p[2] = b;
        p[3] = 0x10 | (cc & 0x0F);
        p[4..4 + payload.len()].copy_from_slice(payload);
        p
    }

    /// A section with syntax: `table_id`, `ext` (tsid or program_number), version, body; CRC.
    fn section(table_id: u8, ext: u16, version: u8, last: u8, body: &[u8]) -> Vec<u8> {
        let len = 5 + body.len() + 4;
        let mut s = vec![
            table_id,
            0xB0 | ((len >> 8) as u8),
            len as u8,
            (ext >> 8) as u8,
            ext as u8,
            0xC1 | (version << 1),
            0,
            last,
        ];
        s.extend_from_slice(body);
        let crc = tb_ts::crc32_mpeg2(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        s
    }

    fn pat(tsid: u16, version: u8, programs: &[(u16, u16)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (n, pid) in programs {
            body.extend_from_slice(&n.to_be_bytes());
            body.extend_from_slice(&(0xE000 | pid).to_be_bytes());
        }
        section(0x00, tsid, version, 0, &body)
    }

    fn pmt(program: u16, version: u8, pcr: u16, streams: &[(u8, u16)]) -> Vec<u8> {
        let mut body = (0xE000 | pcr).to_be_bytes().to_vec();
        body.extend_from_slice(&[0xF0, 0x00]);
        for (t, pid) in streams {
            body.push(*t);
            body.extend_from_slice(&(0xE000 | pid).to_be_bytes());
            body.extend_from_slice(&[0xF0, 0x00]);
        }
        section(0x02, program, version, 0, &body)
    }

    /// A section in one packet (pointer_field 0).
    fn psi(pid: u16, cc: u8, s: &[u8]) -> [u8; PACKET_LEN] {
        let mut payload = vec![0];
        payload.extend_from_slice(s);
        packet(pid, true, cc, &payload)
    }

    fn run(f: &mut ProgramFilter, packets: &[[u8; PACKET_LEN]]) -> (Vec<[u8; PACKET_LEN]>, Fate) {
        let mut out = Vec::new();
        let mut fate = Fate::Going;
        for p in packets {
            fate = f.feed(p, &mut |q| out.push(*q));
            if fate == Fate::Gone {
                break;
            }
        }
        (out, fate)
    }

    fn pid(p: &[u8; PACKET_LEN]) -> u16 {
        u16::from_be_bytes([p[1] & 0x1F, p[2]])
    }

    /// A carrier of two programs: 1 (PMT 0x30, video 0x31, audio 0x34) and 2 (PMT 0x40,
    /// video 0x41, audio 0x44), with PSIP and nulls.
    fn carrier() -> Vec<[u8; PACKET_LEN]> {
        let pat = pat(0x0101, 3, &[(1, 0x30), (2, 0x40)]);
        vec![
            packet(0x31, false, 0, &[1, 2, 3]), // before any PAT: not kept
            psi(0x00, 0, &pat),
            packet(0x31, true, 1, &[0, 0, 1, 0xE0]), // before its PMT: not kept
            psi(0x30, 0, &pmt(1, 5, 0x31, &[(0x02, 0x31), (0x81, 0x34)])),
            psi(0x40, 0, &pmt(2, 5, 0x41, &[(0x02, 0x41), (0x81, 0x44)])),
            packet(0x31, false, 2, &[9]), // the middle of a PES: not kept yet
            packet(0x31, true, 3, &[0, 0, 1, 0xE0]),
            packet(0x41, true, 0, &[0, 0, 1, 0xE0]),
            packet(0x34, true, 0, &[0, 0, 1, 0xBD]),
            packet(0x44, true, 0, &[0, 0, 1, 0xBD]),
            packet(0x1FFB, true, 0, &[0, 0xC7]),
            packet(0x1FFF, false, 0, &[]),
            packet(0x31, false, 4, &[7]),
        ]
    }

    /// The program's PAT, PMT, streams and PSIP, from a unit's start, byte for byte; the other
    /// program's PMT and streams, nulls and the packets before the tables say, left out.
    #[test]
    fn keeps_the_program_and_nothing_else() {
        let c = carrier();
        let (out, fate) = run(&mut ProgramFilter::new(1), &c);
        assert_eq!(fate, Fate::Going);
        assert_eq!(
            out.iter().map(pid).collect::<Vec<_>>(),
            [0x00, 0x30, 0x31, 0x34, 0x1FFB, 0x31]
        );
        // byte for byte, but the PAT
        assert_eq!(out[1], c[3]);
        assert_eq!(out[2], c[6]);
        assert_eq!(out[3], c[8]);
        assert_eq!(out[5], c[12]);
        // the PAT: program 1 alone, the carrier's tsid and version, a CRC that holds
        let p = &out[0];
        assert_eq!(p[4], 0, "pointer_field");
        let len = 3 + usize::from(u16::from_be_bytes([p[6], p[7]]) & 0x0FFF);
        let s = &p[5..5 + len];
        assert_eq!(tb_ts::crc32_mpeg2(s), 0);
        assert_eq!(s, pat(0x0101, 3, &[(1, 0x30)]).as_slice());
        // program 2 alike
        let (out, _) = run(&mut ProgramFilter::new(2), &c);
        assert_eq!(
            out.iter().map(pid).collect::<Vec<_>>(),
            [0x00, 0x40, 0x41, 0x44, 0x1FFB]
        );
        // a program the carrier does not have: nothing
        let (out, _) = run(&mut ProgramFilter::new(9), &c);
        assert!(out.is_empty());
    }

    /// The made PATs have their own continuity counter, one step each.
    #[test]
    fn its_pats_count_on() {
        let pat = pat(0x0101, 0, &[(1, 0x30)]);
        let packets: Vec<_> = (0..20).map(|k| psi(0, (k * 3) as u8 & 15, &pat)).collect();
        let (out, _) = run(&mut ProgramFilter::new(1), &packets);
        assert_eq!(out.len(), 20);
        for (k, p) in out.iter().enumerate() {
            assert_eq!(p[3] & 0x0F, k as u8 & 0x0F);
        }
    }

    /// A PMT that changes its streams, and a PAT that moves the PMT: followed at the packet.
    #[test]
    fn follows_the_tables_as_they_change() {
        let mut f = ProgramFilter::new(1);
        let pat_a = pat(1, 0, &[(1, 0x30)]);
        let pat_b = pat(1, 1, &[(1, 0x50)]);
        let (out, _) = run(
            &mut f,
            &[
                psi(0, 0, &pat_a),
                psi(0x30, 0, &pmt(1, 0, 0x31, &[(0x02, 0x31), (0x81, 0x34)])),
                packet(0x34, true, 0, &[1]),
                // the audio moves to 0x35
                psi(0x30, 1, &pmt(1, 1, 0x31, &[(0x02, 0x31), (0x81, 0x35)])),
                packet(0x34, true, 1, &[2]),
                packet(0x35, true, 0, &[3]),
                // the PMT moves to 0x50; the old PMT PID and streams stop at once
                psi(0, 1, &pat_b),
                psi(0x30, 2, &pmt(1, 1, 0x31, &[(0x02, 0x31)])),
                packet(0x35, true, 1, &[4]),
                psi(0x50, 0, &pmt(1, 2, 0x51, &[(0x02, 0x51)])),
                packet(0x51, true, 0, &[5]),
            ],
        );
        assert_eq!(
            out.iter().map(pid).collect::<Vec<_>>(),
            [0x00, 0x30, 0x34, 0x30, 0x35, 0x00, 0x50, 0x51]
        );
    }

    /// A whole PAT without the program, after one with it: the program has left the carrier.
    /// Before it was ever seen (a program a reload is adding), nothing ends.
    #[test]
    fn a_program_that_leaves_ends_the_stream() {
        let with = pat(1, 0, &[(1, 0x30)]);
        let without = pat(1, 1, &[(2, 0x40)]);
        let (_, fate) = run(&mut ProgramFilter::new(1), &[psi(0, 0, &without)]);
        assert_eq!(fate, Fate::Going);
        let (out, fate) = run(
            &mut ProgramFilter::new(1),
            &[psi(0, 0, &without), psi(0, 1, &with), psi(0, 2, &without)],
        );
        assert_eq!((out.len(), fate), (1, Fate::Gone));
    }

    /// A section split over packets (a pointer_field that ends one and starts the next) is
    /// reassembled; one whose CRC fails is not followed.
    #[test]
    fn sections_across_packets_and_bad_crcs() {
        let mut f = ProgramFilter::new(1);
        let pat = pat(1, 0, &[(1, 0x30)]);
        let mut pm = pmt(1, 0, 0x31, &[(0x02, 0x31)]);
        // the PMT's first 10 bytes in one packet, the rest at the start of the next
        // (the payload ends with the packet: an adaptation field stuffs the rest)
        let mut first = [0xFF; PACKET_LEN];
        first[..6].copy_from_slice(&[0x47, 0x40, 0x30, 0x30, 172, 0x00]);
        first[177] = 0;
        first[178..].copy_from_slice(&pm[..10]);
        let mut second = vec![(pm.len() - 10) as u8];
        second.extend_from_slice(&pm[10..]);
        let second = packet(0x30, true, 1, &second);
        let (out, _) = run(
            &mut f,
            &[psi(0, 0, &pat), first, second, packet(0x31, true, 0, &[1])],
        );
        assert_eq!(out.len(), 4, "the PAT, both PMT packets, the video");
        // a corrupted PMT of the program is not followed
        let n = pm.len();
        pm[n - 1] ^= 1;
        let mut g = ProgramFilter::new(1);
        let (out, _) = run(
            &mut g,
            &[
                psi(0, 0, &pat),
                psi(0x30, 0, &pm),
                packet(0x31, true, 0, &[1]),
            ],
        );
        assert_eq!(out.iter().map(pid).collect::<Vec<_>>(), [0x00, 0x30]);
    }

    /// A PCR alone (no payload) on a kept PID waits for the PID's first unit: before it, it is
    /// left out; after it, it goes as it comes.
    #[test]
    fn a_pcr_alone_goes_once_its_pid_has_begun() {
        // (adaptation field only: adaptation_field_control 2, a PCR flag)
        let mut p = [0xFF; PACKET_LEN];
        p[..6].copy_from_slice(&[0x47, 0x00, 0x31, 0x20, 183, 0x10]);
        let (out, _) = run(
            &mut ProgramFilter::new(1),
            &[
                psi(0, 0, &pat(1, 0, &[(1, 0x30)])),
                psi(0x30, 0, &pmt(1, 0, 0x31, &[(0x02, 0x31)])),
                p,
                packet(0x31, true, 1, &[0, 0, 1, 0xE0]),
                p,
            ],
        );
        assert_eq!(out.len(), 4);
        assert_eq!(out[2][1] & 0x40, 0x40, "the unit first");
        assert_eq!(out[3], p);
    }

    /// Found 2026-12-06 (`tb-ts-verify --partial` on a viewer stream of the server: CC-ERROR
    /// at packet 10, "continuity_counter 9 after 13"). H.222.0 §2.4.3.3: continuity_counter
    /// does not move in a packet without payload, so a PCR alone carries the counter of the
    /// last payload packet of its PID. Sent before the PID's first unit, it carries the
    /// counter of a packet the filter left out, and the viewer's first payload packet on the
    /// PID follows it with a jump, with no discontinuity_indicator: a continuity error at the
    /// start of the stream, which a player counts. The packets out of the filter, per PID,
    /// must be continuous from the first one on.
    #[test]
    fn a_pcr_alone_before_the_first_unit_keeps_the_continuity() {
        let mut pcr_alone = [0xFF; PACKET_LEN];
        // adaptation field only, a PCR flag; the counter of the payload packet before it (3)
        pcr_alone[..6].copy_from_slice(&[0x47, 0x00, 0x31, 0x23, 183, 0x10]);
        let (out, _) = run(
            &mut ProgramFilter::new(1),
            &[
                psi(0, 0, &pat(1, 0, &[(1, 0x30)])),
                psi(0x30, 0, &pmt(1, 0, 0x31, &[(0x02, 0x31)])),
                packet(0x31, false, 3, &[1, 2, 3]), // the middle of a PES: left out
                pcr_alone,
                packet(0x31, false, 4, &[4, 5, 6]), // still the middle: left out
                packet(0x31, true, 5, &[0, 0, 1, 0xE0]),
                packet(0x31, false, 6, &[7]),
            ],
        );
        // H.222.0 §2.4.3.3: a payload packet's counter is one more than the previous packet's
        // of the PID; a packet without payload repeats it.
        let mut last: Option<u8> = None;
        for p in out.iter().filter(|p| pid(p) == 0x31) {
            let cc = p[3] & 0x0F;
            let payload = p[3] & 0x10 != 0;
            if let Some(l) = last {
                let want = if payload { (l + 1) & 0x0F } else { l };
                assert_eq!(cc, want, "counter {cc} after {l}");
            }
            last = Some(cc);
        }
    }

    /// Finding (2026-12-06, `tb-ts-verify --partial` on a viewer stream of a two-program
    /// carrier: VCT-PROGRAM). The PSIP base PID goes out byte for byte, so the viewer's VCT
    /// still names the carrier's other programs as channels of this transport stream (its
    /// channel_TSID), while the viewer's PAT lists one program. A/65 §6.3.1, program_number:
    /// "For inactive channels (those not currently present in the Transport Stream),
    /// program_number shall be set to zero." Every channel of the viewer's VCT with the
    /// stream's TSID names a program of its PAT, or 0. (The MGT likewise lists the carrier's
    /// EIT and ETT PIDs, which the viewer's stream does not carry; A/65 §6.2.)
    #[test]
    #[ignore = "finding: the viewer's VCT names programs its stream does not carry (A/65 §6.3.1)"]
    fn the_vct_names_only_the_programs_the_stream_carries() {
        let tsid: u16 = 0x0101;
        let channel = |major: u16, minor: u16, program: u16| {
            let mut c = Vec::new();
            for ch in "TEST\0\0\0".encode_utf16() {
                c.extend_from_slice(&ch.to_be_bytes());
            }
            let n = (0xF << 20) | (u32::from(major) << 10) | u32::from(minor);
            c.extend_from_slice(&n.to_be_bytes()[1..]);
            c.push(0x05); // modulation_mode: 256-QAM
            c.extend_from_slice(&0u32.to_be_bytes()); // carrier_frequency
            c.extend_from_slice(&tsid.to_be_bytes()); // channel_TSID
            c.extend_from_slice(&program.to_be_bytes());
            c.extend_from_slice(&[0x0D, 0xC2]); // ETM_location 0, ..., service_type 0x02
            c.extend_from_slice(&program.to_be_bytes()); // source_id
            c.extend_from_slice(&[0xFC, 0x00]); // descriptors_length 0
            c
        };
        let mut body = vec![0x00, 2]; // protocol_version, num_channels_in_section
        body.extend(channel(20, 1, 1));
        body.extend(channel(20, 2, 2));
        body.extend_from_slice(&[0xFC, 0x00]); // additional_descriptors_length 0
        let cvct = section(0xC9, tsid, 0, 0, &body);
        let (out, _) = run(
            &mut ProgramFilter::new(1),
            &[
                psi(0, 0, &pat(tsid, 0, &[(1, 0x30), (2, 0x40)])),
                psi(0x30, 0, &pmt(1, 0, 0x31, &[(0x02, 0x31)])),
                psi(0x40, 0, &pmt(2, 0, 0x41, &[(0x02, 0x41)])),
                psi(0x1FFB, 0, &cvct),
            ],
        );
        // the viewer's PAT: its programs
        let p = &out[0];
        let len = 3 + usize::from(u16::from_be_bytes([p[6], p[7]]) & 0x0FFF);
        let pat_programs: Vec<u16> = p[5 + 8..5 + len - 4]
            .chunks(4)
            .map(|e| u16::from_be_bytes([e[0], e[1]]))
            .collect();
        assert_eq!(pat_programs, [1]);
        // the viewer's VCT: each channel of this TSID names one of them, or 0
        let v = out.iter().find(|p| pid(p) == 0x1FFB).expect("the VCT");
        let s = &v[5..];
        assert_eq!(s[0], 0xC9);
        for k in 0..usize::from(s[9]) {
            let c = &s[10 + 32 * k..10 + 32 * (k + 1)];
            let channel_tsid = u16::from_be_bytes([c[22], c[23]]);
            let program = u16::from_be_bytes([c[24], c[25]]);
            if channel_tsid == tsid {
                assert!(
                    program == 0 || pat_programs.contains(&program),
                    "channel {k} names program {program}, which the stream does not carry"
                );
            }
        }
    }

    /// The ring: what is pushed comes out in order and whole; when full, a push is refused
    /// and counted, and what was in it is not touched.
    #[test]
    fn the_ring_drops_and_counts_when_full() {
        let (mut p, mut c) = ring(4);
        for k in 0..10u8 {
            p.push(&[k; PACKET_LEN]);
        }
        assert_eq!(c.dropped(), 6);
        let mut out = Vec::new();
        assert_eq!(c.pop(&mut out, 100), 4);
        assert_eq!(out.len(), 4 * PACKET_LEN);
        for (k, chunk) in out.chunks(PACKET_LEN).enumerate() {
            assert!(chunk.iter().all(|&b| b == k as u8));
        }
        // room again
        assert!(p.push(&[42; PACKET_LEN]));
        assert!(!c.ended());
        drop(p);
        assert!(!c.ended(), "a packet waits");
        out.clear();
        assert_eq!(c.pop(&mut out, 1), 1);
        assert!(c.ended());
    }

    /// The producer never waits for the consumer: a viewer that never reads while a million
    /// packets are pushed costs the pusher a count each. The bound on the time is loose (a
    /// debug build on a busy machine); what it pins is that nothing in a push waits on the
    /// reader (a push that waited would never return here).
    #[test]
    fn a_reader_that_never_reads_never_blocks_the_pusher() {
        let (mut p, c) = ring(64);
        let t = std::time::Instant::now();
        let n = 1_000_000u64;
        let packet = [0x47; PACKET_LEN];
        for _ in 0..n {
            p.push(&packet);
        }
        assert_eq!(c.dropped(), n - 64);
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            t.elapsed()
        );
        // a reader gone: the producer says so
        drop(c);
        assert!(p.abandoned());
    }

    /// Producer and consumer on two threads: every packet arrives whole and in order, or is
    /// counted dropped; none is torn or seen twice.
    #[test]
    fn the_ring_across_threads() {
        let (mut p, mut c) = ring(256);
        let n = 200_000u32;
        let h = std::thread::spawn(move || {
            for k in 0..n {
                let mut q = [0u8; PACKET_LEN];
                for chunk in q.chunks_mut(4) {
                    let b = k.to_be_bytes();
                    chunk.copy_from_slice(&b[..chunk.len()]);
                }
                p.push(&q);
            }
        });
        let mut got = 0u64;
        let mut last: Option<u32> = None;
        let mut out = Vec::new();
        while !c.ended() {
            out.clear();
            if c.pop(&mut out, 64) == 0 {
                std::thread::yield_now();
                continue;
            }
            for q in out.chunks(PACKET_LEN) {
                let k = u32::from_be_bytes([q[0], q[1], q[2], q[3]]);
                for chunk in q.chunks(4) {
                    assert_eq!(chunk, &k.to_be_bytes()[..chunk.len()], "torn packet");
                }
                assert!(last.is_none_or(|l| k > l), "out of order");
                last = Some(k);
                got += 1;
            }
        }
        h.join().unwrap();
        assert_eq!(got + c.dropped(), u64::from(n));
    }

    /// A port: viewers join and leave between pumps; each gets its own program.
    #[test]
    fn a_port_serves_each_viewer_its_program() {
        let (j, mut port) = port(4);
        assert!(!port.poll());
        let (v1, mut c1) = Viewer::new(1, 64);
        let (v2, mut c2) = Viewer::new(2, 64);
        j.join(v1).unwrap();
        j.join(v2).unwrap();
        assert!(port.poll());
        for p in carrier() {
            port.feed(&p);
        }
        let pids = |c: &mut Consumer| {
            let mut out = Vec::new();
            c.pop(&mut out, 100);
            out.chunks(PACKET_LEN)
                .map(|q| u16::from_be_bytes([q[1] & 0x1F, q[2]]))
                .collect::<Vec<_>>()
        };
        assert_eq!(pids(&mut c1), [0x00, 0x30, 0x31, 0x34, 0x1FFB, 0x31]);
        assert_eq!(pids(&mut c2), [0x00, 0x40, 0x41, 0x44, 0x1FFB]);
        drop(c1);
        assert!(port.poll());
        assert_eq!(port.viewers(), 1);
        drop(port);
        assert!(c2.ended(), "the carrier's end ends the stream");
        let (v3, _c3) = Viewer::new(1, 4);
        assert!(matches!(j.join(v3), Err(JoinError::Gone(_))));
    }
}
