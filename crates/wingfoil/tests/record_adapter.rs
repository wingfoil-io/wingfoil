//! Tests for recording a connection and replaying it (`adapters::record`), with
//! no transport involved: everything here is written and read through the neutral
//! API.
//!
//! No service needed, so these are ordinary tier-1 tests:
//!
//! ```sh
//! cargo test -p wingfoil --features record --test record_adapter
//! ```
//!
//! They write a recording by hand, at times of their choosing, and assert exact
//! values. `ws_record_adapter.rs` is the one that compares a live run with its
//! replay.
#![cfg(feature = "record")]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use wingfoil::adapters::record::codec::{MAGIC, VERSION};
use wingfoil::adapters::record::segments::{Recording, hour_of, segment_name};
use wingfoil::adapters::record::{
    Direction, Frame, Manifest, Opened, Record, Recorder, Replay, ReplayError, SessionEvent,
};
use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor, RunMode};

use Direction::{Inbound, Outbound};

/// 2026-01-01T12:00:00Z.
const T0: u64 = 1_767_268_800 * SECOND;
const SECOND: u64 = 1_000_000_000;
const HOUR: u64 = 3_600 * SECOND;

fn at(offset: u64) -> NanoTime {
    NanoTime::new(T0 + offset)
}

/// A directory that removes itself.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wingfoil-record-adapter-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn segment(&self, hour: u64) -> PathBuf {
        self.0.join(segment_name(hour_of(at(hour * HOUR)), 0))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// The graph under test: a toy price feed over neutral records
// ---------------------------------------------------------------------------

/// What a graph computed, and when.
type Log = Rc<RefCell<Vec<(u64, String)>>>;

/// Wire a stateful consumer: a per-session sum of `px` that starts again on a
/// drop.
fn price_feed(records: &Stream<Burst<Record>>) -> Log {
    let log = Log::default();
    let entries = log.clone();
    let sum = RefCell::new(0.0);
    let _ = records
        .with_time()
        .for_each(move |(time, burst): &(NanoTime, Burst<Record>)| {
            let mut entries = entries.borrow_mut();
            let mut sum = sum.borrow_mut();
            let mut frames = 0;
            for record in burst.iter() {
                match record {
                    Record::Frame(frame) => {
                        frames += 1;
                        *sum += price(&frame.payload);
                    }
                    Record::Session { event, .. } => {
                        if *event != SessionEvent::Connected {
                            *sum = 0.0;
                        }
                        entries.push((u64::from(*time), format!("{event:?}")));
                    }
                }
            }
            if frames > 0 {
                entries.push((u64::from(*time), format!("{frames} -> {sum}")));
            }
            Ok(())
        });
    log
}

/// `px` out of `{"seq":1,"px":"101.5"}`.
fn price(payload: &[u8]) -> f64 {
    let value: serde_json::Value =
        serde_json::from_slice(payload).expect("the toy feed sends JSON");
    value["px"].as_str().expect("px").parse().expect("a number")
}

