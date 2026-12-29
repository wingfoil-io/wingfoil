//! Arrow IPC adapter: a serde-typed, lazy, bounded replay **source** and a
//! batching, crash-tolerant file **sink** with Hive-style time
//! partitioning. Wingfoil-only — there is no legacy adapter to port tests from —
//! so these pin the adapter's own contract: burst grouping and tick times on
//! replay, wiring-time versus mid-stream errors, the written schema, that the
//! sink streams (readable mid-run, per tick) and survives an aborted run, and
//! the partitioned layout round-tripping through a directory read.
//!
//! Historical tests run `RunMode::HistoricalFrom(NanoTime::ZERO)` and assert
//! values *and* tick times. The one realtime test asserts what was written and
//! that its times are sane, not the times themselves.

#![cfg(feature = "arrow")]

use std::cell::RefCell;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use arrow_array::RecordBatch;
use arrow_ipc::reader::StreamReader;
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, FieldRef, Schema, SchemaRef, TimeUnit};
use serde::{Deserialize, Serialize};
use serde_arrow::schema::{SchemaLike, TracingOptions};
use wingfoil::adapters::arrow::{
    ArrowCompression, ArrowReadOptions, ArrowSinkOps, ArrowTap, ArrowWriteOptions, CaptureItem,
    TimePartition, arrow_read, arrow_read_capture, arrow_read_capture_window,
    arrow_read_with_options, arrow_segments,
};
use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor, RunMode};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Quote {
    ts: u64,
    px: f64,
    qty: i64,
}

fn q(ts: u64, px: f64, qty: i64) -> Quote {
    Quote { ts, px, qty }
}

fn quote_time(r: &Quote) -> NanoTime {
    NanoTime::new(r.ts)
}

/// `Quote` plus a column `Quote` does not name.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WideQuote {
    ts: u64,
    venue: String,
    px: f64,
    qty: i64,
}

/// `Quote`'s shape with `px` as a string — it cannot deserialize into `Quote`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct BadQuote {
    ts: u64,
    px: String,
    qty: i64,
}

/// A row as the sink writes it: the leading `time` column, then `Quote`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Stamped {
    time: i64,
    ts: u64,
    px: f64,
    qty: i64,
}

/// A unique temp path (pid + process-wide counter) — a file or a directory.
fn tmp(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("wf_arrow_{}_{n}_{name}", std::process::id()))
}

fn fields<T: for<'de> Deserialize<'de>>() -> Vec<FieldRef> {
    Vec::<FieldRef>::from_type::<T>(TracingOptions::default()).unwrap()
}

/// Write `rows` straight through `arrow_ipc` (no adapter involved), `chunk`
/// rows per record batch.
fn write_fixture<T: Serialize + for<'de> Deserialize<'de>>(path: &Path, rows: &[T], chunk: usize) {
    let fields = fields::<T>();
    let schema = Schema::new(fields.clone());
    let mut w = StreamWriter::try_new(File::create(path).unwrap(), &schema).unwrap();
    for part in rows.chunks(chunk) {
        w.write(&serde_arrow::to_record_batch(&fields, &part).unwrap())
            .unwrap();
    }
    w.finish().unwrap();
}

/// Read a file back with `arrow_ipc` directly: its schema and batches.
fn read_batches(path: &Path) -> (SchemaRef, Vec<RecordBatch>) {
    let reader = StreamReader::try_new(File::open(path).unwrap(), None).unwrap();
    let schema = reader.schema();
    let batches = reader.collect::<Result<Vec<_>, _>>().unwrap();
    (schema, batches)
}

/// Every row of a file the sink wrote with its default time column.
fn read_stamped(path: &Path) -> Vec<Stamped> {
    read_batches(path)
        .1
        .iter()
        .flat_map(|b| serde_arrow::from_record_batch::<Vec<Stamped>>(b).unwrap())
        .collect()
}

/// Rows readable *right now*, through a reader that tolerates a stream the
/// writer has not finished (no end-of-stream marker yet).
fn rows_now(path: &Path) -> usize {
    let reader = StreamReader::try_new(File::open(path).unwrap(), None).unwrap();
    reader.map(|b| b.unwrap().num_rows()).sum()
}

/// The default with every tick written as it comes: for the tests about what a
/// kill leaves, which the default (batched) would hide behind pending rows.
fn per_tick() -> ArrowWriteOptions {
    ArrowWriteOptions {
        flush_every_tick: true,
        ..Default::default()
    }
}

fn buffered(buffer_size: Option<usize>) -> ArrowReadOptions {
    ArrowReadOptions {
        buffer_size,
        ..Default::default()
    }
}

type Ticks = Vec<(NanoTime, Vec<Quote>)>;

fn flatten(ticks: Vec<(NanoTime, Burst<Quote>)>) -> Ticks {
    ticks
        .into_iter()
        .map(|(t, b)| (t, b.into_iter().collect()))
        .collect()
}

/// Replay `path` historically and return every burst with its tick time.
fn replay(path: &Path, options: ArrowReadOptions) -> Ticks {
    let g = GraphBuilder::new();
    let acc = arrow_read_with_options(&g, path, quote_time, options)
        .unwrap()
        .with_time()
        .accumulate();
    let mut r = g.build();
    r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();
    flatten(r.value(&acc))
}

/// `Stream` is not `Debug`, so `expect_err` does not compile on a factory's
/// result.
fn wiring_error<T>(result: anyhow::Result<T>, expectation: &str) -> String {
    match result {
        Ok(_) => panic!("expected a wiring error: {expectation}"),
        Err(e) => format!("{e:#}"),
    }
}

/// Relative paths of every file under `root`, sorted.
fn tree(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                let rel = path.strip_prefix(root).unwrap();
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Source
// ---------------------------------------------------------------------------

#[test]
fn read_emits_all_rows_each_a_single_burst() {
    let path = tmp("all_rows.arrows");
    let rows: Vec<Quote> = (1..=6).map(|i| q(1000 + i, i as f64, i as i64)).collect();
    write_fixture(&path, &rows, 4); // two batches: the replay crosses a boundary

    let ticks = replay(&path, ArrowReadOptions::default());
    let expected: Ticks = rows
        .iter()
        .map(|r| (NanoTime::new(r.ts), vec![r.clone()]))
        .collect();
    assert_eq!(ticks, expected);
}

#[test]
fn same_timestamp_rows_ride_one_burst() {
    let path = tmp("same_time.arrows");
    let rows = vec![
        q(1001, 1.0, 1),
        q(1002, 2.0, 2),
        q(1003, 3.0, 3),
        q(1003, 3.5, 4),
        q(1004, 4.0, 5),
    ];
    write_fixture(&path, &rows, 1); // the 1003 pair straddles two batches

    let ticks = replay(&path, ArrowReadOptions::default());
    assert_eq!(
        ticks,
        vec![
            (NanoTime::new(1001), vec![rows[0].clone()]),
            (NanoTime::new(1002), vec![rows[1].clone()]),
            (NanoTime::new(1003), vec![rows[2].clone(), rows[3].clone()]),
            (NanoTime::new(1004), vec![rows[4].clone()]),
        ]
    );
}

#[test]
fn missing_path_is_a_wiring_error() {
    let g = GraphBuilder::new();
    let err = wiring_error(
        arrow_read(&g, tmp("does_not_exist.arrows"), quote_time),
        "missing file",
    );
    assert!(err.contains("arrow_read: failed to open"), "{err}");
}

#[test]
fn non_ipc_file_is_a_wiring_error() {
    let path = tmp("not_ipc.arrows");
    std::fs::write(&path, "time,px\n1,2.0\n").unwrap();
    let g = GraphBuilder::new();
    let err = wiring_error(arrow_read(&g, &path, quote_time), "not an IPC stream");
    assert!(
        err.contains("arrow_read: failed to read the Arrow IPC stream header"),
        "{err}"
    );
}

#[test]
fn directory_without_arrows_files_is_a_wiring_error() {
    let dir = tmp("empty_dir");
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    // Present but ignored: only `*.arrows` counts.
    std::fs::write(dir.join("nested").join("_SUCCESS"), "").unwrap();
    std::fs::write(dir.join("data.csv"), "1,2\n").unwrap();
    let g = GraphBuilder::new();
    let err = wiring_error(arrow_read(&g, &dir, quote_time), "no .arrows files");
    assert!(err.contains("arrow_read: no .arrows files under"), "{err}");
}

#[test]
fn columns_the_record_does_not_name_are_ignored() {
    let path = tmp("wide.arrows");
    let wide = vec![
        WideQuote {
            ts: 10,
            venue: "XLON".into(),
            px: 1.5,
            qty: 3,
        },
        WideQuote {
            ts: 20,
            venue: "XNAS".into(),
            px: 2.5,
            qty: 4,
        },
    ];
    write_fixture(&path, &wide, 16);
    assert_eq!(
        replay(&path, ArrowReadOptions::default()),
        vec![
            (NanoTime::new(10), vec![q(10, 1.5, 3)]),
            (NanoTime::new(20), vec![q(20, 2.5, 4)]),
        ]
    );
}

/// A column whose type cannot deserialize into `T` aborts the run with
/// context, not a panic — and does so mid-stream: the good file ahead of it in
/// the directory has already been delivered.
#[test]
fn undeserializable_column_aborts_the_run_mid_stream() {
    let dir = tmp("bad_types");
    std::fs::create_dir_all(&dir).unwrap();
    write_fixture(&dir.join("a.arrows"), &[q(10, 1.0, 1), q(20, 2.0, 2)], 16);
    // A later directory, so a later group: files sharing a directory are
    // merged, and a merge reads every file's first batch before emitting.
    std::fs::create_dir_all(dir.join("later")).unwrap();
    write_fixture(
        &dir.join("later").join("b.arrows"),
        &[BadQuote {
            ts: 30,
            px: "three".into(),
            qty: 3,
        }],
        16,
    );

    let g = GraphBuilder::new();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    let _probe = arrow_read::<Quote, _>(&g, &dir, quote_time)
        .expect("the first file opens fine; the error is in the second")
        .with_time()
        .for_each(move |(t, b)| {
            sink.borrow_mut()
                .push((*t, b.iter().cloned().collect::<Vec<_>>()));
            Ok(())
        });
    let mut r = g.build();
    let err = r
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .expect_err("the second file's px column is a string");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("arrow_read: failed to deserialize rows from"),
        "{msg}"
    );
    assert!(msg.contains("b.arrows"), "{msg}");
    // Delivery had begun. How much of the good file lands first is the
    // receiver's business, not the adapter's: it reads one group past `now`
    // to close a same-time group, so the error can pre-empt the last good
    // group (today it does: only t=10 is seen). Pin the prefix, not its length.
    let seen = seen.borrow();
    let good = [
        (NanoTime::new(10), vec![q(10, 1.0, 1)]),
        (NanoTime::new(20), vec![q(20, 2.0, 2)]),
    ];
    assert!(!seen.is_empty(), "the first file's rows were delivered");
    assert_eq!(seen[..], good[..seen.len()]);
}

