//! One record of a recording: a frame that crossed a connection, or something that
//! happened to the connection between two of them.
//!
//! Neither says anything about the transport. A transport's own message types and
//! status enum are converted at its edge, in its own module.

use wingfoil::NanoTime;

/// Which way a [`Frame`] went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// The peer sent it: the frames a replay delivers.
    Inbound,
    /// This side sent it.
    Outbound,
}

/// What happened to the connection.
///
/// The states a reconnecting client moves through, whatever it is connected with.
/// A transport maps its own status type onto these, and back on replay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SessionEvent {
    /// There is no connection.
    #[default]
    Disconnected,
    /// The connection came up. The start of a session, which is where
    /// [`Replay::between`](super::Replay::between) starts a window from.
    Connected,
    /// It dropped, and is being retried.
    Reconnecting {
        /// Which retry this is, counted as the transport counts.
        attempt: u32,
    },
    /// It was given up on.
    Failed,
}

/// A frame as it crossed the connection, before anything interpreted it.
///
/// The payload is kept verbatim. A recording is evidence, not a reading of it:
/// a decoder bug found in six months is fixed by running the corrected decoder
/// over the frames, which is impossible if what was stored is the decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Engine time of the cycle this frame passed in
    /// ([`Ctx::time`](crate::op::Ctx::time), never a wall-clock read). A replay
    /// offers the frame again at this instant.
    pub time: NanoTime,
    /// Which way it went.
    pub direction: Direction,
    /// Which of its kinds of message this is, as the transport numbers them: text
    /// against binary, say. Stored and handed back, never interpreted here, so a
    /// transport's kinds need no change to the format. Zero for a transport with
    /// only one.
    ///
    /// The numbers are part of what is on disk, so a transport must not renumber
    /// them.
    pub tag: u8,
    /// The bytes, verbatim. A transport whose message is more than one run of
    /// bytes (a key and a value) encodes it into one.
    pub payload: Vec<u8>,
}

impl Frame {
    /// Whether the peer sent this frame: the ones a replay delivers.
    pub fn is_inbound(&self) -> bool {
        self.direction == Direction::Inbound
    }
}

/// One record of a recording, in the order it happened.
///
/// Frames and session events share one stream, because a reconnect means *these*
/// frames came before it and not those: a statement about order that two files
/// could not make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// A frame that crossed the connection.
    Frame(Frame),
    /// The connection came up, dropped, or was given up on.
    Session {
        /// Engine time of the cycle it happened in.
        time: NanoTime,
        /// What happened.
        event: SessionEvent,
    },
}

/// Only so the engine can hold a value slot before the first tick. Nothing reads
/// it.
impl Default for Record {
    fn default() -> Self {
        Record::Session {
            time: NanoTime::ZERO,
            event: SessionEvent::default(),
        }
    }
}

impl Record {
    /// Engine time of the cycle this record happened in, and so the instant a
    /// replay offers it again.
    pub fn time(&self) -> NanoTime {
        match self {
            Record::Frame(frame) => frame.time,
            Record::Session { time, .. } => *time,
        }
    }

    /// The frame this record carries, or `None` for a session event.
    pub fn frame(&self) -> Option<&Frame> {
        match self {
            Record::Frame(frame) => Some(frame),
            Record::Session { .. } => None,
        }
    }

    /// The session event this record is, or `None` for a frame.
    pub fn session(&self) -> Option<SessionEvent> {
        match self {
            Record::Frame(_) => None,
            Record::Session { event, .. } => Some(*event),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_a_frame_or_a_session_event() {
        let frame = Record::Frame(Frame {
            time: NanoTime::new(1),
            direction: Direction::Inbound,
            tag: 0,
            payload: b"{}".to_vec(),
        });
        assert_eq!(frame.time(), NanoTime::new(1));
        assert!(frame.frame().expect("a frame").is_inbound());
        assert_eq!(frame.session(), None);

        let dropped = SessionEvent::Reconnecting { attempt: 1 };
        let event = Record::Session {
            time: NanoTime::new(2),
            event: dropped,
        };
        assert_eq!(event.time(), NanoTime::new(2));
        assert!(event.frame().is_none());
        assert_eq!(event.session(), Some(dropped));
    }
}
