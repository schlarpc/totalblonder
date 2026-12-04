//! What one event costs through the wide-event layer, in nanoseconds: `cargo run --release -p
//! tb-telemetry --example event_cost`. The measure behind docs/STATUS.md's line on the layer
//! whose sink a reload replaces (SPEC §13.4): the same file runs against the layer before and
//! after, since it uses only `WideLayer::new` and `Sink`.
//!
//! Five cases, each the best of five rounds: a log line that goes to the sink, a log line
//! below the level (dropped by the layer's hint before it is made), a wide event, a log line
//! with no sink, and the first case on four threads at once (a lock in the path would show
//! there).
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    missing_docs,
    reason = "a measurement"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use tb_telemetry::layer::{Record, Sink, WideLayer};
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

#[derive(Default)]
struct Count(AtomicU64);

impl Sink for Count {
    fn emit(&self, r: &Record<'_>) {
        self.0.fetch_add(r.fields.len() as u64, Ordering::Relaxed);
    }
}

const N: u64 = 1_000_000;

fn best(mut f: impl FnMut()) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_nanos() as f64 / N as f64);
    }
    best
}

fn log_line() {
    for i in 0..N {
        tracing::info!(carrier = 1u64, n = i, "a line");
    }
}

fn main() {
    // no sink: on this thread only
    let none = tracing_subscriber::registry().with(WideLayer::new(None, Level::INFO));
    let no_sink = tracing::subscriber::with_default(none, || best(log_line));

    let sink = Arc::new(Count::default());
    let sub = tracing_subscriber::registry().with(WideLayer::new(
        Some(sink.clone() as Arc<dyn Sink>),
        Level::INFO,
    ));
    tracing::subscriber::set_global_default(sub).unwrap();
    let line = best(log_line);
    let below = best(|| {
        for i in 0..N {
            tracing::debug!(n = i, "below the level");
        }
    });
    let wide = best(|| {
        for i in 0..N {
            tb_telemetry::wide!("bench.event", n = i).emit();
        }
    });
    let four = best(|| {
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(log_line);
            }
        });
    });
    println!("log line to the sink        {line:8.1} ns");
    println!("log line below the level    {below:8.1} ns");
    println!("wide event                  {wide:8.1} ns");
    println!("log line, no sink           {no_sink:8.1} ns");
    println!("log line, 4 threads at once {four:8.1} ns each");
    assert!(sink.0.load(Ordering::Relaxed) > 0);
}
