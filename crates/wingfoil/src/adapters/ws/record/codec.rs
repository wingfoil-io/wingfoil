//! The record codec: one record's worth of bytes, written and read back.
//!
//! This module knows nothing about directories, hours or holes; those are
//! [`segments`](mod@super::segments).
//!
//! # The stream
//!
//! ```text
//!   [u8; 8]  magic, "WFWSREC\0"
//!   u16 le   format version
//!   ...      records, back to back
//! ```
//!
//! and one record is
//!
//! ```text
//!   u64 le   engine time, nanoseconds since the unix epoch
//!   u8       record kind
//!   u32 le   payload length in bytes
//!   [u8]     payload
//! ```
//!
//! | Kind | Record | Payload |
//! |---|---|---|
//! | 0 | inbound text frame | the text, UTF-8 |
//! | 1 | outbound text frame | the text, UTF-8 |
//! | 2 | `Connected` | empty |
//! | 3 | `Reconnecting` | the attempt, in decimal |
//! | 4 | inbound binary frame | the bytes |
//! | 5 | outbound binary frame | the bytes |
//! | 6 | `Failed` | empty |
//! | 7 | `Disconnected` | empty |
//!
//! Length-prefixed rather than line-delimited, so a payload holding a newline
//! is still one frame.
//!
//! # A long-lived archive
//!
//! Recordings outlive the build that took them, so the version in the header is
//! a *dispatch*, not an equality check: a build reads every version in
//! [`SUPPORTED_VERSIONS`] and writes [`VERSION`], the latest. Adding a version
//! is adding an arm to [`FrameReader::read`]. A version outside the range is
//! [`ReplayError::UnsupportedVersion`] and a kind byte outside the table is
//! [`ReplayError::UnknownRecordKind`]; neither is guessed at.
//!
//! # Integrity
//!
//! The zstd wrapping carries a content checksum, so bit rot fails as a frame
//! that does not decode rather than arriving as a plausible-looking record. A
//! checksum is verified where its zstd frame *ends*, so the recorder ends one at
//! every flush and starts the next with [`FrameWriter::resume`]: the record
//! stream runs on across them, and a rotted byte fails within a flush interval
//! of where it sits.
//!
//! # Truncation is expected
//!
//! A recording usually ends when the process dies, so its last segment is
//! routinely a truncated zstd stream. [`FrameReader`] tells a clean end from a
//! torn record ([`ReplayError::Truncated`]), and
//! [`segments`](mod@super::segments) decides what a tear *means*.

use std::io::{ErrorKind, Read, Write};

use wingfoil::NanoTime;

use super::error::ReplayError;
use super::frame::{Frame, Record};
use crate::adapters::ws::{WsDirection, WsMessage, WsStatus};

/// Marks the stream as ours, so a stray `.zst` is refused rather than decoded
/// into nonsense.
pub const MAGIC: &[u8; 8] = b"WFWSREC\0";

/// The oldest format version this build reads.
pub const FIRST_VERSION: u16 = 1;

/// The format version this build writes: the latest there is. Bumped only for a
/// change a previous reader could not make sense of.
pub const VERSION: u16 = FormatVersion::LATEST.as_u16();

/// Every format version this build reads.
pub const SUPPORTED_VERSIONS: std::ops::RangeInclusive<u16> = FIRST_VERSION..=VERSION;

// The on-disk kind bytes. Constants rather than enum discriminants, so that
// reordering an enum cannot renumber the archive;
// `the_kind_bytes_are_pinned` holds them still.
const KIND_INBOUND_TEXT: u8 = 0;
const KIND_OUTBOUND_TEXT: u8 = 1;
const KIND_CONNECTED: u8 = 2;
const KIND_RECONNECTING: u8 = 3;
const KIND_INBOUND_BINARY: u8 = 4;
const KIND_OUTBOUND_BINARY: u8 = 5;
const KIND_FAILED: u8 = 6;
const KIND_DISCONNECTED: u8 = 7;

const fn frame_kind(direction: WsDirection, message: &WsMessage) -> u8 {
    match (direction, message) {
        (WsDirection::Inbound, WsMessage::Text(_)) => KIND_INBOUND_TEXT,
        (WsDirection::Outbound, WsMessage::Text(_)) => KIND_OUTBOUND_TEXT,
        (WsDirection::Inbound, WsMessage::Binary(_)) => KIND_INBOUND_BINARY,
        (WsDirection::Outbound, WsMessage::Binary(_)) => KIND_OUTBOUND_BINARY,
    }
}

