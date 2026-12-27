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
//! at times of their choosing, and assert exact values. What does not depend on the
//! transport is tested without it, in `record_adapter.rs`.
#![cfg(feature = "ws-record")]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use wingfoil::adapters::record::Direction;
use wingfoil::adapters::ws::record::{
    Manifest, Opened, Record, Recorder, Replay, Session, WsRecordOps, WsReplayOps, manifest,
};
use wingfoil::adapters::ws::{
    WsBackoff, WsConfig, WsDirection, WsMessage, WsRedaction, WsStatus, WsTappedConnection,
    WsTappedSinkOps, ws_connect_tapped,
};
use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor, RunMode};

/// Kept well under nextest's 10s `slow-timeout`.
const RUN_FOR: Duration = Duration::from_millis(600);

/// 2026-01-01T12:00:00Z.
const T0: u64 = 1_767_268_800 * SECOND;
const SECOND: u64 = 1_000_000_000;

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
        .and_then(|r| r.describing(manifest(&config.url)))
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
    let described = opened.manifest().expect("described");
    assert_eq!(described.transport, "ws");
    assert_eq!(described.frames, recorder.frames());
    assert!(described.endpoint.contains("/prices"));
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
            .any(|frame| frame.direction == Direction::Outbound),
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
    let sent: Vec<WsMessage> = recorded
        .iter()
        .filter_map(Record::frame)
        .filter(|frame| frame.direction == Direction::Outbound)
        .map(|frame| frame.clone().try_into().expect("a ws message"))
        .collect();
    assert!(sent.contains(&"***".into()), "{sent:?}");
    assert!(!sent.contains(&r#"{"op":"hello"}"#.into()), "{sent:?}");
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
            Ok(seq) => recorder.ws_message(at(*offset), WsDirection::Inbound, &px(*seq).into()),
            Err(status) => recorder.ws_status(at(*offset), *status),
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

/// A recording some other transport wrote is refused, saying whose it is.
#[test]
fn a_recording_another_transport_wrote_is_refused() {
    let dir = TempDir::new();
    let recorder = Recorder::new(dir.path())
        .and_then(|r| r.describing(Manifest::new("other", "feed.example")))
        .expect("recorder");
    recorder
        .frame(at(0), Direction::Inbound, 0, b"{}")
        .expect("record");

    // Nor can a socket be recorded into a directory described as another's.
    let g = GraphBuilder::new();
    let session = Session::from(recorder.clone());
    let connected = session.connect(&g, "ws://127.0.0.1:1", |_, _| WsRedaction::Keep);
    assert!(connected.is_err_and(|e| e.to_string().contains("`other`")));
    recorder.close().expect("close");

    let why = "written by the `other` transport, not `ws`";
    let err = Session::replay(dir.path()).expect_err("refused at once");
    assert!(err.to_string().contains(why), "{err:#}");

    let opened = open(dir.path());
    let g = GraphBuilder::new();
    let _connection = opened.replay(&g);
    let err = g
        .build()
        .run(opened.run_mode(), opened.run_for())
        .expect_err("refused when the graph starts");
    assert!(format!("{err:#}").contains(why), "{err:#}");
}

/// A frame this binding did not write fails the run rather than being guessed at.
#[test]
fn a_frame_that_is_neither_text_nor_binary_fails_the_run() {
    let dir = TempDir::new();
    let recorder = Recorder::new(dir.path())
        .and_then(|r| r.describing(manifest("ws://feed.example")))
        .expect("recorder");
    recorder
        .frame(at(0), Direction::Inbound, 9, b"{}")
        .expect("record");
    recorder.close().expect("close");
    let opened = open(dir.path());
    let g = GraphBuilder::new();
    let _connection = opened.replay(&g);
    let err = g
        .build()
        .run(opened.run_mode(), opened.run_for())
        .expect_err("refused");
    assert!(format!("{err:#}").contains("tagged 9"), "{err:#}");
}
