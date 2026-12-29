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
//!   stops in the stream.

use std::collections::{HashMap, VecDeque};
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

/// Record that `segment` was finished and its recorder was running until `end`.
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
) -> Result<()> {
    let bytes = std::fs::metadata(segment)?.len();
    let mut text = format!("end={}\nbytes={bytes}\n", u64::from(end));
    if let Some(last_row) = last_row {
        text.push_str(&format!("last_row={}\n", u64::from(last_row)));
    }
    if let Some(digest) = digest {
        text.push_str(&format!("xxh64={}\n", hex(digest)));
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

/// What a segment's marker says.
#[derive(Debug, PartialEq)]
pub(super) struct Closed {
    end: NanoTime,
    bytes: u64,
    last_row: Option<NanoTime>,
    /// Of the segment's bytes; `None` in a marker from before it was recorded.
    pub(super) digest: Option<u64>,
}

/// A segment's marker; `None` if there is none, or none that can be believed.
pub(super) fn read_marker(segment: &Path) -> Option<Closed> {
    let text = match std::fs::read(marker_path(segment)) {
        Ok(text) => text,
        Err(_) => return None,
    };
    let why = match parse_marker(&text) {
        None => "has a damaged marker",
        Some(closed) if std::fs::metadata(segment).ok()?.len() != closed.bytes => {
            "is not the size it was closed at"
        }
        Some(closed) => return Some(closed),
    };
    log::warn!("arrow: {} {why}; treating it as cut off", segment.display());
    None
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
/// A segment that was closed costs a read of its header and marker, so damage to
/// its rows is for a replay to find. One that was not is read through, its time
/// column decoded, to find its last row. A file that ends inside its header is
/// left out: its recorder died before it could say when it started.
///
/// # Errors
///
/// If the path cannot be read, holds no `.arrows` file, or holds one that is
/// damaged where it was read, is not an Arrow IPC stream or was not written with
/// `segments` (which records nothing about when it ran: read it with
/// [`arrow_read`](super::arrow_read)).
pub fn arrow_segments(path: impl AsRef<Path>) -> Result<Vec<ArrowSegment>> {
    list_segments(path.as_ref(), true)
}

fn list_segments(path: &Path, verify: bool) -> Result<Vec<ArrowSegment>> {
    let mut segments = Vec::new();
    for file in columnar::input_files(path, EXTENSION, "arrow_segments")?
        .into_iter()
        .flatten()
    {
        segments.extend(read_segment(&file, verify)?);
    }
    segments.sort_by(|a, b| (a.start, &a.path).cmp(&(b.start, &b.path)));
    Ok(segments)
}

fn read_segment(path: &Path, verify: bool) -> Result<Option<ArrowSegment>> {
    let marker = read_marker(path);
    let Some(schema) = open_stream(path, true, marker.as_ref(), None, verify)?.schema() else {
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
    let (last_row, closed) = match marker {
        Some(marker) => (marker.last_row, Some(marker.end)),
        None => (scan_last_row(path, &schema, time_column, verify)?, None),
    };
    Ok(Some(ArrowSegment {
        path: path.to_path_buf(),
        start: NanoTime::new(start),
        last_row,
        closed,
        time_column: time_column.clone(),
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
    /// A recorder is running from here. The first item of every capture.
    Started,
    /// A captured row, at the graph time it was captured.
    Row(T),
    /// No recorder is known to be running from here.
    Stopped {
        /// `true`: the recorder shut down and this is when, whether its run
        /// finished or failed. `false`: it was
        /// killed (or is still writing), and this is its last row; it went on
        /// for an unknown time without recording another.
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
    const ADAPTER: &str = "arrow_read_capture";
    let path = path.as_ref();
    let segments = list_segments(path, options.verify)?;
    let Some(first) = segments.first() else {
        anyhow::bail!("{ADAPTER}: no readable segment under {}", path.display());
    };
    if let Some(other) = segments.iter().find(|s| s.time_column != first.time_column) {
        anyhow::bail!(
            "{ADAPTER}: {} names its time column `{}` and {} names it `{}`; \
             one capture has one time column",
            first.path.display(),
            first.time_column,
            other.path.display(),
            other.time_column
        );
    }
    let time = RowTime::<fn(&T) -> NanoTime>::Column(first.time_column.clone());
    let spans = spans(segments);
    produce_async(
        g,
        move |_p: RunParams| async move {
            Ok(async_stream::stream! {
                // A segment its marker vouches for is read as a whole file: a
                // batch cut short in one is damage, not a killed writer.
                let open = |path: &Path| {
                    open_stream(path, true, read_marker(path).as_ref(), None, options.verify)
                };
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
                            Ok(Some((t, row))) => yield Ok((t, CaptureItem::Row(row))),
                            Ok(None) => break,
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        }
                    }
                    yield Ok((span.end, CaptureItem::Stopped { clean: span.clean }));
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
}

/// Join `segments`, sorted by start, into unbroken stretches.
fn spans(segments: Vec<ArrowSegment>) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    for segment in segments {
        let (start, end, clean) = (segment.start, segment.end(), segment.closed.is_some());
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
            _ => spans.push(Span {
                segments: VecDeque::from([segment]),
                start,
                end,
                clean,
            }),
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
