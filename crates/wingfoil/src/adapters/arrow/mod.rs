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
//!   starts and stops in the stream, and [`arrow_read_capture_window`] part of
//!   one.
//! - **Sink** — the [`ArrowSinkOps`] extension trait on `Stream<Burst<T>>` (and,
//!   for convenience, `Stream<T>` — each value auto-wrapped into a one-element
//!   burst), enabled with `use wingfoil::adapters::arrow::ArrowSinkOps;`.
//!   [`arrow_write`](ArrowSinkOps::arrow_write) writes one file;
//!   [`arrow_write_partitioned`](ArrowSinkOps::arrow_write_partitioned) writes a
//!   Hive-partitioned tree (granularity [`TimePartition`]).
//! - **Tap** — [`ArrowTap`]: the same sink over rows pushed from inside cycles
//!   rather than carried by a stream, for a capture that must hold the
//!   [cycle that failed](self#the-cycle-that-ended-the-run).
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
//! ## The cycle that ended the run
//!
//! When a node fails, the nodes after it do not run, so a sink fed by a stream
//! never sees the rows of that cycle. They are often the ones wanted: the
//! message that did not parse is why there is a capture to look at. Nor can they
//! be added afterwards as a run of their own. In real time a segment ends when
//! its recorder stopped, which is later than the cycle that failed, so the rows
//! would overlap it.
//!
//! [`ArrowTap`] is for that. Nodes push rows into it as they see them, and its
//! sink, wired last, takes them each cycle and once more as the run stops, which
//! happens after a failure too. The last cycle's rows go where the others went,
//! in order, at that cycle's engine time. They wait and are written as any other
//! row; what is different is only that a failed cycle does not lose them.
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
//! Four things to know before turning it on:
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
//! - **A clock that has gone back stops the next run from starting.** In real
//!   time a run looks at the last segment where it is about to write, and fails
//!   at start, with nothing created, if that one was closed later than now, or
//!   holds a row from later than now. Recording on would overlap the two. A
//!   process reads the system clock once and counts from there, so a long run's
//!   clock drifts from the one its successor starts with, and a prompt restart
//!   can be refused for a few milliseconds of that; starting again a moment later
//!   goes through. Only that one segment is looked at. If it was not closed its
//!   time column is read to find the last row, which on a large unpartitioned
//!   file takes a while.
//!
//! # Was the feed quiet, or was nobody recording?
//!
//! The rows alone cannot say. So a segment also records, on the clock of its
//! rows, **when its recorder started** (in its schema metadata) and, once
//! finished, **when it stopped** (in a small marker beside it,
//! `_data.000001.arrows.closed`, renamed into place whole). A segment without a
//! marker was cut off: its recorder was running at the last row and for some
//! unknown time after. A failed write leaves no marker either.
//!
//! A run aborted by something else does leave one, because the sink still shut
//! down in order, and reads as a clean stop. `clean` is about whether the time of
//! the stop is known, not why it came. To have the reason in the capture, push it
//! as a row of its own through an [`ArrowTap`] before returning the error.
//!
//! - [`arrow_segments`] lists a capture's segments with those times.
//! - [`arrow_read_capture`] replays the capture with the recorder's starts and
//!   stops in the stream: a [`CaptureItem`] is a row, `Started`, or
//!   `Stopped { clean }`. They are in-band, like the status items of
//!   [`ws_items`](crate::adapters::ws), so a graph sees them in order with the
//!   rows, and can treat a stop exactly as it would treat losing its feed.
//! - [`arrow_read_capture_window`] replays the part of it in a range of engine
//!   times. Its first item is at the start of the window and says whether a
//!   recorder was running there, so a window that opens on silence says which
//!   kind. Files outside the window are not read, so damage in them does not stop
//!   it. The range is on the captured clock, which only a capture's files record;
//!   [`arrow_read`] stamps rows by a function of the record and has no such
//!   option, because it would have to read every file to apply one.
//!
//! What is *not* knowable is how long a killed recorder outlived its last row,
//! so a gap after a kill is reported from that row and may be shorter than it
//! looks. On a feed that can be silent for long, merge a slow `ticker` into the
//! captured stream as a row of its own: every tick then bounds it.
//!
//! Two more limits, both from reading the clock the rows are on:
//!
//! - **A clock that steps back across a restart can still hide the gap**, where
//!   the check above does not see it: the last run wrote to another partition,
//!   was killed and its last row is only a moment ahead, or was closed ahead by
//!   less than this run took to start. The second run's
//!   segment then starts before the first one's last row, which is what two
//!   overlapping recorders look like, and the two read as one stretch.
//! - **A capture listed while its recorder is rolling to the next partition looks
//!   stopped**, `clean: false`. The old file is closed a moment before the new one
//!   exists. Replaying a live capture is a snapshot; list it again to be sure.
//!
//! [`arrow_read_capture`] replays from the capture's start: its first item is
//! `Started` at the first segment's start, so run it with
//! `RunMode::HistoricalFrom(t)` at or before that. A later `t` is an error, not a
//! replay of part of the capture. That is what a window is for, and the same
//! holds of it: `t` at or before where it opens.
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
//! Every batch that survives a kill still has its own checksum, so what is read
//! back is what was written (below).
//!
//! That is a *process* dying. Nothing is `fsync`ed, so a power cut or kernel
//! crash can also lose what the OS had not written back.
//!
//! # Is the file still what was written?
//!
//! Arrow IPC has no checksum: flip a bit in a stored number and it is another
//! number, which a plain reader returns without a word. So the sink adds them,
//! and the reader checks them unless [`ArrowReadOptions::verify`] is off:
//!
//! - **every message** (the schema, then each batch) carries a hash of its own
//!   bytes, in the `custom_metadata` the IPC format gives a message. Other Arrow
//!   readers ignore it, and read the file as ever;
//! - **a closed segment's marker** carries a digest of the whole file.
//!
//! What that comes to, for a file written by this adapter whose bytes have
//! changed since:
//!
//! | File | A change is |
//! |---|---|
//! | a closed segment | an error, wherever it is. One that is no longer the length it was closed at is an error before any row is read: see [below](self#after-a-file-is-damaged-or-lost) |
//! | one with no marker: killed, still being written, or written without [`segments`](ArrowWriteOptions::segments) | an error, or the loss of batches at the *end* of the file, with a warning, where it looks like a file cut short |
//!
//! In the second row, what looks cut short is a file that has lost its tail, and
//! one where the damage is to the four bytes that say how long the last batch's
//! metadata is. Nothing in such a file records how many batches there should be,
//! so whole batches taken out of it, or put in another order, are not noticed
//! either. Nor may be a change to the end-of-stream marker, which holds no row. A
//! closed segment whose *marker* has been damaged is in this row too, with a
//! warning.
//!
//! **In neither does a changed row reach the graph.** A batch is checked before
//! any of it is delivered. The batches *before* a damaged one have been delivered
//! by the time it is found, and they are right; the run then fails, naming the
//! file and where in it the message starts. The digest is compared at the end of
//! the segment and is for what the batches' own checksums cannot show, whole
//! batches out of place, so rows of a segment that fails on it alone have been
//! delivered.
//!
//! Not covered:
//!
//! - **An adversary.** The hash is XXH64, for disks and copies that go wrong.
//! - **Files without checksums**, written by another tool or by this adapter
//!   before it had them. They read, unverified, with a line in the debug log.
//! - **[`arrow_segments`] does not read the rows of a closed segment**, so it
//!   checks that segment's header and marker only.
//! - **What was wrong before it was written.**
//!
//! Checksums or none, **no file makes a read hang, end the process or allocate
//! without bound.** Every length in a message is checked against the bytes the
//! file has before it is used, and a compressed buffer's claimed size against
//! what its bytes could hold. A panic in `arrow-ipc`, on something these checks
//! do not cover, is an error like any other.
//!
//! Checksums cost 64 to 128 bytes a batch. Hashing runs at about 7 GB/s, so
//! replaying a 90 MB capture of 620,000 rows in default batches took 0.63 s with
//! it or without, and writing one 0.58 s rather than 0.56 (optimized build).
//! With a batch per tick it is felt: about 3 µs more to write each.
//! ## After a file is damaged or lost
//!
//! | What happened | What a replay does |
//! |---|---|
//! | a file with no marker is cut short, the last one included | reads to the cut, then `Stopped { clean: false }`; [`arrow_read`] only logs it |
//! | a file that was closed is shorter, or longer, than it was | an error from every reader that reads it (a [window](arrow_read_capture_window) that opens after its marker's end passes over it). Delete the marker to have what is left read as a recording cut off |
//! | a file is gone from among others in its directory | `Stopped { clean: false }` for the gap: the numbers run from 1 with none left out, so one missing is known |
//! | the file a recorder rolled on to is gone, or that whole partition | the same: a file's marker says if its recorder went on to another at that time |
//!
//! [`arrow_segments`] has the last two as
//! [`missing_before`](ArrowSegment::missing_before) and
//! [`rolled`](ArrowSegment::rolled). A missing file is reported and not refused,
//! because the rest of the capture is good and removing a damaged file is how one
//! gets at it. [`arrow_read`] gives rows alone and says nothing of a missing file.
//!
//! What the files cannot show is anything missing from the *start* of a capture,
//! or a run missing whole: its first file is numbered from 1 in a partition of its
//! own, and nothing before it mentions it. The end is known only so far: a last
//! file that rolled on says something followed it, and the highest-numbered file
//! of a directory leaves no hole. If that matters, keep a list of the files
//! elsewhere.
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
//! text in one column beside the time, optimized build:
//!
//! | Batch | Uncompressed | zstd |
//! |---|---|---|
//! | one per tick | 704 bytes/row, 7.1 µs | 769 bytes/row, 13.9 µs |
//! | 64 rows | 151 bytes/row, 1.1 µs | 27 bytes/row, 1.5 µs |
//! | 1024 rows | 144 bytes/row, 1.1 µs | 15 bytes/row, 1.2 µs |
//!
//! That is why batching is the default, and why it is bounded two ways: a batch
//! is written when [`batch_size`](ArrowWriteOptions::batch_size) rows are
//! pending, or when the oldest has waited
//! [`flush_interval`](ArrowWriteOptions::flush_interval). A busy feed fills
//! batches and compresses well; a slow one writes small batches of what little
//! it has, and is never more than the interval behind.

