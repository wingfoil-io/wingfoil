//! An Apache Arrow IPC **streaming-format** file adapter (`.arrows`) — a
//! serde-typed, lazy, bounded-memory replay **source** and an append-only,
//! crash-tolerant file **sink**, with optional Hive-style time
//! partitioning. The columnar cousin of the [`csv`](crate::adapters::csv)
//! adapter.
//!
//! Records are ordinary Rust structs that implement [`serde::Serialize`] /
//! [`serde::de::DeserializeOwned`] — the same named structs the csv adapter
//! takes. [`serde_arrow`] maps them to and from Arrow record batches, so a
//! record type needs no Arrow-specific code.
//!
//! **This is the live-capture format.** Rows reach the OS as self-contained IPC
//! messages, so a file is readable while it is being written and a crash loses
//! only the rows not yet written: by default at most a second's worth, or with
//! [`flush_every_tick`](ArrowWriteOptions::flush_every_tick) the tick in
//! flight. It is not guaranteed delivery; a feed that must not lose a message
//! wants a log built for that. The
//! `parquet` adapter is the compact archive / backtest format, built on the
//! same columnar core (`adapters/arrow/columnar.rs`); compacting a capture is
//! just a graph — `arrow_read(dir)` into `parquet_write_partitioned(...)`.
//!
//! # Deviations
//!
//! **None from legacy — there is no legacy `arrow` adapter.** This module is new
//! capability in wingfoil (like [`lines`](crate::adapters::lines) and
//! [`ws`](crate::adapters::ws)), so nothing here can regress against a parity
//! oracle and the deviation register carries no row for it. One departure from
//! the `/new-adapter` conventions is deliberate:
//!
//! 1. **The sink is `for_each` + [`finally`](crate::fluent::StreamOps::finally),
//!    not `for_each_mut`.** The writer must be *finished* at teardown — the
//!    pending rows written and the end-of-stream marker appended — and
//!    `for_each_mut` has no end-of-run hook. The writer lives in an
//!    `Rc<RefCell<_>>` shared by the per-tick closure and the `finally`
//!    closure; `finally` runs even when a cycle aborts the run, so the file
//!    holds every row pushed before the abort.
//!
//! # Layering
//!
//! Following the [`lines`](crate::adapters::lines) / [`csv`](crate::adapters::csv)
//! pattern, the adapter is *not* in the [`prelude`](crate::prelude). Bring in
//! what you need explicitly:
//!
//! - **Source** — the free builder function [`arrow_read`] on a
//!   [`GraphBuilder`] (and [`arrow_read_with_options`] for
//!   [`ArrowReadOptions`]): deterministic historical replay of an `.arrows`
//!   file or a directory tree of them, emitting `Stream<Burst<T>>`.
//!   [`arrow_read_capture`] replays a segmented capture with its recorder's
//!   starts and stops in the stream.
//! - **Sink** — the [`ArrowSinkOps`] extension trait on `Stream<Burst<T>>` (and,
//!   for convenience, `Stream<T>` — each value auto-wrapped into a one-element
//!   burst), enabled with `use wingfoil::adapters::arrow::ArrowSinkOps;`.
//!   [`arrow_write`](ArrowSinkOps::arrow_write) writes one file;
//!   [`arrow_write_partitioned`](ArrowSinkOps::arrow_write_partitioned) writes a
//!   Hive-partitioned tree (granularity [`TimePartition`]).
//!
//! # Historical replay (the burst model)
//!
//! [`arrow_read`] opens the file and reads its schema message at wiring
//! (fail-fast: a missing path, a file that is not an Arrow IPC stream, or a
//! directory with no `.arrows` file is an `Err` before the run), then streams
//! its rows **lazily** over a
//! [`produce_async`](crate::async_source::produce_async) producer: one record
//! batch is read, deserialized into `T`s and drained before the next is
//! touched, each row stamped with `get_time(&record)`. The channel receiver
//! groups rows sharing a timestamp into one atomic [`Burst`] and
//! replays them deterministically on the graph clock — lossless, in order,
//! independent of wall-clock. Timestamps must be **non-decreasing** across the
//! whole replay (an out-of-order row aborts the run); run with
//! `RunMode::HistoricalFrom(t)` at or before the first row. Under
//! `RunMode::RealTime` rows are delivered as they decode, not paced to their
//! timestamps.
//!
//! **Memory is bounded by the file's batches, not its size.** The reader holds
//! one decoded record batch (and its `Vec<T>`) at a time, and
//! [`ArrowReadOptions::buffer_size`] bounds how many timestamp-groups the
//! producer may run ahead of the graph. The default is bounded; `None` opts in
//! to an unbounded look-ahead. Batches are whatever the writer wrote — from
//! this adapter's sink, up to
//! [`batch_size`](ArrowWriteOptions::batch_size) rows — so there is no
//! reader-side batch size.
//!
//! Columns the file has that `T` does not name are ignored, so a file written by
//! [`arrow_write`](ArrowSinkOps::arrow_write) reads back into the record type
//! that produced it without its `time` column appearing in `T`. To replay a
//! capture at the graph times that wrote it, name the column in `T` as an
//! `i64` (nanoseconds since the epoch — the `Timestamp` column does not
//! deserialize into `u64` or [`NanoTime`]) and stamp with
//! `|r| NanoTime::new(r.time as u64)`.
//!
//! # Hive partitioning
//!
//! [`arrow_write_partitioned`](ArrowSinkOps::arrow_write_partitioned) takes a
//! **root directory** and a [`TimePartition`], and writes each row to the file
//! for its graph time's partition, laid out the way Hive, Spark, DuckDB,
//! pyarrow and pandas discover natively — nested `key=value` directories in
//! **UTC**, zero-padded so lexical order is time order:
//!
//! ```text
//! root/year=2026/month=10/day=04/hour=09/data.arrows     # TimePartition::Hour
//! root/year=2026/month=10/day=04/data.arrows             # TimePartition::Day
//! root/year=2026/month=10/data.arrows                    # TimePartition::Month
//! root/year=2026/data.arrows                             # TimePartition::Year
//! ```
//!
//! Graph time is monotonic in both run modes, so partitions arrive in order and
//! the sink keeps **one file open**: when a row's partition differs from the
//! open file's, that file is finished and the next one created (its directory
//! on demand). A burst shares one graph time, so it never straddles two
//! partitions, and a partition with no rows gets no directory. Each file still
//! carries the `time` column, so it is self-describing without its path.
//!
//! The file inside each partition is [`ArrowWriteOptions::file_name`]
//! (`data.arrows` by default) and is **truncated** if it exists: a run into a
//! root that already holds the partition it is in destroys that partition's
//! rows. A capture that will be restarted wants
//! [`segments`](#surviving-a-restart).
//!
//! Given a **directory**, [`arrow_read`] walks it recursively for `*.arrows`
//! files (ignoring everything else) and replays them as a single stream, so a
//! tree written at any granularity reads back as the stream that wrote it.
//! Directories are replayed in path order, one after another; the files within
//! one directory — one partition, possibly written by several runs under
//! different file names — are **merged by time**, ties going to the file that
//! sorts first. The first directory's files are opened at wiring; the rest as
//! the replay reaches them, one directory at a time.
//!
//! # Sink
//!
//! [`ArrowSinkOps::arrow_write`] traces the Arrow schema from `T`'s serde shape,
//! creates the file and writes the IPC schema message at wiring (fail-fast; a
//! type that cannot be traced — not a struct with named fields — is a wiring
//! error naming it). Each tick pushes the burst's rows into a `serde_arrow`
//! builder one record at a time — a leading `time` column carrying the graph
//! time as `Timestamp(Nanosecond, None)`, then `T`'s fields. When
//! [`batch_size`](ArrowWriteOptions::batch_size) rows are pending, when the
//! oldest has waited [`flush_interval`](ArrowWriteOptions::flush_interval), or
//! at the end of the tick with
//! [`flush_every_tick`](ArrowWriteOptions::flush_every_tick),
//! the pending rows become one record batch, appended and flushed to the OS
//! (not `fsync`ed — a power cut is the OS's to survive). Teardown writes what
//! is still pending plus the end-of-stream marker. A file cut off anywhere after
//! its schema message (a crash, a copy taken mid-write) still reads back to its
//! last complete batch; the reader logs a warning if it drops a partial one.
//!
//! The sink is run-mode agnostic: the `time` column is the replayed engine time
//! in a backtest and the live engine time in real time. Set
//! [`ArrowWriteOptions::time_column`] to `None` to write `T`'s columns only.
//! Every I/O or serialization error aborts the run with `arrow_write` and path
//! context.
//!
//! # Surviving a restart
//!
//! By default a sink **truncates** the file it opens, which is right for the
//! output of a backtest and wrong for a capture: restart the recorder and what
//! it had is gone (all of it for [`arrow_write`](ArrowSinkOps::arrow_write), the
//! current partition for a partitioned sink). A stream file cannot safely be
//! appended to either, since a killed writer leaves no end marker and possibly
//! half a batch.
//!
//! So [`ArrowWriteOptions::segments`] never opens a file that exists. Each run
//! creates a new numbered one beside the last, when the run starts:
//!
//! ```text
//! root/year=2026/month=10/day=04/hour=09/data.000001.arrows   # killed at 09:20
//! root/year=2026/month=10/day=04/hour=09/data.000002.arrows   # restarted at 09:21
//! root/year=2026/month=10/day=04/hour=10/data.000001.arrows   # the same run, next hour
//! ```
//!
//! [`arrow_read`] on the **directory** replays them as one stream in time order.
//! There is no lock file: the filesystem refuses to create a name twice, so two
//! recorders pointed at one directory, by accident or as a redundant pair, take
//! different numbers and cannot touch each other's files. (Their rows are then
//! both there, and a replay delivers both.) Keep one capture to a directory,
//! because a directory reads back as one stream.
//!
//! Three things to know before turning it on:
//!
//! - **Start in an empty directory.** A file written without `segments` beside
//!   the numbered ones records nothing about when it ran, and
//!   [`arrow_segments`] and [`arrow_read_capture`] refuse the directory. Move
//!   the old file out, or read the lot with [`arrow_read`].
//! - **[`arrow_read`] opens every file of a directory at once**, so a recorder
//!   restarted hundreds of times into one unpartitioned directory can run it
//!   out of file descriptors. Partition the capture, or replay it with
//!   [`arrow_read_capture`], which holds open only the files that overlap.
//! - **One capture has one time column.** Change
//!   [`time_column`](ArrowWriteOptions::time_column) between runs and
//!   [`arrow_read_capture`] refuses the capture at wiring.
//!
//! # Was the feed quiet, or was nobody recording?
//!
//! The rows alone cannot say. So a segment also records, on the clock of its
//! rows, **when its recorder started** (in its schema metadata) and, once
//! finished, **when it stopped** (in a small marker beside it,
//! `_data.000001.arrows.closed`, renamed into place whole). A segment without a
//! marker was cut off: its recorder was running at the last row and for some
//! unknown time after. A failed write leaves no marker either. A run aborted by
//! something else does, because the sink still shut down in order.
//!
//! - [`arrow_segments`] lists a capture's segments with those times.
//! - [`arrow_read_capture`] replays the capture with the recorder's starts and
//!   stops in the stream: a [`CaptureItem`] is a row, `Started`, or
//!   `Stopped { clean }`. They are in-band, like the status items of
//!   [`ws_items`](crate::adapters::ws), so a graph sees them in order with the
//!   rows, and can treat a stop exactly as it would treat losing its feed.
//!
//! What is *not* knowable is how long a killed recorder outlived its last row,
//! so a gap after a kill is reported from that row and may be shorter than it
//! looks. On a feed that can be silent for long, merge a slow `ticker` into the
//! captured stream as a row of its own: every tick then bounds it.
//!
//! Three more limits, all from reading the clock the rows are on:
//!
//! - **A clock that steps back across a restart hides the gap.** The second
//!   run's segment then starts before the first one's last row, which is what
//!   two overlapping recorders look like, and the two read as one stretch.
//! - **A capture listed while its recorder is rolling to the next partition can
//!   look cleanly stopped.** The old file is closed a moment before the new one
//!   exists. Replaying a live capture is a snapshot; list it again to be sure.
//! - **[`arrow_read_capture`] replays from the capture's start.** Its first
//!   item is `Started` at the first segment's start, so run it with
//!   `RunMode::HistoricalFrom(t)` at or before that; a later `t` is an error
//!   rather than a replay of part of the capture.
//!
//! ## After a hard kill
//!
//! | Killed | What is left |
//! |---|---|
//! | before the first file's schema message is out | nothing usable; the file is skipped, and that run is not known to have happened |
//! | with rows pending (the default) | all but the pending rows: at most `flush_interval` of them (a second), and fewer than `batch_size` |
//! | between ticks, with `flush_every_tick` | every row |
//! | during a write | every batch before it; the one being written is dropped on read |
//! | while finishing | every row; if the marker was not out, the segment reads as cut off |
//!
//! That is a *process* dying. Nothing is `fsync`ed, so a power cut or kernel
//! crash can also lose what the OS had not written back.
//!
//! # Compression
//!
//! Off by default. With the `arrow-zstd` cargo feature,
//! [`ArrowWriteOptions::compression`] takes `ArrowCompression::Zstd` and every
//! column buffer is compressed on its own. A reader needs no option — each batch
//! names its codec — but it does need the same feature: without it a compressed
//! batch fails to decode. lz4 streams are not supported.
//!
//! **The gain comes from the batch, not the codec.** A batch carries the best
//! part of a kilobyte of uncompressed framing whatever it holds — a description
//! of every column's buffers, each padded — and shares no history with the
//! batch before it. So a one-row batch is mostly framing, and compressing it
//! gains nothing. Measured on 200,000 one-row ticks of ~130-byte JSON-like
//! text, optimized build:
//!
//! | Batch | Uncompressed | zstd |
//! |---|---|---|
//! | one per tick | 1088 bytes/row, 5.3 µs | 1147 bytes/row, 14.1 µs |
//! | 64 rows | 176 bytes/row, 0.9 µs | 38 bytes/row, 1.3 µs |
//! | 1024 rows | 166 bytes/row, 0.7 µs | 22 bytes/row, 0.9 µs |
//!
//! That is why batching is the default, and why it is bounded two ways: a batch
//! is written when [`batch_size`](ArrowWriteOptions::batch_size) rows are
//! pending, or when the oldest has waited
//! [`flush_interval`](ArrowWriteOptions::flush_interval). A busy feed fills
//! batches and compresses well; a slow one writes small batches of what little
//! it has, and is never more than the interval behind.

