//! What can go wrong with a recording, as a type rather than a message.
//!
//! One enum for both ends. The recorder refuses to *write* what the replay would
//! refuse to *read*, so the rules live in one vocabulary instead of two.
//!
//! The variants a caller acts on are the ones that decide whether a recording is
//! usable: [`Truncated`](ReplayError::Truncated) is the ordinary end of a live
//! one, [`Damaged`](ReplayError::Damaged) is bit rot, and
//! [`MissingHours`](ReplayError::MissingHours) is a hole
//! ([`segments`](mod@super::segments) states the rule).

use std::path::PathBuf;

use thiserror::Error;
use wingfoil::NanoTime;

/// Anything that stops a recording being written or read.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ReplayError {
    /// A segment that stops part-way through a record: what a killed recorder
    /// leaves behind.
    ///
    /// Only a stream that *runs out* is truncated. A zstd block that does not
    /// decode, a length past the bound or an unknown record kind is damage
    /// instead, so bit rot in a last segment fails the run rather than passing
    /// for the end of the recording.
    #[error("recording ends {at}")]
    Truncated {
        /// Where it ran out, as a phrase: `"7 bytes into a 14-byte record
        /// header"`.
        at: String,
    },

    /// The stream does not start with [`MAGIC`](super::codec::MAGIC).
    #[error("not a recording: magic is {magic:?}")]
    NotARecording {
        /// The eight bytes that were there instead.
        magic: [u8; 8],
    },

    /// A format version outside
    /// [`SUPPORTED_VERSIONS`](super::codec::SUPPORTED_VERSIONS), in a segment or
    /// in the manifest.
    #[error("recording is format version {found}, this build reads {supported}")]
    UnsupportedVersion {
        /// What the recording says it is.
        found: u64,
        /// What this build reads, as a range.
        supported: String,
    },

    /// A record kind byte this build does not know: a recording from a newer
    /// build, or damage the checksum has not reached yet. Refused, never guessed
    /// at.
    #[error("recording holds unknown record kind byte {byte}")]
    UnknownRecordKind {
        /// The byte.
        byte: u8,
    },

    /// A length read from disk past [`MAX_PAYLOAD`](super::codec::MAX_PAYLOAD).
    #[error("recording claims a {len}-byte frame, past the {max}-byte bound")]
    PayloadTooLong {
        /// The length the record claims.
        len: u32,
        /// The bound.
        max: u32,
    },

    /// A frame too long to record.
    #[error("frame of {len} bytes is too long to record, past the {max}-byte bound")]
    FrameTooLong {
        /// How long the frame is.
        len: usize,
        /// The bound.
        max: u32,
    },

    /// A recording written by another transport than the one replaying it.
    #[error(
        "the recording at {dir} was written by the `{recorded}` transport, not `{expected}`: \
         replay it with the adapter that recorded it"
    )]
    WrongTransport {
        /// The recording.
        dir: PathBuf,
        /// The transport its manifest names.
        recorded: String,
        /// The transport asked to replay it.
        expected: String,
    },

    /// A record that decodes but that the transport replaying it cannot turn back
    /// into a message of its own. See
    /// [`Opened::replay_as`](super::Opened::replay_as).
    #[error("the record at {time} in {path} cannot be replayed as the transport's own")]
    Unconvertible {
        /// The segment.
        path: PathBuf,
        /// The record's time.
        time: NanoTime,
        /// What the transport said.
        #[source]
        source: anyhow::Error,
    },

    /// The filesystem, saying no.
    #[error("{what}")]
    Io {
        /// What was being attempted.
        what: String,
        /// What the filesystem said.
        #[source]
        source: std::io::Error,
    },

    /// Another recorder is writing into this directory.
    #[error("{dir} is held by another recorder: stop it, or record into another directory")]
    Locked {
        /// The directory.
        dir: PathBuf,
    },

    /// A segment that does not decode, wherever it is in the recording.
    ///
    /// Never the end of one, however last the segment: tolerating damage
    /// silently drops the tail of a recording that was not cut short.
    #[error("segment {path} does not decode: this is damage, not the end of a recording")]
    Damaged {
        /// The segment.
        path: PathBuf,
        /// What reading it said.
        #[source]
        source: Box<ReplayError>,
    },

    /// Hours between the first segment and the last with no segment at all: a
    /// hole, with nothing torn about it.
    #[error(
        "the recording at {dir} jumps from {after} to {before}: {missing} hour(s) have no \
         segment, starting with {first_missing}, so the recording has a hole"
    )]
    MissingHours {
        /// The recording.
        dir: PathBuf,
        /// The segment before the gap.
        after: String,
        /// The segment after it.
        before: String,
        /// How many hours have nothing.
        missing: u64,
        /// The name the first missing segment would have had.
        first_missing: String,
    },

    /// The directory holds no segments at all.
    #[error("no segments in the recording at {dir}")]
    NoSegments {
        /// The recording.
        dir: PathBuf,
    },

    /// A window that no segment's hour touches.
    #[error("no segments covering {from} .. {to} in the recording at {dir}")]
    NoSegmentsInWindow {
        /// The recording.
        dir: PathBuf,
        /// The window's start.
        from: NanoTime,
        /// The window's end.
        to: NanoTime,
    },

    /// Segments, but not one readable record between them.
    #[error("no segment in the recording at {dir} holds a readable record")]
    NoReadableRecord {
        /// The recording.
        dir: PathBuf,
    },

    /// A window that falls between the records that were captured.
    #[error(
        "the recording at {dir} holds no record between {from} and {to}: it covers \
         {recorded_start} .. {recorded_end}"
    )]
    EmptyWindow {
        /// The recording.
        dir: PathBuf,
        /// The start of the window the caller asked for.
        from: NanoTime,
        /// The end of the window the caller asked for.
        to: NanoTime,
        /// The first record that was captured, in the segments read.
        recorded_start: NanoTime,
        /// The last record that was captured, up to the window's end.
        recorded_end: NanoTime,
    },

    /// A manifest that is present and unreadable: a recording claiming to
    /// describe itself and failing to.
    #[error(
        "the manifest at {path} cannot be read; the segments do not depend on it, so move the \
         file away to replay without one"
    )]
    Manifest {
        /// The file.
        path: PathBuf,
        /// What parsing it said.
        #[source]
        source: serde_json::Error,
    },

    /// A historical run that starts after the replay's first record, which it
    /// could therefore never deliver.
    #[error(
        "a replay of {dir} must start no later than its first record ({first}), not at {start}: \
         run it under `opened.run_mode()`, or narrow it with `.between(from, to)`"
    )]
    StartsLate {
        /// The recording.
        dir: PathBuf,
        /// Its first record.
        first: NanoTime,
        /// The start that was asked for.
        start: NanoTime,
    },

    /// A replay run under [`RunMode::RealTime`](wingfoil::RunMode).
    #[error(
        "a recording has no live timeline: replay it under `opened.run_mode()`, or use a live \
         connection instead"
    )]
    RealTime,

    /// Every sequence for an hour is taken: a thousand recorder starts inside
    /// one hour.
    #[error("every one of the {max} segments for hour {hour} already exists in {dir}")]
    SequencesExhausted {
        /// The recording.
        dir: PathBuf,
        /// The hour, as counted by [`hour_of`](super::segments::hour_of).
        hour: u64,
        /// The bound.
        max: u32,
    },

    /// A recorder opening a segment that does not continue the ones already in
    /// the directory: the hole rule, enforced while it can still be acted on.
    #[error(
        "the recording at {dir} already ends at {last}, and this session is opening {opening}: \
         segments must continue the ones already there, and a replay refuses a recording that \
         jumps. Record into a new directory."
    )]
    NotContiguous {
        /// The recording.
        dir: PathBuf,
        /// The segment already there.
        last: String,
        /// The segment this session is opening.
        opening: String,
    },

    /// A session whose [`Manifest`](super::Manifest) disagrees with the one
    /// already describing the directory. See
    /// [`Recorder::describing`](super::Recorder::describing).
    #[error(
        "{path} describes a recording whose {field} is {recorded}, and this session's is \
         {session}: one manifest cannot describe both. Record into a new directory."
    )]
    ManifestDisagrees {
        /// The manifest already there.
        path: PathBuf,
        /// What they disagree on, as a phrase.
        field: &'static str,
        /// What the manifest already there says.
        recorded: String,
        /// What this session would have written.
        session: String,
    },
}

impl ReplayError {
    /// Whether this is a tear rather than damage: what decides between "the
    /// recording ended here" and "this segment cannot be trusted".
    pub fn is_truncation(&self) -> bool {
        matches!(self, Self::Truncated { .. })
    }

    /// Whether this refuses the *directory* rather than the session: one that
    /// would leave a hole ([`NotContiguous`](Self::NotContiguous)) or that the
    /// manifest already there does not describe
    /// ([`ManifestDisagrees`](Self::ManifestDisagrees)). Either session is fine
    /// in a new directory, which is what [`Captures`](super::Captures) starts;
    /// anything else is a fault a new directory would not fix.
    pub fn wants_a_new_directory(&self) -> bool {
        matches!(
            self,
            Self::NotContiguous { .. } | Self::ManifestDisagrees { .. }
        )
    }

    /// An I/O failure, with what was being attempted.
    pub(super) fn io(what: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            what: what.into(),
            source,
        }
    }
}