/// The bound changes the producer's pace, never the result — including for a
/// same-time burst larger than the bound, which rides one slot unsplit.
#[test]
fn bounded_replay_matches_unbounded() {
    let path = tmp("bounded.arrows");
    let mut rows = vec![q(1, 0.0, 0), q(2, 0.0, 1)];
    rows.extend((0..7).map(|i| q(5, 1.0, i))); // a 7-row burst, bound is 2 or 5
    rows.extend((6..20).map(|t| q(t, 2.0, t as i64)));
    write_fixture(&path, &rows, 3);

    let unbounded = replay(&path, buffered(None));
    assert_eq!(unbounded.len(), 2 + 1 + 14);
    assert_eq!(unbounded[2], (NanoTime::new(5), rows[2..9].to_vec()));
    for bound in [Some(2), Some(5)] {
        assert_eq!(
            replay(&path, buffered(bound)),
            unbounded,
            "buffer_size {bound:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Sink
// ---------------------------------------------------------------------------

/// read → transform → write → read back: values, tick times, and the written
/// schema — a leading `time: Timestamp(ns)` column, then `Quote`'s fields.
#[test]
fn round_trip_preserves_values_times_and_schema() {
    let input = tmp("rt_in.arrows");
    let output = tmp("rt_out.arrows");
    let rows = vec![
        q(100, 10.0, 1),
        q(200, 11.5, 2),
        q(200, 11.75, 3),
        q(300, 9.75, 4),
    ];
    write_fixture(&input, &rows, 16);

    let g = GraphBuilder::new();
    let bumped = arrow_read(&g, &input, quote_time).unwrap().map(|b| {
        b.iter()
            .map(|r| q(r.ts, r.px + 1.0, r.qty))
            .collect::<Burst<Quote>>()
    });
    let _sink = bumped
        .arrow_write_with_options(&output, per_tick())
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();

    let (schema, batches) = read_batches(&output);
    let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
    assert_eq!(names, ["time", "ts", "px", "qty"]);
    assert_eq!(
        schema.field(0).data_type(),
        &DataType::Timestamp(TimeUnit::Nanosecond, None)
    );
    // One batch per tick (flush_every_tick), the same-time pair in one.
    assert_eq!(
        batches.iter().map(|b| b.num_rows()).collect::<Vec<_>>(),
        [1, 2, 1]
    );
    assert_eq!(
        read_stamped(&output),
        rows.iter()
            .map(|r| Stamped {
                time: r.ts as i64,
                ts: r.ts,
                px: r.px + 1.0,
                qty: r.qty
            })
            .collect::<Vec<_>>()
    );

    let expected: Ticks = vec![
        (NanoTime::new(100), vec![q(100, 11.0, 1)]),
        (NanoTime::new(200), vec![q(200, 12.5, 2), q(200, 12.75, 3)]),
        (NanoTime::new(300), vec![q(300, 10.75, 4)]),
    ];
    assert_eq!(replay(&output, ArrowReadOptions::default()), expected);
}

/// The sink's `time` column reads back as `i64` nanoseconds, so a record type
/// that names it replays a capture at the graph times that wrote it — here
/// times that differ from the records' own `ts`.
#[test]
fn time_column_reads_back_as_i64_and_drives_replay() {
    let path = tmp("captured.arrows");
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_nanos(100))
        .count()
        .map(|&n| q(n, n as f64, n as i64))
        .arrow_write(&path)
        .unwrap();
    g.build()
        .run(
            RunMode::HistoricalFrom(NanoTime::new(1_000)),
            RunFor::Cycles(3),
        )
        .unwrap();

    let g = GraphBuilder::new();
    let acc = arrow_read(&g, &path, |s: &Stamped| NanoTime::new(s.time as u64))
        .unwrap()
        .with_time()
        .accumulate();
    let mut r = g.build();
    r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();
    let ticks: Vec<(NanoTime, Vec<Stamped>)> = r
        .value(&acc)
        .into_iter()
        .map(|(t, b)| (t, b.into_iter().collect()))
        .collect();
    let row = |time: i64, n: u64| Stamped {
        time,
        ts: n,
        px: n as f64,
        qty: n as i64,
    };
    assert_eq!(
        ticks,
        vec![
            (NanoTime::new(1_000), vec![row(1_000, 1)]),
            (NanoTime::new(1_100), vec![row(1_100, 2)]),
            (NanoTime::new(1_200), vec![row(1_200, 3)]),
        ]
    );
}

#[test]
fn time_column_none_writes_record_columns_only() {
    let input = tmp("notime_in.arrows");
    let output = tmp("notime_out.arrows");
    write_fixture(&input, &[q(1, 1.0, 1), q(2, 2.0, 2)], 16);

    let g = GraphBuilder::new();
    let options = ArrowWriteOptions {
        time_column: None,
        ..Default::default()
    };
    let _sink = arrow_read(&g, &input, quote_time)
        .unwrap()
        .arrow_write_with_options(&output, options)
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();

    let (schema, _) = read_batches(&output);
    assert_eq!(schema.fields(), Schema::new(fields::<Quote>()).fields());
    assert_eq!(
        replay(&output, ArrowReadOptions::default()),
        vec![
            (NanoTime::new(1), vec![q(1, 1.0, 1)]),
            (NanoTime::new(2), vec![q(2, 2.0, 2)]),
        ]
    );
}

/// A plain `Stream<T>` sinks by wrapping each value in a one-element burst.
#[test]
fn single_value_stream_sink() {
    let output = tmp("single.arrows");
    let g = GraphBuilder::new();
    let quotes = g
        .ticker(Duration::from_nanos(10))
        .count()
        .map(|&n| q(n * 10, n as f64 / 2.0, n as i64));
    let _sink = quotes.arrow_write(&output).unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(3))
        .unwrap();

    assert_eq!(
        read_stamped(&output),
        vec![
            Stamped {
                time: 0,
                ts: 10,
                px: 0.5,
                qty: 1
            },
            Stamped {
                time: 10,
                ts: 20,
                px: 1.0,
                qty: 2
            },
            Stamped {
                time: 20,
                ts: 30,
                px: 1.5,
                qty: 3
            },
        ]
    );
}

#[test]
fn untraceable_record_is_a_wiring_error() {
    let g = GraphBuilder::new();
    let prices = g.ticker(Duration::from_nanos(1)).count().map(|&n| n as f64);
    let err = wiring_error(prices.arrow_write(tmp("f64.arrows")), "f64 is not a struct");
    assert!(
        err.contains("arrow_write: cannot trace an Arrow schema for `f64`"),
        "{err}"
    );
}

/// A record field named like the sink's time column would write two columns
/// of one name; the shared core refuses it at wiring.
#[test]
fn record_field_named_like_the_time_column_is_a_wiring_error() {
    let g = GraphBuilder::new();
    let stamped = g.ticker(Duration::from_nanos(1)).count().map(|&n| Stamped {
        time: n as i64,
        ..Default::default()
    });
    let err = wiring_error(
        stamped.arrow_write(tmp("dup_time.arrows")),
        "`time` collides",
    );
    assert!(
        err.contains("arrow_write:") && err.contains("has a field named `time`"),
        "{err}"
    );
}

/// Several thousand rows written with a small `batch_size` and no per-tick
/// flush land as many full batches; the replay crosses every boundary and
/// matches across bounds.
#[test]
fn many_batches_round_trip() {
    const N: u64 = 5_000;
    const BATCH: usize = 64;
    let path = tmp("many.arrows");
    let g = GraphBuilder::new();
    let quotes = g
        .ticker(Duration::from_nanos(1))
        .count()
        .map(|&n| q(n, n as f64, -(n as i64)));
    let options = ArrowWriteOptions {
        batch_size: BATCH,
        flush_every_tick: false,
        ..Default::default()
    };
    let _sink = quotes.arrow_write_with_options(&path, options).unwrap();
    g.build()
        .run(
            RunMode::HistoricalFrom(NanoTime::ZERO),
            RunFor::Cycles(N as u32),
        )
        .unwrap();

    let (_, batches) = read_batches(&path);
    let sizes: Vec<usize> = batches.iter().map(|b| b.num_rows()).collect();
    assert_eq!(sizes.len(), (N as usize).div_ceil(BATCH));
    assert!(sizes[..sizes.len() - 1].iter().all(|&s| s == BATCH));
    assert_eq!(sizes.iter().sum::<usize>(), N as usize);

    let expected: Ticks = (1..=N)
        .map(|n| (NanoTime::new(n), vec![q(n, n as f64, -(n as i64))]))
        .collect();
    for bound in [None, Some(2), Some(5)] {
        assert_eq!(replay(&path, buffered(bound)), expected, "{bound:?}");
    }
}

/// Wire a ticker → quote → sink graph plus a probe, *wired after the sink*,
/// that counts the rows readable from the file on every tick while the writer
/// is still open.
fn probe_while_writing(path: &Path, options: ArrowWriteOptions, cycles: u32) -> Vec<usize> {
    let g = GraphBuilder::new();
    let ticks = g.ticker(Duration::from_nanos(10)).count();
    let _sink = ticks
        .map(|&n| q(n, n as f64, n as i64))
        .arrow_write_with_options(path, options)
        .unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let probe_seen = seen.clone();
    let probe_path = path.to_path_buf();
    let _probe = ticks.for_each(move |_| {
        probe_seen.borrow_mut().push(rows_now(&probe_path));
        Ok(())
    });
    g.build()
        .run(
            RunMode::HistoricalFrom(NanoTime::ZERO),
            RunFor::Cycles(cycles),
        )
        .unwrap();
    seen.take()
}

/// Per-tick flush: the open file is readable mid-run and grows by one batch a
/// tick. The probe runs in the same cycle as the sink, before or after it, so
/// on tick `k` it sees `k - 1` or `k` rows; either way the count climbs every
/// tick. After the run the file holds every row, one batch each.
#[test]
fn sink_streams_one_batch_per_tick() {
    let path = tmp("streams.arrows");
    let seen = probe_while_writing(&path, per_tick(), 5);
    assert_eq!(seen.len(), 5);
    for (k, rows) in seen.iter().enumerate() {
        assert!(*rows == k || *rows == k + 1, "tick {}: {rows} rows", k + 1);
    }
    assert!(seen.windows(2).all(|w| w[1] == w[0] + 1), "{seen:?}");

    let (_, batches) = read_batches(&path);
    assert_eq!(
        batches.iter().map(|b| b.num_rows()).collect::<Vec<_>>(),
        [1; 5]
    );
}

/// The row counts of a file's batches.
fn batch_rows(path: &Path) -> Vec<usize> {
    read_batches(path).1.iter().map(|b| b.num_rows()).collect()
}

/// The default batches: ticks closer together than `flush_interval` share a
/// batch, and nothing is written until one is due. A tick that finds the oldest
/// pending row overdue writes everything pending, itself included; what is left
/// goes out at teardown. Graph time decides, so the file is the same every run.
#[test]
fn the_default_batches_ticks_until_the_oldest_is_a_second_old() {
    let path = tmp("batched.arrows");
    // Four ticks 400 ms apart: 0.4 s, 0.8 s, 1.2 s, 1.6 s. The first is a
    // second old at 1.4 s, which the tick at 1.6 s finds.
    let seen = {
        let g = GraphBuilder::new();
        let ticks = g.ticker(Duration::from_millis(400)).count();
        let _sink = ticks
            .map(|&n| q(n, n as f64, n as i64))
            .arrow_write(&path)
            .unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let (probe_seen, probe_path) = (seen.clone(), path.clone());
        let _probe = ticks.for_each(move |_| {
            probe_seen.borrow_mut().push(rows_now(&probe_path));
            Ok(())
        });
        g.build()
            .run(
                RunMode::HistoricalFrom(NanoTime::new(400_000_000)),
                RunFor::Cycles(5),
            )
            .unwrap();
        seen.take()
    };
    // The probe shares each cycle with the sink and may run on either side of
    // it, so the tick that writes is not asserted: only that three ticks in
    // nothing has been written, and that by the fifth the first four have.
    assert_eq!(seen[..3], [0, 0, 0], "{seen:?}");
    assert_eq!(seen[4], 4, "{seen:?}");
    assert_eq!(batch_rows(&path), [4, 1]);
}

/// `flush_interval: None` leaves only `batch_size` and teardown.
#[test]
fn without_a_flush_interval_only_a_full_batch_is_written() {
    let path = tmp("no_interval.arrows");
    let options = ArrowWriteOptions {
        batch_size: 3,
        flush_interval: None,
        ..Default::default()
    };
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_secs(10))
        .count()
        .map(|&n| q(n, n as f64, n as i64))
        .arrow_write_with_options(&path, options)
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(7))
        .unwrap();
    assert_eq!(batch_rows(&path), [3, 3, 1]);
}

/// In real time a feed that goes quiet is still written: the sink wakes itself
/// when its oldest pending row falls due, with no further tick to prompt it.
/// One row is sent and the run then idles well past the interval; the row is
/// on disk before the run ends, which only the sink's own wake can explain.
#[test]
fn a_quiet_realtime_feed_is_written_when_the_interval_is_up() {
    let path = tmp("quiet_flush.arrows");
    let options = ArrowWriteOptions {
        flush_interval: Some(Duration::from_millis(50)),
        ..Default::default()
    };
    let g = GraphBuilder::new();
    let (rows, sender) = g.channel::<Quote>();
    let _sink = rows.arrow_write_with_options(&path, options).unwrap();
    // Looks at the file every 20 ms, on a clock of its own.
    let seen = Rc::new(RefCell::new(Vec::new()));
    let (probe_seen, probe_path) = (seen.clone(), path.clone());
    let _probe = g.ticker(Duration::from_millis(20)).for_each(move |_| {
        probe_seen.borrow_mut().push(rows_now(&probe_path));
        Ok(())
    });
    assert!(sender.send(q(1, 1.0, 1)));
    g.build()
        .run(
            RunMode::RealTime,
            RunFor::Duration(Duration::from_millis(400)),
        )
        .unwrap();
    let seen = seen.take();
    assert_eq!(seen.first(), Some(&0), "{seen:?}");
    assert_eq!(seen.last(), Some(&1), "{seen:?}");
    // Written by the wake, not by teardown: several looks before the end saw it.
    assert!(
        seen.iter().filter(|rows| **rows == 1).count() >= 3,
        "{seen:?}"
    );
    assert_eq!(batch_rows(&path), [1]);
}

/// Without per-tick flush, and a batch that never fills, nothing reaches the
/// file until teardown writes it as one batch.
#[test]
fn sink_without_per_tick_flush_writes_at_teardown() {
    let path = tmp("teardown.arrows");
    let options = ArrowWriteOptions {
        flush_every_tick: false,
        batch_size: 1_000,
        ..Default::default()
    };
    let seen = probe_while_writing(&path, options, 5);
    assert_eq!(seen, [0; 5]);

    let (_, batches) = read_batches(&path);
    assert_eq!(
        batches.iter().map(|b| b.num_rows()).collect::<Vec<_>>(),
        [5]
    );
}

/// A run aborted by a downstream error still leaves a readable file holding the
/// rows written before the abort. Without per-tick flush those rows are still
/// pending when the run aborts, so finding them on disk proves the `finally`
/// ran at teardown and wrote them.
#[test]
fn aborted_run_leaves_a_readable_file() {
    let per_tick = per_tick();
    let at_teardown = ArrowWriteOptions {
        flush_every_tick: false,
        ..Default::default()
    };
    for options in [per_tick, at_teardown] {
        let path = tmp("aborted.arrows");
        let g = GraphBuilder::new();
        let ticks = g.ticker(Duration::from_nanos(10)).count();
        let _sink = ticks
            .map(|&n| q(n, n as f64, n as i64))
            .arrow_write_with_options(&path, options.clone())
            .unwrap();
        let _boom = ticks.for_each(|n| {
            if *n == 3 {
                anyhow::bail!("downstream failure on tick 3");
            }
            Ok(())
        });
        let err = g
            .build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(10))
            .expect_err("the probe fails on tick 3");
        assert!(format!("{err:#}").contains("downstream failure on tick 3"));

        let rows = read_stamped(&path);
        // Ticks 1 and 2 certainly; tick 3 too if the sink ran before the
        // failing node in that cycle. Nothing after the abort.
        assert!(rows.len() == 2 || rows.len() == 3, "{options:?}: {rows:?}");
        for (i, row) in rows.iter().enumerate() {
            let n = i as u64 + 1;
            let expected = Stamped {
                time: (n as i64 - 1) * 10,
                ts: n,
                px: n as f64,
                qty: n as i64,
            };
            assert_eq!(*row, expected, "{options:?}");
        }
    }
}

