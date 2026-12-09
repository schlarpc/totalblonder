//! A program's caption source changed in a running stream: whether a source carries captions
//! ([`Presence`]), a source's captions passed with only the services announced ([`Relay`]),
//! and the bytes of one picture written across a change of source ([`Splicer`]), with what
//! the outgoing source left on the screen erased first.
//!
//! **What "carries captions" means** ([`Presence`]). A construct with `cc_valid` 1 says only
//! that a caption channel is there: encoders send the null pair on field 1 (CTA-708-E
//! §4.3.2.2, p.13) and DTVCC padding every frame whether or not the programme is captioned.
//! *Caption data* is what a viewer can be shown:
//! - CEA-608: a pair with odd parity in both bytes (CTA-608-E §5.3) that is not the null pair,
//!   and on field 2 not part of an XDS packet (CTA-608-E §9: XDS starts with a control byte
//!   0x01 to 0x0E and ends with 0x0F; a caption control code, 0x10 to 0x1F, suspends it);
//! - CEA-708: a caption channel packet (CTA-708-E §5) with a service block of a standard
//!   service, 1 to 6 (§6.1), holding a byte other than NUL (0x00, §7.1.4: "used for
//!   padding").
//!
//! Gain: caption data in [`PresenceCfg::gain_frames`] frames (2) within
//! [`PresenceCfg::gain_window`] (1 s). A real caption always gives that: CTA-608-E D.2 sends
//! every control code twice in successive frames, and a caption is control codes and text. One
//! stray pair that passes the parity check does not.
//!
//! Loss: no construct with `cc_valid` 1 at all for [`PresenceCfg::silent`] (30 s), or
//! constructs (padding) but no caption data for [`PresenceCfg::quiet`] (5 min).
//! - 30 s is longer than the 16 s after which a receiver (CTA-608-E C.9) or a smart encoder
//!   (D.4) blanks a caption nothing followed, so a source that sends `cc_data()` only with its
//!   captions (no padding) keeps its source over its pauses; it is also `ccdata::Merger`'s
//!   hold.
//! - Padding alone cannot keep a source for ever: an encoder pads whether or not there are
//!   captions. 5 minutes is far longer than a pause within captioned programming (C.9:
//!   providers' longest caption is under 16 s), and a wrong loss costs little: an erase of a
//!   screen already blank, one PMT version, and the first caption after it, while the gain
//!   counts its two frames.
//!
//! **Services.** [`Services`]: CEA-608 field 1 and field 2, and DTVCC services 1 to 6. A
//! source's extended services (7 to 63) are not passed: the PMT's descriptor is sized for the
//! seven entries at most a program announces, the CEA-608 data stream and services 1 to 6
//! (A/65 §6.9.2 allows 16).
//!
//! **Passing a source** ([`Relay`]). CEA-608 constructs of a field not announced become
//! padding. DTVCC packets are reassembled, cut down to the announced services (the blocks of
//! the others left out, §6.2), and written whole by the [`Splicer`]: a service is never sent
//! before it is announced.
//!
//! **Writing a picture** ([`Splicer`]). Every DTVCC packet written gets the next
//! `sequence_number` of the program's caption channel, whichever source made it: a
//! discontinuity makes a receiver reset every service (CTA-708-E §5.1, §8.9.5 d), which a
//! change of source must not do to the new one. A source that stops while a packet of its
//! own is being written finishes that packet (its continuation constructs), so no receiver
//! sees half a packet; its other packets are not sent. Then the erase ([`Splicer::erase`]):
//! on each CEA-608 data channel it used, EDM and ENM (CTA-608-E Table 52: erase displayed
//! and non-displayed memory), twice in successive frames on field 1 (D.2), once on field 2
//! (D.2, B.14); on each DTVCC service, DeleteWindows of all eight windows (CTA-708-E
//! §8.10.5.6). Nothing of it is left on a screen, also not a pop-on caption loaded and not
//! yet shown. Text mode (T1 to T4) is not erased by EDM (§7.7) and is left as it is.

use std::collections::VecDeque;

use crate::ccdata::{self, PAD_608, PAD_DTVCC, PER_FIELD_PERIOD};
use crate::cea608::{Channel, Code, Field, Misc, Pair};
use crate::cea708::packet::{MAX_PACKET, Packer, Reassembler, blocks};
use crate::cea708::{Command, ServiceNumber, WindowMap};

