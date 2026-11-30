//! The control channel's messages and their binary form.
//!
//! One message is one `SOCK_SEQPACKET` datagram: a 12-byte header (magic `TBEN`, protocol
//! version, kind, payload length, all little-endian) and the payload. The datagram's length
//! must equal header plus payload exactly, and no message exceeds [`MAX_MESSAGE`] bytes.
//! Bulk data never travels here: pictures are in the frame pool, access units in the output
//! ring; the memfds of those two travel as `SCM_RIGHTS` next to `Configure` and `OutputRing`.
//!
//! Every field is range-checked as it is read, the same way as `tb_decoder_proto::wire`.

use crate::params::{PicStruct, RateCap, SessionParams, code};
use tb_decoder_proto::wire::SeccompMode;

/// First four bytes of every message.
pub const MAGIC: [u8; 4] = *b"TBEN";
/// Protocol version. Both sides refuse any other. 3: film mode (a session's `film`, a
/// picture's [`PicStruct`], echoed in its [`AuDesc`]).
pub const VERSION: u16 = 3;
/// Bytes of the header.
pub const HEADER_LEN: usize = 12;
/// Largest message, header included.
pub const MAX_MESSAGE: usize = 64 * 1024;
/// Most SEI messages with one picture.
pub const MAX_SEI: usize = 8;
/// Most payload bytes of one SEI message (captions at 60 Hz are about a hundred).
pub const MAX_SEI_BYTES: usize = 2048;
/// The SEI payload types a caller may attach: 4, `user_data_registered_itu_t_t35` (A/53
/// captions, AFD, bar data: SCTE 128-1 §8.1.1), and 5, `user_data_unregistered`. The others
/// are the encoder's own (buffering period, picture timing, recovery point) or change how a
/// decoder reads the stream.
pub const SEI_TYPES: [u8; 2] = [4, 5];

/// Why a message could not be encoded or decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    /// The datagram ended before a field.
    #[error("message truncated at offset {0}")]
    Short(usize),
    /// The first four bytes are not [`MAGIC`].
    #[error("bad magic")]
    Magic,
    /// The peer speaks another protocol version.
    #[error("protocol version {0}, expected {VERSION}")]
    Version(u16),
    /// The kind is unknown for this direction.
    #[error("unknown message kind {0}")]
    Kind(u16),
    /// The header's length disagrees with the datagram.
    #[error("payload length {declared} declared, {actual} received")]
    Length {
        /// From the header.
        declared: usize,
        /// Received.
        actual: usize,
    },
    /// A message is larger than [`MAX_MESSAGE`].
    #[error("message of {0} bytes exceeds the limit")]
    TooLarge(usize),
    /// A field has a value outside its range.
    #[error("field {field}: value {value} out of range")]
    Value {
        /// The field.
        field: &'static str,
        /// The value read (or the length, for a sequence).
        value: u64,
    },
    /// Bytes after the last field.
    #[error("{0} bytes after the message")]
    Trailing(usize),
}

/// Hidden test modes of the worker. Production configurations carry `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fault {
    /// Normal operation.
    None,
    /// Raise `SIGSEGV` on itself when this frame (counted from 1) arrives.
    CrashAfter(u32),
    /// Stop reading anything (sleep for ever) at this frame.
    HangAfter(u32),
    /// At this frame, announce an access unit outside the output ring.
    LieAfter(u32),
}

/// The first message to the worker; the frame pool's memfd is attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configure {
    /// What the system-call filter does to a call outside its list.
    pub seccomp: SeccompMode,
    /// Slots of the frame pool.
    pub slots: u16,
    /// Bytes of each slot (the pool is `slots × slot_bytes`).
    pub slot_bytes: u64,
    /// Test mode.
    pub fault: Fault,
}

/// One SEI message to attach to a picture: its `payloadType` and its payload bytes (without
/// emulation prevention: the encoder adds it).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Sei {
    /// `payloadType`, one of [`SEI_TYPES`].
    pub payload_type: u8,
    /// `payload_byte`s, at most [`MAX_SEI_BYTES`], at least one.
    pub payload: Vec<u8>,
}

