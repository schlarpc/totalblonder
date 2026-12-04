//! Hardware decoding in the sandboxed worker: NVDEC through the `cuda` hwaccel on the machine
//! with the NVIDIA card (nixark), VA-API through the `vaapi` hwaccel on one with an AMD card
//! (bagel). Ignored by default; run with `--ignored` and the tests of the machine's card
//! (`nvdec` or `vaapi` as the filter). The clip is made with the `ffmpeg` program when it is on
//! PATH, else taken from `TB_GPU_CLIP` (an Annex B H.264 file with access unit delimiters,
//! 320x240, 60 pictures, made elsewhere with `tests/common` `h264`), with its reference decode
//! in `TB_GPU_CLIP.yuv` (`ffmpeg -i clip -f rawvideo -pix_fmt yuv420p`).
//!
//! Two sets of tests. The first takes every picture through host memory
//! (`av_hwframe_transfer_data` in the worker). The second keeps the pictures on the card
//! (`device_frames`): each arrives as a place in device memory, which the test reads back
//! with the server's GPU adapter (`tb-device-gpu`: the exported region on CUDA, the imported
//! DMA-BUF on HIP) and compares with the software decode.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::collections::HashMap;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use tb_decoder_client::proto::pool::plane_shapes;
use tb_decoder_client::proto::wire::{Fault, HwDecode, OutputSpec, StreamOpen};
use tb_decoder_client::{
    Decoded, Decoder, DecoderPool, DeviceFrame, DeviceRegion, Event, Place, PoolConfig, Surface,
};
use tb_device::ArenaSizes;
use tb_device_gpu::{Cuda, CudaDevice, Hip, HipDevice, Runtime, ShareId};
use tb_media::{CodecId, DecodeOn, InputEvent, PixelFormat};

const W: usize = 320;
const H: usize = 240;
/// Bytes of one picture of the reference (planar 4:2:0).
const FB: usize = W * H * 3 / 2;
/// The region the CUDA tests export: room for some hundred pictures of the clip.
const REGION: u64 = 64 << 20;
/// The adapter of the tests makes no plans: small arenas.
const ARENAS: ArenaSizes = ArenaSizes {
    device: 16 << 20,
    host: 16 << 20,
};

fn need_nvidia() {
    assert!(
        std::path::Path::new("/dev/nvidia0").exists(),
        "no /dev/nvidia0 here"
    );
}

fn need_render_node() {
    assert!(
        std::path::Path::new("/dev/dri/renderD128").exists(),
        "no /dev/dri/renderD128 here"
    );
}

#[test]
#[ignore = "needs the NVIDIA card and driver"]
fn nvdec_in_the_sandbox_matches_software() {
    need_nvidia();
    gpu_decode_matches_software(HwDecode::Cuda);
}

#[test]
#[ignore = "needs an AMD card, its DRM render node and Mesa's VA driver"]
fn vaapi_in_the_sandbox_matches_software() {
    need_render_node();
    gpu_decode_matches_software(HwDecode::Vaapi);
}

#[test]
#[ignore = "needs the NVIDIA card and driver"]
fn nvdec_device_frames_match_software() {
    need_nvidia();
    device_frames_match_software(&mut Card::cuda());
}

#[test]
#[ignore = "needs an AMD card, its DRM render node, Mesa's VA driver and HIP"]
fn vaapi_device_frames_match_software() {
    need_render_node();
    device_frames_match_software(&mut Card::hip());
}

#[test]
#[ignore = "needs the NVIDIA card and driver"]
fn nvdec_device_frames_of_a_second_worker() {
    need_nvidia();
    a_second_worker_hands_over_device_frames(&mut Card::cuda());
}

#[test]
#[ignore = "needs an AMD card, its DRM render node, Mesa's VA driver and HIP"]
fn vaapi_device_frames_of_a_second_worker() {
    need_render_node();
    a_second_worker_hands_over_device_frames(&mut Card::hip());
}