/// The highest DTVCC service passed and announced: the standard services 1 to 6 (CTA-708-E
/// §6.1).
pub const MAX_SERVICE: u8 = 6;

/// The caption services a source sends: CEA-608 per field, DTVCC services 1 to 6.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Services {
    /// CEA-608 on field 1 (CC1, CC2) and field 2 (CC3, CC4).
    pub field: [bool; 2],
    /// DTVCC services: bit `n - 1` for service `n`, 1 to [`MAX_SERVICE`].
    pub dtvcc: u8,
}

impl Services {
    /// None.
    pub const NONE: Self = Self {
        field: [false, false],
        dtvcc: 0,
    };

    /// No service.
    pub fn is_empty(self) -> bool {
        self == Self::NONE
    }

    /// These and CEA-608 field `f`.
    #[must_use]
    pub fn with_608(mut self, f: Field) -> Self {
        self.field[f.index()] = true;
        self
    }

    /// These and DTVCC service `n` (ignored outside 1 to [`MAX_SERVICE`]).
    #[must_use]
    pub fn with_dtvcc(mut self, n: u8) -> Self {
        if (1..=MAX_SERVICE).contains(&n) {
            self.dtvcc |= 1 << (n - 1);
        }
        self
    }

    /// Whether CEA-608 field `f` is one.
    pub fn has_608(self, f: Field) -> bool {
        self.field[f.index()]
    }

    /// Whether DTVCC service `n` is one.
    pub fn has_dtvcc(self, n: u8) -> bool {
        (1..=MAX_SERVICE).contains(&n) && self.dtvcc & (1 << (n - 1)) != 0
    }

    /// Both.
    #[must_use]
    pub fn union(self, o: Self) -> Self {
        Self {
            field: [self.field[0] || o.field[0], self.field[1] || o.field[1]],
            dtvcc: self.dtvcc | o.dtvcc,
        }
    }

    /// Whether every service of `o` is one of these.
    pub fn contains(self, o: Self) -> bool {
        self.union(o) == self
    }

    /// The DTVCC services, ascending.
    pub fn dtvcc_services(self) -> impl Iterator<Item = u8> {
        (1..=MAX_SERVICE).filter(move |&n| self.has_dtvcc(n))
    }
}

/// What a source sent, for its erase: its services, and the CEA-608 data channels it used
/// on each field (bit 0: data channel 1, bit 1: data channel 2; none known: channel 1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sent {
    /// Its services.
    pub services: Services,
    /// Its CEA-608 data channels per field.
    pub channels: [u8; 2],
}

impl Sent {
    /// Both.
    #[must_use]
    pub fn union(self, o: Self) -> Self {
        Self {
            services: self.services.union(o.services),
            channels: [
                self.channels[0] | o.channels[0],
                self.channels[1] | o.channels[1],
            ],
        }
    }
}

/// What one frame's `cc_data()` carried ([`Presence`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Look {
    /// A construct with `cc_valid` 1.
    alive: bool,
    /// Caption data, and of which services and channels.
    data: Sent,
}

/// The thresholds of [`Presence`] (the module documentation says why these).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresenceCfg {
    /// Frames with caption data that start a source...
    pub gain_frames: usize,
    /// ...within this time, 27 MHz ticks.
    pub gain_window: u64,
    /// No construct with `cc_valid` 1 for this long ends it, 27 MHz ticks.
    pub silent: u64,
    /// Constructs but no caption data for this long ends it, 27 MHz ticks.
    pub quiet: u64,
}

/// 27 MHz ticks per second.
const HZ: u64 = 27_000_000;

impl Default for PresenceCfg {
    fn default() -> Self {
        Self {
            gain_frames: 2,
            gain_window: HZ,
            silent: 30 * HZ,
            quiet: 300 * HZ,
        }
    }
}

