//! The recording half: a [`WsTap`] that writes what it is shown.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result};
use wingfoil::NanoTime;

use super::codec::{DEFAULT_LEVEL, FrameWriter};
use super::error::ReplayError;
use super::lock::DirLock;
use super::manifest::Manifest;
use super::segments::{Recording, SegmentWriter, compress, hour_of, segment_name};
use crate::adapters::ws::{WsDirection, WsMessage, WsStatus, WsTap, WsTapEvent};

/// How much engine time may pass between flushes of the open segment: the bound
/// on what a hard kill costs.
///
/// A *time* because zstd's own block boundary is ~128 KiB, which on a quiet
/// connection is minutes of frames sitting in a buffer.
///
/// It also bounds what bit rot costs. A flush ends the zstd frame, whose
/// checksum is verified where it ends, so a rotted byte fails within a flush of
/// where it sits.
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// The segment currently open for writing.
struct Segment {
    hour: u64,
    path: PathBuf,
    /// `None` only while a flush is between one zstd frame and the next.
    writer: Option<SegmentWriter>,
    /// Engine time of the last flush.
    flushed_at: NanoTime,
}

#[derive(Default)]
struct Inner {
    open: Option<Segment>,
    /// The first and last hour this recorder has opened a segment for.
    hours: Option<(u64, u64)>,
    frames: u64,
    payload_bytes: u64,
}

/// Writes a [`ws_connect_tapped`](crate::adapters::ws::ws_connect_tapped)
/// session to a directory, for [`Replay`](super::Replay) to play back.
///
/// [`tap`](Self::tap) is the way in. The handle is cheap to clone and all clones
/// are one recorder, so keep one to [`close`](Self::close) after the run.
///
/// ```no_run
/// use wingfoil::adapters::ws::record::{Manifest, Recorder};
/// use wingfoil::adapters::ws::{WsConfig, WsRedaction, ws_connect_tapped};
/// use wingfoil::prelude::*;
///
/// # fn main() -> anyhow::Result<()> {
/// let config = WsConfig::new("wss://feed.example/stream");
/// let recorder = Recorder::new("recordings/today")?.describing(Manifest::new(&config.url))?;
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
///
/// # What it costs the graph
///
/// It runs in the cycle that carries the frame: compressing it, writing to the
/// page cache, and once an hour an `fsync` of the finished segment. No frame is
/// synced on its own, so a hard kill loses up to
/// [`flushing_every`](Self::flushing_every) of engine time and leaves a segment
/// that ends mid-record, which a replay reads up to. An error (a full disk)
/// aborts the run, as any tap's does.
///
/// # Segments have to join up
///
/// A replay refuses a recording with an hour missing (the
/// [hole rule](mod@super::segments#the-hole-rule)). That would be found out long
/// after anything could be done about it, so the recorder applies it first: a
/// record that does not continue the segments already in the directory, by
/// falling in the last one's hour or the next, fails with
/// [`ReplayError::NotContiguous`]. An hour that passes *while it is recording*
/// with nothing to record is not a hole: it is written down, as an empty
/// segment.
///
/// [`admits`](Self::admits) asks the question before connecting, and
/// [`Captures`](super::Captures) answers it by starting a new directory.
///
/// # Credentials
///
/// It writes what reaches it, and knows nothing about any protocol. A recording
/// is a file that gets copied around, so anything secret in a frame must be taken
/// out by a [`WsTap::redact`] on top of [`tap`](Self::tap), as above.
#[derive(Clone)]
pub struct Recorder {
    shared: Rc<Shared>,
}

struct Shared {
    recording: Recording,
    level: i32,
    flush_every: Cell<Duration>,
    /// As it stood before this session, so that counts are added once.
    manifest: RefCell<Option<Manifest>>,
    inner: RefCell<Inner>,
    // Last, so it is released only once the segment is closed.
    _lock: DirLock,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("dir", &self.dir())
            .field("frames", &self.frames())
            .finish_non_exhaustive()
    }
}

impl Recorder {
    /// A recorder writing into `dir`, at the default compression level.
    ///
    /// The directory is created now rather than on the first frame, so a path
    /// that cannot be written is found out before anything connects.
    ///
    /// # Errors
    ///
    /// If the directory cannot be created, or another recorder holds it
    /// ([`ReplayError::Locked`]).
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, ReplayError> {
        Self::with_level(dir, DEFAULT_LEVEL)
    }

