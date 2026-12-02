//! Why a stream is not passed through: this crate's own rules, and the reasons a gate gives.
//!
//! A [`Reason`] names one rule, from this crate's catalog ([`Rule`]) or from a verifier
//! (`tb-m2v-verify`, `tb-h264`, `tb-ac3`), with its clause, what was seen, what is required,
//! where it was seen, and how often.

use std::fmt;

/// Where a rule comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    /// This crate (ids `PT-…`).
    Gate,
    /// `tb-m2v-verify` (MPEG-2 video, down to the macroblocks).
    M2v,
    /// `tb-h264` (H.264: headers, structure, timing, HRD).
    H264,
    /// `tb-ac3` (AC-3 and E-AC-3 framing, CRCs and broadcast rules).
    Ac3,
}

impl Source {
    /// A short name for logs: `gate`, `m2v`, `h264`, `ac3`.
    pub fn name(self) -> &'static str {
        match self {
            Source::Gate => "gate",
            Source::M2v => "m2v",
            Source::H264 => "h264",
            Source::Ac3 => "ac3",
        }
    }
}

/// The facts of one of this crate's rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleInfo {
    /// Stable identifier.
    pub id: &'static str,
    /// The clause or design decision it comes from.
    pub clause: &'static str,
    /// The rule, in one sentence.
    pub text: &'static str,
}

