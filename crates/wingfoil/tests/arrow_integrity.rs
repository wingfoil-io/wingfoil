//! What the Arrow reader does with a damaged file: a changed bit is an error, or
//! changes nothing. It never comes back as another value, and never as a hang or
//! the end of the process.
//!
//! Each read runs on a thread that has to report back within a time limit, so a
//! read that hangs fails its test and not the whole job.

#![cfg(feature = "arrow")]

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use arrow_ipc::reader::StreamReader;
use arrow_ipc::writer::{IpcWriteOptions, StreamWriter};
use serde::{Deserialize, Serialize};
use wingfoil::adapters::arrow::{
    ArrowCompression, ArrowReadOptions, ArrowSinkOps, ArrowWriteOptions, CaptureItem,
    arrow_read_capture, arrow_read_with_options, arrow_segments,
};
use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor, RunMode};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Reading {
    seq: u64,
    value: f64,
    note: Option<String>,
}

fn reading(seq: u64) -> Reading {
    Reading {
        seq,
        value: seq as f64 * 0.25,
        note: (!seq.is_multiple_of(3)).then(|| format!("reading {seq} of the capture")),
    }
}

/// A row as it is in the file, with the time column.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Row {
    time: i64,
    seq: u64,
    value: f64,
    note: Option<String>,
}

fn rows(n: u64) -> Vec<Row> {
    (0..n)
        .map(|i| {
            let Reading { seq, value, note } = reading(i);
            Row {
                time: i as i64 * 10,
                seq,
                value,
                note,
            }
        })
        .collect()
}

fn codecs() -> Vec<ArrowCompression> {
    vec![
        ArrowCompression::Uncompressed,
        #[cfg(feature = "arrow-zstd")]
        ArrowCompression::Zstd,
    ]
}

fn ipc_options(compression: ArrowCompression) -> IpcWriteOptions {
    let codec = match compression {
        ArrowCompression::Uncompressed => None,
        #[cfg(feature = "arrow-zstd")]
        ArrowCompression::Zstd => Some(arrow_ipc::CompressionType::ZSTD),
        _ => unreachable!(),
    };
    IpcWriteOptions::default()
        .try_with_compression(codec)
        .unwrap()
}

/// A fresh directory.
fn dir(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("wf_arrowfix_{}_{n}_{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Record `n` readings, ten nanoseconds apart, `batch_size` to a batch.
fn record(path: &Path, n: u64, batch_size: usize, segments: bool, compression: ArrowCompression) {
    let g = GraphBuilder::new();
    let options = ArrowWriteOptions {
        batch_size,
        segments,
        compression,
        ..Default::default()
    };
    let _sink = g
        .replay((0..n).map(|i| (reading(i), NanoTime::new(i * 10))))
        .arrow_write_with_options(path, options)
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();
}

/// The one segment of a capture of `n` readings, closed.
fn closed_segment(
    name: &str,
    n: u64,
    batch_size: usize,
    compression: ArrowCompression,
) -> (PathBuf, PathBuf) {
    let dir = dir(name);
    record(&dir.join("data.arrows"), n, batch_size, true, compression);
    let segment = dir.join("data.000001.arrows");
    assert!(marker(&segment).exists());
    (dir, segment)
}

fn marker(segment: &Path) -> PathBuf {
    let name = segment.file_name().unwrap().to_str().unwrap();
    segment.with_file_name(format!("_{name}.closed"))
}

/// Undo a clean close, as a kill would have: no marker, no end-of-stream.
fn kill(segment: &Path) {
    std::fs::remove_file(marker(segment)).unwrap();
    let bytes = std::fs::read(segment).unwrap();
    std::fs::write(segment, &bytes[..bytes.len() - 8]).unwrap();
}

/// Write a file again with `arrow-ipc` alone, as anything else would write it,
/// and as this adapter did before it had checksums.
fn without_checksums(path: &Path, compression: ArrowCompression) {
    let reader = StreamReader::try_new(File::open(path).unwrap(), None).unwrap();
    let schema = reader.schema();
    let batches: Vec<_> = reader.map(Result::unwrap).collect();
    let file = File::create(path).unwrap();
    let mut writer =
        StreamWriter::try_new_with_options(file, &schema, ipc_options(compression)).unwrap();
    for batch in &batches {
        writer.write(batch).unwrap();
    }
    writer.finish().unwrap();
}

// ---------------------------------------------------------------------------
// Reading, with a time limit
// ---------------------------------------------------------------------------

/// Run `f` on a thread of its own and wait for each thing it reports; a report
/// that does not come in time is a hang.
fn watched<R: Send + 'static>(f: impl FnOnce(&dyn Fn(R)) + Send + 'static) -> Vec<R> {
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        f(&|r| tx.send(r).expect("the watcher outlives the worker"));
    });
    let mut reports = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(report) => reports.push(report),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("read {} did not return within 20 s", reports.len())
            }
        }
    }
    if let Err(panic) = worker.join() {
        std::panic::resume_unwind(panic);
    }
    reports
}