/// The sink under `RunMode::RealTime`: the time column is live engine time.
#[test]
fn realtime_write() {
    let path = tmp("realtime.arrows");
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_millis(1))
        .count()
        .map(|&n| q(n, n as f64, n as i64))
        .arrow_write(&path)
        .unwrap();
    g.build().run(RunMode::RealTime, RunFor::Cycles(5)).unwrap();

    let rows = read_stamped(&path);
    assert_eq!(
        rows.iter().map(|r| r.ts).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    assert!(rows.iter().all(|r| r.time > 0), "{rows:?}");
    assert!(rows.windows(2).all(|w| w[0].time <= w[1].time), "{rows:?}");
}

// ---------------------------------------------------------------------------
// Hive partitioning
// ---------------------------------------------------------------------------

const HOUR: u64 = 3_600 * 1_000_000_000;
const DAY: u64 = 24 * HOUR;
/// 2026-10-02T00:00:00Z.
const OCT_2: u64 = 1_790_899_200_000_000_000;

/// Rows across three UTC days, one same-time pair among them.
fn three_days() -> Vec<Quote> {
    vec![
        q(OCT_2 + 9 * HOUR, 1.0, 1),
        q(OCT_2 + 23 * HOUR, 2.0, 2),
        q(OCT_2 + DAY + HOUR, 3.0, 3),
        q(OCT_2 + DAY + HOUR, 3.5, 4),
        q(OCT_2 + 2 * DAY, 4.0, 5),
        q(OCT_2 + 2 * DAY + 5 * HOUR, 5.0, 6),
    ]
}

/// Replay `rows` from a fixture into a partitioned sink under a fresh root.
fn write_partitioned(
    rows: &[Quote],
    partition: TimePartition,
    options: ArrowWriteOptions,
) -> PathBuf {
    let input = tmp("part_in.arrows");
    write_fixture(&input, rows, 2);
    let root = tmp("part_root");
    let g = GraphBuilder::new();
    let _sink = arrow_read(&g, &input, quote_time)
        .unwrap()
        .arrow_write_partitioned_with_options(&root, partition, options)
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();
    root
}

#[test]
fn partitioned_by_day_round_trips_through_the_root() {
    let rows = three_days();
    let root = write_partitioned(&rows, TimePartition::Day, ArrowWriteOptions::default());

    assert_eq!(
        tree(&root),
        [
            "year=2026/month=10/day=02/data.arrows",
            "year=2026/month=10/day=03/data.arrows",
            "year=2026/month=10/day=04/data.arrows",
        ]
    );
    let day = |d: &str| -> Vec<Quote> {
        read_stamped(&root.join(format!("year=2026/month=10/day={d}/data.arrows")))
            .into_iter()
            .map(|s| q(s.ts, s.px, s.qty))
            .collect()
    };
    assert_eq!(day("02"), rows[0..2]);
    assert_eq!(day("03"), rows[2..4]);
    assert_eq!(day("04"), rows[4..6]);

    let input = tmp("part_direct.arrows");
    write_fixture(&input, &rows, 16);
    let original = replay(&input, ArrowReadOptions::default());
    assert_eq!(original.len(), 5);
    assert_eq!(replay(&root, ArrowReadOptions::default()), original);
}

#[test]
fn partitioned_by_hour_and_year() {
    let rows = three_days();
    let hour = write_partitioned(&rows, TimePartition::Hour, ArrowWriteOptions::default());
    assert_eq!(
        tree(&hour),
        [
            "year=2026/month=10/day=02/hour=09/data.arrows",
            "year=2026/month=10/day=02/hour=23/data.arrows",
            "year=2026/month=10/day=03/hour=01/data.arrows",
            "year=2026/month=10/day=04/hour=00/data.arrows",
            "year=2026/month=10/day=04/hour=05/data.arrows",
        ]
    );
    let year = write_partitioned(&rows, TimePartition::Year, ArrowWriteOptions::default());
    assert_eq!(tree(&year), ["year=2026/data.arrows"]);
    assert_eq!(
        read_stamped(&year.join("year=2026/data.arrows")).len(),
        rows.len()
    );
}

#[test]
fn partitioned_file_name_override() {
    let options = ArrowWriteOptions {
        file_name: "capture.arrows".into(),
        ..Default::default()
    };
    let root = write_partitioned(&three_days(), TimePartition::Month, options);
    assert_eq!(tree(&root), ["year=2026/month=10/capture.arrows"]);
}

#[test]
fn partitioned_root_is_created_at_wiring() {
    let root = tmp("part_wiring").join("a").join("b");
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_nanos(1))
        .count()
        .map(|&n| q(n, 0.0, 0))
        .arrow_write_partitioned(&root, TimePartition::Day)
        .unwrap();
    assert!(root.is_dir());
    assert!(tree(&root).is_empty(), "no partition before the first row");
}

/// Two runs into one root under different file names leave two files in each
/// partition, their rows interleaved in time. A root read merges them rather
/// than replaying one file after the other (which would go back in time).
#[test]
fn files_sharing_a_partition_merge_by_time() {
    // Alternating rows go to each run, so within a day `a`'s second row is
    // later than `b`'s first. The same-time pair on the 3rd splits across runs.
    let rows = vec![
        q(OCT_2 + HOUR, 1.0, 1),
        q(OCT_2 + 2 * HOUR, 2.0, 2),
        q(OCT_2 + 3 * HOUR, 3.0, 3),
        q(OCT_2 + 4 * HOUR, 4.0, 4),
        q(OCT_2 + DAY, 5.0, 5),
        q(OCT_2 + DAY, 5.5, 6),
        q(OCT_2 + 2 * DAY, 6.0, 7),
        q(OCT_2 + 2 * DAY + HOUR, 7.0, 8),
    ];
    let root = tmp("part_shared");
    for (name, parity) in [("a.arrows", 0), ("b.arrows", 1)] {
        let mine: Vec<Quote> = rows
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 2 == parity)
            .map(|(_, r)| r.clone())
            .collect();
        let input = tmp("part_shared_in.arrows");
        write_fixture(&input, &mine, 1);
        let g = GraphBuilder::new();
        let options = ArrowWriteOptions {
            file_name: name.into(),
            ..Default::default()
        };
        let _sink = arrow_read(&g, &input, quote_time)
            .unwrap()
            .arrow_write_partitioned_with_options(&root, TimePartition::Day, options)
            .unwrap();
        g.build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
            .unwrap();
    }
    assert_eq!(
        tree(&root),
        [
            "year=2026/month=10/day=02/a.arrows",
            "year=2026/month=10/day=02/b.arrows",
            "year=2026/month=10/day=03/a.arrows",
            "year=2026/month=10/day=03/b.arrows",
            "year=2026/month=10/day=04/a.arrows",
            "year=2026/month=10/day=04/b.arrows",
        ]
    );

    let input = tmp("part_shared_direct.arrows");
    write_fixture(&input, &rows, 16);
    let original = replay(&input, ArrowReadOptions::default());
    assert_eq!(replay(&root, ArrowReadOptions::default()), original);
}

/// `Quote` whose `qty` is skipped when negative: tracing sees a required
/// column, so such a record fails to serialize part-way — after `ts`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Flaky {
    ts: u64,
    #[serde(skip_serializing_if = "is_negative")]
    qty: i64,
}

fn is_negative(qty: &i64) -> bool {
    *qty < 0
}

#[derive(Debug, PartialEq, Deserialize)]
struct StampedFlaky {
    time: i64,
    ts: u64,
    qty: i64,
}

/// A record that fails to serialize aborts the run with context, and the rows
/// pushed before it — earlier ticks still pending, and earlier rows of its own
/// burst — are still written at teardown.
#[test]
fn unserializable_record_keeps_earlier_rows() {
    let per_tick = per_tick();
    let at_teardown = ArrowWriteOptions {
        flush_every_tick: false,
        ..Default::default()
    };
    for options in [per_tick, at_teardown] {
        let path = tmp("flaky.arrows");
        let g = GraphBuilder::new();
        let _sink = g
            .ticker(Duration::from_nanos(10))
            .count()
            .map(|&n| {
                let qty = if n == 3 { -1 } else { n as i64 };
                vec![Flaky { ts: n, qty: 0 }, Flaky { ts: n, qty }]
                    .into_iter()
                    .collect::<Burst<Flaky>>()
            })
            .arrow_write_with_options(&path, options.clone())
            .unwrap();
        let err = g
            .build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(10))
            .expect_err("tick 3's second record cannot serialize");
        let msg = format!("{err:#}");
        assert!(msg.contains("failed to serialize record"), "{msg}");

        let (_, batches) = read_batches(&path);
        let rows: Vec<StampedFlaky> = batches
            .iter()
            .flat_map(|b| serde_arrow::from_record_batch::<Vec<StampedFlaky>>(b).unwrap())
            .collect();
        let row = |n: u64, qty: i64| StampedFlaky {
            time: (n as i64 - 1) * 10,
            ts: n,
            qty,
        };
        assert_eq!(
            rows,
            [row(1, 0), row(1, 1), row(2, 0), row(2, 2), row(3, 0)],
            "{options:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Compression, and files cut short
// ---------------------------------------------------------------------------

/// A line of a captured text feed: the same keys every time, a few values that
/// move — what a compressor sees in practice.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Line {
    text: String,
}

fn line(n: u64) -> Line {
    Line {
        text: format!(
            r#"{{"channel":"readings","sensor":"unit-{:02}","sequence":{n},"value":{}.{:02},"status":"nominal"}}"#,
            n * 7 % 12,
            100 + n * 31 % 17,
            n * 53 % 100,
        ),
    }
}

/// Write `n` one-row ticks of [`line`]s, the first at graph time zero.
fn write_lines(path: &Path, n: u32, options: ArrowWriteOptions) {
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_nanos(10))
        .count()
        .map(|&n| line(n))
        .arrow_write_with_options(path, options)
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(n))
        .unwrap();
}

#[derive(Debug, Clone, Default, Deserialize)]
struct StampedLine {
    time: i64,
    text: String,
}

