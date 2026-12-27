//! Record a WebSocket session, and replay it as a backtest.
//!
//! A socket has no history, so [`ws`](mod@crate::adapters::ws) refuses
//! [`RunMode::HistoricalFrom`](wingfoil::RunMode). This module (feature
//! `ws-record`) supplies the history: a [`Recorder`]'s [`tap`](WsRecordOps::tap)
//! writes a live session to disk, and a [`Replay`] gives a graph the same frames in
//! the same order and bursts, at the same engine times, with the same connects and
//! drops between them.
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
//! [`WsTappedConnection`]: a stream of frames, a stream of [`WsStatus`], and an
//! outbound half. So an adapter built on `ws` gets replay for nothing if the code
//! that wires it starts from those three, and its socket-backed constructor does
//! no more than connect and call it:
//!
//! ```no_run
//! use wingfoil::Burst;
//! use wingfoil::adapters::ws::record::{Opened, WsReplayOps};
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
//! [`replay_tapped`](WsReplayOps::replay_tapped). That is how to check that a graph asks for what it
//! asked for live.
//!
//! # What a replay does not reproduce
//!
//! [`record`](mod@crate::adapters::record#what-a-replay-does-not-reproduce) has
//! the general list, which starts with **timers**. Two things are particular to a
//! WebSocket:
//!
//! **Some of what was sent is not in the recording.** The tap does not see the
//! payloads `ws` sends by itself on connecting
//! ([`WsConfig::subscriptions`](crate::adapters::ws::WsConfig::subscriptions) and
//! [`on_connect`](crate::adapters::ws::WsConfig::on_connect)). A replay does not
//! need them, as the peer's answers are recorded, but if decoding depends on what
//! was asked for, say so in [`Manifest::ext`].
//!
//! [`WsStatus::Failed`] is not reliably recorded, for the reason given in
//! [`ws`](mod@crate::adapters::ws#recording-a-session-the-tap).
//!
//! # What is this module's and what is not
//!
//! The recorder, the replay and the files are
//! [`adapters::record`](mod@crate::adapters::record)'s, which knows nothing about
//! WebSockets; the types a graph on `ws` needs are re-exported here. This module
//! is the conversion at the edge: [`WsRecordOps`] and [`WsReplayOps`], [`Session`],
//! and how a [`WsMessage`] or [`WsStatus`] is written down. In a recording's
//! manifest the transport is [`TRANSPORT`], and a recording another transport wrote
//! is refused.
//!
//! # No Python binding
//!
//! Register D32.

use anyhow::{Context, Result, bail};
use wingfoil::NanoTime;
use wingfoil::prelude::*;

pub use crate::adapters::record::{
    Captures, Chosen, Manifest, Opened, Record, Recorder, Replay, ReplayError, Span,
};
use crate::adapters::record::{Direction, Frame, SessionEvent};
use crate::adapters::ws::{
    WsDirection, WsItem, WsMessage, WsStatus, WsTap, WsTapEvent, WsTappedConnection,
    replayed_connection,
};

mod session;

pub use session::Session;

/// What a recording of a WebSocket calls its
/// [transport](crate::adapters::record::Manifest::transport).
pub const TRANSPORT: &str = "ws";

/// The [tag](Frame::tag) of a text frame.
pub const TAG_TEXT: u8 = 0;

/// The [tag](Frame::tag) of a binary frame.
pub const TAG_BINARY: u8 = 1;

/// Describe a session with the WebSocket at `url`: [`Manifest::new`] for
/// [`TRANSPORT`]. Credentials in the URL are masked, best effort.
pub fn manifest(url: impl AsRef<str>) -> Manifest {
    Manifest::new(TRANSPORT, url)
}

