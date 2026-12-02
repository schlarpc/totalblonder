//! The kernels the card runs fastest with, timed on it once and kept in the state file: the
//! transform kernel's thread blocks (`[tuning.gpu] transform_blocks = "auto"`) and the form of
//! the motion kernels (`[tuning.gpu] motion_sums = "auto"`; SPEC §5.6, §13.3).
//!
//! The fastest choice is a property of the card, its driver and the kernels
//! (`tb_engine::calibrate`); on the two cards measured it was the same for every line-up.
//! Timing it takes one to two and a half seconds of the card for the sizes, and on an NVIDIA
//! card about as much again for the forms. A running server cannot spend that: on the plant a
//! timing beside the live encoder made one hub tick 20.4 ms against 16.7 ms and the muxes
//! skip about 190 slots on each carrier. So the choice is kept in the state file under what
//! it depends on ([`XfKey`]), and a start reads it there. A start that finds none (a new
//! card, driver or build of the kernels) times the kernels itself before its carriers begin
//! (`[tuning.gpu] time_at_start`, `runtime::time_kernels_at_start`); with that off, or
//! without a state file, it runs with the card's usual kernels, says so once and exports
//! `gpu_transform_blocks_timed 0`. Otherwise the choices are timed by `totalblonder
//! --calibrate` with the server stopped ([`offline`]), or on request by `POST
//! /api/gpu/calibrate`, which disturbs the output while it runs.

use tb_device::kernel::Sad;
use tb_device_gpu::DeviceIdentity;
use tb_engine::Kernels;
use tb_engine::calibrate::Calibration;
use tb_m2v_encoder::SessionConfig;

use crate::tables::StateFile;

/// The state file's member that holds the choices, one per card.
pub const MEMBER: &str = "transform_blocks";

/// What a choice is kept under: the card, its driver and the kernels. The formats it was
/// timed with are recorded beside it and are not part of the key: on both cards measured the
/// same choice won on every line-up (`docs/notes/gpu-load-and-power.md` §6.4), and a key that
/// named them made every change of the line-up a start without a timing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XfKey {
    /// The runtime ("CUDA", "HIP").
    pub runtime: String,
    /// The card's name.
    pub card: String,
    /// The card's PCI bus id.
    pub pci_bus_id: String,
    /// The driver's version.
    pub driver: i32,
    /// The kernels' digest (`tb_device_gpu::KernelImage::digest`), hexadecimal.
    pub kernels: String,
    /// The sessions it was timed with: each MPEG-2 format of the plant, in order. Recorded,
    /// not compared.
    pub formats: Vec<String>,
}

/// A session's format as a key names it.
fn format_of(c: &SessionConfig) -> String {
    format!(
        "{}x{}{}{}/{}",
        c.w,
        c.h,
        if c.interlaced { "i" } else { "p" },
        c.fps_n,
        c.fps_d
    )
}

impl XfKey {
    /// The key of a timing on the card `id` with the kernels of digest `kernels` and the
    /// sessions `cfgs`.
    pub fn new(id: &DeviceIdentity, kernels: u64, cfgs: &[SessionConfig]) -> Self {
        XfKey {
            runtime: id.runtime.to_owned(),
            card: id.name.clone(),
            pci_bus_id: id.pci_bus_id.clone(),
            driver: id.driver_version,
            kernels: format!("{kernels:016x}"),
            formats: cfgs.iter().map(format_of).collect(),
        }
    }

    fn json(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut m = serde_json::Map::new();
        m.insert("runtime".into(), self.runtime.clone().into());
        m.insert("card".into(), self.card.clone().into());
        m.insert("pci_bus_id".into(), self.pci_bus_id.clone().into());
        m.insert("driver".into(), self.driver.into());
        m.insert("kernels".into(), self.kernels.clone().into());
        m.insert("formats".into(), self.formats.clone().into());
        m
    }

