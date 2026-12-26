//! Record a WebSocket session, and replay it as a backtest.
//!
//! A socket has no history, so [`ws`](mod@crate::adapters::ws) refuses
//! [`RunMode::HistoricalFrom`](wingfoil::RunMode). This module (feature
//! `ws-record`) supplies the history: a [`Recorder`] is a
//! [`WsTap`](crate::adapters::ws::WsTap) that writes a live session to disk, and
//! a [`Replay`] gives a graph the same frames in the same order and bursts, at
//! the same engine times, with the same connects and drops between them.
//!
//! ```text
//!   live:    ws_connect_tapped(&g, RealTime, config, recorder.tap())? -+
//!                                                                      +-> WsTappedConnection
//!   replay:  Replay::new(dir).open()?.replay(&g) ----------------------+
//! ```
//!
//! [`Session`] is the two behind one call, for a program that picks between them
//! with a flag. [`Captures`] is a root of recordings, for a recorder that runs
//! unattended.
//!
//! # Write the adapter against the three parts
//!
//! Both ends produce a
//! [`WsTappedConnection`](crate::adapters::ws::WsTappedConnection): a stream of
//! frames, a stream of [`WsStatus`](crate::adapters::ws::WsStatus), and an
//! outbound half. So an adapter built on `ws` gets replay for nothing if the code
//! that wires it starts from those three, and its socket-backed constructor does
//! no more than connect and call it:
//!
//! ```no_run
//! use wingfoil::Burst;
//! use wingfoil::adapters::ws::record::Opened;
//! use wingfoil::adapters::ws::{
//!     WsConfig, WsMessage, WsTap, WsTappedConnection, ws_connect_tapped,
//! };
//! use wingfoil::prelude::*;
//!
//! struct PriceFeed {
//!     prices: Stream<Burst<f64>>,
//! }
//!
//! impl PriceFeed {
//!     fn connect(g: &GraphBuilder, tap: WsTap) -> anyhow::Result<Self> {
//!         let config = WsConfig::new("ws://127.0.0.1:9001").subscribe("prices");
//!         let live = ws_connect_tapped(g, RunMode::RealTime, config, tap)?;
//!         Ok(Self::from_connection(live))
//!     }
//!
//!     fn replay(g: &GraphBuilder, recording: &Opened) -> Self {
//!         Self::from_connection(recording.replay(g))
//!     }
//!
//!     /// Everything the feed does: decoding, state, reconnects, replies.
//!     fn from_connection(connection: WsTappedConnection) -> Self {
//!         let prices = connection.messages.map(|frames: &Burst<WsMessage>| {
//!             let text = frames.iter().filter_map(WsMessage::as_text);
//!             text.filter_map(|text| text.parse().ok()).collect()
//!         });
//!         Self { prices }
//!     }
//! }
//! # let _ = (PriceFeed::connect, PriceFeed::replay);
//! ```
//!
//! What the graph sends during a replay is discarded, since there is nobody to
//! send it to, but it is still reported to the tap on
//! [`Opened::replay_tapped`]. That is how to check that a graph asks for what it
//! asked for live.
//!
//! # What a replay does not reproduce
//!
//! **Its inputs from the socket are exact. The timers beside them are not.** A
//! recording holds what crossed the connection, not when a `ticker` in the live
//! graph fired. A replayed ticker keeps perfect time from the start of the run,
//! where the live one was subject to the scheduler, so anything it triggers can
//! land at a slightly different instant, between different frames. If timers
//! decide what a graph subscribes to, the replay can also see frames for things
//! it has not asked for yet, or ask for things that were never recorded.
//!
//! **Some of what was sent is not in the recording.** The tap does not see the
//! payloads `ws` sends by itself on connecting
//! ([`WsConfig::subscriptions`](crate::adapters::ws::WsConfig::subscriptions) and
//! [`on_connect`](crate::adapters::ws::WsConfig::on_connect)). A replay does not
//! need them, as the peer's answers are recorded, but if decoding depends on what
//! was asked for, say so in [`Manifest::ext`].
//!
//! **A frame that was redacted is replayed redacted.** Replace a secret with
//! something of the same shape and the decoder will not notice.
//!
//! Two smaller ones: a graph that branches on
//! [`Ctx::wall_time`](crate::op::Ctx::wall_time) is not deterministic in any run,
//! and [`WsStatus::Failed`](crate::adapters::ws::WsStatus::Failed) is not
//! reliably recorded, for the reason given in
//! [`ws`](mod@crate::adapters::ws#recording-a-session-the-tap).
//!
//! # On disk
//!
//! ```text
//!   recordings/today/
//!     manifest.json             what it is: Manifest
//!     20260101T12.wsrec.zst     one segment per UTC hour of engine time
//!     20260101T13.wsrec.zst
//!     20260101T13.001.wsrec.zst the recorder restarted at some point after 13:00
//!     recording.lock            held while a recorder is writing
//! ```
//!
//! [`segments`] specifies the names and says which damage a replay tolerates and
//! which it refuses; [`codec`] specifies the bytes. Both are versioned, and a
//! build refuses a version it does not know rather than guessing.
//!
//! Text compresses well, but a busy feed is still gigabytes a day, and nothing
//! here deletes old recordings.
//!
//! # No Python binding
//!
//! Register D32.

pub mod codec;
pub mod segments;

mod captures;
mod error;
mod frame;
mod lock;
mod manifest;
mod recorder;
mod replay;
mod session;
#[cfg(test)]
mod testing;

pub use captures::{Captures, Chosen, STARTUP_SLACK};
pub use error::ReplayError;
pub use frame::{Frame, Record};
pub use lock::LOCK_NAME;
pub use manifest::{MANIFEST_NAME, Manifest};
pub use recorder::{DEFAULT_FLUSH_INTERVAL, Recorder};
pub use replay::{
    ASSUMED_FRAME_BYTES, DEFAULT_BUFFER_BYTES, DEFAULT_BUFFER_FRAMES, Opened, Replay, Span,
};
pub use session::Session;