/// Every line read back through `arrow_read`, with its tick time.
fn replay_lines(path: &Path) -> Vec<(NanoTime, Line)> {
    let g = GraphBuilder::new();
    let acc = arrow_read(&g, path, |l: &StampedLine| NanoTime::new(l.time as u64))
        .unwrap()
        .with_time()
        .accumulate();
    let mut r = g.build();
    r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();
    r.value(&acc)
        .into_iter()
        .flat_map(|(t, burst)| {
            burst
                .into_iter()
                .map(move |l| (t, Line { text: l.text }))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn expected_lines(n: usize) -> Vec<(NanoTime, Line)> {
    (0..n as u64)
        .map(|i| (NanoTime::new(i * 10), line(i + 1)))
        .collect()
}

/// Cut a file at **every** byte past its schema message, as a kill part-way
/// through a write does, and read each prefix back: the batches that are whole
/// come through, the partial one is dropped, and no cut fails the replay.
fn every_truncation_reads_back(compression: ArrowCompression) {
    const TICKS: usize = 3;
    let path = tmp("whole.arrows");
    // The length after the schema message, then after each batch: re-encode
    // the same rows and note where every message ends.
    let mut ends = Vec::new();
    for n in 0..=TICKS {
        let path = tmp("prefix.arrows");
        let options = ArrowWriteOptions {
            compression,
            ..per_tick()
        };
        if n == 0 {
            // A graph that never ticks: the schema message and the marker.
            let g = GraphBuilder::new();
            let _sink = g
                .ticker(Duration::from_nanos(10))
                .count()
                .map(|&n| line(n))
                .arrow_write_with_options(&path, options)
                .unwrap();
            drop(g.build());
            ends.push(std::fs::metadata(&path).unwrap().len() as usize);
        } else {
            write_lines(&path, n as u32, options);
            // Less the eight bytes of end-of-stream marker.
            ends.push(std::fs::metadata(&path).unwrap().len() as usize - 8);
        }
    }
    let options = ArrowWriteOptions {
        compression,
        ..per_tick()
    };
    write_lines(&path, TICKS as u32, options);
    let whole = std::fs::read(&path).unwrap();
    assert_eq!(whole.len(), ends[TICKS] + 8);

    let mut raw_reader_failures = 0;
    for cut in ends[0]..=whole.len() {
        let path = tmp("cut.arrows");
        std::fs::write(&path, &whole[..cut]).unwrap();
        let complete = ends[1..].iter().filter(|&&end| end <= cut).count();
        assert_eq!(
            replay_lines(&path),
            expected_lines(complete),
            "cut at byte {cut} of {}",
            whole.len()
        );
        let raw = StreamReader::try_new(File::open(&path).unwrap(), None).unwrap();
        raw_reader_failures += usize::from(raw.into_iter().any(|b| b.is_err()));
        std::fs::remove_file(&path).unwrap();
    }
    // Why the adapter has to do this itself: the plain reader refuses most of
    // these files.
    assert!(raw_reader_failures > whole.len() / 2);
}

#[test]
fn a_file_cut_at_any_byte_reads_back_to_its_last_whole_batch() {
    every_truncation_reads_back(ArrowCompression::Uncompressed);
}

/// Damage inside a file is not a short file: the rows after it exist, so the
/// replay fails rather than ending early.
#[test]
fn a_corrupt_batch_with_bytes_after_it_is_still_an_error() {
    let path = tmp("corrupt.arrows");
    write_lines(&path, 3, per_tick());
    let mut bytes = std::fs::read(&path).unwrap();
    // The second message's flatbuffer, found from its text payload backwards:
    // break the root offset right after a continuation marker and length.
    let markers: Vec<usize> = bytes
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == [0xff; 4])
        .map(|(i, _)| i)
        .collect();
    let second_batch = markers[2];
    bytes[second_batch + 8..second_batch + 12].copy_from_slice(&[0x7f; 4]);
    std::fs::write(&path, &bytes).unwrap();

    let g = GraphBuilder::new();
    let _rows = arrow_read(&g, &path, |l: &StampedLine| NanoTime::new(l.time as u64)).unwrap();
    let err = g
        .build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .expect_err("the second batch does not parse");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("arrow_read: failed to decode a record batch from"),
        "{msg}"
    );
}

/// Where each message of a stream file starts: a continuation marker on an
/// 8-byte boundary. The first is the schema, the rest are batches and, last,
/// the end-of-stream marker.
fn message_starts(bytes: &[u8]) -> Vec<usize> {
    (0..bytes.len().saturating_sub(7))
        .step_by(8)
        .filter(|&i| bytes[i..i + 4] == [0xff; 4])
        .collect()
}

fn run_error(path: &Path) -> String {
    let g = GraphBuilder::new();
    let _rows = arrow_read(&g, path, |l: &StampedLine| NanoTime::new(l.time as u64)).unwrap();
    let err = g
        .build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .expect_err("a damaged file does not replay");
    format!("{err:#}")
}

/// A damaged length makes a batch claim bytes the file does not have, which is
/// also what a killed writer leaves. The batches after it are what tell them
/// apart: they are there, so nothing was cut short and the replay fails rather
/// than ending at the damage with the rest dropped.
#[test]
fn a_damaged_length_with_batches_after_it_is_an_error_not_a_short_file() {
    for (name, offset) in [("metadata", 6), ("body", 0)] {
        let path = tmp("damaged_length.arrows");
        write_lines(&path, 5, per_tick());
        let mut bytes = std::fs::read(&path).unwrap();
        let second_batch = message_starts(&bytes)[2];
        if name == "metadata" {
            // The message's own length: 4 bytes after the marker.
            bytes[second_batch + offset] |= 0x40;
        } else {
            // The body length inside the flatbuffer: found as the batch's real
            // body length, and doubled.
            let third_batch = message_starts(&bytes)[3];
            let meta = u32::from_le_bytes(
                bytes[second_batch + 4..second_batch + 8]
                    .try_into()
                    .unwrap(),
            );
            let body = (third_batch - second_batch - 8 - meta as usize) as u64;
            let at = (second_batch + 8..third_batch - 8)
                .find(|&i| bytes[i..i + 8] == body.to_le_bytes())
                .expect("the body length is in the message");
            bytes[at..at + 8].copy_from_slice(&(body * 1000).to_le_bytes());
        }
        std::fs::write(&path, &bytes).unwrap();
        let msg = run_error(&path);
        // A body length is under the head's checksum, which is looked at before
        // any of the body is read.
        let expect = match name {
            "metadata" => "claims more bytes than the file has",
            _ => "does not match its checksum",
        };
        assert!(msg.contains(expect), "{name}: {msg}");
    }
}

/// A tail overwritten with zeros reads as an end-of-stream marker with the file
/// carrying on after it. The rows that were there are gone, and the replay says
/// so.
#[test]
fn a_zeroed_tail_is_an_error_not_an_early_end() {
    let path = tmp("zeroed_tail.arrows");
    write_lines(&path, 5, per_tick());
    let mut bytes = std::fs::read(&path).unwrap();
    let fourth_batch = message_starts(&bytes)[4];
    bytes[fourth_batch..].fill(0);
    std::fs::write(&path, &bytes).unwrap();
    let msg = run_error(&path);
    assert!(msg.contains("bytes after it"), "{msg}");
}

#[cfg(feature = "arrow-zstd")]
mod compressed {
    use super::*;

    #[test]
    fn a_compressed_file_cut_at_any_byte_reads_back_to_its_last_whole_batch() {
        every_truncation_reads_back(ArrowCompression::Zstd);
    }

    /// The reader takes no option, the rows are the same, and a batch of many
    /// repetitive rows shrinks several-fold. One batch per tick does not: the
    /// framing around a one-row batch outweighs the row.
    #[test]
    fn zstd_round_trips_and_shrinks_batched_text() {
        const TICKS: u32 = 2_048;
        let size = |compression, flush_every_tick| {
            let path = tmp("ratio.arrows");
            let options = ArrowWriteOptions {
                compression,
                flush_every_tick,
                ..Default::default()
            };
            write_lines(&path, TICKS, options);
            assert_eq!(replay_lines(&path), expected_lines(TICKS as usize));
            std::fs::metadata(&path).unwrap().len()
        };
        let batched = size(ArrowCompression::Uncompressed, false);
        let batched_zstd = size(ArrowCompression::Zstd, false);
        assert!(batched_zstd * 5 < batched, "{batched_zstd} vs {batched}");

        let per_tick = size(ArrowCompression::Uncompressed, true);
        let per_tick_zstd = size(ArrowCompression::Zstd, true);
        assert!(
            per_tick_zstd * 10 > per_tick * 8,
            "one-row batches now compress well ({per_tick_zstd} vs {per_tick}): \
             the module docs say they do not"
        );
    }
}

// ---------------------------------------------------------------------------
// Restarts
// ---------------------------------------------------------------------------

/// A flush interval too long to come up is "never", not an overflow: nothing is
/// written early, and nothing wraps round into writing every tick.
#[test]
fn a_flush_interval_too_long_to_come_up_never_does() {
    let path = tmp("never.arrows");
    let options = ArrowWriteOptions {
        flush_interval: Some(Duration::MAX),
        ..Default::default()
    };
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_secs(10))
        .count()
        .map(|&n| q(n, n as f64, n as i64))
        .arrow_write_with_options(&path, options)
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::new(1)), RunFor::Cycles(3))
        .unwrap();
    assert_eq!(batch_rows(&path), [3]);
}

/// A sink without `segments` writes one run. Run its graph again and the rows
/// have nowhere to go; that is an error, not a run that returns `Ok` having
/// written nothing.
#[test]
fn a_second_run_of_an_unsegmented_sink_is_an_error_not_lost_rows() {
    let path = tmp("second_run.arrows");
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_nanos(1))
        .count()
        .map(|&n| q(n, n as f64, n as i64))
        .arrow_write(&path)
        .unwrap();
    let mut runner = g.build();
    runner
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(3))
        .unwrap();
    let again = runner.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(3));
    let message = format!("{:#}", again.unwrap_err());
    assert!(message.contains("3 rows not written"), "{message}");
    // Reported once: the lost rows do not ride into the next run's count.
    let third = runner.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(2));
    let message = format!("{:#}", third.unwrap_err());
    assert!(message.contains("2 rows not written"), "{message}");
    assert_eq!(batch_rows(&path), [3]);
}

/// An interval that never comes up schedules no wake-up, so a real-time run
/// with nothing else to do ends, and teardown writes the rows.
#[test]
fn a_flush_interval_of_never_does_not_hold_a_realtime_run_open() {
    let path = tmp("never_realtime.arrows");
    let options = ArrowWriteOptions {
        flush_interval: Some(Duration::MAX),
        ..Default::default()
    };
    let (done, finished) = std::sync::mpsc::channel();
    let run_path = path.clone();
    std::thread::spawn(move || {
        let g = GraphBuilder::new();
        let _sink = g
            .constant(q(1, 1.0, 1))
            .arrow_write_with_options(&run_path, options)
            .unwrap();
        let ran = g.build().run(RunMode::RealTime, RunFor::Forever);
        done.send(ran.map_err(|e| format!("{e:#}"))).ok();
    });
    let ran = finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the run ends by itself");
    assert_eq!(ran, Ok(()));
    assert_eq!(batch_rows(&path), [1]);
}

/// Segments under the default, batched, writes: rows pending when the sink
/// moves to the next partition go into the file they belong to, each file is
/// closed whole, and its last row is the last one in it.
#[test]
fn batched_segments_put_pending_rows_in_their_own_partition() {
    const HOUR: u64 = 3_600_000_000_000;
    const MS: u64 = 1_000_000;
    let base = (OCT_2 / HOUR + 1) * HOUR;
    let times = [
        base - 3 * MS,
        base - 2 * MS,
        base - MS,
        base,
        base + MS,
        base + HOUR + 5,
    ];
    let rows: Vec<Quote> = times.iter().map(|&t| q(t, 1.0, 1)).collect();
    let root = tmp("batched_segments");
    let options = ArrowWriteOptions {
        segments: true,
        ..Default::default()
    };
    record(&rows, |s| {
        s.arrow_write_partitioned_with_options(&root, TimePartition::Hour, options.clone())
    })
    .unwrap();

    let segments = arrow_segments(&root).unwrap();
    let want: [&[u64]; 3] = [&times[..3], &times[3..5], &times[5..]];
    assert_eq!(segments.len(), want.len());
    for (segment, want) in segments.iter().zip(want) {
        assert_eq!(batch_rows(&segment.path), [want.len()]);
        assert_eq!(
            segment.last_row,
            want.last().map(|&t| NanoTime::new(t)),
            "{segment:?}"
        );
        assert!(segment.closed.is_some(), "{segment:?}");
    }
    assert_eq!(replay(&root, ArrowReadOptions::default()), ticks_of(&rows));
}

fn segmented() -> ArrowWriteOptions {
    ArrowWriteOptions {
        segments: true,
        ..per_tick()
    }
}

/// One run of a recorder: `rows`, each at its own `ts`, into `sink`. The run
/// starts at the first row.
fn record(
    rows: &[Quote],
    sink: impl Fn(&Stream<Burst<Quote>>) -> anyhow::Result<Stream<()>>,
) -> anyhow::Result<()> {
    let g = GraphBuilder::new();
    let rows: Vec<_> = rows.iter().map(|r| (r.clone(), quote_time(r))).collect();
    let start = rows[0].1;
    let _sink = sink(&g.replay(rows))?;
    g.build()
        .run(RunMode::HistoricalFrom(start), RunFor::Forever)
}

fn ticks_of(rows: &[Quote]) -> Ticks {
    rows.iter()
        .map(|r| (quote_time(r), vec![r.clone()]))
        .collect()
}

/// What the default does to a restarted capture, pinned because it is the
/// reason `segments` exists: the second run destroys the first's rows — all of
/// them for a single file, and those of the partition it restarts in.
#[test]
fn a_restart_truncates_by_default() {
    let (before, after) = (q(OCT_2, 1.0, 1), q(OCT_2 + 60, 2.0, 2));

    let path = tmp("truncated.arrows");
    for row in [&before, &after] {
        record(std::slice::from_ref(row), |s| s.arrow_write(&path)).unwrap();
    }
    assert_eq!(
        replay(&path, ArrowReadOptions::default()),
        ticks_of(std::slice::from_ref(&after))
    );

    let root = tmp("truncated_root");
    for row in [&before, &after] {
        record(std::slice::from_ref(row), |s| {
            s.arrow_write_partitioned(&root, TimePartition::Hour)
        })
        .unwrap();
    }
    assert_eq!(
        replay(&root, ArrowReadOptions::default()),
        ticks_of(&[after])
    );
}

#[test]
fn a_segmented_file_survives_restarts() {
    let dir = tmp("segments");
    let rows = [
        q(100, 1.0, 1),
        q(200, 2.0, 2),
        q(300, 3.0, 3),
        q(400, 4.0, 4),
    ];
    for run in [&rows[..2], &rows[2..3], &rows[3..]] {
        record(run, |s| {
            s.arrow_write_with_options(dir.join("feed.arrows"), segmented())
        })
        .unwrap();
    }
    let files = arrows_in(&dir);
    assert_eq!(
        files,
        [
            "feed.000001.arrows",
            "feed.000002.arrows",
            "feed.000003.arrows"
        ]
    );
    assert_eq!(replay(&dir, ArrowReadOptions::default()), ticks_of(&rows));
}

/// `tree`, less anything that is not a capture file.
fn arrows_in(root: &Path) -> Vec<String> {
    let mut files = tree(root);
    files.retain(|f| f.ends_with(".arrows"));
    files
}

/// Each partition numbers its own segments: the hour the restart falls in gets
/// a second file, the hours either side one each.
#[test]
fn a_segmented_partitioned_capture_survives_a_restart() {
    let root = tmp("segments_root");
    let rows = [
        q(OCT_2, 1.0, 1),
        q(OCT_2 + HOUR, 2.0, 2),
        q(OCT_2 + HOUR + 60, 3.0, 3),
        q(OCT_2 + 2 * HOUR, 4.0, 4),
    ];
    for run in [&rows[..2], &rows[2..]] {
        record(run, |s| {
            s.arrow_write_partitioned_with_options(&root, TimePartition::Hour, segmented())
        })
        .unwrap();
    }
    assert_eq!(
        arrows_in(&root),
        [
            "year=2026/month=10/day=02/hour=00/data.000001.arrows",
            "year=2026/month=10/day=02/hour=01/data.000001.arrows",
            "year=2026/month=10/day=02/hour=01/data.000002.arrows",
            "year=2026/month=10/day=02/hour=02/data.000001.arrows",
        ]
    );
    assert_eq!(replay(&root, ArrowReadOptions::default()), ticks_of(&rows));
}