/// A decoder that is given its region while it runs, and then another (SPEC §13.4, "Picture
/// regions on air"): without a region its pictures come through host memory, none lost;
/// given one, its pictures are on the card in it; given a second, they are in that one;
/// the frames kept from the first still hold their pictures, and the first is the
/// decoder's until they are dropped. One session throughout: the worker is not started
/// again and no picture is missing.
#[test]
#[ignore = "needs the NVIDIA card and driver"]
fn nvdec_a_decoder_is_given_a_region_and_then_another() {
    need_nvidia();
    let mut card = Card::cuda();
    let (aus, want) = clip();
    let mut cfg = config_for(card.hw());
    cfg.device_slots = 8;
    let first = match &card {
        Card::Cuda { region, .. } => *region,
        Card::Hip { .. } => unreachable!(),
    };
    let mut dec = DecoderPool::new(cfg)
        .unwrap()
        .spawn_for_regions("test", None)
        .unwrap();
    assert!(dec.wait_ready(Duration::from_secs(20)), "worker not ready");
    // (picture, the region it came in: `None` through host memory)
    let mut seen: Vec<(usize, Option<u32>)> = Vec::new();
    let mut kept: Vec<(usize, DeviceFrame)> = Vec::new();
    let mut on = |card: &mut Card, f: Decoded| match f {
        Decoded::Video(v) => {
            let n = picture_of(v.desc.pts);
            seen.push((n, None));
        }
        Decoded::DeviceVideo(d) => {
            let n = picture_of(d.desc.pts);
            card.check(&d, n, &want);
            let Place::Region { region, .. } = d.place() else {
                panic!("not in a region")
            };
            seen.push((n, Some(region)));
            if region == 1 && kept.len() < 2 {
                kept.push((n, d));
            }
        }
        _ => {}
    };
    let packets = |r: std::ops::Range<usize>| -> Vec<InputEvent> {
        r.map(|i| packet(0, i as i64 * 3000, 3000, i % 30 == 0, aus[i].clone()))
            .collect()
    };
    // no region: through host memory
    send_paced(&mut dec, session(&aus, 0..12, false), &mut |f| {
        on(&mut card, f)
    });
    settle(&mut dec, &mut |f| on(&mut card, f));
    // its first region
    dec.set_region(Some(first)).unwrap();
    assert!(dec.has_region(1));
    send_paced(&mut dec, packets(12..28), &mut |f| on(&mut card, f));
    settle(&mut dec, &mut |f| on(&mut card, f));
    // a larger one
    let second = card.another(2, 2 * REGION);
    dec.set_region(Some(second)).unwrap();
    send_paced(&mut dec, packets(28..44), &mut |f| on(&mut card, f));
    settle(&mut dec, &mut |f| on(&mut card, f));
    eprintln!("pictures and their regions: {seen:?}");
    let count = |r: Option<u32>| seen.iter().filter(|s| s.1 == r).count();
    eprintln!(
        "through host memory {}, in the first region {}, in the second {}",
        count(None),
        count(Some(1)),
        count(Some(2))
    );
    // every picture once, in order
    assert!(seen.len() >= 40, "{}", seen.len());
    assert!(seen.iter().enumerate().all(|(i, s)| s.0 == i), "{seen:?}");
    // through host memory before the first region and not after it was given
    assert!(seen[..10].iter().all(|s| s.1.is_none()), "{seen:?}");
    assert!(count(Some(1)) >= 12 && count(Some(2)) >= 10, "{seen:?}");
    // from the first picture of a region on, none before it comes in the region before
    let from1 = seen.iter().position(|s| s.1 == Some(1)).unwrap();
    let from2 = seen.iter().position(|s| s.1 == Some(2)).unwrap();
    assert!(from1 <= 14 && (26..=31).contains(&from2), "{from1} {from2}");
    assert!(
        seen[from1..from2].iter().all(|s| s.1 == Some(1)),
        "{seen:?}"
    );
    assert!(seen[from2..].iter().all(|s| s.1 == Some(2)), "{seen:?}");
    // the first region is the decoder's while frames in it are held, and they are intact
    assert_eq!(kept.len(), 2);
    assert!(dec.has_region(1) && dec.has_region(2));
    for (k, d) in &kept {
        card.check(d, *k, &want);
    }
    drop(kept);
    settle(&mut dec, &mut |_| {});
    assert!(!dec.has_region(1) && dec.has_region(2));
    let stats = dec.stats();
    eprintln!("stats: {stats:?}");
    assert_eq!(stats.violations, 0);
    dec.shutdown(Duration::from_secs(2));
}

#[test]
#[ignore = "needs the NVIDIA card and driver"]
fn nvdec_held_device_frames_fall_back_to_host_and_resume() {
    need_nvidia();
    held_device_frames_fall_back_to_host_and_resume(&mut Card::cuda());
}

#[test]
#[ignore = "needs an AMD card, its DRM render node, Mesa's VA driver and HIP"]
fn vaapi_held_device_frames_fall_back_to_host_and_resume() {
    need_render_node();
    held_device_frames_fall_back_to_host_and_resume(&mut Card::hip());
}

