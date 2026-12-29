//! What makes a directory of segments a *capture*: each one says when its
//! recorder started and, if it shut down properly, when it stopped. That is
//! enough to tell a quiet feed from an absent recorder on replay.
//!
//! - **Written** by the segmented sink in `columnar.rs`: the start goes in the
//!   file's own schema metadata ([`segment_schema`]), the end in a marker file
//!   beside it ([`mark_closed`]) — a stream file has no place to put something
//!   learned after its header.
//! - **Read** by [`arrow_segments`], which lists a capture, and
//!   [`arrow_read_capture`], which replays it with the recorder's starts and
//!   stops in the stream; [`arrow_read_capture_window`] replays part of one.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use arrow_schema::{Schema, SchemaRef};
use serde::de::DeserializeOwned;
use wingfoil::NanoTime;

use super::columnar::{self, Merge, RowTime};
use super::message::{hex, xxh64};
use super::{ArrowReadOptions, EXTENSION, open_stream};
use crate::Burst;
use crate::async_source::{RunParams, produce_async};
use crate::fluent::{GraphBuilder, Stream};

/// Schema metadata: when the segment's recorder started (or moved on to this
/// file), in nanoseconds since the epoch.
const START_KEY: &str = "wingfoil.segment.start";
/// Schema metadata: the name of the graph-time column.
const TIME_COLUMN_KEY: &str = "wingfoil.segment.time_column";

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// `schema` with the segment's start and time column recorded in its metadata.
pub(super) fn segment_schema(schema: &Schema, time_column: &str, start: NanoTime) -> SchemaRef {
    let metadata = HashMap::from([
        (START_KEY.to_owned(), u64::from(start).to_string()),
        (TIME_COLUMN_KEY.to_owned(), time_column.to_owned()),
    ]);
    std::sync::Arc::new(Schema::new_with_metadata(schema.fields().clone(), metadata))
}

/// Record that `segment` was finished and its recorder was running until `end`,
/// when it `rolled` on to another file or, if not, stopped.
///
/// Written whole under a temporary name and renamed into place, so the marker is
/// there in full or not at all. It carries the segment's size: neither file is
/// `fsync`ed, and after a power cut a marker that outlived part of its segment
/// must not vouch for it. `digest` is of the segment's bytes, and what lets a
/// reader find any change to them. The last line is a checksum of the lines
/// above it, so that a damaged marker is not believed either.
pub(super) fn mark_closed(
    segment: &Path,
    last_row: Option<NanoTime>,
    end: NanoTime,
    digest: Option<u64>,
    rolled: bool,
) -> Result<()> {
    let bytes = std::fs::metadata(segment)?.len();
    let mut text = format!("end={}\nbytes={bytes}\n", u64::from(end));
    if let Some(last_row) = last_row {
        text.push_str(&format!("last_row={}\n", u64::from(last_row)));
    }
    if let Some(digest) = digest {
        text.push_str(&format!("xxh64={}\n", hex(digest)));
    }
    if rolled {
        text.push_str("rolled=1\n");
    }
    text.push_str(&format!("check={}\n", hex(xxh64(&[text.as_bytes()]))));
    let marker = marker_path(segment);
    let partial = marker.with_extension("closed.tmp");
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, &marker)?;
    Ok(())
}

/// `dir/data.000001.arrows` → `dir/_data.000001.arrows.closed`. The leading
/// underscore is what Hive-style readers skip when they scan a directory.
fn marker_path(segment: &Path) -> PathBuf {
    let name = segment.file_name().unwrap_or_default().to_string_lossy();
    segment.with_file_name(format!("_{name}.closed"))
}

/// Refuse to start a run after `previous`, the segment last created where it is
/// about to write, if that one was still being written later than it is now: the
/// clock has gone back, and what is recorded from here would be timed before
/// what is already there.
///
/// It is held against the clock as it reads now and not against this run's
/// start, for a closed segment and an open one alike. Another recorder may run
/// beside this one, or have stopped since this run began, and its rows are
/// rightly later than that start; only a time later than *now* convicts the
/// clock. A segment that cannot be read is no reason not to record.
pub(super) fn check_clock(previous: &Path) -> Result<()> {
    let segment = match read_segment(previous, true) {
        Ok(Some(segment)) => segment,
        Ok(None) => return Ok(()),
        Err(e) => {
            log::warn!(
                "arrow_write: cannot check the clock against the last recording, which does not \
                 read: {e:#}"
            );
            return Ok(());
        }
    };
    // Against the clock as it reads now, not this run's start: a recorder that
    // was running beside this one may have stopped since, and that is a
    // handover, which replays as one.
    let (ran_to, now) = (segment.end(), NanoTime::now());
    anyhow::ensure!(
        ran_to <= now,
        "the clock has gone back: {} was still being written at {ran_to}, {:?} later than it is \
         now. Recording from here would overlap it. Start again when the clock has passed that \
         time, or in another directory",
        previous.display(),
        std::time::Duration::from(ran_to - now)
    );
    Ok(())
}

