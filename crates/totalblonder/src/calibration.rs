//! The transform kernel's thread blocks, timed on the card once and kept in the state file
//! (`[tuning.gpu] transform_blocks = "auto"`, SPEC §13.3).
//!
//! The fastest size of thread block is a property of the card, its driver, the kernels and
//! the formats coded (`tb_engine::calibrate`). Timing it takes one to two and a half seconds
//! of the card, which a start cannot spend: every carrier would be silent that much longer.
//! So the choice is kept in the state file, keyed by what it depends on ([`XfKey`]), and a
//! start reads it there. A start that finds none (a new card, driver, build of the kernels or
//! set of formats) runs with the card's usual size and times the sizes in the background once
//! it is on air ([`measure`]); the choice applies from the next start. `POST
//! /api/gpu/calibrate` times them again on request.

use tb_device_gpu::DeviceIdentity;
use tb_engine::calibrate::Calibration;
use tb_m2v_encoder::SessionConfig;

use crate::tables::StateFile;

/// The state file's member that holds the choices, one per card.
pub const MEMBER: &str = "transform_blocks";

/// What a choice depends on: the card and its driver, the kernels and the formats timed.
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
    /// The sessions timed: each MPEG-2 format of the plant, in order.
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

    /// The entry was measured under this key.
    fn matches(&self, e: &serde_json::Value) -> bool {
        self.json().iter().all(|(k, v)| &e[k] == v)
    }
}

/// The size kept for `key`, if the file has one measured under it (and it is a size the
/// transform kernel exists in).
pub fn cached(file: &StateFile, key: &XfKey) -> Option<u32> {
    let all = file.get(MEMBER)?;
    let e = all.as_array()?.iter().find(|e| key.matches(e))?;
    let n = u32::try_from(e["chosen"].as_u64()?).ok()?;
    tb_device::kernel::XF_BLOCKS.contains(&n).then_some(n)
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

/// Times the sizes on a device of its own (`kind`, made and dropped on this thread) with the
/// sessions `cfgs`: the key it was measured under and what it found, or why not. The card
/// may be running the plant's encoder meanwhile: both share it for the timing's length (about
/// two seconds), the encoder's ticks a little slower then, and each size is timed under the
/// same load (the median of its ticks).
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
        let (_, cal) = tb_engine::calibrate::xf_blocks(d, opt, cfgs, 5.0);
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
            skipped: None,
            took: std::time::Duration::from_secs(2),
        }
    }

    /// A choice is read back under its key and under no other: another driver, build of the
    /// kernels or set of formats is timed again; another card's choice is kept beside it.
    #[test]
    fn a_choice_is_kept_per_card_under_its_key() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = StateFile::new(dir.path().join("state.json"));
        let formats = [cfg(704, 480), cfg(1920, 1088)];
        let key = XfKey::new(&card(60_342_131), 0xABCD, &formats);
        assert_eq!(cached(&file, &key), None);
        store(&file, &key, &cal(32), 1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &key), Some(32));
        assert_eq!(
            cached(&file, &XfKey::new(&card(60_342_132), 0xABCD, &formats)),
            None
        );
        assert_eq!(
            cached(&file, &XfKey::new(&card(60_342_131), 0xABCE, &formats)),
            None
        );
        assert_eq!(
            cached(&file, &XfKey::new(&card(60_342_131), 0xABCD, &formats[..1])),
            None
        );
        // another card beside it; the same card measured again replaces its entry
        let mut other = card(1);
        other.pci_bus_id = "0000:04:00.0".into();
        let k2 = XfKey::new(&other, 0xABCD, &formats);
        store(&file, &k2, &cal(16), 2).unwrap_or_else(|e| panic!("{e}"));
        let k3 = XfKey::new(&card(60_342_132), 0xABCD, &formats);
        store(&file, &k3, &cal(64), 3).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &k2), Some(16));
        assert_eq!(cached(&file, &k3), Some(64));
        assert_eq!(cached(&file, &key), None);
        let all = file.get(MEMBER).unwrap_or_default();
        assert_eq!(all.as_array().map(Vec::len), Some(2));
        // the rest of the file is untouched
        file.claim_source_ids(&[(7, "news".into())])
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &k3), Some(64));
        assert!(file.reused_source_ids(&[(7, "sport".into())]).len() == 1);
    }

    /// A size the kernel does not exist in, or a damaged entry, is not used.
    #[test]
    fn a_damaged_choice_is_not_used() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = StateFile::new(dir.path().join("state.json"));
        let key = XfKey::new(&card(1), 1, &[cfg(704, 480)]);
        store(&file, &key, &cal(24), 1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &key), None);
        file.update(MEMBER, |_| serde_json::json!("garbage"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(cached(&file, &key), None);
    }
}