#[test]
#[ignore = "needs the NVIDIA card and driver"]
fn nvdec_without_device_slots_hands_over_host_frames() {
    need_nvidia();
    without_device_slots_pictures_are_host_frames(HwDecode::Cuda);
}

#[test]
#[ignore = "needs an AMD card, its DRM render node and Mesa's VA driver"]
fn vaapi_without_device_slots_hands_over_host_frames() {
    need_render_node();
    without_device_slots_pictures_are_host_frames(HwDecode::Vaapi);
}

/// A region smaller than the slots asked for: the pool has the slots that fit, the pictures
/// beyond them go through the host, and none is lost.
#[test]
#[ignore = "needs the NVIDIA card and driver"]
fn nvdec_small_region_gets_fewer_slots() {
    need_nvidia();
    let (aus, want) = clip();
    // three slots of 320x240 NV12 with rows of 320 bytes (115,200 bytes each)
    let mut card = Card::cuda_with(3 * 115_200 + 4096);
    let mut cfg = config_for(card.hw());
    cfg.device_slots = 16;
    let mut dec = card.spawn(cfg);
    let mut held = Vec::new();
    let mut host = 0usize;
    let mut n = 0usize;
    let mut on = |f: Decoded| {
        match f {
            Decoded::DeviceVideo(d) => held.push((n, d)),
            Decoded::Video(v) => {
                check_host_picture(&v, n, &want);
                host += 1;
            }
            Decoded::Audio(_) => panic!(),
        }
        n += 1;
    };
    send_all(&mut dec, session(&aus, 0..aus.len(), true), &mut on);
    drain(&mut dec, &mut on, Duration::from_secs(60));
    assert_eq!(n, aus.len());
    assert_eq!(held.len(), 3, "the slots that fit the region");
    assert_eq!(host, aus.len() - 3);
    for (k, d) in &held {
        card.check(d, *k, &want);
    }
    assert_eq!(dec.stats().pools_denied, 0);
    drop(held);
    dec.shutdown(Duration::from_secs(2));
}

/// The clip as access units, and its software decode (planar 4:2:0, picture after picture).
/// Made once for the process: the tests run in parallel and share the files.
#[test]
#[ignore = "needs the NVIDIA card and driver"]
fn nvdec_a_worker_made_ahead_decodes_on_the_card_after_it_idled() {
    need_nvidia();
    a_worker_made_ahead_decodes_on_the_card_after_it_idled(&mut Card::cuda());
}

#[test]
#[ignore = "needs an AMD card, its DRM render node, Mesa's VA driver and HIP"]
fn vaapi_a_worker_made_ahead_decodes_on_the_card_after_it_idled() {
    need_render_node();
    a_worker_made_ahead_decodes_on_the_card_after_it_idled(&mut Card::hip());
}

/// A worker made ahead (SPEC §13.4, "Decoder workers made ahead") waits with its device
/// open and nothing to do, for `TB_READY_IDLE_S` seconds (2 without it; an hour and more in
/// the runs STATUS §1.6x names), is then asked whether its device answers and handed an
/// input: every picture of the clip is decoded on the card and stays there, and equals the
/// software decode. Nothing was started for the input: its worker is the one that waited.
/// While it waits its card memory is printed (CUDA: what the driver says is in use, with
/// the pool's two workers and without).
fn a_worker_made_ahead_decodes_on_the_card_after_it_idled(card: &mut Card) {
    let idle = std::env::var("TB_READY_IDLE_S")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(2);
    let (aus, want) = clip();
    let mut cfg = config_for(card.hw());
    cfg.device_slots = 16;
    // (a worker that idles is not a worker that stalls: nothing of its watchdog runs)
    let before = card.used();
    let pool = DecoderPool::new(cfg).unwrap();
    pool.set_ready_workers(2);
    let end = Instant::now() + Duration::from_secs(30);
    while pool.ready_stats().ready < 2 {
        assert!(Instant::now() < end, "the pool did not fill");
        std::thread::sleep(Duration::from_millis(10));
    }
    let pids = pool.ready_pids();
    if let (Some(b), Some(a)) = (before, card.used()) {
        eprintln!(
            "two ready workers hold {} MiB of the card ({} MiB each)",
            a.saturating_sub(b) >> 20,
            a.saturating_sub(b) >> 21
        );
    }
    eprintln!("idling for {idle} s");
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(idle) {
        std::thread::sleep(Duration::from_secs(1).min(Duration::from_secs(idle)));
        assert_eq!(
            pool.ready_pids(),
            pids,
            "a ready worker ended while it idled"
        );
    }
    let region = match card {
        Card::Cuda { region, .. } => Some(*region),
        Card::Hip { .. } => None,
    };
    let t = Instant::now();
    let mut dec = pool.spawn_on("after-idling", region).unwrap();
    eprintln!(
        "handed out in {:?} after {:?} of waiting",
        t.elapsed(),
        began.elapsed()
    );
    assert!(dec.is_ready(), "the worker made ahead was not taken");
    assert_eq!(dec.worker_pid(), Some(pids[0]));
    let s = pool.ready_stats();
    assert_eq!(
        (
            s.handed_out,
            s.discarded_died + s.discarded_no_answer + s.discarded_device_lost
        ),
        (1, 0),
        "{s:?}"
    );
    let mut n = 0usize;
    let mut on = |f: Decoded| {
        let Decoded::DeviceVideo(d) = f else {
            panic!("picture {n} came through host memory")
        };
        card.check(&d, n, &want);
        n += 1;
    };
    send_paced(&mut dec, session(&aus, 0..aus.len(), true), &mut on);
    drain(&mut dec, &mut on, Duration::from_secs(60));
    assert_eq!(n, aus.len());
    let stats = dec.stats();
    assert_eq!(stats.device_frames, aus.len() as u64);
    assert_eq!((stats.violations, stats.pools_denied), (0, 0));
    assert_eq!(stats.supervisor.crash, 0);
    dec.shutdown(Duration::from_secs(2));
}

