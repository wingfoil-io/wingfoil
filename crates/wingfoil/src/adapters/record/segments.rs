//! The directory a recording is: how segments are named, listed, and planned
//! into a replay.
//!
//! What goes *inside* a segment is [`codec`](mod@super::codec). This module owns
//! the naming grammar and the policy that reads it. They live together because
//! what a torn segment means is a question about the names of the segments
//! around it.
//!
//! # Segments
//!
//! One file per UTC hour of *engine* time, named for the hour it opens
//! (`20260101T12.wfrec.zst`). The hour a frame belongs to therefore does not
//! depend on when the process happened to start, and a directory can be ordered
//! without opening anything: [`Recording::segment_files`] parses each name into
//! `(hour, sequence)` and sorts on that. A name it cannot parse is not a segment
//! and is skipped.
//!
//! A recorder restarted inside an hour it already has a file for cannot append:
//! that file may be a torn zstd stream, and anything concatenated behind a tear
//! would never be reached. It opens the next sequence in the hour instead
//! (`20260101T12.001.wfrec.zst`). That name sorts *before* the plain one
//! lexically and after it in time, which is why ordering is by parsed name.
//!
//! # The hole rule
//!
//! A live recording ends when its process dies, so these shapes are the ordinary
//! residue of one, and none of them fails a replay:
//!
//! - **A torn last segment.** The zstd frames already flushed are intact, the
//!   one being written is not. Read up to the tear.
//! - **A zero-length last segment.** A kill in the moments after an hour turned:
//!   the file is created before zstd writes into it. Treated the same way.
//! - **A torn segment immediately followed by a higher sequence of the same
//!   hour, or by the next hour.** The recorder crashed and came back. What is
//!   missing is the outage between the two files, bounded by the two names, so
//!   the replay logs a warning naming it and carries on.
//!
//! The shapes that are **not** tolerated all fail the run:
//!
//! - **An hour with no segment at all**, between the first segment and the last:
//!   a hole. A recorder down from 12:59 to 14:01 leaves no `13` and nothing torn
//!   to notice, so a replay would skip from 12 to 14 as though the peer had been
//!   quiet. The [`Recorder`](super::Recorder) refuses to *open* such an hour for
//!   the same reason, so what it writes is always something this reads. (A
//!   recorder that was running all along and saw nothing for an hour says so,
//!   with an empty segment.)
//! - **A segment that is damaged rather than torn.** A killed recording *runs
//!   out*; bit rot fails a block, a checksum, a length or a record kind. Reading
//!   damage as a tear would silently drop the tail of a recording that was never
//!   cut short.
//!
//! "Last" always means the last segment of the **recording**. A window narrows
//! what is replayed and says nothing about where the recording ended, so
//! segments are classified against the whole listing and filtered to the window
//! afterwards.

use std::fs::File;
use std::io::{BufReader, BufWriter, ErrorKind};
use std::path::{Path, PathBuf};

use chrono::{NaiveDate, NaiveDateTime};
use wingfoil::NanoTime;

use super::codec::{FrameReader, FrameWriter};
use super::error::ReplayError;
use super::frame::{Record, SessionEvent};

/// The extension every segment carries.
pub const SEGMENT_EXTENSION: &str = "wfrec.zst";

/// Nanoseconds in an hour: the segment boundary.
const NANOS_PER_HOUR: u64 = 3_600 * 1_000_000_000;

/// How wide the sequence field is, in digits. [`segment_name`] pads to it and
/// [`parse_segment_name`] requires exactly it.
pub const SEQUENCE_DIGITS: usize = 3;

/// How many segments one hour may hold: one per recorder start inside it.
pub const MAX_SEQUENCE: u32 = 10u32.pow(SEQUENCE_DIGITS as u32);

/// A segment opened for reading: records, decompressed off the disk.
pub type SegmentReader = FrameReader<zstd::Decoder<'static, BufReader<File>>>;