/// What a segment's marker says.
#[derive(Debug, PartialEq)]
pub(super) struct Closed {
    end: NanoTime,
    bytes: u64,
    last_row: Option<NanoTime>,
    rolled: bool,
    /// Of the segment's bytes; `None` in a marker from before it was recorded.
    pub(super) digest: Option<u64>,
}

/// A segment's marker. `None` if there is none, or none that can be believed: a
/// marker that does not match its own checksum is read as no marker.
///
/// An error if the segment is not the size its marker gives. That is not a
/// recorder cut off, which leaves no marker: rows that were written are gone.
pub(super) fn read_marker(segment: &Path) -> Result<Option<Closed>> {
    let Some(closed) = marker_of(segment) else {
        return Ok(None);
    };
    let Ok(file) = std::fs::metadata(segment) else {
        return Ok(None);
    };
    anyhow::ensure!(
        file.len() == closed.bytes,
        "{} is {} bytes and was {} when its recorder closed it, so it has been damaged since; \
         to read what is left of it as a recording that was cut off, delete {}",
        segment.display(),
        file.len(),
        closed.bytes,
        marker_path(segment).display()
    );
    Ok(Some(closed))
}

/// What `segment`'s marker says, whatever has become of the segment since.
fn marker_of(segment: &Path) -> Option<Closed> {
    let text = std::fs::read(marker_path(segment)).ok()?;
    let closed = parse_marker(&text);
    if closed.is_none() {
        log::warn!(
            "arrow: {} has a damaged marker; treating it as cut off",
            segment.display()
        );
    }
    closed
}

fn parse_marker(text: &[u8]) -> Option<Closed> {
    let text = std::str::from_utf8(text).ok()?;
    let line = |key: &str| {
        text.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    };
    let digest = line("xxh64");
    // The last line, and everything above it as it was when that was written. A
    // marker from before there was one has neither it nor a digest.
    match text.strip_suffix('\n')?.rsplit_once("\ncheck=") {
        Some((_, sum)) => {
            let checked = &text[..text.len() - "check=\n".len() - sum.len()];
            if sum != hex(xxh64(&[checked.as_bytes()])) {
                return None;
            }
        }
        None if digest.is_some() => return None,
        None => {}
    }
    // One that is there but does not parse is a marker not to believe.
    let last_row = line("last_row").map(str::parse).transpose().ok()?;
    Some(Closed {
        end: NanoTime::new(line("end")?.parse().ok()?),
        bytes: line("bytes")?.parse().ok()?,
        last_row: last_row.map(NanoTime::new),
        rolled: line("rolled") == Some("1"),
        digest: digest
            .map(|v| u64::from_str_radix(v, 16))
            .transpose()
            .ok()?,
    })
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

/// One file of a capture written with
/// [`segments`](super::ArrowWriteOptions::segments), and what it says about the
/// recorder that wrote it. Times are graph times, the clock of the rows.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrowSegment {
    /// The `.arrows` file.
    pub path: PathBuf,
    /// When the recorder began writing here: the start of its run, or the
    /// moment it moved on from the previous partition's file.
    pub start: NanoTime,
    /// The last row's time; `None` if there are no rows.
    pub last_row: Option<NanoTime>,
    /// When the recorder stopped writing here, if it said so: the end of its
    /// run, or the moment it moved on to the next partition's file. `None` if it
    /// was killed, failed to write, or is still running — in which case it was
    /// running at [`last_row`](Self::last_row) and for an unknown time after.
    pub closed: Option<NanoTime>,
    /// [`closed`](Self::closed) is when the recorder moved on to the next
    /// partition's file, rather than when its run ended. A segment starting at
    /// exactly that time follows, unless it has been lost or could not be
    /// created. `false` if it is not known.
    pub rolled: bool,
    /// The file numbered before this one in its directory is gone. Numbers are
    /// given out in order with none left out, so there was one.
    pub missing_before: bool,
    time_column: String,
}

impl ArrowSegment {
    /// The last moment the recorder is known to have been running.
    pub fn end(&self) -> NanoTime {
        self.closed.or(self.last_row).unwrap_or(self.start)
    }
}

