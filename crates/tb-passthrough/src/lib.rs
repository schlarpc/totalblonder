//! Verified passthrough: a program's input goes on air as it came, when and only while it is
//! compliant with every rule this crate and the verifiers know.
//!
//! The crate is sans-io: time is an argument (27 MHz ticks, as everywhere in the server), and
//! every result is plain data the server executes. Input is untrusted: nothing panics, memory
//! is bounded (a group is capped in bytes and access units, buffers in bytes), and every
//! loop is bounded by its input.
//!
//! # The design
//!
//! 1. **The configured codec and format class are on air.** A stream passes only if its codec
//!    is the program's (or the track's) and its picture format is in the program's class:
//!    the same scan, frame rate and line count, and a raster the cable format table allows
//!    for them (MPEG-2: SCTE 43 Table 3, so 720×480 passes on a 704×480 program; H.264: the
//!    program's size). So the PMT never changes at a switch. Otherwise the program is
//!    transcoded and the gate says so once ([`Mode::Ineligible`]).
//! 2. **Verified release, group by group.** Access units are held. A group of pictures (from
//!    one random access point to the next) is released only after all of it has arrived and
//!    every check has passed. A group that fails, or that is not complete by its deadline, is
//!    never released: from it on, the encoder feeds the program and the held access units go
//!    to the decoder. The hold is a fixed latency ([`GateConfig::latency`], 4 s) that the
//!    server applies to an opted-in program all the time, so a switch never moves the
//!    timeline.
//! 3. **Our timeline.** Output times never come from the input. Pictures are stamped on the
//!    program's grid from an anchor, by picture order and field counts (H.262 Annex C for
//!    MPEG-2, `tb_h264::order::PictureClock` for H.264); audio frames every 32 ms. Input
//!    timestamps only detect gaps ([`Rule::Timestamps`], [`Rule::AudioContinuity`]), and the
//!    producer's clock shows as the hold growing deeper or shallower. When it leaves its
//!    bounds the gate *slips*: it ends passthrough (a short excursion through the encoder,
//!    whose path drops or repeats pictures) and anchors anew. This is the video analog of the
//!    mapper's locked session (`tb_timeline::MapperConfig::lock`), which keeps a rate of
//!    exactly 1 and moves by a whole picture when the depth has moved; here the move is a
//!    slip, because coded pictures cannot be dropped or repeated. The program's map has one
//!    owner ([`ProgramMap`]: the video gate's run map, else the input's mapper's), defined
//!    once the input is on air whatever the video does; the audio gates anchor on it and keep
//!    their anchor while their sound is within ATSC IS-191's lip-sync window of it
//!    ([`Rule::AudioSync`]).
//! 4. **Switching is a stream change** (SPEC §12.1): the old stream ends cleanly, no byte of
//!    the new one enters the decoder's buffers before the old one's last decoding time, and
//!    the new one starts at a random access point with new multiplexer parameters, a start
//!    delay after that ([`SwitchPlan`], [`MuxParams`], [`encoder_start`]). Audio switches at
//!    any frame boundary ([`AudioSwitch`]).
//! 5. **Rate claims.** The gate knows the sizes and decoding times of what it releases, so it
//!    gives the rate the multiplexer needs as a claim ([`RateClaim`], [`VideoGate::claim_at`])
//!    that rises at least [`GateConfig::claim_notice`] before an access unit may enter the
//!    multiplexer and falls when the last access unit that needed it has been delivered. It
//!    never exceeds the program's ceiling: a stream that would need more is refused
//!    ([`Rule::RateCeiling`]).
//!
//! # Scope of the checks
//!
//! - MPEG-2: `tb_m2v_verify::StreamVerifier`, down to the macroblocks, group by group with
//!   the sequence's state carried (rules S1 to S3 block; S4 is advice). Field pictures are
//!   refused ([`Rule::M2vFieldPictures`]). A coded vbv_delay is checked against the picture
//!   sizes and bit_rate (H.262 Annex C.3.1, [`Rule::M2vVbvDelay`]) and passes, unless the
//!   target is strict ([`VbvDelay`], [`Rule::M2vVbvStrict`]).
//! - H.264: `tb_h264::verify::Verifier` on the repackaged access units (what would go on
//!   air): headers, structure, timing and the HRD; no entropy decoding.
//! - AC-3 and E-AC-3: `tb_ac3::inspect` (framing, header facts, CRCs),
//!   `tb_ac3::broadcast::check`, and what the track's PMT descriptor says ([`Described`]).
//! - Loudness (A/53-5 §5.5: dialnorm states the content's loudness): measured by default
//!   from the track's decoded sound, which the server gives the gate
//!   ([`AudioGate::measure`], [`loudness`]: BS.1770-4, A/85's ±2 dB); or a fixed value or
//!   range the operator trusts for the input ([`DialnormPolicy`]).
//!
//! # Use, for one program
//!
//! ```text
//! video = VideoGate::new("video", target, cfg)?;   audio[i] = AudioGate::new(..)?;
//! on InputEvent::Streams:  video.start(now, &info);  audio[i].start(now, &info_i)
//! on InputEvent::Packet:   video.push(now, &packet, arrival, after_loss)  (or audio[i])
//! every tick:              video.tick(now)
//! on InputEvent::End:      video.end(now); audio[i].end(now)
//! after each call:         while let Some(o) = video.poll() { match o {
//!     Release(aus) => queue for the mux (first has `reconfig`, last may `ends_stream`),
//!     Decode(aus)  => to the decoder worker,
//!     Switch(plan) => stop or start the encoder as the plan says,
//!     Event(ev)    => one log line; status() for the state API and metrics } }
//! statmux tick:            video.claim_at(now) → the program's inelastic claim, if any
//! every tick, the maps:    m = program.update(Some(&video), mapper_map);
//!                          video.set_map(program.pin()); audio[i].set_map(m)
//! ```
#![forbid(unsafe_code)]

pub mod audio;
pub mod config;
pub mod delivery;
mod h264;
pub mod loudness;
mod m2v;
pub mod mode;
pub mod program;
pub mod rules;
pub mod switch;
pub mod video;

pub use audio::{AudioGate, AudioOutput, FRAME_TICKS, ReleasedFrame};
pub use config::{
    AudioCodec, AudioTarget, ConfigError, DecoderFeed, Described, DescribedChannels, DescribedRate,
    DialnormPolicy, DisplayAspect, GateConfig, Layout, Scan, VbvDelay, VideoCodec, VideoTarget,
};
pub use delivery::{ClaimInterval, Mpeg2Buffers, MuxParams, RateClaim};
pub use loudness::{LoudnessStatus, Measure, Verdict};
pub use mode::{Cause, Mode, ModeEvent, Stats, Status};
pub use program::{MapSource, ProgramMap};
pub use rules::{At, Reason, Rule, RuleId, Source};
pub use switch::{
    AudioSwitch, EncoderSplice, EncoderStart, SwitchPlan, encoder_start, max_rap_interval,
};
pub use video::{DecodeAu, InputMap, ReleasedAu, VideoGate, VideoOutput};