mod capture;
pub(crate) mod columnar;
mod message;
mod tap;

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_ipc::convert::try_fb_to_schema;
use arrow_ipc::reader::{read_dictionary, read_record_batch};
use arrow_ipc::writer::{DictionaryTracker, IpcDataGenerator, IpcWriteContext, IpcWriteOptions};
use arrow_schema::{ArrowError, SchemaRef};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wingfoil::NanoTime;

use crate::async_source::panic_message;
use crate::fluent::{GraphBuilder, Stream, StreamOps};
use crate::{Burst, burst};

pub use capture::{
    ArrowSegment, CaptureItem, arrow_read_capture, arrow_read_capture_window, arrow_segments,
};
pub use columnar::TimePartition;
use columnar::{BatchFileWriter, SinkConfig, SinkTarget};
use message::{Content, Digest, Message, Messages, Stop};
pub use tap::ArrowTap;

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
    /// Check the file against the checksums it was written with, so that a
    /// changed bit is an error and not a changed value. Default `true`. A file
    /// without any (written by something else, or by an earlier version) reads
    /// the same either way. See the [module docs](self#is-the-file-still-what-was-written)
    /// for what is covered and what it costs. With `false` a file that does not
    /// hold together is still an error; one that does, holding other values, is
    /// not noticed.
    pub verify: bool,
}