fn clip() -> (Vec<Vec<u8>>, Vec<u8>) {
    static CLIP: std::sync::OnceLock<(Vec<Vec<u8>>, Vec<u8>)> = std::sync::OnceLock::new();
    CLIP.get_or_init(make_clip).clone()
}

fn make_clip() -> (Vec<Vec<u8>>, Vec<u8>) {
    let (clip, want) = match std::env::var_os("TB_GPU_CLIP") {
        Some(p) => {
            let p = PathBuf::from(p);
            let mut y = p.clone().into_os_string();
            y.push(".yuv");
            (p, std::fs::read(y).unwrap())
        }
        None => {
            assert!(have_ffmpeg());
            let d = dir("gpu");
            let c = h264(&d, "320x240", 60, &[]);
            let r = reference(&c, &["-f", "rawvideo", "-pix_fmt", "yuv420p"]);
            (c, r)
        }
    };
    let aus = split_aud(&std::fs::read(&clip).unwrap());
    assert_eq!(want.len(), aus.len() * FB, "the reference of another clip");
    (aus, want)
}

/// The tests' configuration for a hardware decoder. Bisecting aids: `TB_GPU_RELAX` with
/// `ns`, `mount`, `pid`, `landlock` turns those layers off, `errno` makes the filter refuse
/// instead of kill.
fn config_for(hw: HwDecode) -> PoolConfig {
    let mut c = config();
    c.hw = hw;
    let relax = std::env::var("TB_GPU_RELAX").unwrap_or_default();
    let off = tb_sandbox::Requirement::Off;
    let relaxed = c.sandbox.best_effort_mut().unwrap();
    if relax.contains("ns") {
        relaxed.policy.user_ns = off;
        relaxed.policy.mount_ns = off;
        relaxed.policy.pid_ns = off;
        relaxed.policy.net_ns = off;
        relaxed.policy.ipc_ns = off;
        relaxed.policy.uts_ns = off;
    }
    if relax.contains("mount") {
        relaxed.policy.mount_ns = off;
    }
    if relax.contains("pid") {
        relaxed.policy.pid_ns = off;
    }
    if relax.contains("errno") {
        relaxed.seccomp = tb_decoder_client::proto::wire::SeccompMode::Errno;
    }
    if relax.contains("landlock") {
        relaxed.policy.landlock = off;
    }
    c
}

/// The pictures `range` of the clip as a session: the stream (announced by the decoder's
/// configuration: on the device, with device frames if it has device slots), a packet per
/// picture with the picture's number as its time, and the end if `end`.
fn session(aus: &[Vec<u8>], range: std::ops::Range<usize>, end_it: bool) -> Vec<InputEvent> {
    let mut evs = vec![InputEvent::Streams(vec![video_stream(0, CodecId::H264)])];
    for i in range {
        evs.push(packet(
            0,
            i as i64 * 3000,
            3000,
            i % 30 == 0,
            aus[i].clone(),
        ));
    }
    if end_it {
        evs.push(end());
    }
    evs
}

