//! The format-agnostic columnar core behind [`arrow`](crate::adapters::arrow):
//! everything a serde-typed, batch-oriented file adapter needs that is not the
//! file format itself. The Arrow IPC adapter is its first user;
//! the `parquet` adapter is the second, supplying only a
//! [`BatchFileWriter`], an opener for [`replay_batch_files`] and its own
//! options. A change here must keep both adapters' suites passing.
//!
//! - **Schema** — [`trace_fields`]: `T`'s Arrow fields, traced from its serde
//!   shape at wiring.
//! - **Batching** — [`BatchBuilder`]: rows pushed one record at a time into a
//!   `serde_arrow` builder plus an optional leading graph-time column, cut into
//!   a [`RecordBatch`] on demand.
//! - **Partitioning** — [`TimePartition`] (public, re-exported by the adapter)
//!   and the private `PartitionKey` routing.
//! - **Sink wiring** — [`wire_batch_sink`]: the `with_time` → `for_each` →
//!   `finally` sink over any [`BatchFileWriter`], single-file or partitioned.
//! - **Replay** — [`input_files`] (a file, or a directory walked for one
//!   extension) and [`replay_batch_files`]: the lazy multi-file
//!   [`produce_async`] replay over "open a file → iterator of record batches".
//!
//! Everything but [`TimePartition`] is `pub(crate)`: the shapes are tuned to
//! the two in-tree adapters, not offered as a public extension point. The
//! module itself is `pub(crate)` in `arrow` so `parquet` can reach it.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, RecordBatch, RecordBatchOptions, TimestampNanosecondArray};
use arrow_schema::{ArrowError, DataType, Field, FieldRef, Schema, SchemaRef, TimeUnit};
use chrono::{Datelike, NaiveDateTime, Timelike};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_arrow::ArrayBuilder;
use serde_arrow::schema::{SchemaLike, TracingOptions};
use wingfoil::{NanoTime, RunMode};

use super::capture;
use super::tap::ArrowTap;
use crate::Burst;
use crate::async_source::{RunParams, produce_async};
use crate::fluent::{GraphBuilder, Stream, StreamOps};
use crate::interp::StopHandle;
use crate::op::{Activation, Tick};

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

/// `T`'s Arrow fields, traced from its serde shape without samples.
///
/// `T` must be a struct with named fields; a type `serde_arrow` cannot trace
/// from its type alone (a primitive, a tuple, an untagged enum) is an error
/// naming the type.
pub(crate) fn trace_fields<T: DeserializeOwned>(adapter: &str) -> Result<Vec<FieldRef>> {
    Vec::<FieldRef>::from_type::<T>(TracingOptions::default()).with_context(|| {
        format!(
            "{adapter}: cannot trace an Arrow schema for `{}` (records must be structs with named fields)",
            std::any::type_name::<T>()
        )
    })
}

// ---------------------------------------------------------------------------
// Batching
// ---------------------------------------------------------------------------

/// Rows pending in Arrow form: `T`'s columns in a `serde_arrow` builder (one
/// record pushed at a time — no intermediate `Vec<T>`) plus, when configured, a
/// leading graph-time column. [`take_batch`](Self::take_batch) cuts them into
/// one [`RecordBatch`] and resets.
pub(crate) struct BatchBuilder<T> {
    schema: SchemaRef,
    /// `T`'s fields, kept to rebuild `probe`.
    fields: Vec<FieldRef>,
    builder: ArrayBuilder,
    /// Every record is serialized here first. `serde_arrow` has no rollback: a
    /// record that fails part-way leaves the fields it already appended, so the
    /// columns no longer line up and the whole builder is lost. Probing first
    /// means a bad record never touches `builder`, and the rows before it still
    /// reach the file. Rebuilt on failure and at every
    /// [`take_batch`](Self::take_batch), so it holds at most one batch.
    probe: ArrayBuilder,
    /// The leading time column's values (nanoseconds since the epoch), one per
    /// pending row; `None` when the sink writes no time column.
    times: Option<Vec<i64>>,
    pending: usize,
    batch_size: usize,
    _record: PhantomData<fn(&T)>,
}

impl<T: Serialize + DeserializeOwned> BatchBuilder<T> {
    /// Trace `T`'s schema and prepare an empty builder. The batch schema is
    /// `time_column` (a non-null `Timestamp(Nanosecond, None)`) when given,
    /// then `T`'s fields. A `batch_size` of zero is treated as one.
    ///
    /// Fails if `T` has a field named like `time_column`: the batch would carry
    /// two columns of one name, which most readers reject or silently shadow.
    pub(crate) fn new(adapter: &str, time_column: Option<&str>, batch_size: usize) -> Result<Self> {
        let fields = trace_fields::<T>(adapter)?;
        if let Some(name) = time_column
            && fields.iter().any(|f| f.name() == name)
        {
            anyhow::bail!(
                "{adapter}: `{}` has a field named `{name}`, which collides with the time column \
                 (rename the field, or set `time_column` to another name or `None`)",
                std::any::type_name::<T>()
            );
        }
        let builder = ArrayBuilder::from_arrow(&fields)
            .with_context(|| format!("{adapter}: building the Arrow array builder"))?;
        let probe = ArrayBuilder::from_arrow(&fields)
            .with_context(|| format!("{adapter}: building the Arrow array builder"))?;
        let mut all: Vec<FieldRef> = Vec::with_capacity(fields.len() + 1);
        if let Some(name) = time_column {
            all.push(Arc::new(Field::new(
                name,
                DataType::Timestamp(TimeUnit::Nanosecond, None),
                false,
            )));
        }
        all.extend(fields.iter().cloned());
        Ok(Self {
            schema: Arc::new(Schema::new(all)),
            fields,
            builder,
            probe,
            times: time_column.map(|_| Vec::new()),
            pending: 0,
            batch_size: batch_size.max(1),
            _record: PhantomData,
        })
    }