mod capture;
pub(crate) mod columnar;

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use arrow_array::RecordBatch;
use arrow_ipc::reader::StreamReader;
use arrow_ipc::writer::{IpcWriteOptions, StreamWriter};
use arrow_schema::{ArrowError, SchemaRef};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wingfoil::NanoTime;

use crate::fluent::{GraphBuilder, Stream, StreamOps};
use crate::{Burst, burst};

pub use capture::{ArrowSegment, CaptureItem, arrow_read_capture, arrow_segments};
pub use columnar::TimePartition;
use columnar::{BatchFileWriter, SinkConfig, SinkTarget};

/// The file extension [`arrow_read`] looks for in a directory, and the one the
/// partitioned sink's default [`file_name`](ArrowWriteOptions::file_name)
/// carries — the conventional suffix for the Arrow IPC *streaming* format.
const EXTENSION: &str = "arrows";

/// Knobs for [`arrow_read_with_options`]; [`arrow_read`] uses the default.
///
/// The default is **bounded** — that is the point of a streaming reader — and
/// is pinned by a unit test, because a default is a compatibility surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrowReadOptions {
    /// How far the producer may run ahead of the graph, in timestamp-groups
    /// (see [`produce_async`](crate::async_source::produce_async)); `None` is
    /// unbounded. Default `Some(1024)`.
    pub buffer_size: Option<usize>,
}