/// Takes frames until none has come for half a second (a session without an end has no
/// `Drained` to wait for).
fn settle(dec: &mut Decoder, on: &mut impl FnMut(Decoded)) {
    let mut last = Instant::now();
    while last.elapsed() < Duration::from_millis(500) {
        if let Some(f) = dec.poll(Some(Instant::now() + Duration::from_millis(50))) {
            on(f);
            last = Instant::now();
        }
    }
}

/// Sends the events at the pace of a consumer that keeps up: after each, the frames that come
/// within a few milliseconds are taken, and the slots of those `on` dropped are given back
/// before the next event goes out. (A worker that gets a whole clip at once decodes it faster
/// than slots come back, and hands over through host memory what finds no device slot: that
/// is the fallback, which has its own test.)
fn send_paced(dec: &mut Decoder, evs: Vec<InputEvent>, on: &mut impl FnMut(Decoded)) {
    for ev in evs {
        send_all(dec, vec![ev], on);
        while let Some(f) = dec.poll(Some(Instant::now() + Duration::from_millis(15))) {
            on(f);
        }
        // (the call that sends the releases of what was just dropped)
        assert!(dec.poll(None).is_none());
    }
}

/// The number of the picture a frame is, from its time.
fn picture_of(pts: Option<i64>) -> usize {
    usize::try_from(pts.unwrap() / 3000).unwrap()
}

/// Compares NV12 planes (rows without padding) with picture `n` of the reference.
fn check_nv12(y: &[u8], uv: &[u8], n: usize, want: &[u8]) {
    let want = &want[n * FB..(n + 1) * FB];
    assert!(y == &want[..W * H], "picture {n}: luma differs");
    let (u, v) = want[W * H..].split_at(W * H / 4);
    for i in 0..W * H / 4 {
        assert_eq!(
            (uv[2 * i], uv[2 * i + 1]),
            (u[i], v[i]),
            "picture {n}: chroma {i}"
        );
    }
}

/// A picture that came through host memory from the hardware decoder is picture `n`.
fn check_host_picture(v: &tb_decoder_client::VideoFrame, n: usize, want: &[u8]) {
    // device frames come back as NV12 (av_hwframe_transfer_data)
    assert_eq!(
        v.desc.format,
        PixelFormat::Nv12,
        "not decoded on the device"
    );
    assert_eq!(v.desc.source.decoded_on, DecodeOn::Device);
    assert_eq!((v.desc.source.width, v.desc.source.height), (320, 240));
    assert_eq!(picture_of(v.desc.pts), n);
    let rows = |plane: usize, rows: usize| -> Vec<u8> {
        (0..rows).flat_map(|r| v.row(plane, r).unwrap()).collect()
    };
    check_nv12(&rows(0, H), &rows(1, H / 2), n, want);
}

/// The card of the machine, as the server would hold it: the adapter that reads device
/// frames back, and what a decoder on it is given.
enum Card {
    /// NVIDIA: a region exported for the decoder.
    Cuda {
        dev: Box<CudaDevice>,
        share: ShareId,
        region: DeviceRegion,
        /// Regions exported after the first ([`Card::another`]).
        more: Vec<(DeviceRegion, ShareId)>,
    },
    /// AMD: the worker's surfaces, imported once each and kept by the `Arc`'s identity (the
    /// clone held here keeps that identity from being reused).
    Hip {
        dev: Box<HipDevice>,
        imports: HashMap<*const Surface, (Arc<Surface>, ShareId)>,
    },
}

impl Card {
    fn cuda() -> Self {
        Self::cuda_with(REGION)
    }

    fn cuda_with(len: u64) -> Self {
        let mut dev = Box::new(CudaDevice::new(0, ARENAS, &Cuda::IMAGE).unwrap());
        let (share, handle) = dev.share_export(len).unwrap();
        Self::Cuda {
            dev,
            share,
            region: DeviceRegion { id: 1, handle, len },
            more: Vec::new(),
        }
    }

    /// One more exported region of `len` bytes, named `id`.
    fn another(&mut self, id: u32, len: u64) -> DeviceRegion {
        let Self::Cuda { dev, more, .. } = self else {
            panic!("only CUDA exports regions")
        };
        let (share, handle) = dev.share_export(len).unwrap();
        let region = DeviceRegion { id, handle, len };
        more.push((region, share));
        region
    }

    fn hip() -> Self {
        Self::Hip {
            dev: Box::new(HipDevice::new(0, ARENAS, &Hip::IMAGE).unwrap()),
            imports: HashMap::new(),
        }
    }

