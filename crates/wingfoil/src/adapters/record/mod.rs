//! Record the traffic of a live connection, and replay it as a backtest.
//!
//! A live source has no history, so it refuses
//! [`RunMode::HistoricalFrom`](wingfoil::RunMode). This module (feature `record`)
//! is how one can be given a history: a [`Recorder`] writes what crossed a
//! connection to disk, and a [`Replay`] offers a graph the same frames in the same
//! order and bursts, at the same engine times, with the same connects and drops
//! between them.
//!
//! It knows nothing about any transport. A [`Record`] is a time and either a
//! [`Frame`] (a [`Direction`], a payload of bytes, and a small [tag](Frame::tag)
//! that is the transport's to use) or a [`SessionEvent`].
//!
//! # Transports
//!
//! A graph is normally recorded and replayed through its transport's binding,
//! which hands it the connection type it already knows. An adapter that has one
//! keeps it in a `record` submodule of its own, behind an `<adapter>-record`
//! feature.
//!
//! A binding is three small things, and adding one changes nothing here:
//!
//! - **On the way in**, a node on the graph that calls [`Recorder::frame`] and
//!   [`Recorder::session`] with [`Ctx::time`](crate::op::Ctx::time). It needs the
//!   frames and the session events in one order, so it goes ahead of anything
//!   that splits the two.
//! - **On the way out**, [`Opened::replay_as`] with a function from a [`Record`]
//!   to the item the live source produces, wired into the same nodes as the live
//!   one. If the two share everything downstream of that item, they cannot differ
//!   in how things are ordered.
//! - **A name** for the manifest, and numbers for its tags. Both are on disk, so
//!   they are permanent.
//!
//! ```no_run
//! use wingfoil::Burst;
//! use wingfoil::adapters::record::{Opened, Record};
//! use wingfoil::prelude::*;
//!
//! /// What the live source produces.
//! #[derive(Clone, Debug, Default)]
//! struct Line(String);
//!
//! fn replay_lines(g: &GraphBuilder, recording: &Opened) -> Stream<Burst<Line>> {
//!     recording.replay_as(g, "lines", |record| match record {
//!         Record::Frame(frame) if frame.is_inbound() => match frame.tag {
//!             0 => Ok(Some(Line(String::from_utf8(frame.payload)?))),
//!             tag => anyhow::bail!("tag {tag} is not a line"),
//!         },
//!         _ => Ok(None),
//!     })
//! }
//! # let _ = replay_lines;
//! ```
//!
//! [`Opened::records`] is every record, unconverted and whoever wrote it.
//! [`Captures`] is a root of recordings, for a recorder that runs unattended.
//!
//! # What a replay does not reproduce
//!
//! **Its inputs from the connection are exact. The timers beside them are not.**
//! A recording holds what crossed the connection, not when a `ticker` in the live
//! graph fired. A replayed ticker keeps perfect time from the start of the run,
//! where the live one was subject to the scheduler, so anything it triggers can
//! land at a slightly different instant, between different frames. If timers
//! decide what a graph subscribes to, the replay can also see frames for things
//! it has not asked for yet, or ask for things that were never recorded.
//!
//! **A frame that was redacted is replayed redacted.** Replace a secret with
//! something of the same shape and the decoder will not notice.
//!
//! And a graph that branches on [`Ctx::wall_time`](crate::op::Ctx::wall_time) is
//! not deterministic in any run.
//!
//! # On disk
//!
//! ```text
//!   recordings/today/
//!     manifest.json             what it is: Manifest
//!     20260101T12.wfrec.zst     one segment per UTC hour of engine time
//!     20260101T13.wfrec.zst
//!     20260101T13.001.wfrec.zst the recorder restarted at some point after 13:00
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
#[cfg(test)]
pub(crate) mod testing;

pub use captures::{Captures, Chosen, STARTUP_SLACK};
pub use error::ReplayError;
pub use frame::{Direction, Frame, Record, SessionEvent};
pub use lock::LOCK_NAME;
pub use manifest::{MANIFEST_NAME, Manifest};
pub use recorder::{DEFAULT_FLUSH_INTERVAL, Recorder};
pub use replay::{
    ASSUMED_FRAME_BYTES, DEFAULT_BUFFER_BYTES, DEFAULT_BUFFER_FRAMES, Opened, Replay, Span,
};