/// Segments belong to runs: building a graph creates none, and running one
/// graph twice creates two.
#[test]
fn a_segment_is_created_per_run_not_per_graph() {
    let dir = tmp("per_run");
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_nanos(10))
        .count()
        .map(|&n| q(n, 0.0, 0))
        .arrow_write_with_options(dir.join("feed.arrows"), segmented())
        .unwrap();
    let mut runner = g.build();
    assert!(tree(&dir).is_empty());
    for start in [0, 1_000] {
        runner
            .run(
                RunMode::HistoricalFrom(NanoTime::new(start)),
                RunFor::Cycles(2),
            )
            .unwrap();
    }
    let times = |file: &str| -> Vec<i64> {
        read_stamped(&dir.join(file))
            .iter()
            .map(|r| r.time)
            .collect()
    };
    assert_eq!(times("feed.000001.arrows"), [0, 10]);
    assert_eq!(times("feed.000002.arrows"), [1_000, 1_010]);
}

/// Recorders racing for one path take distinct names, and no row of any of
/// them is lost or mixed into another's file.
#[test]
fn concurrent_recorders_never_share_a_segment() {
    const RECORDERS: i64 = 8;
    const ROWS: u64 = 50;
    let dir = tmp("concurrent");
    let start = std::sync::Barrier::new(RECORDERS as usize);
    std::thread::scope(|scope| {
        for id in 0..RECORDERS {
            let (dir, start) = (&dir, &start);
            scope.spawn(move || {
                let rows: Vec<Quote> = (1..=ROWS).map(|t| q(t, 0.0, id)).collect();
                start.wait();
                record(&rows, |s| {
                    s.arrow_write_with_options(dir.join("feed.arrows"), segmented())
                })
                .unwrap();
            });
        }
    });
    let files = arrows_in(&dir);
    assert_eq!(files.len(), RECORDERS as usize);
    let mut seen: Vec<i64> = files
        .iter()
        .map(|file| {
            let rows = read_stamped(&dir.join(file));
            let id = rows[0].qty;
            let expected: Vec<(u64, i64)> = (1..=ROWS).map(|t| (t, id)).collect();
            assert_eq!(
                rows.iter().map(|r| (r.ts, r.qty)).collect::<Vec<_>>(),
                expected,
                "{file}"
            );
            id
        })
        .collect();
    seen.sort_unstable();
    assert_eq!(seen, (0..RECORDERS).collect::<Vec<_>>());
}

/// A writer killed before its schema message was out leaves a file no reader
/// can open. In a directory it is skipped, so one unlucky start does not take
/// the rest of the capture with it; named directly, it is an error.
#[test]
fn a_file_cut_inside_its_header_is_skipped_in_a_directory() {
    let dir = tmp("headerless");
    let row = q(100, 1.0, 1);
    record(std::slice::from_ref(&row), |s| {
        s.arrow_write_with_options(dir.join("feed.arrows"), segmented())
    })
    .unwrap();
    let whole = std::fs::read(dir.join("feed.000001.arrows")).unwrap();
    let cut = dir.join("feed.000002.arrows");
    for len in [0, 2, 4, 6, 8, 100] {
        std::fs::write(&cut, &whole[..len]).unwrap();
        assert_eq!(
            replay(&dir, ArrowReadOptions::default()),
            ticks_of(std::slice::from_ref(&row)),
            "cut at {len}"
        );
        let err = wiring_error(
            arrow_read(&GraphBuilder::new(), &cut, quote_time),
            "no schema message",
        );
        assert!(err.contains("failed to read the Arrow IPC stream header"));
    }
    // Something else entirely, under this extension, is not a short capture.
    std::fs::write(&cut, "time,px\n1,2.0\n").unwrap();
    let err = wiring_error(
        arrow_read(&GraphBuilder::new(), &dir, quote_time),
        "not an IPC stream",
    );
    assert!(err.contains("failed to read the Arrow IPC stream header"));
}

// ---------------------------------------------------------------------------
// Captures: when the recorder was running
// ---------------------------------------------------------------------------

type CaptureTicks<T> = Vec<(NanoTime, Vec<CaptureItem<T>>)>;

fn replay_capture<T>(path: &Path) -> CaptureTicks<T>
where
    T: Clone + Default + Send + for<'de> Deserialize<'de> + 'static,
{
    let g = GraphBuilder::new();
    let acc = arrow_read_capture::<T>(&g, path, ArrowReadOptions::default())
        .unwrap()
        .with_time()
        .accumulate();
    let mut r = g.build();
    r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();
    r.value(&acc)
        .into_iter()
        .map(|(t, burst)| (t, burst.into_iter().collect()))
        .collect()
}

/// A recorder that runs from `start` to `end` whether or not anything ticks at
/// either, capturing `rows` in between.
fn record_between(root: &Path, start: u64, rows: &[Quote], end: u64) {
    let g = GraphBuilder::new();
    let rows: Vec<_> = rows.iter().map(|r| (r.clone(), quote_time(r))).collect();
    let _sink = g
        .replay(rows)
        .arrow_write_partitioned_with_options(root, TimePartition::Hour, segmented())
        .unwrap();
    // Keeps the run going to its end.
    let _clock = g.replay(vec![((), NanoTime::new(end))]);
    g.build()
        .run(
            RunMode::HistoricalFrom(NanoTime::new(start)),
            RunFor::Forever,
        )
        .unwrap();
}

/// Undo a clean close, as a kill would have: no marker, no end-of-stream.
fn kill(segment: &Path) {
    let name = segment.file_name().unwrap().to_string_lossy();
    std::fs::remove_file(segment.with_file_name(format!("_{name}.closed"))).unwrap();
    let bytes = std::fs::read(segment).unwrap();
    std::fs::write(segment, &bytes[..bytes.len() - 8]).unwrap();
}

/// The point of it all: three silences, told apart. One recorder is quiet over
/// a partition boundary and then stops; the next is killed; the third stops
/// having seen nothing.
#[test]
fn a_capture_replay_tells_a_quiet_feed_from_an_absent_recorder() {
    use CaptureItem::{Row, Started, Stopped};
    let root = tmp("capture");
    let rows = [
        q(OCT_2 + 10, 1.0, 1),
        q(OCT_2 + HOUR + 10, 2.0, 2),
        q(OCT_2 + HOUR + 200, 3.0, 3),
    ];
    record_between(&root, OCT_2, &rows[..2], OCT_2 + HOUR + 50);
    record_between(&root, OCT_2 + HOUR + 100, &rows[2..], OCT_2 + HOUR + 250);
    record_between(&root, OCT_2 + HOUR + 300, &[], OCT_2 + HOUR + 400);
    let hour_1 = root.join("year=2026/month=10/day=02/hour=01");
    kill(&hour_1.join("data.000002.arrows"));

    let listed: Vec<_> = arrow_segments(&root)
        .unwrap()
        .into_iter()
        .map(|s| {
            let ns = |t: NanoTime| u64::from(t) - OCT_2;
            let path = s.path.strip_prefix(&root).unwrap().to_path_buf();
            (path, ns(s.start), s.last_row.map(ns), s.closed.map(ns))
        })
        .collect();
    let day = Path::new("year=2026/month=10/day=02");
    assert_eq!(
        listed,
        [
            // Closed by the first row of the next hour, where the next starts.
            (
                day.join("hour=00/data.000001.arrows"),
                0,
                Some(10),
                Some(HOUR + 10)
            ),
            (
                day.join("hour=01/data.000001.arrows"),
                HOUR + 10,
                Some(HOUR + 10),
                Some(HOUR + 50)
            ),
            (
                day.join("hour=01/data.000002.arrows"),
                HOUR + 100,
                Some(HOUR + 200),
                None
            ),
            (
                day.join("hour=01/data.000003.arrows"),
                HOUR + 300,
                None,
                Some(HOUR + 400)
            ),
        ]
    );

    let at = |ns: u64| NanoTime::new(OCT_2 + ns);
    let row = |i: usize| Row(rows[i].clone());
    assert_eq!(
        replay_capture::<Quote>(&root),
        [
            (at(0), vec![Started]),
            (at(10), vec![row(0)]),
            // An hour of silence, and a new file, with the recorder there.
            (at(HOUR + 10), vec![row(1)]),
            (at(HOUR + 50), vec![Stopped { clean: true }]),
            (at(HOUR + 100), vec![Started]),
            // Killed: known to have been there at its last row, and no longer.
            (at(HOUR + 200), vec![row(2), Stopped { clean: false }]),
            (at(HOUR + 300), vec![Started]),
            (at(HOUR + 400), vec![Stopped { clean: true }]),
        ]
    );
    // The same path through the plain reader: the rows, and nothing else.
    assert_eq!(replay(&root, ArrowReadOptions::default()), ticks_of(&rows));
}

/// Two recorders covering for each other: the capture has no gap while either
/// runs, and both deliver their rows.
#[test]
fn overlapping_recorders_leave_no_gap() {
    use CaptureItem::{Row, Started, Stopped};
    let root = tmp("overlap");
    let (a, b) = (q(OCT_2 + 10, 1.0, 1), q(OCT_2 + 30, 2.0, 2));
    record_between(&root, OCT_2, std::slice::from_ref(&a), OCT_2 + 20);
    record_between(&root, OCT_2 + 15, std::slice::from_ref(&b), OCT_2 + 40);
    let at = |ns: u64| NanoTime::new(OCT_2 + ns);
    assert_eq!(
        replay_capture::<Quote>(&root),
        [
            (at(0), vec![Started]),
            (at(10), vec![Row(a)]),
            (at(30), vec![Row(b)]),
            (at(40), vec![Stopped { clean: true }]),
        ]
    );
}

/// A segment that is not the size it was closed at has lost rows that were
/// written, which no kill does. Every reader refuses it, wherever the cut fell,
/// until its marker is taken away; then it is a recording that was cut off.
#[test]
fn a_closed_segment_that_lost_its_tail_is_an_error() {
    let root = tmp("lost_tail");
    let rows = [q(OCT_2 + 10, 1.0, 1), q(OCT_2 + 20, 2.0, 2)];
    record_between(&root, OCT_2, &rows, OCT_2 + 30);
    let segment = arrow_segments(&root).unwrap().remove(0);
    assert_eq!(segment.closed, Some(NanoTime::new(OCT_2 + 30)));

    let bytes = std::fs::read(&segment.path).unwrap();
    let last_batch = message_starts(&bytes)[2];
    // Inside the header, at the end of a batch, inside one, and only the
    // end-of-stream marker gone, which costs no row but is not what was closed.
    for len in [20, last_batch, last_batch + 20, bytes.len() - 8] {
        std::fs::write(&segment.path, &bytes[..len]).unwrap();
        let g = GraphBuilder::new();
        for err in [
            wiring_error(arrow_segments(&root), "listed"),
            wiring_error(
                arrow_read_capture::<Quote>(&g, &root, ArrowReadOptions::default()),
                "replayed",
            ),
            wiring_error(arrow_read(&g, &root, quote_time), "read"),
            wiring_error(arrow_read(&g, &segment.path, quote_time), "read by name"),
        ] {
            assert!(err.contains("when its recorder closed it"), "{len}: {err}");
        }
    }
    let marker = segment.path.with_file_name("_data.000001.arrows.closed");
    std::fs::remove_file(marker).unwrap();
    std::fs::write(&segment.path, &bytes[..last_batch + 20]).unwrap();
    let segment = arrow_segments(&root).unwrap().remove(0);
    assert_eq!(segment.closed, None);
    assert_eq!(segment.last_row, Some(NanoTime::new(OCT_2 + 10)));
    assert_eq!(
        replay(&root, ArrowReadOptions::default()),
        ticks_of(&rows[..1])
    );
}

/// A closed segment is a whole file, so nothing in it is excused as a killed
/// writer. Damage to its last batch's length would read as a batch cut short in
/// a file nothing vouched for; here the marker vouches, and the replay fails
/// rather than drop the row and report a clean stop.
#[test]
fn damage_in_a_closed_segment_is_an_error_not_a_clean_stop() {
    let root = tmp("damaged_closed");
    let rows = [q(OCT_2 + 10, 1.0, 1), q(OCT_2 + 20, 2.0, 2)];
    record_between(&root, OCT_2, &rows, OCT_2 + 30);
    let segment = arrow_segments(&root).unwrap().remove(0);
    let mut bytes = std::fs::read(&segment.path).unwrap();
    let last_batch = message_starts(&bytes)[2];
    bytes[last_batch + 6] |= 0x40;
    std::fs::write(&segment.path, &bytes).unwrap();
    assert!(arrow_segments(&root).unwrap()[0].closed.is_some());

    let g = GraphBuilder::new();
    let _items = arrow_read_capture::<Quote>(&g, &root, ArrowReadOptions::default()).unwrap();
    let err = g
        .build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .expect_err("the last batch of a closed segment is damaged");
    let msg = format!("{err:#}");
    assert!(msg.contains("closed whole"), "{msg}");
}

