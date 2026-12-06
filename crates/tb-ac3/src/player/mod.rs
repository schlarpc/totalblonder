//! A streaming AC-3 and E-AC-3 decoder for players: elementary-stream bytes in, interleaved f32
//! PCM out, with no thread, file, clock or `unsafe` (it builds for `wasm32-unknown-unknown`).
//!
//! ```
//! use tb_ac3::player::{Decoder, Options};
//! # use tb_ac3::{AudioCodingMode, BitRate, Config, Encoder};
//! # let mut enc = Encoder::new(Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps192).unwrap());
//! # let stream = enc.encode_frame(&[&[0.0f32; 1536], &[0.0f32; 1536]]).unwrap().to_vec();
//! let mut dec = Decoder::new(Options::default());
//! dec.push(&stream); // any number of bytes, cut anywhere
//! while let Some(out) = dec.pull() {
//!     assert_eq!((out.sample_rate, out.channels.len()), (48_000, 2));
//!     let _interleaved: &[f32] = out.samples; // L R L R …, 1536 frames per syncframe
//! }
//! ```
//!
//! # What it decodes
//!
//! AC-3 (A/52 main body) at 48, 44.1 and 32 kHz, every audio coding mode including 1+1, with
//! coupling, rematrixing, delta bit allocation, dither and block switching; the Annex D
//! alternate bit stream syntax (bsid 6) for its Lo/Ro mix levels. E-AC-3 (Annex E) independent
//! substream 0 with one to six blocks per frame, standard coupling and every other tool of the
//! AC-3 core. The transform is the FFT form of §7.9.4 in f32 (radix-2, 128 points for the
//! 512-sample transform, 64 for each 256-sample one). The frame decoder is
//! checked against [`crate::decode::ReferenceDecoder`], the f64 transcription of the standard
//! (`tests/player.rs`).
//!
//! Not decoded (the frame is reported [`FrameError::Unsupported`] and replaced with silence):
//! E-AC-3 adaptive hybrid transform, spectral extension and enhanced coupling, E-AC-3 reduced
//! sample rates (fscod 3), and bsid 9 and 10. Transient pre-noise processing is optional
//! post-processing (§E3.7) and is skipped.
//!
//! # E-AC-3 substreams
//!
//! Only independent substream 0 is decoded; dependent substreams and independent substreams
//! 1–7 are counted in [`Stats::ignored`] and dropped. For a 7.1 program (5.1 in substream 0 and
//! a dependent substream with the back surrounds, A/53 Part 6 §10) this plays the 5.1 core: the
//! independent substream is by rule a complete 5.1 mix of the program, the one a 5.1 decoder
//! plays (A/53 Part 6 §10.4.2; A/52 §E3.8.2), and the stereo downmix is made from it as from any
//! 5.1. Folding the dependent channels in would only matter for [`Output::Channels`] with more
//! than six speakers, which a browser player does not have.
//!
//! # Downmix ([`Output::Stereo`])
//!
//! Lo/Ro by A/52 §7.8.2: `Lo = L + clev·C + slev·Ls`, `Ro = R + clev·C + slev·Rs`; one surround
//! S goes to both at `slev·0.707` (−3 dB, §7.8.1), a lone center (1/0) to both at 0.707; 1+1 is
//! Ch1 left and Ch2 right (§7.8.1, dualmode "Stereo"). clev and slev are the stream's cmixlev
//! and surmixlev (Tables 5.9, 5.10; a reserved code reads as the intermediate level), replaced
//! by lorocmixlev and lorosurmixlev where the stream carries them (Annex D xbsi1 for bsid 6;
//! E-AC-3 mixing metadata, Table E1.2; Annex D §3.1.2); an E-AC-3 stream without them (Annex E
//! gives no default) uses the intermediate levels, −4.5 dB and −6 dB. The LFE channel is dropped, as in §7.8.2's two-channel equations (its mix is
//! optional, §7.8). Normalization (§7.8.1): every coefficient is divided by the larger of 1 and
//! the sum of the coefficients that make one output channel, so that no output sample exceeds
//! the largest input sample in magnitude: full-scale channels cannot clip the downmix. The
//! scale is per audio coding mode and mix level (§7.8.2 allows this in place of one worst-case
//! scale), so 2/0 plays unattenuated. Decoded PCM itself can exceed ±1 slightly (coding error,
//! §7.9.4 step 6), and so can a DRC boost; the decoder does not clip.
//!
//! [`Output::Channels`] gives every coded channel without mixing, in the stream's order (A/52
//! Table 5.8, LFE last), named by [`Decoded::channels`].
//!
//! # Dynamic range ([`Drc`])
//!
//! The default is line mode with the full dynrng values (§7.7.1): A/52 §7.7.1.1 says the
//! decoder "shall, by default, implement the compression characteristic indicated by the
//! dynrng values", and a browser has none of the restricted-range outputs (an RF modulator, a
//! hotel room or airline seat) that compr serves (§7.7.2.1). [`Drc::Line`] takes a cut and a
//! boost fraction, the partial compression of §7.7.1.2; [`Drc::Rf`] uses compr where a frame
//! has it and dynrng otherwise (§7.7.2.1); [`Drc::Off`] ignores both. In 1+1, dynrng2 and
//! compr2 act on Ch2. The gain scales the block's transform coefficients, so the transform's
//! overlap smooths it from block to block. E-AC-3 program scale factors (pgmscl, pgmscl2) are
//! applied too (§E2.3.1.13). Dialogue normalization (dialnorm) is left to the player's volume.
//!
//! # Damage
//!
//! [`Decoder::push`] takes bytes cut anywhere. The decoder finds a syncframe by its syncword, a
//! length from its header and a passing CRC; once locked it takes frames back to back. A frame
//! whose CRC fails, or that does not parse, or that uses a tool this decoder lacks, is reported
//! ([`Status::Concealed`]) and replaced with silence of its own length (256 samples per block,
//! at its sample rate as far as the header can be read, else the last one), and the overlap is
//! cleared, so the audio clock keeps running. When the bytes after a frame are not a syncframe,
//! the decoder searches again and the next frame starts from silence; the bytes it passes over
//! are counted in [`Stats::skipped_bytes`] and each loss of lock in [`Stats::resyncs`]. Bytes that are lost, not damaged, produce no
//! output: the caller's timestamps place the next frame.