    /// As [`new`](Self::new), at an explicit zstd level. See [`DEFAULT_LEVEL`]
    /// for why the default is low.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn with_level(dir: impl Into<PathBuf>, level: i32) -> Result<Self, ReplayError> {
        let recording = Recording::new(dir);
        std::fs::create_dir_all(recording.dir()).map_err(|e| {
            ReplayError::io(
                format!("creating the recording at {}", recording.dir().display()),
                e,
            )
        })?;
        let lock = DirLock::take(recording.dir())?;
        Ok(Self {
            shared: Rc::new(Shared {
                recording,
                level,
                flush_every: Cell::new(DEFAULT_FLUSH_INTERVAL),
                manifest: RefCell::new(None),
                inner: RefCell::new(Inner::default()),
                _lock: lock,
            }),
        })
    }

    /// Flush the open segment whenever this much *engine* time has passed since
    /// the last flush. See [`DEFAULT_FLUSH_INTERVAL`].
    ///
    /// Checked as records arrive, so on a connection that goes quiet the last
    /// few wait for the next one.
    #[must_use]
    pub fn flushing_every(self, flush_every: Duration) -> Self {
        self.shared.flush_every.set(flush_every);
        self
    }

    /// Write `manifest` beside the segments, and keep its counts up to date.
    ///
    /// Without one a recording still replays; it just cannot say where it came
    /// from.
    ///
    /// # Errors
    ///
    /// [`ReplayError::ManifestDisagrees`] if the directory already holds a
    /// recording this does not describe, or an I/O error.
    pub fn describing(self, manifest: Manifest) -> Result<Self, ReplayError> {
        self.describe(manifest)?;
        Ok(self)
    }

    pub(super) fn describe(&self, manifest: Manifest) -> Result<(), ReplayError> {
        let joined = manifest.join(self.dir())?;
        *self.shared.manifest.borrow_mut() = Some(joined);
        Ok(())
    }

    pub(super) fn is_described(&self) -> bool {
        self.shared.manifest.borrow().is_some()
    }

    /// The tap to give
    /// [`ws_connect_tapped`](crate::adapters::ws::ws_connect_tapped). Put a
    /// [`WsTap::redact`] on it if the protocol carries secrets in its frames.
    pub fn tap(&self) -> WsTap {
        let recorder = self.clone();
        WsTap::new(move |time, event| match event {
            WsTapEvent::Message(direction, message) => recorder.frame(time, direction, message),
            WsTapEvent::Status(status) => recorder.status(time, status),
        })
    }

    /// Record one frame. [`tap`](Self::tap) calls this; calling it directly is
    /// how a test writes a recording without a socket.
    ///
    /// `time` must not go backwards from one call to the next.
    ///
    /// # Errors
    ///
    /// If the frame's hour does not continue the directory, or cannot be
    /// written. The message says whether this frame reached the segment.
    pub fn frame(&self, time: NanoTime, direction: WsDirection, message: &WsMessage) -> Result<()> {
        self.append(time, Written::Frame(direction, message))
    }

    /// Record one connection transition, as [`frame`](Self::frame).
    ///
    /// # Errors
    ///
    /// As [`frame`](Self::frame).
    pub fn status(&self, time: NanoTime, status: WsStatus) -> Result<()> {
        self.append(time, Written::Status(status))
    }

    /// Where the recording is being written.
    pub fn dir(&self) -> &Path {
        self.shared.recording.dir()
    }

    /// How many frames this recorder has written, in both directions.
    pub fn frames(&self) -> u64 {
        self.shared.inner.borrow().frames
    }

    /// How many bytes they were, uncompressed.
    pub fn payload_bytes(&self) -> u64 {
        self.shared.inner.borrow().payload_bytes
    }

    /// Finish the open segment and sync it to disk, and bring the manifest up to
    /// date.
    ///
    /// Dropping the last clone does this too, but can only log a failure, and
    /// the graph's tap holds a clone. So call it once the run is over.
    ///
    /// # Errors
    ///
    /// If the segment cannot be flushed, closed or synced, in which case its
    /// tail may not be readable.
    pub fn close(&self) -> Result<()> {
        self.shared.close()
    }

    /// Whether a record at `at` would continue the directory: the check the
    /// first record makes anyway, asked early.
    ///
    /// # Errors
    ///
    /// [`ReplayError::NotContiguous`] if it would not, or an I/O error.
    pub fn admits(&self, at: NanoTime) -> Result<(), ReplayError> {
        self.shared.continues(hour_of(at))
    }

    /// Append one record, moving to the next segment first if it belongs to a
    /// later hour. The only way to disk.
    fn append(&self, time: NanoTime, written: Written<'_>) -> Result<()> {
        let shared = &*self.shared;
        let what = written.what();
        let hour = hour_of(time);
        let mut inner = shared.inner.borrow_mut();

        // Forwards only. Engine time never goes backwards, and if it somehow did,
        // a segment holding one early record is better than two for one hour in
        // the wrong order.
        let leaving = inner
            .open
            .as_ref()
            .map(|open| open.hour)
            .filter(|open| *open < hour);
        // The old segment is closed *before* the next is opened: a kill between
        // the two leaves a finished hour, which it was, rather than a torn one.
        // If closing fails, that is reported after this record is written.
        let closed = match leaving {
            Some(left) => inner
                .open
                .take()
                .map_or(Ok(()), finish)
                .and_then(|()| shared.quiet_hours(left + 1..hour)),
            None => Ok(()),
        };
        if let Err(err) = &closed {
            log::error!("ws recorder: closing the previous segment failed: {err:#}");
        }

        if inner.open.is_none() {
            let segment = shared
                .open_segment(hour, time)
                .with_context(|| format!("the {what} at {time} was not recorded"))?;
            inner.open = Some(segment);
            inner.hours = Some((inner.hours.map_or(hour, |(first, _)| first), hour));
            // The hours just closed are accounted for now rather than when the
            // recording ends. It is only metadata, so it does not stop the run.
            if leaving.is_some()
                && let Err(err) = shared.count(&inner)
            {
                log::warn!("ws recorder: updating the manifest failed: {err}");
            }
        }

        let Inner {
            open: Some(segment),
            frames,
            payload_bytes,
            ..
        } = &mut *inner
        else {
            unreachable!("invariant: a segment was opened above");
        };
        let writer = segment
            .writer
            .as_mut()
            .with_context(|| format!("{} failed to flush earlier", segment.path.display()))?;
        written
            .write(writer, time)
            .with_context(|| format!("writing to {}", segment.path.display()))
            .with_context(|| format!("the {what} at {time} was not recorded"))?;
        if let Written::Frame(_, message) = written {
            *frames += 1;
            *payload_bytes += message.as_bytes().len() as u64;
        }

        let since_flush = u64::from(time).saturating_sub(u64::from(segment.flushed_at));
        if u128::from(since_flush) >= shared.flush_every.get().as_nanos() {
            segment.flushed_at = time;
            next_zstd_frame(segment, shared.level)
                .with_context(|| format!("the {what} at {time} was recorded before this failed"))?;
        }

        // Last, so a failure here cannot cost the record above.
        closed.with_context(|| format!("the {what} at {time} was recorded after this failed"))
    }
}