/// A segment opened for writing: records, compressed onto the disk.
pub type SegmentWriter = FrameWriter<zstd::Encoder<'static, BufWriter<File>>>;

/// Which hourly segment an instant belongs to: whole hours since the epoch.
pub fn hour_of(time: NanoTime) -> u64 {
    u64::from(time) / NANOS_PER_HOUR
}

/// The first instant of `hour`.
fn hour_start(hour: u64) -> NanoTime {
    NanoTime::new(hour.saturating_mul(NANOS_PER_HOUR))
}

/// The stamp an hour is written as: `20260101T12`.
pub(super) fn hour_stamp(hour: u64) -> String {
    NaiveDateTime::from(hour_start(hour))
        .format("%Y%m%dT%H")
        .to_string()
}

/// The filename for the `seq`th segment covering `hour`, as counted by
/// [`hour_of`].
///
/// Sequence 0 is the plain hour name; anything above it is a recorder that
/// restarted inside an hour already on disk. See the module docs.
///
/// # Panics
///
/// If `seq` is [`MAX_SEQUENCE`] or above, which would render a name
/// [`parse_segment_name`] refuses: a file no [`Recording`] would list again.
pub fn segment_name(hour: u64, seq: u32) -> String {
    assert!(
        seq < MAX_SEQUENCE,
        "segment sequence {seq} is past the {MAX_SEQUENCE}-segment bound for one hour"
    );
    let stem = hour_stamp(hour);
    if seq == 0 {
        format!("{stem}.{SEGMENT_EXTENSION}")
    } else {
        format!("{stem}.{seq:0SEQUENCE_DIGITS$}.{SEGMENT_EXTENSION}")
    }
}

/// The `(hour, sequence)` a segment filename names, or `None` if it does not
/// name one: the exact inverse of [`segment_name`].
pub fn parse_segment_name(name: &str) -> Option<(u64, u32)> {
    /// Digits and nothing else: the parsers below also accept a leading sign.
    fn digits(text: &str, len: usize) -> bool {
        text.len() == len && text.bytes().all(|b| b.is_ascii_digit())
    }

    let stem = name.strip_suffix(SEGMENT_EXTENSION)?.strip_suffix('.')?;
    let (stamp, seq) = match stem.split_once('.') {
        Some((stamp, seq)) => {
            if !digits(seq, SEQUENCE_DIGITS) {
                return None;
            }
            let seq = seq.parse::<u32>().ok()?;
            // `.000` would be the plain name spelled twice.
            if seq == 0 {
                return None;
            }
            (stamp, seq)
        }
        None => (stem, 0),
    };
    let (date, hour) = stamp.split_once('T')?;
    if !digits(date, 8) || !digits(hour, 2) {
        return None;
    }
    let date = NaiveDate::parse_from_str(date, "%Y%m%d").ok()?;
    let at = date.and_hms_opt(hour.parse().ok()?, 0, 0)?;
    let hours = at.and_utc().timestamp().div_euclid(3_600);
    Some((u64::try_from(hours).ok()?, seq))
}

/// Whether the segment covering `hour` holds any instant in `[from, to]`.
///
/// A segment holds only records stamped inside its hour, so this decides from
/// the filename whether a window needs the file opened at all.
fn hour_overlaps(hour: u64, from: NanoTime, to: NanoTime) -> bool {
    let start = u64::from(hour_start(hour));
    let end = start.saturating_add(NANOS_PER_HOUR - 1);
    start <= u64::from(to) && end >= u64::from(from)
}

/// One segment on disk, and the `(hour, sequence)` its name carries, which is
/// also how it is ordered.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SegmentFile {
    /// The hour it is named for, as counted by [`hour_of`].
    pub hour: u64,
    /// Which recorder start inside that hour wrote it; 0 is the first.
    pub seq: u32,
    /// Where it is.
    pub path: PathBuf,
}

/// A directory of segments.
#[derive(Clone, Debug)]
pub struct Recording {
    dir: PathBuf,
}