/// Whether a source carries captions, from the `cc_data()` of its frames (the module
/// documentation has the rules), with the services it sends.
#[derive(Clone, Debug)]
pub struct Presence {
    cfg: PresenceCfg,
    reasm: Reassembler,
    /// Field 2 is inside an XDS packet.
    xds: bool,
    /// The times of the frames with caption data in the gain window, and what they carried.
    recent: VecDeque<(u64, Sent)>,
    carrying: bool,
    last_alive: u64,
    last_data: u64,
    /// What it sent since it began to carry (with the gain window's).
    sent: Sent,
}

impl Presence {
    /// Nothing seen.
    pub fn new(cfg: PresenceCfg) -> Self {
        Self {
            cfg,
            reasm: Reassembler::new(),
            xds: false,
            recent: VecDeque::new(),
            carrying: false,
            last_alive: 0,
            last_data: 0,
            sent: Sent::default(),
        }
    }

    /// The thresholds.
    pub fn cfg(&self) -> &PresenceCfg {
        &self.cfg
    }

    fn look(&mut self, cc: &[u8]) -> Look {
        let mut l = Look::default();
        let mut packets = Vec::new();
        for c in ccdata::constructs(cc) {
            if !c.valid {
                continue;
            }
            l.alive = true;
            if c.ty >= 2 {
                self.reasm.feed(true, c.ty, c.data, &mut packets);
                continue;
            }
            let f = if c.ty == 0 { Field::One } else { Field::Two };
            let Ok(p) = Pair::check(c.data) else { continue };
            if p.is_null() {
                continue;
            }
            let [a, _] = p.values();
            if f == Field::Two {
                // XDS (CTA-608-E §9): 0x01 to 0x0E start or continue a packet, 0x0F ends
                // it; a caption control code suspends it
                if (0x01..=0x0E).contains(&a) {
                    self.xds = true;
                    continue;
                }
                if a == 0x0F {
                    self.xds = false;
                    continue;
                }
                if p.is_control() {
                    self.xds = false;
                } else if self.xds {
                    continue;
                }
            }
            l.data.services = l.data.services.with_608(f);
            if p.is_control() {
                l.data.channels[f.index()] |= if a & 0x08 != 0 { 2 } else { 1 };
            }
        }
        for p in &packets {
            for b in blocks(p) {
                if (1..=MAX_SERVICE).contains(&b.service) && b.data.iter().any(|&x| x != 0) {
                    l.data.services = l.data.services.with_dtvcc(b.service);
                }
            }
        }
        l
    }

    /// One frame of the source with its `cc_data()`, seen at time `t` (27 MHz).
    pub fn frame(&mut self, t: u64, cc: &[u8]) {
        let l = self.look(cc);
        if l.alive {
            self.last_alive = t;
        }
        if l.data.services.is_empty() {
            return;
        }
        self.last_data = t;
        if self.carrying {
            self.sent = self.sent.union(l.data);
        } else {
            self.recent.push_back((t, l.data));
        }
    }

    /// Decides at time `t` (27 MHz, not before the frames given): whether the source carries
    /// captions now.
    pub fn at(&mut self, t: u64) -> bool {
        if self.carrying {
            let silent = t.saturating_sub(self.last_alive) > self.cfg.silent;
            let quiet = t.saturating_sub(self.last_data) > self.cfg.quiet;
            if silent || quiet {
                self.carrying = false;
                self.sent = Sent::default();
                self.recent.clear();
            }
        } else {
            while self
                .recent
                .front()
                .is_some_and(|(at, _)| t.saturating_sub(*at) > self.cfg.gain_window)
            {
                self.recent.pop_front();
            }
            if self.recent.len() >= self.cfg.gain_frames.max(1) {
                self.carrying = true;
                self.sent = self
                    .recent
                    .drain(..)
                    .fold(Sent::default(), |a, (_, s)| a.union(s));
            }
        }
        self.carrying
    }

    /// Whether it carried captions at the last decision.
    pub fn carrying(&self) -> bool {
        self.carrying
    }

    /// What it sent since it began to carry (nothing while it does not).
    pub fn sent(&self) -> Sent {
        self.sent
    }
}

/// The construct of CEA-608 field `f` in slot `k` of a picture laid out as `template`: the
/// field its `cc_type` names.
fn field_of_slot(template: &[u8], k: usize) -> Field {
    if template.get(3 * k).is_some_and(|b| b & 0x03 == 1) {
        Field::Two
    } else {
        Field::One
    }
}