impl Default for ArrowReadOptions {
    fn default() -> Self {
        Self {
            buffer_size: Some(1024),
        }
    }
}

/// The codec applied to every column buffer of the batches the sink writes. See
/// the [module docs](self#compression) for what it does and does not save.
///
/// Only the codecs compiled into this build are offered; the enum is
/// `#[non_exhaustive]` so more can be added without a breaking change.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ArrowCompression {
    /// No compression. The default.
    #[default]
    Uncompressed,
    /// Zstandard at its default level. Needs the `arrow-zstd` feature.
    #[cfg(feature = "arrow-zstd")]
    Zstd,
}

impl ArrowCompression {
    fn ipc_options(self) -> Result<IpcWriteOptions> {
        let codec = match self {
            Self::Uncompressed => None,
            #[cfg(feature = "arrow-zstd")]
            Self::Zstd => Some(arrow_ipc::CompressionType::ZSTD),
        };
        IpcWriteOptions::default()
            .try_with_compression(codec)
            .context("arrow_write: setting the IPC compression codec")
    }
}

/// Knobs for [`ArrowSinkOps::arrow_write_with_options`] and
/// [`ArrowSinkOps::arrow_write_partitioned_with_options`]; the plain methods use
/// the default, which is pinned by a unit test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrowWriteOptions {
    /// Most rows in one record batch: once this many are pending they are
    /// written, mid-tick if need be. Default `1024`. A value of `0` is treated
    /// as `1`.
    pub batch_size: usize,
    /// Write the pending rows as a batch at the end of every tick, so each
    /// tick is on disk before the next cycle. Default `false`: a batch of one
    /// tick is mostly framing (about 1 KiB around a row of 130 bytes), and
    /// compression has nothing to work on. Turn it on for a capture that must
    /// not lose a tick to a kill. With `false`, rows are written when
    /// `batch_size` fills, when [`flush_interval`](Self::flush_interval) is up,
    /// when a partitioned sink moves to the next partition, and at teardown;
    /// a kill loses the rows still pending.
    pub flush_every_tick: bool,
    /// Write the pending rows once the oldest has waited this long, so a kill
    /// loses at most this much of a feed too slow to fill a batch. Default one
    /// second; `None` for no such bound. Measured on the graph's clock. In real
    /// time the sink wakes itself when the bound falls due, so a feed that has
    /// gone quiet is still written. In a backtest nothing is waiting on the
    /// file: overdue rows are written when the next tick finds them, or at
    /// teardown, and the files come out the same on every run. Not used with
    /// [`flush_every_tick`](Self::flush_every_tick).
    ///
    /// That wake-up is a cycle of the graph like any other. A real-time run
    /// counted in cycles (`RunFor::Cycles`) spends one on it, and a run that
    /// would otherwise end with nothing left to do lasts until the pending rows
    /// are written. `None` or `flush_every_tick` gives neither, and nor does an
    /// interval too long to come up (`Duration::MAX`), which is never
    /// scheduled.
    pub flush_interval: Option<Duration>,
    /// Name of the leading graph-time column, a nanosecond `Timestamp` with no
    /// time zone; `None` writes `T`'s columns only. Default `Some("time")`,
    /// matching the csv sink's leading `time` column.
    pub time_column: Option<String>,
    /// **Partitioned writes only.** The file created inside each partition
    /// directory. Default `data.arrows`. Keep the `.arrows` extension if the
    /// tree is to be read back with [`arrow_read`].
    pub file_name: String,
    /// The codec for every batch. Default [`ArrowCompression::Uncompressed`].
    pub compression: ArrowCompression,
    /// Give every run its own files instead of truncating what is there: the
    /// sink writes `data.000001.arrows`, the run after it
    /// `data.000002.arrows`, and so on, for a single file and inside each
    /// partition alike. Default `false`. Turn it on for a capture that will be
    /// restarted — see the [module docs](self#surviving-a-restart). Each file
    /// also records when its recorder was running, for [`arrow_segments`] and
    /// [`arrow_read_capture`]; that needs a [`time_column`](Self::time_column).
    pub segments: bool,
}

