//! Tests for recording a WebSocket session and replaying it
//! (`adapters::ws::record`).
//!
//! No service needed, so these are ordinary tier-1 tests:
//!
//! ```sh
//! cargo test -p wingfoil --features ws-record --test ws_record_adapter
//! ```
//!
//! Two kinds. The ones at the top record a live session with an in-process server
//! and compare the replay with *what the live graph saw*, times included, since a
//! live run's times are not known in advance. The rest write a recording by hand,
//! at times of their choosing, and assert exact values.
#![cfg(feature = "ws-record")]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use wingfoil::adapters::ws::record::codec::{MAGIC, VERSION};
use wingfoil::adapters::ws::record::segments::{Recording, hour_of, segment_name};
use wingfoil::adapters::ws::record::{
    Manifest, Opened, Record, Recorder, Replay, ReplayError, Session,
};
use wingfoil::adapters::ws::{
    WsBackoff, WsConfig, WsDirection, WsMessage, WsRedaction, WsStatus, WsTappedConnection,
    WsTappedSinkOps, ws_connect_tapped,
};
use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor, RunMode};

use WsDirection::{Inbound, Outbound};

/// Kept well under nextest's 10s `slow-timeout`.
const RUN_FOR: Duration = Duration::from_millis(600);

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
            "wingfoil-ws-record-adapter-{}-{}",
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
// The graph under test: a toy price feed, wired from a connection's three parts
// ---------------------------------------------------------------------------

/// What a graph computed, and when.
type Log = Rc<RefCell<Vec<(u64, String)>>>;

/// Wire a stateful consumer: it says hello on every connect, acknowledges every
/// frame, and keeps a per-session sum of `px` that starts again on a drop.
fn price_feed(connection: &WsTappedConnection) -> Log {
    let log = Log::default();
    let sum = Rc::new(RefCell::new(0.0));

    let _ = connection
        .status
        .filter_map(|status: &WsStatus| {
            (*status == WsStatus::Connected).then(|| WsMessage::from(r#"{"op":"hello"}"#))
        })
        .ws_send_tapped(&connection.sender);
    let _ = connection
        .messages
        .map(|frames: &Burst<WsMessage>| {
            let ack = format!(r#"{{"op":"ack","n":{}}}"#, frames.len());
            WsMessage::from(ack)
        })
        .ws_send_tapped(&connection.sender);

    let (entries, reset) = (log.clone(), sum.clone());
    let _ = connection
        .status
        .with_time()
        .for_each(move |(time, status)| {
            if *status != WsStatus::Connected {
                *reset.borrow_mut() = 0.0;
            }
            entries
                .borrow_mut()
                .push((u64::from(*time), format!("{status:?}")));
            Ok(())
        });
    let entries = log.clone();
    let _ = connection.messages.with_time().for_each(
        move |(time, frames): &(NanoTime, Burst<WsMessage>)| {
            let mut sum = sum.borrow_mut();
            for frame in frames.iter() {
                *sum += price(frame);
            }
            entries
                .borrow_mut()
                .push((u64::from(*time), format!("{} -> {sum}", frames.len())));
            Ok(())
        },
    );
    log
}

/// `px` out of `{"seq":1,"px":"101.5"}`.
fn price(frame: &WsMessage) -> f64 {
    let value: serde_json::Value =
        serde_json::from_slice(frame.as_bytes()).expect("the toy feed sends JSON");
    value["px"].as_str().expect("px").parse().expect("a number")
}

fn px(seq: u64) -> String {
    format!(r#"{{"seq":{seq},"px":"{}.5"}}"#, 100 + seq)
}

/// Run [`price_feed`] over a recording, returning what it computed.
fn replay_prices(opened: &Opened) -> Vec<(u64, String)> {
    let g = GraphBuilder::new();
    let log = price_feed(&opened.replay(&g));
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

// ---------------------------------------------------------------------------
// Live, then replayed
// ---------------------------------------------------------------------------

/// A price server on loopback. Each connection gets three frames, one of them
/// alone and two back to back; the first is then closed once the client has
/// acknowledged something, and later ones are held open.
struct PriceServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
}

impl PriceServer {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = shutdown.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
                let mut connections = 0;
                while !stop.load(Ordering::Relaxed) {
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    if let Ok(Ok((stream, _))) = accept {
                        tokio::spawn(serve(stream, connections));
                        connections += 1;
                    }
                }
            });
        });
        Self { port, shutdown }
    }

    fn config(&self) -> WsConfig {
        WsConfig::new(format!("ws://127.0.0.1:{}/prices", self.port))
            .subscribe(r#"{"op":"subscribe"}"#)
            .backoff(WsBackoff {
                initial: Duration::from_millis(20),
                ..WsBackoff::default()
            })
    }
}

impl Drop for PriceServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

async fn serve(stream: tokio::net::TcpStream, connection: u64) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let _subscribe = socket.next().await;
    let seq = connection * 3;
    let _ = socket.send(TungsteniteMessage::text(px(seq + 1))).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = socket.feed(TungsteniteMessage::text(px(seq + 2))).await;
    let _ = socket
        .send(TungsteniteMessage::binary(px(seq + 3).into_bytes()))
        .await;
    if connection == 0 {
        // The hello, and at least one acknowledgement.
        for _ in 0..2 {
            let _ = socket.next().await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = socket.close(None).await;
    } else {
        while socket.next().await.is_some() {}
    }
}