const fn status_kind(status: WsStatus) -> u8 {
    match status {
        WsStatus::Disconnected => KIND_DISCONNECTED,
        WsStatus::Connected => KIND_CONNECTED,
        WsStatus::Reconnecting { .. } => KIND_RECONNECTING,
        WsStatus::Failed => KIND_FAILED,
    }
}

/// Turn a kind byte and its payload back into a record.
fn decode(time: NanoTime, kind: u8, payload: Vec<u8>) -> Result<Record, ReplayError> {
    let text = |payload| {
        String::from_utf8(payload)
            .map(WsMessage::Text)
            .map_err(|source| ReplayError::NotUtf8 { source })
    };
    let frame = |direction, message| {
        Record::Frame(Frame {
            time,
            direction,
            message,
        })
    };
    let status = |status| Record::Status { time, status };
    Ok(match kind {
        KIND_INBOUND_TEXT => frame(WsDirection::Inbound, text(payload)?),
        KIND_OUTBOUND_TEXT => frame(WsDirection::Outbound, text(payload)?),
        KIND_INBOUND_BINARY => frame(WsDirection::Inbound, WsMessage::Binary(payload)),
        KIND_OUTBOUND_BINARY => frame(WsDirection::Outbound, WsMessage::Binary(payload)),
        KIND_CONNECTED => status(WsStatus::Connected),
        // The transition is the fact that matters and the count is for a log
        // line, so a count that does not parse is not worth failing over.
        KIND_RECONNECTING => status(WsStatus::Reconnecting {
            attempt: std::str::from_utf8(&payload)
                .ok()
                .and_then(|text| text.parse().ok())
                .unwrap_or(1),
        }),
        KIND_FAILED => status(WsStatus::Failed),
        KIND_DISCONNECTED => status(WsStatus::Disconnected),
        byte => return Err(ReplayError::UnknownRecordKind { byte }),
    })
}

/// The largest payload a record may carry: 64 MiB, the most the `ws` transport
/// accepts in one message, so whatever it delivers can be recorded.
///
/// A bound because a length read from a damaged file would otherwise allocate
/// whatever it says.
pub const MAX_PAYLOAD: u32 = 64 * 1024 * 1024;

/// The default zstd level: 3, the library's own. The recorder runs inside a
/// graph cycle, so compression time is latency on the data path, and higher
/// levels gain little on text that is mostly repeated field names.
pub const DEFAULT_LEVEL: i32 = 3;

/// A version of the record format, resolved from a stream's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum FormatVersion {
    /// The original: the layout in the module docs.
    V1,
}

impl FormatVersion {
    /// The version a writer emits.
    pub const LATEST: Self = Self::V1;

    /// The version a header's number names, or `None` if this build does not
    /// read it.
    pub const fn from_u16(version: u16) -> Option<Self> {
        match version {
            1 => Some(Self::V1),
            _ => None,
        }
    }

    /// The number written into a header.
    pub const fn as_u16(self) -> u16 {
        match self {
            Self::V1 => 1,
        }
    }
}

/// The refusal of a version this build does not read.
pub(super) fn unsupported(found: u64) -> ReplayError {
    ReplayError::UnsupportedVersion {
        found,
        supported: format!(
            "{}..={}",
            SUPPORTED_VERSIONS.start(),
            SUPPORTED_VERSIONS.end()
        ),
    }
}

/// Writes records into a stream. The zstd wrapping is the caller's.
#[derive(Debug)]
pub struct FrameWriter<W: Write> {
    inner: W,
}

impl<W: Write> FrameWriter<W> {
    /// Open a stream and write its header, naming [`VERSION`].
    ///
    /// # Errors
    ///
    /// If the header cannot be written.
    pub fn new(mut inner: W) -> Result<Self, ReplayError> {
        inner
            .write_all(MAGIC)
            .and_then(|()| inner.write_all(&VERSION.to_le_bytes()))
            .map_err(|e| ReplayError::io("writing the recording header", e))?;
        Ok(Self { inner })
    }

    /// Continue a stream whose header is already written, on a new underlying
    /// writer: the next zstd frame of a segment.
    pub fn resume(inner: W) -> Self {
        Self { inner }
    }

    /// Append one frame. The payload is borrowed straight through to the
    /// encoder, with no allocation: this runs in every cycle that carries one.
    ///
    /// # Errors
    ///
    /// If the payload is longer than [`MAX_PAYLOAD`], or the write fails.
    pub fn write_frame(
        &mut self,
        time: NanoTime,
        direction: WsDirection,
        message: &WsMessage,
    ) -> Result<(), ReplayError> {
        self.write(time, frame_kind(direction, message), message.as_bytes())
    }

