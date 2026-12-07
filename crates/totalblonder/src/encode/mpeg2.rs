//! MPEG-2 on the hub's own encoder: one session of its [`tb_m2v_encoder::Encoder`] on the
//! card (or on the reference kernels), ticked with every other session by the hub.

use tb_engine::Engine;
use tb_m2v_encoder::{FrameSource, SessionId, Shown};
use tb_m2v_syntax::afd::ActiveFormat;

use super::{Codec, Coded, Counters, Cx, Frame, ProgramEncoder};
use crate::config::Format;
use crate::devconv::{self, DevConv, Part};
use crate::surface::SurfaceDevice;
use crate::video::FrameProvider;

/// H.262 §6.2.2: `sequence_end_code`.
const SEQUENCE_END: [u8; 4] = [0, 0, 1, 0xB7];

/// A black picture (Y 16, chroma 128) in `out`, planar 4:2:0 of `w` x `h`.
pub(crate) fn black(out: &mut [u8], w: usize, h: usize) {
    let y = (w * h).min(out.len());
    out[..y].fill(16);
    out[y..].fill(128);
}

/// One program's session of the hub's MPEG-2 encoder.
pub struct Mpeg2 {
    sid: SessionId,
    format: Format,
    /// The Active Format Description the session writes, as last given to it.
    afd: Option<ActiveFormat>,
    /// The next frame submitted starts a closed GOP ([`ProgramEncoder::force_key`]).
    want_key: bool,
    /// Pictures given up for a late start ([`Counters::late_start`]).
    late_start: u64,
}

impl Mpeg2 {
    /// The program's session `sid`, of `format`.
    pub fn new(sid: SessionId, format: Format) -> Self {
        Self {
            sid,
            format,
            afd: None,
            want_key: false,
            late_start: 0,
        }
    }
}

/// Gives a session the Active Format Description `af` for the frames submitted from now on,
/// if it is not what it has.
fn set_afd<D: SurfaceDevice>(
    eng: &mut Engine<D>,
    sid: SessionId,
    af: ActiveFormat,
    cur: &mut Option<ActiveFormat>,
) {
    if *cur == Some(af) {
        return;
    }
    match eng.enc_mut().set_active_format(sid, Some(af)) {
        Ok(()) => *cur = Some(af),
        Err(e) => tracing::warn!("active format: {e}"),
    }
}

/// Queues the conversion of pictures on the card into the session's next input frame, and
/// gives the session the Active Format Description of where the picture lies. False: the
/// pictures cannot be converted (no conversion path, the session's batch is not set up, a
/// geometry the converter refuses, memory the device cannot read), and nothing was queued.
fn convert_on_card<D: SurfaceDevice>(
    eng: &mut Engine<D>,
    dc: Option<&mut DevConv>,
    sid: SessionId,
    format: Format,
    parts: &[Part],
    afd: &mut Option<ActiveFormat>,
) -> bool {
    let Some(dc) = dc else { return false };
    let Ok((planes, pitch)) = eng.enc().frame_target(sid) else {
        return false;
    };
    let Some(fit) = dc.add_picture(eng, format, &planes, pitch, parts) else {
        return false;
    };
    set_afd(eng, sid, devconv::active_format(&fit, format), afd);
    true
}

impl<D: SurfaceDevice> ProgramEncoder<D> for Mpeg2 {
    fn codec(&self) -> Codec {
        Codec::Mpeg2
    }

    fn shown(&self, cx: &Cx<'_, D>) -> Option<Shown> {
        cx.eng.enc().ordinary(self.sid).ok()
    }

    fn slate(
        &mut self,
        cx: &mut Cx<'_, D>,
        provider: &mut dyn FrameProvider,
        t: u64,
        whole: bool,
    ) -> Result<bool, String> {
        set_afd(cx.eng, self.sid, ActiveFormat::FULL, &mut self.afd);
        let buf = cx
            .eng
            .enc()
            .frame_buffer(self.sid)
            .map_err(|e| e.to_string())?;
        let out = buf
            .of_mut(cx.eng.host_mut())
            .ok_or("frame buffer outside the host arena")?;
        Ok(provider.slate(t, out, whole))
    }

