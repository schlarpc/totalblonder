//! What a carrier's streams are on air, where it differs from the lineup, and the one place
//! its table versions are kept (SPEC §7.8, §8.3).
//!
//! An `auto` E-AC-3 track codes mono, stereo or 5.1 as its source is, and its PMT descriptor's
//! `number_of_channels` must say which (A/53-3 §5.8.1.3; A/52 Table G.3 has no "at most"
//! form). So the PMT changes with the frame where the mode does: the audio thread makes the
//! new PMT and ties it to that frame (`tb_mux::Mux::pmt_at`), and the table thread's later
//! builds describe the same state. Both stamp versions from the same [`Versions`] under one
//! lock, and each sends to the carrier's queue while it holds the lock, so the order of the
//! messages in the queue is the order of the versions, and the mux applies them in that
//! order (a table set that comes after a switch waits for it).
//!
//! The EIT keeps the lineup's descriptor, the widest mode: it describes the event as
//! planned (A/65 §6.9.1.2), and an event's source may change its layout during it.

use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, MutexGuard};

use tb_mux::Stream;
use tb_psip::build::{OnAir, pmt_table};
use tb_psip::descriptor::Eac3Descriptor;
use tb_psip::lineup::{AudioCodec, Carrier, Program};
use tb_psip::version::Versions;

use crate::carrier::CarrierMsg;
use crate::config::{AudioPlan, CarrierPlan};

/// The state behind the lock.
#[derive(Debug)]
pub struct Inner {
    /// Every table version of the carrier (persisted by the table thread).
    pub versions: Versions,
    /// The programs as the table thread last built them (the lineup with the current
    /// event's rating): a switch's PMT is made from them.
    pub programs: Vec<Program>,
    /// Per program, its streams as on air.
    pub on_air: Vec<OnAir>,
}

/// A carrier's table versions and the state of its streams on air, shared by the table thread
/// and the audio thread.
#[derive(Debug)]
pub struct CarrierTables {
    inner: Mutex<Inner>,
}

impl CarrierTables {
    /// The carrier of `plan` with `versions`, every auto E-AC-3 track on air in its stereo mode
    /// (the slate is stereo).
    pub fn new(plan: &CarrierPlan, versions: Versions) -> Arc<Self> {
        let on_air = plan
            .programs
            .iter()
            .zip(plan.lineup.programs())
            .map(|(p, lp)| OnAir {
                video: None,
                audio: p
                    .audio
                    .iter()
                    .zip(&lp.audio)
                    .map(|(a, la)| mode_codec(a, &la.codec, 2))
                    .collect(),
            })
            .collect();
        Arc::new(CarrierTables {
            inner: Mutex::new(Inner {
                versions,
                programs: plan.lineup.programs().to_vec(),
                on_air,
            }),
        })
    }

    /// The state, locked. A thread that panicked while holding it left nothing half-made
    /// that matters here (versions are stamped whole), so a poisoned lock is taken as is.
    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// From the next frame of track `track` of program `program` on, the track is on air as
    /// `codec`: its PMT is stamped and tied to that frame (`CarrierMsg::PmtAt`). False when
    /// the carrier's queue is full: nothing changed, and the caller keeps its mode and tries
    /// again with a later frame.
    pub fn switch_audio(
        &self,
        program: usize,
        track: usize,
        codec: AudioCodec,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        let mut g = self.lock();
        let Inner {
            versions,
            programs,
            on_air,
        } = &mut *g;
        let (Some(p), Some(o)) = (programs.get(program), on_air.get_mut(program)) else {
            return false;
        };
        let Some(slot) = o.audio.get_mut(track) else {
            return false;
        };
        let before = slot.replace(codec);
        let saved = versions.clone();
        let sent = match pmt_table(&o.apply(p), versions) {
            Ok((t, _)) => tx
                .try_send(CarrierMsg::PmtAt(program, Stream::Audio(track), t))
                .is_ok(),
            Err(e) => {
                tracing::error!(program = program + 1, "PMT switch: {e}");
                false
            }
        };
        if !sent {
            *versions = saved;
            if let Some(slot) = o.audio.get_mut(track) {
                *slot = before;
            }
        }
        sent
    }
}

/// The descriptor of a track's mode for `channels` (1, 2 or 6) when it differs by mode: an
/// `auto` E-AC-3 track, whose `number_of_channels` is that of the mode's coding (A/52 Table
/// G.3). `None` for every other track: its lineup descriptor holds for every frame (an AC-3
/// `auto` track says "at most 6 channels", A/52 Table A4.5).
pub fn mode_codec(plan: &AudioPlan, lineup: &AudioCodec, channels: usize) -> Option<AudioCodec> {
    if !plan.auto {
        return None;
    }
    let AudioCodec::Eac3(d) = lineup else {
        return None;
    };
    let Ok(tb_ac3::AnyConfig::Eac3(cfg)) = plan.encoder_config(channels) else {
        return None;
    };
    let mode = cfg.coding_mode();
    let f = tb_ac3::broadcast::eac3_descriptor_fields(
        cfg.bitstream_mode().code() as u8,
        mode.acmod() as u8,
        mode.dolby_surround().map(|d| d.code() as u8),
    )
    .ok()?;
    Some(AudioCodec::Eac3(Eac3Descriptor {
        audio_service_type: f.audio_service_type,
        number_of_channels: f.number_of_channels,
        ..d.clone()
    }))
}