/// What a WebSocket adds to a [`Recorder`].
///
/// ```no_run
/// use wingfoil::adapters::ws::record::{Recorder, WsRecordOps, manifest};
/// use wingfoil::adapters::ws::{WsConfig, WsRedaction, ws_connect_tapped};
/// use wingfoil::prelude::*;
///
/// # fn main() -> anyhow::Result<()> {
/// let config = WsConfig::new("wss://feed.example/stream");
/// let recorder = Recorder::new("recordings/today")?.describing(manifest(&config.url))?;
///
/// let g = GraphBuilder::new();
/// let tap = recorder.tap().redact(|_direction, message| match message.as_text() {
///     Some(text) if text.contains("\"token\"") => WsRedaction::Replace(r#"{"token":"***"}"#.into()),
///     _ => WsRedaction::Keep,
/// });
/// let connection = ws_connect_tapped(&g, RunMode::RealTime, config, tap)?;
/// // ... wire `connection`, then:
/// g.build().run(RunMode::RealTime, RunFor::Forever)?;
/// recorder.close()?;
/// # let _ = connection;
/// # Ok(())
/// # }
/// ```
pub trait WsRecordOps {
    /// The tap to give
    /// [`ws_connect_tapped`](crate::adapters::ws::ws_connect_tapped). A failure to
    /// record aborts the run, as any tap's does. Put a [`WsTap::redact`] on it if
    /// the protocol carries secrets in its frames: the recorder writes what
    /// reaches it.
    fn tap(&self) -> WsTap;

    /// Record one message, as [`tap`](Self::tap) does. Calling it directly is how
    /// a test writes a recording without a socket.
    ///
    /// # Errors
    ///
    /// As [`Recorder::frame`].
    fn ws_message(&self, time: NanoTime, direction: WsDirection, message: &WsMessage)
    -> Result<()>;

    /// Record one connection transition, as [`ws_message`](Self::ws_message).
    ///
    /// # Errors
    ///
    /// As [`Recorder::session`].
    fn ws_status(&self, time: NanoTime, status: WsStatus) -> Result<()>;
}

impl WsRecordOps for Recorder {
    fn tap(&self) -> WsTap {
        let recorder = self.clone();
        WsTap::new(move |time, event| match event {
            WsTapEvent::Message(direction, message) => {
                recorder.ws_message(time, direction, message)
            }
            WsTapEvent::Status(status) => recorder.ws_status(time, status),
        })
    }

    fn ws_message(
        &self,
        time: NanoTime,
        direction: WsDirection,
        message: &WsMessage,
    ) -> Result<()> {
        let tag = match message {
            WsMessage::Text(_) => TAG_TEXT,
            WsMessage::Binary(_) => TAG_BINARY,
        };
        self.frame(time, direction.into(), tag, message.as_bytes())
    }

    fn ws_status(&self, time: NanoTime, status: WsStatus) -> Result<()> {
        self.session(time, status.into())
    }
}

/// What a WebSocket adds to an [`Opened`] recording.
///
/// Both methods fail the run when the graph starts if the recording was written by
/// another transport; [`Opened::accepts_transport`] with [`TRANSPORT`] finds that
/// out sooner.
pub trait WsReplayOps {
    /// The recorded connection: the same three parts
    /// [`ws_connect_tapped`](crate::adapters::ws::ws_connect_tapped) gives a live
    /// graph. Frames and transitions arrive at the engine times they were
    /// recorded at, same-instant frames in one [`Burst`], and
    /// [`sender`](WsTappedConnection::sender) accepts what the graph sends and
    /// discards it.
    ///
    /// The recording is read as [`Opened::records`] describes.
    fn replay(&self, g: &GraphBuilder) -> WsTappedConnection;

    /// [`replay`](Self::replay), with a tap on it, which sees what a tap on the
    /// live connection saw *plus* whatever this graph sends.
    ///
    /// That is how to check that a graph still sends what it sent when it was
    /// recorded: tap the replay with another [`Recorder`], or compare against the
    /// outbound frames in [`Opened::records`].
    fn replay_tapped(&self, g: &GraphBuilder, tap: WsTap) -> WsTappedConnection;
}

impl WsReplayOps for Opened {
    fn replay(&self, g: &GraphBuilder) -> WsTappedConnection {
        self.replay_tapped(g, WsTap::new(|_, _| Ok(())))
    }

    fn replay_tapped(&self, g: &GraphBuilder, tap: WsTap) -> WsTappedConnection {
        let items = self.replay_as(g, TRANSPORT, |record| {
            Ok(match record {
                Record::Frame(frame) if frame.is_inbound() => {
                    Some(WsItem::Message(frame.try_into()?))
                }
                // What the live graph sent. This one sends its own.
                Record::Frame(_) => None,
                Record::Session { event, .. } => Some(WsItem::Status(event.into())),
            })
        });
        replayed_connection(g, &items, tap)
    }
}

