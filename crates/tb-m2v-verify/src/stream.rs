//! Verifying a live stream group by group.
//!
//! [`crate::verify`] takes a whole stream in memory. A live input never ends, so a passthrough
//! needs the same rules applied one group of pictures at a time, with the state of the
//! sequence carried from group to group: [`StreamVerifier`].
//!
//! The caller cuts the stream at start codes (a group begins with a sequence header, a GOP
//! header or a picture header) and pushes each group whole. The verdict of a group is final
//! when [`StreamVerifier::push_group`] returns: the last picture of the group is checked then,
//! because the next group begins with a start code that ends it.
//!
//! Differences from [`crate::verify`], all because the stream has no end:
//!
//! - **No buffer model over the sequence.** H.262 Annex C (and the operating model) runs over
//!   every picture of a sequence; a live sequence has no last picture. The caller models the
//!   delivery it will actually make (for a transport stream that is the T-STD of H.222.0
//!   §2.4.2, which governs the decoder's buffer there). The rules `VBV-UNDERFLOW`,
//!   `VBV-OVERFLOW`, `VBV-DELAY-RATE`, `VBV-PICTURE-SIZE` and `VBV-OPERATING-MODEL` are
//!   therefore never reported.
//! - **No end of stream.** `SEQ-END-MISSING` is not reported.
//! - **Display order lags.** A reference picture is displayed when the next one is decoded
//!   (H.262 §6.1.1.11), so a rule about the display of the last reference picture of a group
//!   (temporal_reference, time code, field parity, caption order) is reported with the next
//!   group.
//! - **Bounded memory.** The per-picture records are dropped after each group; positions are
//!   byte offsets from the start of the stream.

use crate::report::Report;
use crate::verify::{Options, Verifier};

/// Verifies a stream group by group, with the state of the sequence carried across groups.
pub struct StreamVerifier {
    v: Verifier,
    offset: u64,
}

impl std::fmt::Debug for StreamVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamVerifier")
            .field("offset", &self.offset)
            .finish_non_exhaustive()
    }
}

impl StreamVerifier {
    /// A verifier at the start of a stream. `options.delivery` is not used (see the module
    /// documentation).
    pub fn new(options: &Options) -> Self {
        Self {
            v: Verifier::new(*options, true),
            offset: 0,
        }
    }

    /// Bytes pushed so far.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Verifies the next group: whole syntactic units, the first one starting at the first
    /// byte. Returns the findings of this group (positions count from the start of the
    /// stream), the counts of the rules it broke, and the features seen so far.
    pub fn push_group(&mut self, data: &[u8]) -> Report {
        let base = usize::try_from(self.offset).unwrap_or(usize::MAX);
        self.offset = self.offset.saturating_add(data.len() as u64);
        self.v.len = self.offset;
        self.v.units(data, base);
        self.v.end_group()
    }
}