/// A run aborted by another node still shut the recorder down in order, so the
/// segment says when; a run the sink itself aborted may be missing rows, so it
/// does not.
#[test]
fn only_a_sink_that_lost_nothing_marks_its_segment_closed() {
    let run = |bad_row: bool| {
        let dir = tmp("aborted_capture");
        let g = GraphBuilder::new();
        let ticks = g.ticker(Duration::from_nanos(10)).count();
        let _sink = ticks
            .map(move |&n| Flaky {
                ts: n,
                qty: if bad_row && n == 3 { -1 } else { 1 },
            })
            .arrow_write_with_options(dir.join("feed.arrows"), segmented())
            .unwrap();
        let _boom = ticks.for_each(move |&n| {
            anyhow::ensure!(bad_row || n < 3, "downstream failure");
            Ok(())
        });
        g.build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(10))
            .expect_err("aborted on tick 3");
        arrow_segments(&dir).unwrap().remove(0).closed
    };
    assert_eq!(run(false), Some(NanoTime::new(20)));
    assert_eq!(run(true), None);
}

#[test]
fn capture_wiring_errors() {
    // Files written without segments say nothing about when they were written.
    let dir = tmp("not_segments");
    std::fs::create_dir_all(&dir).unwrap();
    write_fixture(&dir.join("a.arrows"), &[q(10, 1.0, 1)], 1);
    let g = GraphBuilder::new();
    let options = ArrowReadOptions::default;
    let err = wiring_error(
        arrow_read_capture::<Quote>(&g, &dir, options()),
        "no segment metadata",
    );
    assert!(err.contains("read it with `arrow_read`"), "{err}");

    // Nothing in the directory got as far as a header.
    std::fs::write(dir.join("a.arrows"), "").unwrap();
    let err = wiring_error(
        arrow_read_capture::<Quote>(&g, &dir, options()),
        "no usable segment",
    );
    assert!(err.contains("no readable segment under"), "{err}");

    let no_time = ArrowWriteOptions {
        time_column: None,
        ..segmented()
    };
    let quotes = g
        .ticker(Duration::from_nanos(1))
        .count()
        .map(|&n| q(n, 0.0, 0));
    let err = wiring_error(
        quotes.arrow_write_with_options(dir.join("b.arrows"), no_time),
        "segments are placed in time",
    );
    assert!(err.contains("`segments` needs a time column"), "{err}");
}

/// In real time a recorder that hears nothing was still there until it stopped.
#[test]
fn a_quiet_realtime_recorder_is_covered_to_its_end() {
    let dir = tmp("quiet");
    let g = GraphBuilder::new();
    let quotes = g.ticker(Duration::from_secs(3_600)).count();
    let _sink = quotes
        .map(|&n| q(n, 0.0, 0))
        .arrow_write_with_options(dir.join("feed.arrows"), segmented())
        .unwrap();
    let before = NanoTime::now();
    let ran = Duration::from_millis(50);
    g.build()
        .run(RunMode::RealTime, RunFor::Duration(ran))
        .unwrap();
    let after = NanoTime::now();
    let segment = arrow_segments(&dir).unwrap().remove(0);
    let closed = segment.closed.expect("a clean stop");
    assert!(before <= segment.start && closed <= after, "{segment:?}");
    assert!(closed >= segment.start + ran, "{segment:?}");
}

// ---------------------------------------------------------------------------
// A tap: the rows of the cycle that ends the run
// ---------------------------------------------------------------------------

/// Batched, the default, so what teardown writes is told from what a tick did.
fn segmented_batches() -> ArrowWriteOptions {
    ArrowWriteOptions {
        segments: true,
        ..Default::default()
    }
}

/// Every cycle, one node taps a row and a second taps another and, on tick
/// `fails_on`, returns an error; with `quietly`, it fails before either row of
/// that cycle is tapped. The tap's sink is wired last. Returns the capture's
/// directory, the rows tapped, and the time of the cycle that failed.
fn fail_while_tapping(mode: RunMode, fails_on: u64, quietly: bool) -> (PathBuf, Ticks, NanoTime) {
    let dir = tmp("tapped");
    let g = GraphBuilder::new();
    let tap = ArrowTap::new();
    let pushed: Rc<RefCell<Ticks>> = Rc::default();
    let failed_at = Rc::new(RefCell::new(NanoTime::ZERO));

    let ticks = g.ticker(Duration::from_millis(2)).count();
    let (first, log, at) = (tap.clone(), pushed.clone(), failed_at.clone());
    let one = ticks.with_time().try_map(move |&(time, n)| {
        if n == fails_on {
            *at.borrow_mut() = time;
            anyhow::ensure!(!quietly, "nothing tapped on tick {n}");
        }
        let row = q(u64::from(time), 0.5, n as i64);
        first.push(time, row.clone())?;
        log.borrow_mut().push((time, vec![row]));
        Ok((time, n))
    });
    let (second, log) = (tap.clone(), pushed.clone());
    let _two = one.for_each(move |&(time, n)| {
        let row = q(u64::from(time), 1.5, n as i64);
        second.push(time, row.clone())?;
        log.borrow_mut().last_mut().unwrap().1.push(row);
        anyhow::ensure!(n != fails_on, "tick {n} does not parse");
        Ok(())
    });
    let _sink = tap
        .write(&ticks, dir.join("feed.arrows"), segmented_batches())
        .unwrap();

    let err = g.build().run(mode, RunFor::Cycles(10)).unwrap_err();
    let want = if quietly {
        "nothing tapped"
    } else {
        "does not parse"
    };
    assert!(format!("{err:#}").contains(want), "{err:#}");
    let failed_at = *failed_at.borrow();
    (dir, pushed.take(), failed_at)
}

/// The rows of `ticks`, as `arrow_read_capture` gives them.
fn capture_rows(ticks: CaptureTicks<Quote>) -> Ticks {
    ticks
        .into_iter()
        .map(|(t, items)| {
            (
                t,
                items.iter().filter_map(CaptureItem::row).cloned().collect(),
            )
        })
        .filter(|(_, rows): &(NanoTime, Vec<Quote>)| !rows.is_empty())
        .collect()
}

/// The rows of the cycle that failed are in the capture, last, at their own
/// time, in the segment of the run they belong to, in both run modes. A failure
/// on the first cycle is no different, and nor is one that tapped nothing.
#[test]
fn a_tap_captures_the_cycle_that_ended_the_run() {
    for mode in [RunMode::RealTime, RunMode::HistoricalFrom(NanoTime::ZERO)] {
        for (fails_on, quietly) in [(3, false), (1, false), (3, true), (1, true)] {
            let case = format!("{mode:?} tick {fails_on} quietly {quietly}");
            let (dir, pushed, failed_at) = fail_while_tapping(mode, fails_on, quietly);
            assert_eq!(pushed.len() as u64, fails_on - u64::from(quietly), "{case}");
            if !quietly {
                assert_eq!(pushed.last().unwrap().0, failed_at, "{case}");
            }

            assert_eq!(arrows_in(&dir), ["feed.000001.arrows"], "{case}");
            let segment = arrow_segments(&dir).unwrap().remove(0);
            assert_eq!(segment.last_row, pushed.last().map(|(t, _)| *t), "{case}");
            // Shut down in order, so it says when: not before the failed cycle.
            let closed = segment.closed.expect("the sink lost nothing");
            match mode {
                RunMode::RealTime => assert!(closed >= failed_at, "{case}"),
                RunMode::HistoricalFrom(_) => assert_eq!(closed, failed_at, "{case}"),
            }

            let replayed = replay_capture::<Quote>(&dir);
            assert_eq!(
                (replayed.first().unwrap().0, &replayed.first().unwrap().1[0]),
                (segment.start, &CaptureItem::Started),
                "{case}"
            );
            assert_eq!(
                (
                    replayed.last().unwrap().0,
                    replayed.last().unwrap().1.last()
                ),
                (closed, Some(&CaptureItem::Stopped { clean: true })),
                "{case}"
            );
            assert_eq!(capture_rows(replayed), pushed, "{case}");
        }
    }
}

/// On a run that nothing fails, a tap's sink writes the file a stream's does,
/// byte for byte: the same batches, cut at the same places.
#[test]
fn a_tap_writes_what_a_stream_does() {
    for options in [
        segmented_batches(),
        segmented(),
        per_tick(),
        ArrowWriteOptions {
            batch_size: 3,
            flush_interval: Some(Duration::from_nanos(25)),
            ..Default::default()
        },
    ] {
        let (tapped, streamed) = (tmp("by_tap"), tmp("by_stream"));
        let g = GraphBuilder::new();
        let ticks = g.ticker(Duration::from_nanos(10)).count();
        let tap = ArrowTap::new();
        let pushed = tap.clone();
        let rows = ticks.with_time().try_map(move |&(time, n)| {
            // None, one, two, none, ..
            let rows: Burst<Quote> = (0..n % 3).map(|i| q(n, i as f64, 1)).collect();
            for row in rows.iter() {
                pushed.push(time, row.clone())?;
            }
            Ok(rows)
        });
        let _by_stream = rows
            .arrow_write_partitioned_with_options(&streamed, TimePartition::Hour, options.clone())
            .unwrap();
        let _by_tap = tap
            .write_partitioned(&ticks, &tapped, TimePartition::Hour, options)
            .unwrap();
        g.build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(20))
            .unwrap();
        assert_eq!(tree(&tapped), tree(&streamed));
        for file in tree(&tapped) {
            assert!(
                std::fs::read(tapped.join(&file)).unwrap()
                    == std::fs::read(streamed.join(&file)).unwrap(),
                "{file} differs"
            );
        }
    }
}

/// The failed cycle is the first of a new hour: its rows go in that hour, as
/// they would have had it not failed.
#[test]
fn the_rows_of_a_failed_cycle_go_in_their_own_partition() {
    let root = tmp("tapped_roll");
    let g = GraphBuilder::new();
    let tap = ArrowTap::new();
    let seen = tap.clone();
    let quotes = g.replay([5, HOUR + 5].map(|t| (q(t, 1.0, 1), NanoTime::new(t))));
    let checked = quotes.with_time().try_map(move |(time, burst)| {
        seen.push(*time, burst[0].clone())?;
        anyhow::ensure!(u64::from(*time) < HOUR, "does not parse");
        Ok(())
    });
    tap.write_partitioned(&checked, &root, TimePartition::Hour, segmented_batches())
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap_err();
    let (at, row) = (NanoTime::new, |t| CaptureItem::Row(q(t, 1.0, 1)));
    assert_eq!(
        replay_capture::<Quote>(&root),
        [
            (at(0), vec![CaptureItem::Started]),
            (at(5), vec![row(5)]),
            (
                at(HOUR + 5),
                vec![row(HOUR + 5), CaptureItem::Stopped { clean: true }]
            ),
        ]
    );
    assert_eq!(arrow_segments(&root).unwrap().len(), 2);
}

/// A row pushed when nothing takes it, in a cycle `after` does not tick in, is
/// written late but at its own time.
#[test]
fn a_tapped_row_keeps_its_time_whenever_it_is_taken() {
    let dir = tmp("tapped_late");
    let g = GraphBuilder::new();
    let tap = ArrowTap::new();
    let seen = tap.clone();
    let ticks = g.ticker(Duration::from_nanos(10)).count();
    let _all = ticks
        .with_time()
        .for_each(move |&(time, n)| seen.push(time, q(n, 0.0, 0)));
    let thirds = ticks.filter_value(|n| n % 3 == 0);
    tap.write(&thirds, dir.join("feed.arrows"), segmented_batches())
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5))
        .unwrap();
    let times: Vec<_> = read_stamped(&dir.join("feed.000001.arrows"))
        .iter()
        .map(|r| (r.time, r.ts))
        .collect();
    assert_eq!(times, [(0, 1), (10, 2), (20, 3), (30, 4), (40, 5)]);
}

/// A row that cannot be written at teardown is reported and costs only itself;
/// the segment, which is missing it, is not marked closed.
#[test]
fn a_tapped_row_that_cannot_be_written_is_not_passed_over() {
    let dir = tmp("tapped_flaky");
    let g = GraphBuilder::new();
    let tap = ArrowTap::new();
    let seen = tap.clone();
    let ticks = g.ticker(Duration::from_nanos(10)).count();
    let checked = ticks.with_time().for_each(move |&(time, n)| {
        for qty in [1, if n == 2 { -1 } else { 2 }, 3] {
            seen.push(time, Flaky { ts: n, qty })?;
        }
        anyhow::ensure!(n < 2, "does not parse");
        Ok(())
    });
    tap.write(&checked, dir.join("feed.arrows"), segmented_batches())
        .unwrap();
    let err = g
        .build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5))
        .unwrap_err();
    // What ended the run, not what teardown found.
    assert!(format!("{err:#}").contains("does not parse"), "{err:#}");
    let (_, batches) = read_batches(&dir.join("feed.000001.arrows"));
    let rows: Vec<(i64, i64)> = batches
        .iter()
        .flat_map(|b| serde_arrow::from_record_batch::<Vec<StampedFlaky>>(b).unwrap())
        .map(|r| (r.time, r.qty))
        .collect();
    assert_eq!(rows, [(0, 1), (0, 2), (0, 3), (10, 1), (10, 3)]);
    assert_eq!(arrow_segments(&dir).unwrap()[0].closed, None);
}