    /// Rows pushed since the last [`take_batch`](Self::take_batch).
    pub(crate) fn pending(&self) -> usize {
        self.pending
    }

    /// The schema of every batch this builder cuts.
    pub(crate) fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// Append one record stamped with graph time `time`. Returns `true` once
    /// `batch_size` rows are pending — the caller's cue to
    /// [`take_batch`](Self::take_batch).
    ///
    /// A record that fails to serialize is an error and leaves the pending rows
    /// intact: they still form a valid batch.
    pub(crate) fn push(&mut self, time: NanoTime, record: &T) -> Result<bool> {
        let nanos = match self.times {
            Some(_) => Some(i64::try_from(u64::from(time)).with_context(|| {
                format!("graph time {time} does not fit a nanosecond Timestamp column")
            })?),
            None => None,
        };
        if let Err(e) = self.probe.push(record) {
            self.probe = ArrayBuilder::from_arrow(&self.fields)
                .context("rebuilding the Arrow array builder")?;
            return Err(anyhow::Error::new(e).context("failed to serialize record"));
        }
        // Serialization is deterministic, so the probe passing means this does.
        self.builder
            .push(record)
            .context("failed to serialize record")?;
        if let (Some(times), Some(nanos)) = (&mut self.times, nanos) {
            times.push(nanos);
        }
        self.pending += 1;
        Ok(self.pending >= self.batch_size)
    }

    /// Cut the pending rows into one batch and reset; `None` when nothing is
    /// pending.
    pub(crate) fn take_batch(&mut self) -> Result<Option<RecordBatch>> {
        if self.pending == 0 {
            return Ok(None);
        }
        let rows = std::mem::take(&mut self.pending);
        self.probe =
            ArrayBuilder::from_arrow(&self.fields).context("rebuilding the Arrow array builder")?;
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(self.schema.fields().len());
        if let Some(times) = &mut self.times {
            columns.push(Arc::new(TimestampNanosecondArray::from(std::mem::take(
                times,
            ))));
        }
        columns.extend(
            self.builder
                .to_arrow()
                .context("failed to build Arrow arrays")?,
        );
        // An explicit row count keeps a column-less schema (a field-less `T`
        // with no time column) valid.
        let options = RecordBatchOptions::new().with_row_count(Some(rows));
        RecordBatch::try_new_with_options(self.schema.clone(), columns, &options)
            .map(Some)
            .context("failed to assemble record batch")
    }
}

// ---------------------------------------------------------------------------
// Partitioning
// ---------------------------------------------------------------------------

/// Granularity of a Hive-partitioned write. Each variant's directory extends
/// the previous one's (`year=`, then `month=`, then `day=`, then `hour=`),
/// zero-padded so lexical order is time order:
///
/// ```text
/// root/year=2026/month=10/day=04/hour=09/<file>   # Hour
/// root/year=2026/month=10/day=04/<file>           # Day
/// root/year=2026/month=10/<file>                  # Month
/// root/year=2026/<file>                           # Year
/// ```
///
/// Keys are the row's graph time in **UTC**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimePartition {
    /// `year=YYYY/`
    Year,
    /// `year=YYYY/month=MM/`
    Month,
    /// `year=YYYY/month=MM/day=DD/`
    Day,
    /// `year=YYYY/month=MM/day=DD/hour=HH/`
    Hour,
}

/// The UTC calendar fields a graph time falls into at one granularity — the
/// identity of a partition. Fields finer than the granularity are zeroed, so
/// two times in one partition compare equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PartitionKey {
    partition: TimePartition,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
}

impl PartitionKey {
    fn of(time: NanoTime, partition: TimePartition) -> Self {
        let dt = NaiveDateTime::from(time);
        Self {
            partition,
            year: dt.year(),
            month: if partition >= TimePartition::Month {
                dt.month()
            } else {
                0
            },
            day: if partition >= TimePartition::Day {
                dt.day()
            } else {
                0
            },
            hour: if partition >= TimePartition::Hour {
                dt.hour()
            } else {
                0
            },
        }
    }

    /// The partition's directory relative to the root: nested, zero-padded
    /// `key=value` segments.
    fn relative_dir(&self) -> PathBuf {
        let mut dir = PathBuf::from(format!("year={:04}", self.year));
        if self.partition >= TimePartition::Month {
            dir.push(format!("month={:02}", self.month));
        }
        if self.partition >= TimePartition::Day {
            dir.push(format!("day={:02}", self.day));
        }
        if self.partition >= TimePartition::Hour {
            dir.push(format!("hour={:02}", self.hour));
        }
        dir
    }
}

// ---------------------------------------------------------------------------
// Sink
// ---------------------------------------------------------------------------

/// One output file in some batch-oriented format. The core owns batching,
/// routing and the error context (adapter name + path); an implementor only
/// encodes.
pub(crate) trait BatchFileWriter: Sized {
    /// Format-specific knobs, cloned into the sink and handed to every
    /// [`create`](Self::create) (a partitioned sink creates many files).
    type Options: 'static;

    /// Take over `file`, new and empty, and write whatever header the format
    /// puts before the first batch.
    fn create(file: File, schema: &SchemaRef, options: &Self::Options) -> Result<Self>;

    /// Append one batch. Whether it reaches the OS now (Arrow IPC: yes, so the
    /// file is tailable) or is buffered into a larger unit (Parquet row
    /// groups) is the format's call.
    fn write(&mut self, batch: &RecordBatch) -> Result<()>;

    /// Write the format's trailer (end-of-stream marker, footer) and flush.
    /// Returns a digest of the whole file, from a format that keeps one, for a
    /// segment's marker to carry.
    fn finish(self) -> Result<Option<u64>>;
}