fn px(seq: u64) -> String {
    format!(r#"{{"seq":{seq},"px":"{}.5"}}"#, 100 + seq)
}

/// Run [`price_feed`] over a recording, returning what it computed.
fn replay_prices(opened: &Opened) -> Vec<(u64, String)> {
    let g = GraphBuilder::new();
    let log = price_feed(&opened.records(&g));
    g.build()
        .run(opened.run_mode(), opened.run_for())
        .expect("replay");
    log.take()
}

/// Every record a replay reads, off the graph.
fn records(opened: &Opened) -> anyhow::Result<Vec<Record>> {
    let g = GraphBuilder::new();
    let all = Rc::new(RefCell::new(Vec::new()));
    let sink = all.clone();
    let _ = opened.records(&g).with_time().for_each(
        move |(time, burst): &(NanoTime, Burst<Record>)| {
            for record in burst.iter() {
                assert_eq!(record.time(), *time, "delivered when it was recorded");
                sink.borrow_mut().push(record.clone());
            }
            Ok(())
        },
    );
    g.build().run(opened.run_mode(), opened.run_for())?;
    Ok(all.take())
}

fn records_in(dir: &Path) -> Vec<Record> {
    records(&Replay::new(dir).open().expect("open")).expect("replay")
}

/// Write `session` into `dir`: `Ok` a price frame with that sequence number,
/// `Err` a session event.
fn write(dir: &Path, session: &[(u64, Result<u64, SessionEvent>)]) {
    let recorder = Recorder::new(dir).expect("recorder");
    for (offset, record) in session {
        match record {
            Ok(seq) => recorder.frame(at(*offset), Inbound, 0, px(*seq).as_bytes()),
            Err(event) => recorder.session(at(*offset), *event),
        }
        .expect("record");
    }
    recorder.close().expect("close");
}

const UP: Result<u64, SessionEvent> = Err(SessionEvent::Connected);
const DOWN: Result<u64, SessionEvent> = Err(SessionEvent::Reconnecting { attempt: 1 });

fn expected(entries: &[(u64, &str)]) -> Vec<(u64, String)> {
    entries
        .iter()
        .map(|(offset, entry)| (T0 + offset, (*entry).to_owned()))
        .collect()
}

fn open(dir: &Path) -> Opened {
    Replay::new(dir).open().expect("open")
}

// ---------------------------------------------------------------------------
// The seam a transport is built on
// ---------------------------------------------------------------------------

/// Everything a transport needs of this module, with none in sight: every kind of
/// record in, the same records out, at their times and in their bursts, and a
/// conversion of its own on the way.
#[test]
fn a_transport_can_be_built_on_the_neutral_api() {
    let dir = TempDir::new();
    let recorder = Recorder::new(dir.path())
        .and_then(|r| r.describing(Manifest::new("toy", "tcp://toy.example")))
        .expect("recorder");
    let frame = |offset, direction, tag, payload: &[u8]| {
        Record::Frame(Frame {
            time: at(offset),
            direction,
            tag,
            payload: payload.to_vec(),
        })
    };
    let session = |offset, event| Record::Session {
        time: at(offset),
        event,
    };
    let written = vec![
        session(0, SessionEvent::Connected),
        frame(0, Outbound, 3, b"hello"),
        frame(5, Inbound, 0, b"one"),
        frame(5, Inbound, 200, &[0, 0xff]),
        frame(6, Outbound, 3, b"ack"),
        session(9, SessionEvent::Reconnecting { attempt: 4 }),
        session(10, SessionEvent::Failed),
        session(11, SessionEvent::Disconnected),
    ];
    for record in &written {
        match record {
            Record::Frame(f) => recorder.frame(f.time, f.direction, f.tag, &f.payload),
            Record::Session { time, event } => recorder.session(*time, *event),
        }
        .expect("record");
    }
    recorder.close().expect("close");

    let opened = open(dir.path());
    assert_eq!(opened.manifest().expect("described").transport, "toy");
    assert_eq!(records(&opened).expect("replay"), written);

    // The transport's own items: what it received, by tag and length.
    type Seen = Rc<RefCell<Vec<(NanoTime, Vec<(u8, usize)>)>>>;
    let run = |transport, known: u8| {
        let g = GraphBuilder::new();
        let seen = Seen::default();
        let sink = seen.clone();
        let _ = opened
            .replay_as(&g, transport, move |record| match record {
                Record::Frame(f) if f.is_inbound() => {
                    anyhow::ensure!(f.tag <= known, "tag {} is not mine", f.tag);
                    Ok(Some((f.tag, f.payload.len())))
                }
                _ => Ok(None),
            })
            .with_time()
            .for_each(move |(time, burst): &(NanoTime, Burst<(u8, usize)>)| {
                sink.borrow_mut()
                    .push((*time, burst.iter().copied().collect()));
                Ok(())
            });
        g.build()
            .run(opened.run_mode(), opened.run_for())
            .map(|()| seen.take())
    };
    assert_eq!(
        run("toy", 200).expect("replay"),
        [(at(5), vec![(0, 3), (200, 2)])],
        "one burst, and no tick for an instant with nothing left in it"
    );

    // Its own refusals reach the run, and are not mistaken for damage.
    let err = format!("{:#}", run("toy", 0).expect_err("an unknown tag"));
    assert!(err.contains("tag 200 is not mine"), "{err}");
    assert!(!err.contains("damage"), "{err}");

    // And another transport is kept off it, early or when the graph starts.
    let err = format!("{:#}", run("other", 200).expect_err("refused"));
    assert!(
        err.contains("written by the `toy` transport, not `other`"),
        "{err}"
    );
    opened.accepts_transport("toy").expect("its own");
    assert!(matches!(
        opened.accepts_transport("other"),
        Err(ReplayError::WrongTransport { .. })
    ));
}

// ---------------------------------------------------------------------------
// What a replay delivers, and when
// ---------------------------------------------------------------------------

#[test]
fn a_replay_delivers_bursts_and_boundaries_at_their_recorded_times() {
    let dir = TempDir::new();
    write(
        dir.path(),
        &[
            (0, UP),
            (5, Ok(1)),
            (5, Ok(2)),
            (9, Ok(3)),
            (12, DOWN),
            (40, UP),
            (40, Ok(4)),
        ],
    );
    let opened = open(dir.path());
    assert_eq!((opened.span().start, opened.span().end), (at(0), at(40)));
    assert_eq!(
        replay_prices(&opened),
        expected(&[
            (0, "Connected"),
            (5, "2 -> 204"),
            (9, "1 -> 307.5"),
            (12, "Reconnecting { attempt: 1 }"),
            (40, "Connected"),
            // The last cycle, exactly on the run's bound.
            (40, "1 -> 104.5"),
        ])
    );
}

#[test]
fn a_recording_of_one_record_replays() {
    let dir = TempDir::new();
    write(dir.path(), &[(0, Ok(1))]);
    assert_eq!(
        replay_prices(&open(dir.path())),
        expected(&[(0, "1 -> 101.5")])
    );
}

#[test]
fn a_replay_runs_on_across_an_hour() {
    let dir = TempDir::new();
    write(
        dir.path(),
        &[
            (0, UP),
            (HOUR - 1, Ok(1)),
            (HOUR, Ok(2)),
            // Nothing at all in the hour between.
            (3 * HOUR, Ok(3)),
        ],
    );
    let opened = open(dir.path());
    assert_eq!(opened.segments(), 4);
    assert_eq!(
        replay_prices(&opened),
        expected(&[
            (0, "Connected"),
            (HOUR - 1, "1 -> 101.5"),
            (HOUR, "1 -> 204"),
            (3 * HOUR, "1 -> 307.5"),
        ])
    );
}

/// A bounded buffer smaller than a burst neither deadlocks nor splits it.
#[test]
fn a_small_buffer_changes_nothing() {
    let dir = TempDir::new();
    let session: Vec<_> = (0..200).map(|i| (i / 50, Ok(1))).collect();
    write(dir.path(), &session);
    let small = Replay::new(dir.path())
        .buffer_frames(1)
        .open()
        .expect("open");
    assert_eq!(
        replay_prices(&small),
        expected(&[
            (0, "50 -> 5075"),
            (1, "50 -> 10150"),
            (2, "50 -> 15225"),
            (3, "50 -> 20300"),
        ])
    );
}

#[test]
fn a_window_replays_only_what_it_asked_for() {
    let dir = TempDir::new();
    write(
        dir.path(),
        &[
            (0, UP),
            (1, Ok(1)),
            (HOUR, DOWN),
            (HOUR + 10, UP),
            (HOUR + 20, Ok(2)),
            (HOUR + 30, Ok(3)),
            (HOUR + 40, Ok(4)),
            (2 * HOUR, Ok(5)),
        ],
    );
    // From a connect, to between two frames: exactly that.
    let opened = Replay::new(dir.path())
        .between(at(HOUR + 10), at(HOUR + 35))
        .open()
        .expect("open");
    assert_eq!(opened.segments(), 1, "one hour of three is decompressed");
    let session = expected(&[
        (HOUR + 10, "Connected"),
        (HOUR + 20, "1 -> 102.5"),
        (HOUR + 30, "1 -> 206"),
    ]);
    assert_eq!(replay_prices(&opened), session);

    // From inside the session, even in a later segment: its connect comes too.
    let inside = Replay::new(dir.path())
        .between(at(HOUR + 25), at(HOUR + 35))
        .open()
        .expect("open");
    assert_eq!(replay_prices(&inside), session);
    let later = Replay::new(dir.path())
        .between(at(2 * HOUR), at(3 * HOUR))
        .open()
        .expect("open");
    assert_eq!(later.span().start, at(HOUR + 10));
}

#[test]
fn a_window_with_nothing_in_it_is_refused() {
    let dir = TempDir::new();
    write(dir.path(), &[(100, Ok(1)), (200, Ok(2))]);
    let open = |from, to| Replay::new(dir.path()).between(from, to).open();
    assert!(matches!(
        open(at(2 * HOUR), at(3 * HOUR)),
        Err(ReplayError::NoSegmentsInWindow { .. })
    ));
    assert!(matches!(
        open(at(110), at(190)),
        Err(ReplayError::EmptyWindow { .. })
    ));
}

/// A graph with a timer of its own: the run ends when the recording does, plus
/// the tail, rather than ticking on through empty time.
#[test]
fn a_tail_lets_a_timer_fire_after_the_last_record() {
    let dir = TempDir::new();
    write(dir.path(), &[(0, UP), (100, Ok(1))]);
    for (tail, ticks) in [(0, 2), (100, 3), (250, 4)] {
        let opened = Replay::new(dir.path())
            .tail(Duration::from_nanos(tail))
            .open()
            .expect("open");
        let g = GraphBuilder::new();
        let _records = opened.records(&g);
        let count = g.ticker(Duration::from_nanos(100)).count();
        let mut runner = g.build();
        runner
            .run(opened.run_mode(), opened.run_for())
            .expect("replay");
        assert_eq!(runner.value(&count), ticks, "tail {tail}");
    }
}

#[test]
fn two_recordings_replay_in_one_graph_from_the_earlier_start() {
    let (a, b) = (TempDir::new(), TempDir::new());
    write(a.path(), &[(0, UP), (10, Ok(1)), (30, Ok(2))]);
    write(b.path(), &[(5, UP), (20, Ok(3))]);
    let (a, b) = (open(a.path()), open(b.path()));
    let g = GraphBuilder::new();
    let logs = (price_feed(&a.records(&g)), price_feed(&b.records(&g)));
    g.build().run(a.run_mode(), a.run_for()).expect("replay");
    assert_eq!(logs.0.take(), replay_prices(&a));
    assert_eq!(logs.1.take(), replay_prices(&b));
}

#[test]
fn a_run_mode_that_cannot_replay_it_is_refused_when_the_graph_starts() {
    let dir = TempDir::new();
    write(dir.path(), &[(0, UP), (10, Ok(1))]);
    let opened = open(dir.path());
    for (run_mode, why) in [
        (RunMode::RealTime, "no live timeline"),
        (
            RunMode::HistoricalFrom(at(1)),
            "no later than its first record",
        ),
    ] {
        opened.accepts(run_mode).expect_err("asked early");
        let g = GraphBuilder::new();
        let _records = opened.records(&g);
        let err = g
            .build()
            .run(run_mode, RunFor::Cycles(1))
            .expect_err("refused");
        assert!(format!("{err:#}").contains(why), "{err:#}");
    }
    opened.accepts(opened.run_mode()).expect("its own");
}

// ---------------------------------------------------------------------------
// Recordings that ended badly
// ---------------------------------------------------------------------------

/// Record `frames` prices from `hour` on, flushed as it goes, then cut the
/// segment off: a recorder that was killed.
fn write_torn(dir: &TempDir, hour: u64, frames: u64) {
    let recorder = Recorder::new(dir.path())
        .expect("recorder")
        .flushing_every(Duration::from_nanos(100));
    for i in 0..frames {
        recorder
            .frame(at(hour * HOUR + i), Inbound, 0, px(i).as_bytes())
            .expect("record");
    }
    recorder.close().expect("close");
    let path = dir.segment(hour);
    let bytes = std::fs::read(&path).expect("read");
    std::fs::write(&path, &bytes[..bytes.len() - 10]).expect("truncate");
}

#[test]
fn a_truncated_last_segment_replays_up_to_the_tear() {
    let dir = TempDir::new();
    write_torn(&dir, 0, 1_050);
    let records = records_in(dir.path());
    assert!(
        (1_000..1_050).contains(&records.len()),
        "everything but part of the last flush: {}",
        records.len()
    );
}

/// Killed between creating a segment and writing anything to it.
#[test]
fn an_empty_last_segment_does_not_shorten_the_replay() {
    let dir = TempDir::new();
    write(dir.path(), &[(0, UP), (100, Ok(1))]);
    std::fs::write(dir.segment(1), []).expect("write");
    let opened = open(dir.path());
    assert_eq!(opened.segments(), 2);
    assert_eq!(opened.span().end, at(100));
    assert_eq!(replay_prices(&opened).len(), 2);
}

/// Killed, and restarted into the next hour: the outage is logged, and the
/// replay carries on after it.
#[test]
fn a_restart_after_a_tear_replays_on() {
    let dir = TempDir::new();
    write_torn(&dir, 0, 1_050);
    write(dir.path(), &[(HOUR, UP), (HOUR + 1, Ok(7))]);
    let records = records_in(dir.path());
    assert!(records.len() > 1_000);
    assert_eq!(records.last().expect("some").time(), at(HOUR + 1));
}

#[test]
fn a_hole_is_refused() {
    let dir = TempDir::new();
    write(dir.path(), &[(0, Ok(1)), (HOUR, Ok(2)), (2 * HOUR, Ok(3))]);
    std::fs::remove_file(dir.segment(1)).expect("lose an hour");
    let err = Replay::new(dir.path()).open().expect_err("refused");
    assert!(
        matches!(err, ReplayError::MissingHours { missing: 1, .. }),
        "{err:#?}"
    );
}

/// Damage in the middle is found while replaying, and fails the run.
#[test]
fn damage_fails_the_run() {
    let dir = TempDir::new();
    write(dir.path(), &[(0, Ok(1)), (HOUR, Ok(2)), (2 * HOUR, Ok(3))]);
    let path = dir.segment(1);
    let mut bytes = std::fs::read(&path).expect("read");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&path, bytes).expect("rot");
    let err = records(&open(dir.path())).expect_err("fails");
    assert!(format!("{err:#}").contains("damage"), "{err:#}");
}