    fn hw(&self) -> HwDecode {
        match self {
            Self::Cuda { .. } => HwDecode::Cuda,
            Self::Hip { .. } => HwDecode::Vaapi,
        }
    }

    /// A decoder on this card (with the region, on CUDA), ready.
    fn spawn(&self, cfg: PoolConfig) -> Decoder {
        let region = match self {
            Self::Cuda { region, .. } => Some(*region),
            Self::Hip { .. } => None,
        };
        let mut d = DecoderPool::new(cfg)
            .unwrap()
            .spawn_on("test", region)
            .unwrap();
        assert!(d.wait_ready(Duration::from_secs(20)), "worker not ready");
        eprintln!("confinement: {}", d.confinement().unwrap());
        d
    }

    /// The card's memory in use, bytes, as its runtime says.
    fn used(&mut self) -> Option<u64> {
        match self {
            Self::Cuda { dev, .. } => dev.mem_info().map(|(free, total)| total - free),
            Self::Hip { dev, .. } => dev.mem_info().map(|(free, total)| total - free),
        }
    }

    /// Surfaces imported so far (HIP).
    fn imports(&self) -> usize {
        match self {
            Self::Cuda { .. } => 0,
            Self::Hip { imports, .. } => imports.len(),
        }
    }

    /// Reads `len` bytes at `off` of the frame's memory (its slot of the region, or its
    /// surface) from the card.
    fn read(&mut self, f: &DeviceFrame, off: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        match (self, f.place()) {
            (
                Self::Cuda {
                    dev,
                    share,
                    region,
                    more,
                },
                Place::Region {
                    region: id,
                    offset,
                    len: slot,
                },
            ) => {
                let (region, share) = std::iter::once(&(*region, *share))
                    .chain(more.iter())
                    .find(|(r, _)| r.id == id)
                    .copied()
                    .expect("a frame in a region nobody exported");
                assert!(off + len as u64 <= slot, "a read beyond the slot");
                assert!(offset + slot <= region.len, "a slot beyond the region");
                dev.share_read(share, offset + off, &mut out).unwrap();
            }
            (Self::Hip { dev, imports }, Place::Surface(s)) => {
                assert!(off + len as u64 <= s.len(), "a read beyond the surface");
                let (_, id) = imports.entry(Arc::as_ptr(s)).or_insert_with(|| {
                    let id = dev.share_import(s.as_fd(), s.len()).unwrap();
                    (Arc::clone(s), id)
                });
                dev.share_read(*id, off, &mut out).unwrap();
            }
            _ => panic!("a frame in memory this card does not hand out"),
        }
        out
    }

    /// The device frame is picture `n` of the reference: NV12 as decoded, described as a
    /// device frame must be, and its pixels on the card equal the software decode's.
    fn check(&mut self, f: &DeviceFrame, n: usize, want: &[u8]) {
        let d = &f.desc;
        assert_eq!(d.format, PixelFormat::Nv12);
        assert_eq!((d.width, d.height), (W as u32, H as u32));
        assert_eq!(d.source.decoded_on, DecodeOn::Device);
        assert_eq!((d.source.width, d.source.height), (320, 240));
        assert!(!d.source.ten_bit && !d.corrupt && d.active.is_none());
        assert_eq!(picture_of(d.pts), n);
        let shapes = plane_shapes(d.format, d.width, d.height);
        assert_eq!(d.planes.len(), 2);
        let mut planes = Vec::new();
        for (p, (row, rows)) in d.planes.iter().zip(shapes) {
            assert!(
                p.offset.is_multiple_of(4) && p.stride.is_multiple_of(4),
                "{p:?}"
            );
            let (row, rows, stride) = (row as usize, rows as usize, p.stride as usize);
            let all = self.read(f, u64::from(p.offset), stride * (rows - 1) + row);
            let packed: Vec<u8> = all
                .chunks(stride)
                .flat_map(|r| r[..row].iter().copied())
                .collect();
            planes.push(packed);
        }
        check_nv12(&planes[0], &planes[1], n, want);
    }
}

