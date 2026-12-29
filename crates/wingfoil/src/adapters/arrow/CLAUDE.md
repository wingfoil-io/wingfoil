# Arrow Adapter (wingfoil)

A serde-typed Apache Arrow IPC **streaming-format** (`.arrows`) file adapter —
a lazy, bounded historical replay **source** over a file or a directory tree,
and a batching, crash-tolerant file **sink** with optional Hive-style
time partitioning. **Wingfoil-only**: there is no legacy twin, so no port-plan
entry and no parity tests. The columnar cousin of [`csv`](../csv/CLAUDE.md).

It is the durable live-capture format. [`parquet`](../parquet/CLAUDE.md) (the
compact archive / backtest format) is the second user of the columnar core;
compaction is just a graph, `arrow_read(dir)` into
`parquet_write_partitioned(...)`. **A change to `columnar.rs` must keep both
adapters' suites passing** (`--features arrow` and `--features parquet`).

## Layout

```
adapters/
  arrow/mod.rs          # public surface: options, arrow_read*, ArrowSinkOps,
                        #   the IPC BatchFileWriter (IpcFile)
  arrow/columnar.rs     # pub(crate) format-agnostic core (parquet reuses it):
                        #   trace_fields, BatchBuilder, TimePartition +
                        #   PartitionKey, BatchFileWriter, wire_batch_sink,
                        #   input_files, replay_batch_files
  arrow/message.rs      # one IPC message: framing, bounds checks, checksums
                        #   (written by `head`, checked by `Messages::next`)
  arrow/capture.rs      # segments: start/closed records, arrow_segments,
                        #   arrow_read_capture, CaptureItem
  arrow/tap.rs          # ArrowTap: rows pushed from inside a cycle
  arrow/CLAUDE.md       # this file
```

## Feature gating

```toml
arrow = ["dep:arrow-array", "dep:arrow-schema", "dep:arrow-ipc", "dep:serde_arrow", "dep:twox-hash", "async", "dep:async-stream"]
arrow-zstd = ["arrow", "arrow-ipc/zstd"]
```

`async` buys the lazy, bounded replay (as for `csv`); the sink is synchronous.
`arrow-zstd` is separate because zstd is a C library. Without it
`ArrowCompression::Zstd` does not exist and a compressed file fails to decode;
lz4 is not offered (add `arrow-ipc/lz4` and a variant when someone needs it).

## Entry points

| Item | Kind | Notes |
|---|---|---|
| `arrow_read(g, path, get_time)` | source | `Result<Stream<Burst<T>>>`; `path` is a file or a directory |
| `arrow_read_with_options(g, path, get_time, ArrowReadOptions)` | source | `buffer_size`, default `Some(1024)`; `verify`, default `true` |
| `arrow_read_capture::<T>(g, path, ArrowReadOptions)` | source | `Result<Stream<Burst<CaptureItem<T>>>>`; segmented captures only; rows stamped from the file's time column, so no `get_time` |
| `arrow_read_capture_window::<T>(g, path, range, ArrowReadOptions)` | source | the same for an `impl RangeBounds<NanoTime>`; first item at the range's start |
| `arrow_segments(path)` | function | `Result<Vec<ArrowSegment>>`: `path`, `start`, `last_row`, `closed`, `rolled`, `missing_before`, `end()` |
| `CaptureItem<T>` | enum | `Started` / `Row(T)` / `Stopped { clean }` |
| `ArrowSinkOps::arrow_write(path)` | sink trait (provided) | on `Stream<Burst<T>>` **and** `Stream<T>` |
| `ArrowSinkOps::arrow_write_with_options(path, ArrowWriteOptions)` | sink trait (required) | |
| `ArrowSinkOps::arrow_write_partitioned(root, TimePartition)` | sink trait (provided) | |
| `ArrowSinkOps::arrow_write_partitioned_with_options(root, TimePartition, ArrowWriteOptions)` | sink trait (required) | |
| `ArrowTap<T>` | handle | `push(time, row)?` from any node; `write(&after, path, options)` / `write_partitioned(&after, root, partition, options)` wires its one sink |
| `ArrowWriteOptions` | options | `batch_size` 1024, `flush_every_tick` false, `flush_interval` `Some(1s)`, `time_column` `Some("time")`, `file_name` `data.arrows`, `compression` `Uncompressed`, `segments` false |
| `ArrowCompression` | enum | `Uncompressed`, and `Zstd` under `arrow-zstd` |
| `TimePartition` | enum | `Year` / `Month` / `Day` / `Hour`, UTC, defined in `columnar.rs` and re-exported |

Both `Default`s are pinned by unit tests in `arrow/mod.rs`.

## What to know before changing it

