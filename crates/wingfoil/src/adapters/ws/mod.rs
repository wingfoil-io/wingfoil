//! ws adapter — a reconnecting WebSocket **client** transport.
//!
//! There is no legacy twin: this is new surface, defined for the streaming
//! venue adapters that normalise into [`market`](crate::trading::market).
//! Those adapters are all the same shape underneath — open a socket, send a
//! subscribe payload, read frames until the venue drops you, back off, connect
//! again, *send the subscribe payload again* — and that loop is where they are
//! most alike and most likely to be got subtly wrong. This module owns it once
//! so each venue crate is left with only its own parsing.
//!
//! It is deliberately **payload-agnostic**: it yields raw [`WsMessage`] frames
//! and knows nothing about JSON, venue envelopes or [`market`](crate::trading::market)
//! types. Layer the parsing above it.
//!
//! # Layering
//!
//! Following the [`lines`](crate::adapters::lines) / [`statistics`](crate::adapters::statistics)
//! pattern, the adapter is *not* in the [`prelude`](crate::prelude). Bring in
//! what you need explicitly:
//!
//! - **Sources** — the free builder functions [`ws_sub`] (frames only) and
//!   [`ws_connect`] (frames + on-graph [`WsStatus`] + an outbound
//!   [`WsSender`]) on a [`GraphBuilder`], and [`ws_connect_tapped`], which is
//!   `ws_connect` plus a [`WsTap`] observing the session (see
//!   [below](#recording-a-session-the-tap)).
//! - **Sink** — the [`WsSinkOps`] extension trait, enabled with
//!   `use wingfoil::adapters::ws::WsSinkOps;`, which pushes graph values out
//!   over the same connection. [`WsTappedSinkOps`] is its twin for a tapped
//!   connection.
//!
//! # Realtime only
//!
//! A live socket has no historical timeline to replay, so both factories
//! **reject [`RunMode::HistoricalFrom`] at wiring** (register B2) rather than
//! deadlocking the run. For a deterministic backtest, record a session and replay
//! the recording: the `record` submodule (feature `ws-record`) does both, through
//! the [`WsTap`] below.
//!
//! # The connection loop
//!
//! One task per source, spawned at graph `start()` (via
//! [`produce_async`](crate::async_source::produce_async), which defers to
//! `source_at_start`), running:
//!
//! 1. **Connect** to [`WsConfig::url`].
//! 2. **Send the connect payloads, in order** — [`WsConfig::subscriptions`]
//!    first, then whatever [`WsConfig::on_connect`] renders for *this* connect.
//!    Both happen on the first connection *and on every reconnection*. This is
//!    the step hand-rolled loops forget: a venue that drops you mid-session
//!    gives you a live socket with no subscriptions on it, and the graph then
//!    sits silent forever looking perfectly healthy.
//!
//!    `subscriptions` is the common case, a payload set fixed at wiring.
//!    `on_connect` is for the two it cannot express — a set that changes while
//!    the graph runs, and an auth frame that has to be signed or timestamped
//!    per connect. Its output goes out after `subscriptions` and **before**
//!    any frame that was queued on [`WsSender`] while the socket was down.
//! 3. **Pump frames** until the socket closes, errors, or goes quiet for
//!    [`WsConfig::idle_timeout`]. `Ping` is answered with `Pong` explicitly (a
//!    `split()` socket does not auto-reply), and [`WsConfig::ping_interval`]
//!    sends our own keepalive.
//! 4. **Back off** ([`WsBackoff`], exponential with optional jitter) and go
//!    back to 1.
//!
//! A drop is **not** an error: it is a [`WsStatus`] transition and a
//! reconnect. The run aborts only when [`WsBackoff::max_attempts`] is set and
//! exhausted — the one way this source ever ends. With the default `None` it
//! retries forever, which is what a long-running trading process wants and
//! what a test must override.
//!
//! An attempt counts as successful once the peer sends its first frame, **not**
//! when the handshake completes. A venue that accepts the upgrade and then
//! closes — a rejected auth, a malformed subscription, an IP ban — would
//! otherwise reset the counter on every cycle, making `max_attempts`
//! unreachable and leaving the loop hammering the venue at
//! [`WsBackoff::initial`] forever.
//!
//! # Status is in-band
//!
//! [`WsStatus`] transitions are multiplexed onto the *same* channel as the
//! frames and split out on the graph, so `Connected` is strictly ordered
//! before the frames that followed it. A separate source could not promise
//! that. Transitions only — a reconnect storm ticks once per state change, not
//! once per cycle.
//!
//! # Credentials
//!
//! Venue URLs carry `?api_key=…` / `wss://user:pass@host` more often than not,
//! so **every** error site formats [`WsConfig::redacted`], never the raw URL.
//! [`redact_url`] masks userinfo and any query value whose key looks secret.
//!
//! [`WsConfig::on_connect`] output is live payload rather than config and can
//! carry the same kind of secret — a signed auth frame, a session token. It is
//! never logged and never placed in an error message, and [`WsConfig`]'s
//! `Debug` prints the closure as `<on_connect>` rather than its contents.
//!
//! # Recording a session: the tap
//!
//! A socket cannot be replayed, but what came over it can, if something wrote it
//! down. [`ws_connect_tapped`] takes a [`WsTap`] — a callback handed every
//! [`WsTapEvent`] with the engine time ([`Ctx::time`]) of the cycle it happened
//! in: each frame received, each frame sent, and each [`WsStatus`] transition.
//! This module only observes. The `record` submodule (feature `ws-record`) is a
//! tap that writes what it sees to disk, and the source that replays it; a caller
//! with a format of its own can write another.
//!
//! **It runs on the graph, not on the socket task.** The times are therefore the
//! clock a replay runs on, not a wall-clock read taken near the socket, and a tap
//! that returns an error aborts the run like any other failing node.
//!
//! **Order.** Everything reaches the one callback synchronously, so it sees one
//! total order with non-decreasing times:
//!
//! - received frames and status transitions in the order the connection produced
//!   them. *Every* transition, where [`WsConnection::status`] keeps only the
//!   last in a cycle, and same-instant frames one by one in burst order;
//! - a received frame before anything the graph sends in reaction to it, even in
//!   the same cycle;
//! - sent frames in the order they were queued.
//!
//! A frame sent in some cycle for an unrelated reason (a timer) and a frame
//! received in that same cycle have no order the graph could know; they share a
//! time, and come out in dispatch order.
//!
//! "Sent" means queued on the connection, which is the last the graph knows of
//! it. A frame queued while the socket is down is reported then, not when a
//! later connect flushes it.
//!
//! **No send can go around it.** [`WsSender::send`] works from any thread and so
//! has no engine time to report. A tapped connection does not hand one out: it
//! gives a [`WsTappedSender`], which stays on the graph thread and wants the
//! cycle's [`Ctx`]. To send from another thread, bring the frames in through a
//! channel source and use [`WsTappedSinkOps::ws_send_tapped`].
//!
//! **Credentials.** This module cannot tell which frames carry a secret, and a
//! bare [`WsTap::new`] callback sees every frame verbatim. Whoever *does* know the
//! protocol, usually the venue adapter built on this one, adds
//! [`WsTap::redact`]. That is a wrapper: it takes ownership of the tap and becomes
//! the only thing that can call it, so once it is on, no frame reaches the
//! callback except through the hook. It also runs *before* any hook added earlier,
//! so an adapter can accept a finished `WsTap` from its own caller, redact on top,
//! and know the caller sees nothing it has not cleaned. (A hook was preferred to
//! letting an adapter filter the connection's streams itself: after the
//! frame/status split those streams no longer carry the order above.) Tap errors
//! name the kind of event, never its contents.
//!
//! **What it does not see, on purpose:**
//!
//! - the payloads this module sends itself on every connect:
//!   [`WsConfig::subscriptions`] and [`WsConfig::on_connect`] output. The
//!   connection task sends them, not the graph, and a replay does not need them:
//!   [`WsStatus::Connected`] marks the point they had all gone out. It also keeps
//!   an auth frame rendered there out of the recording altogether;
//! - control frames (`Ping`/`Pong`/`Close`), which never surface at all;
//! - reliably, [`WsStatus::Failed`]. The error that aborts the run is right behind
//!   it, and the abort wins when both land in one cycle. The run's own error is
//!   the record of that.
//!
//! ```no_run
//! use wingfoil::adapters::ws::{
//!     WsConfig, WsRedaction, WsTap, WsTapEvent, ws_connect_tapped,
//! };
//! use wingfoil::prelude::*;
//!
//! # fn main() -> anyhow::Result<()> {
//! let g = GraphBuilder::new();
//! let tap = WsTap::new(|time, event| {
//!     match event {
//!         WsTapEvent::Message(direction, message) => {
//!             println!("{time:?} {direction:?} {message:?}")
//!         }
//!         WsTapEvent::Status(status) => println!("{time:?} {status:?}"),
//!         _ => {}
//!     }
//!     Ok(())
//! })
//! .redact(|_direction, message| match message.as_text() {
//!     Some(text) if text.contains("\"op\":\"auth\"") => {
//!         WsRedaction::Replace(r#"{"op":"auth"}"#.into())
//!     }
//!     _ => WsRedaction::Keep,
//! });
//!
//! let connection = ws_connect_tapped(
//!     &g,
//!     RunMode::RealTime,
//!     WsConfig::new("wss://example.invalid/stream"),
//!     tap,
//! )?;
//! # let _ = connection;
//! # Ok(())
//! # }
//! ```
//!
//! # TLS
//!
//! `ws://` works with the `ws` feature alone. `wss://` needs `ws-tls`, which
//! adds rustls + the Mozilla root bundle and installs the **ring** provider on
//! first use.
//!
//! # Deviations
//!
//! There is no legacy `ws` adapter, so there is no parity oracle and nothing to
//! deviate *from*. Three departures from the `/new-adapter` conventions are worth
//! naming, because all are deliberate:
//!
//! 1. **[`ws_connect`] returns a [`WsConnection`] struct rather than a
//!    `*_with_status` tuple.** The convention (skill step 8a) assumes two
//!    outputs; this connection has three (frames, status, outbound sender) and
//!    a 3-tuple reads badly at every call site. What the convention is actually
//!    protecting — that the primary factory's signature stays unchanged — holds:
//!    [`ws_sub`] is untouched, and callers who want none of the extras pay
//!    nothing.
//! 2. **[`WsItem`] and [`WsItemOps`] are public despite being plumbing.** The
//!    `#[op(build = …)]` demux impls are public, so their input type cannot be
//!    private. No factory returns a [`WsItem`].
//! 3. **The tap has no Python binding** (register D31): it would run a Python
//!    callable per frame on the graph thread. [`WsConnection`]'s Python face is
//!    unchanged.
//!
//! One thing this adapter does **not** do, and deliberately: it never re-requests
//! anything venue-specific after a reconnect. A [`WsStatus::Connected`]
//! transition is the signal for *your* adapter to re-request a book snapshot —
//! the transport cannot know what a snapshot is. See
//! [`market`](crate::trading::market) for the gap contract on the other side.
//!
//! ```no_run
//! use std::time::Duration;
//! use wingfoil::adapters::ws::{WsConfig, ws_sub};
//! use wingfoil::prelude::*;
//! use wingfoil::{RunFor, RunMode};
//!
//! # fn main() -> anyhow::Result<()> {
//! let g = GraphBuilder::new();
//! let cfg = WsConfig::new("wss://example.invalid/stream")
//!     .subscribe(r#"{"op":"subscribe","args":["trades.BTC-USD"]}"#)
//!     .idle_timeout(Duration::from_secs(30))
//!     .ping_interval(Duration::from_secs(15));
//!
//! let frames = ws_sub(&g, RunMode::RealTime, cfg)?;
//! frames.print().build().run(
//!     RunMode::RealTime,
//!     RunFor::Duration(Duration::from_secs(5)),
//! )?;
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "ws-record")]
pub mod record;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use wingfoil::{NanoTime, RunMode};