/// The bytes of a packet cut down to the blocks of `allow` (header byte first, its sequence
/// number as received); `None` when no block is left. A packet with only allowed blocks is
/// returned as it is.
fn cut(packet: &[u8], allow: Services) -> Option<Vec<u8>> {
    let bs = blocks(packet);
    if bs.iter().all(|b| allow.has_dtvcc(b.service)) {
        return (!bs.is_empty() && packet.len() >= 2).then(|| packet.to_vec());
    }
    let mut out = vec![0u8];
    for b in bs.iter().filter(|b| allow.has_dtvcc(b.service)) {
        // (services 1 to 6 have the standard header: number and size in one byte)
        out.push((b.service << 5) | (b.data.len() as u8 & 0x1F));
        out.extend_from_slice(b.data);
    }
    if out.len() == 1 {
        return None;
    }
    if out.len() % 2 == 1 {
        // the null service block header, also the byte that makes the size even (§6.2.5)
        out.push(0);
    }
    out[0] = ((out.len() / 2) % 64) as u8;
    Some(out)
}

/// A source's captions passed with the services announced (the module documentation).
#[derive(Clone, Debug, Default)]
pub struct Relay {
    reasm: Reassembler,
    /// DTVCC blocks left out because their service was not announced.
    pub blocks_held_back: u64,
    /// CEA-608 pairs left out because their field was not announced.
    pub pairs_held_back: u64,
}

impl Relay {
    /// Nothing open.
    pub fn new() -> Self {
        Self::default()
    }

    /// The source's constructs of one picture (`src`, laid out as the encoder takes them:
    /// `n` CEA-608 constructs, then DTVCC), with `allow` announced: `template` gets the
    /// picture's constructs with the CEA-608 of a field not announced made padding; the
    /// DTVCC packets completed, cut down to `allow`, go to `sp` to be written whole.
    pub fn picture(
        &mut self,
        src: &[u8],
        n: usize,
        allow: Services,
        sp: &mut Splicer,
        template: &mut Vec<u8>,
    ) {
        template.clear();
        template.extend_from_slice(src);
        let mut packets = Vec::new();
        for (k, c) in ccdata::constructs(src).enumerate() {
            if k < n {
                let f = field_of_slot(src, k);
                if !allow.has_608(f) {
                    if c.valid && Pair::check(c.data).is_ok_and(|p| !p.is_null()) {
                        self.pairs_held_back += 1;
                    }
                    template[3 * k..3 * k + 3].copy_from_slice(&PAD_608[f.index()]);
                }
            } else {
                self.reasm.feed(c.valid, c.ty, c.data, &mut packets);
            }
        }
        for p in packets {
            let all = blocks(&p).len();
            match cut(&p, allow) {
                Some(q) => {
                    self.blocks_held_back += (all - blocks(&q).len()) as u64;
                    sp.push_packet(q);
                }
                None => self.blocks_held_back += all as u64,
            }
        }
    }
}

/// How a picture's DTVCC constructs are written ([`Splicer::write`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dtvcc {
    /// The template's, as they are (renumbered): a source that lays out its own packets.
    Direct,
    /// The template's continuation of the packet a source was writing, until it ends; then
    /// the queue.
    Tail,
    /// The packets queued ([`Splicer::push_packet`], [`Splicer::erase`]), whole, padding
    /// between them.
    Queued,
}

/// Writes the constructs of each picture of a program across changes of its caption source
/// (the module documentation).
#[derive(Clone, Debug, Default)]
pub struct Splicer {
    /// The sequence number of the next packet written.
    seq: u8,
    /// Byte pairs still to come of the packet being written.
    open: usize,
    /// CEA-608 pairs to write first on each field (an erase).
    erase608: [VecDeque<Pair>; 2],
    /// Packets to write, whole (header byte first), and the pairs of the first already written.
    packets: VecDeque<Vec<u8>>,
    at: usize,
}

impl Splicer {
    /// Nothing queued; the first packet written has sequence number 0.
    pub fn new() -> Self {
        Self::default()
    }

    /// Nothing queued or being written.
    pub fn is_idle(&self) -> bool {
        self.open == 0 && self.packets.is_empty() && self.erase608.iter().all(VecDeque::is_empty)
    }