mod bitalloc;
mod core;
mod imdct;
mod reader;

use crate::config::Codec;
use crate::crc;
use crate::inspect::{self, InspectError};
use crate::tables::words_five_eighths;
use reader::PAD;

/// Why a frame was not decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// The frame's length or CRC is wrong (A/52 §7.10.1, §E3.2).
    #[error("{0}")]
    Crc(InspectError),
    /// A field runs past the end of the frame.
    #[error("the audio blocks run past the end of the frame")]
    Truncated,
    /// A field holds a value the syntax forbids.
    #[error("invalid: {0}")]
    Invalid(&'static str),
    /// A coding tool this decoder does not implement.
    #[error("not supported: {0}")]
    Unsupported(&'static str),
}

/// What [`Decoder`] puts out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Output {
    /// Two channels, Lo/Ro (see the module documentation).
    #[default]
    Stereo,
    /// Every coded channel, unmixed.
    Channels,
}

/// Dynamic range control (A/52 §7.7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Drc {
    /// dynrng, each value scaled toward 0 dB by `cut` (values that attenuate) or `boost`
    /// (values that amplify), each a fraction in 0..=1 (§7.7.1.2, "Partial Compression").
    Line {
        /// Fraction of the attenuation applied.
        cut: f32,
        /// Fraction of the gain applied.
        boost: f32,
    },
    /// compr when the frame has it, else dynrng in full (§7.7.2).
    Rf,
    /// No dynamic range control: the full range of the program.
    Off,
}

impl Default for Drc {
    /// Line mode, in full (§7.7.1.1).
    fn default() -> Self {
        Drc::Line {
            cut: 1.0,
            boost: 1.0,
        }
    }
}

/// The gain of a dynrng code: `X0 X1 X2 . Y3..Y7` is `2^(X+1) · 0.1Y` with X a signed 3-bit
/// integer (A/52 §7.7.1.2, Table 7.29): −24.08 to +23.95 dB, 0 dB for code 0.
pub fn dynrng_gain(code: u8) -> f32 {
    let x = i32::from((code as i8) >> 5);
    let y = f32::from(code & 0x1f);
    (x as f32 + 1.0).exp2() * (32.0 + y) / 64.0
}