use crate::Burst;
use crate::async_source::{RunParams, produce_async};
use crate::fluent::{GraphBuilder, Stream, StreamOps};
use crate::op::{Activation, Ctx, Op, Tick};
use wingfoil_derive::op;

/// Query-parameter keys whose *values* [`redact_url`] masks.
///
/// Matched case-insensitively as substrings, so `apiKey`, `X-MBX-APIKEY` and
/// `signature` are all covered by the stems below.
const SECRET_QUERY_KEYS: &[&str] = &["key", "token", "secret", "sign", "pass", "auth", "cred"];

/// What a mask replaces a secret with, in both userinfo and query values.
const REDACTED: &str = "***";

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// One WebSocket data frame, in either direction.
///
/// Control frames (`Ping`/`Pong`/`Close`) are handled by the connection loop
/// and never surface here — they are transport concerns, not payloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsMessage {
    /// A UTF-8 text frame. Nearly every venue speaks JSON over this.
    Text(String),
    /// A binary frame.
    Binary(Vec<u8>),
}

impl WsMessage {
    /// The frame's bytes, whichever variant it is.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            WsMessage::Text(s) => s.as_bytes(),
            WsMessage::Binary(b) => b,
        }
    }

    /// The frame as text, or `None` if it was binary.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            WsMessage::Text(s) => Some(s),
            WsMessage::Binary(_) => None,
        }
    }
}

/// Only so the engine can hold a value slot before the first tick — an empty
/// text frame is not a meaningful message.
impl Default for WsMessage {
    fn default() -> Self {
        WsMessage::Text(String::new())
    }
}

impl From<String> for WsMessage {
    fn from(s: String) -> Self {
        WsMessage::Text(s)
    }
}

impl From<&str> for WsMessage {
    fn from(s: &str) -> Self {
        WsMessage::Text(s.to_owned())
    }
}

impl From<Vec<u8>> for WsMessage {
    fn from(b: Vec<u8>) -> Self {
        WsMessage::Binary(b)
    }
}

/// The connection's state, as the graph sees it.
///
/// Emitted on **transitions only**, in band with the frames, so a downstream
/// health gate ticks when something actually changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum WsStatus {
    /// Before the first successful connection.
    #[default]
    Disconnected,
    /// The socket is open and every configured and rendered on-connect payload
    /// has been sent.
    Connected,
    /// The socket dropped; `attempt` is the 1-based retry about to be made
    /// after the backoff delay.
    Reconnecting {
        /// 1-based count of consecutive failed connections.
        attempt: u32,
    },
    /// [`WsBackoff::max_attempts`] was exhausted. Terminal — the run aborts
    /// immediately after this transition.
    Failed,
}

/// Exponential reconnect backoff.
///
/// `delay(attempt) = min(initial * multiplier^(attempt-1), max)`, optionally
/// with **equal jitter** — the actual sleep is drawn uniformly from
/// `[delay/2, delay]`. (Not *full* jitter, which would draw from `[0, delay]`
/// and can retry almost immediately.) Jitter is on by default and matters more
/// than it looks:
/// a venue restart disconnects every one of its clients at the same instant,
/// and an unjittered fleet then reconnects in lockstep forever.
#[derive(Clone, Copy, Debug)]
pub struct WsBackoff {
    /// Delay before the first retry.
    pub initial: Duration,
    /// Ceiling for the exponential growth.
    pub max: Duration,
    /// Growth factor per consecutive failure. Values below 1.0 are clamped to
    /// 1.0 at use — a shrinking backoff is always a config mistake.
    pub multiplier: f64,
    /// Draw the sleep from `[delay/2, delay]` instead of using `delay` exactly.
    pub jitter: bool,
    /// Give up after this many consecutive failures, aborting the run.
    /// `None` (the default) retries forever.
    pub max_attempts: Option<u32>,
}