/// List the segments of a capture — a directory written with
/// [`segments`](super::ArrowWriteOptions::segments), or one file of it — in the
/// order they were started.
///
/// A segment that was closed costs a read of its header and marker. One that was
/// not is read through, its time column decoded, to find its last row. A file
/// that ends inside its header is left out: its recorder died before it could
/// say when it started. A segment closed by its recorder that is no longer the
/// size it was then is an error, not a recording cut off: delete its marker to
/// have what is left read as one.
///
/// # Errors
///
/// If the path cannot be read, holds no `.arrows` file, or holds one that is not
/// an Arrow IPC stream, was not written with `segments` (which records nothing
/// about when it ran: read it with [`arrow_read`](super::arrow_read)), is not
/// the size it was when it was closed, or says it started after its marker says
/// it was closed.
pub fn arrow_segments(path: impl AsRef<Path>) -> Result<Vec<ArrowSegment>> {
    list_segments(path.as_ref(), &Window::ALL, true)
}

/// [`arrow_segments`], for a reader that wants only what is in `window`: a file
/// that cannot be read is passed over, with a warning, if it is known to hold
/// nothing of it.
fn list_segments(path: &Path, window: &Window, verify: bool) -> Result<Vec<ArrowSegment>> {
    let files: Vec<PathBuf> = columnar::input_files(path, EXTENSION, "arrow_segments")?
        .into_iter()
        .flatten()
        .collect();
    let numbered: HashSet<_> = files
        .iter()
        .filter_map(|file| Some((file.parent(), segment_number(file)?)))
        .collect();
    // One file named on its own says nothing about its neighbours.
    let gone = |file: &Path| {
        path.is_dir()
            && segment_number(file).is_some_and(|(name, number)| {
                number > 1 && !numbered.contains(&(file.parent(), (name, number - 1)))
            })
    };
    let mut segments = Vec::new();
    let mut damaged = Vec::new();
    for file in &files {
        match read_segment(file, verify) {
            Ok(segment) => segments.extend(segment.map(|segment| ArrowSegment {
                missing_before: gone(file),
                ..segment
            })),
            Err(e) => damaged.push((file, e)),
        }
    }
    for (file, e) in damaged {
        // Its size aside: a marker that is whole still says when it ended. Not
        // one the file itself says is another's, having started after that.
        let closed = marker_of(file).filter(|closed| {
            window.opens_after(closed.end)
                && !matches!(read_header(file, None, true), Ok(Some(h)) if h.start > closed.end)
        });
        if closed.is_none() && !window.excludes(file, &segments) {
            return Err(e);
        }
        log::warn!(
            "arrow_read_capture: {} cannot be read, and is passed over because it ended before \
             the window or started after it: {e:#}",
            file.display()
        );
        // Its marker still says when recording stopped, which is what a window
        // that opens in the gap after it needs to know.
        segments.extend(closed.map(|closed| ArrowSegment {
            path: file.clone(),
            start: closed.end,
            last_row: closed.last_row,
            closed: Some(closed.end),
            rolled: closed.rolled,
            missing_before: gone(file),
            time_column: String::new(),
        }));
    }
    segments.sort_by(|a, b| (a.start, &a.path).cmp(&(b.start, &b.path)));
    Ok(segments)
}

/// What a segment is named: `data.000002.arrows` is `("data", 2)`.
fn segment_number(path: &Path) -> Option<(&str, u64)> {
    let (name, number) = path.file_stem()?.to_str()?.rsplit_once('.')?;
    Some((name, number.parse().ok()?))
}

/// Whether the file names say `a` was created before `b`: a lower number in one
/// directory, or an earlier directory, which in a partitioned capture is an
/// earlier time. Recorders writing under different names say nothing about each
/// other.
fn created_before(a: &Path, b: &Path) -> bool {
    if a.parent() != b.parent() {
        return a.parent() < b.parent();
    }
    match (segment_number(a), segment_number(b)) {
        (Some((a, m)), Some((b, n))) => a == b && m < n,
        _ => false,
    }
}

/// The part of a capture to read, both ends included.
struct Window {
    /// `None` is the capture's start, wherever that is.
    from: Option<NanoTime>,
    to: NanoTime,
}

impl Window {
    const ALL: Self = Self {
        from: None,
        to: NanoTime::MAX,
    };

