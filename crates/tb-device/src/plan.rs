//! Plans: what the core asks a device to do in one phase of a tick.

use crate::kernel::{Launch, RefKind};
use crate::mem::{DevBuf, ExtentMap, HostBuf};

/// A queue of operations that the device runs in order. Operations on different streams may
/// overlap unless an event orders them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamId(pub u8);

impl StreamId {
    /// The kernel stream: parameters, kernels, results. Every phase waits on it.
    pub const MAIN: StreamId = StreamId(0);
    /// The upload stream: next tick's frames go to the device while this tick is coded
    /// (the C++ `st_up`, `--overlap`).
    pub const UPLOAD: StreamId = StreamId(1);
    /// Clearing of new batches, so that it does not hold up the tick in flight.
    pub const SIDE: StreamId = StreamId(2);
    /// Number of streams an adapter provides.
    pub const COUNT: usize = 3;
}

/// A marker in one stream that another stream can wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EventId(pub u8);

impl EventId {
    /// The tick's parameter copies have gone through on [`StreamId::MAIN`]. The frame upload
    /// waits for it: next to a busy context of another process the copy engine was seen to run
    /// the whole upload before parameter copies queued ahead of it, which held the first kernel
    /// back by the upload time.
    pub const PARAMS: EventId = EventId(0);
    /// The frames queued on [`StreamId::UPLOAD`] are on the device. The first kernel that reads
    /// them waits for it on [`StreamId::MAIN`] (the C++ synchronizes the upload stream from the
    /// host at the start of the next tick instead).
    pub const FRAMES: EventId = EventId(1);
    /// Number of events an adapter provides.
    pub const COUNT: usize = 2;
}

/// One operation.
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "a plan is one flat vector rewritten in place every phase; boxing the launch would \
              allocate on the hot path"
)]
pub enum Op {
    /// Set every byte of a device region.
    Fill {
        /// Region to fill.
        dst: DevBuf,
        /// Value.
        byte: u8,
    },
    /// Copy host to device. Lengths must be equal.
    Upload {
        /// Destination on the device.
        dst: DevBuf,
        /// Source in the host arena.
        src: HostBuf,
    },
    /// Copy `rows` rows of `width` bytes host to device with different pitches (a picture into
    /// its padded plane; `cudaMemcpy2DAsync` in the C++).
    Upload2d {
        /// Destination on the device (covers `(rows - 1) * dst_pitch + width` bytes).
        dst: DevBuf,
        /// Bytes from one destination row to the next.
        dst_pitch: u32,
        /// Source in the host arena (covers `(rows - 1) * src_pitch + width` bytes).
        src: HostBuf,
        /// Bytes from one source row to the next.
        src_pitch: u32,
        /// Bytes per row.
        width: u32,
        /// Rows.
        rows: u32,
    },
    /// Copy device to host. Lengths must be equal.
    Download {
        /// Destination in the host arena.
        dst: HostBuf,
        /// Source on the device.
        src: DevBuf,
    },
    /// Copy device to device. Lengths must be equal; the regions must not overlap. They may
    /// lie in different segments of the device memory (the arena and an extent, two extents).
    Copy {
        /// Destination on the device.
        dst: DevBuf,
        /// Source on the device.
        src: DevBuf,
    },
    /// Copy records that hold device addresses host to device. The host region holds them in
    /// handle form ([`crate::kernel::ConvJobRef`], [`crate::kernel::PreJobRef`]); the adapter
    /// turns every handle into an address ([`RefKind::resolve`]) and uploads the result. It may
    /// do so in place: after the submit the contents of `src` are unspecified, and the core
    /// writes the records again before it names the region in another plan. A handle that names
    /// an unbound foreign slot or lies outside its space makes the whole plan a `BadPlan`.
    UploadRefs {
        /// Destination on the device.
        dst: DevBuf,
        /// Source in the host arena: a whole number of records.
        src: HostBuf,
        /// Which records.
        kind: RefKind,
    },
    /// Launch a kernel.
    Launch(Launch),
    /// Mark this point of the stream.
    Record(EventId),
    /// Do not run what follows on this stream before the event's marked point has been reached
    /// on the stream that recorded it.
    WaitFor(EventId),
}

/// An operation and the stream it is queued on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Step {
    /// The stream.
    pub stream: StreamId,
    /// The operation.
    pub op: Op,
}

/// The operations of one phase, in queue order, and the stream whose completion ends the phase.
///
/// The core owns one `Plan` per driver loop and clears it before each phase, so the step vector
/// keeps its capacity.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// Operations in the order they are queued.
    pub steps: Vec<Step>,
    /// The phase is complete when everything queued on this stream has run.
    pub wait: StreamId,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            steps: Vec::new(),
            wait: StreamId::MAIN,
        }
    }
}

