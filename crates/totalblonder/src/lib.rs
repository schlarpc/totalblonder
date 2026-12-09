//! `totalblonder`: the server (docs/SPEC.md, docs/SERVER.md).
//!
//! | Module | What |
//! |---|---|
//! | [`config`] | The TOML file and its validation into a [`config::Plant`] |
//! | [`check`] | `--check --env`: what a configuration needs of the host |
//! | [`time`] | Process time: real, or virtual for offline runs |
//! | [`files`] | Static files from a directory: the tuner's player, the web UI |
//! | [`tuner`] | The virtual tuner: a program as it goes out on the cable, to a browser |
//! | [`ids`] | Stable identities of programs, carriers and tracks |
//! | [`audio`] | The audio thread: sample clock, loudness, AC-3 or E-AC-3 per track |
//! | [`carrier`] | A carrier's mux thread and its queue |
//! | [`tables`] | Rebuilding every carrier's PSI/PSIP on a period |
//! | [`video`] | The video hub: the encoder device, one session per program |
//! | [`schedule`] | The guide's schedule file: events, descriptions, ratings |
//! | [`slate`] | The generated slate |
//! | [`source`] | A program's live input through mapper, frame clock and fallback |
//! | [`metrics`] | Counters |
//! | [`ingest`] | Input sockets: RTMP publishers, MPEG-TS over UDP/RTP |
//! | [`device`] | The modulator's supervisor over HTTP (report by default) |
//! | [`live`] | A live input's decoder thread: sandboxed decoder, mapper, to the program |
//! | [`on_air`] | Streams on air as they differ from the lineup; the tables' versions, shared |
//! | [`control`] | The control API: its routes, health, Prometheus metrics and state |
//! | [`token`] | The control API's bearer token: read from its file, or made there |
//! | [`http`] | The HTTP listeners: hyper on a tokio runtime of their own, beside the stream |
//! | [`alarms`] | The operator's alarms (ISA-18.2 states) and the event log |
//! | [`watch`] | The plant as the operator watches it: the live document, the alarms' conditions, events |
//! | [`crew`] | Supervised threads: one that ends unexpectedly stops the server or is started again |
//! | [`decode`] | Where each live input's video is decoded: admission to the card's decoder |
//! | [`surface`] | Decoded pictures that stay on the card: shared device memory, the hand-over to the hub |
//! | [`devconv`] | The hub's conversion of pictures on the card into the encoder's planes |
//! | [`encode`] | A program's video encoder as the hub drives it: one trait, a kind per codec and place, and passthrough |
//! | [`pass`] | Verified passthrough: the gates in a live input's decoder thread, the hold, one map, the log and state |
//! | [`beside`] | The parts beside the signal path that a reload replaces whole: telemetry's exporters |
//! | [`reload`] | Live reload of the configuration: the keys, the plan diff, the transaction |
//! | [`runtime`] | Threads, queues and clocks from a plant, real-time or offline |
//! | [`telemetry`] | Metrics over OpenTelemetry, interval summaries, process statistics |
#![forbid(unsafe_code)]

pub mod admit;
pub mod alarms;
pub mod audio;
pub mod audio_routes;
pub mod bench;
pub mod beside;
pub mod calibration;
pub mod captioner;
pub mod captions;
pub mod carrier;
pub mod check;
pub mod config;
pub mod continuity;
pub mod control;
pub mod crew;
pub mod decode;
pub mod devconv;
pub mod device;
pub mod encode;
pub mod files;
pub mod guide;
pub mod hls_input;
pub mod http;
#[cfg(test)]
mod http_answers;
pub mod ids;
pub mod ingest;
pub mod inputs;
mod iso639;
pub mod lineup;
pub mod live;
pub mod memory;
pub mod metrics;
pub mod on_air;
#[cfg(test)]
mod openapi_check;
pub mod overload;
pub mod pass;
pub mod pictures;
pub mod placement;
pub mod ready;
pub mod reload;
pub mod runtime;
pub mod schedule;
mod schema_keys;
pub mod secrets;
pub mod selfcheck;
pub mod slate;
pub mod source;
pub mod speed;
pub mod subtitles;
pub mod surface;
pub mod tables;
pub mod telemetry;
pub mod time;
pub mod token;
pub mod tuner;
pub mod video;
pub mod watch;
pub mod xmltv;