impl Default for ArrowWriteOptions {
    fn default() -> Self {
        Self {
            batch_size: 1024,
            flush_every_tick: false,
            flush_interval: Some(Duration::from_secs(1)),
            time_column: Some("time".to_owned()),
            file_name: format!("data.{EXTENSION}"),
            compression: ArrowCompression::default(),
            segments: false,
        }
    }
}

/// Deterministic historical replay of an Arrow IPC stream file — or a directory
/// tree of them — with the default [`ArrowReadOptions`]. See
/// [`arrow_read_with_options`].
///
/// # Errors
///
/// As [`arrow_read_with_options`].
pub fn arrow_read<T, F>(
    g: &GraphBuilder,
    path: impl AsRef<Path>,
    get_time: F,
) -> Result<Stream<Burst<T>>>
where
    T: Clone + Default + DeserializeOwned + Send + 'static,
    F: Fn(&T) -> NanoTime + Send + 'static,
{
    arrow_read_with_options(g, path, get_time, ArrowReadOptions::default())
}

/// Deterministic historical replay of an Arrow IPC stream file — or, given a
/// directory, of every `*.arrows` file under it in path order (a
/// Hive-partitioned tree reads back in time order): each record is emitted as
/// a [`Burst<T>`] on the graph clock at `get_time(&record)`, with records
/// sharing a timestamp grouped into one atomic burst.
///
/// The (first) file is opened and its schema message read at wiring
/// (fail-fast); record batches are then read **lazily**, one at a time, over a
/// [`produce_async`](crate::async_source::produce_async) producer paced by
/// [`buffer_size`](ArrowReadOptions::buffer_size) — the file is never read
/// into memory up front. Run the graph with `RunMode::HistoricalFrom(t)` where
/// `t` is at or before the first record's timestamp. Columns `T` does not name
/// are ignored. See the module docs for the memory story.
///
/// # Errors
///
/// Returns an error at **wiring time** if the path cannot be opened
/// (`"arrow_read: failed to open …"`), is not an Arrow IPC stream
/// (`"arrow_read: failed to read the Arrow IPC stream header of …"`), or is a
/// directory with no `*.arrows` file under it (`"arrow_read: no .arrows files
/// under …"`). A later file that cannot be opened, or a batch that fails to
/// decode or deserialize into `T`, does not panic — it surfaces as a run
/// failure **mid-stream**, with `arrow_read` and file context, as the reader
/// reaches it. Record timestamps must be non-decreasing across the whole
/// replay; an out-of-order record fails the run.
pub fn arrow_read_with_options<T, F>(
    g: &GraphBuilder,
    path: impl AsRef<Path>,
    get_time: F,
    options: ArrowReadOptions,
) -> Result<Stream<Burst<T>>>
where
    T: Clone + Default + DeserializeOwned + Send + 'static,
    F: Fn(&T) -> NanoTime + Send + 'static,
{
    let files = columnar::input_files(path.as_ref(), EXTENSION, "arrow_read")?;
    let skip_headerless = path.as_ref().is_dir();
    columnar::replay_batch_files(
        g,
        "arrow_read",
        files,
        move |path: &Path| open_stream(path, skip_headerless, false, None),
        get_time,
        options.buffer_size,
    )
}