/// A picture to encode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameIn {
    /// Number of the picture in this worker's session, from 0, consecutive.
    pub seq: u64,
    /// The pool slot that holds it.
    pub slot: u16,
    /// Code it as an IDR picture.
    pub idr: bool,
    /// The newest rate ticket at its submission (every `SetRate` up to it came before).
    pub ticket: u32,
    /// How it is displayed (`pic_struct`): one the session allows
    /// ([`SessionParams::allows`]).
    pub pic_struct: PicStruct,
    /// SEI messages to attach.
    pub sei: Vec<Sei>,
}

/// Messages to the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToWorker {
    /// Start-up, with the frame pool's memfd.
    Configure(Configure),
    /// The output ring's memfd is attached; it has this many bytes.
    OutputRing {
        /// Bytes.
        bytes: u64,
    },
    /// Open the session's encoder.
    Open {
        /// The session.
        params: SessionParams,
        /// The fullness of the decoder's buffer at the start, per mille of the buffer (1000:
        /// the mux's queue is empty).
        vbv_init_permille: u16,
        /// The newest rate ticket, whose cap `params.cap` is: the next `SetRate` is one more.
        ticket: u32,
    },
    /// A picture is in a slot.
    Frame(FrameIn),
    /// A new cap from the next picture on.
    SetRate {
        /// Its ticket (one more than the last).
        ticket: u32,
        /// The cap.
        cap: RateCap,
    },
    /// The parent has read the output ring up to this absolute position.
    Consumed {
        /// Position.
        upto: u64,
    },
    /// No more pictures: code every picture held back, then `Ended`.
    End,
    /// Heartbeat.
    Ping {
        /// Number.
        seq: u64,
    },
    /// Exit.
    Shutdown,
}

/// x264's picture types as reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PicType {
    /// I (an IDR picture is I).
    I,
    /// P.
    P,
    /// B used for reference (pyramid).
    BRef,
    /// B.
    B,
}

/// A coded picture in the output ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuDesc {
    /// The picture's `seq` (of its [`FrameIn`]).
    pub seq: u64,
    /// Absolute position in the output ring.
    pub pos: u64,
    /// Bytes (Annex B, access unit delimiter first).
    pub len: u32,
    /// An IDR picture.
    pub idr: bool,
    /// Its type.
    pub pic_type: PicType,
    /// Its quantizer, in hundredths (0 to 5100).
    pub qp_x100: u16,
    /// The ticket its `FrameIn` carried.
    pub ticket: u32,
    /// The newest ticket the encoder had applied when the picture came out: the picture was
    /// coded under this cap or an older one.
    pub ticket_eager: u32,
    /// The `pic_struct` the encoder wrote for it (that of its `FrameIn`).
    pub pic_struct: PicStruct,
}

/// Counters of a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkerStats {
    /// Pictures taken.
    pub frames: u64,
    /// Access units sent.
    pub aus: u64,
    /// Their bytes.
    pub bytes: u64,
    /// Warnings of the encoder (x264's log at warning level, VBV underflows among them).
    pub warnings: u64,
    /// Errors of the encoder's log.
    pub errors: u64,
}

/// Messages from the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromWorker {
    /// The worker runs (first message).
    Hello {
        /// Its pid in its namespace.
        pid: u32,
        /// `X264_BUILD` of the library it links.
        build: u32,
    },
    /// Initialized and locked down.
    Ready,
    /// The encoder is open.
    Opened {
        /// Pictures it holds back at most before the first comes out.
        latency_frames: u16,
        /// Reordering depth R: the decoding time of coded picture k is the presentation
        /// time of the picture submitted R before it (0, 1 or 2).
        reorder: u8,
        /// `profile_idc` of the stream.
        profile_idc: u8,
        /// `level_idc` of the stream.
        level_idc: u8,
    },
    /// A slot is free again.
    Taken {
        /// The slot.
        slot: u16,
    },
    /// A coded picture.
    Au(AuDesc),
    /// Answer to `Ping`.
    Pong {
        /// Its number.
        seq: u64,
        /// Counters.
        stats: WorkerStats,
    },
    /// `End` is done: every picture has come out.
    Ended,
}