/// The gain of a compr code: `X0..X3 . Y4..Y7` is `2^(X+1) · 0.1Y` with X a signed 4-bit
/// integer (A/52 §7.7.2.2, Table 7.30): −48.16 to +47.89 dB.
pub fn compr_gain(code: u8) -> f32 {
    let x = i32::from((code as i8) >> 4);
    let y = f32::from(code & 0x0f);
    (x as f32 + 1.0).exp2() * (16.0 + y) / 32.0
}

impl Drc {
    /// The gain for a block with dynrng `dynrng` (0 when the stream has none) in a frame with
    /// compr `compr`.
    pub fn gain(self, dynrng: u8, compr: Option<u8>) -> f32 {
        match self {
            Drc::Off => 1.0,
            Drc::Rf => compr.map_or_else(|| dynrng_gain(dynrng), compr_gain),
            Drc::Line { cut, boost } => {
                // §7.7.1.2: dynrng as the signed fraction X0.X1X2Y3..Y7, times the fraction,
                // back to the same form (truncated toward zero).
                let c = dynrng as i8;
                let f = if c < 0 { cut } else { boost }.clamp(0.0, 1.0);
                let scaled = (f32::from(c) * f).trunc() as i8;
                dynrng_gain(scaled as u8)
            }
        }
    }
}

/// How the decoder runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// Stereo downmix or every channel.
    pub output: Output,
    /// Dynamic range control.
    pub drc: Drc,
    /// Dither for mantissas of zero bits where the stream asks for it (dithflag, A/52 §7.3.4).
    /// On by default, as the standard intends; off gives the exact zeros the reference decoder
    /// gives, for comparison.
    pub dither: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            output: Output::Stereo,
            drc: Drc::default(),
            dither: true,
        }
    }
}

/// An output channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Channel {
    /// Left.
    L,
    /// Center.
    C,
    /// Right.
    R,
    /// The one surround of 2/1 and 3/1.
    S,
    /// Left surround.
    Ls,
    /// Right surround.
    Rs,
    /// Low-frequency effects.
    Lfe,
    /// 1+1: the first mono program.
    Ch1,
    /// 1+1: the second mono program.
    Ch2,
}

/// The coded channels of acmod and lfeon, in the stream's order (A/52 Table 5.8).
fn layout(acmod: u8, lfeon: bool) -> &'static [Channel] {
    use Channel::*;
    const LAYOUTS: [[&[Channel]; 2]; 8] = [
        [&[Ch1, Ch2], &[Ch1, Ch2, Lfe]],
        [&[C], &[C, Lfe]],
        [&[L, R], &[L, R, Lfe]],
        [&[L, C, R], &[L, C, R, Lfe]],
        [&[L, R, S], &[L, R, S, Lfe]],
        [&[L, C, R, S], &[L, C, R, S, Lfe]],
        [&[L, R, Ls, Rs], &[L, R, Ls, Rs, Lfe]],
        [&[L, C, R, Ls, Rs], &[L, C, R, Ls, Rs, Lfe]],
    ];
    LAYOUTS[usize::from(acmod & 7)][usize::from(lfeon)]
}

const STEREO: &[Channel] = &[Channel::L, Channel::R];

/// The Lo/Ro downmix coefficients of each coded channel, `[left, right]`, normalized (see the
/// module documentation; A/52 §7.8.1, §7.8.2).
pub fn stereo_coefficients(acmod: u8, lfeon: bool, clev: f32, slev: f32) -> Vec<[f32; 2]> {
    const M3: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let mut m: Vec<[f32; 2]> = layout(acmod, lfeon)
        .iter()
        .map(|ch| match ch {
            Channel::L | Channel::Ch1 => [1.0, 0.0],
            Channel::R | Channel::Ch2 => [0.0, 1.0],
            Channel::C if acmod == 1 => [M3, M3],
            Channel::C => [clev, clev],
            Channel::S => [M3 * slev, M3 * slev],
            Channel::Ls => [slev, 0.0],
            Channel::Rs => [0.0, slev],
            Channel::Lfe => [0.0, 0.0],
        })
        .collect();
    let sum = |i: usize| m.iter().map(|c| c[i].abs()).sum::<f32>();
    let k = sum(0).max(sum(1)).max(1.0);
    for c in &mut m {
        c[0] /= k;
        c[1] /= k;
    }
    m
}

/// Whether the decoder decoded the frame or put silence in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Decoded.
    Decoded,
    /// Silence of the frame's length in place of a frame that could not be decoded.
    Concealed(FrameError),
}