    /// The entry is of the same card (runtime, name and bus).
    fn same_card(&self, e: &serde_json::Value) -> bool {
        e["runtime"] == self.runtime.as_str()
            && e["card"] == self.card.as_str()
            && e["pci_bus_id"] == self.pci_bus_id.as_str()
    }

    /// The entry was measured under this key (whatever formats it was timed with).
    fn matches(&self, e: &serde_json::Value) -> bool {
        self.json()
            .iter()
            .filter(|(k, _)| k.as_str() != "formats")
            .all(|(k, v)| &e[k] == v)
    }
}

/// The kernels kept for `key`, if the file has them measured under it (a size the transform
/// kernel exists in, a form the motion kernels exist in).
pub fn cached(file: &StateFile, key: &XfKey) -> Option<Kernels> {
    let all = file.get(MEMBER)?;
    let e = all.as_array()?.iter().find(|e| key.matches(e))?;
    let n = u32::try_from(e["chosen"].as_u64()?).ok()?;
    let sad = Sad::from_name(e["motion_sums"].as_str()?)?;
    tb_device::kernel::XF_BLOCKS
        .contains(&n)
        .then_some(Kernels { xf_blocks: n, sad })
}

/// Keeps `cal`, measured under `key` at Unix time `unix_s`, as the card's choice: it
/// replaces what the file held for the card; the other cards' are kept.
pub fn store(file: &StateFile, key: &XfKey, cal: &Calibration, unix_s: i64) -> std::io::Result<()> {
    let mut e = key.json();
    e.insert("chosen".into(), cal.chosen.into());
    e.insert("usual".into(), cal.usual.into());
    e.insert(
        "median_ms".into(),
        cal.median_ms
            .iter()
            .map(|(b, ms)| serde_json::json!([b, ms]))
            .collect::<Vec<_>>()
            .into(),
    );
    e.insert("motion_sums".into(), cal.sad.name().into());
    e.insert("motion_sums_usual".into(), cal.sad_usual.name().into());
    e.insert(
        "motion_sums_median_ms".into(),
        cal.sad_median_ms
            .iter()
            .map(|(s, ms)| serde_json::json!([s.name(), ms]))
            .collect::<Vec<_>>()
            .into(),
    );
    e.insert("measured_unix".into(), unix_s.into());
    file.update(MEMBER, |old| {
        let mut v: Vec<serde_json::Value> = old
            .and_then(|o| o.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|o| !key.same_card(o))
            .collect();
        v.push(serde_json::Value::Object(e));
        serde_json::Value::Array(v)
    })
}

/// Times the kernels on a device of its own (`kind`, made and dropped on this thread) with the
/// sessions `cfgs`: the key it was measured under and what it found, or why not. The card
/// may be running the plant's encoder meanwhile: both share it for the timing's length (about
/// two to four seconds), the encoder's ticks a little slower then, and each choice is timed
/// under the same load (the median of its ticks).
pub fn measure(
    kind: crate::config::VideoDevice,
    cfgs: &[SessionConfig],
) -> Result<(XfKey, Calibration), String> {
    use crate::config::VideoDevice;
    use tb_device_gpu::{Cuda, CudaDevice, Hip, HipDevice, Runtime};
    let opt = crate::video::encoder_options();
    let arenas = crate::video::arena_sizes(cfgs, 0, 0, (0, 0)).map_err(|e| e.to_string())?;
    fn time<R: Runtime>(
        d: tb_device_gpu::GpuDevice<R>,
        opt: &tb_m2v_encoder::EncoderOptions,
        cfgs: &[SessionConfig],
    ) -> (XfKey, Calibration) {
        let key = XfKey::new(&d.identity(), d.image().digest(), cfgs);
        let (_, cal) = tb_engine::calibrate::kernels(d, opt, cfgs, 5.0);
        (key, cal)
    }
    match kind {
        VideoDevice::Ref => Err("the reference kernels are not timed".into()),
        VideoDevice::Cuda(gpu) => {
            let d = CudaDevice::new(gpu as i32, arenas, &Cuda::IMAGE).map_err(|e| e.to_string())?;
            Ok(time(d, &opt, cfgs))
        }
        VideoDevice::Hip(gpu) => {
            let d = HipDevice::new(gpu as i32, arenas, &Hip::IMAGE).map_err(|e| e.to_string())?;
            Ok(time(d, &opt, cfgs))
        }
    }
}

