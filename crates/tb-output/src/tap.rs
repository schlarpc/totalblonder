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
//! the elementary streams, and PSIP made from the carrier's to describe the viewer's stream
//! alone (`Psip`: the MGT, the VCT cut to the viewed channel, the STT, the RRT, and EIT-0 to
//! EIT-3 of the viewed channel). Everything else (other programs, nulls, the other EITs, the
//! ETTs) is left out. Each kept PID's packets begin at a packet that starts a section or a PES
//! packet (`payload_unit_start_indicator`), and nothing of a PID goes before it (a PCR alone
//! would carry the continuity counter of a packet left out, H.222.0 §2.4.3.3). Every packet of
//! the PMT PID, the PCR PID and the elementary streams goes out byte for byte as it was made
//! for the cable; the PAT and the PSIP go in packets of the tap's own.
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

/// A section in the making, of at most `N` bytes: 1024 for PSI (H.222.0 §2.4.4.10), 4096 for
/// PSIP (A/65 §6: section_length at most 4093).
#[derive(Debug)]
struct Sections<const N: usize = 1024> {
    buf: [u8; N],
    len: usize,
    active: bool,
}

impl<const N: usize> Default for Sections<N> {
    fn default() -> Self {
        Sections {
            buf: [0; N],
            len: 0,
            active: false,
        }
    }
}