/// The point of the module: the same wiring, over the same session, live and
/// then replayed, computes the same things at the same times and sends the same
/// frames, across a drop and a reconnect.
#[test]
fn a_replay_computes_what_the_live_run_computed() {
    let dir = TempDir::new();
    let server = PriceServer::start();
    let config = server.config();
    let recorder = Recorder::new(dir.path())
        .and_then(|r| r.describing(Manifest::new(&config.url)))
        .expect("recorder");

    let g = GraphBuilder::new();
    let connection =
        ws_connect_tapped(&g, RunMode::RealTime, config, recorder.tap()).expect("connect");
    let log = price_feed(&connection);
    g.build()
        .run(RunMode::RealTime, RunFor::Duration(RUN_FOR))
        .expect("live run");
    recorder.close().expect("close");
    let live = log.take();

    let sessions = live.iter().filter(|(_, e)| e == "Connected").count();
    assert_eq!(sessions, 2, "it dropped and came back: {live:?}");
    assert!(live.iter().any(|(_, e)| e.starts_with("Reconnecting")));
    assert!(
        live.last().expect("ran").1.ends_with("-> 316.5"),
        "104.5 + 105.5 + 106.5, with the first session's sum gone: {live:?}"
    );

    let opened = Replay::new(dir.path()).open().expect("open");
    let manifest = opened.manifest().expect("described");
    assert_eq!(manifest.frames, recorder.frames());
    assert!(manifest.endpoint.contains("/prices"));
    assert_eq!(replay_prices(&opened), live);

    // And what it sent: a recording *of the replay* is the same recording.
    let again = TempDir::new();
    let second = Recorder::new(again.path()).expect("recorder");
    let g = GraphBuilder::new();
    price_feed(&opened.replay_tapped(&g, second.tap()));
    g.build()
        .run(opened.run_mode(), opened.run_for())
        .expect("replay");
    second.close().expect("close");
    let recorded = records_in(dir.path());
    assert!(
        recorded
            .iter()
            .filter_map(Record::frame)
            .any(|frame| frame.direction == Outbound),
        "the graph's own frames are in there"
    );
    assert_eq!(records_in(again.path()), recorded);
}

/// One program, one switch.
#[test]
fn a_session_records_and_then_replays_through_the_same_call() {
    let dir = TempDir::new();
    let server = PriceServer::start();
    let run = |session: Session| {
        let g = GraphBuilder::new();
        let connection = session
            .connect(&g, server.config(), |_, message| match message.as_text() {
                Some(text) if text.contains("hello") => WsRedaction::Replace("***".into()),
                _ => WsRedaction::Keep,
            })
            .expect("connect");
        let log = price_feed(&connection);
        g.build()
            .run(
                session.run_mode(),
                session.run_for(RunFor::Duration(RUN_FOR)),
            )
            .expect("run");
        session.close().expect("close");
        log.take()
    };

    let live = run(Session::record(dir.path()).expect("record"));
    assert!(live.len() > 4, "{live:?}");
    let session = Session::replay(dir.path()).expect("replay");
    let Session::Replay(opened) = &session else {
        panic!("asked for a replay");
    };
    assert!(opened.manifest().is_some(), "described without being asked");
    let recorded = records(opened).expect("records");
    let sent: Vec<&WsMessage> = recorded
        .iter()
        .filter_map(Record::frame)
        .filter(|frame| frame.direction == Outbound)
        .map(|frame| &frame.message)
        .collect();
    assert!(sent.contains(&&"***".into()), "{sent:?}");
    assert!(!sent.contains(&&r#"{"op":"hello"}"#.into()), "{sent:?}");
    assert_eq!(run(session), live);
}

// ---------------------------------------------------------------------------
// From a recording written by hand
// ---------------------------------------------------------------------------

/// Write `session` into `dir`: `Ok` a price frame with that sequence number,
/// `Err` a transition.
fn write(dir: &Path, session: &[(u64, Result<u64, WsStatus>)]) {
    let recorder = Recorder::new(dir).expect("recorder");
    for (offset, record) in session {
        match record {
            Ok(seq) => recorder.frame(at(*offset), Inbound, &px(*seq).into()),
            Err(status) => recorder.status(at(*offset), *status),
        }
        .expect("record");
    }
    recorder.close().expect("close");
}

const UP: Result<u64, WsStatus> = Err(WsStatus::Connected);
const DOWN: Result<u64, WsStatus> = Err(WsStatus::Reconnecting { attempt: 1 });

fn expected(entries: &[(u64, &str)]) -> Vec<(u64, String)> {
    entries
        .iter()
        .map(|(offset, entry)| (T0 + offset, (*entry).to_owned()))
        .collect()
}

fn open(dir: &Path) -> Opened {
    Replay::new(dir).open().expect("open")
}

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
        let _connection = opened.replay(&g);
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
    let logs = (price_feed(&a.replay(&g)), price_feed(&b.replay(&g)));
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
        let _connection = opened.replay(&g);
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
            .frame(at(hour * HOUR + i), Inbound, &px(i).into())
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
        .and_then(|r| r.describing(Manifest::new("ws://feed.example").with_ext(ext.clone())))
        .expect("recorder");
    recorder
        .frame(at(0), Inbound, &px(1).into())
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