/// Reads files on one async runtime, a graph each: thousands of reads are not to
/// start thousands of runtimes.
struct Reader(tokio::runtime::Runtime);

impl Reader {
    fn new() -> Self {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        Self(runtime.worker_threads(1).build().unwrap())
    }

    fn run<T: Clone + Default + 'static>(
        &self,
        source: impl FnOnce(&GraphBuilder) -> anyhow::Result<Stream<Burst<T>>>,
    ) -> Result<Vec<T>, String> {
        let g = GraphBuilder::new().with_async_runtime(self.0.handle().clone());
        // Not `collapse_accumulate`, which copies the lot on every tick.
        let all = Rc::new(RefCell::new(Vec::new()));
        let into = all.clone();
        let _sink = source(&g)
            .map_err(|e| format!("{e:#}"))?
            .for_each(move |burst: &Burst<T>| {
                into.borrow_mut().extend(burst.iter().cloned());
                Ok(())
            });
        g.build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
            .map_err(|e| format!("{e:#}"))?;
        Ok(all.take())
    }

    fn rows(&self, path: &Path, verify: bool) -> Result<Vec<Row>, String> {
        let options = ArrowReadOptions {
            verify,
            ..Default::default()
        };
        self.run(|g| {
            arrow_read_with_options(g, path, |r: &Row| NanoTime::new(r.time as u64), options)
        })
    }

    fn capture(&self, path: &Path) -> Result<Vec<Row>, String> {
        let items =
            self.run(|g| arrow_read_capture::<Row>(g, path, ArrowReadOptions::default()))?;
        Ok(items.iter().filter_map(CaptureItem::row).cloned().collect())
    }
}

/// One read of one file, within the time limit.
fn read(path: &Path, verify: bool) -> Result<Vec<Row>, String> {
    let path = path.to_path_buf();
    watched(move |report| report(Reader::new().rows(&path, verify)))
        .pop()
        .expect("one report")
}

fn read_error(path: &Path) -> String {
    let error = read(path, true).expect_err("a damaged file does not replay");
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(error.contains(name), "names the file: {error}");
    error
}

// ---------------------------------------------------------------------------
// Flipping bits
// ---------------------------------------------------------------------------

/// SplitMix64: the same bits every run.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }
}

/// How reads of a file with one bit flipped came out.
#[derive(Debug, Default)]
struct Outcomes {
    errors: usize,
    unchanged: usize,
    /// Rows that are the first of the original ones, and not all of them; the
    /// bits that did it.
    short: Vec<u64>,
    altered: Vec<u64>,
}

/// Flip each of `bits` in `file`, one at a time, and read `target` back.
fn flip(file: &Path, target: &Path, bits: Vec<u64>, original: Vec<Row>, how: How) -> Outcomes {
    let (file, target) = (file.to_path_buf(), target.to_path_buf());
    let bytes = std::fs::read(&file).unwrap();
    let results = watched(move |report| {
        let reader = Reader::new();
        let mut open = OpenOptions::new().write(true).open(&file).unwrap();
        for bit in bits {
            let (at, byte) = (bit / 8, bytes[(bit / 8) as usize]);
            let mut put = |byte: u8| {
                open.seek(SeekFrom::Start(at)).unwrap();
                open.write_all(&[byte]).unwrap();
            };
            put(byte ^ (1 << (bit % 8)));
            let result = match how {
                How::Rows => reader.rows(&target, true),
                How::Capture => reader.capture(&target),
            };
            put(byte);
            report((bit, result));
        }
    });
    let mut outcomes = Outcomes::default();
    for (bit, result) in results {
        match result {
            Err(_) => outcomes.errors += 1,
            Ok(rows) if rows == original => outcomes.unchanged += 1,
            Ok(rows) if original.starts_with(&rows) => outcomes.short.push(bit),
            Ok(_) => outcomes.altered.push(bit),
        }
    }
    outcomes
}