/// The MPEG-2 sessions of `plant`, in order: what a timing times and a key names.
pub fn formats(plant: &crate::config::Plant) -> Vec<SessionConfig> {
    let plans: Vec<&crate::config::ProgramPlan> = plant
        .carriers
        .iter()
        .flat_map(|c| c.programs.iter())
        .collect();
    crate::video::mpeg2_configs(&plans)
}

/// The key a start of `kind` with the sessions `cfgs` would look for, read from the card
/// without a context (`tb_device_gpu::identify`: no arena, no kernel), so that a check costs
/// the runtime's initialization alone.
pub fn key_of(kind: crate::config::VideoDevice, cfgs: &[SessionConfig]) -> Result<XfKey, String> {
    use crate::config::VideoDevice;
    use tb_device_gpu::{Cuda, Hip, Runtime};
    match kind {
        VideoDevice::Ref => Err("the reference kernels are not timed".into()),
        VideoDevice::Cuda(gpu) => tb_device_gpu::identify::<Cuda>(gpu as i32)
            .map(|id| XfKey::new(&id, Cuda::IMAGE.digest(), cfgs))
            .map_err(|e| e.to_string()),
        VideoDevice::Hip(gpu) => tb_device_gpu::identify::<Hip>(gpu as i32)
            .map(|id| XfKey::new(&id, Hip::IMAGE.digest(), cfgs))
            .map_err(|e| e.to_string()),
    }
}

/// Times the kernels ([`measure`]) and keeps the choice in `file` (if any) at Unix time
/// `unix_s`: one line that says what was found and where it was kept, or why nothing was.
pub fn time_and_keep(
    kind: crate::config::VideoDevice,
    cfgs: &[SessionConfig],
    file: Option<&StateFile>,
    unix_s: i64,
) -> Result<String, String> {
    let (key, cal) = measure(kind, cfgs)?;
    let kept = match file {
        Some(f) if cal.skipped.is_none() => match store(f, &key, &cal, unix_s) {
            Ok(()) => "kept in the state file for the next start".to_owned(),
            Err(e) => format!("not kept: {e}"),
        },
        Some(_) => "not kept (the timing was given up)".to_owned(),
        None => "not kept (no state file)".to_owned(),
    };
    let found = cal.summary();
    tracing::info!(
        transform_blocks = cal.chosen,
        motion_sums = cal.sad.name(),
        seconds = cal.took.as_secs_f64(),
        found,
        not_timed = cal.skipped.as_deref().unwrap_or(""),
        "GPU kernels timed: {kept}"
    );
    Ok(format!(
        "{found}, in {:.2} s; {kept}",
        cal.took.as_secs_f64()
    ))
}

/// What `totalblonder --calibrate` was asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offline {
    /// Time the kernels whatever the state file holds.
    Always,
    /// Time them only when the state file has no choice under this start's key (the NixOS
    /// module's `ExecStartPre`): a start with nothing to time, or a plant that does not use
    /// the choice, does nothing.
    IfMissing,
}