#[test]
fn an_unknown_format_version_is_refused() {
    // In a segment. Found while looking for the span, so nothing is readable; and
    // by the run, when an earlier segment is.
    let future = |path: &Path| {
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&(VERSION + 1).to_le_bytes());
        std::fs::write(path, zstd::encode_all(raw.as_slice(), 3).expect("zstd")).expect("write");
    };
    let dir = TempDir::new();
    write(dir.path(), &[(0, Ok(1))]);
    future(&dir.segment(1));
    let err = records(&open(dir.path())).expect_err("refused");
    assert!(
        format!("{err:#}").contains("format version 2, this build reads 1..=1"),
        "{err:#}"
    );
    let opened = Recording::open(&dir.segment(1)).map(|_| ());
    assert!(matches!(
        opened,
        Err(ReplayError::UnsupportedVersion { found: 2, .. })
    ));

    // In the manifest.
    let dir = TempDir::new();
    write(dir.path(), &[(0, Ok(1))]);
    std::fs::write(Manifest::path(dir.path()), r#"{"format_version":2}"#).expect("write");
    let err = Replay::new(dir.path()).open().expect_err("refused");
    assert!(
        matches!(err, ReplayError::UnsupportedVersion { found: 2, .. }),
        "{err:#?}"
    );
}