#[derive(Clone, Copy)]
enum How {
    /// `arrow_read` on a file.
    Rows,
    /// `arrow_read_capture` on a directory.
    Capture,
}

fn some_bits(file: &Path, n: usize, seed: u64) -> Vec<u64> {
    let bits = std::fs::metadata(file).unwrap().len() * 8;
    let mut random = Random(seed);
    (0..n).map(|_| random.below(bits)).collect()
}

fn every_bit(file: &Path) -> Vec<u64> {
    (0..std::fs::metadata(file).unwrap().len() * 8).collect()
}

/// Not one bit of a closed segment can change without the read failing.
#[test]
fn a_flipped_bit_in_a_closed_segment_is_an_error() {
    for compression in codecs() {
        let (dir, segment) = closed_segment("closed", 200, 40, compression);
        assert_eq!(read(&segment, true).unwrap(), rows(200));
        let bits = some_bits(&segment, 600, 1);
        let read = flip(&segment, &segment, bits, rows(200), How::Rows);
        let bits = some_bits(&segment, 200, 2);
        let capture = flip(&segment, &dir, bits, rows(200), How::Capture);
        println!("{compression:?}: read {read:?}, capture {capture:?}");
        assert_eq!((read.errors, capture.errors), (600, 200));
    }
}

/// Every bit of a small one. Ten times what the rest of the file takes, so not
/// by default: `cargo test ... -- --ignored`.
#[test]
#[ignore = "slow: reads a file once for every bit in it"]
fn every_flipped_bit_in_a_closed_segment_is_an_error() {
    for compression in codecs() {
        // Enough rows to a batch that zstd compresses them rather than storing
        // them as they are.
        let (_, segment) = closed_segment("closed_all", 60, 30, compression);
        let bits = every_bit(&segment);
        let trials = bits.len();
        let outcomes = flip(&segment, &segment, bits, rows(60), How::Rows);
        println!("{compression:?}: {trials} bits, {outcomes:?}");
        assert_eq!(outcomes.errors, trials);
    }
}

/// Where the length word of a file's last batch is, in bits.
fn last_length_word(file: &Path) -> std::ops::Range<u64> {
    let starts = message_starts(&std::fs::read(file).unwrap());
    let last = starts[starts.len() - 2] as u64;
    (last + 4) * 8..(last + 8) * 8
}

/// Nothing vouches for the length of a file that was not closed, so one thing is
/// left that cannot be told from a kill: damage to the length word of its last
/// batch, making it run past the end. That batch is then dropped. No bit makes a
/// row come back different.
fn check_unclosed(file: &Path, target: &Path, bits: Vec<u64>, original: Vec<Row>, how: How) {
    let last = last_length_word(file);
    let trials = bits.len();
    let outcomes = flip(file, target, bits, original, how);
    println!("{trials} trials, {outcomes:?}");
    assert_eq!(outcomes.altered, Vec::<u64>::new());
    assert!(
        outcomes.short.iter().all(|bit| last.contains(bit)),
        "{last:?}: {outcomes:?}"
    );
}

#[test]
fn a_flipped_bit_in_an_unclosed_file_never_alters_a_row() {
    for compression in codecs() {
        let (dir, killed) = closed_segment("killed", 200, 40, compression);
        kill(&killed);
        let mut bits = some_bits(&killed, 400, 3);
        // And the one place where a flip can lose rows quietly, with the marker
        // before it.
        let last = last_length_word(&killed);
        bits.extend(last.start - 32..last.end);
        check_unclosed(&killed, &killed, bits, rows(200), How::Rows);
        let bits = some_bits(&killed, 150, 4);
        check_unclosed(&killed, &dir, bits, rows(200), How::Capture);

        let plain = dir.join("plain").with_extension("arrows");
        record(&plain, 200, 40, false, compression);
        let bits = some_bits(&plain, 400, 5);
        check_unclosed(&plain, &plain, bits, rows(200), How::Rows);
    }
}

/// As `every_flipped_bit_in_a_closed_segment_is_an_error`, and as slow.
#[test]
#[ignore = "slow: reads a file once for every bit in it"]
fn no_flipped_bit_in_an_unclosed_file_alters_a_row() {
    for compression in codecs() {
        let (_, killed) = closed_segment("killed_all", 60, 30, compression);
        kill(&killed);
        let bits = every_bit(&killed);
        check_unclosed(&killed, &killed, bits, rows(60), How::Rows);
    }
}