    /// A packet is being written and has pairs still to come.
    pub fn is_open(&self) -> bool {
        self.open > 0
    }

    /// Queues a packet (header byte first; its sequence number is set when it is written).
    /// A packet of an odd or impossible length is dropped.
    pub fn push_packet(&mut self, p: Vec<u8>) {
        if p.len() >= 2 && p.len().is_multiple_of(2) && p.len() <= MAX_PACKET {
            self.packets.push_back(p);
        }
    }

    /// Drops the packets queued and not begun (the one being written goes on to its end).
    pub fn drop_queued(&mut self) {
        let keep = if self.at > 0 { 1 } else { 0 };
        self.packets.truncate(keep);
    }

    /// Queues the erase of what `sent` may have left on a screen (the module documentation).
    pub fn erase(&mut self, sent: Sent) {
        for f in [Field::One, Field::Two] {
            let i = f.index();
            if !sent.services.has_608(f) && sent.channels[i] == 0 {
                continue;
            }
            let ch = if sent.channels[i] == 0 {
                1
            } else {
                sent.channels[i]
            };
            for second in [false, true] {
                if ch & (1 << u8::from(second)) == 0 {
                    continue;
                }
                let channel = match (f, second) {
                    (Field::One, false) => Channel::Cc1,
                    (Field::One, true) => Channel::Cc2,
                    (Field::Two, false) => Channel::Cc3,
                    (Field::Two, true) => Channel::Cc4,
                };
                let times = if f == Field::One { 2 } else { 1 };
                for m in [Misc::Edm, Misc::Enm] {
                    for _ in 0..times {
                        self.erase608[i].push_back(Code::Misc(m).pair(channel));
                    }
                }
            }
        }
        for n in sent.services.dtvcc_services() {
            let Some(svc) = ServiceNumber::new(n) else {
                continue;
            };
            let mut p = Packer::new(svc, vec![Command::DeleteWindows(WindowMap(0xFF)).bytes()]);
            if let Some(k) = p.next_packet(MAX_PACKET / 2) {
                self.push_packet(k.bytes().to_vec());
            }
        }
    }

    /// The constructs of one picture of `n` field periods into `out` (cleared): `template`
    /// gives its layout and the constructs written where nothing is queued (`n` CEA-608
    /// constructs, the field of each by its `cc_type`, then DTVCC). A CEA-608 slot takes the
    /// pair an erase queued on its field first. The DTVCC slots as `dtvcc` says.
    pub fn write(&mut self, template: &[u8], n: usize, dtvcc: Dtvcc, out: &mut Vec<u8>) {
        out.clear();
        let total = template.len() / 3;
        let n = n.min(total);
        for k in 0..n {
            let f = field_of_slot(template, k);
            match self.erase608[f.index()].pop_front() {
                Some(p) => out.extend_from_slice(&ccdata::construct_608(f, Some(p))),
                None => out.extend_from_slice(&template[3 * k..3 * k + 3]),
            }
        }
        let mut tail = dtvcc != Dtvcc::Queued;
        for k in n..total {
            let c = &template[3 * k..3 * k + 3];
            let valid = c[0] & 0x04 != 0;
            let ty = c[0] & 0x03;
            if tail && dtvcc == Dtvcc::Direct {
                if valid && ty == 3 {
                    let code = usize::from(c[1] & 0x3F);
                    let size = if code == 0 { MAX_PACKET } else { 2 * code };
                    self.open = size / 2 - 1;
                    out.extend_from_slice(&[c[0], (c[1] & 0x3F) | (self.seq << 6), c[2]]);
                    self.seq = (self.seq + 1) & 3;
                } else {
                    if valid && ty == 2 {
                        self.open = self.open.saturating_sub(1);
                    }
                    out.extend_from_slice(c);
                }
                continue;
            }
            if tail {
                // the packet the source was writing, to its end
                if self.open > 0 && valid && ty == 2 {
                    self.open -= 1;
                    out.extend_from_slice(c);
                    continue;
                }
                // (ended, or cut by the source: the queue from here)
                self.open = 0;
                tail = false;
            }
            out.extend_from_slice(&self.next_queued());
        }
    }