    fn black(&mut self, cx: &mut Cx<'_, D>) -> Result<(), String> {
        let (w, h) = self.format.size();
        let buf = cx
            .eng
            .enc()
            .frame_buffer(self.sid)
            .map_err(|e| e.to_string())?;
        let out = buf
            .of_mut(cx.eng.host_mut())
            .ok_or("frame buffer outside the host arena")?;
        black(out, w as usize, h as usize);
        Ok(())
    }

    fn convert(&mut self, cx: &mut Cx<'_, D>, parts: &[Part]) -> bool {
        convert_on_card(
            cx.eng,
            cx.dc.as_deref_mut(),
            self.sid,
            self.format,
            parts,
            &mut self.afd,
        )
    }

    fn submit(
        &mut self,
        cx: &mut Cx<'_, D>,
        frame: Frame,
        pts: i64,
        cc: &[u8],
        shown: Option<Shown>,
    ) -> Result<(), String> {
        let src = match frame {
            Frame::Again => FrameSource::Again,
            Frame::Written => FrameSource::Host,
            Frame::Converted { progressive } => FrameSource::Device { progressive },
        };
        let enc = cx.eng.enc_mut();
        if std::mem::take(&mut self.want_key) {
            enc.force_keyframe(self.sid).map_err(|e| e.to_string())?;
        }
        match shown {
            Some(sh) => enc.submit_shown(self.sid, src, pts, cc, sh),
            None => enc.submit(self.sid, src, pts, cc),
        }
        .map_err(|e| e.to_string())
    }

    fn take(&mut self, cx: &mut Cx<'_, D>) -> Option<Coded> {
        let au = cx.eng.enc_mut().take_output(self.sid)?;
        let mut data = au.data;
        if au.last {
            data.extend_from_slice(&SEQUENCE_END);
        }
        Some(Coded {
            data,
            pts: au.pts,
            dts: au.dts,
            keyframe: au.keyframe,
            bits: au.bits,
            q: au.avg_q,
            units: u32::from(au.units),
            ticket: au.rate_ticket,
            max_bps: None,
        })
    }

    fn set_rate(&mut self, cx: &mut Cx<'_, D>, bps: u64) -> Result<u32, String> {
        cx.eng
            .enc_mut()
            .set_rate(self.sid, bps, false)
            .map_err(|e| e.to_string())
    }

    fn hold(&mut self, cx: &mut Cx<'_, D>, on: bool) {
        let _ = cx.eng.enc_mut().hold(self.sid, on);
    }

    fn close(&mut self, cx: &mut Cx<'_, D>) -> Result<(), String> {
        cx.eng.enc_mut().close(self.sid).map_err(|e| e.to_string())
    }

    fn closed(&self, cx: &Cx<'_, D>) -> bool {
        cx.eng.enc().is_closed(self.sid).unwrap_or(true)
    }

    fn release(self: Box<Self>, cx: &mut Cx<'_, D>) {
        let _ = cx.eng.enc_mut().release(self.sid);
    }

    fn force_key(&mut self) {
        self.want_key = true;
    }

    fn set_time_code_start(&mut self, cx: &mut Cx<'_, D>, frames: u64) {
        if let Err(e) = cx.eng.enc_mut().set_time_code_start(self.sid, frames) {
            tracing::warn!("time code: {e}");
        }
    }

    fn set_priority(&mut self, cx: &mut Cx<'_, D>, priority: i32) {
        if let Err(e) = cx.eng.enc_mut().set_priority(self.sid, priority) {
            tracing::warn!("priority: {e}");
        }
    }

    fn given_up_late(&mut self, cx: &Cx<'_, D>) {
        if cx.eng.enc().shed_now(self.sid).unwrap_or(false) {
            self.late_start += 1;
        }
    }

    fn counters(&self, cx: &Cx<'_, D>) -> Option<Counters> {
        let sn = cx.eng.enc().snapshot(self.sid).ok()?;
        Some(Counters {
            pictures: sn.stats.pictures,
            repeats: sn.stats.repeats,
            shed: sn.stats.shed,
            late_start: self.late_start,
            reduced: sn.stats.reduced,
            failed: sn.stats.failed,
            keys_missed: sn.stats.keys_missed,
            bits: sn.stats.total_bits as u64,
            rate: sn.rate,
        })
    }
}