/// The PCM of one syncframe.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decoded<'a> {
    /// Samples per second per channel.
    pub sample_rate: u32,
    /// The channels, in the order they are interleaved.
    pub channels: &'static [Channel],
    /// Interleaved samples: `frames() × channels.len()`.
    pub samples: &'a [f32],
    /// Decoded or concealed.
    pub status: Status,
}

impl Decoded<'_> {
    /// Samples per channel.
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.len().max(1)
    }
}

/// Counts since the decoder was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Syncframes decoded.
    pub decoded: u64,
    /// Syncframes replaced with silence.
    pub concealed: u64,
    /// E-AC-3 frames of substreams other than independent substream 0, dropped.
    pub ignored: u64,
    /// Bytes passed over while searching for a syncframe.
    pub skipped_bytes: u64,
    /// Times the decoder lost the frame sequence and searched again.
    pub resyncs: u64,
}

/// Checks the length and CRCs of a syncframe (A/52 §7.10.1 for AC-3, crc1 at the 5/8 point and
/// crc2 at the end; §E3.2 for E-AC-3, one at the end) with the table-driven CRC.
fn check_crc(frame: &[u8]) -> Result<(), InspectError> {
    let length = inspect::frame_length(frame)?;
    if frame.len() != length.bytes {
        return Err(InspectError::Length {
            expected: length.bytes,
            got: frame.len(),
        });
    }
    let after_sync = frame.get(2..).unwrap_or_default();
    if length.codec == Codec::Ac3 {
        let p58 = words_five_eighths((length.bytes / 2) as u32) as usize * 2;
        if crc::update(0, frame.get(2..p58).unwrap_or_default()) != 0 {
            return Err(InspectError::Crc1);
        }
    }
    if crc::update(0, after_sync) != 0 {
        return Err(match length.codec {
            Codec::Ac3 => InspectError::Crc2,
            Codec::Eac3 => InspectError::Crc,
        });
    }
    Ok(())
}

/// A streaming decoder: see the module documentation.
#[derive(Debug, Clone)]
pub struct Decoder {
    opts: Options,
    buf: Vec<u8>,
    start: usize,
    locked: bool,
    sub: Box<core::Substream>,
    frame: Vec<u8>,
    out: Vec<f32>,
    stats: Stats,
    rate: u32,
    channels: &'static [Channel],
    status: Status,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new(Options::default())
    }
}

impl Decoder {
    /// A decoder with silent history and an empty buffer.
    pub fn new(opts: Options) -> Self {
        Self {
            opts,
            buf: Vec::new(),
            start: 0,
            locked: false,
            sub: Box::default(),
            frame: Vec::new(),
            out: Vec::new(),
            stats: Stats::default(),
            rate: 48_000,
            channels: STEREO,
            status: Status::Decoded,
        }
    }

    /// The options in use.
    pub fn options(&self) -> Options {
        self.opts
    }

    /// Changes the options from the next frame on.
    pub fn set_options(&mut self, opts: Options) {
        self.opts = opts;
    }

    /// The counts so far.
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Drops the buffered bytes and the overlap (after a seek or a change of stream).
    pub fn reset(&mut self) {
        self.buf.clear();
        self.start = 0;
        self.locked = false;
        self.sub.reset();
    }

    /// Appends bytes of an elementary stream: AC-3 or E-AC-3 syncframes back to back, cut
    /// anywhere (a PES payload, a file, a socket's reads).
    pub fn push(&mut self, data: &[u8]) {
        if self.start > 0 && self.start >= self.buf.len() / 2 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// The next decoded (or concealed) syncframe from the bytes pushed so far, or `None` when
    /// no whole frame is buffered. Frames that make no output (other substreams) are passed
    /// over.
    pub fn pull(&mut self) -> Option<Decoded<'_>> {
        loop {
            let avail = self.buf.get(self.start..).unwrap_or_default();
            if !self.locked {
                match find_frame(avail) {
                    Search::Found { skip } => {
                        self.stats.skipped_bytes += skip as u64;
                        self.start += skip;
                        self.locked = true;
                    }
                    Search::Wait { skip } => {
                        self.stats.skipped_bytes += skip as u64;
                        self.start += skip;
                        return None;
                    }
                }
                continue;
            }
            let len = match inspect::frame_length(avail) {
                Ok(l) => l.bytes,
                Err(InspectError::Truncated { .. }) => return None,
                Err(_) => {
                    self.locked = false;
                    self.stats.resyncs += 1;
                    self.sub.reset();
                    continue;
                }
            };
            if avail.len() < len {
                return None;
            }
            self.frame.clear();
            self.frame.extend_from_slice(&avail[..len]);
            self.frame.extend_from_slice(&[0u8; PAD]);
            self.start += len;
            if self.decode_buffered(len) {
                return Some(self.decoded_view());
            }
        }
    }