    /// Fails for a range that holds no instant.
    fn new(range: &impl RangeBounds<NanoTime>) -> Result<Self> {
        let from = match range.start_bound() {
            Bound::Unbounded => Some(None),
            Bound::Included(from) => Some(Some(*from)),
            Bound::Excluded(from) => u64::from(*from).checked_add(1).map(|t| Some(t.into())),
        };
        let to = match range.end_bound() {
            Bound::Unbounded => Some(NanoTime::MAX),
            Bound::Included(to) => Some(*to),
            Bound::Excluded(to) => u64::from(*to).checked_sub(1).map(NanoTime::from),
        };
        match (from, to) {
            (Some(from), Some(to)) if from.is_none_or(|from| from <= to) => Ok(Self { from, to }),
            _ => anyhow::bail!(
                "the window from {:?} to {:?} is empty",
                range.start_bound(),
                range.end_bound()
            ),
        }
    }

    /// Whether the window opens later than `t`.
    fn opens_after(&self, t: NanoTime) -> bool {
        self.from.is_some_and(|from| from > t)
    }

    /// Whether `file`, which cannot be read, is known all the same to hold
    /// nothing of the window. Either it says it started after the window, or
    /// another file places it: a recorder writes one file at a time, so it was
    /// done with this one when the next was started, and had not begun it while
    /// it was still writing the one before.
    fn excludes(&self, file: &Path, readable: &[ArrowSegment]) -> bool {
        if let Ok(Some(header)) = read_header(file, None, true)
            && header.start > self.to
        {
            return true;
        }
        readable.iter().any(|s| {
            (created_before(file, &s.path) && self.from.is_some_and(|from| s.start <= from))
                || (created_before(&s.path, file) && s.end() > self.to)
        })
    }
}

/// What a segment's schema message says.
struct Header {
    schema: SchemaRef,
    start: NanoTime,
    time_column: String,
}

/// `None` for a file that ends inside its header.
fn read_header(path: &Path, marker: Option<&Closed>, verify: bool) -> Result<Option<Header>> {
    let Some(schema) = open_stream(path, true, marker, None, verify)?.schema() else {
        return Ok(None);
    };
    let start = schema.metadata().get(START_KEY);
    let start = start.and_then(|v| v.parse::<u64>().ok());
    let (Some(start), Some(time_column)) = (start, schema.metadata().get(TIME_COLUMN_KEY)) else {
        anyhow::bail!(
            "arrow_segments: {} does not record when its writer ran \
             (it was not written with `ArrowWriteOptions::segments`); read it with `arrow_read`",
            path.display()
        );
    };
    let time_column = time_column.clone();
    Ok(Some(Header {
        schema,
        start: NanoTime::new(start),
        time_column,
    }))
}

fn read_segment(path: &Path, verify: bool) -> Result<Option<ArrowSegment>> {
    let marker = read_marker(path)?;
    let Some(header) = read_header(path, marker.as_ref(), verify)? else {
        return Ok(None);
    };
    if let Some(marker) = &marker {
        anyhow::ensure!(
            header.start <= marker.end,
            "arrow_segments: {} says it started at {} and its marker that it was closed at {}; \
             one of them belongs to another file",
            path.display(),
            header.start,
            marker.end
        );
    }
    let (last_row, closed, rolled) = match marker {
        Some(marker) => (marker.last_row, Some(marker.end), marker.rolled),
        None => (
            scan_last_row(path, &header.schema, &header.time_column, verify)?,
            None,
            false,
        ),
    };
    Ok(Some(ArrowSegment {
        path: path.to_path_buf(),
        start: header.start,
        last_row,
        closed,
        rolled,
        missing_before: false,
        time_column: header.time_column,
    }))
}

/// The time of the last whole row in a file, decoding only its time column.
fn scan_last_row(
    path: &Path,
    schema: &Schema,
    time_column: &str,
    verify: bool,
) -> Result<Option<NanoTime>> {
    let context = || format!("arrow_segments: failed to read {}", path.display());
    let column = schema.index_of(time_column).with_context(context)?;
    let mut last = None;
    for batch in open_stream(path, true, None, Some(vec![column]), verify)? {
        let batch = batch.with_context(context)?;
        let times = columnar::column_times(&batch, time_column).with_context(context)?;
        last = times.last().copied().or(last);
    }
    Ok(last.map(|t| NanoTime::new(t as u64)))
}

// ---------------------------------------------------------------------------
// Replay
// ---------------------------------------------------------------------------