/// Where a batch sink's rows go.
pub(crate) enum SinkTarget {
    /// One file, created at wiring.
    File(PathBuf),
    /// A Hive-partitioned tree under `root`, one `file_name` per partition,
    /// created as graph time reaches it.
    Partitioned {
        root: PathBuf,
        partition: TimePartition,
        file_name: String,
    },
}

/// The format-independent sink knobs.
pub(crate) struct SinkConfig {
    /// Rows per batch handed to the writer, at most.
    pub(crate) batch_size: usize,
    /// Name of the leading graph-time column; `None` writes `T`'s columns only.
    pub(crate) time_column: Option<String>,
    /// Hand the pending rows to the writer at the end of every tick, rather
    /// than only when `batch_size` fills (and at teardown).
    pub(crate) flush_every_tick: bool,
    /// Hand the pending rows to the writer once the oldest has waited this
    /// long, on the graph's clock. `None` for no such bound.
    pub(crate) flush_interval: Option<Duration>,
    /// Never open a file that exists: every run, and every partition it
    /// reaches, writes a new numbered one beside it (see [`create_segment`]) and
    /// records when it was written (see [`capture`]). Needs a `time_column`.
    pub(crate) segments: bool,
}

/// Wire a batch-file sink onto `stream`: `with_time` → `for_each` (batch and
/// route each burst) → `finally` (write what is pending and finish the open
/// file — at teardown, after a clean run *or* an aborted one). The state lives
/// in an `Rc<RefCell<_>>` shared by the two closures: graph-thread-local, no
/// lock.
///
/// With [`segments`](SinkConfig::segments) the files belong to a *run* rather
/// than to the graph: the first is created when the run starts and the last
/// finished when it stops, so a graph that is built and never run leaves
/// nothing behind.
///
/// Fails at wiring if `T`'s schema cannot be traced, the single file cannot be
/// created, or a partitioned root (or the directory a segmented file goes in)
/// cannot be created.
pub(crate) fn wire_batch_sink<T, W>(
    stream: &Stream<Burst<T>>,
    adapter: &'static str,
    target: SinkTarget,
    config: SinkConfig,
    options: W::Options,
) -> Result<Stream<()>>
where
    T: Serialize + DeserializeOwned + Clone + Default + 'static,
    W: BatchFileWriter + 'static,
{
    wire_sink::<T, W>(adapter, target, config, options, None, |sink| {
        stream
            .with_time()
            .for_each(move |(time, burst): &(NanoTime, Burst<T>)| {
                sink.borrow_mut().on_tick(*time, burst)
            })
    })
}

/// [`wire_batch_sink`] for rows that come from a tap: they are taken from it
/// when `after` ticks, and what is left when the run stops is written before the
/// file is finished.
pub(crate) fn wire_tap_sink<T, A, W>(
    tap: &ArrowTap<T>,
    after: &Stream<A>,
    adapter: &'static str,
    target: SinkTarget,
    config: SinkConfig,
    options: W::Options,
) -> Result<Stream<()>>
where
    T: Serialize + DeserializeOwned + Clone + Default + 'static,
    A: 'static,
    W: BatchFileWriter + 'static,
{
    wire_sink::<T, W>(adapter, target, config, options, Some(tap), |sink| {
        let tap = tap.clone();
        after.wire(move |b, h| {
            b.register_op1(
                h,
                "ArrowTapSink",
                Activation::NONE,
                (),
                || (),
                move |_, _, _: &A, ctx| {
                    sink.borrow_mut().drain(&tap, ctx.time())?;
                    Ok(Tick::Value(()))
                },
            )
        })
    })
}

