//! Capture a live WebSocket session to disk, then replay it as a backtest.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example ws_capture --features ws,arrow
//! ```
//!
//! Nothing here is a recorder. A live source is a stream, any sink can write a
//! stream down, and that sink's reader is a historical source of the same type
//! — so a backtest is the same graph with its source swapped. The `arrow` sink
//! is the one to capture with: it writes a batch at least once a second, and a
//! file cut off by a crash still reads back to the last one.
//!
//! The stream to capture is [`ws_items`]: the connection as one stream, frames
//! and status transitions together. Captured apart and replayed by two readers,
//! a `Connected` and the frame that shares its cycle can reach the graph the
//! other way round.
//!
//! The example is self-contained. It starts a small WebSocket server in-process
//! that publishes made-up prices and hangs up once along the way. [`wire`] is
//! the graph under test, and it runs twice: on the socket, with a sink beside
//! it, and then on the file with no socket at all.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use wingfoil::adapters::arrow::{ArrowSinkOps, arrow_read};
use wingfoil::adapters::ws::{
    WsBackoff, WsConfig, WsItem, WsItemOps, WsMessage, WsStatus, ws_items,
};
use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor, RunMode};

/// Prices the server publishes on each of its first two connections.
const PRICES_PER_CONNECTION: usize = 3;

/// What the graph computed, and the engine time it did so at.
type Results = Rc<RefCell<Vec<(NanoTime, String)>>>;

fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("wingfoil_ws_capture_{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let outcome = live_then_replayed(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

fn live_then_replayed(dir: &Path) -> anyhow::Result<()> {
    let capture = dir.join("session.arrows");

    println!("== live, capturing");
    let port = start_server()?;
    let g = GraphBuilder::new();
    let (items, _sender) = ws_items(
        &g,
        RunMode::RealTime,
        WsConfig::new(format!("ws://127.0.0.1:{port}/prices")).backoff(WsBackoff {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(100),
            ..WsBackoff::default()
        }),
    )?;
    // The capture: a sink beside the graph, not in its way. Each row gets a
    // leading `time` column holding the engine time.
    let _capture = items
        .map(|burst| burst.iter().map(Row::from).collect::<Burst<Row>>())
        .arrow_write(&capture)?;
    let live = wire(&items);
    g.build().run(
        RunMode::RealTime,
        RunFor::Duration(Duration::from_millis(1_500)),
    )?;

    println!("== replayed");
    let g = GraphBuilder::new();
    // The swap: the same stream, from the file. Each row is stamped with the
    // `time` it was written at, so the replay runs on the session's clock.
    let items = arrow_read(&g, &capture, |row: &CapturedRow| row.at())?.map(|burst| {
        burst
            .iter()
            .map(CapturedRow::item)
            .collect::<Burst<WsItem>>()
    });
    let replayed = wire(&items);
    g.build()
        .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)?;

    let same = *live.borrow() == *replayed.borrow();
    println!("== same results at the same times: {same}");
    anyhow::ensure!(same, "the replay should match the live run");
    Ok(())
}