/// What [`arrow_read_capture`] emits: the captured rows, and in among them the
/// recorder starting and stopping.
///
/// Silence between a [`Started`](Self::Started) and the next
/// [`Stopped`](Self::Stopped) is a quiet feed. Silence between a `Stopped` and
/// the next `Started` is not knowing: nobody was recording.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureItem<T> {
    /// A recorder is running from here. The first item of every capture, and of
    /// a [window](arrow_read_capture_window) that opens while one was running.
    Started,
    /// A captured row, at the graph time it was captured.
    Row(T),
    /// No recorder is known to be running from here.
    Stopped {
        /// `true`: the recorder shut down and this is when, whether its run
        /// finished or failed, and nothing says the silence after it was ever
        /// recorded. `false`: recording went on for an unknown time after this.
        /// Either the recorder was killed (or is still writing) and this is its
        /// last row, or a file that followed is missing from the capture.
        clean: bool,
    },
}

impl<T> CaptureItem<T> {
    /// The row, if this is one.
    pub fn row(&self) -> Option<&T> {
        match self {
            Self::Row(row) => Some(row),
            _ => None,
        }
    }
}

/// `Stopped`: what is known before the first item is that nothing is.
impl<T> Default for CaptureItem<T> {
    fn default() -> Self {
        Self::Stopped { clean: true }
    }
}

/// Replay a capture written with [`segments`](super::ArrowWriteOptions::segments)
/// — a directory, or one file of it — with the recorder's starts and stops in
/// the stream, so that a graph can tell a quiet feed from a recorder that was
/// not there. [`arrow_read`](super::arrow_read) on the same path gives the rows
/// alone.
///
/// `T` is the record type that was written. There is no `get_time`: rows are
/// stamped with the graph time they were captured at, from the file's own time
/// column, which is the clock the starts and stops are on.
///
/// Items sharing a time ride one burst, in order: `Started` before the rows of
/// its instant, `Stopped` after them. A recorder moving from one partition's
/// file to the next is neither. Where several recorders overlap, `Stopped` comes
/// when the last of them stops. A graph learns of a gap when it opens and again
/// when it closes, never in advance.
///
/// Files are opened as the replay reaches them and closed as it leaves them, so
/// the number open is the number of recorders that overlapped, however long the
/// capture. See [`ArrowReadOptions`] for the look-ahead. A capture still being
/// written replays as it stood when this was called.
///
/// ```no_run
/// use serde::{Deserialize, Serialize};
/// use wingfoil::adapters::arrow::{ArrowReadOptions, CaptureItem, arrow_read_capture};
/// use wingfoil::prelude::*;
///
/// #[derive(Clone, Default, Serialize, Deserialize)]
/// struct Reading {
///     value: f64,
/// }
///
/// let g = GraphBuilder::new();
/// arrow_read_capture::<Reading>(&g, "captures/readings", ArrowReadOptions::default())?
///     .with_time()
///     .for_each(|(time, items)| {
///         for item in items.iter() {
///             match item {
///                 CaptureItem::Started => println!("{time} recording"),
///                 CaptureItem::Row(reading) => println!("{time} {}", reading.value),
///                 CaptureItem::Stopped { clean } => println!("{time} stopped, clean: {clean}"),
///                 _ => {}
///             }
///         }
///         Ok(())
///     });
/// g.build()
///     .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)?;
/// # anyhow::Ok(())
/// ```
///
/// # Errors
///
/// At wiring, as [`arrow_segments`], or if the capture has no segment that can
/// be read. A batch that fails to decode, does not match its checksum, or does
/// not deserialize into `T` aborts the run with context.
pub fn arrow_read_capture<T>(
    g: &GraphBuilder,
    path: impl AsRef<Path>,
    options: ArrowReadOptions,
) -> Result<Stream<Burst<CaptureItem<T>>>>
where
    T: Clone + Default + DeserializeOwned + Send + 'static,
{
    arrow_read_capture_window(g, path, .., options)
}