/// A clip decoded in the sandboxed worker on the machine's hardware decoder equals the
/// software decode, picture for picture.
fn gpu_decode_matches_software(hw: HwDecode) {
    let (aus, want) = clip();
    let mut dec = spawn(config_for(hw));
    eprintln!("confinement: {}", dec.confinement().unwrap());
    let mut n = 0usize;
    let mut on = |f: Decoded| {
        let Decoded::Video(v) = f else { panic!() };
        check_host_picture(&v, n, &want);
        n += 1;
    };
    send_all(&mut dec, session(&aus, 0..aus.len(), true), &mut on);
    drain(&mut dec, &mut on, Duration::from_secs(60));
    assert_eq!(n, aus.len());
    eprintln!("stats: {:?}", dec.stats());
    dec.shutdown(Duration::from_secs(2));
}

/// With device slots, every picture of the clip stays on the card: it arrives as a device
/// frame, and what the server's adapter reads from the place it names equals the software
/// decode.
fn device_frames_match_software(card: &mut Card) {
    let (aus, want) = clip();
    let mut cfg = config_for(card.hw());
    cfg.device_slots = 16;
    let mut dec = card.spawn(cfg);
    let mut n = 0usize;
    let mut on = |f: Decoded| {
        let Decoded::DeviceVideo(d) = f else {
            panic!("picture {n} came through host memory")
        };
        card.check(&d, n, &want);
        n += 1;
        // (dropped here: the slot goes back)
    };
    send_paced(&mut dec, session(&aus, 0..aus.len(), true), &mut on);
    drain(&mut dec, &mut on, Duration::from_secs(60));
    assert_eq!(n, aus.len());
    let stats = dec.stats();
    eprintln!("stats: {stats:?}; surfaces imported: {}", card.imports());
    assert_eq!(stats.device_frames, aus.len() as u64);
    assert_eq!(stats.video_frames, aus.len() as u64);
    assert_eq!((stats.violations, stats.pools_denied), (0, 0));
    assert_eq!(stats.worker.dropped_no_slot, 0);
    // a surface is bound to a slot once: never more imports than slots
    assert!(card.imports() <= 16);
    dec.shutdown(Duration::from_secs(2));
}

/// A worker dies in mid-stream and the next one takes over: its pictures are device frames
/// again (on CUDA, in the same region, opened again), and the frames kept from the first
/// worker still hold their pictures afterwards (their memory was not given to the second).
fn a_second_worker_hands_over_device_frames(card: &mut Card) {
    let (aus, want) = clip();
    let mut cfg = config_for(card.hw());
    cfg.device_slots = 16;
    // every worker dies at its 45th packet: the second one gets fewer
    cfg.fault = Fault::CrashAfter(45);
    let mut dec = card.spawn(cfg);
    let mut kept: Vec<(usize, DeviceFrame)> = Vec::new();
    let mut n = 0usize;
    let mut on = |f: Decoded| {
        let Decoded::DeviceVideo(d) = f else {
            panic!("picture {n} came through host memory")
        };
        card.check(&d, n, &want);
        if n < 3 {
            kept.push((n, d));
        }
        n += 1;
    };
    // (no end: the worker is gone before it)
    send_paced(&mut dec, session(&aus, 0..44, false), &mut on);
    settle(&mut dec, &mut on);
    // (the decoder may still hold the last pictures: there was no end)
    assert!(n >= 40, "the first worker's pictures: {n}");
    assert_eq!(kept.len(), 3);
    // the packet the worker dies of, then the next worker
    let _ = dec.try_send(packet(0, 44 * 3000, 3000, false, aus[44].clone()));
    let evs = wait_event(&mut dec, Duration::from_secs(30), |e| {
        matches!(e, Event::Started { generation: 2, .. })
    });
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Exited { generation: 1, .. })),
        "{evs:?}"
    );
    // a new session on the second worker: the first 30 pictures again
    let mut m = 0usize;
    let mut on2 = |f: Decoded| {
        let Decoded::DeviceVideo(d) = f else {
            panic!("picture {m} of the second worker came through host memory")
        };
        card.check(&d, m, &want);
        m += 1;
    };
    send_paced(&mut dec, session(&aus, 0..30, true), &mut on2);
    drain(&mut dec, &mut on2, Duration::from_secs(60));
    assert_eq!(m, 30, "the second worker's pictures");
    // the frames of the dead worker are still what they were
    for (k, d) in &kept {
        card.check(d, *k, &want);
    }
    let stats = dec.stats();
    eprintln!("stats: {stats:?}");
    assert_eq!(stats.device_frames, (n + 30) as u64);
    assert_eq!((stats.violations, stats.pools_denied), (0, 0));
    drop(kept);
    dec.shutdown(Duration::from_secs(2));
}