macro_rules! rules {
    ($($(#[$m:meta])* $name:ident, $id:literal, $clause:literal, $text:literal;)*) => {
        /// This crate's rules. Each one makes a group (or an audio frame) not passable.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Rule {
            $($(#[$m])* $name,)*
        }

        impl Rule {
            /// Every rule, in catalog order.
            pub const ALL: &'static [Rule] = &[$(Rule::$name,)*];

            /// Identifier, clause and text.
            pub fn info(self) -> RuleInfo {
                match self {
                    $(Rule::$name => RuleInfo { id: $id, clause: $clause, text: $text },)*
                }
            }
        }
    };
}

rules! {
    /// The input's codec is not the program's.
    Codec, "PT-CODEC", "design: the configured codec is on air (the PMT never changes, H.222.0 §2.4.4.8)",
        "The input stream's codec equals the codec the program is configured for.";
    /// Another picture size.
    FormatSize, "PT-FORMAT-SIZE", "SCTE 43 §7.1.2 Table 3; A/53-4 §6.1.2 Table 6.2; SPEC §9.4",
        "The coded picture size is in the program's format class: MPEG-2 the program's line count and a width the compression format table of the program's rule set allows at its scan and frame rate (720, 704, 640, 544, 528 or 352 at 480i29.97 under SCTE 43); H.264 the program's size after cropping.";
    /// Another scan.
    FormatScan, "PT-FORMAT-SCAN", "design: the configured format is on air; SPEC §12.1",
        "The scan (progressive or interlaced) equals the program's.";
    /// Another frame rate.
    FormatRate, "PT-FORMAT-RATE", "design: the configured format is on air; SPEC §12.1",
        "The frame rate the bitstream signals equals the program's.";
    /// Another display aspect than the one the program is fixed to.
    FormatAspect, "PT-FORMAT-ASPECT", "design: the frame on air does not change shape at a passthrough switch; SPEC §9.4.3",
        "For a program whose 480-line frames have a fixed display aspect (4:3 or 16:9): the display aspect the stream signals (MPEG-2 aspect_ratio_information; H.264 the sample aspect of its VUI with its size) is that one.";
    /// The program inserts its own captions.
    CaptionsSidecar, "PT-CAPTIONS-SIDECAR", "A/53-4 §6.2; SCTE 128-1 §8.2 (captions travel inside the picture)",
        "The program does not insert captions from a sidecar file: that would change the pictures.";
    /// The H.264 profile differs from what the PMT declares.
    H264Profile, "PT-H264-PROFILE", "H.222.0 §2.6.64 (AVC video descriptor in the PMT)",
        "profile_idc equals the profile the program's PMT declares.";
    /// The H.264 level is above what the PMT declares.
    H264Level, "PT-H264-LEVEL", "H.222.0 §2.6.64 (AVC video descriptor in the PMT)",
        "level_idc is at most the level the program's PMT declares.";
    /// H.264: a stream the multiplexer cannot keep from running dry.
    H264Repeat, "PT-H264-REPEAT", "SPEC §6.6, §10.5 (a video PID never runs dry); H.264 §7.4.2.1.1, §7.4.2.2, §8.2.1, §8.2.5.4, §E.2.1",
        "The stream's syntax lets the multiplexer follow any of its pictures with a repeat of it: one colour plane, one slice group, pic_order_cnt_type 0 or 2, no memory_management_control_operation 5, and VUI timing information (tb_h264::repeat::syntax_allows). A stream the multiplexer could not keep from running dry is not put on air untouched.";
    /// A group does not start as a group must.
    GroupStart, "PT-GROUP-START", "H.262 §6.1.1.6; SCTE 128-2 §6.4.1",
        "A group starts at a random access point with its headers: an MPEG-2 sequence header, then an I picture; an H.264 IDR or I picture.";
    /// The group a switch would start at refers to the group before it.
    EntryOpen, "PT-ENTRY-OPEN", "H.262 §6.3.8; H.264 §D.2.8; SPEC §12.1",
        "The first group after a switch is closed: no picture of it refers to a picture before it (closed_gop, or an IDR or exact recovery point without leading pictures).";
    /// A group lasts too long.
    GroupDuration, "PT-GROUP-DURATION", "configured maximum (SCTE 128-2 §6.4.2.3 for H.264; SCTE 54 §9.2 informative for MPEG-2)",
        "A group lasts at most the configured maximum group duration.";
    /// A group is larger than the hold may keep.
    HoldLimit, "PT-HOLD-LIMIT", "this crate: bounded memory for untrusted input",
        "A group fits the hold: at most the configured bytes and access units.";
    /// A group was not complete when it had to be.
    Incomplete, "PT-INCOMPLETE", "design: an incomplete group is never released",
        "A group is complete before its release deadline.";
    /// Input was lost.
    Loss, "PT-LOSS", "H.222.0 §2.4.3.3 (continuity); the receiver reported lost data",
        "No input of the group was lost.";
    /// The input timestamps show missing or extra pictures.
    Timestamps, "PT-TIMESTAMPS", "design: input timestamps detect gaps (decision 3)",
        "The step between the input's decoding times of consecutive access units matches the pictures' own durations, within half a frame period.";
    /// The delivery model needs more than the ceiling.
    RateCeiling, "PT-RATE-CEILING", "SPEC §8.4 (Rmax); design decision 5",
        "Delivered from DTS − D, every access unit is complete by its DTS at a rate at most the program's ceiling.";
    /// The delivery model needs more than the stream's own rate.
    RateStream, "PT-RATE-STREAM", "H.262 §6.3.3 (bit_rate); H.264 §E.2.2 (BitRate); H.222.0 §2.4.2",
        "Delivered from DTS − D, every access unit is complete by its DTS at a rate at most the rate the stream declares.";
    /// D is out of bounds.
    BufferDelay, "PT-BUFFER-DELAY", "H.222.0 §2.4.2.6 (1 s for MPEG-2 video); configured limit",
        "The buffer delay D = buffer size ÷ rate is positive and at most the configured limit.";
    /// MPEG-2: coded vbv_delay that disagrees with the stream.
    M2vVbvDelay, "PT-M2V-VBV-DELAY", "H.262 Annex C.3.1; §6.3.9",
        "With vbv_delay coded, the values agree with the picture sizes and bit_rate: the bits from one picture start code to the next enter the VBV at a rate R(n) with 0 < R(n) <= bit_rate; and within a sequence all or none of the values are 0xFFFF.";
    /// MPEG-2: coded vbv_delay, refused by a strict target.
    M2vVbvStrict, "PT-M2V-VBV-STRICT", "the program's vbv_delay = \"strict\" (tb_passthrough::VbvDelay::Strict)",
        "vbv_delay is 0xFFFF: the program accepts no coded vbv_delay.";
    /// MPEG-2 field pictures.
    M2vFieldPictures, "PT-M2V-FIELD-PICTURES", "H.262 §6.1.1.3; this crate's scope",
        "Pictures are frame pictures: field pictures are not carried by this crate.";
    /// MPEG-2 decoding and display times disagree.
    M2vTiming, "PT-M2V-TIMING", "H.262 Annex C.9–C.12; §6.1.1.11",
        "On the program's grid every B picture is displayed when it is decoded and no picture is displayed before it is decoded.";
    /// The reorder delay grew within a run.
    ReorderChange, "PT-REORDER-CHANGE", "H.222.0 §2.7.5 (DTS); a run keeps one delay",
        "A group needs no more reorder delay than the first group of its run.";
    /// The stream's headers changed within a run.
    SequenceChange, "PT-SEQUENCE-CHANGE", "H.262 §6.1.1.6; H.264 §7.4.1.2.1; SPEC §12.1",
        "The sequence header (MPEG-2) or the SPS (H.264) stays the same within a run; a new one is a new stream, entered through a switch.";
    /// The input ended its sequence where a run cannot go on.
    SequenceEnd, "PT-SEQUENCE-END", "H.262 §6.2.2, §7.12, Annex D.14; H.222.0 Annex K.3.2; H.264 §7.4.1.2.3",
        "MPEG-2: a sequence_end_code inside a run ends a group, and the next sequence has the same parameters (PT-SEQUENCE-CHANGE) and continues the alternation of the output fields; the run goes on through it. H.264: no end of sequence or stream inside a run.";
    /// Caption data in a form receivers discard.
    CaptionsForm, "PT-CAPTIONS-FORM", "SCTE 43 §7.2.1, §7.2.2; A/53-4 §6.2.2, §6.2.3",
        "Line 21 caption data a stream carries is carried as A/53 captions ('GA94', user_data_type_code 0x03); DVD ('CC') or SCTE 20 caption user data alone is not passed, since receivers discard it and the captions would be lost (the encoder carries them as A/53 captions).";
    /// Picture order cannot be stamped.
    Order, "PT-ORDER", "H.264 §8.2.1, §C.4.5.3",
        "The pictures of a group can be put on the grid: each is presented after it is decoded and after every picture of the group before it.";
    /// A group came too late to be released.
    Late, "PT-LATE", "design decisions 2 and 5",
        "A group is complete and verified the claim notice before its first access unit may enter the multiplexer.";
    /// The hold became too shallow: the producer's clock is slow.
    SlipShallow, "PT-SLIP-SHALLOW", "design decision 3",
        "The time from a group's completion to its release deadline stays at least the configured minimum slack.";
    /// The hold became too deep: the producer's clock is fast.
    SlipDeep, "PT-SLIP-DEEP", "design decision 3",
        "The hold stays within the configured drift of the depth its run started with.";
    /// The input ended.
    InputEnded, "PT-INPUT-ENDED", "tb_media::InputEvent::End",
        "The input is connected.";
    /// The input announced new streams.
    StreamChanged, "PT-STREAM-CHANGED", "tb_media::InputEvent::Streams",
        "The input's streams stay as announced within a run.";
    /// The bytes are not the codec's framing.
    Framing, "PT-FRAMING", "H.262 §5.2.3; H.264 Annex B; ISO/IEC 14496-15 §5.3",
        "Packets parse in the codec's framing (start codes, length prefixes, configuration record).";
    /// A switch into passthrough would not fit.
    SwitchLatency, "PT-SWITCH-LATENCY", "SPEC §12.1 step 3 (the gap)",
        "The encoder's stream can end, with the gap before the passthrough stream, after what the encoder has already been given.";
    /// A switch into passthrough would leave too long between random access points.
    SwitchRapInterval, "PT-SWITCH-RAP", "SCTE 128-2 §6.4.2.3",
        "H.264: the start delay the first passed group needs, with the encoder's last IDR picture before it, keeps the random access points at most 1 s (plus less than two pictures) apart.";
    /// Audio: the codec is not the track's.
    AudioCodec, "PT-A-CODEC", "design: the configured codec is on air",
        "The input audio's codec (AC-3 or E-AC-3) equals the track's.";
    /// Audio: framing.
    AudioFraming, "PT-A-FRAMING", "A/52 §5.4.1; §E2.1",
        "Payloads are whole syncframes, each starting with the syncword and of the length its header gives.";
    /// Audio: CRC.
    AudioCrc, "PT-A-CRC", "A/52 §7.10.1; §E3.2",
        "Each syncframe's CRCs check.";
    /// Audio: a broadcast rule.
    AudioBroadcast, "PT-A-BROADCAST", "A/53 Part 5 §5; A/53 Part 6 §5",
        "Each syncframe meets the per-frame broadcast rules (tb_ac3::broadcast::check).";
    /// Audio: above the track's rate.
    AudioBitRate, "PT-A-BIT-RATE", "A/53-3 §5.8.1.1 (bit_rate_code); the track's configured rate",
        "The bit rate is at most the track's configured rate.";
    /// Audio: the rate changed.
    AudioRateChange, "PT-A-RATE-CHANGE", "A/52 §A4.3 (AC-3 descriptor bit_rate_code)",
        "The bit rate is constant within a run.";
    /// Audio: layout.
    AudioLayout, "PT-A-LAYOUT", "A/52 Table A4.5 (num_channels); the track's layout",
        "The coding mode (acmod, lfeon) is one the track's layout allows.";
    /// Audio: dialnorm is not the value (or within the range) the track's fixed policy names.
    AudioDialnorm, "PT-A-DIALNORM", "A/53-5 §5.5; A/85 §7.3 (fixed dialnorm); the track's configured value or range",
        "dialnorm is the value, or within the range, the track's configuration trusts for the input (`dialnorm = 24`, `[low, high]`).";
    /// Audio: dialnorm does not state the loudness measured (the default policy).
    AudioLoudness, "PT-A-LOUDNESS", "A/53-5 §5.5; A/85 §5.2.3, §5.2.4, §5.2.7, §6, §7.1 (±2 dB); BS.1770-4 Annex 1",
        "The track's dialnorm states the BS.1770-4 gated loudness of its decoded full program mix within 2 dB, measured over at least 3 minutes of the content since dialnorm last changed and then over its last 10 minutes.";
    /// Audio: continuity.
    AudioContinuity, "PT-A-CONTINUITY", "design decision 3",
        "Consecutive syncframes are 32 ms apart in the input's timestamps; input lost, a step forward by whole frames (frames missing) or a step of more than 250 ms is a gap.";
    /// Audio: the input's time stamps stepped with nothing lost.
    AudioStep, "PT-A-STEP", "design decision 3; ATSC IS-191 (the new anchor in the lip-sync window)",
        "A step of the input's audio time stamps with every frame present and valid (a looping file whose sound is longer than its pictures, a splice) anchors the track again, as a slip does: back after the short resume time.";
    /// Audio: late.
    AudioLate, "PT-A-LATE", "SPEC §6.3 (audio lead)",
        "A frame is verified before it may enter the multiplexer (its PTS less the audio lead).";
    /// Audio: depth drifted.
    AudioSlip, "PT-A-SLIP", "design decision 3",
        "The audio hold stays within the configured drift of the depth its run started with.";
    /// Audio: the passed sound left the lip-sync window of the program's map.
    AudioSync, "PT-A-SYNC", "ATSC IS-191 (sound at most 15 ms ahead of its pictures, at most 45 ms behind)",
        "A passed audio frame is presented within the lip-sync window of its place on the program's map (where its pictures are): passed frames are on the 32 ms grid and cannot follow a map that moves, so the track anchors again when the map has moved beyond the window.";
    /// Audio: the PMT's descriptor does not describe the frame.
    AudioDescriptor, "PT-A-DESCRIPTOR", "H.222.0 §2.4.4.8; A/52 §A4.3, Table G.1; A/53-3 §5.8.1",
        "The track's audio descriptor in the PMT, which never changes at a switch, describes the frame: its rate, bsmod and channels.";
    /// The server: the program's source is not its live input.
    SourceNotLive, "PT-SOURCE", "SPEC §9.5 (the fallback chain decides what is on air)",
        "The program's fallback chain has its live input on air: a standby input or the slate goes through the encoder.";
    /// The server: a switch could not be carried out in time.
    SwitchRefused, "PT-SWITCH-REFUSED", "SPEC §12.1 (a switch is a stream change with a gap)",
        "The video hub can end the encoder's stream where the switch plan says (it had not yet been given a later picture).";
    /// The server: the program's timeline moved.
    Reanchor, "PT-REANCHOR", "design decision 3; SPEC §5.4 (one map for a program's sound and pictures)",
        "Every passed stream of a program is anchored on the program's map: when the map moves (the producer's clock, a slip of the other stream) the stream anchors again.";
    /// The server: what is on its way to the multiplexer is behind.
    Backlog, "PT-BACKLOG", "this crate: bounded memory; SPEC §4 (queues never block a producer)",
        "Released access units reach the video hub or the audio thread without waiting in a backlog beyond its bound.";
    /// The server: an experiment holds passthrough off on a schedule (not for production).
    Experiment, "PT-EXPERIMENT", "the server's experiment (--experiment, GUIDE §13; not for production)",
        "No experiment of the server's holds passthrough off.";
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.info().id)
    }
}

/// Which rule a reason is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RuleId {
    /// Who checks it.
    pub source: Source,
    /// Its identifier (this crate's, or the verifier's).
    pub id: String,
    /// The clause it comes from.
    pub clause: String,
}