/// [`arrow_read_capture`] for part of a capture: the items in `window`, at the
/// times a replay of the whole gives them.
///
/// The window is a range of engine times. `from..=to` includes both ends,
/// `from..to` leaves out `to`, and either end can be left off.
///
/// **The first item is at `from`, and says whether a recorder was running
/// there**, so that a window opening on silence can be read:
///
/// | `from` is | First item, at `from` | Then |
/// |---|---|---|
/// | inside a recording | `Started` | its rows from `from` on |
/// | in a gap | `Stopped`, `clean` as the recording before it ended | `Started` when the next begins, if the window reaches it |
/// | before the capture, or after it | `Stopped`, as in a gap (`clean: true` if nothing came before) | as in a gap |
///
/// So a window with no rows is `[Started]` if a recorder heard nothing, and
/// `[Stopped]` if there was none. Neither is an error. Apart from that first
/// item, what comes out is the same span of the whole capture's replay, item for
/// item. A window that closes while a recorder is running ends without a
/// `Stopped`, because it did not stop. With no `from`, the first item is the
/// capture's own.
///
/// Only the segments that hold rows of the window are read. Of the others the
/// header and marker are, and for one that was not closed, its time column, to
/// find its last row. If one of those is damaged it is passed over with a
/// warning, as long as it is known to be outside the window:
///
/// - its marker says it ended before `from`, or its header that it started after
///   `to`; or
/// - it says neither, and a file created after it (a higher number, or a later
///   partition) had started by `from`, or one created before it was still being
///   written after `to`. A recorder writes one file at a time, so it had left
///   this one, or not reached it. That does not hold of a second recorder
///   running beside the first, whose damaged file may be passed over with rows
///   of the window in it.
///
/// Damage in a segment that is read is an error if it comes before the window's
/// end, so a window does not get past damage earlier in its own first segment.
///
/// Run it with `RunMode::HistoricalFrom(t)` for a `t` at or before `from`, and
/// normally `from` itself, so that the graph's own timers start with the
/// window. A later `t` is an error as it is for a whole capture: items would
/// be behind the clock. To start later, open the window later. The run ends with
/// the window's last item; bound it with `RunFor::Duration` to run on to `to`.
///
/// ```no_run
/// use serde::{Deserialize, Serialize};
/// use wingfoil::adapters::arrow::{ArrowReadOptions, arrow_read_capture_window};
/// use wingfoil::prelude::*;
///
/// #[derive(Debug, Clone, Default, Serialize, Deserialize)]
/// struct Reading {
///     value: f64,
/// }
///
/// let (from, to) = (NanoTime::new(1_000), NanoTime::new(2_000));
/// let g = GraphBuilder::new();
/// let options = ArrowReadOptions::default();
/// arrow_read_capture_window::<Reading>(&g, "captures/readings", from..=to, options)?.print();
/// g.build().run(RunMode::HistoricalFrom(from), RunFor::Forever)?;
/// # anyhow::Ok(())
/// ```
///
/// # Errors
///
/// As [`arrow_read_capture`], and at wiring if the window is empty.
pub fn arrow_read_capture_window<T>(
    g: &GraphBuilder,
    path: impl AsRef<Path>,
    window: impl RangeBounds<NanoTime>,
    options: ArrowReadOptions,
) -> Result<Stream<Burst<CaptureItem<T>>>>
where
    T: Clone + Default + DeserializeOwned + Send + 'static,
{
    const ADAPTER: &str = "arrow_read_capture";
    let path = path.as_ref();
    let window = Window::new(&window).context(ADAPTER)?;
    let segments = list_segments(path, &window, options.verify)?;
    if segments.is_empty() {
        anyhow::bail!("{ADAPTER}: no readable segment under {}", path.display());
    }
    let (absent, spans) = clip(spans(segments), &window);
    let mut segments = spans.iter().flat_map(|span| &span.segments);
    let first = segments.next();
    if let Some(first) = first
        && let Some(other) = segments.find(|s| s.time_column != first.time_column)
    {
        anyhow::bail!(
            "{ADAPTER}: {} names its time column `{}` and {} names it `{}`; \
             one capture has one time column",
            first.path.display(),
            first.time_column,
            other.path.display(),
            other.time_column
        );
    }
    // With no segment to read there is no row to time.
    let time_column = first.map_or_else(String::new, |s| s.time_column.clone());
    let time = RowTime::<fn(&T) -> NanoTime>::Column(time_column);
    produce_async(
        g,
        move |_p: RunParams| async move {
            Ok(async_stream::stream! {
                // A segment its marker vouches for is read as a whole file: a
                // batch cut short in one is damage, not a killed writer.
                let open = |path: &Path| {
                    let marker = read_marker(path)?;
                    open_stream(path, true, marker.as_ref(), None, options.verify)
                };
                if let Some((from, clean)) = absent {
                    yield Ok((from, CaptureItem::Stopped { clean }));
                }
                for mut span in spans {
                    yield Ok((span.start, CaptureItem::Started));
                    let mut merge = Merge::empty();
                    loop {
                        while let Some(next) = span.segments.front()
                            && merge.next_time().is_none_or(|t| next.start <= t)
                        {
                            let added = merge.add(next.path.clone(), &open, ADAPTER, &time);
                            span.segments.pop_front();
                            if let Err(e) = added {
                                yield Err(e);
                                return;
                            }
                        }
                        match merge.next(ADAPTER, &time) {
                            // Newer than the listing: written since, by a
                            // recorder that is still running.
                            Ok(Some((t, _))) if t > span.end => break,
                            // In a segment the window opens part-way through.
                            Ok(Some((t, _))) if window.opens_after(t) => {}
                            Ok(Some((t, row))) => yield Ok((t, CaptureItem::Row(row))),
                            Ok(None) => break,
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        }
                    }
                    if !span.goes_on {
                        yield Ok((span.end, CaptureItem::Stopped { clean: span.clean }));
                    }
                }
            })
        },
        options.buffer_size,
    )
}