/// Open one file and read its schema message. Reads no record batch.
///
/// With `skip_headerless`, a file whose writer died before its schema message
/// was out reads as a file with no rows, which is what it is. That is for files
/// found in a directory, where one unlucky start should not make every other
/// file unreadable; a file named by the caller is an error. `projection` names
/// the columns to decode, by index; `None` is all of them.
///
/// `complete` says the file is known to be whole — a segment whose marker
/// vouches for its size. Nothing about such a file is excused as a writer
/// killed part-way: a short header or a short batch is an error.
fn open_stream(
    path: &Path,
    skip_headerless: bool,
    complete: bool,
    projection: Option<Vec<usize>>,
) -> Result<IpcBatches> {
    let display = path.display();
    let file = File::open(path).with_context(|| format!("arrow_read: failed to open {display}"))?;
    let len = file
        .metadata()
        .with_context(|| format!("arrow_read: failed to read {display}"))?
        .len();
    let reader = match StreamReader::try_new_buffered(EofProbe::new(file), projection) {
        Ok(reader) => Some(reader),
        Err(e) => {
            let cut_short = skip_headerless
                && !complete
                && ends_inside_header(path, len)?
                && !whole_message_after(path, 0, len)?;
            if !cut_short {
                return Err(anyhow::Error::new(e).context(format!(
                    "arrow_read: failed to read the Arrow IPC stream header of {display}"
                )));
            }
            log::warn!(
                "arrow_read: {display} ends before its schema message does, so it holds no rows \
                 (its writer was killed as it started); skipping it"
            );
            None
        }
    };
    Ok(IpcBatches {
        path: path.to_path_buf(),
        reader,
        len,
        complete,
        done: false,
    })
}

/// Whether a file is the start of an Arrow IPC stream and nothing more: empty,
/// or cut off within the first message (a continuation marker, a length, and
/// that many bytes).
///
/// Judged on the file's first `file_len` bytes, its length when the failed read
/// opened it, and not on what it holds now: a recorder that is still running
/// may have finished the header since, and that is no damage.
fn ends_inside_header(path: &Path, file_len: u64) -> Result<bool> {
    const MARKER: [u8; 4] = [0xff; 4];
    let context = || format!("arrow_read: failed to read {}", path.display());
    let file = File::open(path).with_context(context)?.take(file_len);
    let mut head = Vec::new();
    file.take(8).read_to_end(&mut head).with_context(context)?;
    let marker = &head[..head.len().min(4)];
    if *marker != MARKER[..marker.len()] {
        return Ok(false);
    }
    Ok(match head[marker.len()..].try_into() {
        Ok(len) => file_len < 8 + u64::from(u32::from_le_bytes(len)),
        Err(_) => true,
    })
}