/// What the two have in common. `per_tick` wires the node that hands the sink
/// its rows; what is left in `tap` at teardown is written there.
fn wire_sink<T, W>(
    adapter: &'static str,
    target: SinkTarget,
    config: SinkConfig,
    options: W::Options,
    tap: Option<&ArrowTap<T>>,
    per_tick: impl FnOnce(Rc<RefCell<BatchSink<T, W>>>) -> Stream<()>,
) -> Result<Stream<()>>
where
    T: Serialize + DeserializeOwned + Clone + Default + 'static,
    W: BatchFileWriter + 'static,
{
    let batch = BatchBuilder::<T>::new(adapter, config.time_column.as_deref(), config.batch_size)?;
    let mut sink = BatchSink::<T, W> {
        adapter,
        batch,
        options,
        open: None,
        router: None,
        flush_every_tick: config.flush_every_tick,
        flush_interval: config.flush_interval.map(NanoTime::from),
        pending_since: None,
        segment: None,
    };
    if config.segments {
        let time_column = config.time_column.clone().with_context(|| {
            format!("{adapter}: `segments` needs a time column (`time_column` is `None`)")
        })?;
        sink.segment = Some(Segment {
            time_column,
            start: NanoTime::ZERO,
            last_row: None,
            digest: None,
            failed: false,
        });
    }
    let mut single = None;
    match target {
        SinkTarget::File(path) if config.segments => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("{adapter}: failed to create {}", dir.display()))?;
            }
            single = Some(path);
        }
        SinkTarget::File(path) => sink.open_file(path)?,
        SinkTarget::Partitioned {
            root,
            partition,
            file_name,
        } => {
            std::fs::create_dir_all(&root)
                .with_context(|| format!("{adapter}: failed to create {}", root.display()))?;
            sink.router = Some(Router {
                root,
                partition,
                file_name,
                current: None,
            });
        }
    }
    let state = Rc::new(RefCell::new(sink));
    let written = per_tick(state.clone());
    // The age bound needs waking on a feed that has gone quiet, which no tick
    // of the stream will do: a node of its own that schedules itself for when
    // the oldest pending row falls due. Only in real time. A backtest has no
    // one waiting on the file, its pending rows are written when the next tick
    // finds them overdue or at teardown, and a callback queued past the last
    // row would move the end of a `RunFor::Forever` run.
    let written = match config.flush_interval {
        None => written,
        Some(_) if config.flush_every_tick => written,
        Some(_) => {
            let overdue = state.clone();
            written.wire(move |b, h| {
                b.register_op1(
                    h,
                    "BatchSinkFlush",
                    Activation::SCHEDULES,
                    (),
                    || (),
                    move |_, _, _: &(), ctx| {
                        let mut sink = overdue.borrow_mut();
                        sink.flush_overdue(ctx.time())?;
                        // A due time of `MAX` is an interval that never comes
                        // up. Scheduling it would hold a run that has nothing
                        // else to do open until then, which is for ever.
                        let due = sink.due().filter(|due| *due != NanoTime::MAX);
                        if let (RunMode::RealTime, Some(due)) = (ctx.run_mode(), due) {
                            ctx.schedule(due);
                        }
                        Ok(Tick::<()>::Quiet)
                    },
                )
            })
        }
    };
    let tap = tap.cloned();
    if !config.segments && tap.is_none() {
        return Ok(written.finally(move |_| state.borrow_mut().close_file()));
    }
    let at_start = state.clone();
    Ok(written.wire(move |b, h| {
        // `stop` rather than `finally`: like it, this runs after an aborted run
        // too, and it pairs with the `start` hook below on one node.
        let run = b.register_op1_with_stop(
            h,
            "BatchSinkRun",
            Activation::NONE,
            (),
            || (),
            |_, _, _: &(), _| Ok(Tick::<()>::Quiet),
            move |_, _, ctx| {
                let end = match ctx.run_mode() {
                    // The last cycle may be long past on a quiet feed; the
                    // recorder was still there.
                    RunMode::RealTime => ctx.time().max(NanoTime::now()),
                    RunMode::HistoricalFrom(_) => ctx.time(),
                };
                let mut sink = state.borrow_mut();
                // What the last cycle pushed and no tick of the sink took,
                // because the cycle failed first.
                let left = tap.as_ref().map_or(Ok(()), |tap| {
                    let left = sink.drain(tap, ctx.time());
                    tap.end_run();
                    left
                });
                let ended = if config.segments {
                    sink.end_run(end)
                } else {
                    sink.close_file()
                };
                left.and(ended)
            },
        );
        if config.segments {
            b.compose_spawn_at_start(run.index(), move |run_mode, _run_for, start| {
                let mut sink = at_start.borrow_mut();
                sink.begin_run(run_mode, start, single.clone())?;
                Ok(StopHandle::new(()))
            });
        }
        run
    }))
}

/// Routes rows to the partition file for their graph time.
struct Router {
    root: PathBuf,
    partition: TimePartition,
    file_name: String,
    /// The partition whose file is open; `None` before the first row.
    current: Option<PartitionKey>,
}

/// The file currently being written.
struct OpenFile<W> {
    path: PathBuf,
    writer: W,
}

/// A batch sink's graph-thread state.
struct BatchSink<T, W: BatchFileWriter> {
    adapter: &'static str,
    batch: BatchBuilder<T>,
    options: W::Options,
    /// `None` before the first partitioned row, between a failed partition
    /// switch and teardown, and after the final close — so a `finally` after
    /// an aborted tick never finishes a file twice.
    open: Option<OpenFile<W>>,
    /// `None` for a single-file sink.
    router: Option<Router>,
    flush_every_tick: bool,
    /// See [`SinkConfig::flush_interval`].
    flush_interval: Option<NanoTime>,
    /// The graph time of the oldest pending row; `None` when nothing is pending
    /// (or every tick is written as it comes).
    pending_since: Option<NanoTime>,
    /// `None` for a sink that truncates.
    segment: Option<Segment>,
}

/// What a segmented sink knows about the segment it is writing.
struct Segment {
    time_column: String,
    start: NanoTime,
    last_row: Option<NanoTime>,
    /// Of the whole file, once it is finished.
    digest: Option<u64>,
    /// A write failed, so the file may be missing rows: do not mark it closed.
    failed: bool,
}