// ---------------------------------------------------------------------------------------------

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.at.checked_add(n).ok_or(WireError::Short(self.at))?;
        let s = self.b.get(self.at..end).ok_or(WireError::Short(self.at))?;
        self.at = end;
        Ok(s)
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.arr::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.arr()?))
    }
    fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
    fn bool(&mut self, field: &'static str) -> Result<bool, WireError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(bad(field, v)),
        }
    }
    fn finish(self) -> Result<(), WireError> {
        match self.b.len() - self.at {
            0 => Ok(()),
            n => Err(WireError::Trailing(n)),
        }
    }
}

fn bad(field: &'static str, value: impl Into<u64>) -> WireError {
    WireError::Value {
        field,
        value: value.into(),
    }
}

struct Writer<'a> {
    b: &'a mut Vec<u8>,
}

impl Writer<'_> {
    fn u8(&mut self, v: u8) {
        self.b.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
}

/// Writes the header with a placeholder length; [`end`] fills it in.
fn begin(out: &mut Vec<u8>, kind: u16) {
    out.clear();
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
}

fn end(out: &mut [u8]) -> Result<(), WireError> {
    if out.len() > MAX_MESSAGE {
        return Err(WireError::TooLarge(out.len()));
    }
    let n = u32::try_from(out.len() - HEADER_LEN).map_err(|_| WireError::TooLarge(out.len()))?;
    if let Some(l) = out.get_mut(8..12) {
        l.copy_from_slice(&n.to_le_bytes());
    }
    Ok(())
}

/// The kind and payload of a datagram, after the header's checks.
fn open(b: &[u8]) -> Result<(u16, Reader<'_>), WireError> {
    if b.len() > MAX_MESSAGE {
        return Err(WireError::TooLarge(b.len()));
    }
    let mut r = Reader { b, at: 0 };
    if r.arr::<4>()? != MAGIC {
        return Err(WireError::Magic);
    }
    let v = r.u16()?;
    if v != VERSION {
        return Err(WireError::Version(v));
    }
    let kind = r.u16()?;
    let declared = r.u32()? as usize;
    let actual = b.len() - HEADER_LEN;
    if declared != actual {
        return Err(WireError::Length { declared, actual });
    }
    Ok((kind, r))
}

mod kind {
    pub const CONFIGURE: u16 = 1;
    pub const OUTPUT_RING: u16 = 2;
    pub const OPEN: u16 = 3;
    pub const FRAME: u16 = 4;
    pub const SET_RATE: u16 = 5;
    pub const CONSUMED: u16 = 6;
    pub const END: u16 = 7;
    pub const PING: u16 = 8;
    pub const SHUTDOWN: u16 = 9;

    pub const HELLO: u16 = 64;
    pub const READY: u16 = 65;
    pub const OPENED: u16 = 66;
    pub const TAKEN: u16 = 67;
    pub const AU: u16 = 68;
    pub const PONG: u16 = 69;
    pub const ENDED: u16 = 70;
}

fn seccomp_to(m: SeccompMode) -> u8 {
    match m {
        SeccompMode::Off => 0,
        SeccompMode::Errno => 1,
        SeccompMode::Kill => 2,
    }
}

fn seccomp(c: u8) -> Result<SeccompMode, WireError> {
    Ok(match c {
        0 => SeccompMode::Off,
        1 => SeccompMode::Errno,
        2 => SeccompMode::Kill,
        v => return Err(bad("seccomp", v)),
    })
}