impl Plan {
    /// An empty plan that waits on [`StreamId::MAIN`].
    pub fn new() -> Self {
        Self::default()
    }
    /// Remove all steps, keep the capacity.
    pub fn clear(&mut self) {
        self.steps.clear();
        self.wait = StreamId::MAIN;
    }
    /// Queue an operation on a stream.
    pub fn push(&mut self, stream: StreamId, op: Op) {
        self.steps.push(Step { stream, op });
    }
    /// Queue an operation on [`StreamId::MAIN`].
    pub fn main(&mut self, op: Op) {
        self.push(StreamId::MAIN, op);
    }
    /// Check everything an adapter must be able to rely on: regions inside the arenas, equal
    /// lengths of copies, stream and event numbers in range, launch dimensions in range.
    /// For an adapter without extents: [`Plan::validate_in`] with `ExtentMap::none`.
    pub fn validate(&self, arenas: crate::ArenaSizes) -> Result<(), crate::DeviceError> {
        self.check(arenas.host, |b| b.fits(arenas.device), false)
    }

    /// As [`Plan::validate`] for an adapter with extents: every device region lies wholly
    /// inside the base arena or inside one mapped extent of `map` ([`ExtentMap::segment`]).
    /// The regions of one step may lie in different segments: a copy between two extents, a
    /// launch whose arguments name a batch's planes in an extent and tables in the base arena
    /// (an adapter resolves every address by its own segment, [`Kernel::resolve_with`]).
    /// `arenas.device` is not consulted: the base arena is `map`'s.
    ///
    /// [`Kernel::resolve_with`]: crate::Kernel::resolve_with
    pub fn validate_in(
        &self,
        arenas: crate::ArenaSizes,
        map: &ExtentMap,
    ) -> Result<(), crate::DeviceError> {
        self.check(arenas.host, |b| map.segment(b).is_some(), true)
    }