impl Recording {
    /// A recording at `dir`. The directory need not exist yet.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Where it lives.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every segment, in chronological order.
    ///
    /// A listing and nothing more: the hole rule is applied when a replay is
    /// opened, not here. A file whose name does not parse as a segment is
    /// ignored, so a directory that also holds a `README` still reads.
    ///
    /// # Errors
    ///
    /// If the directory cannot be listed.
    pub fn segment_files(&self) -> Result<Vec<SegmentFile>, ReplayError> {
        let entries = std::fs::read_dir(&self.dir).map_err(|e| {
            ReplayError::io(
                format!("listing the recording at {}", self.dir.display()),
                e,
            )
        })?;
        let mut segments = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|e| ReplayError::io("reading a directory entry", e))?
                .path();
            let named = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(parse_segment_name);
            match named {
                Some((hour, seq)) if path.is_file() => {
                    segments.push(SegmentFile { hour, seq, path });
                }
                _ => log::debug!("recording: {} is not a segment", path.display()),
            }
        }
        segments.sort();
        Ok(segments)
    }

    /// Open one segment for reading, decompressing as it goes.
    ///
    /// # Errors
    ///
    /// If the file cannot be opened, or is not a recording this build reads.
    pub fn open(path: &Path) -> Result<SegmentReader, ReplayError> {
        let file = File::open(path)
            .map_err(|e| ReplayError::io(format!("opening segment {}", path.display()), e))?;
        let decoder = zstd::Decoder::new(file)
            .map_err(|e| ReplayError::io(format!("segment {} is not zstd", path.display()), e))?;
        FrameReader::new(decoder)
    }

    /// Create a segment for writing, compressing as it goes.
    ///
    /// Never clobbers: an hour already on disk takes its next free sequence. See
    /// the module docs.
    ///
    /// # Errors
    ///
    /// If the directory or the file cannot be created, or every sequence for the
    /// hour is taken.
    pub fn create(&self, hour: u64, level: i32) -> Result<(PathBuf, SegmentWriter), ReplayError> {
        std::fs::create_dir_all(&self.dir).map_err(|e| {
            ReplayError::io(
                format!("creating the recording at {}", self.dir.display()),
                e,
            )
        })?;
        for seq in 0..MAX_SEQUENCE {
            let path = self.dir.join(segment_name(hour, seq));
            let file = match File::options().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(ReplayError::io(
                        format!("creating segment {}", path.display()),
                        e,
                    ));
                }
            };
            let encoder = compress(BufWriter::new(file), level, &path)?;
            let writer = FrameWriter::new(encoder)?;
            return Ok((path, writer));
        }
        Err(ReplayError::SequencesExhausted {
            dir: self.dir.clone(),
            hour,
            max: MAX_SEQUENCE,
        })
    }
}

/// One segment a replay will read, and what a tear in it would mean.
#[derive(Clone, Debug)]
pub(super) struct Planned {
    /// The segment.
    pub(super) path: PathBuf,
    /// What stopping early in it says about the recording.
    pub(super) ends: Ends,
}

/// What a segment that stops early says about the recording. [`plan`] decides it
/// from the *names* of the segments around one, and [`Planned::stopped`] acts on
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Ends {
    /// It is the last segment: the process died.
    TheRecording,
    /// A segment follows, in the same hour or the next, which is all [`plan`]
    /// lets through: the recorder crashed and came back.
    AnOutage {
        /// The segment that took over.
        resumes: PathBuf,
    },
}

/// What a replay does about a segment that stopped early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum After {
    /// Stop: the recording ends here.
    EndOfRecording,
    /// Carry on with the next segment: the recorder restarted into it.
    NextSegment,
}