#[test]
fn a_tap_misused_says_so() {
    let run = |time: fn(NanoTime) -> NanoTime| {
        let dir = tmp("tapped_misuse");
        let g = GraphBuilder::new();
        let tap = ArrowTap::new();
        let seen = tap.clone();
        let ticks = g.ticker(Duration::from_nanos(10)).count();
        let _tapped = ticks
            .with_time()
            .for_each(move |&(now, n)| seen.push(time(now), q(n, 0.0, 0)));
        tap.write(&ticks, dir.join("feed.arrows"), segmented())
            .unwrap();
        let second = wiring_error(
            tap.write(&ticks, dir.join("feed.arrows"), segmented()),
            "one tap, one sink",
        );
        assert!(second.contains("already has a sink"), "{second}");
        // One whose sink could not be wired has none, and can be given one.
        let retried = ArrowTap::<Quote>::new();
        let clash = ArrowWriteOptions {
            time_column: Some("px".to_owned()),
            ..segmented()
        };
        let failed = retried.write_partitioned(&ticks, &dir, TimePartition::Hour, clash);
        assert!(failed.is_err());
        retried
            .write_partitioned(
                &ticks,
                dir.join("retried"),
                TimePartition::Hour,
                segmented(),
            )
            .unwrap();
        let err = g
            .build()
            .run(
                RunMode::HistoricalFrom(NanoTime::new(100)),
                RunFor::Cycles(3),
            )
            .unwrap_err();
        format!("{err:#}")
    };
    let early = run(|now| NanoTime::new(u64::from(now) - 1));
    assert!(early.contains("outside the run so far"), "{early}");
    let ahead = run(|now| now + 1);
    assert!(ahead.contains("outside the run so far"), "{ahead}");
    let backwards = ArrowTap::new();
    backwards.push(NanoTime::new(2), q(2, 0.0, 0)).unwrap();
    let err = backwards.push(NanoTime::new(1), q(1, 0.0, 0)).unwrap_err();
    assert!(err.to_string().contains("after one at"), "{err}");
}

/// The interval bounds a tapped row as it does a streamed one: in real time the
/// sink wakes itself for a feed that has gone quiet.
#[test]
fn a_quiet_realtime_tap_is_written_when_the_interval_is_up() {
    let path = tmp("quiet_tap.arrows");
    let options = ArrowWriteOptions {
        flush_interval: Some(Duration::from_millis(50)),
        ..Default::default()
    };
    let g = GraphBuilder::new();
    let (rows, sender) = g.channel::<Quote>();
    let tap = ArrowTap::new();
    let pushed = tap.clone();
    let tapped = rows
        .with_time()
        .for_each(move |(time, burst)| pushed.push(*time, burst[0].clone()));
    let _sink = tap.write(&tapped, &path, options).unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let (probe_seen, probe_path) = (seen.clone(), path.clone());
    let _probe = g.ticker(Duration::from_millis(20)).for_each(move |_| {
        probe_seen.borrow_mut().push(rows_now(&probe_path));
        Ok(())
    });
    assert!(sender.send(q(1, 1.0, 1)));
    g.build()
        .run(
            RunMode::RealTime,
            RunFor::Duration(Duration::from_millis(400)),
        )
        .unwrap();
    let seen = seen.take();
    // Before the end, so by the wake and not by teardown.
    assert_eq!(seen.last(), Some(&1), "{seen:?}");
    assert_eq!(batch_rows(&path), [1]);
}

// ---------------------------------------------------------------------------
// A window of a capture
// ---------------------------------------------------------------------------

fn replay_window(
    path: &Path,
    window: impl std::ops::RangeBounds<NanoTime>,
    run_from: NanoTime,
) -> anyhow::Result<CaptureTicks<Quote>> {
    let g = GraphBuilder::new();
    let acc = arrow_read_capture_window::<Quote>(&g, path, window, ArrowReadOptions::default())?
        .with_time()
        .accumulate();
    let mut r = g.build();
    r.run(RunMode::HistoricalFrom(run_from), RunFor::Forever)?;
    Ok(r.value(&acc)
        .into_iter()
        .map(|(t, burst)| (t, burst.into_iter().collect()))
        .collect())
}

/// Two hours of one run that stops; a run that is killed; one that starts in the
/// instant that one's last row was at, and stops; and one that hears nothing.
fn patchy_capture(root: &Path) -> PathBuf {
    let rows = |times: &[u64]| -> Vec<Quote> {
        times.iter().map(|&t| q(OCT_2 + t, t as f64, 1)).collect()
    };
    record_between(
        root,
        OCT_2,
        &rows(&[10, 20, 20, 30, HOUR + 10, HOUR + 20]),
        OCT_2 + HOUR + 50,
    );
    let killed = rows(&[HOUR + 100, HOUR + 120, HOUR + 140]);
    record_between(root, OCT_2 + HOUR + 100, &killed, OCT_2 + HOUR + 150);
    let hour_1 = root.join("year=2026/month=10/day=02/hour=01");
    kill(&hour_1.join("data.000002.arrows"));
    record_between(
        root,
        OCT_2 + HOUR + 140,
        &rows(&[HOUR + 140, HOUR + 160]),
        OCT_2 + HOUR + 170,
    );
    record_between(root, OCT_2 + HOUR + 200, &[], OCT_2 + HOUR + 220);
    hour_1
}

/// Every window is the same span of the whole capture's replay, after one item
/// at its start that says whether anyone was recording there. Taken over every
/// pair of the times things happen at and the instants either side: across a
/// partition, across gaps, on every boundary.
#[test]
fn a_window_is_the_same_span_of_a_full_replay() {
    use CaptureItem::{Row, Started, Stopped};
    let root = tmp("window");
    patchy_capture(&root);
    let whole = replay_capture::<Quote>(&root);
    assert_eq!(replay_window(&root, .., NanoTime::ZERO).unwrap(), whole);

    let mut times: Vec<u64> = whole
        .iter()
        .flat_map(|(t, _)| [u64::from(*t) - 1, u64::from(*t), u64::from(*t) + 1])
        .collect();
    times.dedup();
    let mut windows = 0;
    for (i, &from) in times.iter().enumerate() {
        for &to in &times[i..] {
            let (from, to) = (NanoTime::new(from), NanoTime::new(to));
            let mut want: CaptureTicks<Quote> = whole
                .iter()
                .filter(|(t, _)| from <= *t && *t <= to)
                .cloned()
                .collect();
            let before = whole
                .iter()
                .take_while(|(t, _)| *t < from)
                .flat_map(|(_, items)| items)
                .filter(|item| !matches!(item, Row(_)))
                .last()
                .cloned()
                .unwrap_or(Stopped { clean: true });
            let mut here = match want.first() {
                Some((t, _)) if *t == from => want.remove(0).1,
                _ => Vec::new(),
            };
            // A recording that starts at `from` says so itself.
            if before == Started || here.first() != Some(&Started) {
                here.insert(0, before);
            }
            want.insert(0, (from, here));
            assert_eq!(
                replay_window(&root, from..=to, from).unwrap(),
                want,
                "{from:?} to {to:?}"
            );
            windows += 1;
        }
    }
    assert!(windows > 400, "{windows}");
}

/// The three silences a window can open on, spelled out, and its two ends.
#[test]
fn a_window_says_whether_anyone_was_recording_where_it_opens() {
    use CaptureItem::{Row, Started, Stopped};
    let root = tmp("window_opens");
    patchy_capture(&root);
    let at = |ns: u64| NanoTime::new(OCT_2 + ns);
    let row = |t: u64| Row(q(OCT_2 + t, t as f64, 1));
    let window = |from: u64, to: u64| replay_window(&root, at(from)..=at(to), at(from)).unwrap();

    // Recording, and nothing heard; the window closes with it still running.
    assert_eq!(window(HOUR - 5, HOUR), [(at(HOUR - 5), vec![Started])]);
    // Nobody there, for all of it: after a stop, and after a kill.
    assert_eq!(
        window(HOUR + 60, HOUR + 70),
        [(at(HOUR + 60), vec![Stopped { clean: true }])]
    );
    // Before there was a capture, and after it.
    let before = replay_window(&root, at(0) - NanoTime::new(9)..at(0), NanoTime::ZERO);
    assert_eq!(
        before.unwrap(),
        [(at(0) - NanoTime::new(9), vec![Stopped { clean: true }])]
    );
    assert_eq!(
        window(5 * HOUR, 6 * HOUR),
        [(at(5 * HOUR), vec![Stopped { clean: true }])]
    );
    // Both ends are in `..=`, and the end is not in `..`.
    let rows = [
        (at(10), vec![Started, row(10)]),
        (at(20), vec![row(20), row(20)]),
    ];
    assert_eq!(window(10, 20), rows);
    let short = replay_window(&root, at(10)..at(20), at(10)).unwrap();
    assert_eq!(short, rows[..1]);

    // A gap after a kill, when nothing followed it at once.
    let killed = tmp("window_killed");
    record_between(&killed, OCT_2, &[q(OCT_2 + 10, 1.0, 1)], OCT_2 + 20);
    kill(&arrow_segments(&killed).unwrap()[0].path);
    assert_eq!(
        replay_window(&killed, at(11).., at(11)).unwrap(),
        [(at(11), vec![Stopped { clean: false }])]
    );
}

/// The run may start at or before the window. Starting it later is the mistake
/// it always was, and a window with nothing in it is another.
#[test]
fn a_window_and_the_run_have_to_agree() {
    let root = tmp("window_run");
    patchy_capture(&root);
    let at = |ns: u64| NanoTime::new(OCT_2 + ns);
    let early = replay_window(&root, at(20)..=at(30), NanoTime::ZERO).unwrap();
    assert_eq!(
        early,
        replay_window(&root, at(20)..=at(30), at(20)).unwrap()
    );
    for late in [
        replay_window(&root, at(20)..=at(30), at(21)),
        replay_window(&root, .., at(1)),
    ] {
        let late = format!("{:#}", late.unwrap_err());
        assert!(late.contains("before the run start time"), "{late}");
    }
    #[allow(clippy::reversed_empty_ranges)]
    let empty = [
        replay_window(&root, at(30)..=at(20), NanoTime::ZERO),
        replay_window(&root, at(30)..at(30), NanoTime::ZERO),
        replay_window(&root, ..NanoTime::ZERO, NanoTime::ZERO),
    ];
    for empty in empty {
        let empty = format!("{:#}", empty.unwrap_err());
        assert!(empty.contains("is empty"), "{empty}");
    }
}