/// The consumer holds every device frame it gets for a long time (the server holds about a
/// second of pictures). When all device slots are held, the next pictures come through host
/// memory at once: none is lost and nothing waits. When the slots are given back, pictures
/// are device frames again.
fn held_device_frames_fall_back_to_host_and_resume(card: &mut Card) {
    const SLOTS: usize = 4;
    let (aus, want) = clip();
    let mut cfg = config_for(card.hw());
    cfg.device_slots = SLOTS as u16;
    // a worker that waited for a device slot would wait this long for each picture
    cfg.slot_wait_ms = 5_000;
    let mut dec = card.spawn(cfg);
    let mut held: Vec<(usize, DeviceFrame)> = Vec::new();
    let (mut n, mut host) = (0usize, 0usize);
    let t0 = Instant::now();
    {
        let mut on = |f: Decoded| {
            match f {
                Decoded::DeviceVideo(d) => {
                    card.check(&d, n, &want);
                    held.push((n, d));
                }
                Decoded::Video(v) => {
                    check_host_picture(&v, n, &want);
                    host += 1;
                }
                Decoded::Audio(_) => panic!(),
            }
            n += 1;
        };
        // the first half, without an end: the session goes on below
        send_all(&mut dec, session(&aus, 0..30, false), &mut on);
        settle(&mut dec, &mut on);
    }
    // (the decoder may still hold the last picture: the session has not ended)
    assert!(
        n >= 28,
        "pictures arrive while the device slots are held: {n}"
    );
    assert_eq!(held.len(), SLOTS, "as many device frames as slots");
    assert_eq!(host, n - SLOTS);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "the worker waited for device slots: {:?}",
        t0.elapsed()
    );
    // the held frames are still their pictures, after some 25 more were decoded
    for (k, d) in &held {
        card.check(d, *k, &want);
    }
    // given back: the releases reach the worker before the next packets
    held.clear();
    let _ = dec.poll(Some(Instant::now() + Duration::from_millis(100)));
    let (mut device2, mut host2) = (0usize, 0usize);
    let mut on = |f: Decoded| {
        match f {
            Decoded::DeviceVideo(d) => {
                card.check(&d, n, &want);
                device2 += 1;
            }
            Decoded::Video(v) => {
                check_host_picture(&v, n, &want);
                host2 += 1;
            }
            Decoded::Audio(_) => panic!(),
        }
        n += 1;
    };
    let mut rest = session(&aus, 30..aus.len(), true);
    rest.remove(0);
    send_paced(&mut dec, rest, &mut on);
    drain(&mut dec, &mut on, Duration::from_secs(60));
    assert_eq!(n, aus.len(), "every picture arrives");
    let stats = dec.stats();
    eprintln!("after the release: {device2} device frames, {host2} host frames; stats: {stats:?}");
    // On CUDA a slot is memory: every picture finds one again. With VA-API a slot is a
    // surface, and the decoder took new surfaces while the first ones were held: the pool
    // is made again for the surfaces in use, which costs some pictures through the host.
    match card.hw() {
        HwDecode::Cuda => assert_eq!(host2, 0),
        _ => assert!(
            device2 >= (device2 + host2) / 2,
            "device frames did not resume: {device2}"
        ),
    }
    assert_eq!(stats.worker.dropped_no_slot, 0);
    assert_eq!((stats.violations, stats.pools_denied), (0, 0));
    dec.shutdown(Duration::from_secs(2));
}

/// A stream announced with device frames to a decoder without device slots: the pictures
/// are decoded on the device and come through host memory, as before.
fn without_device_slots_pictures_are_host_frames(hw: HwDecode) {
    let (aus, want) = clip();
    let cfg = config_for(hw);
    assert_eq!(cfg.device_slots, 0);
    let mut dec = spawn(cfg);
    dec.try_send_streams(vec![StreamOpen {
        info: video_stream(0, CodecId::H264),
        output: OutputSpec::Native,
        decode: DecodeOn::Device,
        device_frames: true,
    }])
    .unwrap();
    let mut n = 0usize;
    let mut on = |f: Decoded| {
        let Decoded::Video(v) = f else {
            panic!("picture {n} is not a host frame")
        };
        check_host_picture(&v, n, &want);
        n += 1;
    };
    let mut evs = session(&aus, 0..aus.len(), true);
    evs.remove(0);
    send_all(&mut dec, evs, &mut on);
    drain(&mut dec, &mut on, Duration::from_secs(60));
    assert_eq!(n, aus.len());
    let stats = dec.stats();
    assert_eq!((stats.device_frames, stats.pools_denied), (0, 0));
    dec.shutdown(Duration::from_secs(2));
}