impl Planned {
    /// What to do about this segment having stopped early, warning or failing.
    ///
    /// # Errors
    ///
    /// If the segment is damaged rather than torn. See the module docs.
    pub(super) fn stopped(
        &self,
        err: ReplayError,
        sent: u64,
        last: Option<NanoTime>,
    ) -> Result<After, ReplayError> {
        let path = self.path.display();
        if !err.is_truncation() {
            return Err(ReplayError::Damaged {
                path: self.path.clone(),
                source: Box::new(err),
            });
        }
        match &self.ends {
            Ends::TheRecording => {
                log::warn!(
                    "replay: {path} ends after {sent} record(s), treating it as the end of \
                     the recording: {err}"
                );
                Ok(After::EndOfRecording)
            }
            Ends::AnOutage { resumes } => {
                let from = last.map_or_else(|| "its start".to_string(), |at| at.to_string());
                let to = first_record(resumes)
                    .map_or_else(|| "its end".to_string(), |at| at.to_string());
                log::warn!(
                    "replay: {path} ends after {sent} record(s) and {} takes over: the \
                     recorder restarted, so nothing was recorded from {from} to {to}: {err}",
                    resumes.display()
                );
                Ok(After::NextSegment)
            }
        }
    }
}

/// The segments a replay reads, in order, each carrying what a tear in it would
/// mean. This is where the hole rule in the module docs is applied.
///
/// A window keeps only the segments whose hour it touches, decided from the
/// names after everything has been classified.
///
/// # Errors
///
/// If the recording cannot be listed, or an hour inside it has no segment.
pub(super) fn plan(
    recording: &Recording,
    window: Option<(NanoTime, NanoTime)>,
) -> Result<Vec<Planned>, ReplayError> {
    let all = recording.segment_files()?;
    for pair in all.windows(2) {
        let (prev, next) = (&pair[0], &pair[1]);
        if next.hour > prev.hour + 1 {
            return Err(ReplayError::MissingHours {
                dir: recording.dir().to_path_buf(),
                after: prev.path.display().to_string(),
                before: next.path.display().to_string(),
                missing: next.hour - prev.hour - 1,
                first_missing: segment_name(prev.hour + 1, 0),
            });
        }
    }

    let mut plan = Vec::with_capacity(all.len());
    for (index, segment) in all.iter().enumerate() {
        let ends = match all.get(index + 1) {
            None => Ends::TheRecording,
            Some(next) => Ends::AnOutage {
                resumes: next.path.clone(),
            },
        };
        if let Some((from, to)) = window
            && !hour_overlaps(segment.hour, from, to)
        {
            continue;
        }
        plan.push(Planned {
            path: segment.path.clone(),
            ends,
        });
    }
    Ok(plan)
}

/// Start a zstd frame of a segment over `buffered`, with its content checksum.
/// [`Recording::create`] opens a segment with one, and the recorder starts
/// another after every flush.
pub(super) fn compress(
    buffered: BufWriter<File>,
    level: i32,
    path: &Path,
) -> Result<zstd::Encoder<'static, BufWriter<File>>, ReplayError> {
    let mut encoder = zstd::Encoder::new(buffered, level)
        .map_err(|e| ReplayError::io(format!("compressing segment {}", path.display()), e))?;
    encoder.include_checksum(true).map_err(|e| {
        ReplayError::io(
            format!("enabling the checksum on segment {}", path.display()),
            e,
        )
    })?;
    Ok(encoder)
}

/// Read a segment until `visit` says stop, or it ends, or it cannot be read
/// further.
///
/// Lenient on purpose, unlike the replay itself: this only bounds a run, and a
/// recording that ended when its process did should still bound one. Whether the
/// tear is tolerable is [`Planned::stopped`]'s question, and it still answers it.
fn scan(path: &Path, mut visit: impl FnMut(&Record) -> bool) {
    let read = Recording::open(path).and_then(|mut reader| {
        while let Some(record) = reader.read()? {
            if !visit(&record) {
                break;
            }
        }
        Ok(())
    });
    if let Err(err) = read {
        let how = if err.is_truncation() {
            "was cut short"
        } else {
            "does not decode"
        };
        log::warn!("replay: {} {how}: {err}", path.display());
    }
}