/// Whether a whole record-batch message sits somewhere after the message that
/// starts at `from`, within the file's first `upto` bytes.
///
/// This is what tells a damaged length from a file cut short. Both make a
/// message claim more bytes than the file has, and a read of it runs into the
/// end of the file either way. But a writer that was killed wrote nothing after
/// the message it died in, so a whole message further on means the bytes are
/// there and the length is wrong.
///
/// A message is a continuation marker, a length, that many bytes of flatbuffer
/// and the body the flatbuffer declares, all on an 8-byte boundary. A candidate
/// counts only if its flatbuffer verifies and its body fits in the file, which
/// row data does not do by accident. Only run when a read has already failed.
///
/// `upto` is as far as the failed read saw. The file may be longer by now: a
/// recorder that is still running finishes the batch the read ran out in and
/// writes the next, and scanning those would call a healthy capture damaged.
fn whole_message_after(path: &Path, from: u64, upto: u64) -> Result<bool> {
    let context = || format!("arrow_read: failed to read {}", path.display());
    let mut file = File::open(path).with_context(context)?;
    let begin = from.saturating_add(8);
    file.seek(SeekFrom::Start(begin)).with_context(context)?;
    let mut rest = Vec::new();
    file.take(upto.saturating_sub(begin))
        .read_to_end(&mut rest)
        .with_context(context)?;
    let mut at = 0;
    while at + 8 <= rest.len() {
        if is_whole_message(&rest[at..]) {
            return Ok(true);
        }
        at += 8;
    }
    Ok(false)
}

/// Whether `bytes` begins with a whole record-batch or dictionary message.
fn is_whole_message(bytes: &[u8]) -> bool {
    let Some((head, rest)) = bytes.split_first_chunk::<8>() else {
        return false;
    };
    if head[..4] != [0xff; 4] {
        return false;
    }
    let meta_len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if meta_len == 0 || meta_len > rest.len() {
        return false;
    }
    let Ok(message) = arrow_ipc::root_as_message(&rest[..meta_len]) else {
        return false;
    };
    let is_batch = matches!(
        message.header_type(),
        arrow_ipc::MessageHeader::RecordBatch | arrow_ipc::MessageHeader::DictionaryBatch
    );
    let body = u64::try_from(message.bodyLength()).unwrap_or(u64::MAX);
    is_batch && body <= (rest.len() - meta_len) as u64
}

/// A file that counts what is read from it and remembers whether a read ran
/// into its end.
struct EofProbe {
    file: File,
    read: u64,
    hit_eof: bool,
}

impl EofProbe {
    fn new(file: File) -> Self {
        Self {
            file,
            read: 0,
            hit_eof: false,
        }
    }
}

impl Read for EofProbe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.read += n as u64;
        self.hit_eof |= n == 0 && !buf.is_empty();
        Ok(n)
    }
}

/// The batches of one `.arrows` file, ending at the last **complete** one.
///
/// `arrow-ipc` takes end-of-file between two messages as end of stream, but
/// end-of-file inside one is an error. A writer killed part-way through a batch
/// leaves exactly that, and it is no reason to refuse the rows before it, so
/// here it ends the stream too, with a warning.
///
/// Damage is not that, and stays an error. Three things tell them apart:
///
/// - a batch that fails with all its bytes present is damaged;
/// - a batch that runs past the end of the file is damaged if a whole message
///   sits after it ([`whole_message_after`]), and if the file is known to be
///   whole (`complete`);
/// - a stream that ends before the file does — a zeroed tail reads as an
///   end-of-stream marker — has lost what followed.
///
/// What cannot be told apart is damage to the length of the *last* batch of a
/// file nothing vouches for: that reads as a batch cut short.
struct IpcBatches {
    path: PathBuf,
    /// `None` for a file that ends before its schema message does.
    reader: Option<StreamReader<BufReader<EofProbe>>>,
    /// The file's length when it was opened.
    len: u64,
    /// The file is known to be whole; see [`open_stream`].
    complete: bool,
    done: bool,
}

impl IpcBatches {
    /// The file's schema; `None` for a file that ends inside it.
    fn schema(&self) -> Option<SchemaRef> {
        self.reader.as_ref().map(StreamReader::schema)
    }
}

/// How far into the file the reader has consumed.
fn consumed(reader: &StreamReader<BufReader<EofProbe>>) -> u64 {
    let buffered = reader.get_ref();
    buffered.get_ref().read - buffered.buffer().len() as u64
}