/// An auto E-AC-3 track's way to change its PMT with its mode.
#[derive(Debug, Clone)]
pub struct TrackSwitch {
    tables: Arc<CarrierTables>,
    program: usize,
    track: usize,
    /// The descriptor of each mode: mono, stereo, 5.1.
    codecs: [AudioCodec; 3],
}

impl TrackSwitch {
    /// The switch of track `track` of program `program` of `lineup`, when its descriptor
    /// depends on its mode ([`mode_codec`]).
    pub fn new(
        tables: Arc<CarrierTables>,
        lineup: &Carrier,
        plan: &AudioPlan,
        program: usize,
        track: usize,
    ) -> Option<Self> {
        let la = &lineup.programs().get(program)?.audio.get(track)?.codec;
        let m = |c| mode_codec(plan, la, c);
        Some(TrackSwitch {
            tables,
            program,
            track,
            codecs: [m(1)?, m(2)?, m(6)?],
        })
    }

    /// The mode (1, 2 or 6 channels) whose descriptor says this E-AC-3 syncframe (its
    /// number_of_channels, A/52 Table G.3): the mode a passed frame goes on air in.
    pub fn mode_of(&self, frame: &[u8]) -> Option<usize> {
        let i = tb_ac3::inspect::inspect(frame).ok()?;
        let f = tb_ac3::broadcast::eac3_descriptor_fields(i.bsmod.unwrap_or(0), i.acmod, i.dsurmod)
            .ok()?;
        let k = self.codecs.iter().position(|c| match c {
            AudioCodec::Eac3(d) => d.number_of_channels == f.number_of_channels,
            AudioCodec::Ac3(_) => false,
        })?;
        Some([1, 2, 6][k])
    }

    /// The track goes to the mode for `channels` (1, 2 or 6) from its next frame
    /// ([`CarrierTables::switch_audio`]). False: it stays in its mode for now.
    pub fn switch(&self, channels: usize, tx: &SyncSender<CarrierMsg>) -> bool {
        let codec = match channels {
            1 => &self.codecs[0],
            2 => &self.codecs[1],
            _ => &self.codecs[2],
        };
        self.tables
            .switch_audio(self.program, self.track, codec.clone(), tx)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;

    fn plant(audio: &str) -> crate::config::Plant {
        let text = format!(
            "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nservice = \"s\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {audio} ]\n[[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n"
        );
        crate::config::load(&text).unwrap()
    }

    /// An auto E-AC-3 track starts on air in stereo while the lineup (and so the EIT) plans
    /// 5.1; each switch ties the next PMT version to the next frame; the table thread's next
    /// build has the same version. AC-3 and fixed tracks never switch.
    #[test]
    fn an_auto_eac3_track_switches_its_pmt() {
        let p = plant(
            "{ codec = \"eac3\", layout = \"auto\", kbps = 448 }, \
             { language = \"spa\", layout = \"auto\", kbps = 384 }, \
             { language = \"fra\", codec = \"eac3\", layout = \"5.1\", kbps = 384 }",
        );
        let c = &p.carriers[0];
        let t = CarrierTables::new(c, Versions::new());
        let channels = |o: &Option<AudioCodec>| {
            o.as_ref()
                .and_then(|c| c.eac3())
                .map(|d| d.number_of_channels)
        };
        {
            let g = t.lock();
            assert_eq!(channels(&g.on_air[0].audio[0]), Some(2));
            assert_eq!(g.on_air[0].audio[1], None);
            assert_eq!(g.on_air[0].audio[2], None);
        }
        assert_eq!(
            c.lineup.programs()[0].audio[0]
                .codec
                .eac3()
                .unwrap()
                .number_of_channels,
            4
        );
        let plan = &c.programs[0].audio;
        assert!(TrackSwitch::new(t.clone(), &c.lineup, &plan[1], 0, 1).is_none());
        assert!(TrackSwitch::new(t.clone(), &c.lineup, &plan[2], 0, 2).is_none());
        let s = TrackSwitch::new(t.clone(), &c.lineup, &plan[0], 0, 0).unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let build = |t: &CarrierTables| {
            let mut g = t.lock();
            let Inner {
                versions, on_air, ..
            } = &mut *g;
            tb_psip::build::build_on_air(
                &c.lineup,
                on_air,
                &[],
                &p.guide,
                &[],
                tb_psip::gps::GpsSeconds(1_400_000_000),
                p.leap,
                versions,
            )
            .unwrap()
        };
        let pmt_version = |s: &tb_psip::build::TableSet| {
            s.tables
                .iter()
                .find(|t| matches!(t.kind, tb_psip::build::TableKind::Pmt(_)))
                .unwrap()
                .version
                .get()
        };
        assert_eq!(pmt_version(&build(&t)), 0);
        for (k, ch) in [(1u8, 1usize), (2, 6)] {
            assert!(s.switch(ch, &tx));
            match rx.try_recv().unwrap() {
                CarrierMsg::PmtAt(0, Stream::Audio(0), table) => {
                    assert_eq!(table.version.get(), k)
                }
                _ => panic!("not a switch"),
            }
            assert_eq!(pmt_version(&build(&t)), k);
        }
        // A full queue: nothing changes, not even the version.
        tx.try_send(CarrierMsg::VideoRate(0, 0)).unwrap();
        assert!(!s.switch(2, &tx));
        assert_eq!(channels(&t.lock().on_air[0].audio[0]), Some(4));
        assert_eq!(pmt_version(&build(&t)), 2);
    }
}