/// An unbroken stretch of recording: segments that overlap, or that follow on
/// from one another as a recorder moves between partitions.
#[derive(Debug)]
struct Span {
    segments: VecDeque<ArrowSegment>,
    start: NanoTime,
    end: NanoTime,
    clean: bool,
    /// Cut off by the end of a window, with the recorder still running.
    goes_on: bool,
}

/// The part of `spans` in `window`, holding only the segments with rows in it.
/// If nobody was recording at the window's start, also that time and whether the
/// recording before it ended cleanly.
fn clip(spans: Vec<Span>, window: &Window) -> (Option<(NanoTime, bool)>, Vec<Span>) {
    let Some(first) = spans.iter().position(|s| !window.opens_after(s.end)) else {
        let clean = spans.last().is_none_or(|s| s.clean);
        return (window.from.map(|from| (from, clean)), Vec::new());
    };
    let absent = window
        .from
        .filter(|from| spans[first].start > *from)
        .map(|from| (from, first == 0 || spans[first - 1].clean));
    let from = window.from.unwrap_or(NanoTime::ZERO);
    let clipped = spans
        .into_iter()
        .skip(first)
        .take_while(|span| span.start <= window.to)
        .map(|mut span| {
            span.segments
                .retain(|s| s.start <= window.to && s.last_row.unwrap_or(s.start) >= from);
            Span {
                start: span.start.max(from),
                end: span.end.min(window.to),
                goes_on: span.end > window.to,
                ..span
            }
        })
        .collect();
    (absent, clipped)
}