/// A file with no checksums can come back with other values in it; there is
/// nothing to know them by. But it does come back.
#[test]
fn a_flipped_bit_in_a_file_without_checksums_never_hangs_the_read() {
    for compression in codecs() {
        let path = dir("foreign").join("foreign.arrows");
        record(&path, 60, 20, false, compression);
        without_checksums(&path, compression);
        assert_eq!(read(&path, true).unwrap(), rows(60));
        // Half of them in the metadata, which is where the lengths are.
        let bytes = std::fs::read(&path).unwrap();
        let mut bits = some_bits(&path, 400, 6);
        let mut random = Random(7);
        for start in message_starts(&bytes) {
            let len = u32::from_le_bytes(bytes[start + 4..start + 8].try_into().unwrap());
            let bits_in_head = (u64::from(len) + 8) * 8;
            bits.extend((0..200).map(|_| start as u64 * 8 + random.below(bits_in_head)));
        }
        let trials = bits.len();
        let outcomes = flip(&path, &path, bits, rows(60), How::Rows);
        println!(
            "{compression:?}: {trials} trials, {} errors, {} unchanged, {} short, {} altered",
            outcomes.errors,
            outcomes.unchanged,
            outcomes.short.len(),
            outcomes.altered.len()
        );
    }
}

/// What `verify: false` gives up: the same flip is an error with it and another
/// value without.
#[test]
fn without_verify_an_altered_value_is_not_noticed() {
    let (_, segment) = closed_segment("unverified", 10, 5, ArrowCompression::Uncompressed);
    let mut bytes = std::fs::read(&segment).unwrap();
    let value = reading(7).value.to_le_bytes();
    let at = (0..bytes.len() - 8)
        .find(|&i| bytes[i..i + 8] == value)
        .unwrap();
    bytes[at + 6] ^= 1;
    std::fs::write(&segment, bytes).unwrap();

    let error = read_error(&segment);
    assert!(error.contains("does not match its checksum"), "{error}");
    let altered = read(&segment, false).unwrap();
    assert_eq!(altered.len(), 10);
    assert_ne!(altered, rows(10));
}

// ---------------------------------------------------------------------------
// The ways a length can be wrong
// ---------------------------------------------------------------------------

/// Where each message of a stream file starts, and then where they end.
fn message_starts(bytes: &[u8]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at < bytes.len() && bytes[at + 4..at + 8] != [0; 4] {
        starts.push(at);
        let meta = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let message = arrow_ipc::root_as_message(&bytes[at + 8..at + 8 + meta]).unwrap();
        at += 8 + meta + message.bodyLength() as usize;
    }
    starts.push(at);
    starts
}

/// Replace the one place in message `i`'s metadata that holds `from`.
fn patch(bytes: &mut [u8], i: usize, from: i64, to: i64) {
    let start = message_starts(bytes)[i];
    let meta = u32::from_le_bytes(bytes[start + 4..start + 8].try_into().unwrap()) as usize;
    let at = (start + 8..start + 8 + meta - 8)
        .find(|&at| bytes[at..at + 8] == from.to_le_bytes())
        .unwrap_or_else(|| panic!("{from} is not in the metadata of message {i}"));
    bytes[at..at + 8].copy_from_slice(&to.to_le_bytes());
}

fn body_length(bytes: &[u8], i: usize) -> i64 {
    let start = message_starts(bytes)[i];
    arrow_ipc::root_as_message(&bytes[start + 8..])
        .unwrap()
        .bodyLength()
}

/// Three batches of eight rows, each three kilobytes: with and without
/// checksums, since it is not checksums that these are to depend on.
fn three_batches() -> Vec<PathBuf> {
    let write = |name: &str| {
        let path = dir("lengths").join(name);
        let g = GraphBuilder::new();
        let options = ArrowWriteOptions {
            batch_size: 8,
            ..Default::default()
        };
        let _sink = g
            .replay((0..24u64).map(|i| {
                let note = Some("x".repeat(3_000));
                (
                    Reading {
                        note,
                        ..reading(i + 1)
                    },
                    NanoTime::new(i),
                )
            }))
            .arrow_write_with_options(&path, options)
            .unwrap();
        g.build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
            .unwrap();
        path
    };
    let (summed, plain) = (write("summed.arrows"), write("plain.arrows"));
    without_checksums(&plain, ArrowCompression::Uncompressed);
    assert_eq!(read(&plain, true).unwrap(), read(&summed, true).unwrap());
    vec![summed, plain]
}