impl Shared {
    fn close(&self) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        let Some(segment) = inner.open.take() else {
            return Ok(());
        };
        finish(segment)?;
        self.count(&inner)?;
        Ok(())
    }

    /// The contiguity check: `hour` must be the one the directory already ends
    /// in, or the one after.
    fn continues(&self, hour: u64) -> Result<(), ReplayError> {
        if let Some(last) = self.recording.segment_files()?.last()
            && hour != last.hour
            && hour != last.hour + 1
        {
            return Err(ReplayError::NotContiguous {
                dir: self.recording.dir().to_path_buf(),
                last: segment_name(last.hour, last.seq),
                opening: segment_name(hour, 0),
            });
        }
        Ok(())
    }

    fn open_segment(&self, hour: u64, time: NanoTime) -> Result<Segment, ReplayError> {
        self.continues(hour)?;
        let (path, writer) = self.recording.create(hour, self.level)?;
        log::info!("ws recorder: opened {}", path.display());
        Ok(Segment {
            hour,
            path,
            writer: Some(writer),
            flushed_at: time,
        })
    }

    /// Write an empty segment for each hour that passed with nothing to record.
    /// The recorder was running throughout, so this is a fact about the
    /// connection and not a hole in the recording.
    fn quiet_hours(&self, hours: std::ops::Range<u64>) -> Result<()> {
        for hour in hours {
            let (path, writer) = self.recording.create(hour, self.level)?;
            finish(Segment {
                hour,
                path,
                writer: Some(writer),
                flushed_at: NanoTime::ZERO,
            })?;
        }
        Ok(())
    }

    /// Bring the manifest's counts up to date, if there is one.
    fn count(&self, inner: &Inner) -> Result<(), ReplayError> {
        match &*self.manifest.borrow() {
            Some(manifest) => manifest
                .counting(inner.frames, inner.hours)
                .store(self.recording.dir()),
            None => Ok(()),
        }
    }
}