impl<const N: usize> Sections<N> {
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
                if sl > N - 3 {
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
    /// The carrier's transport_stream_id, from its PAT.
    tsid: Option<u16>,
    /// The PSIP the viewer gets, made from the carrier's.
    psip: Psip,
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
            tsid: None,
            psip: Psip::default(),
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
                    self.tsid = Some(tsid);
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
        if pid == PSIP_BASE_PID {
            self.psip.base(pusi, payload, self.program, self.tsid, out);
            return Fate::Going;
        }
        if let Some(k) = self.psip.eit_index(pid) {
            self.psip.eit(k, pusi, payload, out);
            return Fate::Going;
        }
        let kept = pid == pmt_pid || self.streams.has(pid);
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
                // comes back; the PMT PID goes on)
                let mut keep = streams;
                keep.set(pmt_pid, true);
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

/// The EIT-k the viewer gets: EIT-0 to EIT-3, of the viewed channel alone (12 hours of its
/// guide; the first four EITs are A/65's minimum for a terrestrial transport stream, §5.1
/// Requirement 4, and with them the MGT lists at least the 2 tables A/65 §6.2 asks on cable).
const EITS: usize = 4;

/// The most bytes of a PSIP section (A/65 §6: section_length at most 4093).
const PSIP_SECTION: usize = 4096;

/// What the viewer has been given of one EIT-k of its channel: the version, and the sections
/// of it seen, to know the table whole and its size (the MGT's number_bytes, A/65 §6.2).
#[derive(Debug, Clone, Copy, Default)]
struct EitTally {
    version: Option<u8>,
    last: u8,
    seen: [u64; 4],
    bytes: u32,
}

impl EitTally {
    fn whole(&self, version: u8) -> bool {
        self.version == Some(version)
            && (0..=self.last).all(|n| self.seen[usize::from(n >> 6)] & (1 << (n & 63)) != 0)
    }
}

/// The viewer's PSIP (A/65), made from the carrier's so that it describes the viewer's stream
/// alone. The carrier's describes every channel of the carrier, and A/65 asks of a transport
/// stream's PSIP that it describe that stream: the VCT "at a minimum" the programs embedded in
/// it (§1.1.1, §1.1.2), a channel "not currently present in the Transport Stream" with
/// program_number 0 (§6.3.1), and the MGT the PSIP tables included in it (§1.1.2, §6.2).
///
/// - **VCT** (current, TVCT or CVCT): the viewed program's channel alone (program_number the
///   program, channel_TSID the stream's), in one section, with ETM_location 00 (no ETT goes to
///   the viewer, A/65 Table 6.6). Its version_number is the carrier's VCT's.
/// - **EIT-0 to EIT-3**: the viewed channel's instances (source_id) alone, on their PIDs, with
///   each event's ETM_location 00 (Table 6.12). Version and sections as the carrier's.
/// - **MGT**: the carrier's entries on 0x1FFB (VCT, RRT) and EIT-0 to EIT-3, with number_bytes
///   of what the viewer gets; next VCTs, the other EITs, the ETTs and tables on other PIDs
///   left out. Its version_number is the carrier's MGT's. It goes only once the viewer has the
///   VCT and every section of each listed EIT at the version the MGT lists; before that, the
///   carrier's MGT is held (not sent).
/// - **STT, RRT** and any other section on 0x1FFB: as they are.
/// - Not sent: next VCTs (current_next_indicator 0), the ETTs, EIT-4 and later.
///
/// Versions: each made table takes its source's version_number, so it takes a new one when
/// its source does (A/65 §6.2, §6.3.1, §6.5: a change of content takes a new version) and not
/// otherwise. A source changed in a part the viewer does not get gives the viewer the same
/// table with a new version: legal, a needless reload for the receiver. The MGT's content
/// depends on the VCT's and EITs' sizes, which change only with their versions, which the
/// carrier's MGT then lists anew under a new version of its own; holding it until the viewer
/// has the tables at those versions keeps one MGT version to one content.
///
/// The sections are sent again in packets of the viewer's own, each section from the start of
/// a packet (pointer_field 0, so the MGT starts a packet, A/65 §6.2), stuffed with 0xFF, with
/// continuity counters of the tap's own on 0x1FFB and on each EIT PID.
///
/// Its buffers are made with the filter (on the viewer's thread); on the mux thread it copies
/// the payload of 0x1FFB and EIT-0..3 packets, a few dozen a second, and makes a table (one
/// CRC over at most 4 KiB) when a VCT, MGT or EIT section of the viewed channel is complete.
#[derive(Debug)]
struct Psip {
    base: Sections<PSIP_SECTION>,
    eit_in: [Sections<PSIP_SECTION>; EITS],
    /// The EIT-k PIDs, from the carrier's MGT.
    eit_pid: [Option<u16>; EITS],
    /// The EIT-k PIDs of the last MGT the viewer was sent: an EIT goes only on a PID the
    /// viewer's MGT has named (before, nothing in its stream references the PID).
    listed: [Option<u16>; EITS],
    eit: [EitTally; EITS],
    cc_base: u8,
    cc_eit: [u8; EITS],
    /// The viewed channel's source_id, from the carrier's VCT.
    source: Option<u16>,
    /// The VCT the viewer has: table_type (A/65 Table 6.3), version, size.
    vct: Option<(u16, u8, u32)>,
    /// A table being made.
    work: [u8; PSIP_SECTION],
}

impl Default for Psip {
    fn default() -> Self {
        Psip {
            base: Sections::default(),
            eit_in: std::array::from_fn(|_| Sections::default()),
            eit_pid: [None; EITS],
            listed: [None; EITS],
            eit: [EitTally::default(); EITS],
            cc_base: 0,
            cc_eit: [0; EITS],
            source: None,
            vct: None,
            work: [0; PSIP_SECTION],
        }
    }
}

/// A whole PSIP section in force (section syntax, CRC, current_next_indicator 1): its length.
fn whole_psip(s: &[u8]) -> Option<usize> {
    if s.len() < 13 || s[1] & 0x80 == 0 {
        return None;
    }
    let len = 3 + usize::from(u16::from_be_bytes([s[1], s[2]]) & 0x0FFF);
    (len == s.len() && tb_ts::crc32_mpeg2(s) == 0 && s[5] & 1 == 1).then_some(len)
}

/// Sends section `s` on `pid` in packets of its own: pointer_field 0 in the first, 0xFF after
/// the section's end; `cc` counts on.
fn send_section(pid: u16, cc: &mut u8, s: &[u8], out: &mut impl FnMut(&[u8; PACKET_LEN])) {
    let [a, b] = pid.to_be_bytes();
    let mut rest = s;
    let mut first = true;
    loop {
        let mut p = [0xFF; PACKET_LEN];
        p[0] = 0x47;
        p[1] = a | if first { 0x40 } else { 0 };
        p[2] = b;
        p[3] = 0x10 | *cc;
        *cc = (*cc + 1) & 0x0F;
        let mut at = 4;
        if first {
            p[4] = 0;
            at = 5;
        }
        let take = rest.len().min(PACKET_LEN - at);
        p[at..at + take].copy_from_slice(&rest[..take]);
        rest = &rest[take..];
        out(&p);
        first = false;
        if rest.is_empty() {
            return;
        }
    }
}

/// Sets section_length from `len` (the whole section with its CRC) and writes the CRC.
fn seal(s: &mut [u8]) {
    let len = s.len();
    let [h, l] = ((len - 3) as u16).to_be_bytes();
    s[1] = (s[1] & 0xF0) | (h & 0x0F);
    s[2] = l;
    let crc = tb_ts::crc32_mpeg2(&s[..len - 4]);
    s[len - 4..].copy_from_slice(&crc.to_be_bytes());
}

impl Psip {
    fn eit_index(&self, pid: u16) -> Option<usize> {
        self.eit_pid.iter().position(|&p| p == Some(pid))
    }

    /// A packet of 0x1FFB.
    fn base(
        &mut self,
        pusi: bool,
        payload: &[u8],
        program: u16,
        tsid: Option<u16>,
        out: &mut impl FnMut(&[u8; PACKET_LEN]),
    ) {
        let Psip {
            base,
            eit_in,
            eit_pid,
            listed,
            eit,
            cc_base,
            source,
            vct,
            work,
            ..
        } = self;
        base.push(pusi, payload, &mut |s| match s[0] {
            0xC7 => {
                if whole_psip(s).is_some() && mgt(s, eit_in, eit_pid, eit, *vct, work, cc_base, out)
                {
                    *listed = *eit_pid;
                }
            }
            0xC8 | 0xC9 => {
                // (a next VCT, current_next_indicator 0, is not sent)
                if whole_psip(s).is_some()
                    && let Some(t) = tsid
                    && let Some(made) = one_channel(s, program, t, work)
                {
                    let ty = if s[0] == 0xC8 { 0x0000 } else { 0x0002 };
                    *source = Some(made.1);
                    *vct = Some((ty, (s[5] >> 1) & 0x1F, made.0 as u32));
                    send_section(PSIP_BASE_PID, cc_base, &work[..made.0], out);
                }
            }
            _ => send_section(PSIP_BASE_PID, cc_base, s, out),
        });
    }

    /// A packet of the EIT-k PID.
    fn eit(
        &mut self,
        k: usize,
        pusi: bool,
        payload: &[u8],
        out: &mut impl FnMut(&[u8; PACKET_LEN]),
    ) {
        let Some(pid) = self.eit_pid[k] else {
            return;
        };
        let named = self.listed[k] == Some(pid);
        let Psip {
            eit_in,
            eit,
            cc_eit,
            source,
            work,
            ..
        } = self;
        let (tally, cc) = (&mut eit[k], &mut cc_eit[k]);
        eit_in[k].push(pusi, payload, &mut |s| {
            let Some(len) = whole_psip(s) else {
                return;
            };
            if s[0] != 0xCB || Some(u16::from_be_bytes([s[3], s[4]])) != *source || len < 14 {
                return;
            }
            let version = (s[5] >> 1) & 0x1F;
            if tally.version != Some(version) {
                *tally = EitTally {
                    version: Some(version),
                    last: s[7],
                    ..EitTally::default()
                };
            }
            let n = s[6];
            let bit = 1u64 << (n & 63);
            if tally.seen[usize::from(n >> 6)] & bit == 0 {
                tally.seen[usize::from(n >> 6)] |= bit;
                tally.bytes += len as u32;
            }
            // each event's ETM_location to 00 (A/65 Table 6.12): no ETT goes to the viewer
            let w = &mut work[..len];
            w.copy_from_slice(s);
            let mut e = 10;
            for _ in 0..w[9] {
                if e + 10 > len - 4 {
                    break;
                }
                w[e + 6] &= !0x30;
                let title = usize::from(w[e + 9]);
                let d = e + 10 + title;
                if d + 2 > len - 4 {
                    break;
                }
                e = d + 2 + usize::from(u16::from_be_bytes([w[d], w[d + 1]]) & 0x0FFF);
            }
            seal(w);
            if named {
                send_section(pid, cc, w, out);
            }
        });
    }
}

/// The VCT section `s` cut to the channel of `program` in transport stream `tsid`, into
/// `work`: (its length, the channel's source_id), or `None` when this section has no such
/// channel. One section (number 0 of 0), the carrier's version; the channel's ETM_location 00.
fn one_channel(s: &[u8], program: u16, tsid: u16, work: &mut [u8]) -> Option<(usize, u16)> {
    let end = s.len() - 4;
    let mut c = 10;
    for _ in 0..s[9] {
        if c + 32 > end {
            return None;
        }
        let d = usize::from(u16::from_be_bytes([s[c + 30], s[c + 31]]) & 0x03FF);
        let next = c + 32 + d;
        if next > end {
            return None;
        }
        let ch_tsid = u16::from_be_bytes([s[c + 22], s[c + 23]]);
        let ch_program = u16::from_be_bytes([s[c + 24], s[c + 25]]);
        if ch_tsid == tsid && ch_program == program {
            // the additional descriptors after the channels
            let mut a = 10;
            for _ in 0..s[9] {
                if a + 32 > end {
                    return None;
                }
                a += 32 + usize::from(u16::from_be_bytes([s[a + 30], s[a + 31]]) & 0x03FF);
            }
            let ad = 2 + usize::from(u16::from_be_bytes([s[a], s[a + 1]]) & 0x03FF);
            let len = 10 + (next - c) + ad + 4;
            if a + ad > end || len > work.len() {
                return None;
            }
            work[..10].copy_from_slice(&s[..10]);
            work[6] = 0;
            work[7] = 0;
            work[9] = 1;
            work[10..10 + next - c].copy_from_slice(&s[c..next]);
            work[10 + 26] &= 0x3F;
            work[10 + next - c..10 + next - c + ad].copy_from_slice(&s[a..a + ad]);
            seal(&mut work[..len]);
            return Some((len, u16::from_be_bytes([s[c + 28], s[c + 29]])));
        }
        c = next;
    }
    None
}

/// The carrier's MGT `s`, as the viewer's (see [`Psip`]): learns the EIT-0..3 PIDs, and sends
/// the made MGT when the viewer has every table it lists at the version it lists: whether it
/// was sent.
#[allow(clippy::too_many_arguments)]
fn mgt(
    s: &[u8],
    eit_in: &mut [Sections<PSIP_SECTION>; EITS],
    eit_pid: &mut [Option<u16>; EITS],
    eit: &mut [EitTally; EITS],
    vct: Option<(u16, u8, u32)>,
    work: &mut [u8; PSIP_SECTION],
    cc: &mut u8,
    out: &mut impl FnMut(&[u8; PACKET_LEN]),
) -> bool {
    let end = s.len() - 4;
    if end < 11 {
        return false;
    }
    // The EIT PIDs first (the EITs come on them whether or not this MGT can go yet).
    let mut pids = [None; EITS];
    let mut e = 11;
    for _ in 0..u16::from_be_bytes([s[9], s[10]]) {
        if e + 11 > end {
            return false;
        }
        let ty = u16::from_be_bytes([s[e], s[e + 1]]);
        if let Some(k) = ty
            .checked_sub(0x0100)
            .map(usize::from)
            .filter(|&k| k < EITS)
        {
            pids[k] = Some(u16::from_be_bytes([s[e + 2], s[e + 3]]) & 0x1FFF);
        }
        e += 11 + usize::from(u16::from_be_bytes([s[e + 9], s[e + 10]]) & 0x0FFF);
    }
    for k in 0..EITS {
        if pids[k] != eit_pid[k] {
            eit_pid[k] = pids[k];
            eit_in[k].reset();
            eit[k] = EitTally::default();
        }
    }
    // The made MGT.
    work[..11].copy_from_slice(&s[..11]);
    work[6] = 0;
    work[7] = 0;
    let mut w = 11;
    let mut n: u16 = 0;
    let mut e = 11;
    for _ in 0..u16::from_be_bytes([s[9], s[10]]) {
        let ty = u16::from_be_bytes([s[e], s[e + 1]]);
        let pid = u16::from_be_bytes([s[e + 2], s[e + 3]]) & 0x1FFF;
        let version = s[e + 4] & 0x1F;
        let next = e + 11 + usize::from(u16::from_be_bytes([s[e + 9], s[e + 10]]) & 0x0FFF);
        if next > end {
            return false;
        }
        let bytes = match ty {
            // the current VCT: the one the viewer has, at this version, or the MGT waits
            0x0000 | 0x0002 => match vct {
                Some((t, v, b)) if t == ty && v == version => Some(b),
                _ => return false,
            },
            // the next VCTs are not sent
            0x0001 | 0x0003 => None,
            // EIT-0..3: the viewer's channel's, whole at this version, or the MGT waits
            0x0100..=0x0103 => {
                let t = &eit[usize::from(ty - 0x0100)];
                if !t.whole(version) {
                    return false;
                }
                Some(t.bytes)
            }
            // the other tables on 0x1FFB (RRT and the like) go as they are
            _ if pid == PSIP_BASE_PID => {
                Some(u32::from_be_bytes([s[e + 5], s[e + 6], s[e + 7], s[e + 8]]))
            }
            // EIT-4 and later, the ETTs, tables on other PIDs: not sent
            _ => None,
        };
        if let Some(b) = bytes {
            let len = next - e;
            if w + len + 2 + 4 > work.len() {
                return false;
            }
            work[w..w + len].copy_from_slice(&s[e..next]);
            work[w + 5..w + 9].copy_from_slice(&b.to_be_bytes());
            w += len;
            n += 1;
        }
        e = next;
    }
    // the MGT's own descriptors
    if e + 2 > end {
        return false;
    }
    let tail = end - e;
    if w + tail + 4 > work.len() {
        return false;
    }
    work[w..w + tail].copy_from_slice(&s[e..end]);
    w += tail;
    work[9..11].copy_from_slice(&n.to_be_bytes());
    let len = w + 4;
    seal(&mut work[..len]);
    send_section(PSIP_BASE_PID, cc, &work[..len], out);
    true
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
            psi(
                0x1FFB,
                0,
                &section(0xCD, 0, 0, 0, &[0, 0x4C, 0x2D, 0x1A, 0x00, 18, 0, 0]),
            ),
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
        // the STT: sent again in a packet of the tap's own (pointer_field 0, the tap's counter),
        // here the same bytes
        assert_eq!(out[4], c[10]);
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

    /// Found 2026-12-06 (`tb-ts-verify --partial` on a viewer stream of a two-program
    /// carrier: VCT-PROGRAM). The PSIP base PID went out byte for byte, so the viewer's VCT
    /// still names the carrier's other programs as channels of this transport stream (its
    /// channel_TSID), while the viewer's PAT lists one program. A/65 §6.3.1, program_number:
    /// "For inactive channels (those not currently present in the Transport Stream),
    /// program_number shall be set to zero." Every channel of the viewer's VCT with the
    /// stream's TSID names a program of its PAT, or 0. (The MGT likewise lists the carrier's
    /// EIT and ETT PIDs, which the viewer's stream does not carry; A/65 §6.2.)
    #[test]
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

    /// A CVCT channel record (A/65 Table 6.8) of `program` in `tsid`, with `etm` as its
    /// ETM_location and a descriptor of 3 bytes.
    fn cvct_channel(tsid: u16, program: u16, source: u16, name: &str, etm: u8) -> Vec<u8> {
        let mut c = Vec::new();
        for ch in format!("{name:\0<7}").encode_utf16().take(7) {
            c.extend_from_slice(&ch.to_be_bytes());
        }
        let n = (0xF << 20) | (20u32 << 10) | u32::from(program);
        c.extend_from_slice(&n.to_be_bytes()[1..]);
        c.push(0x05);
        c.extend_from_slice(&0u32.to_be_bytes());
        c.extend_from_slice(&tsid.to_be_bytes());
        c.extend_from_slice(&program.to_be_bytes());
        c.extend_from_slice(&[(etm << 6) | 0x0D, 0xC2]);
        c.extend_from_slice(&source.to_be_bytes());
        c.extend_from_slice(&[0xFC, 3, 0x80, 1, 0xFF]);
        c
    }

    fn cvct(tsid: u16, version: u8, channels: &[Vec<u8>]) -> Vec<u8> {
        let mut body = vec![0x00, channels.len() as u8];
        for c in channels {
            body.extend_from_slice(c);
        }
        body.extend_from_slice(&[0xFC, 0x00]);
        section(0xC9, tsid, version, 0, &body)
    }

    /// An MGT of (table_type, PID, version, number_bytes) entries.
    fn mgt(version: u8, entries: &[(u16, u16, u8, u32)]) -> Vec<u8> {
        let mut body = vec![0x00];
        body.extend_from_slice(&(entries.len() as u16).to_be_bytes());
        for &(t, pid, v, n) in entries {
            body.extend_from_slice(&t.to_be_bytes());
            body.extend_from_slice(&(0xE000 | pid).to_be_bytes());
            body.push(0xE0 | v);
            body.extend_from_slice(&n.to_be_bytes());
            body.extend_from_slice(&[0xF0, 0x00]);
        }
        body.extend_from_slice(&[0xF0, 0x00]);
        section(0xC7, 0, version, 0, &body)
    }

    /// An EIT section of `source` with one event whose ETM_location is 01.
    fn eit(source: u16, version: u8) -> Vec<u8> {
        let body = [
            0x00,
            1, // protocol_version, num_events_in_section
            0xC0,
            0x01,
            0x00,
            0x00,
            0x10,
            0x00, // event_id, start_time
            0xC0 | (1 << 4),
            0x0E,
            0x10, // ETM_location 01, length 3600 s
            0,    // title_length
            0xF0,
            0x00, // descriptors_length
        ];
        section(0xCB, source, version, 0, &body)
    }

    /// The sections of `pid` in `out` (each from the start of a packet, as the tap sends them).
    fn sections_of(out: &[[u8; PACKET_LEN]], pid: u16) -> Vec<Vec<u8>> {
        let mut v = Vec::new();
        let mut cur: Vec<u8> = Vec::new();
        let mut cc: Option<u8> = None;
        for p in out.iter().filter(|q| super::tests::pid(q) == pid) {
            let c = p[3] & 0x0F;
            if let Some(l) = cc {
                assert_eq!(c, (l + 1) & 0x0F, "continuity on 0x{pid:04X}");
            }
            cc = Some(c);
            if p[1] & 0x40 != 0 {
                assert_eq!(p[4], 0, "pointer_field 0");
                cur = p[5..].to_vec();
            } else {
                cur.extend_from_slice(&p[4..]);
            }
            let len = 3 + usize::from(u16::from_be_bytes([cur[1], cur[2]]) & 0x0FFF);
            if cur.len() >= len {
                let sec = cur[..len].to_vec();
                assert_eq!(tb_ts::crc32_mpeg2(&sec), 0, "CRC");
                v.push(sec);
            }
        }
        v
    }

    /// The MGT's entries: (table_type, PID, version, number_bytes).
    fn mgt_entries(s: &[u8]) -> Vec<(u16, u16, u8, u32)> {
        let mut v = Vec::new();
        let mut e = 11;
        for _ in 0..u16::from_be_bytes([s[9], s[10]]) {
            v.push((
                u16::from_be_bytes([s[e], s[e + 1]]),
                u16::from_be_bytes([s[e + 2], s[e + 3]]) & 0x1FFF,
                s[e + 4] & 0x1F,
                u32::from_be_bytes([s[e + 5], s[e + 6], s[e + 7], s[e + 8]]),
            ));
            e += 11 + usize::from(u16::from_be_bytes([s[e + 9], s[e + 10]]) & 0x0FFF);
        }
        v
    }

    /// The viewer's PSIP describes its stream alone (A/65 §1.1.2, §6.2, §6.3.1): its VCT the
    /// viewed channel (ETM_location 00, no ETT being sent), its MGT the VCT and the EIT-0 to
    /// EIT-3 of that channel with their sizes, its EITs that channel's; the other EITs, the
    /// ETTs and the next VCT not sent; no EIT before an MGT that names its PID; CRCs that hold.
    #[test]
    fn the_psip_describes_the_viewed_channel_alone() {
        let tsid = 0x0101;
        let ch1 = cvct_channel(tsid, 1, 11, "ONE", 1);
        let ch2 = cvct_channel(tsid, 2, 22, "TWO", 0);
        let vct = cvct(tsid, 4, &[ch2.clone(), ch1.clone()]);
        let mut next_vct = vct.clone();
        next_vct[5] &= !1; // current_next_indicator 0
        let crc = tb_ts::crc32_mpeg2(&next_vct[..next_vct.len() - 4]);
        let n = next_vct.len();
        next_vct[n - 4..].copy_from_slice(&crc.to_be_bytes());
        let (e1, e2) = (eit(11, 7), eit(22, 7));
        let carrier_mgt = mgt(
            9,
            &[
                (0x0002, 0x1FFB, 4, vct.len() as u32),
                (0x0003, 0x1FFB, 5, 0),
                (0x0100, 0x1D00, 7, (e1.len() + e2.len()) as u32),
                (0x0104, 0x1D04, 7, 99),
                (0x0004, 0x1E00, 0, 99),
            ],
        );
        let mut packets = vec![
            psi(0, 0, &pat(tsid, 0, &[(1, 0x30), (2, 0x40)])),
            psi(0x30, 0, &pmt(1, 0, 0x31, &[(0x02, 0x31)])),
            psi(0x40, 0, &pmt(2, 0, 0x41, &[(0x02, 0x41)])),
        ];
        let mut cc = [0u8; 3];
        let mut add = |pid: u16, s: &[u8], k: usize| {
            packets.push(psi(pid, cc[k], s));
            cc[k] = (cc[k] + 1) & 0x0F;
        };
        // MGT before the VCT and the EIT: held; the EITs before an MGT goes: not sent
        add(0x1FFB, &carrier_mgt, 0);
        add(0x1FFB, &vct, 0);
        add(0x1FFB, &next_vct, 0);
        add(0x1D00, &e2, 1);
        add(0x1D00, &e1, 1);
        add(0x1D04, &eit(11, 7), 2);
        add(0x1FFB, &carrier_mgt, 0);
        add(0x1D00, &e2, 1);
        add(0x1D00, &e1, 1);
        let (out, _) = run(&mut ProgramFilter::new(1), &packets);
        let base = sections_of(&out, 0x1FFB);
        let tids: Vec<u8> = base.iter().map(|s| s[0]).collect();
        assert_eq!(tids, [0xC9, 0xC7], "the VCT, then the MGT once it can go");
        // the VCT: channel 1 alone, its descriptor, ETM_location 00, the carrier's version
        let v = &base[0];
        assert_eq!(v[9], 1);
        assert_eq!((v[5] >> 1) & 0x1F, 4);
        assert_eq!((v[6], v[7]), (0, 0));
        let mut want = ch1.clone();
        want[26] &= 0x3F;
        assert_eq!(&v[10..10 + want.len()], &want[..]);
        // the MGT: the VCT and EIT-0 with what the viewer gets; the carrier's version
        let m = &base[1];
        assert_eq!((m[5] >> 1) & 0x1F, 9);
        assert_eq!(
            mgt_entries(m),
            [
                (0x0002, 0x1FFB, 4, v.len() as u32),
                (0x0100, 0x1D00, 7, e1.len() as u32)
            ]
        );
        // EIT-0: channel 1's, after the MGT, its event's ETM_location 00
        let eits = sections_of(&out, 0x1D00);
        assert_eq!(eits.len(), 1);
        assert_eq!(u16::from_be_bytes([eits[0][3], eits[0][4]]), 11);
        assert_eq!(eits[0][16] & 0x30, 0);
        let mgt_at = out
            .iter()
            .position(|p| pid(p) == 0x1FFB && p[5] == 0xC7)
            .unwrap();
        let eit_at = out.iter().position(|p| pid(p) == 0x1D00).unwrap();
        assert!(mgt_at < eit_at);
        assert!(!out.iter().any(|p| matches!(pid(p), 0x1D04 | 0x1E00)));
    }

    /// The made tables take their source's version_number: a new one when the source has one
    /// (A/65 §6.2, §6.3.1, §6.5), the same one while it does not; the MGT waits for the
    /// viewer to have the tables at the versions it lists, so one MGT version is one content.
    #[test]
    fn the_made_tables_follow_their_sources_versions() {
        let tsid = 0x0101;
        let ch1 = cvct_channel(tsid, 1, 11, "ONE", 0);
        let vct =
            |v: u8, name: &str| cvct(tsid, v, &[ch1.clone(), cvct_channel(tsid, 2, 22, name, 0)]);
        let carrier_mgt =
            |v: u8, vv: u8, ev: u8| mgt(v, &[(0x0002, 0x1FFB, vv, 0), (0x0100, 0x1D00, ev, 0)]);
        let mut packets = vec![
            psi(0, 0, &pat(tsid, 0, &[(1, 0x30), (2, 0x40)])),
            psi(0x30, 0, &pmt(1, 0, 0x31, &[(0x02, 0x31)])),
        ];
        let mut cc = [0u8; 2];
        let mut add = |pid: u16, s: &[u8]| {
            let k = usize::from(pid == 0x1D00);
            packets.push(psi(pid, cc[k], s));
            cc[k] = (cc[k] + 1) & 0x0F;
        };
        // (the first MGT tells the EIT PIDs, and waits for the VCT and the EIT)
        add(0x1FFB, &carrier_mgt(1, 1, 3));
        add(0x1FFB, &vct(1, "TWO"));
        add(0x1D00, &eit(11, 3));
        add(0x1FFB, &carrier_mgt(1, 1, 3));
        add(0x1FFB, &vct(1, "TWO"));
        add(0x1FFB, &carrier_mgt(1, 1, 3));
        // the other channel renamed: a new VCT version; the carrier's MGT says so before the
        // VCT comes, and that MGT waits for it
        add(0x1FFB, &carrier_mgt(2, 2, 3));
        add(0x1FFB, &vct(2, "TWO2"));
        add(0x1FFB, &carrier_mgt(2, 2, 3));
        // a new EIT version, announced by the MGT first
        add(0x1FFB, &carrier_mgt(3, 2, 4));
        add(0x1D00, &eit(11, 4));
        add(0x1FFB, &carrier_mgt(3, 2, 4));
        let (out, _) = run(&mut ProgramFilter::new(1), &packets);
        let base = sections_of(&out, 0x1FFB);
        let seen: Vec<(u8, u8)> = base.iter().map(|s| (s[0], (s[5] >> 1) & 0x1F)).collect();
        assert_eq!(
            seen,
            [
                (0xC9, 1),
                (0xC7, 1),
                (0xC9, 1),
                (0xC7, 1),
                (0xC9, 2),
                (0xC7, 2),
                (0xC7, 3)
            ]
        );
        // one content per version of each made table
        let mut by: std::collections::BTreeMap<(u8, u8), Vec<u8>> = Default::default();
        for s in &base {
            let k = (s[0], (s[5] >> 1) & 0x1F);
            if let Some(prev) = by.insert(k, s.clone()) {
                assert_eq!(prev, *s, "table 0x{:02X} version {}", k.0, k.1);
            }
        }
        // the VCT's content is the same across versions 1 and 2 (the change was another
        // channel's): legal, a needless reload for a receiver
        let (a, b) = (&by[&(0xC9, 1)], &by[&(0xC9, 2)]);
        assert_eq!(a[10..a.len() - 4], b[10..b.len() - 4]);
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