- **The sink is `for_each` + `finally`, not `for_each_mut`.** `finally` is the
  only hook that runs at teardown — including after an aborted run — and it is
  where pending rows are written and the end-of-stream marker appended.
  `aborted_run_leaves_a_readable_file` and
  `sink_without_per_tick_flush_writes_at_teardown` fail if it is removed.
- **A tap's rows are drained in `stop`, not only per tick** (`BatchSink::drain`).
  A failed cycle never reaches the sink node, so the `stop` hook is the only
  place its rows can still be written; the rows carry their own times, so when
  they are taken does not matter to the file. It has to be `stop`, which has a
  `Ctx`, and the drain has to come before the segment is closed. A row that
  fails there costs itself and the marker, not the rows after it. Pinned by
  `a_tap_captures_the_cycle_that_ended_the_run` (both run modes),
  `the_rows_of_a_failed_cycle_go_in_their_own_partition`,
  `a_tapped_row_that_cannot_be_written_is_not_passed_over` and, for the rest of
  a run, `a_tap_writes_what_a_stream_does` (the same bytes).
- **An aborted run still closes its segment**, so it reads as
  `Stopped { clean: true }`: `clean` says the time of the stop is known, not
  that the run succeeded. The engine tells an op's `stop` nothing about why.
- **Every batch is flushed to the OS on write** (`IpcFile::write`), not
  `fsync`ed. By default that is once per full `batch_size`, once the oldest
  pending row is `flush_interval` old, per partition switch, and at teardown;
  with `flush_every_tick`, once per tick.
- **The age bound is a node of its own** (`BatchSinkFlush`, `SCHEDULES`), wired
  after the per-tick closure. It writes overdue rows whenever it runs, and in
  **real time only** schedules itself for when the oldest pending row falls
  due, which is what gets a feed that has gone quiet onto disk. It does not
  schedule in a backtest: a callback queued past the last row would move the
  end of a `RunFor::Forever` run, and teardown writes the rest anyway. Graph
  time decides in both modes, so a backtest's files are the same every run.
  Pinned by `the_default_batches_ticks_until_the_oldest_is_a_second_old` and
  `a_quiet_realtime_feed_is_written_when_the_interval_is_up`. `parquet` passes
  `None`: its file is unreadable until its footer is written, so an early
  batch buys nothing. **The due time saturates** (`BatchSink::due`), so
  `Some(Duration::MAX)` means never, and a due time of `NanoTime::MAX` is not
  scheduled: the kernel would sleep until it, holding open a run with nothing
  else to do. Pinned by `a_flush_interval_too_long_to_come_up_never_does` and
  `a_flush_interval_of_never_does_not_hold_a_realtime_run_open`.
- **Rows pending with no open file are an error, reported once and dropped**
  (`write_pending`, reached from `close_file` at teardown). That is what a
  second run of a graph whose unsegmented, unpartitioned sink already finished
  its file produces; it used to return `Ok` having written nothing. The core
  is shared, so `parquet` behaves the same. Pinned by
  `a_second_run_of_an_unsegmented_sink_is_an_error_not_lost_rows`.