impl Default for WsBackoff {
    fn default() -> Self {
        WsBackoff {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(30),
            multiplier: 2.0,
            jitter: true,
            max_attempts: None,
        }
    }
}

/// How to connect, what to subscribe to, and how to behave when it breaks.
///
/// Build from a URL and refine with the chainable setters:
///
/// ```
/// use std::time::Duration;
/// use wingfoil::adapters::ws::WsConfig;
///
/// let cfg = WsConfig::new("wss://stream.example.com/ws")
///     .subscribe(r#"{"op":"subscribe","args":["book.BTC-USD"]}"#)
///     .idle_timeout(Duration::from_secs(20));
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct WsConfig {
    /// `ws://` or `wss://` endpoint. `wss://` requires the `ws-tls` feature.
    pub url: String,
    /// Payloads sent, in order, immediately after **every** connect —
    /// including reconnects. This is what makes a reconnect actually restore
    /// the feed rather than leaving a silent socket. Sent before
    /// [`Self::on_connect`]'s output.
    pub subscriptions: Vec<WsMessage>,
    /// Rendered fresh after **every** connect — including reconnects — and sent
    /// in order after [`Self::subscriptions`], before any frame queued on
    /// [`WsSender`].
    ///
    /// The escape hatch for a payload that cannot be a constant: a subscription
    /// set the graph updates as instruments are listed and delisted, or a
    /// signed, timestamped auth frame rendered anew for each socket. Called on
    /// the connection task once per successful connect, so it must not block.
    pub on_connect: Option<Arc<dyn Fn() -> Vec<WsMessage> + Send + Sync>>,
    /// Reconnect policy.
    pub backoff: WsBackoff,
    /// Treat the connection as dead if no frame arrives for this long. Venues
    /// commonly stop sending without closing the TCP connection, which no
    /// socket-level error will ever tell you about.
    pub idle_timeout: Option<Duration>,
    /// Send a `Ping` this often to keep intermediaries from reaping the
    /// connection.
    pub ping_interval: Option<Duration>,
    /// Bound on how far the producer may run ahead of the graph, in frames.
    /// `None` (the default) is unbounded, matching the other live `_sub`
    /// sources.
    pub buffer_size: Option<usize>,
}

impl WsConfig {
    /// A config for `url` with default backoff and no subscriptions.
    pub fn new(url: impl Into<String>) -> Self {
        WsConfig {
            url: url.into(),
            subscriptions: Vec::new(),
            on_connect: None,
            backoff: WsBackoff::default(),
            idle_timeout: None,
            ping_interval: None,
            buffer_size: None,
        }
    }

    /// Append a payload to send after every connect.
    pub fn subscribe(mut self, message: impl Into<WsMessage>) -> Self {
        self.subscriptions.push(message.into());
        self
    }

    /// Render payloads at connect time instead of freezing them at wiring.
    ///
    /// `render` runs once per successful connect, after [`Self::subscriptions`]
    /// and before any frame queued on [`WsSender`]. Use it when what has to go
    /// out on connect depends on *when* you connect — a live subscription set,
    /// or an auth frame signed for this attempt — rather than being a constant
    /// fixed at wiring. Because rendered frames follow the static list, a
    /// sequence that has to *precede* it (auth before every subscription) goes
    /// wholly in `render`, with `subscriptions` left empty.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use std::sync::atomic::{AtomicUsize, Ordering};
    /// use wingfoil::adapters::ws::{WsConfig, WsMessage};
    ///
    /// let connects = Arc::new(AtomicUsize::new(0));
    /// let counter = connects.clone();
    /// let cfg = WsConfig::new("wss://stream.example.com/ws").on_connect(move || {
    ///     let nonce = counter.fetch_add(1, Ordering::Relaxed);
    ///     vec![WsMessage::from(format!(r#"{{"op":"auth","nonce":{nonce}}}"#))]
    /// });
    /// ```
    pub fn on_connect(
        mut self,
        render: impl Fn() -> Vec<WsMessage> + Send + Sync + 'static,
    ) -> Self {
        self.on_connect = Some(Arc::new(render));
        self
    }

    /// Replace the reconnect policy.
    pub fn backoff(mut self, backoff: WsBackoff) -> Self {
        self.backoff = backoff;
        self
    }

    /// Reconnect if no frame arrives for `timeout`.
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }

    /// Send a keepalive `Ping` every `interval`.
    pub fn ping_interval(mut self, interval: Duration) -> Self {
        self.ping_interval = Some(interval);
        self
    }

    /// Bound the producer to `frames` ahead of the graph.
    pub fn buffer_size(mut self, frames: usize) -> Self {
        self.buffer_size = Some(frames);
        self
    }

    /// The URL with credentials masked — **the only form that may reach an
    /// error message, a log or a graph abort.**
    pub fn redacted(&self) -> String {
        redact_url(&self.url)
    }
}

/// Hand-written rather than derived: `on_connect` is a closure, which is not
/// `Debug`. It prints as `<on_connect>` instead of being called — its output
/// can carry credentials, and `Debug` is not a place to render those.
impl std::fmt::Debug for WsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsConfig")
            .field("url", &self.url)
            .field("subscriptions", &self.subscriptions)
            .field("backoff", &self.backoff)
            .field("idle_timeout", &self.idle_timeout)
            .field("ping_interval", &self.ping_interval)
            .field("buffer_size", &self.buffer_size)
            .field(
                "on_connect",
                &self.on_connect.as_ref().map(|_| "<on_connect>"),
            )
            .finish()
    }
}

impl From<&str> for WsConfig {
    fn from(url: &str) -> Self {
        WsConfig::new(url)
    }
}

impl From<String> for WsConfig {
    fn from(url: String) -> Self {
        WsConfig::new(url)
    }
}

/// Mask credentials in a WebSocket URL: userinfo and secret-looking query
/// values.
///
/// Deliberately string-level rather than URL-parsing — it must never fail or
/// change the URL's shape, because its only job is to make an error message
/// safe to print. A string with no recognisable `scheme://` still has its query
/// masked; only the userinfo step is skipped, since there is no authority to
/// find one in.
///
/// Masking is **best effort**, not a guarantee: query values are matched
/// against the [`SECRET_QUERY_KEYS`] stems, so a venue that names its signature
/// parameter something short and unguessable (`?s=…`) will not be caught. Treat
/// it as a defence against the common shapes, not a licence to log URLs freely.
pub fn redact_url(url: &str) -> String {
    let (base, query) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (url, None),
    };

    // Userinfo lives between "scheme://" and the next '@' *before* any '/'.
    let masked_base = match base.split_once("://") {
        Some((scheme, rest)) => {
            let authority_end = rest.find('/').unwrap_or(rest.len());
            let (authority, path) = rest.split_at(authority_end);
            match authority.rsplit_once('@') {
                Some((userinfo, host)) => {
                    let user = userinfo.split_once(':').map_or(userinfo, |(u, _)| u);
                    format!("{scheme}://{user}:{REDACTED}@{host}{path}")
                }
                None => base.to_owned(),
            }
        }
        None => base.to_owned(),
    };

    let Some(query) = query else {
        return masked_base;
    };

    let masked_query = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((k, _)) if is_secret_key(k) => format!("{k}={REDACTED}"),
            _ => pair.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("&");

    format!("{masked_base}?{masked_query}")
}

fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    SECRET_QUERY_KEYS.iter().any(|stem| key.contains(stem))
}

/// The backoff sleep before retry number `attempt` (1-based).
///
/// `seed` supplies the jitter draw; the caller passes a wall-clock read, which
/// keeps this a pure function and therefore testable.
fn backoff_delay(backoff: &WsBackoff, attempt: u32, seed: u64) -> Duration {
    let multiplier = backoff.multiplier.max(1.0);
    let exponent = attempt.saturating_sub(1);
    // Saturating: `powi` overflows to +inf long before a real backoff would,
    // and `Duration::from_secs_f64` panics on a non-finite value.
    let grown = backoff.initial.as_secs_f64() * multiplier.powi(exponent.min(64) as i32);
    let capped = grown.min(backoff.max.as_secs_f64());
    let delay = if capped.is_finite() && capped > 0.0 {
        Duration::from_secs_f64(capped)
    } else {
        backoff.max
    };

    if !backoff.jitter {
        return delay;
    }
    // Equal jitter over [delay/2, delay]. A xorshift of the seed is plenty for
    // spreading a reconnect storm and costs no dependency.
    let mut x = seed | 1;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    let fraction = (x % 1_000_000) as f64 / 1_000_000.0;
    delay.mul_f64(0.5 + fraction / 2.0)
}