impl RuleId {
    /// One of this crate's rules.
    pub fn gate(rule: Rule) -> Self {
        let i = rule.info();
        Self {
            source: Source::Gate,
            id: i.id.to_string(),
            clause: i.clause.to_string(),
        }
    }
}

impl fmt::Display for RuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{} ({})", self.source.name(), self.id, self.clause)
    }
}

/// Where a reason was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct At {
    /// The group (or, for audio, the syncframe) by its number in the session, from 0.
    pub group: Option<u64>,
    /// The access unit by its number in the session (decoding order), from 0.
    pub au: Option<u64>,
}

/// One reason a stream is not passed through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    /// The rule.
    pub rule: RuleId,
    /// What was seen.
    pub observed: String,
    /// What is required.
    pub required: String,
    /// Where it was first seen while it has been a reason.
    pub at: At,
    /// Where it was last seen.
    pub last: At,
    /// How many groups (or frames) it was seen in while it has been a reason.
    pub count: u64,
}

impl Reason {
    /// A reason from one of this crate's rules.
    pub fn gate(rule: Rule, observed: impl Into<String>, required: impl Into<String>) -> Self {
        Self {
            rule: RuleId::gate(rule),
            observed: observed.into(),
            required: required.into(),
            at: At::default(),
            last: At::default(),
            count: 1,
        }
    }