fn write_fault(w: &mut Writer<'_>, f: Fault) {
    let (k, n) = match f {
        Fault::None => (0, 0),
        Fault::CrashAfter(n) => (1, n),
        Fault::HangAfter(n) => (2, n),
        Fault::LieAfter(n) => (3, n),
    };
    w.u8(k);
    w.u32(n);
}

fn read_fault(r: &mut Reader<'_>) -> Result<Fault, WireError> {
    let (k, n) = (r.u8()?, r.u32()?);
    Ok(match k {
        0 => Fault::None,
        1 => Fault::CrashAfter(n),
        2 => Fault::HangAfter(n),
        3 => Fault::LieAfter(n),
        v => return Err(bad("fault", v)),
    })
}

fn write_cap(w: &mut Writer<'_>, c: &RateCap) {
    w.u64(c.max_bps);
    w.u64(c.vbv_bits);
}

fn read_cap(r: &mut Reader<'_>) -> Result<RateCap, WireError> {
    Ok(RateCap {
        max_bps: r.u64()?,
        vbv_bits: r.u64()?,
    })
}

fn write_params(w: &mut Writer<'_>, p: &SessionParams) {
    w.u8(code::backend_to(p.backend));
    w.u32(p.width);
    w.u32(p.height);
    w.u8(p.rate.code());
    w.u8(code::scan_to(p.scan));
    w.u8(code::aspect_to(p.aspect));
    match p.color {
        None => {
            w.bool(false);
            w.u8(0);
            w.u8(0);
            w.u8(0);
        }
        Some(c) => {
            w.bool(true);
            w.u8(c.primaries);
            w.u8(c.transfer);
            w.u8(c.matrix);
        }
    }
    w.u8(code::preset_to(p.preset));
    w.u8(p.threads);
    w.u16(p.idr_interval);
    w.u16(p.idr_phase);
    write_cap(w, &p.cap);
    write_cap(w, &p.ceiling);
    w.u8(p.crf);
    w.bool(p.hrd);
    w.u16(u16::try_from(p.max_latency_ms).unwrap_or(u16::MAX));
    w.bool(p.film);
}

fn read_params(r: &mut Reader<'_>) -> Result<SessionParams, WireError> {
    let backend = code::backend(r.u8()?)?;
    let (width, height) = (r.u32()?, r.u32()?);
    let rate = code::rate(r.u8()?)?;
    let scan = code::scan(r.u8()?)?;
    let aspect = code::aspect(r.u8()?)?;
    let has_color = r.bool("color")?;
    let (pr, tr, mx) = (r.u8()?, r.u8()?, r.u8()?);
    let color = has_color.then_some(crate::params::Color {
        primaries: pr,
        transfer: tr,
        matrix: mx,
    });
    let preset = code::preset(r.u8()?)?;
    let threads = r.u8()?;
    let idr_interval = r.u16()?;
    let idr_phase = r.u16()?;
    let cap = read_cap(r)?;
    let ceiling = read_cap(r)?;
    let crf = r.u8()?;
    let hrd = r.bool("hrd")?;
    let max_latency_ms = u64::from(r.u16()?);
    let film = r.bool("film")?;
    let p = SessionParams {
        backend,
        width,
        height,
        rate,
        scan,
        aspect,
        color,
        preset,
        threads,
        idr_interval,
        idr_phase,
        cap,
        ceiling,
        crf,
        hrd,
        max_latency_ms,
        film,
    };
    // a session that does not check is refused at the wire: neither side opens one
    if p.check().is_err() {
        return Err(bad("params", 0u8));
    }
    Ok(p)
}

/// Checks an SEI message's type and length.
pub fn check_sei(s: &Sei) -> Result<(), WireError> {
    if !SEI_TYPES.contains(&s.payload_type) {
        return Err(bad("sei type", s.payload_type));
    }
    if s.payload.is_empty() || s.payload.len() > MAX_SEI_BYTES {
        return Err(bad("sei length", s.payload.len() as u64));
    }
    Ok(())
}

fn pic_struct(c: u8) -> Result<PicStruct, WireError> {
    PicStruct::from_code(c).ok_or(bad("pic_struct", c))
}