#[test]
fn a_manifest_carries_the_callers_own_fields_to_the_replay() {
    let dir = TempDir::new();
    let ext = serde_json::json!({"feed": "prices", "depth": 10, "topics": ["a", "b"]});
    let recorder = Recorder::new(dir.path())
        .and_then(|r| r.describing(Manifest::new("toy", "feed.example").with_ext(ext.clone())))
        .expect("recorder");
    recorder
        .frame(at(0), Inbound, 0, px(1).as_bytes())
        .expect("record");
    recorder.close().expect("close");

    let opened = open(dir.path());
    let manifest = opened.manifest().expect("described");
    assert_eq!(manifest.ext, ext);
    assert_eq!(manifest.frames, 1);

    // Unreadable is refused, and absent is fine.
    std::fs::write(Manifest::path(dir.path()), "{not json").expect("corrupt");
    let err = Replay::new(dir.path()).open().expect_err("refused");
    assert!(matches!(err, ReplayError::Manifest { .. }), "{err:#?}");
    std::fs::remove_file(Manifest::path(dir.path())).expect("remove");
    assert_eq!(replay_prices(&open(dir.path())).len(), 1);
}

#[test]
fn a_directory_with_no_recording_in_it_says_so() {
    let dir = TempDir::new();
    let open = || Replay::new(dir.path()).open();
    assert!(matches!(open(), Err(ReplayError::Io { .. })));
    std::fs::create_dir_all(dir.path()).expect("mkdir");
    std::fs::write(dir.path().join("README"), "not a segment").expect("write");
    assert!(matches!(open(), Err(ReplayError::NoSegments { .. })));
    std::fs::write(dir.segment(0), []).expect("write");
    assert!(matches!(open(), Err(ReplayError::NoReadableRecord { .. })));
}
