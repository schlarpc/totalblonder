//! `tb-m2v-decode`: decodes an MPEG-2 video elementary stream or the MPEG-2 video of one
//! program of a transport stream to YUV4MPEG2.
#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::process::ExitCode;
use std::time::Instant;

use tb_m2v_decode::{Decoder, Options, y4m};
use tb_media::{CodecId, InputEvent};
use tb_tsin::{DemuxConfig, Demuxer, ProgramSelector};

const USAGE: &str =
    "usage: tb-m2v-decode [--program N] [--show-concealment] [--quiet] INPUT OUTPUT.y4m

INPUT is a video elementary stream (.m2v, .mpv, .es) or a transport stream (.ts, or any file
whose first byte is 0x47 at a 188-byte period); '-' is standard input. OUTPUT '-' is standard
output. With a transport stream, the program N (default: the first in the PAT) is followed
and its first MPEG-2 video stream decoded.";

#[allow(clippy::print_stdout, reason = "the command's output")]
fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut program = ProgramSelector::First;
    let mut opts = Options::default();
    let mut quiet = false;
    let mut files = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--program" => match args.next().and_then(|v| v.parse().ok()) {
                Some(n) => program = ProgramSelector::Number(n),
                None => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            },
            "--show-concealment" => opts.show_concealment = true,
            "--quiet" => quiet = true,
            "-h" | "--help" => {
                eprintln!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ => files.push(a),
        }
    }
    let [input, output] = files.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let mut data = Vec::new();
    let read = if input == "-" {
        std::io::stdin().read_to_end(&mut data).map(|_| ())
    } else {
        std::fs::File::open(input).and_then(|mut f| f.read_to_end(&mut data).map(|_| ()))
    };
    if let Err(e) = read {
        eprintln!("tb-m2v-decode: {input}: {e}");
        return ExitCode::from(2);
    }
    let mut out: Box<dyn Write> = if output == "-" {
        Box::new(std::io::BufWriter::new(std::io::stdout().lock()))
    } else {
        match std::fs::File::create(output) {
            Ok(f) => Box::new(std::io::BufWriter::new(f)),
            Err(e) => {
                eprintln!("tb-m2v-decode: {output}: {e}");
                return ExitCode::from(2);
            }
        }
    };
    let is_ts = data.len() >= 188 * 3
        && data.first() == Some(&0x47)
        && data.get(188) == Some(&0x47)
        && data.get(376) == Some(&0x47);
    let started = Instant::now();
    let mut dec = Decoder::new(opts);
    let mut header_written = false;
    let mut frames = 0u64;
    let mut write = |dec: &mut Decoder, out: &mut Box<dyn Write>| -> std::io::Result<()> {
        while let Some(f) = dec.next_frame() {
            if !header_written {
                out.write_all(y4m::header(&f).as_bytes())?;
                header_written = true;
            }
            y4m::write_frame(out, &f)?;
            frames += 1;
            dec.recycle(f);
        }
        Ok(())
    };
    let mut result = Ok(());
    if is_ts {
        let mut demux = Demuxer::new(DemuxConfig {
            program,
            ..DemuxConfig::default()
        });
        let mut video = None;
        for chunk in data.chunks(188 * 64) {
            demux.push_bytes(chunk);
            for ev in demux.take_events() {
                match ev.event {
                    InputEvent::Streams(s) => {
                        video = s
                            .iter()
                            .find(|s| s.codec == CodecId::Mpeg2Video)
                            .map(|s| s.index);
                    }
                    InputEvent::Packet(p) if Some(p.stream) == video => {
                        if ev.after_loss {
                            dec.discontinuity();
                        }
                        dec.push(&p.data, p.pts);
                    }
                    _ => {}
                }
            }
            result = write(&mut dec, &mut out);
            if result.is_err() {
                break;
            }
        }
    } else {
        for chunk in data.chunks(64 << 10) {
            dec.push(chunk, None);
            result = write(&mut dec, &mut out);
            if result.is_err() {
                break;
            }
        }
    }
    if result.is_ok() {
        dec.flush();
        result = write(&mut dec, &mut out).and_then(|()| out.flush());
    }
    if let Err(e) = result {
        eprintln!("tb-m2v-decode: {output}: {e}");
        return ExitCode::from(2);
    }
    let s = dec.stats();
    let secs = started.elapsed().as_secs_f64();
    if !quiet {
        eprintln!(
            "{frames} frames in {secs:.2} s ({:.1} fps); pictures {} skipped {} syntax errors {} slices lost {} concealed macroblocks {}",
            frames as f64 / secs.max(1e-9),
            s.pictures,
            s.skipped,
            s.syntax_errors,
            s.slices_lost,
            s.concealed
        );
    }
    ExitCode::SUCCESS
}
