//! H.264 for the gate: packets in either framing into access units, each repackaged as it
//! will go on air (Annex B, an access unit delimiter, the SPS and PPS at a random access
//! point: `tb_h264::write::repackage`) and parsed again, so the verifier sees exactly the
//! bytes that would be sent.

use std::collections::BTreeMap;

use tb_h264::au::{AccessUnit, Assembler};
use tb_h264::nal::{
    AnnexBSplitter, AvcConfig, DEFAULT_MAX_NAL, Nal, NalType, split_length_prefixed,
};
use tb_h264::pps::Pps;
use tb_h264::sps::Sps;
use tb_h264::write::{Repackage, annex_b_access_unit, repackage};

/// How the input frames its NAL units.
#[derive(Debug)]
enum Framing {
    /// Start codes (MPEG-TS).
    AnnexB(AnnexBSplitter),
    /// Length fields of this many bytes (FLV, MP4), with an AVCDecoderConfigurationRecord.
    Length(u8),
}

/// One access unit, as received and as it would be sent.
#[derive(Debug)]
pub(crate) struct Au<M> {
    /// The access unit as it would be sent, parsed again.
    pub(crate) out: AccessUnit,
    /// Its bytes as it would be sent (Annex B).
    pub(crate) bytes: Vec<u8>,
    /// Its bytes in the input's framing, for the decoder.
    pub(crate) orig: Vec<u8>,
    /// What the caller attached to the packet it began in.
    pub(crate) meta: M,
}

/// The H.264 front of a gate.
#[derive(Debug)]
pub(crate) struct Front<M> {
    framing: Framing,
    input: Assembler,
    output: Assembler,
    sps: BTreeMap<u8, Vec<u8>>,
    pps: BTreeMap<u8, Vec<u8>>,
    meta: Option<M>,
    /// Framing errors seen since the last call to [`Front::take_errors`].
    errors: Vec<String>,
}

fn sps_id(nal: &[u8]) -> Option<u8> {
    let n = Nal::new(nal.to_vec()).ok()?;
    Sps::parse(&n.rbsp().ok()?).ok().map(|s| s.id)
}

fn pps_id(nal: &[u8]) -> Option<u8> {
    let n = Nal::new(nal.to_vec()).ok()?;
    Pps::peek_ids(&n.rbsp().ok()?).ok().map(|(id, _)| id)
}

impl<M: Clone> Front<M> {
    /// A front for a stream with this extradata: an AVCDecoderConfigurationRecord means
    /// length-prefixed packets, nothing means Annex B.
    pub(crate) fn new(extradata: &[u8]) -> Result<Self, String> {
        let mut f = Self {
            framing: Framing::AnnexB(AnnexBSplitter::new(DEFAULT_MAX_NAL)),
            input: Assembler::new(),
            output: Assembler::new(),
            sps: BTreeMap::new(),
            pps: BTreeMap::new(),
            meta: None,
            errors: Vec::new(),
        };
        if extradata.first() == Some(&1) {
            let cfg = AvcConfig::parse(extradata).map_err(|e| format!("avcC: {e}"))?;
            for s in &cfg.sps {
                if let (Some(id), Ok(n)) = (sps_id(s), Nal::new(s.clone())) {
                    let _ = f.input.add_out_of_band(&n);
                    f.sps.insert(id, s.clone());
                }
            }
            for p in &cfg.pps {
                if let (Some(id), Ok(n)) = (pps_id(p), Nal::new(p.clone())) {
                    let _ = f.input.add_out_of_band(&n);
                    f.pps.insert(id, p.clone());
                }
            }
            f.framing = Framing::Length(cfg.length_size);
        } else if !extradata.is_empty() {
            // Annex B parameter sets as extradata (some TS demuxers): take them in band.
            let (nals, _) = tb_h264::nal::split_annex_b(extradata);
            for n in nals {
                match n.first().map(|b| b & 0x1F) {
                    Some(7) => {
                        if let Some(id) = sps_id(n) {
                            f.sps.insert(id, n.to_vec());
                        }
                    }
                    Some(8) => {
                        if let Some(id) = pps_id(n) {
                            f.pps.insert(id, n.to_vec());
                        }
                    }
                    _ => {}
                }
                if let Ok(n) = Nal::new(n.to_vec()) {
                    let _ = f.input.add_out_of_band(&n);
                }
            }
        }
        Ok(f)
    }

