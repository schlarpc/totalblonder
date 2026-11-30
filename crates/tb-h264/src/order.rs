//! Picture order: from a run of access units in decoding order, their presentation order,
//! the reorder depth, and decoding and presentation times on an exact grid.
//!
//! Output order is the order of PicOrderCnt() within a coded video sequence; an IDR picture
//! or a picture with memory_management_control_operation 5 starts a new order, output after
//! every earlier picture (H.264 §8.2.1, C.4.4, C.4.5.3). Container timestamps are not used.
//!
//! Times are integers in the caller's clock (27 MHz ticks suit every ATSC frame rate exactly:
//! a field at 59.94 Hz is 450 450 ticks).

use thiserror::Error;

use crate::au::AccessUnit;

/// The facts of one access unit that picture order needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderKey {
    /// PicOrderCnt() of the picture.
    pub poc: i64,
    /// An IDR picture or one with mmco 5: a new output order starts here.
    pub new_epoch: bool,
    /// Display duration in fields (see [`AccessUnit::duration_fields`]).
    pub duration_fields: u32,
    /// The second field of a complementary field pair (shares a frame buffer with the
    /// previous access unit).
    pub second_field: bool,
}

impl OrderKey {
    /// The key of an access unit; `None` if its picture could not be parsed.
    pub fn of(au: &AccessUnit) -> Option<OrderKey> {
        let p = au.picture.as_ref()?;
        Some(OrderKey {
            poc: p.poc.pic_order_cnt(),
            new_epoch: p.starts_poc_epoch(),
            duration_fields: au.duration_fields(),
            second_field: p.second_field,
        })
    }
}

/// The order of a run of access units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOrder {
    /// For each access unit in decoding order, its position in output order (0 = first).
    pub output_position: Vec<usize>,
    /// The access units (decoding order indices) in output order.
    pub output_order: Vec<usize>,
    /// The largest number of frames (or field pairs, or unpaired fields) that precede one in
    /// decoding order and follow it in output order: what max_num_reorder_frames bounds
    /// (E.2.1).
    pub reorder_depth: u32,
}

/// Computes the output order and reorder depth of a run in decoding order.
pub fn order_run(keys: &[OrderKey]) -> RunOrder {
    let mut epoch = 0u32;
    let sort_keys: Vec<(u32, i64, usize)> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| {
            if k.new_epoch && i > 0 {
                epoch += 1;
            }
            (epoch, k.poc, i)
        })
        .collect();
    let mut output_order: Vec<usize> = (0..keys.len()).collect();
    output_order.sort_by_key(|&i| sort_keys[i]);
    let mut output_position = vec![0; keys.len()];
    for (pos, &i) in output_order.iter().enumerate() {
        output_position[i] = pos;
    }
    // Frame units: a second field joins the unit of the field before it; the unit's output
    // key is its smallest field key.
    let mut units: Vec<(u32, i64, usize)> = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        let key = sort_keys[i];
        match units.last_mut() {
            Some(u) if k.second_field => {
                if key < *u {
                    *u = key;
                }
            }
            _ => units.push(key),
        }
    }
    let mut depth = 0u32;
    for (j, u) in units.iter().enumerate() {
        let before_and_after = units[..j].iter().filter(|v| *v > u).count() as u32;
        depth = depth.max(before_and_after);
    }
    RunOrder {
        output_position,
        output_order,
        reorder_depth: depth,
    }
}

/// Decoding and presentation time of one access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    /// Decoding time.
    pub dts: i64,
    /// Presentation time.
    pub pts: i64,
}

/// Why a run cannot be stamped.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OrderError {
    /// With the configured delay, an access unit would be presented before it is decoded.
    #[error(
        "access unit {index} of the run would be presented {short_by} ticks before it is decoded; \
         the reorder delay must be at least {needed} ticks"
    )]
    PresentedBeforeDecoded {
        /// Index of the access unit in the run.
        index: usize,
        /// By how much.
        short_by: i64,
        /// The smallest delay that would work for this run.
        needed: i64,
    },
    /// A picture of this run is output before a picture of an earlier run (an open group of
    /// pictures whose leading pictures go back further than the end of the previous run).
    #[error(
        "access unit {index} of the run (PicOrderCnt {poc}) is output before the last picture of \
         the previous run (PicOrderCnt {previous})"
    )]
    BeforePreviousRun {
        /// Index of the access unit in the run.
        index: usize,
        /// Its PicOrderCnt.
        poc: i64,
        /// PicOrderCnt of the last picture output from the previous run.
        previous: i64,
    },
    /// A key with a display duration of zero fields.
    #[error("access unit {index} of the run has no display duration")]
    ZeroDuration {
        /// Index of the access unit in the run.
        index: usize,
    },
}

/// Gives the access units of consecutive runs exact decoding and presentation times on a
/// grid of fields.
///
/// The n-th access unit in decoding order is decoded when the n-th picture in output order
/// would be presented, minus the reorder delay: decoding keeps the pace of display, as the
/// T-STD needs, also with pictures shown for three fields. Presentation times follow the
/// display durations in output order without gaps, across runs.
#[derive(Debug, Clone)]
pub struct PictureClock {
    field_ticks: i64,
    delay: i64,
    next_dts: i64,
    /// The last picture output by the previous run: PicOrderCnt (in its order epoch).
    last_poc: Option<i64>,
}

impl PictureClock {
    /// A clock with `field_ticks` per field, a presentation delay of `delay_fields` fields
    /// after decoding (for a stream with max_num_reorder_frames = n, 2n fields), and the
    /// first decoding time `start_dts`.
    pub fn new(field_ticks: i64, delay_fields: u32, start_dts: i64) -> Self {
        Self {
            field_ticks,
            delay: field_ticks * i64::from(delay_fields),
            next_dts: start_dts,
            last_poc: None,
        }
    }