impl From<WsDirection> for Direction {
    fn from(direction: WsDirection) -> Self {
        match direction {
            WsDirection::Inbound => Self::Inbound,
            WsDirection::Outbound => Self::Outbound,
        }
    }
}

impl From<WsStatus> for SessionEvent {
    fn from(status: WsStatus) -> Self {
        match status {
            WsStatus::Disconnected => Self::Disconnected,
            WsStatus::Connected => Self::Connected,
            WsStatus::Reconnecting { attempt } => Self::Reconnecting { attempt },
            WsStatus::Failed => Self::Failed,
        }
    }
}

impl From<SessionEvent> for WsStatus {
    fn from(event: SessionEvent) -> Self {
        match event {
            SessionEvent::Disconnected => Self::Disconnected,
            SessionEvent::Connected => Self::Connected,
            SessionEvent::Reconnecting { attempt } => Self::Reconnecting { attempt },
            SessionEvent::Failed => Self::Failed,
        }
    }
}

/// The message a recorded frame was.
impl TryFrom<Frame> for WsMessage {
    type Error = anyhow::Error;

    /// Fails on a [tag](Frame::tag) that is neither [`TAG_TEXT`] nor
    /// [`TAG_BINARY`], and on text that is not UTF-8.
    fn try_from(frame: Frame) -> Result<Self> {
        Ok(match frame.tag {
            TAG_TEXT => Self::Text(
                String::from_utf8(frame.payload).context("recorded text frame is not UTF-8")?,
            ),
            TAG_BINARY => Self::Binary(frame.payload),
            tag => bail!("a frame tagged {tag} is neither text nor binary"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::record::segments::Recording;
    use crate::adapters::record::testing::TempDir;

    /// What the tap is shown comes back as the same `ws` values, whichever of them
    /// it is.
    #[test]
    fn everything_a_tap_can_report_round_trips() {
        let messages = [
            (WsDirection::Outbound, r#"{"op":"subscribe"}"#.into()),
            (WsDirection::Inbound, r#"{"note":"é ✓"}"#.into()),
            (WsDirection::Outbound, WsMessage::from(vec![0u8, 255])),
            (WsDirection::Inbound, WsMessage::from(Vec::new())),
        ];
        let statuses = [
            WsStatus::Connected,
            WsStatus::Reconnecting { attempt: 2 },
            WsStatus::Failed,
            WsStatus::Disconnected,
        ];
        let dir = TempDir::new("ws-round-trip");
        let recorder = Recorder::new(dir.path()).expect("recorder");
        let mut tap = recorder.tap();
        let time = NanoTime::new(7);
        for (direction, message) in &messages {
            tap.event(time, WsTapEvent::Message(*direction, message))
                .expect("record");
        }
        for status in statuses {
            tap.event(time, WsTapEvent::Status(status)).expect("record");
        }
        recorder.close().expect("close");

        let segment = &Recording::new(dir.path()).segment_files().expect("list")[0];
        let mut reader = Recording::open(&segment.path).expect("open");
        let (mut read_messages, mut read_statuses) = (Vec::new(), Vec::new());
        while let Some(record) = reader.read().expect("read") {
            assert_eq!(record.time(), time);
            match record {
                Record::Frame(frame) => {
                    read_messages.push((frame.direction, WsMessage::try_from(frame).expect("ws")));
                }
                Record::Session { event, .. } => read_statuses.push(WsStatus::from(event)),
            }
        }
        assert_eq!(
            read_messages,
            messages.map(|(direction, message)| (direction.into(), message))
        );
        assert_eq!(read_statuses, statuses);
    }

    /// On disk, so permanent.
    #[test]
    fn the_name_and_the_tags_are_pinned() {
        assert_eq!((TRANSPORT, TAG_TEXT, TAG_BINARY), ("ws", 0, 1));
    }

    #[test]
    fn a_frame_that_is_not_a_ws_message_is_refused() {
        for (tag, payload, why) in [
            (2, b"{}".to_vec(), "tagged 2"),
            (TAG_TEXT, vec![0xff], "not UTF-8"),
        ] {
            let frame = Frame {
                time: NanoTime::new(1),
                direction: Direction::Inbound,
                tag,
                payload,
            };
            let err = WsMessage::try_from(frame).expect_err("refused");
            assert!(err.to_string().contains(why), "{err:#}");
        }
    }
}