    /// The next construct of the queue: the packet being written, the next one, or padding.
    fn next_queued(&mut self) -> [u8; 3] {
        let Some(p) = self.packets.front() else {
            return PAD_DTVCC;
        };
        let i = self.at;
        let pair = [p[2 * i], p[2 * i + 1]];
        let pairs = p.len() / 2;
        let c = if i == 0 {
            let s = self.seq;
            self.seq = (s + 1) & 3;
            ccdata::construct_dtvcc(true, [(pair[0] & 0x3F) | (s << 6), pair[1]])
        } else {
            ccdata::construct_dtvcc(false, pair)
        };
        self.at += 1;
        self.open = pairs - self.at;
        if self.at >= pairs {
            self.packets.pop_front();
            self.at = 0;
        }
        c
    }
}

/// The constructs of a picture of `fields` field periods with nothing in them, the CEA-608
/// slots on the fields [`ccdata::field_of`] gives (the picture's first field period being the
/// program's `abs`-th): a template for [`Splicer::write`].
pub fn padding(abs: u64, fields: u8, top_first: Option<bool>, out: &mut Vec<u8>) {
    out.clear();
    let n = u64::from(fields.clamp(1, 3));
    for k in 0..n {
        out.extend_from_slice(&PAD_608[ccdata::field_of(abs + k, k, top_first).index()]);
    }
    for _ in n as usize..PER_FIELD_PERIOD * n as usize {
        out.extend_from_slice(&PAD_DTVCC);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ccdata::{construct_608, construct_dtvcc};

    const S: u64 = HZ;
    /// A frame period at 29.97 Hz, 27 MHz.
    const FP: u64 = 900_900;

    fn frame608(f: Field, p: Option<Pair>) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend(construct_608(
            Field::One,
            if f == Field::One { p } else { Some(Pair::NULL) },
        ));
        v.extend(construct_608(
            Field::Two,
            if f == Field::Two { p } else { None },
        ));
        while v.len() < 60 {
            v.extend(PAD_DTVCC);
        }
        v
    }

    fn text() -> Option<Pair> {
        Some(Pair::new(b'H', b'I'))
    }

    #[test]
    fn padding_never_starts_a_source_and_one_pair_does_not_either() {
        let mut p = Presence::new(PresenceCfg::default());
        for k in 0..600 {
            p.frame(k * FP, &frame608(Field::One, Some(Pair::NULL)));
            assert!(!p.at(k * FP));
        }
        // one stray pair
        p.frame(600 * FP, &frame608(Field::One, text()));
        assert!(!p.at(600 * FP));
        // the next 1.1 s later: still alone in its window
        p.frame(600 * FP + S + S / 10, &frame608(Field::One, text()));
        assert!(!p.at(600 * FP + S + S / 10));
        // a second one within the second: carrying, CC1 on field 1
        p.frame(600 * FP + S + S / 10 + FP, &frame608(Field::One, text()));
        assert!(p.at(600 * FP + S + S / 10 + FP));
        assert_eq!(p.sent().services, Services::NONE.with_608(Field::One));
    }

    #[test]
    fn xds_is_not_captions() {
        let mut p = Presence::new(PresenceCfg::default());
        // an XDS packet on field 2 (start 0x01 0x03, title text, end 0x0F with checksum)
        let xds = [
            Pair::new(0x01, 0x03),
            Pair::new(b'A', b'B'),
            Pair::new(b'C', b'D'),
            Pair::new(0x0F, 0x1D),
        ];
        for (k, x) in xds.iter().cycle().take(200).enumerate() {
            p.frame(k as u64 * FP, &frame608(Field::Two, Some(*x)));
            assert!(!p.at(k as u64 * FP), "frame {k}");
        }
        // CC3 text after a caption control code is captions
        let t = 200 * FP;
        p.frame(t, &frame608(Field::Two, Some(Pair::new(0x15, 0x2C))));
        p.frame(t + FP, &frame608(Field::Two, Some(Pair::new(0x15, 0x2C))));
        assert!(p.at(t + FP));
        assert_eq!(p.sent().services, Services::NONE.with_608(Field::Two));
        assert_eq!(p.sent().channels, [0, 1]);
    }

    /// A frame with one DTVCC packet of `service` holding `data`.
    fn frame708(service: u8, data: &[u8]) -> Vec<u8> {
        let mut pk = vec![0u8, (service << 5) | data.len() as u8];
        pk.extend_from_slice(data);
        if pk.len() % 2 == 1 {
            pk.push(0);
        }
        pk[0] = (pk.len() / 2) as u8;
        let mut v = Vec::new();
        v.extend(PAD_608[0]);
        v.extend(PAD_608[1]);
        for (i, c) in pk.chunks(2).enumerate() {
            v.extend(construct_dtvcc(i == 0, [c[0], c[1]]));
        }
        while v.len() < 60 {
            v.extend(PAD_DTVCC);
        }
        v
    }

    #[test]
    fn dtvcc_services_with_data_count_and_nul_padding_does_not() {
        let mut p = Presence::new(PresenceCfg::default());
        for k in 0..100 {
            p.frame(k * FP, &frame708(1, &[0, 0, 0]));
            assert!(!p.at(k * FP));
        }
        p.frame(100 * FP, &frame708(2, b"hi"));
        p.frame(101 * FP, &frame708(2, b"yo"));
        assert!(p.at(101 * FP));
        assert_eq!(p.sent().services, Services::NONE.with_dtvcc(2));
    }

    #[test]
    fn pauses_keep_the_source_silence_and_long_quiet_end_it() {
        let cfg = PresenceCfg::default();
        let start = |p: &mut Presence| {
            p.frame(0, &frame608(Field::One, text()));
            p.frame(FP, &frame608(Field::One, text()));
            assert!(p.at(FP));
        };
        // no cc_data at all: kept for 30 s, gone after
        let mut p = Presence::new(cfg);
        start(&mut p);
        assert!(p.at(FP + cfg.silent));
        assert!(!p.at(FP + cfg.silent + 1));
        assert_eq!(p.sent(), Sent::default());
        // padding every frame: kept for 5 min without captions, gone after
        let mut p = Presence::new(cfg);
        start(&mut p);
        let mut t = FP;
        // (the last caption data at FP: a frame at t is quiet for t - FP)
        while t + FP - FP <= cfg.quiet {
            t += FP;
            p.frame(t, &frame608(Field::One, Some(Pair::NULL)));
            assert!(p.at(t), "{t}");
        }
        t += FP;
        p.frame(t, &frame608(Field::One, Some(Pair::NULL)));
        assert!(!p.at(t));
        // and it comes back with the captions
        p.frame(t + FP, &frame608(Field::One, text()));
        p.frame(t + 2 * FP, &frame608(Field::One, text()));
        assert!(p.at(t + 2 * FP));
    }

    #[test]
    fn a_relay_passes_only_what_is_announced() {
        let mut sp = Splicer::new();
        let mut r = Relay::new();
        let mut t = Vec::new();
        let mut out = Vec::new();
        // field 1 and service 2 announced; the source sends field 2 and services 1 and 2
        let allow = Services::NONE.with_608(Field::One).with_dtvcc(2);
        let mut src = Vec::new();
        src.extend(construct_608(Field::One, text()));
        src.extend(construct_608(Field::Two, text()));
        // one packet: service 1 "ab", service 2 "cd"
        let pk = [0x04u8, 0x22, b'a', b'b', 0x42, b'c', b'd', 0x00];
        for (i, c) in pk.chunks(2).enumerate() {
            src.extend(construct_dtvcc(i == 0, [c[0], c[1]]));
        }
        while src.len() < 60 {
            src.extend(PAD_DTVCC);
        }
        r.picture(&src, 2, allow, &mut sp, &mut t);
        sp.write(&t, 2, Dtvcc::Queued, &mut out);
        assert_eq!(out[..3], construct_608(Field::One, text()));
        assert_eq!(out[3..6], PAD_608[1]);
        // the packet with service 2's block alone: [0x02, 0x42, c, d]
        assert_eq!(out[6..9], construct_dtvcc(true, [0x02, 0x42]));
        assert_eq!(out[9..12], construct_dtvcc(false, *b"cd"));
        assert_eq!(out[12..15], PAD_DTVCC);
        assert_eq!(r.blocks_held_back, 1);
        assert_eq!(r.pairs_held_back, 1);
    }

    #[test]
    fn a_stopping_source_ends_its_packet_then_the_erase_goes() {
        let mut sp = Splicer::new();
        let mut out = Vec::new();
        // a source writes a packet of 4 pairs, of which 2 in this picture
        let mut a = Vec::new();
        a.extend(construct_608(Field::Two, Some(Pair::NULL)));
        a.extend(construct_608(Field::One, text()));
        for _ in 0..16 {
            a.extend(PAD_DTVCC);
        }
        a.extend(construct_dtvcc(true, [0x04, 0x23]));
        a.extend(construct_dtvcc(false, *b"xy"));
        sp.write(&a, 2, Dtvcc::Direct, &mut out);
        assert!(sp.is_open());
        assert_eq!(
            out[54..57],
            construct_dtvcc(true, [0x04, 0x23]),
            "sequence 0"
        );
        // it stops: its packet's last two pairs, then the erase of CC1 and service 1
        sp.erase(Sent {
            services: Services::NONE.with_608(Field::One).with_dtvcc(1),
            channels: [1, 0],
        });
        let mut b = Vec::new();
        b.extend(construct_608(Field::Two, Some(Pair::NULL)));
        b.extend(construct_608(Field::One, text()));
        b.extend(construct_dtvcc(false, [b'z', 0x00]));
        b.extend(construct_dtvcc(false, [0x00, 0x00]));
        b.extend(construct_dtvcc(true, [0x02, 0x21]));
        while b.len() < 60 {
            b.extend(PAD_DTVCC);
        }
        sp.write(&b, 2, Dtvcc::Tail, &mut out);
        // field 2's slot is the template's, field 1's the first EDM
        assert_eq!(out[..3], construct_608(Field::Two, Some(Pair::NULL)));
        let edm = Code::Misc(Misc::Edm).pair(Channel::Cc1);
        let enm = Code::Misc(Misc::Enm).pair(Channel::Cc1);
        assert_eq!(out[3..6], construct_608(Field::One, Some(edm)));
        assert_eq!(out[6..12], b[6..12], "the packet's end");
        // the erase's DeleteWindows packet, sequence 1: [0x02, 0x22, 0x8C, 0xFF]
        assert_eq!(out[12..15], construct_dtvcc(true, [0x42, 0x22]));
        assert_eq!(out[15..18], construct_dtvcc(false, [0x8C, 0xFF]));
        assert_eq!(out[18..21], PAD_DTVCC, "nothing else of the source");
        let mut pairs = vec![edm];
        let pad = {
            let mut v = Vec::new();
            padding(0, 2, Some(true), &mut v);
            v
        };
        while !sp.is_idle() {
            sp.write(&pad, 2, Dtvcc::Queued, &mut out);
            if out[3..6] != PAD_608[0] {
                pairs.push(Pair::check([out[4], out[5]]).unwrap());
            }
            assert!(out[6..].chunks(3).all(|c| c == PAD_DTVCC));
        }
        assert_eq!(pairs, [edm, edm, enm, enm], "doubled, in successive frames");
    }

    #[test]
    fn sequence_numbers_run_on_across_sources() {
        let mut sp = Splicer::new();
        let mut out = Vec::new();
        let mut pad = Vec::new();
        padding(0, 2, Some(true), &mut pad);
        let mut seqs = Vec::new();
        for _ in 0..3 {
            sp.push_packet(vec![0x02, 0x21, b'a', 0]);
            sp.write(&pad, 2, Dtvcc::Queued, &mut out);
            seqs.push(out[7] >> 6);
        }
        // a direct source whose own numbers start at 0 again
        let mut d = pad.clone();
        d[6..9].copy_from_slice(&construct_dtvcc(true, [0x02, 0x21]));
        d[9..12].copy_from_slice(&construct_dtvcc(false, [b'b', 0]));
        sp.write(&d, 2, Dtvcc::Direct, &mut out);
        seqs.push(out[7] >> 6);
        sp.push_packet(vec![0x02, 0x21, b'c', 0]);
        sp.write(&pad, 2, Dtvcc::Queued, &mut out);
        seqs.push(out[7] >> 6);
        assert_eq!(seqs, [0, 1, 2, 3, 0]);
    }
}