impl Drop for Shared {
    /// Best effort: a tidy shutdown should not leave a truncated segment.
    fn drop(&mut self) {
        if let Err(err) = self.close() {
            log::error!("ws recorder: closing the last segment failed: {err:#}");
        }
    }
}

/// Flush by ending the open zstd frame, checksum and all, and starting the next
/// on the same file. The record stream runs on across the two.
fn next_zstd_frame(segment: &mut Segment, level: i32) -> Result<()> {
    let Some(writer) = segment.writer.take() else {
        return Ok(());
    };
    let flush = || format!("flushing segment {}", segment.path.display());
    let encoder = writer.finish().with_context(flush)?;
    let mut buffered = encoder.finish().with_context(flush)?;
    buffered.flush().with_context(flush)?;
    let encoder = compress(buffered, level, &segment.path)?;
    segment.writer = Some(FrameWriter::resume(encoder));
    Ok(())
}

/// Close one segment: end the zstd stream, empty the file buffer under it, and
/// sync. Each layer has to be finished in turn or the last block never reaches
/// the disk.
fn finish(segment: Segment) -> Result<()> {
    let Segment { path, writer, .. } = segment;
    let Some(writer) = writer else {
        return Ok(());
    };
    let closing = || format!("closing segment {}", path.display());
    let encoder = writer.finish().with_context(closing)?;
    let buffered = encoder.finish().with_context(closing)?;
    let file = buffered
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)
        .with_context(closing)?;
    file.sync_all().with_context(closing)?;
    log::info!("ws recorder: closed {}", path.display());
    Ok(())
}

/// One record on its way to disk, borrowed all the way: this runs in every cycle
/// that carries a frame.
enum Written<'a> {
    Frame(WsDirection, &'a WsMessage),
    Status(WsStatus),
}