/// `totalblonder --calibrate`: sets the card up as the server would, times the kernels and
/// keeps the choice in the state file, off the air (before the server starts). Refused while
/// a server answers on the plant's control address: on its card the timing would disturb its
/// output (`POST /api/gpu/calibrate` is the way then, with that warning). What was done, one
/// line, or why nothing could be.
pub fn offline(plant: &crate::config::Plant, mode: Offline) -> Result<String, String> {
    use crate::config::{MotionSums, TransformBlocks, VideoDevice};
    let used =
        plant.transform_blocks == TransformBlocks::Auto || plant.motion_sums == MotionSums::Auto;
    let settings = format!(
        "[tuning.gpu] transform_blocks is {:?}, motion_sums {:?}",
        plant.transform_blocks, plant.motion_sums
    );
    let skip = |why: &str| -> Result<String, String> {
        match mode {
            Offline::IfMissing => Ok(format!("nothing to time: {why}")),
            Offline::Always => Err(why.to_owned()),
        }
    };
    if plant.video == VideoDevice::Ref {
        return skip("the reference kernels are not timed");
    }
    if !used && mode == Offline::IfMissing {
        return Ok(format!(
            "nothing to time: neither setting uses a timing ({settings})"
        ));
    }
    let cfgs = formats(plant);
    if cfgs.is_empty() {
        return skip("no MPEG-2 program (the timed kernels code MPEG-2 only)");
    }
    let Some(path) = &plant.state else {
        return skip("no state file ([state]): a choice could not be kept");
    };
    if let Some(addr) = plant.control
        && std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(200))
            .is_ok()
    {
        return Err(format!(
            "a server answers on {addr}: timing beside it would disturb its output. Stop it \
             first, or ask it (POST /api/gpu/calibrate), which disturbs its output too"
        ));
    }
    let file = StateFile::new(path.clone());
    if mode == Offline::IfMissing {
        let key = key_of(plant.video, &cfgs)?;
        if let Some(k) = cached(&file, &key) {
            return Ok(format!(
                "kept for this card, driver and kernels: transform blocks of {}, \
                 motion sums {} (nothing timed)",
                k.xf_blocks,
                k.sad.name()
            ));
        }
    }
    let unix_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let line = time_and_keep(plant.video, &cfgs, Some(&file), unix_s)?;
    Ok(if used {
        line
    } else {
        format!("{line} (used only by a setting that is \"auto\": {settings})")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(driver: i32) -> DeviceIdentity {
        DeviceIdentity {
            runtime: "HIP",
            name: "AMD Radeon RX 7900 XTX".into(),
            pci_bus_id: "0000:03:00.0".into(),
            driver_version: driver,
        }
    }

    fn cfg(w: u32, h: u32) -> SessionConfig {
        SessionConfig {
            w,
            h,
            ..SessionConfig::default()
        }
    }

    fn cal(chosen: u32) -> Calibration {
        Calibration {
            chosen,
            usual: 64,
            median_ms: vec![(32, 3.4), (64, 3.5)],
            sad: Sad::Accumulated,
            sad_usual: Sad::Plain,
            sad_median_ms: vec![(Sad::Plain, 3.4), (Sad::Accumulated, 3.1)],
            skipped: None,
            took: std::time::Duration::from_secs(2),
        }
    }

    fn kept(xf_blocks: u32) -> Kernels {
        Kernels {
            xf_blocks,
            sad: Sad::Accumulated,
        }
    }

    /// A choice is read back under its key and under no other: another driver, build of the
    /// kernels is timed again, another line-up is not; another card's choice is kept beside it.
    #[test]
    fn a_choice_is_kept_per_card_under_its_key() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = StateFile::new(dir.path().join("state.json"));
        let formats = [cfg(704, 480), cfg(1920, 1088)];
        let key = XfKey::new(&card(60_342_131), 0xABCD, &formats);
        assert_eq!(cached(&file, &key), None);
        store(&file, &key, &cal(32), 1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &key), Some(kept(32)));
        assert_eq!(
            cached(&file, &XfKey::new(&card(60_342_132), 0xABCD, &formats)),
            None
        );
        assert_eq!(
            cached(&file, &XfKey::new(&card(60_342_131), 0xABCE, &formats)),
            None
        );
        // another line-up on the same card, driver and kernels: the same choice
        assert_eq!(
            cached(&file, &XfKey::new(&card(60_342_131), 0xABCD, &formats[..1])),
            Some(kept(32))
        );
        // another card beside it; the same card measured again replaces its entry
        let mut other = card(1);
        other.pci_bus_id = "0000:04:00.0".into();
        let k2 = XfKey::new(&other, 0xABCD, &formats);
        store(&file, &k2, &cal(16), 2).unwrap_or_else(|e| panic!("{e}"));
        let k3 = XfKey::new(&card(60_342_132), 0xABCD, &formats);
        store(&file, &k3, &cal(64), 3).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &k2), Some(kept(16)));
        assert_eq!(cached(&file, &k3), Some(kept(64)));
        assert_eq!(cached(&file, &key), None);
        let all = file.get(MEMBER).unwrap_or_default();
        assert_eq!(all.as_array().map(Vec::len), Some(2));
        // the rest of the file is untouched
        file.claim_source_ids(&[(7, "news".into())])
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &k3), Some(kept(64)));
        assert!(file.reused_source_ids(&[(7, "sport".into())]).len() == 1);
    }

    fn plant() -> crate::config::Plant {
        let mut p =
            crate::config::load(crate::config::tests::EXAMPLE).unwrap_or_else(|e| panic!("{e}"));
        p.video = crate::config::VideoDevice::Hip(0);
        p.transform_blocks = crate::config::TransformBlocks::Auto;
        p.control = None;
        p
    }

    /// `--calibrate --if-missing` (the unit's `ExecStartPre`) does nothing, and succeeds, where
    /// a start would not use a timing; `--calibrate` asked outright says why it cannot time.
    /// Neither touches the card in these cases.
    #[test]
    fn offline_times_only_what_a_start_would_use() {
        use crate::config::{MotionSums, TransformBlocks, VideoDevice};
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut p = plant();
        p.video = VideoDevice::Ref;
        p.state = Some(dir.path().join("state.json"));
        assert!(offline(&p, Offline::IfMissing).is_ok_and(|l| l.starts_with("nothing to time")));
        assert!(offline(&p, Offline::Always).is_err());
        let mut p = plant();
        p.state = Some(dir.path().join("state.json"));
        p.transform_blocks = TransformBlocks::Usual;
        p.motion_sums = MotionSums::Usual;
        assert!(offline(&p, Offline::IfMissing).is_ok_and(|l| l.starts_with("nothing to time")));
        p.transform_blocks = TransformBlocks::Fixed(32);
        p.motion_sums = MotionSums::Fixed(Sad::Plain);
        assert!(offline(&p, Offline::IfMissing).is_ok_and(|l| l.starts_with("nothing to time")));
        let mut p = plant();
        p.state = None;
        assert!(offline(&p, Offline::IfMissing).is_ok_and(|l| l.contains("no state file")));
        assert!(offline(&p, Offline::Always).is_err_and(|e| e.contains("no state file")));
    }

    /// Never beside a running server: one that answers on the plant's control address makes
    /// `--calibrate` fail, with what to do instead, before the card is touched.
    #[test]
    fn offline_refuses_beside_a_running_server() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("{e}"));
        let mut p = plant();
        p.state = Some(dir.path().join("state.json"));
        p.control = Some(server.local_addr().unwrap_or_else(|e| panic!("{e}")));
        for mode in [Offline::IfMissing, Offline::Always] {
            let e = offline(&p, mode).expect_err("refused");
            assert!(e.contains("a server answers"), "{e}");
            assert!(e.contains("/api/gpu/calibrate"), "{e}");
        }
        assert!(!dir.path().join("state.json").exists());
    }

    /// A size the kernel does not exist in, an entry without the motion kernels' form (one kept
    /// before they had two), or a damaged entry, is not used.
    #[test]
    fn a_damaged_choice_is_not_used() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = StateFile::new(dir.path().join("state.json"));
        let key = XfKey::new(&card(1), 1, &[cfg(704, 480)]);
        store(&file, &key, &cal(24), 1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &key), None);
        store(&file, &key, &cal(32), 1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &key), Some(kept(32)));
        file.update(MEMBER, |old| {
            let mut v = old.unwrap_or_default();
            if let Some(e) = v.get_mut(0).and_then(|e| e.as_object_mut()) {
                e.remove("motion_sums");
            }
            v
        })
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &key), None);
        file.update(MEMBER, |_| serde_json::json!("garbage"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &key), None);
    }
}