/// The graph under test: a running average of the prices, restarted whenever
/// the connection comes back. It is handed a connection and does not know
/// whether that is a socket or a file.
fn wire(items: &Stream<Burst<WsItem>>) -> Results {
    let (messages, status) = (items.ws_messages(), items.ws_status());
    let results = Results::default();
    let average = Rc::new(RefCell::new((0.0_f64, 0_u32)));

    let (seen, restart) = (results.clone(), average.clone());
    let _status = status.with_time().for_each(move |(time, status)| {
        let line = match status {
            WsStatus::Connected => {
                *restart.borrow_mut() = (0.0, 0);
                "-- connected".to_owned()
            }
            WsStatus::Reconnecting { .. } => "-- dropped".to_owned(),
            other => format!("-- {other:?}"),
        };
        println!("{line}");
        seen.borrow_mut().push((*time, line));
        Ok(())
    });

    let seen = results.clone();
    let _prices = messages.with_time().for_each(move |(time, burst)| {
        for message in burst.iter() {
            let Some(price) = message.as_text().and_then(|text| text.parse::<f64>().ok()) else {
                continue;
            };
            let mut average = average.borrow_mut();
            *average = (average.0 + price, average.1 + 1);
            let line = format!(
                "px {price:.2} average {:.2}",
                average.0 / f64::from(average.1)
            );
            println!("{line}");
            seen.borrow_mut().push((*time, line));
        }
        Ok(())
    });

    results
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------
//
// A sink writes structs with named fields, so an item becomes a flat row: plain
// columns that any Arrow or Parquet reader understands.

/// One item, as written: a text frame, or a status transition.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Row {
    /// `frame`, or the status: `connected`, `reconnecting`, `failed`,
    /// `disconnected`.
    kind: String,
    /// The retry, for `reconnecting`.
    attempt: u32,
    /// The payload, for `frame`. This feed is all text; a feed with binary
    /// frames would carry a bytes column as well.
    text: String,
}

impl From<&WsItem> for Row {
    fn from(item: &WsItem) -> Self {
        let (kind, attempt, text) = match item {
            WsItem::Message(message) => ("frame", 0, message.as_text().unwrap_or_default()),
            WsItem::Status(WsStatus::Connected) => ("connected", 0, ""),
            WsItem::Status(WsStatus::Reconnecting { attempt }) => ("reconnecting", *attempt, ""),
            WsItem::Status(WsStatus::Failed) => ("failed", 0, ""),
            WsItem::Status(_) => ("disconnected", 0, ""),
        };
        Row {
            kind: kind.to_owned(),
            attempt,
            text: text.to_owned(),
        }
    }
}

/// The same row read back, naming the sink's `time` column.
#[derive(Clone, Default, Deserialize)]
struct CapturedRow {
    time: i64,
    kind: String,
    attempt: u32,
    text: String,
}

impl CapturedRow {
    fn at(&self) -> NanoTime {
        NanoTime::new(self.time as u64)
    }

    fn item(&self) -> WsItem {
        match self.kind.as_str() {
            "frame" => WsItem::Message(WsMessage::Text(self.text.clone())),
            "connected" => WsItem::Status(WsStatus::Connected),
            "reconnecting" => WsItem::Status(WsStatus::Reconnecting {
                attempt: self.attempt,
            }),
            "failed" => WsItem::Status(WsStatus::Failed),
            _ => WsItem::Status(WsStatus::Disconnected),
        }
    }
}

// ---------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------

/// A stand-in feed: a few prices on each of the first two connections, hanging
/// up after the first so that the session has a reconnect in it.
fn start_server() -> anyhow::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();

    std::thread::Builder::new()
        .name("ws-capture-server".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    eprintln!("server: building runtime: {e}");
                    return;
                }
            };
            runtime.block_on(async move {
                let Ok(listener) = TcpListener::from_std(listener) else {
                    eprintln!("server: adopting listener failed");
                    return;
                };
                let connections = Arc::new(AtomicUsize::new(0));
                while let Ok((stream, _)) = listener.accept().await {
                    let connection = connections.fetch_add(1, Ordering::Relaxed);
                    tokio::spawn(serve_one(stream, connection));
                }
            });
        })
        .map_err(|e| anyhow::anyhow!("spawning the server thread: {e}"))?;

    Ok(port)
}

async fn serve_one(stream: tokio::net::TcpStream, connection: usize) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    if connection < 2 {
        for n in 0..PRICES_PER_CONNECTION {
            let price = 101.5 + (connection * PRICES_PER_CONNECTION + n) as f64;
            let frame = TungsteniteMessage::Text(format!("{price:.2}").into());
            if socket.send(frame).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }
    if connection == 0 {
        // Hang up, so the capture has a reconnect in it.
        let _ = socket.close(None).await;
        return;
    }
    // Stay connected and quiet until the example ends.
    while socket.next().await.is_some() {}
}