/// A handle for sending frames out over a live [`ws_connect`] connection.
///
/// Cheap to clone and safe to call from any thread, including a graph cycle:
/// the send is a non-blocking push onto an unbounded queue, never a socket
/// write and never a lock.
///
/// Frames sent while the socket is down are **queued, not dropped**, and go out
/// once the next connect has sent [`WsConfig::subscriptions`] and rendered
/// [`WsConfig::on_connect`], in that order. Anything that must survive a
/// reconnect belongs in one of those instead — the queue replays a message
/// once, not on every reconnect.
#[derive(Clone, Debug)]
pub struct WsSender {
    tx: mpsc::UnboundedSender<WsMessage>,
}

impl WsSender {
    /// Queue `message` for the connection.
    ///
    /// # Errors
    ///
    /// If the connection task has ended (the run finished, or the backoff gave
    /// up), so the frame can never be delivered.
    pub fn send(&self, message: impl Into<WsMessage>) -> Result<()> {
        self.tx
            .send(message.into())
            .map_err(|_| anyhow::anyhow!("ws: send on a closed connection"))
    }
}

// ---------------------------------------------------------------------------
// Tap
// ---------------------------------------------------------------------------

/// Which way a tapped frame travelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsDirection {
    /// Received from the peer.
    Inbound,
    /// Sent by the graph.
    Outbound,
}

/// One thing that happened on a tapped connection. See [`WsTap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WsTapEvent<'a> {
    /// A data frame, received or sent.
    Message(WsDirection, &'a WsMessage),
    /// A session boundary.
    Status(WsStatus),
}

impl WsTapEvent<'_> {
    /// The event's kind, for an error message: never its contents.
    fn kind(&self) -> &'static str {
        match self {
            WsTapEvent::Message(WsDirection::Inbound, _) => "an inbound frame",
            WsTapEvent::Message(WsDirection::Outbound, _) => "an outbound frame",
            WsTapEvent::Status(_) => "a status transition",
        }
    }
}

/// What a [`WsTap::redact`] hook decides about one frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsRedaction {
    /// Nothing secret in it: pass it on as it is.
    Keep,
    /// Pass this on instead, with the same direction and time.
    Replace(WsMessage),
    /// Pass nothing on. The tap never learns there was a frame, so prefer
    /// [`Replace`](Self::Replace) where a recording should show the gap.
    Omit,
}