- **A file without the end-of-stream marker still reads** (arrow-ipc treats
  EOF at a message boundary as end of stream), which is what makes a crash
  lose only the pending rows and a mid-run read possible. EOF *inside* a
  message ends the stream there instead, with a warning (`IpcBatches`).
  **Running into the end of the file does not by itself mean a kill**: a
  damaged length does it too. So it is damage, and an error, when a whole
  message follows (`whole_message_after`), when the segment's marker vouches for
  the file (`complete`), when the message's head does not match its checksum, or when the stream ends before the file does (a zeroed tail).
  **Both checks are judged on what the failed read saw, not on the file as it is
  now**: the scan and the header check stop at the length the file had when the
  read found it too short (`Messages::len`). A
  live recorder finishes the batch and writes the next in between, and looking
  at those bytes called a healthy capture damaged. Pinned by
  `the_damage_scan_stops_where_the_failed_read_did` and
  `the_header_check_uses_the_length_at_open` (unit tests in `mod.rs`). Pinned by
  `a_damaged_length_with_batches_after_it_is_an_error_not_a_short_file`,
  `a_zeroed_tail_is_an_error_not_an_early_end` and
  `damage_in_a_closed_segment_is_an_error_not_a_clean_stop`. A damaged
  *metadata* length in the last batch of an unclosed file still reads as a cut;
  nothing can tell. (Its body length is under the head's checksum.) A
  batch over the 8 KiB write buffer takes several `write`s, so a kill does leave
  such files. Pinned at every byte offset by
  `a_file_cut_at_any_byte_reads_back_to_its_last_whole_batch`.
- **`arrow-ipc` only sees messages that have been checked.** It panics on a
  buffer outside its body and allocates a compressed buffer's claimed size
  before decompressing, and a panic on the producer thread used to hang the run.
  So `message.rs` does the framing: no length is used before it is held against
  the bytes the file has, and `check_batch` checks buffers, claimed sizes and row
  counts, with or without checksums. `guard_decode`'s `catch_unwind` is the
  backstop for what those miss (it does catch some: a row count that disagrees
  with a validity bitmap, in a file without checksums). It cannot be the only
  defence, because a failed allocation aborts. Pinned by the `a_body_length_*`,
  `a_huge_claimed_*` and `a_flipped_bit_in_a_file_without_checksums_*` tests in
  `tests/arrow_integrity.rs`.
- **Every message this sink writes has a checksum** in the IPC `Message`'s
  `custom_metadata`, over head and body separately; the format is in
  `message.rs`'s header. `arrow-ipc` neither writes nor exposes that field, so
  `head` rebuilds the flatbuffer with its public builders, and `StreamWriter` /
  `StreamReader` are not used. The schema message's checksum is what says the
  rest must have one: a message that differs from it is an error, so losing the
  checksum is not a way past it. pyarrow and Polars read the files as ever, and
  `arrow_adapter.rs` reads them with plain `arrow-ipc`.
- **A checksum is checked before its batch is delivered; the marker's digest at
  the end of the segment.** No second pass, and no changed row gets out. The
  digest is what covers the order and number of batches; it is over the heads
  (each holds its body's hash) and the end marker, so nothing is hashed twice.
  Pinned by `a_flipped_bit_in_a_closed_segment_is_an_error`,
  `a_flipped_bit_in_an_unclosed_file_never_alters_a_row` and
  `two_batches_swapped_in_a_closed_segment_are_an_error`. The `every_*` / `no_*`
  variants flip every bit of a small file and are `#[ignore]`d: run them after
  touching `message.rs`.
- **The marker's last line is a checksum of the marker** (`check=`); one that
  does not match is not believed, and the segment reads as cut off. A marker or
  a file from before any of this reads unverified. Pinned by
  `a_flipped_bit_in_a_marker_is_not_believed` and
  `a_capture_from_before_checksums_still_reads`.
- **Compressing one-row batches saves little or nothing.** Numbers in the module
  docs; pinned by `zstd_round_trips_and_shrinks_batched_text`.
- **The `time` column is `Timestamp(Nanosecond, None)`** and deserializes into
  `i64`, not `u64`/`NanoTime` (serde_arrow rejects those). A read type that
  wants the capture times names `time: i64`.
- **Extra file columns are ignored** by `serde_arrow::from_record_batch`, so no
  projection is needed; pinned by `columns_the_record_does_not_name_are_ignored`.
- **Records must be structs with named fields.** Tracing a primitive or tuple
  fails at wiring with `arrow_write: cannot trace an Arrow schema for ...`.
- **A record field named like the time column is a wiring error**
  (`... has a field named `time`, which collides with the time column`), in
  `BatchBuilder::new` — so it holds for both `arrow` and `parquet`. Before it,
  the batch silently carried two `time` columns.
- **A directory read merges the files sharing a directory by time** (one
  partition written by several runs under different `file_name`s) and replays
  directories in path order. Pinned by `files_sharing_a_partition_merge_by_time`.
- **A record that fails to serialize leaves the pending rows writable.**
  `serde_arrow` has no rollback, so `BatchBuilder` serializes each record into
  a probe builder first; a failure never touches the real one. Pinned by
  `unserializable_record_keeps_earlier_rows`.
- **One open file in a partitioned sink**, switched when the UTC partition key
  changes (graph time is monotonic). Files are truncated if they exist, unless
  `segments` is set; pinned by `a_restart_truncates_by_default`.
- **`segments` never opens an existing file.** `create_segment` picks the next
  number and relies on `create_new` for exclusivity, so concurrent recorders
  need no lock file (a lock would have to be recovered after every hard kill,
  the very case this is for). Segments belong to a *run*: the first is opened by
  a `start` hook and the last closed by a `stop` hook, not at wiring and
  `finally` like a truncating sink. `segments` is core config
  (`SinkConfig`), so `parquet` could offer it; it does not, because a killed
  Parquet file has no footer and cannot be read at all.
- **A segment's start is in its schema metadata, its end in a sidecar**
  (`_<file>.closed`, temp file + rename). The stream format has nowhere to put
  something learned after the header, and an end-of-stream marker alone says
  neither when nor, on a torn file, whether. No sidecar always means "cut off",
  the conservative reading.
- **A sidecar whose length does not match its segment is an error**, for
  `arrow_read` too (`read_marker`). It used to be read as "cut off", which
  passed off lost rows as a kill: only a kill leaves no sidecar. Pinned by
  `a_closed_segment_that_lost_its_tail_is_an_error`; the case with no sidecar by
  `a_last_segment_cut_short_does_not_stop_cleanly`.
- **A missing file makes the gap before the next one unclean, not the capture
  unreadable** (`spans`). Two pieces of evidence: the sidecar's `rolled=1`, with
  no segment starting at exactly its `end`, and a hole in a directory's numbers,
  which `create_segment` never leaves. A file ending inside its header counts as
  there. Not an error, because deleting a damaged file is the way past it, and
  because a roll that failed to create its file, or is being listed as it
  happens, leaves the same thing. Pinned by
  `a_gap_left_by_a_missing_file_is_not_a_clean_stop`.
- **In real time `begin_run` checks the clock against the last segment**
  (`check_clock`) before creating anything. Closed or open, its end is compared with *now* and not with this
  run's start: a recorder running alongside, or one that stopped after this run
  began, is a handover and not a clock gone back. Not in a backtest, whose start is an argument and not a
  clock. A previous segment that cannot be read is a warning: a recorder must be
  able to start. Pinned by `a_restart_on_a_clock_that_has_gone_back_is_refused`,
  `a_restart_goes_ahead_of_what_the_last_run_left` and
  `a_recorder_running_alongside_does_not_convict_the_clock`.
- **A gap is known only as well as the last row before it.** Killed recorders do
  not say when. Do not present `last_row` of an unclosed segment as the time of
  the crash.
- **Segment times are the graph's clock, not the wall's**: the run's start, the
  tick that rolled the partition, and at the end `ctx.time()` or, in real time,
  now (a quiet feed's last cycle can be long past). That is why the closing hook
  is an op's `stop`, which has a `Ctx`, and not `finally`.
- **`arrow_read_capture` opens files lazily by start time** and `Merge` drops a
  drained one, so open files are bounded by overlapping recorders, not by
  restarts. `arrow_read` on a directory still opens a whole partition at once.
- **A window's first item is a state, at `from`** (`clip` in `capture.rs`):
  `Started` if a recorder was running, `Stopped` if not, so silence at the start
  of a window can be read. After it the items are the full replay's, which
  `a_window_is_the_same_span_of_a_full_replay` checks over every pair of
  boundary times. `arrow_read_capture` is the window `..`, one code path.
- **A window lists every segment but reads only those with rows in it.** A
  damaged file is excused only on evidence that it is outside: its marker's end,
  its header's start, or the order files are created in (`Window::excludes`).
  With no such evidence it is an error, because the rows it lost might have been
  in the window. Pinned by `a_window_is_not_blocked_by_damage_outside_it`.
- **A run started later than the first item is still an error** (the channel
  receiver's), windowed or not. Pinned by `a_window_and_the_run_have_to_agree`.
- **A file cut inside its header is skipped in a directory read**, an error when
  named directly (`open_stream`'s `skip_headerless`).
- **A decode error can pre-empt the last good group.** The historical receiver
  reads one group ahead to close a same-time group, so an error arriving as
  that look-ahead aborts before the group before it is delivered. That is the
  receiver's behaviour, not the adapter's.
- Error context always names `arrow_read` / `arrow_write` and the path.

## Deviations

Canonical list: the `# Deviations` block in `arrow/mod.rs` (departures from the
`/new-adapter` conventions, since there is no legacy oracle): `for_each` +
`finally` instead of `for_each_mut`.

## Tests

| File | Gate | Needs |
|---|---|---|
| `tests/arrow_adapter.rs` | `#![cfg(feature = "arrow")]`, `mod compressed` on `arrow-zstd` | nothing |
| `tests/arrow_integrity.rs` | `#![cfg(feature = "arrow")]`, zstd too on `arrow-zstd` | nothing; each read has a time limit. `WF_LIVE_READ_SECS` lengthens the read-while-writing test |
| inline `mod tests` in `arrow/mod.rs` / `arrow/columnar.rs` | feature | nothing |

```bash
cargo test -p wingfoil --features arrow-zstd --test arrow_adapter
cargo test -p wingfoil --features arrow-zstd --test arrow_integrity -- --include-ignored
cargo test -p wingfoil --features arrow --lib adapters::arrow
```

No integration tier and no dedicated workflow (fixture files are the
integration test). Runs in `rust-test.yml`'s `test` job.

## Example

`examples/adapters/arrow/` — target `arrow_adapter`,
`required-features = ["arrow"]`.

## Python

Not bound yet, any of it — follow-up (`/bind-adapter arrow`), deviation register
D32.

## Pre-commit

```bash
cargo fmt --all
cargo lint
cargo lint-all
cargo test -p wingfoil --features arrow-zstd
```