impl Iterator for IpcBatches {
    type Item = std::result::Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let reader = self.reader.as_mut()?;
        let display = self.path.display();
        let start = consumed(reader);
        let damaged = |why: String| Some(Err(ArrowError::IpcError(why)));
        match reader.next() {
            Some(Ok(batch)) => Some(Ok(batch)),
            None => {
                self.done = true;
                let end = consumed(reader);
                if end < self.len {
                    return damaged(format!(
                        "the stream ends at byte {end} of {}, with {} bytes after it",
                        self.len,
                        self.len - end
                    ));
                }
                None
            }
            Some(Err(e)) if reader.get_ref().get_ref().hit_eof => {
                self.done = true;
                if self.complete {
                    return damaged(format!(
                        "a record batch at byte {start} runs past the end of a file that was \
                         closed whole: {e}"
                    ));
                }
                let seen = reader.get_ref().get_ref().read;
                match whole_message_after(&self.path, start, seen) {
                    Ok(false) => {}
                    Ok(true) => {
                        return damaged(format!(
                            "a record batch at byte {start} claims more bytes than the file \
                             has, and there are whole batches after it: {e}"
                        ));
                    }
                    Err(scan) => return damaged(format!("{scan:#}: {e}")),
                }
                log::warn!(
                    "arrow_read: {display} ends part-way through a record batch, which is dropped \
                     (its writer was killed, or is still writing): {e}"
                );
                None
            }
            Some(Err(e)) => Some(Err(e)),
        }
    }
}

/// An Arrow IPC stream file sink — the outbound counterpart of [`arrow_read`].
///
/// An extension trait on `Stream<Burst<T>>` — and, for convenience, `Stream<T>`
/// (each value auto-wrapped into a one-element burst) — so `use`ing it enables
/// `stream.arrow_write(path)` chaining. Each emitted burst appends every record
/// as one `(time, record)` row; rows are written as record batches, a batch at
/// least once a second by default (see [`ArrowWriteOptions`]), and the file is finished at
/// teardown. An I/O or serialization error aborts the run with context.
///
/// The two plain methods are provided; an implementor writes the two
/// `*_with_options` forms.
pub trait ArrowSinkOps<T> {
    /// Write each record to `path` as a `(time, record)` row with the default
    /// [`ArrowWriteOptions`], **truncating** the file first (created if
    /// absent) unless [`segments`](ArrowWriteOptions::segments) is set. Returns the sink `Stream<()>`.
    ///
    /// # Errors
    ///
    /// As [`arrow_write_with_options`](Self::arrow_write_with_options).
    fn arrow_write(&self, path: impl AsRef<Path>) -> Result<Stream<()>> {
        self.arrow_write_with_options(path, ArrowWriteOptions::default())
    }

