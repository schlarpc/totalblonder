//! YUV4MPEG2 output of decoded frames: the stream header and each frame cropped to its
//! displayed size.

use std::io::{self, Write};

use crate::Frame;

/// The stream header for frames like `f`.
pub fn header(f: &Frame) -> String {
    let chroma = match f.chroma_format {
        1 => "420mpeg2",
        2 => "422",
        _ => "444",
    };
    let interlace = if f.progressive_sequence {
        "p"
    } else if f.top_field_first {
        "t"
    } else {
        "b"
    };
    format!(
        "YUV4MPEG2 W{} H{} F{}:{} I{} A0:0 C{}\n",
        f.width, f.height, f.frame_rate.0, f.frame_rate.1, interlace, chroma
    )
}

/// The bytes of one frame (`FRAME` and the three planes at the displayed size).
pub fn frame_bytes(f: &Frame) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"FRAME\n");
    let (w, h) = (f.width as usize, f.height as usize);
    let (cw, ch) = match f.chroma_format {
        1 => (w.div_ceil(2), h.div_ceil(2)),
        2 => (w.div_ceil(2), h),
        _ => (w, h),
    };
    for c in 0..3 {
        let (data, stride, _, _) = f.planes.plane(c);
        let (pw, ph) = if c == 0 { (w, h) } else { (cw, ch) };
        for y in 0..ph {
            if let Some(line) = data.get(y * stride..y * stride + pw) {
                out.extend_from_slice(line);
            }
        }
    }
    out
}

/// Writes one frame.
pub fn write_frame(w: &mut impl Write, f: &Frame) -> io::Result<()> {
    w.write_all(&frame_bytes(f))
}