    /// Append one connection transition.
    ///
    /// # Errors
    ///
    /// If the write fails.
    pub fn write_status(&mut self, time: NanoTime, status: WsStatus) -> Result<(), ReplayError> {
        let payload = match status {
            WsStatus::Reconnecting { attempt } => attempt.to_string(),
            WsStatus::Disconnected | WsStatus::Connected | WsStatus::Failed => String::new(),
        };
        self.write(time, status_kind(status), payload.as_bytes())
    }

    fn write(&mut self, time: NanoTime, kind: u8, payload: &[u8]) -> Result<(), ReplayError> {
        let len = u32::try_from(payload.len())
            .ok()
            .filter(|len| *len <= MAX_PAYLOAD)
            .ok_or(ReplayError::FrameTooLong {
                len: payload.len(),
                max: MAX_PAYLOAD,
            })?;
        let mut head = [0u8; RECORD_HEADER];
        head[0..8].copy_from_slice(&u64::from(time).to_le_bytes());
        head[8] = kind;
        head[9..13].copy_from_slice(&len.to_le_bytes());
        self.inner
            .write_all(&head)
            .and_then(|()| self.inner.write_all(payload))
            .map_err(|e| ReplayError::io("writing a record", e))
    }

    /// Flush the underlying writer and hand it back.
    ///
    /// # Errors
    ///
    /// If the flush fails.
    pub fn finish(mut self) -> Result<W, ReplayError> {
        self.inner
            .flush()
            .map_err(|e| ReplayError::io("flushing a recording segment", e))?;
        Ok(self.inner)
    }
}

const STREAM_HEADER: usize = 10;
const RECORD_HEADER: usize = 13;

/// How far a fill got, and why it stopped.
enum Fill {
    /// The buffer was filled.
    Full,
    /// The stream ended cleanly after this many bytes.
    End(usize),
    /// The zstd stream itself ends mid-frame after this many bytes: a recorder
    /// killed while writing. Distinct from [`Fill::End`] so a tear landing
    /// exactly on a record boundary is still a tear.
    Torn(usize),
}

/// Reads records back. See the module docs on versions and on truncation.
#[derive(Debug)]
pub struct FrameReader<R: Read> {
    inner: R,
    version: FormatVersion,
}

impl<R: Read> FrameReader<R> {
    /// Open a stream, validate its header and resolve its version.
    ///
    /// A stream that ends inside the header is
    /// [`Truncated`](ReplayError::Truncated), not malformed: a segment file is
    /// created before zstd writes anything into it, so a kill just after an hour
    /// turns leaves exactly that. It has lost no records.
    ///
    /// # Errors
    ///
    /// If the stream is too short, is not a recording, or is a version outside
    /// [`SUPPORTED_VERSIONS`].
    pub fn new(mut inner: R) -> Result<Self, ReplayError> {
        let mut head = [0u8; STREAM_HEADER];
        if let Fill::End(read) | Fill::Torn(read) = read_full(&mut inner, &mut head)? {
            return Err(ReplayError::Truncated {
                at: format!("{read} bytes into its {STREAM_HEADER}-byte header"),
            });
        }
        let [magic @ .., v0, v1] = head;
        if &magic != MAGIC {
            return Err(ReplayError::NotARecording { magic });
        }
        let found = u16::from_le_bytes([v0, v1]);
        let version =
            FormatVersion::from_u16(found).ok_or_else(|| unsupported(u64::from(found)))?;
        Ok(Self { inner, version })
    }

    /// Which version of the format this stream is in.
    pub fn version(&self) -> FormatVersion {
        self.version
    }

    /// The next record, or `None` at a clean end.
    ///
    /// # Errors
    ///
    /// If the stream ends part-way through a record
    /// ([`Truncated`](ReplayError::Truncated)), or if a record does not decode.
    pub fn read(&mut self) -> Result<Option<Record>, ReplayError> {
        match self.version {
            FormatVersion::V1 => self.read_v1(),
        }
    }