impl Written<'_> {
    fn write(&self, writer: &mut SegmentWriter, time: NanoTime) -> Result<(), ReplayError> {
        match self {
            Written::Frame(direction, message) => writer.write_frame(time, *direction, message),
            Written::Status(status) => writer.write_status(time, *status),
        }
    }

    /// What to call it in an error message, never its contents.
    fn what(&self) -> &'static str {
        match self {
            Written::Frame(..) => "frame",
            Written::Status(_) => "status transition",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::frame::{Frame, Record};
    use super::super::segments::MAX_SEQUENCE;
    use super::super::testing::TempDir;
    use super::*;
    use WsDirection::{Inbound, Outbound};

    /// 2026-01-01T12:00:00Z.
    const HOUR_12: u64 = 1_767_268_800 * SECOND;
    const ONE_HOUR: u64 = 3_600 * SECOND;
    const SECOND: u64 = 1_000_000_000;

    fn at(offset: u64) -> NanoTime {
        NanoTime::new(HOUR_12 + offset)
    }

    fn name(offset: u64) -> String {
        segment_name(hour_of(at(offset)), 0)
    }

    fn put(recorder: &Recorder, offset: u64) -> Result<()> {
        recorder.frame(at(offset), Inbound, &r#"{"seq":1}"#.into())
    }

    fn segments(dir: &Path) -> Vec<String> {
        Recording::new(dir)
            .segment_files()
            .expect("listing")
            .iter()
            .map(|s| {
                let name = s.path.file_name().expect("named");
                name.to_string_lossy().into_owned()
            })
            .collect()
    }

    fn read_back(dir: &Path) -> Vec<Record> {
        let mut out = Vec::new();
        for segment in Recording::new(dir).segment_files().expect("listing") {
            let mut reader = Recording::open(&segment.path).expect("opening");
            while let Some(record) = reader.read().expect("reading") {
                out.push(record);
            }
        }
        out
    }

    /// How many records a segment yields before it stops, tear or not.
    fn readable(path: &Path) -> usize {
        let Ok(mut reader) = Recording::open(path) else {
            return 0;
        };
        std::iter::from_fn(|| reader.read().ok().flatten()).count()
    }

    #[test]
    fn one_recorder_holds_a_directory() {
        let dir = TempDir::new("recorder-lock");
        let first = Recorder::new(dir.path()).expect("recorder");
        assert!(dir.path().is_dir(), "created before any frame arrives");
        let refused = Recorder::new(dir.path()).expect_err("a second is refused");
        assert!(
            matches!(refused, ReplayError::Locked { .. }),
            "{refused:#?}"
        );
        drop(first);
        Recorder::new(dir.path()).expect("free once the first is gone");
    }

    /// Everything the tap can report, in the order it did, same-instant records
    /// included.
    #[test]
    fn what_the_tap_is_shown_reads_back_record_for_record() {
        let dir = TempDir::new("recorder-round-trip");
        let records = vec![
            Record::Status {
                time: at(0),
                status: WsStatus::Connected,
            },
            Record::Frame(Frame::new(at(1), Outbound, r#"{"op":"subscribe"}"#)),
            Record::Frame(Frame::new(at(1), Inbound, r#"{"seq":1,"px":"101.5"}"#)),
            Record::Frame(Frame::new(at(1), Outbound, vec![0u8, 255])),
            Record::Frame(Frame::new(at(2), Inbound, vec![1u8])),
            Record::Status {
                time: at(3),
                status: WsStatus::Reconnecting { attempt: 2 },
            },
        ];

        let recorder = Recorder::new(dir.path()).expect("recorder");
        let mut tap = recorder.tap();
        for record in &records {
            let event = match record {
                Record::Frame(f) => WsTapEvent::Message(f.direction, &f.message),
                Record::Status { status, .. } => WsTapEvent::Status(*status),
            };
            tap.event(record.time(), event).expect("record");
        }
        assert_eq!(recorder.frames(), 4, "transitions are not frames");
        assert_eq!(recorder.payload_bytes(), 18 + 22 + 2 + 1);
        recorder.close().expect("close");
        assert_eq!(read_back(dir.path()), records);
    }

    #[test]
    fn crossing_an_hour_opens_a_new_segment() {
        let dir = TempDir::new("recorder-rotate");
        let recorder = Recorder::new(dir.path())
            .and_then(|r| r.describing(Manifest::new("ws://feed.example")))
            .expect("recorder");
        for offset in [0, ONE_HOUR - 1, ONE_HOUR, 2 * ONE_HOUR] {
            put(&recorder, offset).expect("record");
        }
        let manifest = Manifest::read(dir.path()).expect("read").expect("present");
        assert_eq!(manifest.frames, 3, "as of the last hour turn");

        recorder.close().expect("close");
        assert_eq!(
            segments(dir.path()),
            [name(0), name(ONE_HOUR), name(2 * ONE_HOUR)]
        );
        assert_eq!(read_back(dir.path()).len(), 4, "every frame survives");
        let manifest = Manifest::read(dir.path()).expect("read").expect("present");
        assert_eq!(manifest.frames, 4);
        assert_eq!(manifest.first_hour.as_deref(), Some("20260101T12"));
        assert_eq!(manifest.last_hour.as_deref(), Some("20260101T14"));
    }

    #[test]
    fn dropping_the_last_handle_closes_the_segment() {
        let dir = TempDir::new("recorder-drop-closes");
        let recorder = Recorder::new(dir.path()).expect("recorder");
        let tap = recorder.tap();
        put(&recorder, 0).expect("record");
        drop(recorder);
        assert_eq!(
            readable(&dir.path().join(name(0))),
            0,
            "the tap is still recording"
        );
        drop(tap);
        assert_eq!(read_back(dir.path()).len(), 1);
    }

    /// The frames are tiny on purpose: they would not fill a zstd block this side
    /// of the hour, so without a cadence a kill loses all of them.
    #[test]
    fn a_flush_cadence_bounds_what_a_kill_costs() {
        for (cadence, at_least, at_most) in [(1, 9, 10), (3_600, 0, 0)] {
            let dir = TempDir::new("recorder-flush-cadence");
            let recorder = Recorder::new(dir.path())
                .expect("recorder")
                .flushing_every(Duration::from_secs(cadence));
            for i in 0..10 {
                put(&recorder, i * SECOND).expect("record");
            }
            // No close: this *is* the kill.
            let read = readable(&dir.path().join(name(0)));
            assert!((at_least..=at_most).contains(&read), "{cadence}s: {read}");
        }
    }

    /// The rotted byte is in a checksum, so this is damage only the checksum
    /// catches; and it is caught where that zstd frame ends.
    #[test]
    fn bit_rot_fails_within_a_flush_of_where_it_sits() {
        let dir = TempDir::new("recorder-rot");
        let path = dir.path().join(name(0));
        let recorder = Recorder::new(dir.path())
            .expect("recorder")
            .flushing_every(Duration::from_secs(1));
        for i in 0..10 {
            put(&recorder, i * SECOND).expect("record");
        }
        recorder.close().expect("close");
        assert_eq!(readable(&path), 10, "intact, it reads through");

        let mut bytes = std::fs::read(&path).expect("read");
        let magic = [0x28, 0xB5, 0x2F, 0xFD];
        let second = (1..bytes.len() - 4)
            .find(|&i| bytes[i..i + 4] == magic)
            .expect("a second zstd frame: one per flush");
        bytes[second - 1] ^= 0x01;
        std::fs::write(&path, &bytes).expect("rot");

        let mut reader = Recording::open(&path).expect("the header is intact");
        let mut read = 0;
        let err = loop {
            match reader.read() {
                Ok(Some(_)) => read += 1,
                Ok(None) => panic!("the rot was not noticed"),
                Err(err) => break err,
            }
        };
        assert!(!err.is_truncation(), "damage, not a tear: {err:#?}");
        assert!((1..10).contains(&read), "{read}");
    }

    #[test]
    fn a_segment_that_cannot_be_opened_says_the_frame_was_lost() {
        let dir = TempDir::new("recorder-rotation-fails");
        let recorder = Recorder::new(dir.path()).expect("recorder");
        put(&recorder, 0).expect("record");
        // Every sequence of the next hour taken.
        for seq in 0..MAX_SEQUENCE {
            let name = segment_name(hour_of(at(ONE_HOUR)), seq);
            std::fs::write(dir.path().join(name), []).expect("occupied");
        }
        let err = put(&recorder, ONE_HOUR).expect_err("nowhere to write it");
        assert!(format!("{err:#}").contains("was not recorded"), "{err:#}");
        assert_eq!(
            readable(&dir.path().join(name(0))),
            1,
            "and the segment before it was closed on the way past"
        );
    }

    #[test]
    fn a_session_that_would_leave_a_hole_is_refused() {
        let dir = TempDir::new("recorder-stale-directory");
        let first = Recorder::new(dir.path()).expect("recorder");
        put(&first, 0).expect("record");
        drop(first);

        let second = Recorder::new(dir.path()).expect("recorder");
        second.admits(at(ONE_HOUR)).expect("the next hour");
        second.admits(at(2 * ONE_HOUR)).expect_err("a hole");
        let err = put(&second, 2 * ONE_HOUR).expect_err("refused");
        let refusal = err.downcast_ref::<ReplayError>().expect("typed");
        assert!(refusal.wants_a_new_directory(), "{refusal:#?}");
        assert!(refusal.to_string().contains(&name(2 * ONE_HOUR)));
    }

    /// The recorder was there for the quiet hours, so they are not a hole.
    #[test]
    fn an_hour_with_nothing_in_it_is_recorded_as_one() {
        let dir = TempDir::new("recorder-quiet-hours");
        let recorder = Recorder::new(dir.path()).expect("recorder");
        put(&recorder, 0).expect("record");
        put(&recorder, 3 * ONE_HOUR).expect("record");
        recorder.close().expect("close");
        assert_eq!(
            segments(dir.path()),
            [0, 1, 2, 3].map(|hour| name(hour * ONE_HOUR))
        );
        assert_eq!(read_back(dir.path()).len(), 2);
    }

    #[test]
    fn a_restart_continues_the_directory() {
        let dir = TempDir::new("recorder-restart");
        let first = Recorder::new(dir.path()).expect("recorder");
        put(&first, 0).expect("record");
        drop(first);
        let second = Recorder::new(dir.path()).expect("recorder");
        put(&second, 60).expect("the same hour again");
        put(&second, ONE_HOUR).expect("and the one after it");
        drop(second);
        assert_eq!(segments(dir.path()).len(), 3);
        assert_eq!(read_back(dir.path()).len(), 3);
    }
}