fn pic_type_to(t: PicType) -> u8 {
    match t {
        PicType::I => 0,
        PicType::P => 1,
        PicType::BRef => 2,
        PicType::B => 3,
    }
}

fn pic_type(c: u8) -> Result<PicType, WireError> {
    Ok(match c {
        0 => PicType::I,
        1 => PicType::P,
        2 => PicType::BRef,
        3 => PicType::B,
        v => return Err(bad("pic_type", v)),
    })
}

impl ToWorker {
    /// The datagram of this message, in `out` (cleared first).
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        let k = match self {
            Self::Configure(_) => kind::CONFIGURE,
            Self::OutputRing { .. } => kind::OUTPUT_RING,
            Self::Open { .. } => kind::OPEN,
            Self::Frame(_) => kind::FRAME,
            Self::SetRate { .. } => kind::SET_RATE,
            Self::Consumed { .. } => kind::CONSUMED,
            Self::End => kind::END,
            Self::Ping { .. } => kind::PING,
            Self::Shutdown => kind::SHUTDOWN,
        };
        begin(out, k);
        let mut w = Writer { b: out };
        match self {
            Self::Configure(c) => {
                w.u8(seccomp_to(c.seccomp));
                w.u16(c.slots);
                w.u64(c.slot_bytes);
                write_fault(&mut w, c.fault);
            }
            Self::OutputRing { bytes } => w.u64(*bytes),
            Self::Open {
                params,
                vbv_init_permille,
                ticket,
            } => {
                write_params(&mut w, params);
                w.u16(*vbv_init_permille);
                w.u32(*ticket);
            }
            Self::Frame(f) => {
                if f.sei.len() > MAX_SEI {
                    return Err(bad("sei count", f.sei.len() as u64));
                }
                w.u64(f.seq);
                w.u16(f.slot);
                w.bool(f.idr);
                w.u32(f.ticket);
                w.u8(f.pic_struct.code());
                w.u8(f.sei.len() as u8);
                for s in &f.sei {
                    check_sei(s)?;
                    w.u8(s.payload_type);
                    w.u16(s.payload.len() as u16);
                    w.b.extend_from_slice(&s.payload);
                }
            }
            Self::SetRate { ticket, cap } => {
                w.u32(*ticket);
                write_cap(&mut w, cap);
            }
            Self::Consumed { upto } => w.u64(*upto),
            Self::Ping { seq } => w.u64(*seq),
            Self::End | Self::Shutdown => {}
        }
        end(out)
    }

    /// The message in a datagram.
    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        let (k, mut r) = open(b)?;
        let m = match k {
            kind::CONFIGURE => {
                let seccomp = seccomp(r.u8()?)?;
                let slots = r.u16()?;
                let slot_bytes = r.u64()?;
                let fault = read_fault(&mut r)?;
                if slots == 0 || slot_bytes == 0 {
                    return Err(bad("pool", 0u8));
                }
                Self::Configure(Configure {
                    seccomp,
                    slots,
                    slot_bytes,
                    fault,
                })
            }
            kind::OUTPUT_RING => Self::OutputRing { bytes: r.u64()? },
            kind::OPEN => {
                let params = read_params(&mut r)?;
                let v = r.u16()?;
                if v == 0 || v > 1000 {
                    return Err(bad("vbv_init", v));
                }
                Self::Open {
                    params,
                    vbv_init_permille: v,
                    ticket: r.u32()?,
                }
            }
            kind::FRAME => {
                let seq = r.u64()?;
                let slot = r.u16()?;
                let idr = r.bool("idr")?;
                let ticket = r.u32()?;
                let pic_struct = pic_struct(r.u8()?)?;
                let n = usize::from(r.u8()?);
                if n > MAX_SEI {
                    return Err(bad("sei count", n as u64));
                }
                let mut sei = Vec::with_capacity(n);
                for _ in 0..n {
                    let payload_type = r.u8()?;
                    let len = usize::from(r.u16()?);
                    let s = Sei {
                        payload_type,
                        payload: r.take(len)?.to_vec(),
                    };
                    check_sei(&s)?;
                    sei.push(s);
                }
                Self::Frame(FrameIn {
                    seq,
                    slot,
                    idr,
                    ticket,
                    pic_struct,
                    sei,
                })
            }
            kind::SET_RATE => Self::SetRate {
                ticket: r.u32()?,
                cap: read_cap(&mut r)?,
            },
            kind::CONSUMED => Self::Consumed { upto: r.u64()? },
            kind::END => Self::End,
            kind::PING => Self::Ping { seq: r.u64()? },
            kind::SHUTDOWN => Self::Shutdown,
            k => return Err(WireError::Kind(k)),
        };
        r.finish()?;
        Ok(m)
    }
}