impl<T, W> BatchSink<T, W>
where
    T: Serialize + DeserializeOwned + Default,
    W: BatchFileWriter,
{
    fn open_file(&mut self, path: PathBuf) -> Result<()> {
        let context = || format!("{}: failed to create {}", self.adapter, path.display());
        let (path, file, schema) = if let Some(segment) = &self.segment {
            let (path, file) = create_segment(&path).with_context(context)?;
            let schema =
                capture::segment_schema(self.batch.schema(), &segment.time_column, segment.start);
            (path, file, schema)
        } else {
            let file = File::create(&path).with_context(context)?;
            (path, file, self.batch.schema().clone())
        };
        let writer = W::create(file, &schema, &self.options)
            .with_context(|| format!("{}: failed to create {}", self.adapter, path.display()))?;
        self.open = Some(OpenFile { path, writer });
        Ok(())
    }

    /// Segmented sinks: open this run's first file — `single`, or the partition
    /// the run starts in.
    ///
    /// In real time, not before looking at the file the last run left there: a
    /// clock that has gone back since would have this run overlap it. A backtest
    /// starts where it is told to, and is taken at its word.
    fn begin_run(
        &mut self,
        run_mode: RunMode,
        start: NanoTime,
        single: Option<PathBuf>,
    ) -> Result<()> {
        if matches!(run_mode, RunMode::RealTime) {
            let path = match (&single, &self.router) {
                (Some(path), _) => Some(path.clone()),
                (None, Some(router)) => {
                    let key = PartitionKey::of(start, router.partition);
                    Some(router.root.join(key.relative_dir()).join(&router.file_name))
                }
                (None, None) => None,
            };
            if let Some(path) = path
                && let Some(previous) = SegmentNames::of(&path)?.previous()?
            {
                capture::check_clock(&previous, start).context(self.adapter)?;
            }
        }
        self.begin_segment(start);
        match single {
            Some(path) => self.open_file(path),
            None => self.route(start),
        }
    }

    /// Segmented sinks: finish this run's last file, the run having lasted until
    /// `end`. The next run of the same graph, if there is one, starts a new one.
    fn end_run(&mut self, end: NanoTime) -> Result<()> {
        if let Some(router) = &mut self.router {
            router.current = None;
        }
        self.close_segment(end, false)
    }

    /// The file about to be opened covers the time from `start`. Nothing to do
    /// for a sink that truncates.
    fn begin_segment(&mut self, start: NanoTime) {
        if let Some(segment) = &mut self.segment {
            segment.start = start;
            segment.last_row = None;
            segment.digest = None;
            segment.failed = false;
        }
    }

    /// Finish the open file and, for a segmented sink that lost nothing, record
    /// that it covers the time until `end`, and whether the recorder `rolled`
    /// from it to another file then or stopped.
    fn close_segment(&mut self, end: NanoTime, rolled: bool) -> Result<()> {
        let path = self.open.as_ref().map(|file| file.path.clone());
        self.close_file()?;
        if let (Some(path), Some(segment)) = (path, &self.segment)
            && !segment.failed
        {
            let end = end.max(segment.start);
            capture::mark_closed(&path, segment.last_row, end, segment.digest, rolled)
                .with_context(|| {
                    format!("{}: failed to mark {} closed", self.adapter, path.display())
                })?;
        }
        Ok(())
    }

    fn on_tick(&mut self, time: NanoTime, burst: &Burst<T>) -> Result<()> {
        if burst.is_empty() {
            return Ok(());
        }
        let written = self.write_burst(time, burst);
        if let Some(segment) = &mut self.segment {
            segment.last_row = Some(time);
            segment.failed |= written.is_err();
        }
        written
    }

    fn write_burst(&mut self, time: NanoTime, burst: &Burst<T>) -> Result<()> {
        self.route(time)?;
        for record in burst.iter() {
            self.write_row(time, record)?;
        }
        if self.flush_every_tick {
            self.write_pending()?;
        }
        Ok(())
    }

    /// Add one row to the batch, and write the batch if that fills it.
    fn write_row(&mut self, time: NanoTime, record: &T) -> Result<()> {
        let full = self.batch.push(time, record).with_context(|| {
            format!("{}: writing to {}", self.adapter, self.open_path_display())
        })?;
        if full {
            self.write_pending()?;
        } else if !self.flush_every_tick {
            self.pending_since.get_or_insert(time);
        }
        Ok(())
    }

    /// Write everything `tap` holds, each row at the time it was pushed with,
    /// which is `now` or, for one nothing took in its own cycle, earlier.
    ///
    /// A row that cannot be written is reported and left out, and the rest are
    /// still written: at teardown there is no later chance to.
    fn drain(&mut self, tap: &ArrowTap<T>, now: NanoTime) -> Result<()> {
        let mut result = Ok(());
        for (time, record) in tap.take() {
            let written = self.write_pushed(time, &record, now);
            let wrote = written.is_ok();
            result = result.and(written);
            if let Some(segment) = &mut self.segment {
                if wrote {
                    segment.last_row = Some(time);
                }
                // Of any row so far: a later one may have opened a new file, and
                // that one may be missing it.
                segment.failed |= result.is_err();
            }
        }
        if self.flush_every_tick {
            let written = self.write_pending();
            if let Some(segment) = &mut self.segment {
                segment.failed |= written.is_err();
            }
            result = result.and(written);
        }
        result
    }

    fn write_pushed(&mut self, time: NanoTime, record: &T, now: NanoTime) -> Result<()> {
        let start = self.segment.as_ref().map_or(NanoTime::ZERO, |s| s.start);
        anyhow::ensure!(
            start <= time && time <= now,
            "{}: a row was pushed at {time}, outside the run so far ({start} to {now}); push each \
             at the engine time of its cycle",
            self.adapter
        );
        self.route(time)?;
        self.write_row(time, record)
    }

    /// When the oldest pending row has waited [`flush_interval`]
    /// (SinkConfig::flush_interval); `None` if nothing is pending or there is no
    /// such bound.
    fn due(&self) -> Option<NanoTime> {
        let (since, interval) = (
            u64::from(self.pending_since?),
            u64::from(self.flush_interval?),
        );
        // Saturating: an interval too long to ever come up means "never",
        // which `NanoTime::MAX` is and a wrapped sum is not.
        Some(NanoTime::new(since.saturating_add(interval)))
    }

    /// Write the pending rows if the oldest has waited long enough at `now`.
    fn flush_overdue(&mut self, now: NanoTime) -> Result<()> {
        if self.due().is_none_or(|due| due > now) {
            return Ok(());
        }
        let written = self.write_pending();
        if let Some(segment) = &mut self.segment {
            segment.failed |= written.is_err();
        }
        written
    }

    /// For a partitioned sink, make the file for `time`'s partition the open
    /// one, finishing the previous partition's file first. Graph time is
    /// monotonic, so a partition once left is never revisited.
    fn route(&mut self, time: NanoTime) -> Result<()> {
        let Some(router) = &self.router else {
            return Ok(());
        };
        let key = PartitionKey::of(time, router.partition);
        if router.current == Some(key) {
            return Ok(());
        }
        let dir = router.root.join(key.relative_dir());
        let path = dir.join(&router.file_name);
        self.close_segment(time, true)?;
        self.begin_segment(time);
        std::fs::create_dir_all(&dir).with_context(|| {
            format!(
                "{}: failed to create partition {}",
                self.adapter,
                dir.display()
            )
        })?;
        self.open_file(path)?;
        if let Some(router) = &mut self.router {
            router.current = Some(key);
        }
        Ok(())
    }

    /// Hand the pending rows to the open file as one batch.
    fn write_pending(&mut self) -> Result<()> {
        let adapter = self.adapter;
        let Some(file) = self.open.as_mut() else {
            let lost = self.batch.pending();
            if lost == 0 {
                return Ok(());
            }
            // Dropped, having been reported: kept, they would be reported
            // again by every later run, and ride into a file opened later.
            self.pending_since = None;
            let _ = self.batch.take_batch();
            anyhow::bail!(
                "{adapter}: {lost} rows not written, there being no open file (an earlier error \
                 closed it, or an earlier run of this graph finished it)"
            );
        };
        let context = || format!("{adapter}: writing to {}", file.path.display());
        self.pending_since = None;
        let Some(batch) = self.batch.take_batch().with_context(context)? else {
            return Ok(());
        };
        file.writer.write(&batch).with_context(context)
    }

    /// Write what is pending and finish the open file, if any. With no open
    /// file, pending rows are an error, reported once.
    fn close_file(&mut self) -> Result<()> {
        if self.open.is_none() {
            // Rows with nowhere to go: the file was finished by an earlier run
            // of this graph, or closed by an error. Say so; they are not on
            // disk and nothing else will report it.
            return self.write_pending();
        }
        let pending = self.write_pending();
        let file = self
            .open
            .take()
            .expect("invariant: checked open above, and write_pending never closes it");
        let finished = file
            .writer
            .finish()
            .with_context(|| format!("{}: failed to finish {}", self.adapter, file.path.display()));
        if let (Some(segment), Ok(digest)) = (&mut self.segment, &finished) {
            segment.digest = *digest;
        }
        pending.and(finished.map(drop))
    }

    fn open_path_display(&self) -> String {
        self.open.as_ref().map_or_else(
            || "<no open file>".to_owned(),
            |f| f.path.display().to_string(),
        )
    }
}