impl Default for ArrowReadOptions {
    fn default() -> Self {
        Self {
            buffer_size: Some(1024),
            verify: true,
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
/// reaches it. So does a batch that does not match its checksum, unless
/// [`verify`](ArrowReadOptions::verify) is off. Record timestamps must be non-decreasing across the whole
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
        move |path: &Path| {
            let marker = capture::read_marker(path)?;
            open_stream(path, skip_headerless, marker.as_ref(), None, options.verify)
        },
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
/// `marker` is that of a segment that was closed, so the file is known to be
/// whole: nothing about it is excused as a writer killed part-way, and a short
/// header or a short batch is an error. With `verify`, every message is checked
/// against its checksum and the file against the marker's digest.
fn open_stream(
    path: &Path,
    skip_headerless: bool,
    marker: Option<&capture::Closed>,
    projection: Option<Vec<usize>>,
    verify: bool,
) -> Result<IpcBatches> {
    let display = path.display();
    let digest = marker.and_then(|m| m.digest).filter(|_| verify);
    let file = File::open(path).with_context(|| format!("arrow_read: failed to open {display}"))?;
    let mut messages = Messages::new(file, verify)
        .with_context(|| format!("arrow_read: failed to read {display}"))?;
    let schema = match messages.next() {
        Ok(first) => guard_decode(&first, || decode_schema(&first)).map(Some),
        Err(Stop::Damaged(why)) => Err(ArrowError::IpcError(why)),
        Err(stop) => {
            let cut_short = skip_headerless
                && marker.is_none()
                && ends_inside_header(path, messages.len)?
                && !whole_message_after(path, 0, messages.len)?;
            if cut_short {
                log::warn!(
                    "arrow_read: {display} ends before its schema message does, so it holds no \
                     rows (its writer was killed as it started); skipping it"
                );
                Ok(None)
            } else {
                let why = match stop {
                    Stop::Cut { why, .. } => format!("the file ends inside it: {why}"),
                    _ => "there is none".to_owned(),
                };
                Err(ArrowError::IpcError(why))
            }
        }
    }
    .with_context(|| {
        format!("arrow_read: failed to read the Arrow IPC stream header of {display}")
    })?;
    if verify && schema.is_some() && !messages.summed() {
        log::debug!("arrow_read: {display} has no checksums, so its rows are not verified");
    }
    Ok(IpcBatches {
        path: path.to_path_buf(),
        messages,
        schema,
        projection,
        dictionaries: HashMap::new(),
        complete: marker.is_some(),
        digest,
        done: false,
    })
}

fn decode_schema(message: &Message) -> Result<SchemaRef, ArrowError> {
    let parsed = arrow_ipc::root_as_message(&message.flatbuffer)
        .map_err(|e| ArrowError::ParseError(e.to_string()))?;
    let schema = parsed.header_as_schema().ok_or_else(|| {
        let found = parsed.header_type();
        ArrowError::IpcError(format!("expected a schema message first, found {found:?}"))
    })?;
    try_fb_to_schema(schema).map(Arc::new)
}

/// Run `decode` on a message, saying where the message is if it fails.
///
/// A panic is a failure too. The checks in [`message`] are there so that
/// `arrow-ipc` is not given what it panics on, but they cannot know everything
/// it assumes, and a file is not worth a thread.
fn guard_decode<R>(
    message: &Message,
    decode: impl FnOnce() -> Result<R, ArrowError>,
) -> Result<R, ArrowError> {
    let why = match catch_unwind(AssertUnwindSafe(decode)) {
        Ok(Ok(decoded)) => return Ok(decoded),
        Ok(Err(e)) => e.to_string(),
        Err(panic) => format!("the decoder panicked: {}", panic_message(&*panic)),
    };
    Err(ArrowError::IpcError(format!(
        "the message at byte {}: {why}",
        message.start
    )))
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
    /// Read at a time, so that the scan of a large file is not a copy of it.
    const STEP: u64 = 1 << 20;
    /// More than the flatbuffer of any batch: a buffer takes sixteen bytes of it.
    const MOST_METADATA: u64 = 1 << 20;
    let context = || format!("arrow_read: failed to read {}", path.display());
    let mut file = File::open(path).with_context(context)?;
    let mut begin = from.saturating_add(8);
    let mut window = Vec::new();
    while begin < upto {
        file.seek(SeekFrom::Start(begin)).with_context(context)?;
        window.clear();
        (&mut file)
            .take((upto - begin).min(STEP + 8 + MOST_METADATA))
            .read_to_end(&mut window)
            .with_context(context)?;
        for at in (0..window.len().min(STEP as usize)).step_by(8) {
            let left = upto - begin - at as u64;
            if is_whole_message(&window[at..], left) {
                return Ok(true);
            }
        }
        begin += STEP;
    }
    Ok(false)
}

/// Whether `bytes` begins with a whole record-batch or dictionary message, of
/// which the file has `left` bytes from there on.
fn is_whole_message(bytes: &[u8], left: u64) -> bool {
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
    is_batch && body <= left.saturating_sub(8 + meta_len as u64)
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
/// What cannot be told apart is damage to the metadata length of the *last*
/// batch of a file nothing vouches for: that reads as a batch cut short. (Its
/// body length is in the metadata, which has a checksum.)
struct IpcBatches {
    path: PathBuf,
    messages: Messages,
    /// `None` for a file that ends before its schema message does.
    schema: Option<SchemaRef>,
    /// The columns to decode, by index.
    projection: Option<Vec<usize>>,
    dictionaries: HashMap<i64, ArrayRef>,
    /// The file is known to be whole; see [`open_stream`].
    complete: bool,
    /// What the file's digest should come to.
    digest: Option<u64>,
    done: bool,
}

impl IpcBatches {
    /// The file's schema; `None` for a file that ends inside it.
    fn schema(&self) -> Option<SchemaRef> {
        self.schema.clone()
    }

    /// The batch in a message; `None` for a dictionary, which is kept for the
    /// batches after it.
    fn decode(
        &mut self,
        schema: &SchemaRef,
        message: &mut Message,
    ) -> Result<Option<RecordBatch>, ArrowError> {
        let body = std::mem::take(&mut message.body).into();
        guard_decode(message, || {
            let parsed = arrow_ipc::root_as_message(&message.flatbuffer)
                .map_err(|e| ArrowError::ParseError(e.to_string()))?;
            let version = parsed.version();
            if let Some(batch) = parsed.header_as_record_batch() {
                return read_record_batch(
                    &body,
                    batch,
                    schema.clone(),
                    &self.dictionaries,
                    self.projection.as_deref(),
                    &version,
                )
                .map(Some);
            }
            if let Some(batch) = parsed.header_as_dictionary_batch() {
                read_dictionary(&body, batch, schema, &mut self.dictionaries, &version)?;
                return Ok(None);
            }
            Err(ArrowError::IpcError(format!(
                "expected a record batch, found {:?}",
                parsed.header_type()
            )))
        })
    }

    /// Whether the stream ended as it should have.
    fn check_end(&self) -> Result<(), String> {
        let (end, left) = (self.messages.at, self.messages.left_over());
        if left > 0 {
            return Err(format!(
                "the stream ends at byte {end} of {}, with {left} bytes after it",
                self.messages.len
            ));
        }
        if self
            .digest
            .is_some_and(|digest| digest != self.messages.digest())
        {
            return Err(format!(
                "its {end} bytes do not match the digest taken when it was closed"
            ));
        }
        Ok(())
    }

    /// Whether a file that ran out inside the message at `start` had been cut
    /// short there. If not, it is damaged.
    fn check_cut(&self, start: u64, why: &str, certain: bool) -> Result<(), String> {
        if self.complete {
            return Err(format!(
                "a record batch at byte {start} runs past the end of a file that was closed \
                 whole: {why}"
            ));
        }
        if certain {
            return Ok(());
        }
        match whole_message_after(&self.path, start, self.messages.len) {
            Ok(false) => Ok(()),
            Ok(true) => Err(format!(
                "a record batch at byte {start} claims more bytes than the file has, and there \
                 are whole batches after it: {why}"
            )),
            Err(scan) => Err(format!("{scan:#}: {why}")),
        }
    }
}

impl Iterator for IpcBatches {
    type Item = std::result::Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        let schema = self.schema.clone()?;
        while !self.done {
            let start = self.messages.at;
            let ended = match self.messages.next() {
                Ok(mut message) => match self.decode(&schema, &mut message) {
                    Ok(None) => continue,
                    Ok(Some(batch)) => return Some(Ok(batch)),
                    Err(e) => {
                        self.done = true;
                        return Some(Err(e));
                    }
                },
                Err(Stop::End) => self.check_end(),
                Err(Stop::Damaged(why)) => Err(why),
                Err(Stop::Cut { why, certain }) => {
                    self.check_cut(start, &why, certain).inspect(|()| {
                        log::warn!(
                            "arrow_read: {} ends part-way through a record batch at byte {start}, \
                             which is dropped (its writer was killed, or is still writing): {why}",
                            self.path.display()
                        );
                    })
                }
            };
            self.done = true;
            if let Err(why) = ended {
                return Some(Err(ArrowError::IpcError(why)));
            }
        }
        None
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

/// One `.arrows` file: an IPC stream over a buffered file. Every batch is
/// flushed to the OS as soon as it is written, which is what makes the file
/// tailable and crash-tolerant.
///
/// `arrow-ipc` encodes the batches, and [`message`] frames them, with checksums.
struct IpcFile {
    out: BufWriter<File>,
    digest: Digest,
    options: IpcWriteOptions,
    dictionaries: DictionaryTracker,
    context: IpcWriteContext,
}

impl BatchFileWriter for IpcFile {
    type Options = IpcWriteOptions;

    fn create(file: File, schema: &SchemaRef, options: &IpcWriteOptions) -> Result<Self> {
        let mut out = BufWriter::new(file);
        let mut digest = Digest::new();
        let head = message::head(Content::Schema(schema), &[])?;
        digest.add(&head);
        out.write_all(&head)?;
        // The schema message on disk now: a sink that never sees a row still
        // leaves a valid, empty stream behind.
        out.flush()?;
        Ok(Self {
            out,
            digest,
            options: options.clone(),
            dictionaries: DictionaryTracker::new(false),
            context: IpcWriteContext::default(),
        })
    }

    fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        let (dictionaries, encoded) = IpcDataGenerator::default().encode(
            batch,
            &mut self.dictionaries,
            &self.options,
            &mut self.context,
        )?;
        // Schemas are traced from a type, which never makes a dictionary column.
        anyhow::ensure!(
            dictionaries.is_empty(),
            "dictionary columns are not supported"
        );
        let body = &encoded.arrow_data;
        let head = message::head(Content::Batch(&encoded.ipc_message), body)?;
        self.digest.add(&head);
        self.out.write_all(&head)?;
        self.out.write_all(body)?;
        self.out.flush()?;
        Ok(())
    }

    fn finish(mut self) -> Result<Option<u64>> {
        self.digest.add(&message::END_OF_STREAM);
        self.out.write_all(&message::END_OF_STREAM)?;
        self.out.flush()?;
        Ok(Some(self.digest.finish()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Default` is a compatibility surface: pinned so a change is a
    /// decision, not a drift.
    #[test]
    fn read_defaults_are_pinned() {
        let d = ArrowReadOptions::default();
        assert_eq!(d.buffer_size, Some(1024));
        assert!(d.verify);
    }

    /// A file of two one-row batches, and where its header and first batch end.
    fn two_batches(name: &str) -> (PathBuf, u64, u64) {
        use arrow_array::Int64Array;
        use arrow_ipc::writer::StreamWriter;
        use arrow_schema::{DataType, Field, Schema};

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
