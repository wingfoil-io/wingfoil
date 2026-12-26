//! One record of a recording: a frame that crossed the socket, or a connection
//! transition between two of them.

use wingfoil::NanoTime;

use crate::adapters::ws::{WsDirection, WsMessage, WsStatus};

/// A frame as the tap reported it, before anything interpreted it.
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
    pub direction: WsDirection,
    /// The frame, text or binary, verbatim.
    pub message: WsMessage,
}

impl Frame {
    /// A frame from the parts a tap is handed.
    pub fn new(time: NanoTime, direction: WsDirection, message: impl Into<WsMessage>) -> Self {
        Self {
            time,
            direction,
            message: message.into(),
        }
    }

    /// Whether the peer sent this frame: the ones a replay delivers.
    pub fn is_inbound(&self) -> bool {
        self.direction == WsDirection::Inbound
    }
}

/// One record of a recording, in the order it happened.
///
/// Frames and transitions share one stream, because a transition means *these*
/// frames came before it and not those: a statement about order that two files
/// could not make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// A frame that crossed the socket.
    Frame(Frame),
    /// The connection came up, dropped, or was given up on.
    Status {
        /// Engine time of the cycle the transition happened in.
        time: NanoTime,
        /// What it changed to.
        status: WsStatus,
    },
}

/// Only so the engine can hold a value slot before the first tick, like
/// [`WsItem`](crate::adapters::ws::WsItem)'s default. Nothing reads it.
impl Default for Record {
    fn default() -> Self {
        Record::Status {
            time: NanoTime::ZERO,
            status: WsStatus::Disconnected,
        }
    }
}

impl Record {
    /// Engine time of the cycle this record happened in, and so the instant a
    /// replay offers it again.
    pub fn time(&self) -> NanoTime {
        match self {
            Record::Frame(frame) => frame.time,
            Record::Status { time, .. } => *time,
        }
    }

    /// The frame this record carries, or `None` for a transition.
    pub fn frame(&self) -> Option<&Frame> {
        match self {
            Record::Frame(frame) => Some(frame),
            Record::Status { .. } => None,
        }
    }

    /// The transition this record is, or `None` for a frame.
    pub fn status(&self) -> Option<WsStatus> {
        match self {
            Record::Frame(_) => None,
            Record::Status { status, .. } => Some(*status),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_inbound_frames_are_delivered() {
        assert!(Frame::new(NanoTime::new(1), WsDirection::Inbound, "{}").is_inbound());
        assert!(!Frame::new(NanoTime::new(1), WsDirection::Outbound, "{}").is_inbound());
    }

    #[test]
    fn a_record_is_a_frame_or_a_transition() {
        let frame = Record::Frame(Frame::new(NanoTime::new(1), WsDirection::Inbound, "{}"));
        assert_eq!(frame.time(), NanoTime::new(1));
        assert!(frame.frame().is_some());
        assert_eq!(frame.status(), None);

        let dropped = WsStatus::Reconnecting { attempt: 1 };
        let transition = Record::Status {
            time: NanoTime::new(2),
            status: dropped,
        };
        assert_eq!(transition.time(), NanoTime::new(2));
        assert!(transition.frame().is_none());
        assert_eq!(transition.status(), Some(dropped));
    }
}