/// The names of the segments of one path.
struct SegmentNames<'a> {
    dir: &'a Path,
    prefix: String,
    suffix: String,
}

impl<'a> SegmentNames<'a> {
    fn of(path: &'a Path) -> Result<Self> {
        let name =
            |part: Option<&std::ffi::OsStr>| part.and_then(|p| p.to_str()).map(str::to_owned);
        let stem = name(path.file_stem())
            .with_context(|| format!("{} does not name a UTF-8 file", path.display()))?;
        Ok(Self {
            dir: match path.parent() {
                Some(dir) if !dir.as_os_str().is_empty() => dir,
                _ => Path::new("."),
            },
            prefix: format!("{stem}."),
            suffix: name(path.extension()).map_or_else(String::new, |e| format!(".{e}")),
        })
    }

    fn path(&self, number: u64) -> PathBuf {
        let (prefix, suffix) = (&self.prefix, &self.suffix);
        self.dir.join(format!("{prefix}{number:06}{suffix}"))
    }

    /// The highest number taken; zero if there is none.
    fn last(&self) -> std::io::Result<u64> {
        let mut last = 0;
        for entry in std::fs::read_dir(self.dir)? {
            let taken = entry?.file_name();
            let number = taken
                .to_str()
                .and_then(|n| n.strip_prefix(&self.prefix))
                .and_then(|n| n.strip_suffix(&self.suffix))
                .and_then(|n| n.parse::<u64>().ok());
            last = last.max(number.unwrap_or(0));
        }
        Ok(last)
    }

    /// The segment created last, if any.
    fn previous(&self) -> Result<Option<PathBuf>> {
        match self.last() {
            Ok(0) => Ok(None),
            Ok(last) => Ok(Some(self.path(last))),
            // A partition nothing has been written to.
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => {
                Err(e).with_context(|| format!("failed to read directory {}", self.dir.display()))
            }
        }
    }
}

/// Create the next segment of `path`: `dir/data.arrows` becomes
/// `dir/data.000001.arrows`, or one past the highest number already there.
///
/// The number is only a starting guess. What makes the file ours is
/// `create_new`, which the filesystem refuses if the name exists, so any number
/// of processes can write to one directory without a lock: the loser of a race
/// for a name takes the next. Zero-padded, so name order is creation order.
///
/// So the numbers in a directory run from one with none left out, which is how a
/// reader knows of a file that has gone.
fn create_segment(path: &Path) -> Result<(PathBuf, File)> {
    let names = SegmentNames::of(path)?;
    let mut last = names.last()?;
    loop {
        last = last
            .checked_add(1)
            .with_context(|| format!("no segment number is left under {}", names.dir.display()))?;
        let path = names.path(last);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Replay
// ---------------------------------------------------------------------------

/// The files a replay reads, grouped by directory: `path` itself when it is
/// not a directory (whether it exists is the opener's to report), or every
/// `*.{extension}` file under it, recursively. Groups are ordered by directory
/// path — which for a zero-padded Hive tree is time order — and files within a
/// group by name. Anything else in the tree (`_SUCCESS` markers, sidecars) is
/// ignored.
///
/// Files sharing a directory are one group because they share a partition (two
/// runs into one root under different `file_name`s, say): their rows
/// interleave in time, so [`replay_batch_files`] merges them rather than
/// replaying one after another.
///
/// Fails if the directory cannot be read or holds no matching file.
pub(crate) fn input_files(
    path: &Path,
    extension: &str,
    adapter: &str,
) -> Result<Vec<Vec<PathBuf>>> {
    if !path.is_dir() {
        return Ok(vec![vec![path.to_path_buf()]]);
    }
    let mut files = Vec::new();
    walk(path, extension, adapter, &mut files)?;
    if files.is_empty() {
        anyhow::bail!("{adapter}: no .{extension} files under {}", path.display());
    }
    let mut groups: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for file in files {
        let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
        groups.entry(dir).or_default().push(file);
    }
    Ok(groups
        .into_values()
        .map(|mut group| {
            group.sort();
            group
        })
        .collect())
}

fn walk(dir: &Path, extension: &str, adapter: &str, out: &mut Vec<PathBuf>) -> Result<()> {
    let context = || format!("{adapter}: failed to read directory {}", dir.display());
    for entry in std::fs::read_dir(dir).with_context(context)? {
        let path = entry.with_context(context)?.path();
        if path.is_dir() {
            walk(&path, extension, adapter, out)?;
        } else if path.extension().is_some_and(|e| e == extension) {
            out.push(path);
        }
    }
    Ok(())
}

/// Where a replayed row's time comes from.
pub(crate) enum RowTime<F> {
    /// The caller's function of the record.
    Record(F),
    /// The file's own time column, by name; the record need not name it.
    Column(String),
}

/// The values of a batch's nanosecond time column.
pub(crate) fn column_times<'a>(batch: &'a RecordBatch, name: &str) -> Result<&'a [i64]> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>())
        .map(|times| times.values().as_ref())
        .with_context(|| format!("no nanosecond time column `{name}`"))
}