    /// The decoding time the next run starts at.
    pub fn next_dts(&self) -> i64 {
        self.next_dts
    }

    /// Stamps a run in decoding order. On error the clock is unchanged.
    pub fn stamp_run(&mut self, keys: &[OrderKey]) -> Result<Vec<Stamp>, OrderError> {
        if let Some(index) = keys.iter().position(|k| k.duration_fields == 0) {
            return Err(OrderError::ZeroDuration { index });
        }
        let order = order_run(keys);
        // Pictures before the first new epoch of the run continue the previous run's order.
        if let Some(prev) = self.last_poc {
            for (i, k) in keys.iter().enumerate() {
                if k.new_epoch {
                    break;
                }
                if k.poc < prev {
                    return Err(OrderError::BeforePreviousRun {
                        index: i,
                        poc: k.poc,
                        previous: prev,
                    });
                }
            }
        }
        let n = keys.len();
        // Presentation offsets (from the run's first presentation) in output order.
        let mut pts_off = vec![0i64; n];
        let mut acc = 0i64;
        let mut slot_start = Vec::with_capacity(n);
        for &i in &order.output_order {
            pts_off[i] = acc;
            slot_start.push(acc);
            acc += i64::from(keys[i].duration_fields) * self.field_ticks;
        }
        let mut stamps = Vec::with_capacity(n);
        let mut needed = self.delay;
        let mut worst: Option<(usize, i64)> = None;
        for (d, &dts_off) in slot_start.iter().enumerate() {
            let dts = self.next_dts + dts_off;
            let pts = self.next_dts + self.delay + pts_off[d];
            if pts < dts {
                let short = dts - pts;
                if worst.is_none_or(|(_, s)| short > s) {
                    worst = Some((d, short));
                }
                needed = needed.max(dts_off - pts_off[d]);
            }
            stamps.push(Stamp { dts, pts });
        }
        if let Some((index, short_by)) = worst {
            return Err(OrderError::PresentedBeforeDecoded {
                index,
                short_by,
                needed,
            });
        }
        self.next_dts += acc;
        if let Some(&last) = order.output_order.last() {
            self.last_poc = Some(keys[last].poc);
        }
        Ok(stamps)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use super::*;

    fn frame(poc: i64, idr: bool) -> OrderKey {
        OrderKey {
            poc,
            new_epoch: idr,
            duration_fields: 2,
            second_field: false,
        }
    }

    #[test]
    fn ibbp() {
        // decode I0 P6 B2 B4 P12 B8 B10, POC in steps of 2 per frame
        let keys = [
            frame(0, true),
            frame(6, false),
            frame(2, false),
            frame(4, false),
            frame(12, false),
            frame(8, false),
            frame(10, false),
        ];
        let o = order_run(&keys);
        assert_eq!(o.output_order, vec![0, 2, 3, 1, 5, 6, 4]);
        assert_eq!(o.reorder_depth, 1);
        // delay of one frame (2 fields) is enough
        let mut c = PictureClock::new(1501, 2, 0);
        let s = c.stamp_run(&keys).unwrap();
        assert_eq!(s[0], Stamp { dts: 0, pts: 3002 });
        assert_eq!(
            s[1],
            Stamp {
                dts: 3002,
                pts: 3002 * 4
            }
        );
        assert_eq!(
            s[2],
            Stamp {
                dts: 6004,
                pts: 6004
            }
        );
        assert_eq!(c.next_dts(), 7 * 3002);
        // no delay fails, and says what is needed
        let mut c = PictureClock::new(1501, 0, 0);
        assert!(matches!(
            c.stamp_run(&keys),
            Err(OrderError::PresentedBeforeDecoded { needed: 3002, .. })
        ));
    }

    #[test]
    fn pyramid_depth() {
        // I0 P8 B4 b2 b6: B4 is preceded by P8 (follows in output), b2 by P8 and B4.
        let keys = [
            frame(0, true),
            frame(16, false),
            frame(8, false),
            frame(4, false),
            frame(12, false),
        ];
        assert_eq!(order_run(&keys).reorder_depth, 2);
    }

    #[test]
    fn fields_pair_into_frames() {
        let f = |poc, second| OrderKey {
            poc,
            new_epoch: false,
            duration_fields: 1,
            second_field: second,
        };
        // I/P field pair (0,1), then P pair (6,7), then B pair (2,3), B pair (4,5)
        let keys = [
            f(0, false),
            f(1, true),
            f(6, false),
            f(7, true),
            f(2, false),
            f(3, true),
            f(4, false),
            f(5, true),
        ];
        assert_eq!(order_run(&keys).reorder_depth, 1);
    }

    #[test]
    fn epoch_and_runs() {
        let mut c = PictureClock::new(1, 2, 100);
        c.stamp_run(&[frame(0, true), frame(4, false), frame(2, false)])
            .unwrap();
        // an open GOP whose leading picture goes back before the previous run's last output
        let err = c
            .stamp_run(&[frame(10, false), frame(3, false)])
            .unwrap_err();
        assert!(matches!(
            err,
            OrderError::BeforePreviousRun { index: 1, .. }
        ));
        // after an IDR anything goes
        c.stamp_run(&[frame(0, true), frame(2, false)]).unwrap();
        // an IDR in the middle of a run: the pictures before it are output first
        let o = order_run(&[
            frame(0, true),
            frame(10, false),
            frame(0, true),
            frame(4, false),
        ]);
        assert_eq!(o.output_order, vec![0, 1, 2, 3]);
    }
}