/// This panicked the thread decoding it, and the run waited for that thread for
/// ever.
#[test]
fn a_body_length_too_short_is_an_error_not_a_hang() {
    for path in three_batches() {
        let mut bytes = std::fs::read(&path).unwrap();
        let body = body_length(&bytes, 2);
        let start = message_starts(&bytes)[2];
        patch(&mut bytes, 2, body, body - 8);
        std::fs::write(&path, bytes).unwrap();
        let error = read_error(&path);
        assert!(
            error.contains(&format!("the message at byte {start} ")),
            "{error}"
        );
    }
}

/// This lost the batch after it, and the replay succeeded.
#[test]
fn a_body_length_that_takes_in_the_next_batch_is_an_error_not_a_lost_batch() {
    for path in three_batches() {
        let mut bytes = std::fs::read(&path).unwrap();
        let body = body_length(&bytes, 1);
        let starts = message_starts(&bytes);
        let next = (starts[3] - starts[2]) as i64;
        patch(&mut bytes, 1, body, body + next);
        std::fs::write(&path, bytes).unwrap();
        let error = read_error(&path);
        assert!(
            error.contains(&format!("the message at byte {} ", starts[1])),
            "{error}"
        );
    }
}

/// Some of these asked for petabytes, and the process was gone.
#[test]
fn a_huge_claimed_length_is_an_error_not_an_abort() {
    for path in three_batches() {
        let whole = std::fs::read(&path).unwrap();
        let start = message_starts(&whole)[1];
        let body = body_length(&whole, 1);
        let mut damaged = Vec::new();
        for huge in [i64::MAX, 1 << 50, 1 << 40, -1, i64::MIN] {
            // The body, and the row counts (the batch's own and its columns').
            for from in [body, 8] {
                let mut bytes = whole.clone();
                patch(&mut bytes, 1, from, huge);
                damaged.push(bytes);
            }
        }
        for huge in [i32::MAX, -2, i32::MIN] {
            let mut bytes = whole.clone();
            bytes[start + 4..start + 8].copy_from_slice(&huge.to_le_bytes());
            damaged.push(bytes);
        }
        for bytes in damaged {
            std::fs::write(&path, bytes).unwrap();
            read_error(&path);
        }
    }
}

