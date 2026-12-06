//! A pure-Rust AC-3 and E-AC-3 encoder: ATSC A/52:2012, main body and Annex E, 48 kHz.
//!
//! ```text
//! 1536 samples/channel ─► transient detect ─► window + MDCT ─► rematrix (2/0)
//!   ─► exponents (strategy, D15/D25/D45, reuse) ─► parametric bit allocation (decoder-exact)
//!   ─► SNR offset search ─► quantize + group mantissas ─► pack syncframe, CRC1, CRC2
//! ```
//!
//! Sans-io: [`Encoder::encode_frame`] takes samples and returns bytes; there is no clock, file,
//! thread or global state. Each stage is a module with its own tests: [`bits`], [`crc`],
//! [`mdct`], [`transient`], [`exponents`], [`bitalloc`], [`quantize`], [`syntax`], and the
//! orchestration in [`encoder`]. [`parse`] reads frames back strictly and [`decode`] turns them
//! into PCM by the standard's equations, for tests.
//!
//! [`player`] is the decoder for players (the browser's virtual tuner, built for
//! `wasm32-unknown-unknown`): a stream of AC-3 or E-AC-3 bytes in, f32 PCM out, with coupling,
//! every AC-3 sample rate, a fast f32 IMDCT, the Lo/Ro downmix and dynamic range control, and
//! silence in place of a damaged frame. [`decode`] is its oracle in the tests.
//!
//! E-AC-3 ([`eac3`], [`Eac3Encoder`]) wraps the same audio blocks in the Annex E syntax: one
//! independent substream, six blocks per syncframe, so that it keeps the AC-3 frame grid, and a
//! bit rate free in steps of 0.5 kbit/s. [`Eac3SevenOneEncoder`] makes 7.1 as two substreams: a
//! 5.1 downmix in independent substream 0 and the four surrounds in a dependent substream
//! (A/53 Part 6 §10). [`AnyEncoder`] and [`AnyConfig`] hold any of them.
//!
//! For passthrough of AC-3 and E-AC-3 from the network, [`inspect`] cuts and checks untrusted
//! frames, and [`broadcast`] holds the rules a stream must meet on air.
//!
//! What the encoder does not use: coupling, delta bit allocation, dynamic range words, 1+1 mode,
//! and in E-AC-3 none of the Annex E tools (AHT, spectral extension, enhanced coupling,
//! transient pre-noise processing). Constants and rules carry the clause, table and page of
//! A/52:2012 they come from.
//!
//! ```
//! use tb_ac3::{AudioCodingMode, BitRate, Config, Encoder};
//! let cfg = Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps192).unwrap();
//! let mut enc = Encoder::new(cfg);
//! let silence = [0.0f32; 1536];
//! let frame = enc.encode_frame(&[&silence, &silence]).unwrap();
//! assert_eq!(frame.len(), 768);
//! ```
//!
//! ```
//! use tb_ac3::{AnyEncoder, AudioCodingMode, Eac3BitRate, Eac3Config};
//! let rate = Eac3BitRate::from_kbps(192).unwrap();
//! let cfg = Eac3Config::new(AudioCodingMode::STEREO, false, rate).unwrap();
//! let mut enc = AnyEncoder::new(cfg);
//! let silence = [0.0f32; 1536];
//! let frame = enc.encode_frame(&[&silence, &silence]).unwrap();
//! assert_eq!(tb_ac3::inspect::inspect(frame).unwrap().bit_rate, 192_000);
//! ```
#![forbid(unsafe_code)]

pub mod bitalloc;
pub mod bits;
pub mod broadcast;
pub mod config;
pub mod crc;
pub mod decode;
pub mod eac3;
pub mod encoder;
pub mod exponents;
pub mod inspect;
pub mod mdct;
pub mod parse;
pub mod player;
pub mod quantize;
pub mod syntax;
pub mod tables;
pub mod transient;

pub use config::{
    AnyConfig, AudioCodingMode, AudioProduction, Bandwidth, BandwidthCode, BitRate, BitstreamMode,
    CenterMixLevel, Codec, Config, ConfigBuilder, ConfigError, Dialnorm, DolbySurroundMode,
    MixLevel, RoomType, SampleRate, SurroundMixLevel,
};
pub use eac3::{
    Eac3BitRate, Eac3Config, Eac3ConfigBuilder, Eac3SevenOneBuilder, Eac3SevenOneConfig,
};
pub use encoder::{
    AnyEncoder, DELAY_SAMPLES, Eac3Encoder, Eac3SevenOneEncoder, Encoder, ExponentPlan, FrameStats,
    InputError, eac3_seven_one_silent_access_unit, eac3_silent_frame, silent_frame,
};
pub use tables::FRAME_SAMPLES;