    /// Like [`arrow_write`](Self::arrow_write), with explicit options.
    /// [`file_name`](ArrowWriteOptions::file_name) is ignored: `path` is the
    /// file, or with [`segments`](ArrowWriteOptions::segments) the name the
    /// numbered files are made from, in a directory created if absent.
    ///
    /// # Errors
    ///
    /// Returns an error at wiring time if `T`'s Arrow schema cannot be traced
    /// from its serde shape, if `T` has a field named like
    /// [`time_column`](ArrowWriteOptions::time_column), or if the file cannot
    /// be created or its schema
    /// message written. A per-row serialization or I/O failure, or a failure
    /// to finish the file at teardown, aborts the run with context.
    fn arrow_write_with_options(
        &self,
        path: impl AsRef<Path>,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>>;

    /// Write each record under `root` in a Hive-partitioned layout at the given
    /// granularity (see the module docs), with the default
    /// [`ArrowWriteOptions`]. Returns the sink `Stream<()>`.
    ///
    /// # Errors
    ///
    /// As [`arrow_write_partitioned_with_options`](Self::arrow_write_partitioned_with_options).
    fn arrow_write_partitioned(
        &self,
        root: impl AsRef<Path>,
        partition: TimePartition,
    ) -> Result<Stream<()>> {
        self.arrow_write_partitioned_with_options(root, partition, ArrowWriteOptions::default())
    }

    /// Like [`arrow_write_partitioned`](Self::arrow_write_partitioned), with
    /// explicit options — including the per-partition
    /// [`file_name`](ArrowWriteOptions::file_name).
    ///
    /// # Errors
    ///
    /// Returns an error at wiring time if `T`'s Arrow schema cannot be traced
    /// from its serde shape, if `T` has a field named like
    /// [`time_column`](ArrowWriteOptions::time_column), or if `root` cannot
    /// be created. Each partition's
    /// directory and file are created when its first row arrives, so a failure
    /// there — or a per-row serialization or I/O failure, or a failure to
    /// finish a file — aborts the run with context.
    fn arrow_write_partitioned_with_options(
        &self,
        root: impl AsRef<Path>,
        partition: TimePartition,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>>;
}

impl<T> ArrowSinkOps<T> for Stream<Burst<T>>
where
    T: Serialize + DeserializeOwned + Clone + Default + 'static,
{
    fn arrow_write_with_options(
        &self,
        path: impl AsRef<Path>,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>> {
        let ipc = options.compression.ipc_options()?;
        columnar::wire_batch_sink::<T, IpcFile>(
            self,
            "arrow_write",
            SinkTarget::File(path.as_ref().to_path_buf()),
            sink_config(options),
            ipc,
        )
    }

    fn arrow_write_partitioned_with_options(
        &self,
        root: impl AsRef<Path>,
        partition: TimePartition,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>> {
        let ipc = options.compression.ipc_options()?;
        let file_name = options.file_name.clone();
        columnar::wire_batch_sink::<T, IpcFile>(
            self,
            "arrow_write",
            SinkTarget::Partitioned {
                root: root.as_ref().to_path_buf(),
                partition,
                file_name,
            },
            sink_config(options),
            ipc,
        )
    }
}

/// Single-value convenience: a plain `Stream<T>` (not `Stream<Burst<T>>`)
/// writes each value as one `(time, record)` row, wrapping it into a
/// one-element burst first — so callers never wrap by hand.
///
/// Unambiguous with the `Stream<Burst<T>>` impl for the same reason the csv
/// pair is: `Burst<T>` is not `Serialize` in this build, so a
/// `Stream<Burst<U>>` never matches this impl.
impl<T> ArrowSinkOps<T> for Stream<T>
where
    T: Serialize + DeserializeOwned + Clone + Default + 'static,
{
    fn arrow_write_with_options(
        &self,
        path: impl AsRef<Path>,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>> {
        self.map(|v: &T| -> Burst<T> { burst![v.clone()] })
            .arrow_write_with_options(path, options)
    }

    fn arrow_write_partitioned_with_options(
        &self,
        root: impl AsRef<Path>,
        partition: TimePartition,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>> {
        self.map(|v: &T| -> Burst<T> { burst![v.clone()] })
            .arrow_write_partitioned_with_options(root, partition, options)
    }
}

/// The columnar core's format-independent half of [`ArrowWriteOptions`]
/// (`file_name` travels in the partitioned [`SinkTarget`], `compression` in the
/// writer's [`IpcWriteOptions`]).
fn sink_config(options: ArrowWriteOptions) -> SinkConfig {
    SinkConfig {
        batch_size: options.batch_size,
        time_column: options.time_column,
        flush_every_tick: options.flush_every_tick,
        flush_interval: options.flush_interval,
        segments: options.segments,
    }
}

/// One `.arrows` file: an IPC stream writer over a buffered file. Every batch
/// is flushed to the OS as soon as it is written, which is what makes the file
/// tailable and crash-tolerant.
struct IpcFile {
    writer: StreamWriter<BufWriter<File>>,
}

impl BatchFileWriter for IpcFile {
    type Options = IpcWriteOptions;

    fn create(file: File, schema: &SchemaRef, options: &IpcWriteOptions) -> Result<Self> {
        let mut writer =
            StreamWriter::try_new_with_options(BufWriter::new(file), schema, options.clone())?;
        // The schema message on disk now: a sink that never sees a row still
        // leaves a valid, empty stream behind.
        writer.flush()?;
        Ok(Self { writer })
    }

    fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        self.writer.write(batch)?;
        self.writer.flush()?;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.writer.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Default` is a compatibility surface: pinned so a change is a
    /// decision, not a drift.
    #[test]
    fn read_default_is_bounded() {
        assert_eq!(ArrowReadOptions::default().buffer_size, Some(1024));
    }

    /// A file of two one-row batches, and where its header and first batch end.
    fn two_batches(name: &str) -> (PathBuf, u64, u64) {
        use arrow_array::Int64Array;
        use arrow_schema::{DataType, Field, Schema};
        use std::sync::Arc;

        let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
        let batch = |n| {
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![n]))]).unwrap()
        };
        let mut writer = StreamWriter::try_new(Vec::new(), &schema).unwrap();
        let header = writer.get_ref().len() as u64;
        writer.write(&batch(1)).unwrap();
        let first = writer.get_ref().len() as u64;
        writer.write(&batch(2)).unwrap();
        let bytes = writer.into_inner().unwrap();
        let path = std::env::temp_dir().join(format!(
            "wingfoil_arrow_unit_{}_{name}.arrows",
            std::process::id()
        ));
        std::fs::write(&path, bytes).unwrap();
        (path, header, first)
    }

    /// A read that ran out inside the first batch saw the file end there. By the
    /// time it looks again a live recorder has finished that batch and written
    /// another; those bytes are no evidence of damage, and are not scanned.
    #[test]
    fn the_damage_scan_stops_where_the_failed_read_did() {
        let (path, header, first) = two_batches("scan");
        let seen = header + (first - header) / 2;
        assert!(!whole_message_after(&path, header, seen).unwrap());
        // The same file read whole: the second batch is there to be found.
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(whole_message_after(&path, header, len).unwrap());
        // A batch that ends exactly at the bound still counts.
        assert!(whole_message_after(&path, 0, first).unwrap());
    }

    /// A file opened when it held only part of its header is judged on that
    /// length, whatever it has grown to since.
    #[test]
    fn the_header_check_uses_the_length_at_open() {
        let (path, header, _) = two_batches("header");
        for len in [0, 3, 8, header - 1] {
            assert!(ends_inside_header(&path, len).unwrap(), "{len}");
        }
        assert!(!ends_inside_header(&path, header).unwrap());
    }

    #[test]
    fn write_defaults_are_pinned() {
        let d = ArrowWriteOptions::default();
        assert_eq!(d.batch_size, 1024);
        assert!(!d.flush_every_tick);
        assert_eq!(d.flush_interval, Some(Duration::from_secs(1)));
        assert_eq!(d.time_column.as_deref(), Some("time"));
        assert_eq!(d.file_name, "data.arrows");
        assert_eq!(d.compression, ArrowCompression::Uncompressed);
        assert!(!d.segments);
    }
}