    /// Decodes one syncframe given whole (from a demultiplexer that already cuts frames, or
    /// [`inspect::frames`]). `None` for a frame of another E-AC-3 substream.
    pub fn decode_frame(&mut self, frame: &[u8]) -> Option<Decoded<'_>> {
        self.frame.clear();
        self.frame.extend_from_slice(frame);
        self.frame.extend_from_slice(&[0u8; PAD]);
        self.decode_buffered(frame.len())
            .then(|| self.decoded_view())
    }

    fn decoded_view(&self) -> Decoded<'_> {
        Decoded {
            sample_rate: self.rate,
            channels: self.channels,
            samples: &self.out,
            status: self.status,
        }
    }

    /// Decodes `self.frame[..len]` into `self.out`; false when the frame makes no output.
    fn decode_buffered(&mut self, len: usize) -> bool {
        let frame = self.frame.get(..len).unwrap_or_default();
        let head = inspect::read_info(frame).ok();
        if let Some(i) = head
            && !i.starts_access_unit()
        {
            self.stats.ignored += 1;
            return false;
        }
        let result = check_crc(frame).map_err(FrameError::Crc).and_then(|()| {
            self.sub
                .decode(&self.frame, len, self.opts.drc, self.opts.dither)
        });
        match result {
            Ok(info) => {
                self.stats.decoded += 1;
                self.status = Status::Decoded;
                self.rate = info.sample_rate;
                self.mix(&info);
            }
            Err(e) => {
                self.stats.concealed += 1;
                self.status = Status::Concealed(e);
                self.sub.reset();
                let blocks = head.map_or(6, |h| usize::from(h.blocks));
                if let Some(h) = head {
                    self.rate = h.sample_rate;
                    if self.opts.output == Output::Channels {
                        self.channels = layout(h.acmod, h.lfeon);
                    }
                }
                if self.opts.output == Output::Stereo {
                    self.channels = STEREO;
                }
                self.out.clear();
                self.out.resize(blocks * 256 * self.channels.len(), 0.0);
            }
        }
        true
    }

    fn mix(&mut self, info: &core::FrameInfo) {
        let n = info.blocks * 256;
        let nch = info.channels();
        let pcm = &self.sub.pcm;
        self.out.clear();
        match self.opts.output {
            Output::Channels => {
                self.channels = layout(info.acmod, info.lfeon);
                self.out.reserve(n * nch);
                for i in 0..n {
                    for ch in pcm.iter().take(nch) {
                        self.out.push(ch[i]);
                    }
                }
            }
            Output::Stereo => {
                self.channels = STEREO;
                let m = stereo_coefficients(info.acmod, info.lfeon, info.clev, info.slev);
                self.out.resize(n * 2, 0.0);
                for (ch, c) in pcm.iter().zip(&m) {
                    if c[0] == 0.0 && c[1] == 0.0 {
                        continue;
                    }
                    for (o, &s) in self.out.as_chunks_mut::<2>().0.iter_mut().zip(&ch[..n]) {
                        o[0] += c[0] * s;
                        o[1] += c[1] * s;
                    }
                }
            }
        }
    }
}

enum Search {
    /// A frame whose CRC passes starts `skip` bytes in.
    Found { skip: usize },
    /// No frame yet: the first `skip` bytes cannot start one.
    Wait { skip: usize },
}

/// Searches `data` for a syncword whose header gives a length and whose frame passes its CRC.
fn find_frame(data: &[u8]) -> Search {
    let mut i = 0;
    while i + 1 < data.len() {
        if data[i] != 0x0B || data[i + 1] != 0x77 {
            i += 1;
            continue;
        }
        let rest = &data[i..];
        match inspect::frame_length(rest) {
            Ok(l) if rest.len() >= l.bytes => {
                if check_crc(&rest[..l.bytes]).is_ok() {
                    return Search::Found { skip: i };
                }
            }
            Ok(_) | Err(InspectError::Truncated { .. }) => return Search::Wait { skip: i },
            Err(_) => {}
        }
        i += 1;
    }
    Search::Wait { skip: i }
}