    fn read_v1(&mut self) -> Result<Option<Record>, ReplayError> {
        let mut head = [0u8; RECORD_HEADER];
        match read_full(&mut self.inner, &mut head)? {
            Fill::Full => {}
            Fill::End(0) => return Ok(None),
            // Every record is intact, but the file was still being written.
            Fill::Torn(0) => {
                return Err(ReplayError::Truncated {
                    at: "at a record boundary".to_string(),
                });
            }
            Fill::End(partial) | Fill::Torn(partial) => {
                return Err(ReplayError::Truncated {
                    at: format!("{partial} bytes into a {RECORD_HEADER}-byte record header"),
                });
            }
        }
        let [t0, t1, t2, t3, t4, t5, t6, t7, kind, l0, l1, l2, l3] = head;
        let time = NanoTime::new(u64::from_le_bytes([t0, t1, t2, t3, t4, t5, t6, t7]));
        // Checked before the payload, so an unknown kind is named rather than
        // allocated for.
        if kind > KIND_DISCONNECTED {
            return Err(ReplayError::UnknownRecordKind { byte: kind });
        }
        let len = u32::from_le_bytes([l0, l1, l2, l3]);
        if len > MAX_PAYLOAD {
            return Err(ReplayError::PayloadTooLong {
                len,
                max: MAX_PAYLOAD,
            });
        }
        let mut payload = vec![0u8; len as usize];
        if let Fill::End(read) | Fill::Torn(read) = read_full(&mut self.inner, &mut payload)? {
            return Err(ReplayError::Truncated {
                at: format!("{read} bytes into a {len}-byte payload"),
            });
        }
        decode(time, kind, payload).map(Some)
    }
}