/// One file being replayed: its batch reader and the rows of the batch it is
/// draining.
struct Cursor<T, R> {
    path: PathBuf,
    reader: R,
    rows: std::vec::IntoIter<T>,
    /// One per row under [`RowTime::Column`]; empty otherwise.
    times: std::vec::IntoIter<i64>,
}

impl<T, R> Cursor<T, R>
where
    T: DeserializeOwned,
    R: Iterator<Item = std::result::Result<RecordBatch, ArrowError>>,
{
    /// The file's next row and its time, decoding the next batch when the
    /// current one is drained; `None` at end of file.
    fn next_row<F: Fn(&T) -> NanoTime>(
        &mut self,
        adapter: &str,
        time: &RowTime<F>,
    ) -> Result<Option<(NanoTime, T)>> {
        loop {
            if let Some(row) = self.rows.next() {
                let at = match time {
                    RowTime::Record(get_time) => get_time(&row),
                    RowTime::Column(_) => {
                        let nanos = self.times.next();
                        NanoTime::new(nanos.expect("invariant: one time per row") as u64)
                    }
                };
                return Ok(Some((at, row)));
            }
            let Some(batch) = self.reader.next() else {
                return Ok(None);
            };
            let display = self.path.display();
            let batch = batch.with_context(|| {
                format!("{adapter}: failed to decode a record batch from {display}")
            })?;
            if let RowTime::Column(name) = time {
                self.times = column_times(&batch, name)
                    .with_context(|| format!("{adapter}: reading {display}"))?
                    .to_vec()
                    .into_iter();
            }
            self.rows = serde_arrow::from_record_batch::<Vec<T>>(&batch)
                .with_context(|| format!("{adapter}: failed to deserialize rows from {display}"))?
                .into_iter();
        }
    }
}

/// The open files of one group, each with its next row (`None` until primed)
/// stamped with its time. A drained file is dropped, which closes it.
pub(crate) struct Merge<T, R> {
    cursors: Vec<Cursor<T, R>>,
    heads: Vec<Option<(NanoTime, T)>>,
}

impl<T, R> Merge<T, R>
where
    T: DeserializeOwned,
    R: Iterator<Item = std::result::Result<RecordBatch, ArrowError>>,
{
    pub(crate) fn empty() -> Self {
        Self {
            cursors: Vec::new(),
            heads: Vec::new(),
        }
    }

    fn open<O>(paths: Vec<PathBuf>, open: &O) -> Result<Self>
    where
        O: Fn(&Path) -> Result<R>,
    {
        let mut merge = Self::empty();
        for path in paths {
            merge.push(path, open)?;
        }
        Ok(merge)
    }

    fn push<O>(&mut self, path: PathBuf, open: &O) -> Result<()>
    where
        O: Fn(&Path) -> Result<R>,
    {
        self.cursors.push(Cursor {
            reader: open(&path)?,
            path,
            rows: Vec::new().into_iter(),
            times: Vec::new().into_iter(),
        });
        self.heads.push(None);
        Ok(())
    }

    /// Open one more file and read its first row.
    pub(crate) fn add<O, F>(
        &mut self,
        path: PathBuf,
        open: &O,
        adapter: &str,
        time: &RowTime<F>,
    ) -> Result<()>
    where
        O: Fn(&Path) -> Result<R>,
        F: Fn(&T) -> NanoTime,
    {
        self.push(path, open)?;
        self.advance(self.cursors.len() - 1, adapter, time)
    }

    /// Read every file's first row (a decode error surfaces here, on the
    /// producer task, not at wiring).
    fn prime<F: Fn(&T) -> NanoTime>(&mut self, adapter: &str, time: &RowTime<F>) -> Result<()> {
        for i in (0..self.cursors.len()).rev() {
            self.advance(i, adapter, time)?;
        }
        Ok(())
    }

    /// Read file `i`'s next row, dropping the file if there is none.
    fn advance<F: Fn(&T) -> NanoTime>(
        &mut self,
        i: usize,
        adapter: &str,
        time: &RowTime<F>,
    ) -> Result<()> {
        self.heads[i] = self.cursors[i].next_row(adapter, time)?;
        if self.heads[i].is_none() {
            self.cursors.remove(i);
            self.heads.remove(i);
        }
        Ok(())
    }

    /// The earliest pending row's time and file — on a tie, the file that was
    /// added first.
    fn earliest(&self) -> Option<(NanoTime, usize)> {
        self.heads
            .iter()
            .enumerate()
            .filter_map(|(i, head)| head.as_ref().map(|(time, _)| (*time, i)))
            .min()
    }

    /// The time of the row [`next`](Self::next) would return.
    pub(crate) fn next_time(&self) -> Option<NanoTime> {
        self.earliest().map(|(time, _)| time)
    }

    /// The earliest pending row across the group, or `None` when every file is
    /// drained.
    pub(crate) fn next<F: Fn(&T) -> NanoTime>(
        &mut self,
        adapter: &str,
        time: &RowTime<F>,
    ) -> Result<Option<(NanoTime, T)>> {
        let Some((_, i)) = self.earliest() else {
            return Ok(None);
        };
        let head = self.heads[i].take();
        self.advance(i, adapter, time)?;
        Ok(head)
    }
}