/// Join `segments`, sorted by start, into unbroken stretches.
///
/// A stretch does not end cleanly if the files say more was recorded after it: its
/// last segment rolled on to one that is not there, or the next segment's number
/// says there was one between them.
fn spans(segments: Vec<ArrowSegment>) -> Vec<Span> {
    let starts: HashSet<NanoTime> = segments.iter().map(|s| s.start).collect();
    let mut spans: Vec<Span> = Vec::new();
    for segment in segments {
        let (start, end) = (segment.start, segment.end());
        let lost_next = segment.rolled && !starts.contains(&end);
        if lost_next {
            log::warn!(
                "arrow_read_capture: the recorder went on from {} to another file at {end}, and \
                 there is none that starts then",
                segment.path.display()
            );
        }
        if segment.missing_before {
            log::warn!(
                "arrow_read_capture: the file numbered before {} is missing",
                segment.path.display()
            );
        }
        let clean = segment.closed.is_some() && !lost_next;
        match spans.last_mut() {
            // A segment starting exactly where a clean one ends is the same
            // recorder carrying on; after an abrupt one it is a restart.
            Some(span) if start < span.end || (start == span.end && span.clean) => {
                if end > span.end {
                    (span.end, span.clean) = (end, clean);
                } else if end == span.end {
                    span.clean &= clean;
                }
                span.segments.push_back(segment);
            }
            previous => {
                if let Some(previous) = previous {
                    previous.clean &= !segment.missing_before;
                }
                spans.push(Span {
                    segments: VecDeque::from([segment]),
                    start,
                    end,
                    clean,
                    goes_on: false,
                });
            }
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(start: u64, last_row: u64, closed: Option<u64>) -> ArrowSegment {
        ArrowSegment {
            path: PathBuf::new(),
            start: NanoTime::new(start),
            last_row: Some(NanoTime::new(last_row)),
            closed: closed.map(NanoTime::new),
            rolled: false,
            missing_before: false,
            time_column: "time".to_owned(),
        }
    }

    /// `(start, end, clean, number of segments)` of each span.
    fn joined(segments: Vec<ArrowSegment>) -> Vec<(u64, u64, bool, usize)> {
        spans(segments)
            .iter()
            .map(|s| (s.start.into(), s.end.into(), s.clean, s.segments.len()))
            .collect()
    }

    #[test]
    fn a_partition_roll_is_one_span_and_a_restart_is_two() {
        assert_eq!(
            joined(vec![segment(0, 5, Some(10)), segment(10, 12, Some(20))]),
            [(0, 20, true, 2)]
        );
        assert_eq!(
            joined(vec![segment(0, 5, Some(10)), segment(11, 12, None)]),
            [(0, 10, true, 1), (11, 12, false, 1)]
        );
        // Killed at its last row, and restarted in the same instant.
        assert_eq!(
            joined(vec![segment(0, 10, None), segment(10, 12, Some(20))]),
            [(0, 10, false, 1), (10, 20, true, 1)]
        );
    }

    #[test]
    fn a_stretch_with_a_file_missing_after_it_is_not_clean() {
        let rolled = |start, last_row, closed| ArrowSegment {
            rolled: true,
            ..segment(start, last_row, Some(closed))
        };
        let after_missing = |start, last_row, closed| ArrowSegment {
            missing_before: true,
            ..segment(start, last_row, Some(closed))
        };
        // Rolled on to a file that is not there, last and in the middle.
        assert_eq!(joined(vec![rolled(0, 5, 10)]), [(0, 10, false, 1)]);
        assert_eq!(
            joined(vec![rolled(0, 5, 10), segment(12, 13, Some(20))]),
            [(0, 10, false, 1), (12, 20, true, 1)]
        );
        assert_eq!(
            joined(vec![segment(0, 5, Some(10)), after_missing(12, 13, 20)]),
            [(0, 10, false, 1), (12, 20, true, 1)]
        );
        // Another recorder was there throughout: rows are missing, but no gap is.
        assert_eq!(
            joined(vec![segment(0, 15, Some(18)), after_missing(12, 13, 20)]),
            [(0, 20, true, 2)]
        );
    }

    /// A recorder beside this one, running or stopped a moment ago, has rows
    /// later than this run's start, and they say nothing about the clock. A
    /// segment written later than it is now does.
    #[test]
    fn a_recorder_running_alongside_does_not_convict_the_clock() {
        use super::super::{ArrowSinkOps, ArrowWriteOptions};
        use wingfoil::{RunFor, RunMode};
        #[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
        struct N {
            n: u64,
        }
        let path = std::env::temp_dir().join(format!("wf_clock_{}.arrows", std::process::id()));
        let now = u64::from(NanoTime::now());
        // An hour ahead of the clock, as a run before the clock went back.
        let row = NanoTime::new(now + 3_600_000_000_000);
        let g = GraphBuilder::new();
        let options = ArrowWriteOptions {
            segments: true,
            ..Default::default()
        };
        let _sink = g
            .replay([(N::default(), row)])
            .arrow_write_with_options(&path, options)
            .unwrap();
        g.build()
            .run(RunMode::HistoricalFrom(row), RunFor::Forever)
            .unwrap();
        let segment = path.with_extension("000001.arrows");
        // Closed or cut off, it was written later than it is now.
        let err = check_clock(&segment).unwrap_err().to_string();
        assert!(err.contains("the clock has gone back"), "{err}");
        std::fs::remove_file(marker_path(&segment)).unwrap();
        assert!(check_clock(&segment).is_err());
        std::fs::remove_file(&segment).unwrap();

        // One that ended a moment ago is a recorder that ran beside this one,
        // however long before that this run started.
        let g = GraphBuilder::new();
        let options = ArrowWriteOptions {
            segments: true,
            ..Default::default()
        };
        let row = NanoTime::new(now);
        let _sink = g
            .replay([(N::default(), row)])
            .arrow_write_with_options(&path, options)
            .unwrap();
        g.build()
            .run(RunMode::HistoricalFrom(row), RunFor::Forever)
            .unwrap();
        assert!(check_clock(&segment).is_ok());
        std::fs::remove_file(marker_path(&segment)).unwrap();
        assert!(check_clock(&segment).is_ok());
        std::fs::remove_file(&segment).unwrap();
    }

    #[test]
    fn overlapping_recorders_cover_for_each_other() {
        // One is killed at 5 while the other runs on; the later end decides.
        assert_eq!(
            joined(vec![
                segment(0, 5, None),
                segment(2, 18, Some(20)),
                segment(15, 25, None)
            ]),
            [(0, 25, false, 3)]
        );
    }

    #[test]
    fn a_segment_with_no_rows_ends_where_it_starts() {
        let mut empty = segment(7, 0, None);
        empty.last_row = None;
        assert_eq!(empty.end(), NanoTime::new(7));
        // Rolled into, then killed before a row: the end is not a clean one.
        assert_eq!(
            joined(vec![segment(0, 5, Some(7)), empty]),
            [(0, 7, false, 2)]
        );
    }
}