/// Damage outside a window does not reach it, whatever is damaged and whether or
/// not the file was closed; damage in a file the window reads does.
#[test]
fn a_window_is_not_blocked_by_damage_outside_it() {
    let spoil = |path: &Path, at: usize| {
        let mut bytes = std::fs::read(path).unwrap();
        bytes[at] ^= 0x40;
        std::fs::write(path, bytes).unwrap();
    };
    // While run `run` was recording, which it did for 20 ns.
    let during = |run: u64| {
        let from = NanoTime::new(OCT_2 + 100 * run);
        (from, from + 15)
    };
    for damaged in 1..=3u64 {
        for (in_header, closed) in [(true, true), (true, false), (false, true), (false, false)] {
            let case = format!("segment {damaged} header {in_header} closed {closed}");
            let root = tmp("window_damage");
            for run in 1..=3 {
                let rows = [
                    q(OCT_2 + 100 * run, 1.0, run as i64),
                    q(OCT_2 + 100 * run + 5, 2.0, run as i64),
                    q(OCT_2 + 100 * run + 9, 3.0, run as i64),
                ];
                let end = OCT_2 + 100 * run + 20;
                record_between(&root, OCT_2 + 100 * run, &rows, end);
            }
            let good: Vec<_> = (1..=3)
                .map(during)
                .map(|(from, to)| replay_window(&root, from..=to, from).unwrap())
                .collect();
            let segment = root.join(format!(
                "year=2026/month=10/day=02/hour=00/data.{damaged:06}.arrows"
            ));
            if !closed {
                kill(&segment);
            }
            // A length, in the header or in the second of the three batches.
            let batch = message_starts(&std::fs::read(&segment).unwrap())[2];
            spoil(&segment, if in_header { 6 } else { batch + 6 });

            for run in 1..=3 {
                let (from, to) = during(run);
                let window = replay_window(&root, from..=to, from);
                if run == damaged {
                    assert!(window.is_err(), "{case}: window {run} reads it");
                } else {
                    assert_eq!(
                        window.unwrap_or_else(|e| panic!("{case}: window {run}: {e:#}")),
                        good[run as usize - 1],
                        "{case}"
                    );
                }
            }
            assert!(replay_window(&root, .., NanoTime::ZERO).is_err(), "{case}");
            // A header that is gone took the start with it, so a window over the
            // gap before it might have rows in there.
            if in_header && damaged > 1 {
                let (from, to) = (during(damaged - 1).1, during(damaged).0);
                let gap = replay_window(&root, from..to, from);
                assert!(gap.is_err(), "{case}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Damage and loss at a capture's edges
// ---------------------------------------------------------------------------

/// The last segment of a capture cut anywhere with no marker: its rows up to the
/// cut, and a stop that is not a clean one, though nothing follows to show a gap.
#[test]
fn a_last_segment_cut_short_does_not_stop_cleanly() {
    let root = tmp("last_cut");
    let rows: Vec<Quote> = (1..=4).map(|i| q(OCT_2 + 10 * i, i as f64, 1)).collect();
    record_between(&root, OCT_2, &rows, OCT_2 + 50);
    let path = arrow_segments(&root).unwrap().remove(0).path;
    kill(&path);
    let whole = std::fs::read(&path).unwrap();
    let starts = message_starts(&whole);
    // Inside the third batch, at its start, and with every row there.
    for (len, left) in [(starts[3] + 20, 2), (starts[3], 2), (whole.len(), 4)] {
        std::fs::write(&path, &whole[..len]).unwrap();
        let replayed = replay_capture::<Quote>(&root);
        let (at, items) = replayed.last().unwrap();
        assert_eq!(*at, quote_time(&rows[left - 1]));
        assert_eq!(
            *items,
            [
                CaptureItem::Row(rows[left - 1].clone()),
                CaptureItem::Stopped { clean: false }
            ]
        );
        assert_eq!(capture_rows(replayed), ticks_of(&rows[..left]));
    }
}

/// A file that has gone from the middle of a capture is not a recorder that
/// stopped on purpose, whether it was a whole hour or one run in one.
#[test]
fn a_gap_left_by_a_missing_file_is_not_a_clean_stop() {
    use CaptureItem::{Row, Started, Stopped};
    let at = |ns: u64| NanoTime::new(OCT_2 + ns);
    let row = |ns: u64| Row(q(OCT_2 + ns, 1.0, 1));
    let hour = |h: u64| format!("year=2026/month=10/day=02/hour={h:02}");

    // One run over three hours.
    let root = tmp("missing_hour");
    let rows: Vec<Quote> = (0..3).map(|h| q(OCT_2 + h * HOUR + 5, 1.0, 1)).collect();
    record_between(&root, OCT_2, &rows, OCT_2 + 2 * HOUR + 9);
    let rolled: Vec<bool> = arrow_segments(&root)
        .unwrap()
        .iter()
        .map(|s| s.rolled)
        .collect();
    assert_eq!(rolled, [true, true, false]);
    std::fs::remove_dir_all(root.join(hour(1))).unwrap();
    let missing_hour = [
        (at(0), vec![Started]),
        (at(5), vec![row(5)]),
        (at(HOUR + 5), vec![Stopped { clean: false }]),
        (at(2 * HOUR + 5), vec![Started, row(2 * HOUR + 5)]),
        (at(2 * HOUR + 9), vec![Stopped { clean: true }]),
    ];
    assert_eq!(replay_capture::<Quote>(&root), missing_hour);
    // A window that opens in the hole says the same of it.
    assert_eq!(
        replay_window(&root, at(HOUR + 6)..at(2 * HOUR), at(HOUR + 6)).unwrap(),
        [(at(HOUR + 6), vec![Stopped { clean: false }])]
    );
    // The last hour gone as well: the first still says there was more.
    std::fs::remove_dir_all(root.join(hour(2))).unwrap();
    assert_eq!(replay_capture::<Quote>(&root), missing_hour[..3]);

    // Three runs in one hour, each of which stopped.
    let root = tmp("missing_number");
    for run in [0, 100, 200] {
        let rows = [q(OCT_2 + run + 5, 1.0, 1)];
        record_between(&root, OCT_2 + run, &rows, OCT_2 + run + 9);
    }
    std::fs::remove_file(root.join(hour(0)).join("data.000002.arrows")).unwrap();
    let missing: Vec<bool> = arrow_segments(&root)
        .unwrap()
        .iter()
        .map(|s| s.missing_before)
        .collect();
    assert_eq!(missing, [false, true]);
    assert_eq!(
        replay_capture::<Quote>(&root),
        [
            (at(0), vec![Started]),
            (at(5), vec![row(5)]),
            (at(9), vec![Stopped { clean: false }]),
            (at(200), vec![Started]),
            (at(205), vec![row(205)]),
            (at(209), vec![Stopped { clean: true }]),
        ]
    );
}

/// A recorder restarted on a clock that has gone back does not record over the
/// run before it: the start fails, and leaves nothing behind.
#[test]
fn a_restart_on_a_clock_that_has_gone_back_is_refused() {
    let later = u64::from(NanoTime::now()) + HOUR;
    for closed in [true, false] {
        let dir = tmp("clock_back");
        let record = |mode: RunMode, start: u64| {
            let g = GraphBuilder::new();
            let _sink = g
                .ticker(Duration::from_nanos(10))
                .count()
                .map(move |&n| q(start + n, 0.0, 0))
                .arrow_write_partitioned_with_options(&dir, TimePartition::Year, segmented())
                .unwrap();
            g.build().run(mode, RunFor::Cycles(2))
        };
        record(RunMode::HistoricalFrom(NanoTime::new(later)), later).unwrap();
        let segments = arrow_segments(&dir).unwrap();
        if !closed {
            kill(&segments[0].path);
        }
        let before = tree(&dir);
        let err = format!("{:#}", record(RunMode::RealTime, 0).unwrap_err());
        assert!(err.contains("the clock has gone back"), "{err}");
        assert_eq!(tree(&dir), before);
        // Told where to start, a backtest starts there.
        record(RunMode::HistoricalFrom(NanoTime::new(later)), later).unwrap();
    }
}

/// A closed segment that has lost its tail is an error to a window that reads
/// it. To one that opens after it ended it is a recording that stopped, which
/// its marker still says when.
#[test]
fn a_window_opens_after_a_closed_segment_that_lost_its_tail() {
    let root = tmp("window_tail");
    for run in 1..=2u64 {
        let rows = [q(OCT_2 + 100 * run, 1.0, run as i64)];
        record_between(&root, OCT_2 + 100 * run, &rows, OCT_2 + 100 * run + 20);
    }
    let last = arrow_segments(&root).unwrap()[1].path.clone();
    let bytes = std::fs::read(&last).unwrap();
    std::fs::write(&last, &bytes[..bytes.len() - 16]).unwrap();

    let during = NanoTime::new(OCT_2 + 200);
    assert!(replay_window(&root, during.., during).is_err());
    let after = NanoTime::new(OCT_2 + 300);
    let items = replay_window(&root, after.., after).unwrap();
    assert_eq!(items.len(), 1, "{items:?}");
}

/// One segment copied over another of the same size keeps the other's marker,
/// which the size cannot tell. When each says it ran can.
#[test]
fn a_segment_under_another_segments_marker_is_an_error() {
    let root = tmp("swapped");
    for run in 1..=2u64 {
        let rows = [q(OCT_2 + 100 * run, 1.0, run as i64)];
        record_between(&root, OCT_2 + 100 * run, &rows, OCT_2 + 100 * run + 20);
    }
    let segments = arrow_segments(&root).unwrap();
    std::fs::copy(&segments[1].path, &segments[0].path).unwrap();
    let err = format!("{:#}", arrow_segments(&root).unwrap_err());
    assert!(err.contains("belongs to another file"), "{err}");
}

/// Nor does a marker that is another file's say when this one ended: a window
/// that opens after that time may still have this file's rows in it.
#[test]
fn a_window_does_not_take_another_segments_marker_for_an_ending() {
    let marker = |segment: &Path| {
        let name = segment.file_name().unwrap().to_string_lossy();
        segment.with_file_name(format!("_{name}.closed"))
    };
    // The second run's rows differ in number, and so its file in size, or not.
    for extra in [0, 3] {
        let root = tmp("foreign_marker");
        for run in 1..=2u64 {
            let rows: Vec<_> = (0..=extra * (run - 1))
                .map(|i| q(OCT_2 + 100 * run + i, 1.0, run as i64))
                .collect();
            record_between(&root, OCT_2 + 100 * run, &rows, OCT_2 + 100 * run + 20);
        }
        let segments = arrow_segments(&root).unwrap();
        std::fs::copy(marker(&segments[0].path), marker(&segments[1].path)).unwrap();
        let from = NanoTime::new(OCT_2 + 150);
        assert!(replay_window(&root, from.., from).is_err(), "extra {extra}");
    }
}

/// Nor is it refused for a run that ended before it began, or for one that
/// cannot be read.
#[test]
fn a_restart_goes_ahead_of_what_the_last_run_left() {
    let dir = tmp("clock_fine");
    let record = || {
        let g = GraphBuilder::new();
        let _sink = g
            .ticker(Duration::from_micros(10))
            .count()
            .map(|&n| q(n, 0.0, 0))
            .arrow_write_with_options(dir.join("feed.arrows"), segmented())
            .unwrap();
        g.build().run(RunMode::RealTime, RunFor::Cycles(3))
    };
    let segment = |n: u32| dir.join(format!("feed.{n:06}.arrows"));
    record().unwrap();
    record().unwrap();
    kill(&segment(2));
    record().unwrap();
    let whole = std::fs::read(segment(3)).unwrap();
    // Cut short with its marker there, and then not a capture at all.
    std::fs::write(segment(3), &whole[..whole.len() / 2]).unwrap();
    record().unwrap();
    std::fs::write(segment(4), "not a stream").unwrap();
    record().unwrap();
    assert!(segment(5).exists());
}

// ---------------------------------------------------------------------------
// A real kill
// ---------------------------------------------------------------------------

const RECORDER_DIR: &str = "WF_ARROW_RECORDER_DIR";
const RECORDER_RUN: &str = "WF_ARROW_RECORDER_RUN";
/// The run that is left to finish rather than killed.
const LAST_RUN: u32 = 3;

/// A captured frame big enough that one batch takes several writes, so that a
/// kill can land between them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Frame {
    run: u32,
    seq: u64,
    text: String,
}

fn frame(run: u32, seq: u64) -> Frame {
    Frame {
        run,
        seq,
        text: format!("{run}:{seq};").repeat(8_000),
    }
}

/// Not a test: the recorder process [`a_killed_recorder_loses_nothing`] starts.
#[test]
#[ignore = "the child process of a_killed_recorder_loses_nothing"]
fn recorder_process() {
    let Ok(dir) = std::env::var(RECORDER_DIR) else {
        return;
    };
    let run: u32 = std::env::var(RECORDER_RUN).unwrap().parse().unwrap();
    let g = GraphBuilder::new();
    let _sink = g
        .ticker(Duration::from_micros(500))
        .count()
        .map(move |&seq| frame(run, seq))
        .arrow_write_partitioned_with_options(dir, TimePartition::Hour, segmented())
        .unwrap();
    let run_for = if run == LAST_RUN {
        RunFor::Duration(Duration::from_millis(100))
    } else {
        // Bounded only so that an orphan does not outlive a failed test.
        RunFor::Duration(Duration::from_secs(60))
    };
    g.build().run(RunMode::RealTime, run_for).unwrap();
}

/// A recorder killed with SIGKILL while writing, restarted, killed again, and
/// restarted: every row that was on disk at each kill is still there, the runs
/// replay in order, and the replay says where nobody was recording.
#[cfg(unix)]
#[test]
fn a_killed_recorder_loses_nothing() {
    let root = tmp("killed");
    std::fs::create_dir_all(&root).unwrap();
    let start = |run: u32| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recorder_process", "--ignored"])
            .env(RECORDER_DIR, &root)
            .env(RECORDER_RUN, run.to_string())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    // Rows of `run` readable now, and the time of the last.
    let on_disk = |run: u32| -> (u64, NanoTime) {
        if arrows_in(&root).is_empty() {
            return (0, NanoTime::ZERO);
        }
        let mut last = (0, NanoTime::ZERO);
        for segment in arrow_segments(&root).unwrap() {
            for batch in StreamReader::try_new(File::open(&segment.path).unwrap(), None).unwrap() {
                // A batch still being written, or cut off.
                let Ok(batch) = batch else { break };
                for f in serde_arrow::from_record_batch::<Vec<StampedFrame>>(&batch).unwrap() {
                    if f.run == run {
                        last = (f.seq, NanoTime::new(f.time as u64));
                    }
                }
            }
        }
        last
    };

    let mut kills = Vec::new();
    for run in 1..LAST_RUN {
        let mut child = start(run);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while on_disk(run).0 < 20 {
            assert!(
                std::time::Instant::now() < deadline,
                "run {run} never wrote"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        kills.push((on_disk(run), NanoTime::now()));
    }
    assert!(start(LAST_RUN).wait().unwrap().success());
    let last_run = on_disk(LAST_RUN).0;
    assert!(last_run > 0);

    let mut expected = Vec::new();
    for (((rows, _), _), run) in kills.iter().zip(1..) {
        expected.push(CaptureItem::Started);
        expected.extend((1..=*rows).map(|seq| CaptureItem::Row(frame(run, seq))));
        expected.push(CaptureItem::Stopped { clean: false });
    }
    expected.push(CaptureItem::Started);
    expected.extend((1..=last_run).map(|seq| CaptureItem::Row(frame(LAST_RUN, seq))));
    expected.push(CaptureItem::Stopped { clean: true });

    let replayed: Vec<(NanoTime, CaptureItem<Frame>)> = replay_capture::<Frame>(&root)
        .into_iter()
        .flat_map(|(t, items)| items.into_iter().map(move |i| (t, i)))
        .collect();
    // Not `assert_eq!`: a failure would print megabytes.
    assert_eq!(replayed.len(), expected.len());
    for (i, ((_, got), want)) in replayed.iter().zip(&expected).enumerate() {
        assert!(got == want, "item {i} differs");
    }

    // Each gap opens at the killed run's last row and closes after the kill.
    let times = |item: CaptureItem<Frame>| -> Vec<NanoTime> {
        replayed
            .iter()
            .filter(|(_, i)| *i == item)
            .map(|(t, _)| *t)
            .collect()
    };
    let opened = times(CaptureItem::Stopped { clean: false });
    let closed = times(CaptureItem::Started);
    for (i, ((_, last_row), killed)) in kills.iter().enumerate() {
        assert_eq!(opened[i], *last_row);
        assert!(closed[i + 1] >= *killed);
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// A [`Frame`] with its capture time.
#[derive(Debug, Clone, Default, Deserialize)]
struct StampedFrame {
    time: i64,
    run: u32,
    seq: u64,
}