type TapFn = Box<dyn FnMut(NanoTime, WsTapEvent<'_>) -> Result<()>>;

/// An observer of everything that crosses a [`ws_connect_tapped`] connection,
/// in order and on the graph's clock. The module docs
/// ([Recording a session](self#recording-a-session-the-tap)) say exactly what it
/// sees and what it does not.
///
/// It runs inside the graph's cycle, so it must not block: hand slow I/O to
/// another thread.
pub struct WsTap {
    observe: TapFn,
}

impl WsTap {
    /// Call `observe` with each event and the engine time of its cycle. An
    /// error aborts the run.
    ///
    /// On its own this sees every frame **verbatim, credentials included**; add
    /// [`redact`](Self::redact) wherever the protocol puts secrets in frames.
    pub fn new(observe: impl FnMut(NanoTime, WsTapEvent<'_>) -> Result<()> + 'static) -> Self {
        WsTap {
            observe: Box::new(observe),
        }
    }

    /// Put `redact` between the connection and this tap: from here on, frames
    /// reach it only as `redact` returns them. Status transitions carry no
    /// payload and pass straight through.
    ///
    /// Hooks stack, and **the last one added runs first**, so an earlier hook
    /// sees only what a later one let through.
    pub fn redact(
        self,
        mut redact: impl FnMut(WsDirection, &WsMessage) -> WsRedaction + 'static,
    ) -> Self {
        let mut observe = self.observe;
        WsTap::new(move |time, event| {
            let WsTapEvent::Message(direction, message) = event else {
                return observe(time, event);
            };
            match redact(direction, message) {
                WsRedaction::Keep => observe(time, event),
                WsRedaction::Replace(clean) => {
                    observe(time, WsTapEvent::Message(direction, &clean))
                }
                WsRedaction::Omit => Ok(()),
            }
        })
    }

    fn event(&mut self, time: NanoTime, event: WsTapEvent<'_>) -> Result<()> {
        (self.observe)(time, event)
            .with_context(|| format!("ws: the tap failed on {}", event.kind()))
    }
}

/// The outbound half of a tapped connection: [`WsSender`], but every frame it
/// queues is also reported to the [`WsTap`], at the sending cycle's time.
///
/// Usually driven with [`WsTappedSinkOps::ws_send_tapped`]. It is cheap to
/// clone, and tied to the graph thread, since a send from anywhere else has no
/// engine time:
///
/// ```compile_fail,E0277
/// fn assert_send<T: Send>() {}
/// assert_send::<wingfoil::adapters::ws::WsTappedSender>();
/// ```
#[derive(Clone)]
pub struct WsTappedSender {
    outbound: Outbound,
    tap: Rc<RefCell<WsTap>>,
}

/// Where a [`WsTappedSender`]'s frames go once the tap has been told.
#[derive(Clone)]
enum Outbound {
    /// Out over the socket.
    Socket(WsSender),
    /// Nowhere: the connection is a replayed recording.
    #[cfg(feature = "ws-record")]
    Discard,
}

impl WsTappedSender {
    /// Queue `message` for the connection, and report it to the tap.
    ///
    /// `ctx` is the current cycle's, as handed to an [`Op`] or a
    /// [`custom_node`](GraphBuilder::custom_node).
    ///
    /// # Errors
    ///
    /// As [`WsSender::send`], in which case the tap is not told, since nothing
    /// was sent; or if the tap itself fails.
    pub fn send(&self, ctx: &Ctx<'_>, message: impl Into<WsMessage>) -> Result<()> {
        let message = message.into();
        match &self.outbound {
            Outbound::Socket(sender) => sender.send(message.clone())?,
            #[cfg(feature = "ws-record")]
            Outbound::Discard => {}
        }
        self.tap.borrow_mut().event(
            ctx.time(),
            WsTapEvent::Message(WsDirection::Outbound, &message),
        )
    }
}

/// Wire the node that reports received frames and status transitions.
///
/// It hangs directly off the multiplexed source, because the split into frames
/// and status is where their relative order is lost. That also puts it a layer
/// ahead of anything that could react to a frame, and the engine dispatches
/// layer by layer, so a frame is reported before its replies.
fn tap_items(g: &GraphBuilder, items: &Stream<Burst<WsItem>>, tap: Rc<RefCell<WsTap>>) {
    let slot = items.value_slot();
    let _: Stream<()> = g.custom_node(&[items.upstream()], &[], Activation::NONE, move |ctx| {
        let mut tap = tap.borrow_mut();
        for item in slot.borrow().iter() {
            let event = match item {
                WsItem::Message(message) => WsTapEvent::Message(WsDirection::Inbound, message),
                WsItem::Status(status) => WsTapEvent::Status(*status),
            };
            tap.event(ctx.time(), event)?;
        }
        Ok(Tick::Value(()))
    });
}

// ---------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------

/// Frames and status, multiplexed onto one channel so their relative order
/// survives the trip to the graph.
///
/// Public only because the demultiplexing ops are — [`ws_sub`] and
/// [`ws_connect`] split this apart for you, and neither returns it. Reach for
/// it only if you are wiring the raw source yourself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsItem {
    /// A data frame from the venue.
    Message(WsMessage),
    /// A connection state transition.
    Status(WsStatus),
}

impl Default for WsItem {
    fn default() -> Self {
        WsItem::Status(WsStatus::Disconnected)
    }
}

/// Everything [`ws_connect`] gives you for one connection.
pub struct WsConnection {
    /// The data frames, grouped into a [`Burst`] per graph cycle.
    pub messages: Stream<Burst<WsMessage>>,
    /// Connection state, ticking only on transitions.
    pub status: Stream<WsStatus>,
    /// Outbound half — see [`WsSinkOps::ws_send`] to drive it from the graph.
    pub sender: WsSender,
}

/// Everything [`ws_connect_tapped`] gives you: [`WsConnection`] with a sender
/// that reports to the tap.
pub struct WsTappedConnection {
    /// As [`WsConnection::messages`].
    pub messages: Stream<Burst<WsMessage>>,
    /// As [`WsConnection::status`].
    pub status: Stream<WsStatus>,
    /// Outbound half — see [`WsTappedSinkOps::ws_send_tapped`] to drive it from
    /// the graph.
    pub sender: WsTappedSender,
}

/// Stream frames from a WebSocket endpoint, reconnecting as needed.
///
/// The common case: no status stream, no outbound frames. Use [`ws_connect`]
/// when you need either.
///
/// # Errors
///
/// At wiring time if `run_mode` is [`RunMode::HistoricalFrom`] (a live socket
/// cannot be replayed), or if the graph's tokio runtime cannot be created.
/// Connection failures are *not* wiring errors — they are retried per
/// [`WsBackoff`], and abort the run only once `max_attempts` is exhausted.
pub fn ws_sub(
    g: &GraphBuilder,
    run_mode: RunMode,
    config: impl Into<WsConfig>,
) -> Result<Stream<Burst<WsMessage>>> {
    let (items, _sender) = ws_items(g, run_mode, config.into())?;
    Ok(items.ws_messages())
}

/// Stream frames, connection status, and an outbound sender for one
/// WebSocket connection.
///
/// The status stream is fed in band with the frames, so a `Connected`
/// transition is ordered strictly before the frames that followed it.
///
/// # Errors
///
/// As [`ws_sub`].
pub fn ws_connect(
    g: &GraphBuilder,
    run_mode: RunMode,
    config: impl Into<WsConfig>,
) -> Result<WsConnection> {
    let (items, sender) = ws_items(g, run_mode, config.into())?;
    Ok(WsConnection {
        messages: items.ws_messages(),
        status: items.ws_status(),
        sender,
    })
}

/// [`ws_connect`], with `tap` observing the session: every frame in and out and
/// every status transition, in order, stamped with engine time. See
/// [Recording a session](self#recording-a-session-the-tap).
///
/// # Errors
///
/// As [`ws_sub`]. An error from the tap itself aborts the run.
pub fn ws_connect_tapped(
    g: &GraphBuilder,
    run_mode: RunMode,
    config: impl Into<WsConfig>,
    tap: WsTap,
) -> Result<WsTappedConnection> {
    let (items, sender) = ws_items(g, run_mode, config.into())?;
    Ok(tapped_connection(g, &items, Outbound::Socket(sender), tap))
}

/// A [`WsTappedConnection`] over recorded items instead of a socket. What the
/// graph sends goes to `tap` and no further.
#[cfg(feature = "ws-record")]
fn replayed_connection(
    g: &GraphBuilder,
    items: &Stream<Burst<WsItem>>,
    tap: WsTap,
) -> WsTappedConnection {
    tapped_connection(g, items, Outbound::Discard, tap)
}

/// Split `items` into a connection with `tap` on it. Live and replayed
/// connections share this, so a replay cannot differ in how frames, transitions
/// and sends are ordered.
fn tapped_connection(
    g: &GraphBuilder,
    items: &Stream<Burst<WsItem>>,
    outbound: Outbound,
    tap: WsTap,
) -> WsTappedConnection {
    let tap = Rc::new(RefCell::new(tap));
    tap_items(g, items, tap.clone());
    WsTappedConnection {
        messages: items.ws_messages(),
        status: items.ws_status(),
        sender: WsTappedSender { outbound, tap },
    }
}

/// The multiplexed source every factory is built on.
fn ws_items(
    g: &GraphBuilder,
    run_mode: RunMode,
    config: WsConfig,
) -> Result<(Stream<Burst<WsItem>>, WsSender)> {
    if let RunMode::HistoricalFrom(_) = run_mode {
        anyhow::bail!(
            "ws: RunMode::HistoricalFrom is unsupported — a WebSocket is a \
             live, unbounded, wall-clock-stamped stream with no historical \
             timeline to replay; run it under RunMode::RealTime, or record it \
             and replay the recording (the `ws-record` feature)"
        );
    }
    if config.url.starts_with("wss://") && !cfg!(feature = "ws-tls") {
        anyhow::bail!(
            "ws: {} needs TLS — enable the `ws-tls` feature (wss:// is not \
             supported by `ws` alone)",
            config.redacted()
        );
    }
    if !config.url.starts_with("ws://") && !config.url.starts_with("wss://") {
        anyhow::bail!(
            "ws: {} is not a WebSocket URL — expected a ws:// or wss:// scheme",
            config.redacted()
        );
    }

    let buffer_size = config.buffer_size;
    let (tx, rx) = mpsc::unbounded_channel();
    let stream = produce_async(
        g,
        move |_p: RunParams| async move { Ok(connection_stream(config, rx)) },
        buffer_size,
    )?;
    Ok((stream, WsSender { tx }))
}

/// The connect → subscribe → pump → back off loop, as an async stream of
/// timestamped [`WsItem`]s.
///
/// It ends only by yielding an error (backoff exhausted); every other outcome
/// is a reconnect.
fn connection_stream(
    config: WsConfig,
    mut outbound: mpsc::UnboundedReceiver<WsMessage>,
) -> impl futures::Stream<Item = Result<(NanoTime, WsItem)>> + Send {
    async_stream::stream! {
        install_crypto_provider();
        let mut attempt: u32 = 0;
        // Goes false once every `WsSender` has been dropped — which for
        // `ws_sub` is immediately, since it never hands one out. The select
        // below must then *stop polling* the outbound branch: a closed
        // `recv()` is instantly ready and would otherwise win the race against
        // the socket read on every turn, starving the connection of frames.
        let mut outbound_open = true;
        // The most recent connect failure, so the give-up message can say why.
        // Deliberately uninitialised: both arms of the connect below assign it
        // every time round the loop — `Some(reason)` on failure, `None` on a
        // success, which is what makes "the socket opened each time and then
        // closed" distinguishable from a connect that never landed.
        let mut last_error: Option<String>;

        loop {
            // A failed connect is a retry, not an error, so it is not yielded
            // per attempt — a venue that is down would produce one every
            // backoff interval. But the *reason* is kept: without it the
            // give-up message says only that N attempts failed, which is
            // nearly useless for the thing it is most needed for (telling a
            // DNS failure from a refused port from a TLS handshake error).
            match tokio_tungstenite::connect_async(&config.url).await {
                Err(e) => last_error = Some(e.to_string()),
                Ok((socket, _response)) => {
                // Note what is *not* here: `attempt = 0`. A completed handshake
                // is not yet evidence of a usable connection — see the reset
                // inside the frame branch below.
                last_error = None;
                let (mut write, mut read) = socket.split();

                // Subscribe before announcing Connected, so a downstream
                // that reacts to Connected cannot observe a socket that is
                // open but not yet subscribed.
                //
                // The static list goes first and the rendered payloads are
                // appended after it, which is what keeps an existing config's
                // frame order unchanged. Both are still ahead of the Connected
                // yield and of the queued outbound backlog, which the select
                // loop below only starts draining once this block is done.
                let mut subscribed = true;
                for payload in &config.subscriptions {
                    if write.send(to_tungstenite(payload.clone())).await.is_err() {
                        // A socket that dies mid-subscribe is treated exactly
                        // like a failed connect: fall through to the backoff
                        // and try the whole sequence again.
                        subscribed = false;
                        break;
                    }
                }
                if subscribed && let Some(render) = &config.on_connect {
                    for payload in render() {
                        if write.send(to_tungstenite(payload)).await.is_err() {
                            subscribed = false;
                            break;
                        }
                    }
                }

                if subscribed {
                    yield Ok((NanoTime::now(), WsItem::Status(WsStatus::Connected)));

                    let mut ping = config.ping_interval.map(|d| {
                        let mut interval = tokio::time::interval(d);
                        interval.set_missed_tick_behavior(
                            tokio::time::MissedTickBehavior::Delay,
                        );
                        // The first tick completes immediately; skip it so
                        // we don't ping the instant we connect.
                        interval.reset();
                        interval
                    });
                    let mut idle_deadline =
                        config.idle_timeout.map(|d| tokio::time::Instant::now() + d);

                    loop {
                        tokio::select! {
                            frame = read.next() => {
                                if let Some(d) = config.idle_timeout {
                                    idle_deadline = Some(tokio::time::Instant::now() + d);
                                }
                                // The peer is carrying the session rather than
                                // ending it, so this connection is real — only
                                // now is the retry counter cleared. Resetting
                                // it when `connect_async` returns `Ok` instead
                                // makes `max_attempts` unreachable for a venue
                                // that accepts the upgrade and then closes: a
                                // rejected auth, a bad subscription or an IP
                                // ban all look exactly like that, and each
                                // would spin the loop at `initial` forever.
                                //
                                // `Close` is deliberately *not* in this set. It
                                // is the one frame that means the session is
                                // over, so counting it would reinstate the bug
                                // for any venue that closes politely — which is
                                // most of them.
                                if matches!(
                                    frame,
                                    Some(Ok(TungsteniteMessage::Text(_)
                                        | TungsteniteMessage::Binary(_)
                                        | TungsteniteMessage::Ping(_)
                                        | TungsteniteMessage::Pong(_)))
                                ) {
                                    attempt = 0;
                                }
                                match frame {
                                    Some(Ok(TungsteniteMessage::Text(text))) => {
                                        yield Ok((
                                            NanoTime::now(),
                                            WsItem::Message(WsMessage::Text(
                                                text.as_str().to_owned(),
                                            )),
                                        ));
                                    }
                                    Some(Ok(TungsteniteMessage::Binary(bytes))) => {
                                        yield Ok((
                                            NanoTime::now(),
                                            WsItem::Message(WsMessage::Binary(
                                                bytes.into(),
                                            )),
                                        ));
                                    }
                                    Some(Ok(TungsteniteMessage::Ping(payload))) => {
                                        // A split() socket does not answer
                                        // pings for us.
                                        if write
                                            .send(TungsteniteMessage::Pong(payload))
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    // Pong/Frame carry no payload we expose;
                                    // receiving one still refreshed the idle
                                    // deadline above, which is their purpose.
                                    Some(Ok(_)) => {}
                                    // Keep the reason a live session died, for
                                    // the same purpose the connect error is
                                    // kept: it is what the give-up message has
                                    // to explain.
                                    Some(Err(e)) => {
                                        last_error = Some(e.to_string());
                                        break;
                                    }
                                    None => break,
                                }
                            }
                            outgoing = outbound.recv(), if outbound_open => {
                                match outgoing {
                                    Some(msg) => {
                                        if write.send(to_tungstenite(msg)).await.is_err() {
                                            break;
                                        }
                                    }
                                    // Every WsSender was dropped. The
                                    // connection stays up — a caller that
                                    // never sends is the normal case — but
                                    // this branch is done for good.
                                    None => outbound_open = false,
                                }
                            }
                            _ = async {
                                match ping.as_mut() {
                                    Some(interval) => {
                                        interval.tick().await;
                                    }
                                    None => std::future::pending().await,
                                }
                            } => {
                                if write
                                    .send(TungsteniteMessage::Ping(Default::default()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            _ = async {
                                match idle_deadline {
                                    Some(deadline) => {
                                        tokio::time::sleep_until(deadline).await;
                                    }
                                    None => std::future::pending().await,
                                }
                            } => break,
                        }
                    }
                }
                }
            }

            attempt = attempt.saturating_add(1);
            if let Some(max) = config.backoff.max_attempts
                && attempt > max
            {
                yield Ok((NanoTime::now(), WsItem::Status(WsStatus::Failed)));
                yield Err(match &last_error {
                    Some(reason) => anyhow::anyhow!(
                        "ws: giving up on {} after {} consecutive failed \
                         connections; last error: {}",
                        config.redacted(),
                        max,
                        reason
                    ),
                    // No connect error recorded means the socket kept opening
                    // and then dying — a very different fault, worth saying so.
                    None => anyhow::anyhow!(
                        "ws: giving up on {} after {} consecutive failed \
                         connections; the socket opened each time and then closed",
                        config.redacted(),
                        max
                    ),
                });
                return;
            }

            yield Ok((
                NanoTime::now(),
                WsItem::Status(WsStatus::Reconnecting { attempt }),
            ));
            let delay = backoff_delay(&config.backoff, attempt, u64::from(NanoTime::now()));
            tokio::time::sleep(delay).await;
        }
    }
}

fn to_tungstenite(message: WsMessage) -> TungsteniteMessage {
    match message {
        WsMessage::Text(s) => TungsteniteMessage::Text(s.into()),
        WsMessage::Binary(b) => TungsteniteMessage::Binary(b.into()),
    }
}

/// rustls 0.23 refuses to pick a crypto provider when a process links more
/// than one, and panics at connect time. Installing ring explicitly (and
/// ignoring the error when something already installed one) keeps `wss://`
/// working in a binary that also pulls in `fix` or `web-tls`.
#[cfg(feature = "ws-tls")]
fn install_crypto_provider() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(not(feature = "ws-tls"))]
fn install_crypto_provider() {}

// ---------------------------------------------------------------------------
// Demultiplexing ops
// ---------------------------------------------------------------------------

/// Selects the data frames out of a burst of multiplexed items, preserving the
/// burst.
pub struct WsMessagesOp;

#[op(build = ws_messages)]
impl Op for WsMessagesOp {
    type Cfg = ();
    type State = ();
    type In<'a> = (&'a Burst<WsItem>,);
    type Out = Burst<WsMessage>;
    const ACTIVATION: Activation = Activation::NONE;

    fn cycle(
        _cfg: &mut (),
        _state: &mut (),
        input: (&Burst<WsItem>,),
        _ctx: &mut Ctx<'_>,
    ) -> Result<Tick<Burst<WsMessage>>> {
        let mut out = Burst::new();
        for item in input.0.iter() {
            if let WsItem::Message(m) = item {
                out.push(m.clone());
            }
        }
        Ok(if out.is_empty() {
            Tick::Quiet
        } else {
            Tick::Value(out)
        })
    }
}

/// Selects the status transitions out of a burst of multiplexed items.
///
/// Unlike the frames, status does **not** stay a burst: it is level-triggered
/// state, so the last transition in a cycle is the current one and the
/// intermediate ones are already history by the time the graph sees them.
pub struct WsStatusOp;

#[op(build = ws_status)]
impl Op for WsStatusOp {
    type Cfg = ();
    type State = ();
    type In<'a> = (&'a Burst<WsItem>,);
    type Out = WsStatus;
    const ACTIVATION: Activation = Activation::NONE;

    fn cycle(
        _cfg: &mut (),
        _state: &mut (),
        input: (&Burst<WsItem>,),
        _ctx: &mut Ctx<'_>,
    ) -> Result<Tick<WsStatus>> {
        let latest = input.0.iter().rev().find_map(|item| match item {
            WsItem::Status(s) => Some(*s),
            WsItem::Message(_) => None,
        });
        Ok(match latest {
            Some(s) => Tick::Value(s),
            None => Tick::Quiet,
        })
    }
}

/// Splitting a multiplexed [`WsItem`] stream into its two halves.
///
/// The source factories apply this for you; it is public for the same
/// reason [`WsItem`] is.
pub trait WsItemOps {
    /// Just the data frames, burst preserved.
    fn ws_messages(&self) -> Stream<Burst<WsMessage>>;
    /// Just the connection state, latest-per-cycle.
    fn ws_status(&self) -> Stream<WsStatus>;
}

impl WsItemOps for Stream<Burst<WsItem>> {
    fn ws_messages(&self) -> Stream<Burst<WsMessage>> {
        self.wire(|b, h| b.ws_messages(h))
    }

    fn ws_status(&self) -> Stream<WsStatus> {
        self.wire(|b, h| b.ws_status(h))
    }
}

// ---------------------------------------------------------------------------
// Sink
// ---------------------------------------------------------------------------

/// Sending graph values out over a [`ws_connect`] connection.
///
/// Not in the [`prelude`](crate::prelude) — `use
/// wingfoil::adapters::ws::WsSinkOps;`.
pub trait WsSinkOps {
    /// Queue every value that ticks for delivery on `sender`'s connection.
    ///
    /// The cycle only pushes onto an unbounded queue — the socket write happens
    /// on the connection task — so this never blocks the engine on I/O. It
    /// aborts the run if the connection task has already ended, which for a
    /// live-only adapter means the run is finishing anyway.
    fn ws_send(&self, sender: &WsSender) -> Stream<()>;
}

impl WsSinkOps for Stream<Burst<WsMessage>> {
    fn ws_send(&self, sender: &WsSender) -> Stream<()> {
        let sender = sender.clone();
        self.for_each(move |burst: &Burst<WsMessage>| {
            for message in burst.iter() {
                sender
                    .send(message.clone())
                    .context("ws_send: queueing an outbound frame")?;
            }
            Ok(())
        })
    }
}

impl WsSinkOps for Stream<WsMessage> {
    fn ws_send(&self, sender: &WsSender) -> Stream<()> {
        let sender = sender.clone();
        self.for_each(move |message: &WsMessage| {
            sender
                .send(message.clone())
                .context("ws_send: queueing an outbound frame")
        })
    }
}

/// Sending graph values out over a [`ws_connect_tapped`] connection.
///
/// Not in the [`prelude`](crate::prelude) — `use
/// wingfoil::adapters::ws::WsTappedSinkOps;`.
pub trait WsTappedSinkOps {
    /// [`WsSinkOps::ws_send`], also reporting each frame to the connection's
    /// [`WsTap`] at the time of the cycle that sent it.
    fn ws_send_tapped(&self, sender: &WsTappedSender) -> Stream<()>;
}

impl WsTappedSinkOps for Stream<Burst<WsMessage>> {
    fn ws_send_tapped(&self, sender: &WsTappedSender) -> Stream<()> {
        send_tapped(self, sender, |burst| burst.as_slice())
    }
}

impl WsTappedSinkOps for Stream<WsMessage> {
    fn ws_send_tapped(&self, sender: &WsTappedSender) -> Stream<()> {
        send_tapped(self, sender, std::slice::from_ref)
    }
}

fn send_tapped<T: Clone + Default + 'static>(
    stream: &Stream<T>,
    sender: &WsTappedSender,
    messages: fn(&T) -> &[WsMessage],
) -> Stream<()> {
    let sender = sender.clone();
    let slot = stream.value_slot();
    stream
        .graph()
        .custom_node(&[stream.upstream()], &[], Activation::NONE, move |ctx| {
            for message in messages(&slot.borrow()) {
                sender
                    .send(ctx, message.clone())
                    .context("ws_send_tapped: sending an outbound frame")?;
            }
            Ok(Tick::Value(()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RunFor;

    // The tap, on a scripted session rather than a socket: a historical run, so
    // times are exact. `tests/ws_adapter.rs` covers the real connection.

    type TapLog = Rc<RefCell<Vec<(u64, String)>>>;

    fn describe(event: WsTapEvent<'_>) -> String {
        match event {
            WsTapEvent::Message(WsDirection::Inbound, m) => format!("in {:?}", m.as_text()),
            WsTapEvent::Message(WsDirection::Outbound, m) => format!("out {:?}", m.as_text()),
            WsTapEvent::Status(s) => format!("{s:?}"),
        }
    }

    fn logging_tap(log: &TapLog) -> WsTap {
        let log = log.clone();
        WsTap::new(move |time, event| {
            log.borrow_mut().push((u64::from(time), describe(event)));
            Ok(())
        })
    }

    /// Replay `session` into a tap, replying to each frame `x` with `re:x`.
    /// Returns the frames that were queued for the peer.
    fn run_session(session: Vec<(WsItem, u64)>, tap: WsTap) -> (Result<()>, Vec<WsMessage>) {
        let g = GraphBuilder::new();
        let items = g.replay(
            session
                .into_iter()
                .map(|(item, t)| (item, NanoTime::new(t))),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let tap = Rc::new(RefCell::new(tap));
        tap_items(&g, &items, tap.clone());
        let sender = WsTappedSender {
            outbound: Outbound::Socket(WsSender { tx }),
            tap,
        };
        items
            .ws_messages()
            .map(|burst: &Burst<WsMessage>| {
                burst
                    .iter()
                    .map(|m| format!("re:{}", m.as_text().unwrap_or_default()).into())
                    .collect::<Burst<WsMessage>>()
            })
            .ws_send_tapped(&sender);
        let result = g
            .build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever);
        (result, std::iter::from_fn(|| rx.try_recv().ok()).collect())
    }

    fn text(s: &str) -> WsItem {
        WsItem::Message(s.into())
    }

    fn entries(expected: &[(u64, &str)]) -> Vec<(u64, String)> {
        expected
            .iter()
            .map(|(t, e)| (*t, (*e).to_owned()))
            .collect()
    }

    #[test]
    fn tap_reports_a_session_in_order_with_engine_times() {
        let log = TapLog::default();
        let (result, sent) = run_session(
            vec![
                (WsItem::Status(WsStatus::Connected), 10),
                (text("a"), 20),
                // One instant: a last frame, the drop, and the reconnect. The
                // status stream would keep only the final transition.
                (text("b"), 30),
                (text("c"), 30),
                (WsItem::Status(WsStatus::Reconnecting { attempt: 1 }), 30),
                (WsItem::Status(WsStatus::Connected), 30),
                (text("d"), 30),
            ],
            logging_tap(&log),
        );
        result.expect("the run succeeds");
        assert_eq!(
            *log.borrow(),
            entries(&[
                (10, "Connected"),
                (20, "in Some(\"a\")"),
                (20, "out Some(\"re:a\")"),
                (30, "in Some(\"b\")"),
                (30, "in Some(\"c\")"),
                (30, "Reconnecting { attempt: 1 }"),
                (30, "Connected"),
                (30, "in Some(\"d\")"),
                (30, "out Some(\"re:b\")"),
                (30, "out Some(\"re:c\")"),
                (30, "out Some(\"re:d\")"),
            ])
        );
        let expected: Vec<WsMessage> = ["re:a", "re:b", "re:c", "re:d"].map(Into::into).to_vec();
        assert_eq!(sent, expected, "the peer is sent what the tap was told");
    }

    /// `redact` covers both directions, leaves the wire alone, and runs ahead
    /// of a hook added before it.
    #[test]
    fn redaction_stands_between_the_frames_and_everything_earlier() {
        let log = TapLog::default();
        let seen_by_earlier_hook = Rc::new(RefCell::new(Vec::new()));
        let seen = seen_by_earlier_hook.clone();
        let tap = logging_tap(&log)
            .redact(move |_, message| {
                seen.borrow_mut().push(message.clone());
                WsRedaction::Keep
            })
            .redact(|_, message| match message.as_text() {
                Some(t) if t.contains("drop-me") => WsRedaction::Omit,
                Some(t) if t.contains("hunter2") => {
                    WsRedaction::Replace(t.replace("hunter2", "***").into())
                }
                _ => WsRedaction::Keep,
            });
        let (result, sent) = run_session(
            vec![
                (WsItem::Status(WsStatus::Connected), 1),
                (text("key=hunter2"), 2),
                (text("drop-me hunter2"), 3),
                (text("plain"), 4),
            ],
            tap,
        );
        result.expect("the run succeeds");
        assert_eq!(
            *log.borrow(),
            entries(&[
                (1, "Connected"),
                (2, "in Some(\"key=***\")"),
                (2, "out Some(\"re:key=***\")"),
                (4, "in Some(\"plain\")"),
                (4, "out Some(\"re:plain\")"),
            ])
        );
        assert!(
            !format!("{:?}", seen_by_earlier_hook.borrow()).contains("hunter2"),
            "an earlier hook saw a frame the later one had not cleaned"
        );
        assert!(
            sent.contains(&"re:key=hunter2".into()),
            "redaction is for the tap, not the peer: {sent:?}"
        );
    }

    /// A failing tap aborts the run, saying what it failed on without quoting it.
    #[test]
    fn a_failing_tap_aborts_the_run_with_context() {
        for (direction, kind) in [
            (WsDirection::Inbound, "an inbound frame"),
            (WsDirection::Outbound, "an outbound frame"),
        ] {
            let tap = WsTap::new(move |_, event| match event {
                WsTapEvent::Message(d, _) if d == direction => anyhow::bail!("disk full"),
                _ => Ok(()),
            });
            let (result, _) = run_session(vec![(text("hunter2"), 1), (text("later"), 2)], tap);
            let message = format!("{:#}", result.expect_err("the tap failed"));
            assert!(
                message.contains("disk full") && message.contains(kind),
                "unexpected error: {message}"
            );
            assert!(!message.contains("hunter2"), "leaked a frame: {message}");
        }
    }

    #[test]
    fn redacts_userinfo() {
        assert_eq!(
            redact_url("wss://alice:hunter2@stream.example.com/ws"),
            "wss://alice:***@stream.example.com/ws"
        );
    }

    #[test]
    fn redacts_secret_query_values_only() {
        let redacted = redact_url(
            "wss://s.example.com/ws?symbol=BTC-USD&api_key=abc123&signature=deadbeef&depth=20",
        );
        assert_eq!(
            redacted,
            "wss://s.example.com/ws?symbol=BTC-USD&api_key=***&signature=***&depth=20"
        );
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("deadbeef"));
    }

    #[test]
    fn redaction_is_case_insensitive() {
        assert_eq!(
            redact_url("wss://s.example.com/ws?X-MBX-APIKEY=secretvalue"),
            "wss://s.example.com/ws?X-MBX-APIKEY=***"
        );
    }

    #[test]
    fn redaction_leaves_a_plain_url_alone() {
        let plain = "wss://stream.example.com/ws";
        assert_eq!(redact_url(plain), plain);
    }

    /// The `@` in a *path* must not be mistaken for userinfo — a real venue
    /// path can contain one, and mangling the URL in an error message would
    /// send someone debugging the wrong endpoint.
    #[test]
    fn redaction_ignores_an_at_sign_in_the_path() {
        let url = "wss://stream.example.com/ws/v1@latest";
        assert_eq!(redact_url(url), url);
    }

    #[test]
    fn config_redacts_through_to_the_url() {
        let cfg = WsConfig::new("wss://k:s@example.com/ws?token=xyz");
        assert_eq!(cfg.redacted(), "wss://k:***@example.com/ws?token=***");
        assert!(!cfg.redacted().contains("xyz"));
    }

    /// The closure is not `Debug`, so the impl is hand-written and prints a
    /// placeholder. It never calls the closure: its output can carry
    /// credentials, the same way a URL can.
    #[test]
    fn debug_prints_a_placeholder_for_on_connect() {
        let plain = WsConfig::new("ws://example.com/ws");
        assert!(
            format!("{plain:?}").contains("on_connect: None"),
            "unexpected Debug: {plain:?}"
        );

        let configured = plain.on_connect(|| vec![WsMessage::from("hunter2")]);
        let rendered = format!("{configured:?}");
        assert!(
            rendered.contains(r#"on_connect: Some("<on_connect>")"#),
            "unexpected Debug: {rendered}"
        );
        assert!(
            !rendered.contains("hunter2"),
            "Debug must not render the closure's output: {rendered}"
        );
    }

    /// `Clone` survives the closure because the field is an `Arc`: the clone
    /// shares the handle rather than the payloads.
    #[test]
    fn on_connect_survives_clone() {
        let cfg =
            WsConfig::new("ws://example.com/ws").on_connect(|| vec![WsMessage::from("payload")]);
        let cloned = cfg.clone();
        let render = |config: &WsConfig| (config.on_connect.as_ref().expect("on_connect is set"))();
        assert_eq!(render(&cfg), render(&cloned));
    }

    fn fixed(initial_ms: u64, max_ms: u64, max_attempts: Option<u32>) -> WsBackoff {
        WsBackoff {
            initial: Duration::from_millis(initial_ms),
            max: Duration::from_millis(max_ms),
            multiplier: 2.0,
            jitter: false,
            max_attempts,
        }
    }

    #[test]
    fn backoff_grows_exponentially_and_caps() {
        let b = fixed(100, 800, None);
        assert_eq!(backoff_delay(&b, 1, 0), Duration::from_millis(100));
        assert_eq!(backoff_delay(&b, 2, 0), Duration::from_millis(200));
        assert_eq!(backoff_delay(&b, 3, 0), Duration::from_millis(400));
        assert_eq!(backoff_delay(&b, 4, 0), Duration::from_millis(800));
        // Capped, not grown further.
        assert_eq!(backoff_delay(&b, 5, 0), Duration::from_millis(800));
        assert_eq!(backoff_delay(&b, 50, 0), Duration::from_millis(800));
    }

    /// A huge attempt count must stay finite: `powi` reaches `inf` quickly and
    /// `Duration::from_secs_f64(inf)` panics.
    #[test]
    fn backoff_saturates_instead_of_overflowing() {
        let b = fixed(100, 800, None);
        assert_eq!(backoff_delay(&b, u32::MAX, 0), Duration::from_millis(800));
    }

    #[test]
    fn jitter_stays_within_half_the_delay() {
        let b = WsBackoff {
            jitter: true,
            ..fixed(100, 800, None)
        };
        for seed in 0..1_000u64 {
            let d = backoff_delay(&b, 3, seed);
            assert!(
                d >= Duration::from_millis(200) && d <= Duration::from_millis(400),
                "seed {seed} gave {d:?}, outside [200ms, 400ms]"
            );
        }
    }

    #[test]
    fn jitter_actually_varies() {
        let b = WsBackoff {
            jitter: true,
            ..fixed(100, 800, None)
        };
        let first = backoff_delay(&b, 3, 1);
        assert!(
            (2..500).any(|seed| backoff_delay(&b, 3, seed) != first),
            "jitter produced a constant delay"
        );
    }

    /// A multiplier below 1.0 would otherwise *shrink* the delay on every
    /// failure — the opposite of a backoff.
    #[test]
    fn backoff_multiplier_below_one_is_clamped() {
        let b = WsBackoff {
            multiplier: 0.5,
            ..fixed(100, 800, None)
        };
        assert_eq!(backoff_delay(&b, 5, 0), Duration::from_millis(100));
    }

    #[test]
    fn status_default_is_disconnected() {
        assert_eq!(WsStatus::default(), WsStatus::Disconnected);
    }

    #[test]
    fn message_accessors() {
        assert_eq!(WsMessage::from("hi").as_text(), Some("hi"));
        assert_eq!(WsMessage::from(vec![1u8, 2]).as_text(), None);
        assert_eq!(WsMessage::from("hi").as_bytes(), b"hi");
        assert_eq!(WsMessage::from(vec![1u8, 2]).as_bytes(), &[1, 2]);
    }
}
