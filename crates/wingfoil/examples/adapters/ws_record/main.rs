//! Record a live WebSocket session, then replay it through the same graph.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example ws_record --features ws-record
//! ```
//!
//! Self-contained: it starts a small WebSocket server in-process that publishes
//! made-up prices and hangs up once along the way. The same
//! [`PriceAverage`] runs twice, first on the socket with a recorder on its tap,
//! then on the recording with no socket at all, and the two are compared, times
//! included.
//!
//! The part to copy is [`PriceAverage::from_connection`]: it starts from the
//! three things a connection is (frames, status, a sender), so it does not know
//! which of the two it was given.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use wingfoil::adapters::ws::record::{Manifest, Recorder, Replay, Session};
use wingfoil::adapters::ws::{
    WsBackoff, WsConfig, WsMessage, WsRedaction, WsStatus, WsTappedConnection, WsTappedSinkOps,
};
use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor};

fn main() -> anyhow::Result<()> {
    let dir = TempDir::new();
    let port = start_server()?;

    println!("== live, recording");
    let recorder = Recorder::new(&dir.0)?.describing(
        Manifest::new(format!("ws://127.0.0.1:{port}"))
            .with_ext(serde_json::json!({ "feed": "prices" })),
    )?;
    let live = run(&Session::from(recorder), port)?;

    println!("== replayed");
    let opened = Replay::new(&dir.0).open()?;
    if let Some(manifest) = opened.manifest() {
        println!("recorded: {}", manifest.ext);
    }
    let replayed = run(&Session::from(opened), port)?;

    println!("== same results at the same times: {}", live == replayed);
    anyhow::ensure!(live == replayed, "the replay should match the live run");
    Ok(())
}

/// What the graph computed, and the engine time it did so at.
type Results = Vec<(NanoTime, String)>;

/// Build and run the graph on `session`, live or recorded.
fn run(session: &Session, port: u16) -> anyhow::Result<Results> {
    let g = GraphBuilder::new();
    let config = WsConfig::new(format!("ws://127.0.0.1:{port}"))
        .subscribe(r#"{"op":"subscribe","feed":"prices"}"#)
        .backoff(WsBackoff {
            initial: Duration::from_millis(50),
            ..WsBackoff::default()
        });
    // This feed has no secrets in it. One that did would replace them here.
    let connection = session.connect(&g, config, |_direction, _message| WsRedaction::Keep)?;
    let average = PriceAverage::from_connection(connection);

    // Collected so that `main` can compare two bounded runs; a program that only
    // wanted to show them would stop at the `println!`.
    let results = Rc::new(RefCell::new(Results::new()));
    let (status, prices) = (results.clone(), results.clone());
    let _status = average
        .status
        .with_time()
        .for_each(move |(time, line): &(NanoTime, String)| {
            println!("{line}");
            status.borrow_mut().push((*time, line.clone()));
            Ok(())
        });
    let _prices =
        average
            .prices
            .with_time()
            .for_each(move |(time, lines): &(NanoTime, Burst<String>)| {
                for line in lines.iter() {
                    println!("{line}");
                    prices.borrow_mut().push((*time, line.clone()));
                }
                Ok(())
            });

    g.build().run(
        session.run_mode(),
        session.run_for(RunFor::Duration(Duration::from_millis(500))),
    )?;
    session.close()?;
    Ok(results.take())
}

/// A running average of the price, starting again whenever the feed drops.
struct PriceAverage {
    status: Stream<String>,
    prices: Stream<Burst<String>>,
}

impl PriceAverage {
    fn from_connection(connection: WsTappedConnection) -> Self {
        // Something to send, so the recording has both directions in it. Live it
        // goes to the server; replayed it goes nowhere.
        let _hello = connection
            .status
            .filter_map(|status: &WsStatus| {
                (*status == WsStatus::Connected).then(|| WsMessage::from(r#"{"op":"hello"}"#))
            })
            .ws_send_tapped(&connection.sender);

        let seen = Rc::new(RefCell::new((0.0, 0u32)));
        let reset = seen.clone();
        let status = connection.status.map(move |status: &WsStatus| {
            *reset.borrow_mut() = (0.0, 0);
            match status {
                WsStatus::Connected => "-- connected".to_string(),
                WsStatus::Reconnecting { .. } => "-- dropped".to_string(),
                other => format!("-- {other:?}"),
            }
        });
        let prices = connection
            .messages
            .try_map(move |frames: &Burst<WsMessage>| {
                let mut seen = seen.borrow_mut();
                frames
                    .iter()
                    .map(|frame| {
                        let tick: Tick = serde_json::from_slice(frame.as_bytes())?;
                        let px: f64 = tick.px.parse()?;
                        seen.0 += px;
                        seen.1 += 1;
                        let average = seen.0 / f64::from(seen.1);
                        Ok(format!("#{} px {px:.2} average {average:.2}", tick.seq))
                    })
                    .collect::<anyhow::Result<Burst<String>>>()
            });
        Self { status, prices }
    }
}

/// One frame of the feed: `{"seq":1,"px":"101.5"}`.
#[derive(serde::Deserialize)]
struct Tick {
    seq: u64,
    px: String,
}

/// Three prices per connection. The first connection is then closed, and the
/// second is left open for the run to end on.
fn start_server() -> anyhow::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        let served = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(anyhow::Error::from)
            .and_then(|runtime| runtime.block_on(serve(listener)));
        if let Err(e) = served {
            eprintln!("server: {e}");
        }
    });
    Ok(port)
}

async fn serve(listener: std::net::TcpListener) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let mut seq = 0u64;
    for connection in 0..2 {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        socket.next().await; // the subscription
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            seq += 1;
            let frame = format!(r#"{{"seq":{seq},"px":"{}.5"}}"#, 100 + seq);
            socket.send(TungsteniteMessage::text(frame)).await?;
        }
        // Read what the client sent before hanging up: closing a socket with
        // unread data on it can cost the client the last prices.
        socket.next().await;
        if connection == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            socket.close(None).await?;
        }
        while socket.next().await.is_some() {}
    }
    Ok(())
}

/// Somewhere to record into, removed at the end.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let name = format!("wingfoil-ws-record-example-{}", std::process::id());
        Self(std::env::temp_dir().join(name))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