/// Lazy, bounded replay of `groups` as one stream: each record is emitted on
/// the graph clock at `get_time(&record)`, records sharing a timestamp riding
/// one burst.
///
/// Groups (see [`input_files`]) are replayed one after another; the files
/// within a group are merged by `get_time`, ties going to the file that sorts
/// first, so a partition holding several files reads back in time order.
///
/// `open` turns a path into an iterator of record batches and carries its own
/// error context. The first group is opened here, at wiring (fail-fast); the
/// rest are opened on the producer task as the replay reaches them, one group
/// at a time. Each file holds one deserialized batch at a time, so the working
/// set is one batch per file in the open group plus whatever the format's
/// readers hold — paced against the graph by `buffer_size` (see
/// [`produce_async`]). A later open failure, a batch that fails to decode, or
/// one that does not deserialize into `T` aborts the run mid-stream with
/// context naming `adapter` and the file.
///
/// Panics if `groups` is empty; [`input_files`] never returns an empty list.
pub(crate) fn replay_batch_files<T, F, O, R>(
    g: &GraphBuilder,
    adapter: &'static str,
    groups: Vec<Vec<PathBuf>>,
    open: O,
    get_time: F,
    buffer_size: Option<usize>,
) -> Result<Stream<Burst<T>>>
where
    T: Clone + Default + DeserializeOwned + Send + 'static,
    F: Fn(&T) -> NanoTime + Send + 'static,
    O: Fn(&Path) -> Result<R> + Send + 'static,
    R: Iterator<Item = std::result::Result<RecordBatch, ArrowError>> + Send + 'static,
{
    let mut groups = groups.into_iter();
    let first = groups
        .next()
        .expect("invariant: input_files never returns an empty list");
    let first = Merge::open(first, &open)?;
    let time = RowTime::Record(get_time);
    produce_async(
        g,
        move |_p: RunParams| async move {
            Ok(async_stream::stream! {
                let mut current = Some(first);
                while let Some(mut merge) = current.take() {
                    if let Err(e) = merge.prime(adapter, &time) {
                        yield Err(e);
                        return;
                    }
                    loop {
                        match merge.next(adapter, &time) {
                            Ok(Some(row)) => yield Ok(row),
                            Ok(None) => break,
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        }
                    }
                    if let Some(next) = groups.next() {
                        match Merge::open(next, &open) {
                            Ok(merge) => current = Some(merge),
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        }
                    }
                }
            })
        },
        buffer_size,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-04T09:30:15Z — every field distinct from its position, and the
    /// day and hour need zero-padding.
    fn t() -> NanoTime {
        NanoTime::new(1_791_106_215_000_000_000)
    }

    fn dir(time: NanoTime, partition: TimePartition) -> PathBuf {
        PartitionKey::of(time, partition).relative_dir()
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Timed {
        time: i64,
        px: f64,
    }

    #[test]
    fn record_field_colliding_with_the_time_column_is_rejected() {
        let err = match BatchBuilder::<Timed>::new("test_write", Some("time"), 8) {
            Ok(_) => panic!("a `time` field collides with the time column"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("has a field named `time`"), "{err}");
        assert!(BatchBuilder::<Timed>::new("test_write", Some("t"), 8).is_ok());
        assert!(BatchBuilder::<Timed>::new("test_write", None, 8).is_ok());
    }

    #[test]
    fn epoch_is_the_first_hour_of_1970() {
        assert_eq!(
            dir(NanoTime::ZERO, TimePartition::Hour),
            PathBuf::from("year=1970/month=01/day=01/hour=00")
        );
    }

    #[test]
    fn partition_dirs_nest_and_zero_pad() {
        assert_eq!(dir(t(), TimePartition::Year), PathBuf::from("year=2026"));
        assert_eq!(
            dir(t(), TimePartition::Month),
            PathBuf::from("year=2026/month=10")
        );
        assert_eq!(
            dir(t(), TimePartition::Day),
            PathBuf::from("year=2026/month=10/day=04")
        );
        assert_eq!(
            dir(t(), TimePartition::Hour),
            PathBuf::from("year=2026/month=10/day=04/hour=09")
        );
    }

    /// Two times in one partition share a key; the first instant outside it
    /// does not — the comparison the sink's file switch rides on.
    #[test]
    fn partition_keys_compare_by_granularity() {
        use std::time::Duration;
        let key = PartitionKey::of;
        let same_hour = t() + Duration::from_secs(29 * 60 + 44); // 09:59:59
        let next_hour = t() + Duration::from_secs(29 * 60 + 45); // 10:00:00
        assert_eq!(
            key(t(), TimePartition::Hour),
            key(same_hour, TimePartition::Hour)
        );
        assert_ne!(
            key(t(), TimePartition::Hour),
            key(next_hour, TimePartition::Hour)
        );
        // Coarser granularities ignore the finer fields.
        assert_eq!(
            key(t(), TimePartition::Day),
            key(next_hour, TimePartition::Day)
        );
        let next_year = NanoTime::new(1_798_761_600_000_000_000); // 2027-01-01T00:00:00Z
        assert_eq!(
            key(t(), TimePartition::Year),
            key(
                NanoTime::new(1_798_761_599_999_999_999),
                TimePartition::Year
            )
        );
        assert_ne!(
            key(t(), TimePartition::Year),
            key(next_year, TimePartition::Year)
        );
    }
}