/// The size a compressed buffer claims is allocated before it is decompressed.
#[cfg(feature = "arrow-zstd")]
#[test]
fn a_huge_claimed_uncompressed_size_is_an_error_not_an_abort() {
    let path = dir("claimed").join("claimed.arrows");
    record(&path, 300, 100, false, ArrowCompression::Zstd);
    without_checksums(&path, ArrowCompression::Zstd);
    let whole = std::fs::read(&path).unwrap();
    let starts = message_starts(&whole);
    let body = starts[2] - body_length(&whole, 1) as usize;
    // A column of a hundred eight-byte values.
    let at = (body..starts[2])
        .step_by(8)
        .find(|&at| whole[at..at + 8] == 800i64.to_le_bytes())
        .unwrap();
    for claimed in [i64::MAX, 1 << 50, 1 << 40, 1 << 33, 801, 799, -2, i64::MIN] {
        let mut bytes = whole.clone();
        bytes[at..at + 8].copy_from_slice(&claimed.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        read_error(&path);
    }
}

// ---------------------------------------------------------------------------
// Markers, and files from before checksums
// ---------------------------------------------------------------------------

/// A capture written before there were checksums, in its file or its marker,
/// reads as it always did.
#[test]
fn a_capture_from_before_checksums_still_reads() {
    let (dir, segment) = closed_segment("old", 50, 20, ArrowCompression::Uncompressed);
    let before = arrow_segments(&dir).unwrap();
    without_checksums(&segment, ArrowCompression::Uncompressed);
    let bytes = std::fs::metadata(&segment).unwrap().len();
    std::fs::write(
        marker(&segment),
        format!("end=490\nbytes={bytes}\nlast_row=490\n"),
    )
    .unwrap();
    assert_eq!(arrow_segments(&dir).unwrap(), before);
    assert_eq!(read(&dir, true).unwrap(), rows(50));
    assert_eq!(Reader::new().capture(&dir).unwrap(), rows(50));
}

/// A marker that has changed is not believed, whatever it now says; the segment
/// is then one that was cut off.
#[test]
fn a_flipped_bit_in_a_marker_is_not_believed() {
    let (dir, segment) = closed_segment("marker", 10, 5, ArrowCompression::Uncompressed);
    let marker = marker(&segment);
    let whole = std::fs::read(&marker).unwrap();
    assert!(arrow_segments(&dir).unwrap()[0].closed.is_some());
    for bit in 0..whole.len() * 8 {
        let mut bytes = whole.clone();
        bytes[bit / 8] ^= 1 << (bit % 8);
        std::fs::write(&marker, bytes).unwrap();
        assert_eq!(arrow_segments(&dir).unwrap()[0].closed, None, "bit {bit}");
    }
}

/// Batches that are each what was written, but not where: only the digest of the
/// whole file knows.
#[test]
fn two_batches_swapped_in_a_closed_segment_are_an_error() {
    #[derive(Clone, Default, Serialize, Deserialize)]
    struct Same {
        n: u64,
    }
    let dir = dir("swapped");
    let g = GraphBuilder::new();
    let options = ArrowWriteOptions {
        batch_size: 1,
        segments: true,
        time_column: Some("at".to_owned()),
        ..Default::default()
    };
    // One time, so that the order of the rows is not out of order.
    let _sink = g
        .replay((0..2).map(|n| (Same { n }, NanoTime::new(5))))
        .arrow_write_with_options(dir.join("data.arrows"), options)
        .unwrap();
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
        .unwrap();
    let segment = dir.join("data.000001.arrows");
    let bytes = std::fs::read(&segment).unwrap();
    let at = message_starts(&bytes);
    let swapped = [
        &bytes[..at[1]],
        &bytes[at[2]..at[3]],
        &bytes[at[1]..at[2]],
        &bytes[at[3]..],
    ]
    .concat();
    std::fs::write(&segment, swapped).unwrap();
    let error = Reader::new()
        .run(|g| arrow_read_capture::<Same>(g, &dir, ArrowReadOptions::default()))
        .map(drop)
        .expect_err("the segment is not what was closed");
    assert!(error.contains("do not match the digest"), "{error}");
}

// ---------------------------------------------------------------------------
// Reading what is still being written
// ---------------------------------------------------------------------------

/// A healthy capture is never called damaged, whatever a writer is in the middle
/// of when the reader looks. Reads for `WF_LIVE_READ_SECS`, by default 2.
#[test]
fn a_capture_being_written_never_reads_as_damaged() {
    let seconds = std::env::var("WF_LIVE_READ_SECS").map_or(2, |s| s.parse().unwrap());
    for flush_every_tick in [true, false] {
        let dir = dir("live");
        let target = dir.join("data.arrows");
        let until = Instant::now() + Duration::from_secs(seconds);
        let writer = std::thread::spawn(move || {
            let mut runs = 0;
            while Instant::now() < until {
                let g = GraphBuilder::new();
                let options = ArrowWriteOptions {
                    flush_every_tick,
                    batch_size: 50,
                    segments: true,
                    ..Default::default()
                };
                // Wide enough that a batch takes several writes.
                let _sink = g
                    .ticker(Duration::from_micros(20))
                    .count()
                    .map(|&n| Reading {
                        note: Some("y".repeat(n as usize % 20_000)),
                        ..reading(n)
                    })
                    .arrow_write_with_options(&target, options)
                    .unwrap();
                g.build()
                    .run(
                        RunMode::RealTime,
                        RunFor::Duration(Duration::from_millis(400)),
                    )
                    .unwrap();
                runs += 1;
            }
            runs
        });
        let (mut listed, mut replayed, mut rows) = (0, 0, 0);
        while !writer.is_finished() {
            match arrow_segments(&dir) {
                Ok(segments) if segments.is_empty() => continue,
                Ok(_) => listed += 1,
                // Before the first file is there.
                Err(e) if format!("{e:#}").contains("no .arrows files") => continue,
                Err(e) => panic!("listing {listed}: {e:#}"),
            }
            rows += Reader::new()
                .capture(&dir)
                .unwrap_or_else(|e| panic!("replay {replayed}: {e}"))
                .len();
            replayed += 1;
        }
        let runs = writer.join().unwrap();
        println!(
            "per tick {flush_every_tick}: {runs} segments, {listed} listings, \
             {replayed} replays of {rows} rows, no errors"
        );
        assert!(replayed > 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