/// The time of a segment's first readable record, or `None` if it has none.
pub(super) fn first_record(path: &Path) -> Option<NanoTime> {
    let mut first = None;
    scan(path, |record| {
        first = Some(record.time());
        false
    });
    first
}

/// The last [`SessionEvent::Connected`] a segment records at or before `at`: where
/// the session holding `at` opened.
pub(super) fn last_session_start(path: &Path, at: NanoTime) -> Option<NanoTime> {
    let mut last = None;
    scan(path, |record| {
        if record.time() > at {
            return false;
        }
        if record.session() == Some(SessionEvent::Connected) {
            last = Some(record.time());
        }
        true
    });
    last
}

/// The time of a segment's last readable record at or before `to`.
pub(super) fn last_record(path: &Path, to: NanoTime) -> Option<NanoTime> {
    let mut last = None;
    scan(path, |record| {
        if record.time() > to {
            return false;
        }
        last = Some(record.time());
        true
    });
    last
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::codec::{DEFAULT_LEVEL, MAGIC, VERSION};
    use super::super::frame::Direction;
    use super::super::testing::TempDir;
    use super::*;

    /// 2026-01-01T12:00:00Z, so the names in these tests are readable.
    const T0: u64 = 1_767_268_800 * 1_000_000_000;

    fn hour12() -> u64 {
        hour_of(NanoTime::new(T0))
    }

    #[test]
    fn segments_are_named_for_the_utc_hour_they_open() {
        let at = NanoTime::new(T0);
        assert_eq!(segment_name(hour_of(at), 0), "20260101T12.wfrec.zst");
        assert_eq!(segment_name(hour_of(at), 1), "20260101T12.001.wfrec.zst");
        // Any instant inside the hour lands in the same segment.
        let later = at + Duration::from_secs(3_599);
        assert_eq!(hour_of(later), hour_of(at));
        assert_eq!(hour_of(later + Duration::from_secs(1)), hour_of(at) + 1);
    }

    #[test]
    fn every_name_a_recorder_can_write_parses_back() {
        for hour in [hour12(), hour12() + 11, hour12() + 12] {
            for seq in [0, 1, 42, MAX_SEQUENCE - 1] {
                let name = segment_name(hour, seq);
                assert_eq!(parse_segment_name(&name), Some((hour, seq)), "{name}");
            }
        }
    }

    #[test]
    fn a_file_that_is_not_a_segment_does_not_parse_as_one() {
        for name in [
            "README",
            "manifest.json",
            "notes.wfrec.zst",
            "20260101.wfrec.zst",
            "20260101T12.wfrec.zst.tmp",
            "20260101T12.1.wfrec.zst",
            "20260101T12.abc.wfrec.zst",
            "20260101T99.wfrec.zst",
            "20261301T12.wfrec.zst",
            // Sequence 0 is spelled by the plain name and nowhere else.
            "20260101T12.000.wfrec.zst",
            "20260101T12.1000.wfrec.zst",
            // A leading sign, which no formatter here writes.
            "20260101T12.+12.wfrec.zst",
            "20260101T+2.wfrec.zst",
            "+0260101T12.wfrec.zst",
        ] {
            assert_eq!(parse_segment_name(name), None, "{name}");
        }
    }

    #[test]
    #[should_panic(expected = "past the")]
    fn a_sequence_past_the_bound_is_a_programming_error() {
        let _ = segment_name(0, MAX_SEQUENCE);
    }

    #[test]
    fn a_restart_inside_an_hour_takes_the_next_sequence() {
        let dir = TempDir::new("segments-restart");
        let recording = Recording::new(dir.path());
        let paths: Vec<PathBuf> = (0..3)
            .map(|_| recording.create(hour12(), DEFAULT_LEVEL).expect("create").0)
            .collect();
        assert!(
            paths[1] < paths[0],
            "the sequenced name sorts first lexically, which is why the listing parses"
        );
        let listed: Vec<PathBuf> = recording
            .segment_files()
            .expect("listing")
            .into_iter()
            .map(|segment| segment.path)
            .collect();
        assert_eq!(listed, paths, "and the listing is chronological");
    }

    /// Write one closed segment for `hour`, holding `frames` small records.
    fn segment(recording: &Recording, hour: u64, frames: u64) -> PathBuf {
        let (path, mut writer) = recording.create(hour, DEFAULT_LEVEL).expect("segment");
        for i in 0..frames {
            writer
                .write_frame(
                    hour_start(hour) + Duration::from_nanos(i),
                    Direction::Inbound,
                    0,
                    format!(r#"{{"seq":{i},"px":"{i}.5","size":"{}.25"}}"#, i * 7).as_bytes(),
                )
                .expect("write");
        }
        writer.finish().expect("flush").finish().expect("close");
        path
    }

    /// Cut a segment off mid-record, as a killed recorder leaves it.
    fn tear(path: &Path) {
        let bytes = std::fs::read(path).expect("read");
        assert!(bytes.len() > 4_096, "the segment spans several zstd blocks");
        std::fs::write(path, &bytes[..bytes.len() / 2]).expect("truncate");
    }

    /// Rot a segment's bytes, late in the file.
    fn rot(path: &Path) {
        let mut bytes = std::fs::read(path).expect("read");
        assert!(bytes.len() > 4_096, "the segment spans several zstd blocks");
        let at = bytes.len() * 3 / 4;
        for byte in &mut bytes[at..at + 256] {
            *byte ^= 0xff;
        }
        std::fs::write(path, &bytes).expect("corrupt");
    }

    /// Read `path` through, returning the error it stopped on.
    fn read_until_it_stops(path: &Path) -> ReplayError {
        let mut reader = match Recording::open(path) {
            Ok(reader) => reader,
            Err(err) => return err,
        };
        loop {
            match reader.read() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("{} read to a clean end", path.display()),
                Err(err) => return err,
            }
        }
    }

    #[test]
    fn a_torn_last_segment_is_the_end_of_the_recording() {
        let dir = TempDir::new("plan-torn-last");
        let recording = Recording::new(dir.path());
        let path = segment(&recording, hour12(), 8_000);
        tear(&path);

        let plan = plan(&recording, None).expect("plan");
        assert_eq!(plan[0].ends, Ends::TheRecording);
        let err = read_until_it_stops(&path);
        assert!(err.is_truncation(), "{err:#?}");
        let after = plan[0].stopped(err, 0, None).expect("the ordinary end");
        assert_eq!(after, After::EndOfRecording);
    }

    /// The two shapes a crash leaves: restarted within the hour, or after it
    /// turned.
    #[test]
    fn a_torn_segment_a_restart_took_over_is_an_outage() {
        for next_hour in [0, 1] {
            let dir = TempDir::new("plan-restart");
            let recording = Recording::new(dir.path());
            let torn = segment(&recording, hour12(), 8_000);
            let next = segment(&recording, hour12() + next_hour, 20);
            tear(&torn);

            let plan = plan(&recording, None).expect("plan");
            assert_eq!(plan[0].ends, Ends::AnOutage { resumes: next });
            let after = plan[0]
                .stopped(read_until_it_stops(&torn), 0, None)
                .expect("not a hole");
            assert_eq!(after, After::NextSegment);
        }
    }

    /// "Last" is a property of the recording, not of the window.
    #[test]
    fn a_window_does_not_turn_an_outage_into_the_end_of_the_recording() {
        let dir = TempDir::new("plan-window-outage");
        let recording = Recording::new(dir.path());
        segment(&recording, hour12(), 2);
        segment(&recording, hour12() + 1, 2);
        let window = (NanoTime::new(T0), NanoTime::new(T0 + 60));
        let plan = plan(&recording, Some(window)).expect("plan");
        assert_eq!(plan.len(), 1, "the window touches one hour");
        assert!(matches!(plan[0].ends, Ends::AnOutage { .. }), "{plan:?}");
    }

    #[test]
    fn a_damaged_last_segment_does_not_pass_for_the_end() {
        let dir = TempDir::new("plan-damaged");
        let recording = Recording::new(dir.path());
        let path = segment(&recording, hour12(), 8_000);
        rot(&path);

        let plan = plan(&recording, None).expect("plan");
        let err = plan[0]
            .stopped(read_until_it_stops(&path), 0, None)
            .expect_err("damage is not an ending");
        assert!(matches!(err, ReplayError::Damaged { .. }), "{err:#?}");
    }

    #[test]
    fn an_hour_with_no_segment_between_two_that_have_one_is_a_hole() {
        let dir = TempDir::new("plan-missing-hour");
        let recording = Recording::new(dir.path());
        segment(&recording, hour12(), 2);
        segment(&recording, hour12() + 2, 2);

        assert_eq!(recording.segment_files().expect("only a listing").len(), 2);
        match plan(&recording, None).expect_err("a hole") {
            ReplayError::MissingHours {
                missing,
                first_missing,
                ..
            } => {
                assert_eq!(missing, 1);
                assert_eq!(first_missing, segment_name(hour12() + 1, 0));
            }
            other => panic!("{other:#?}"),
        }
    }

    #[test]
    fn a_window_keeps_only_the_segments_its_hours_touch() {
        let dir = TempDir::new("plan-window");
        let recording = Recording::new(dir.path());
        for hour in 0..4 {
            segment(&recording, hour12() + hour, 2);
        }
        assert_eq!(plan(&recording, None).expect("contiguous").len(), 4);
        let third = hour_start(hour12() + 2);
        let plan = plan(&recording, Some((third, third + Duration::from_secs(60)))).expect("plan");
        assert_eq!(plan.len(), 1);
        assert!(plan[0].path.ends_with(segment_name(hour12() + 2, 0)));
    }

    #[test]
    fn a_scan_finds_the_ends_of_a_segment() {
        let dir = TempDir::new("scan");
        let recording = Recording::new(dir.path());
        let path = segment(&recording, hour12(), 10);
        assert_eq!(first_record(&path), Some(NanoTime::new(T0)));
        assert_eq!(
            last_record(&path, NanoTime::MAX),
            Some(NanoTime::new(T0 + 9))
        );
        assert_eq!(
            last_record(&path, NanoTime::new(T0 + 4)),
            Some(NanoTime::new(T0 + 4)),
            "a window's end stops the scan"
        );
    }

    /// The zero-length file a kill just after the hour turned leaves.
    #[test]
    fn a_segment_holding_nothing_readable_scans_as_no_records() {
        let dir = TempDir::created("scan-empty");
        let path = dir.path().join(segment_name(hour12(), 0));
        std::fs::write(&path, []).expect("write");
        assert_eq!(first_record(&path), None);
        assert_eq!(last_record(&path, NanoTime::MAX), None);
        assert!(read_until_it_stops(&path).is_truncation());
    }

    /// The checksum flag lives in each zstd frame's own header, so a segment
    /// rewritten by another tool without one still reads.
    #[test]
    fn a_segment_without_a_checksum_still_reads() {
        let dir = TempDir::created("segments-no-checksum");
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&VERSION.to_le_bytes());
        raw.extend_from_slice(&T0.to_le_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&2u32.to_le_bytes());
        raw.extend_from_slice(b"{}");
        let path = dir.path().join(segment_name(hour12(), 0));
        let bytes = zstd::encode_all(raw.as_slice(), DEFAULT_LEVEL).expect("zstd");
        std::fs::write(&path, bytes).expect("write");

        let record = Recording::open(&path)
            .and_then(|mut reader| reader.read())
            .expect("reads")
            .expect("one record");
        assert_eq!(record.frame().expect("a frame").payload, b"{}");
    }
}