    /// The framing errors since the last call.
    pub(crate) fn take_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.errors)
    }

    /// Adds one packet; returns the access units it completed.
    pub(crate) fn push(&mut self, data: &[u8], meta: M) -> Vec<Au<M>> {
        let mut nals = Vec::new();
        match &mut self.framing {
            Framing::AnnexB(sp) => {
                let mut errs = Vec::new();
                sp.push(data, &mut nals, &mut errs);
                self.errors.extend(errs.iter().map(|e| e.to_string()));
            }
            Framing::Length(n) => match split_length_prefixed(data, *n) {
                Ok(v) => {
                    for b in v {
                        match Nal::new(b.to_vec()) {
                            Ok(nal) => nals.push(nal),
                            Err(e) => self.errors.push(e.to_string()),
                        }
                    }
                }
                Err(e) => self.errors.push(e.to_string()),
            },
        }
        let mut out = Vec::new();
        for nal in nals {
            if let Some(au) = self.input.push(nal)
                && let Some(m) = self.meta.take()
            {
                out.extend(self.emit(au, m));
            }
            if self.meta.is_none() {
                self.meta = Some(meta.clone());
            }
        }
        out
    }

    /// The end of the input: the last access unit.
    pub(crate) fn finish(&mut self) -> Vec<Au<M>> {
        let mut nals = Vec::new();
        if let Framing::AnnexB(sp) = &mut self.framing {
            let mut errs = Vec::new();
            sp.finish(&mut nals, &mut errs);
        }
        let mut out = Vec::new();
        for nal in nals {
            if let Some(au) = self.input.push(nal)
                && let Some(m) = self.meta.clone()
            {
                out.extend(self.emit(au, m));
            }
        }
        if let (Some(au), Some(m)) = (self.input.finish(), self.meta.take()) {
            out.extend(self.emit(au, m));
        }
        out
    }

    /// Lost input: what is buffered is dropped.
    pub(crate) fn reset(&mut self) {
        if let Framing::AnnexB(sp) = &mut self.framing {
            sp.reset();
        }
        let _ = self.input.finish();
        self.meta = None;
    }

    fn emit(&mut self, au: AccessUnit, meta: M) -> Option<Au<M>> {
        for u in &au.sps_sent {
            if let Some(n) = au.nals.get(u.nal_index) {
                self.sps.insert(u.id, n.bytes.clone());
            }
        }
        for u in &au.pps_sent {
            if let Some(n) = au.nals.get(u.nal_index) {
                self.pps.insert(u.id, n.bytes.clone());
            }
        }
        let mut orig = Vec::new();
        match &self.framing {
            Framing::AnnexB(_) => {
                annex_b_access_unit(au.nals.iter().map(|n| n.bytes.as_slice()), &mut orig)
            }
            Framing::Length(len) => {
                let len = usize::from(*len);
                for n in &au.nals {
                    let l = n.bytes.len() as u64;
                    let be = l.to_be_bytes();
                    orig.extend_from_slice(be.get(8 - len..).unwrap_or(&[]));
                    orig.extend_from_slice(&n.bytes);
                }
            }
        }
        // the active parameter sets, for a random access point that lacks them
        let mut sets: Vec<&[u8]> = Vec::new();
        if let Some(s) = au.sps.as_ref().and_then(|s| self.sps.get(&s.id)) {
            sets.push(s);
        }
        if let Some(p) = au.pps.as_ref().and_then(|p| self.pps.get(&p.id)) {
            sets.push(p);
        }
        let mut bytes = Vec::new();
        repackage(
            &au,
            &Repackage {
                insert_aud: true,
                parameter_sets: &sets,
            },
            &mut bytes,
        );
        let (nals, _) = tb_h264::nal::split_annex_b(&bytes);
        let mut parsed = None;
        for n in nals {
            if let Ok(n) = Nal::new(n.to_vec())
                && let Some(prev) = self.output.push(n)
            {
                // a repackaged access unit is one access unit; anything before is stray
                parsed = Some(prev);
            }
        }
        let _ = parsed;
        let out = self.output.finish()?;
        Some(Au {
            out,
            bytes,
            orig,
            meta,
        })
    }
}

/// An end of sequence NAL unit in Annex B (H.264 §7.3.2.5).
pub(crate) const END_OF_SEQUENCE: [u8; 4] = [0, 0, 1, NalType::END_OF_SEQUENCE.0];

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tb-h264/tests/fixtures")
            .join(name);
        std::fs::read(p).unwrap_or_default()
    }

    #[test]
    fn annex_b_in_any_chunks_gives_the_same_access_units() {
        let data = fixture("sd_ibbp_hrd.264");
        assert!(!data.is_empty());
        let count = |chunk: usize| {
            let mut f: Front<u32> = Front::new(&[]).unwrap_or_else(|_| unreachable!());
            let mut n = 0;
            for (i, c) in data.chunks(chunk).enumerate() {
                n += f.push(c, i as u32).len();
            }
            n + f.finish().len()
        };
        let whole = count(data.len());
        assert!(whole > 10);
        assert_eq!(count(1000), whole);
        assert_eq!(count(7), whole);
    }

    #[test]
    fn repackaged_units_start_with_a_delimiter() {
        let data = fixture("hd720p_baseline.264");
        let mut f: Front<()> = Front::new(&[]).unwrap_or_else(|_| unreachable!());
        let mut aus = f.push(&data, ());
        aus.extend(f.finish());
        assert!(!aus.is_empty());
        for a in &aus {
            assert!(a.out.starts_with_aud());
            assert!(a.bytes.starts_with(&[0, 0, 0, 1, 0x09]));
        }
        // the input has no delimiters: its own bytes are untouched otherwise
        assert!(aus.iter().all(|a| a.orig.len() < a.bytes.len()));
    }
}