impl FromWorker {
    /// The datagram of this message, in `out` (cleared first).
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        let k = match self {
            Self::Hello { .. } => kind::HELLO,
            Self::Ready => kind::READY,
            Self::Opened { .. } => kind::OPENED,
            Self::Taken { .. } => kind::TAKEN,
            Self::Au(_) => kind::AU,
            Self::Pong { .. } => kind::PONG,
            Self::Ended => kind::ENDED,
        };
        begin(out, k);
        let mut w = Writer { b: out };
        match self {
            Self::Hello { pid, build } => {
                w.u32(*pid);
                w.u32(*build);
            }
            Self::Opened {
                latency_frames,
                reorder,
                profile_idc,
                level_idc,
            } => {
                w.u16(*latency_frames);
                w.u8(*reorder);
                w.u8(*profile_idc);
                w.u8(*level_idc);
            }
            Self::Taken { slot } => w.u16(*slot),
            Self::Au(a) => {
                w.u64(a.seq);
                w.u64(a.pos);
                w.u32(a.len);
                w.bool(a.idr);
                w.u8(pic_type_to(a.pic_type));
                w.u16(a.qp_x100);
                w.u32(a.ticket);
                w.u32(a.ticket_eager);
                w.u8(a.pic_struct.code());
            }
            Self::Pong { seq, stats } => {
                w.u64(*seq);
                w.u64(stats.frames);
                w.u64(stats.aus);
                w.u64(stats.bytes);
                w.u64(stats.warnings);
                w.u64(stats.errors);
            }
            Self::Ready | Self::Ended => {}
        }
        end(out)
    }

    /// The message in a datagram: every field range-checked (what the state allows is the
    /// session's business, [`crate::session`]).
    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        let (k, mut r) = open(b)?;
        let m = match k {
            kind::HELLO => Self::Hello {
                pid: r.u32()?,
                build: r.u32()?,
            },
            kind::READY => Self::Ready,
            kind::OPENED => Self::Opened {
                latency_frames: r.u16()?,
                reorder: r.u8()?,
                profile_idc: r.u8()?,
                level_idc: r.u8()?,
            },
            kind::TAKEN => Self::Taken { slot: r.u16()? },
            kind::AU => {
                let a = AuDesc {
                    seq: r.u64()?,
                    pos: r.u64()?,
                    len: r.u32()?,
                    idr: r.bool("idr")?,
                    pic_type: pic_type(r.u8()?)?,
                    qp_x100: r.u16()?,
                    ticket: r.u32()?,
                    ticket_eager: r.u32()?,
                    pic_struct: pic_struct(r.u8()?)?,
                };
                if a.qp_x100 > 5100 {
                    return Err(bad("qp", a.qp_x100));
                }
                Self::Au(a)
            }
            kind::PONG => Self::Pong {
                seq: r.u64()?,
                stats: WorkerStats {
                    frames: r.u64()?,
                    aus: r.u64()?,
                    bytes: r.u64()?,
                    warnings: r.u64()?,
                    errors: r.u64()?,
                },
            },
            kind::ENDED => Self::Ended,
            k => return Err(WireError::Kind(k)),
        };
        r.finish()?;
        Ok(m)
    }

    /// The message's name, for logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "Hello",
            Self::Ready => "Ready",
            Self::Opened { .. } => "Opened",
            Self::Taken { .. } => "Taken",
            Self::Au(_) => "Au",
            Self::Pong { .. } => "Pong",
            Self::Ended => "Ended",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::{FrameRate, Scan};

    fn params() -> SessionParams {
        SessionParams::new(
            1920,
            1080,
            FrameRate::Fps29_97,
            Scan::InterlacedTff,
            RateCap::with_standard_delay(10_000_000),
        )
    }

    fn round_to(m: ToWorker) {
        let mut b = Vec::new();
        m.encode(&mut b).unwrap();
        assert_eq!(ToWorker::decode(&b).unwrap(), m);
    }

    fn round_from(m: FromWorker) {
        let mut b = Vec::new();
        m.encode(&mut b).unwrap();
        assert_eq!(FromWorker::decode(&b).unwrap(), m);
    }

    #[test]
    fn every_message_round_trips() {
        round_to(ToWorker::Configure(Configure {
            seccomp: SeccompMode::Kill,
            slots: 4,
            slot_bytes: 3_110_400,
            fault: Fault::LieAfter(3),
        }));
        round_to(ToWorker::OutputRing { bytes: 1 << 22 });
        let mut p = params();
        p.color = Some(crate::params::Color::BT709);
        p.film = true;
        round_to(ToWorker::Open {
            params: p,
            vbv_init_permille: 1000,
            ticket: 4,
        });
        round_to(ToWorker::Frame(FrameIn {
            seq: 7,
            slot: 2,
            idr: true,
            ticket: 3,
            pic_struct: PicStruct::BottomTopBottom,
            sei: vec![
                Sei {
                    payload_type: 4,
                    payload: vec![0xb5, 0, 0x31, b'G', b'A', b'9', b'4'],
                },
                Sei {
                    payload_type: 5,
                    payload: vec![0; MAX_SEI_BYTES],
                },
            ],
        }));
        round_to(ToWorker::SetRate {
            ticket: 9,
            cap: RateCap::with_standard_delay(4_000_000),
        });
        round_to(ToWorker::Consumed { upto: 99 });
        round_to(ToWorker::End);
        round_to(ToWorker::Ping { seq: 5 });
        round_to(ToWorker::Shutdown);
        round_from(FromWorker::Hello { pid: 2, build: 165 });
        round_from(FromWorker::Ready);
        round_from(FromWorker::Opened {
            latency_frames: 15,
            reorder: 2,
            profile_idc: 100,
            level_idc: 40,
        });
        round_from(FromWorker::Taken { slot: 1 });
        round_from(FromWorker::Au(AuDesc {
            seq: 4,
            pos: 1000,
            len: 5000,
            idr: false,
            pic_type: PicType::BRef,
            qp_x100: 2600,
            ticket: 1,
            ticket_eager: 2,
            pic_struct: PicStruct::Triple,
        }));
        round_from(FromWorker::Pong {
            seq: 3,
            stats: WorkerStats {
                frames: 1,
                aus: 2,
                bytes: 3,
                warnings: 4,
                errors: 5,
            },
        });
        round_from(FromWorker::Ended);
    }

    #[test]
    fn malformed_datagrams_are_refused() {
        let mut b = Vec::new();
        FromWorker::Taken { slot: 1 }.encode(&mut b).unwrap();
        // every truncation
        for n in 0..b.len() {
            assert!(FromWorker::decode(&b[..n]).is_err(), "{n}");
        }
        // a trailing byte (with the length adjusted, and without)
        let mut t = b.clone();
        t.push(0);
        assert!(FromWorker::decode(&t).is_err());
        t[8] += 1;
        assert!(matches!(
            FromWorker::decode(&t),
            Err(WireError::Trailing(1))
        ));
        // magic, version, kind
        let mut m = b.clone();
        m[0] = b'X';
        assert_eq!(FromWorker::decode(&m), Err(WireError::Magic));
        let mut v = b.clone();
        v[4] = 9;
        assert!(matches!(FromWorker::decode(&v), Err(WireError::Version(_))));
        let mut k = b.clone();
        k[6] = 3; // a kind of the other direction
        assert!(matches!(FromWorker::decode(&k), Err(WireError::Kind(3))));
        // an oversized datagram
        assert!(FromWorker::decode(&vec![0; MAX_MESSAGE + 1]).is_err());
    }

    #[test]
    fn hostile_field_values_are_refused() {
        let au = AuDesc {
            seq: 0,
            pos: 0,
            len: 1,
            idr: true,
            pic_type: PicType::I,
            qp_x100: 5101,
            ticket: 0,
            ticket_eager: 0,
            pic_struct: PicStruct::Frame,
        };
        let mut b = Vec::new();
        FromWorker::Au(au).encode(&mut b).unwrap();
        assert!(FromWorker::decode(&b).is_err());
        FromWorker::Au(AuDesc { qp_x100: 0, ..au })
            .encode(&mut b)
            .unwrap();
        let ok = b.clone();
        assert!(FromWorker::decode(&ok).is_ok());
        // a boolean that is not 0 or 1, a picture type out of range
        let idr_at = HEADER_LEN + 8 + 8 + 4;
        b[idr_at] = 2;
        assert!(FromWorker::decode(&b).is_err());
        let mut b = ok.clone();
        b[idr_at + 1] = 4;
        assert!(FromWorker::decode(&b).is_err());
        // pic_struct: a field (1, 2) or a reserved value (9 to 15) is no frame's
        let ps_at = ok.len() - 1;
        for v in [1u8, 2, 9, 15, 255] {
            let mut b = ok.clone();
            b[ps_at] = v;
            assert!(FromWorker::decode(&b).is_err(), "pic_struct {v}");
        }
        for p in PicStruct::ALL {
            let mut b = ok.clone();
            b[ps_at] = p.code();
            assert!(FromWorker::decode(&b).is_ok(), "{p:?}");
        }
    }

    #[test]
    fn sei_is_bounded_and_typed() {
        let mut b = Vec::new();
        let frame = |sei| {
            ToWorker::Frame(FrameIn {
                seq: 0,
                slot: 0,
                idr: false,
                ticket: 0,
                pic_struct: PicStruct::TopBottom,
                sei,
            })
        };
        let s = |t, n| Sei {
            payload_type: t,
            payload: vec![1; n],
        };
        assert!(frame(vec![s(1, 4)]).encode(&mut b).is_err());
        assert!(frame(vec![s(4, 0)]).encode(&mut b).is_err());
        assert!(frame(vec![s(4, MAX_SEI_BYTES + 1)]).encode(&mut b).is_err());
        assert!(frame(vec![s(4, 1); MAX_SEI + 1]).encode(&mut b).is_err());
        frame(vec![s(4, 1); MAX_SEI]).encode(&mut b).unwrap();
        assert!(ToWorker::decode(&b).is_ok());
        // a count above the limit written by hand
        let at = HEADER_LEN + 8 + 2 + 1 + 4 + 1;
        b[at] = (MAX_SEI + 1) as u8;
        assert!(ToWorker::decode(&b).is_err());
    }

    #[test]
    fn an_open_that_does_not_check_is_refused() {
        let mut p = params();
        p.threads = 0;
        let mut b = Vec::new();
        ToWorker::Open {
            params: p,
            vbv_init_permille: 500,
            ticket: 0,
        }
        .encode(&mut b)
        .unwrap();
        assert!(ToWorker::decode(&b).is_err());
        ToWorker::Open {
            params: params(),
            vbv_init_permille: 0,
            ticket: 0,
        }
        .encode(&mut b)
        .unwrap();
        assert!(ToWorker::decode(&b).is_err());
    }
}