    /// The same reason, seen at `at`.
    pub fn at(mut self, at: At) -> Self {
        self.at = at;
        self.last = at;
        self
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: observed {}; required {}",
            self.rule, self.observed, self.required
        )?;
        if let Some(g) = self.at.group {
            write!(f, "; group {g}")?;
        }
        if let Some(a) = self.at.au {
            write!(f, ", access unit {a}")?;
        }
        if self.count > 1 {
            write!(f, " (×{}", self.count)?;
            if let Some(g) = self.last.group.filter(|g| Some(*g) != self.at.group) {
                write!(f, ", last in group {g}")?;
            }
            write!(f, ")")?;
        }
        Ok(())
    }
}

/// What was observed when a session ends for `rule`.
pub(crate) fn session_end_text(rule: Rule) -> &'static str {
    match rule {
        Rule::InputEnded => "the input ended",
        Rule::StreamChanged => "the input announced new streams",
        _ => rule.info().text,
    }
}

/// The rule catalog as a Markdown table.
pub fn markdown() -> String {
    let mut s = String::from("| ID | Clause | Rule |\n|---|---|---|\n");
    for r in Rule::ALL {
        let i = r.info();
        s.push_str(&format!("| `{}` | {} | {} |\n", i.id, i.clause, i.text));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_prefixed() {
        let mut ids: Vec<&str> = Rule::ALL.iter().map(|r| r.info().id).collect();
        assert!(ids.iter().all(|i| i.starts_with("PT-")));
        let n = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), n);
        assert!(markdown().lines().count() == n + 2);
    }

    #[test]
    fn reasons_print_everything_a_person_needs() {
        let r = Reason::gate(Rule::RateCeiling, "9.1 Mbit/s", "at most 8 Mbit/s").at(At {
            group: Some(4),
            au: Some(120),
        });
        let s = r.to_string();
        for part in [
            "gate:PT-RATE-CEILING",
            "SPEC §8.4",
            "9.1",
            "8 Mbit/s",
            "group 4",
            "120",
        ] {
            assert!(s.contains(part), "{s}");
        }
    }
}