/// Fill `buf`, saying how far it got and why it stopped.
///
/// `Read::read_exact` cannot tell "nothing left" from "half a record left".
/// Nor would folding every error into "truncated" do: a zstd stream that ends
/// mid-frame reports [`ErrorKind::UnexpectedEof`], which is a killed recorder,
/// while a block that fails to decode or fails its checksum reports something
/// else, and that is bit rot.
fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<Fill, ReplayError> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Ok(Fill::End(filled)),
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(Fill::Torn(filled)),
            Err(e) => return Err(ReplayError::io("decoding a recording segment", e)),
        }
    }
    Ok(Fill::Full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use WsDirection::{Inbound, Outbound};

    fn frame(nanos: u64, direction: WsDirection, message: impl Into<WsMessage>) -> Record {
        Record::Frame(Frame::new(NanoTime::new(nanos), direction, message))
    }

    fn status(nanos: u64, status: WsStatus) -> Record {
        Record::Status {
            time: NanoTime::new(nanos),
            status,
        }
    }

    fn encode(records: &[Record]) -> Vec<u8> {
        let mut writer = FrameWriter::new(Vec::new()).expect("header");
        for record in records {
            match record {
                Record::Frame(f) => writer.write_frame(f.time, f.direction, &f.message),
                Record::Status { time, status } => writer.write_status(*time, *status),
            }
            .expect("write");
        }
        writer.finish().expect("finish")
    }

    fn round_trip(records: &[Record]) -> Vec<Record> {
        let bytes = encode(records);
        let mut reader = FrameReader::new(bytes.as_slice()).expect("header");
        std::iter::from_fn(|| reader.read().expect("read")).collect()
    }

    /// Every shape a record has, including the ones a text format would mangle.
    #[test]
    fn records_come_back_exactly_as_they_went_in() {
        let records = vec![
            status(1, WsStatus::Connected),
            frame(2, Inbound, r#"{"seq":1,"px":"101.5"}"#),
            frame(2, Outbound, r#"{"op":"subscribe"}"#),
            frame(3, Inbound, "{\n  \"a\": 1\n}"),
            frame(4, Inbound, r#"{"note":"é ✓"}"#),
            frame(5, Inbound, vec![0u8, 0xff, 0x0a]),
            frame(6, Outbound, vec![1u8, 2]),
            status(7, WsStatus::Reconnecting { attempt: 1 }),
            status(8, WsStatus::Reconnecting { attempt: 97 }),
            status(9, WsStatus::Failed),
            status(10, WsStatus::Disconnected),
            frame(u64::MAX, Inbound, ""),
        ];
        assert_eq!(round_trip(&records), records);
        assert_eq!(round_trip(&[]), []);
    }

    #[test]
    fn something_that_is_not_a_recording_is_refused() {
        let err = FrameReader::new(b"NOTAREC\0\x01\x00".as_slice()).expect_err("refused");
        assert!(matches!(err, ReplayError::NotARecording { .. }), "{err:#?}");
    }

    #[test]
    fn every_supported_version_resolves_and_nothing_else_does() {
        for version in SUPPORTED_VERSIONS {
            let resolved = FormatVersion::from_u16(version).expect("supported");
            assert_eq!(resolved.as_u16(), version);
        }
        assert_eq!(FormatVersion::from_u16(0), None);
        assert_eq!(FormatVersion::from_u16(VERSION + 1), None);
    }

    #[test]
    fn an_unknown_version_is_refused_rather_than_guessed_at() {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&(VERSION + 1).to_le_bytes());
        let err = FrameReader::new(bytes.as_slice()).expect_err("refused");
        assert_eq!(
            err.to_string(),
            "recording is format version 2, this build reads 1..=1"
        );
    }

    /// The on-disk contract, byte for byte: a recording taken today has to read
    /// back in five years, whatever the enums have done since.
    #[test]
    fn the_kind_bytes_are_pinned() {
        let text = WsMessage::from("ab");
        let binary = WsMessage::from(b"ab".to_vec());
        for (kind, payload, record) in [
            (0u8, "ab", frame(7, Inbound, text.clone())),
            (1, "ab", frame(7, Outbound, text)),
            (2, "", status(7, WsStatus::Connected)),
            (3, "12", status(7, WsStatus::Reconnecting { attempt: 12 })),
            (4, "ab", frame(7, Inbound, binary.clone())),
            (5, "ab", frame(7, Outbound, binary)),
            (6, "", status(7, WsStatus::Failed)),
            (7, "", status(7, WsStatus::Disconnected)),
        ] {
            let mut raw = b"WFWSREC\0\x01\x00".to_vec();
            raw.extend_from_slice(&7u64.to_le_bytes());
            raw.push(kind);
            raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            raw.extend_from_slice(payload.as_bytes());
            assert_eq!(encode(std::slice::from_ref(&record)), raw, "kind {kind}");
            let mut reader = FrameReader::new(raw.as_slice()).expect("header");
            assert_eq!(reader.version(), FormatVersion::V1);
            assert_eq!(reader.read().expect("read"), Some(record), "kind {kind}");
            assert_eq!(reader.read().expect("clean end"), None);
        }
    }

    /// A header naming `kind` and `len`, and nothing after it.
    fn read_header(kind: u8, len: u32) -> ReplayError {
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&VERSION.to_le_bytes());
        raw.extend_from_slice(&1u64.to_le_bytes());
        raw.push(kind);
        raw.extend_from_slice(&len.to_le_bytes());
        FrameReader::new(raw.as_slice())
            .and_then(|mut reader| reader.read())
            .expect_err("refused")
    }

    #[test]
    fn an_unknown_kind_or_an_absurd_length_is_refused() {
        assert!(matches!(
            read_header(8, 2),
            ReplayError::UnknownRecordKind { byte: 8 }
        ));
        assert!(matches!(
            read_header(KIND_INBOUND_TEXT, MAX_PAYLOAD + 1),
            ReplayError::PayloadTooLong { .. }
        ));
    }

    #[test]
    fn a_torn_record_says_where_it_was_torn() {
        let bytes = encode(&[frame(1, Inbound, "a-long-enough-payload")]);
        for (cut, expected) in [(30, "record header"), (5, "payload")] {
            let torn = &bytes[..bytes.len() - cut];
            let err = FrameReader::new(torn)
                .and_then(|mut reader| reader.read())
                .expect_err("truncated");
            assert!(err.is_truncation(), "{err:#?}");
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    /// A stream cut at every byte reads as a clean end or a tear, never as
    /// damage: a killed recorder must not look like bit rot, wherever the kill
    /// landed.
    #[test]
    fn a_stream_cut_at_every_byte_is_a_clean_end_or_a_tear_never_damage() {
        let whole = encode(&[
            frame(1, Inbound, "{}"),
            frame(2, Inbound, "a-long-enough-payload"),
            frame(3, Inbound, r#"{"x":1}"#),
            status(4, WsStatus::Connected),
        ]);
        for cut in 0..whole.len() {
            let mut reader = match FrameReader::new(&whole[..cut]) {
                Ok(reader) => {
                    assert!(
                        cut >= STREAM_HEADER,
                        "a header cannot open short of itself: {cut}"
                    );
                    reader
                }
                Err(ReplayError::Truncated { .. }) => {
                    assert!(
                        cut < STREAM_HEADER,
                        "only a cut header is torn at open: {cut}"
                    );
                    continue;
                }
                Err(other) => panic!("cut at {cut}: {other:#?}"),
            };
            loop {
                match reader.read() {
                    Ok(Some(_)) => {}
                    Ok(None) | Err(ReplayError::Truncated { .. }) => break,
                    Err(other) => panic!("cut at {cut}: {other:#?}"),
                }
            }
        }
    }
}