    /// The validation, with what "inside the device memory" means. `ext`: one message for
    /// every device region outside it (extents), not the arena's messages.
    fn check(
        &self,
        host: u64,
        dev: impl Fn(DevBuf) -> bool,
        ext: bool,
    ) -> Result<(), crate::DeviceError> {
        let bad = |step, what| Err(crate::DeviceError::BadPlan { step, what });
        let out = |arena: &'static str| {
            if ext {
                "outside the device memory"
            } else {
                arena
            }
        };
        if usize::from(self.wait.0) >= StreamId::COUNT {
            return bad(0, "wait stream out of range");
        }
        for (i, s) in self.steps.iter().enumerate() {
            if usize::from(s.stream.0) >= StreamId::COUNT {
                return bad(i, "stream out of range");
            }
            match &s.op {
                Op::Fill { dst, .. } => {
                    if !dev(*dst) {
                        return bad(i, out("fill outside the device arena"));
                    }
                }
                Op::Upload { dst, src } => {
                    if dst.len != src.len {
                        return bad(i, "upload lengths differ");
                    }
                    if !dev(*dst) {
                        return bad(i, out("upload outside an arena"));
                    }
                    if !src.fits(host) {
                        return bad(i, "upload outside an arena");
                    }
                }
                Op::Copy { dst, src } => {
                    if dst.len != src.len {
                        return bad(i, "copy lengths differ");
                    }
                    if !dev(*dst) || !dev(*src) {
                        return bad(i, out("copy outside the device arena"));
                    }
                    if dst.off < src.end() && src.off < dst.end() && dst.len > 0 {
                        return bad(i, "copy regions overlap");
                    }
                }
                Op::UploadRefs { dst, src, kind } => {
                    if dst.len != src.len || src.len % kind.record() as u64 != 0 {
                        return bad(i, "handle upload lengths");
                    }
                    if !dev(*dst) {
                        return bad(i, out("handle upload outside an arena"));
                    }
                    if !src.fits(host) {
                        return bad(i, "handle upload outside an arena");
                    }
                }
                Op::Upload2d {
                    dst,
                    dst_pitch,
                    src,
                    src_pitch,
                    width,
                    rows,
                } => {
                    if *rows == 0 || *width == 0 || width > dst_pitch || width > src_pitch {
                        return bad(i, "2-D upload geometry");
                    }
                    let need =
                        |pitch: u32| u64::from(*rows - 1) * u64::from(pitch) + u64::from(*width);
                    if dst.len < need(*dst_pitch) || src.len < need(*src_pitch) {
                        return bad(i, "2-D upload region too small");
                    }
                    if !dev(*dst) {
                        return bad(i, out("2-D upload outside an arena"));
                    }
                    if !src.fits(host) {
                        return bad(i, "2-D upload outside an arena");
                    }
                }
                Op::Download { dst, src } => {
                    if dst.len != src.len {
                        return bad(i, "download lengths differ");
                    }
                    if !dev(*src) {
                        return bad(i, out("download outside an arena"));
                    }
                    if !dst.fits(host) {
                        return bad(i, "download outside an arena");
                    }
                }
                Op::Launch(l) => {
                    if l.grid == 0 || l.block == 0 || l.block > 1024 {
                        return bad(i, "launch dimensions");
                    }
                    if !l.kernel.bufs_all(&dev) {
                        return bad(i, out("kernel argument outside the device arena"));
                    }
                }
                Op::Record(e) | Op::WaitFor(e) => {
                    if usize::from(e.0) >= EventId::COUNT {
                        return bad(i, "event out of range");
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::{Kernel, Launch, SetMode};
    use crate::{ArenaSizes, DeviceError};

    const ARENAS: ArenaSizes = ArenaSizes {
        device: 1000,
        host: 4096,
    };

    fn one(op: Op) -> Plan {
        let mut p = Plan::new();
        p.main(op);
        p
    }

    fn set_mode(info: DevBuf, list: DevBuf) -> Op {
        Op::Launch(Launch {
            kernel: Kernel::SetMode(SetMode {
                info,
                nmb: 1,
                list,
                na: 1,
                mode: 0,
            }),
            grid: 1,
            block: 32,
        })
    }

    #[test]
    fn without_extents_the_arena_is_all_there_is() {
        let none = ExtentMap::none(ARENAS.device);
        let fill = |off, len| {
            one(Op::Fill {
                dst: DevBuf::new(off, len),
                byte: 0,
            })
        };
        for p in [fill(0, 1000), fill(1000, 0), fill(1, 1000), fill(1024, 8)] {
            assert_eq!(
                p.validate(ARENAS).is_ok(),
                p.validate_in(ARENAS, &none).is_ok()
            );
        }
        assert_eq!(
            fill(1, 1000).validate(ARENAS),
            Err(DeviceError::BadPlan {
                step: 0,
                what: "fill outside the device arena"
            })
        );
    }

    #[test]
    fn regions_lie_in_the_arena_or_in_a_mapped_extent() {
        // extents of 256 bytes at 1024, 1280, 1536; the last is not mapped
        let mut map = ExtentMap::new(ARENAS.device, 256, 3).unwrap();
        map.set_mapped(0, true);
        map.set_mapped(1, true);
        let outside = Err(DeviceError::BadPlan {
            step: 0,
            what: "outside the device memory",
        });
        let host = HostBuf::new(0, 64);
        let dev = |off| DevBuf::new(off, 64);
        let ops = |b: DevBuf| {
            [
                Op::Fill { dst: b, byte: 1 },
                Op::Upload { dst: b, src: host },
                Op::Download { dst: host, src: b },
                Op::UploadRefs {
                    dst: b,
                    src: HostBuf::new(0, 56),
                    kind: RefKind::ConvJobs,
                },
                Op::Upload2d {
                    dst: b,
                    dst_pitch: 8,
                    src: host,
                    src_pitch: 8,
                    width: 8,
                    rows: 8,
                },
                Op::Copy {
                    dst: b,
                    src: dev(0),
                },
                Op::Copy {
                    dst: dev(0),
                    src: b,
                },
                set_mode(b, dev(0)),
            ]
        };
        for (i, op) in ops(dev(1024)).into_iter().enumerate() {
            // (the handle upload names 56 bytes of the 64)
            let op = match op {
                Op::UploadRefs { src, kind, .. } => Op::UploadRefs {
                    dst: DevBuf::new(1024, 56),
                    src,
                    kind,
                },
                op => op,
            };
            assert_eq!(one(op).validate_in(ARENAS, &map), Ok(()), "{i}");
            // the base arena alone has no such offsets
            assert!(one(op).validate(ARENAS).is_err(), "{i}");
        }
        // an extent that is not mapped, a region across two mapped extents, the gap
        for off in [1536, 1280 - 32, 1000 - 32] {
            for (i, op) in ops(dev(off)).into_iter().enumerate() {
                if matches!(op, Op::UploadRefs { .. }) {
                    continue;
                }
                assert_eq!(one(op).validate_in(ARENAS, &map), outside, "{off} {i}");
            }
        }
        // a copy from one extent to another, and inside one; overlap is still refused
        let copy = |dst, src| one(Op::Copy { dst, src }).validate_in(ARENAS, &map);
        assert_eq!(copy(dev(1280), dev(1024)), Ok(()));
        assert_eq!(copy(dev(1088), dev(1024)), Ok(()));
        assert_eq!(
            copy(dev(1056), dev(1024)),
            Err(DeviceError::BadPlan {
                step: 0,
                what: "copy regions overlap"
            })
        );
        // a launch with arguments in two extents, and with one in the base arena
        assert_eq!(
            one(set_mode(dev(1024), dev(1280))).validate_in(ARENAS, &map),
            Ok(())
        );
        assert_eq!(
            one(set_mode(dev(1024), dev(1536))).validate_in(ARENAS, &map),
            outside
        );
        // unmapped again: refused
        map.set_mapped(0, false);
        assert_eq!(
            one(Op::Fill {
                dst: dev(1024),
                byte: 0
            })
            .validate_in(ARENAS, &map),
            outside
        );
    }
}
