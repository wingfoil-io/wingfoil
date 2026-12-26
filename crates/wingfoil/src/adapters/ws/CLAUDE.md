# ws adapter (wingfoil)

`src/adapters/ws/mod.rs`, features `ws` (+ `ws-tls` for `wss://`, + `ws-record`
for the `record/` submodule). **No legacy twin** — wingfoil-only, like `lines`
and `market`.

A reconnecting WebSocket **client** transport. Not to be confused with
[`web`](../web/CLAUDE.md), which is the WebSocket *server* a browser connects
to; the two share `tokio-tungstenite` and nothing else.

## What it is for

Every streaming venue adapter (Binance, Coinbase, Bybit, …) needs the same
loop: connect, send a subscribe payload, read frames until the venue drops you,
back off, connect again, **send the subscribe payload again**. This module owns
that loop so each out-of-tree venue crate is left with only its own parsing.

It is deliberately payload-agnostic — it yields raw [`WsMessage`] frames and
knows nothing about JSON, venue envelopes or `market` types. It is the
transport half of the story whose vocabulary half is
[`market`](../market/CLAUDE.md).

## Entry points

| Item | Kind | Notes |
|---|---|---|
| `ws_sub(g, run_mode, cfg)` | source | `Result<Stream<Burst<WsMessage>>>` — frames only |
| `ws_connect(g, run_mode, cfg)` | source | `Result<WsConnection>` — `.messages`, `.status`, `.sender` |
| `ws_connect_tapped(g, run_mode, cfg, tap)` | source | `Result<WsTappedConnection>` — as `ws_connect`, but `.sender` is a `WsTappedSender` and a `WsTap` sees the session |
| `WsTap::new(callback)` + `.redact(hook)` | tap | callback is `FnMut(NanoTime, WsTapEvent) -> Result<()>`; hook returns a `WsRedaction` |
| `WsTappedSinkOps::ws_send_tapped(&sender)` | sink trait | `ws_send` for a tapped connection, on both stream shapes |
| `WsConfig::new(url)` + `.subscribe()` / `.on_connect()` / `.backoff()` / `.idle_timeout()` / `.ping_interval()` / `.buffer_size()` | config | chainable; `From<&str>`/`From<String>` for the bare-URL case |
| `WsConfig::redacted()` | config | **the only form allowed in an error message** |
| `WsBackoff` | config | exponential + equal jitter; `max_attempts: None` retries forever |
| `WsStatus` | value | `Disconnected` (default) / `Connected` / `Reconnecting { attempt }` / `Failed` |
| `WsSender::send()` | handle | non-blocking queue push; safe from a cycle or any thread |
| `WsSinkOps::ws_send(&sender)` | sink trait | on `Stream<Burst<WsMessage>>` **and** `Stream<WsMessage>` |
| `record::Recorder::new(dir)` + `.describing(Manifest)` + `.tap()` | recorder | `ws-record`. `.close()` after the run |
| `record::Replay::new(dir)` + `.between()` / `.tail()` + `.open()` | replay | `ws-record`. `Opened::replay(&g)` gives a `WsTappedConnection`; run under `opened.run_mode()` / `.run_for()` |
| `record::Session::{record, replay}(dir)` + `.connect(&g, cfg, redact)` | both | `ws-record`. One switch between the two above |
| `record::Captures::lock(root)` + `.open(&manifest, now)` | recorder | `ws-record`. Starts a new directory when the newest cannot be continued |
| `WsItem` / `WsItemOps` | plumbing | the multiplexed item and its demux; public only because the ops are |

## What to know before changing it

- **Realtime only.** Every factory rejects `RunMode::HistoricalFrom` at wiring
  (register B2). A live socket has no historical timeline; record the
  session and replay the recording (`record/`) for a backtest.
- **Wiring validates, `start()` connects.** The URL scheme, the TLS feature and
  the run mode are checked at wiring and return `Err`. A *connection* failure is
  not a wiring error — it is retried per `WsBackoff`.
- **A disconnect is not an error.** It is a `WsStatus` transition and a
  reconnect. The run aborts only when `WsBackoff::max_attempts` is set and
  exhausted; that is the one way this source ever ends. The default `None`
  retries forever, which is right for production and wrong for a test — every
  test here sets `max_attempts` or bounds the run.
- **An attempt succeeds on the first frame, not on the handshake.** The retry
  counter is cleared when the peer sends a `Text`/`Binary`/`Ping`/`Pong` —
  never on `connect_async` returning `Ok`, and never on a `Close`. A venue that
  accepts the upgrade and then closes (rejected auth, malformed subscription,
  IP ban) otherwise resets the counter every cycle, so `max_attempts` can never
  be reached and the loop hammers the venue at `initial` forever. A
  refused-port test cannot catch this, because there the connect never
  succeeds; `a_flapping_connection_still_exhausts_the_backoff` is the guard.
- **Subscriptions are config, not a startup action.** `WsConfig::subscriptions`
  is re-sent after *every* connect. This is the whole point of the adapter: a
  venue that drops you leaves a live socket carrying no subscriptions, and the
  graph then sits silent looking perfectly healthy. The
  `subscriptions_are_resent_after_a_reconnect` test is the guard.
- **`on_connect` renders payloads at connect time.** `WsConfig::on_connect`
  takes an infallible `Fn() -> Vec<WsMessage> + Send + Sync`, called once per
  *successful* connect. Its output is appended after `subscriptions`, sent
  before the `Connected` yield and before the queued `WsSender` backlog is
  drained — the ordering `WsSender` alone cannot express. It is the path for a
  payload that cannot be a constant: a subscription set the graph updates as
  instruments are listed and delisted, or an auth frame signed or timestamped
  for this attempt. `subscriptions` stays the common case; fallibility is
  deliberately out of this cut, per the issue's suggested scope, because a
  `Result` return needs a ruling on whether a failure retries or aborts the
  run. Rendered frames are never logged, and `WsConfig`'s hand-written `Debug`
  prints the closure as `<on_connect>` rather than calling it — the output can
  carry credentials.
- **Subscribe happens before `Connected` is emitted**, so a downstream reacting
  to `Connected` cannot observe an open-but-unsubscribed socket.
- **Status is multiplexed in band** with the frames over one channel and split
  on the graph (`WsItem` → `ws_messages` / `ws_status`), so `Connected` is
  strictly ordered before the frames that followed it. A separate source could
  not promise that. Frames keep their burst; status does not — it is
  level-triggered state, so the op takes the last transition in the cycle.
- **The tap runs on the graph thread, never on the socket task.** Its times are
  `Ctx::time()`. It is not a `WsConfig` field for that reason: config moves into
  the tokio task. Three things hold it together, and each is easy to undo:
  - *It hangs off the multiplexed `WsItem` stream*, not off `messages`/`status`.
    After the split the relative order is gone, and `status` has dropped all but
    a cycle's last transition. Being a layer ahead of any node that can react to
    a frame is also what puts a frame before its replies in one cycle.
  - *A tapped connection never hands out a `WsSender`.* That handle sends from
    any thread with no engine time, so it would be a way round the tap.
    `WsTappedSender` is `!Send` and wants a `Ctx`. Do not add an accessor for
    the inner sender.
  - *`WsTap::redact` wraps the tap it is given* (last added runs first), so there
    is no path to the callback around the hook. Keep it a wrapper rather than an
    optional field somebody has to remember to consult, and keep frame contents
    out of tap error context.
- **The tap does not see `subscriptions` or `on_connect` output**, deliberately:
  the connection task sends those and a replay does not need them. Nor does it
  reliably see `Failed`: the realtime channel receiver drops the burst it was
  building when it drains the error right behind it.
- **`record/` replays `WsItem`s through the same `tapped_connection`** the live
  factory ends in, so ordering between frames, transitions and sends cannot
  differ between the two. Do not wire the replay's streams separately. Its sender
  is the same type with nothing behind it (`Outbound::Discard`).
- **`record/`'s on-disk format is a contract** with files already written. The
  kind bytes and the header are pinned by `codec.rs` tests; change them only by
  adding a `FormatVersion`. `segments.rs` states the hole rule, and the recorder
  enforces it on writing so that a replay never has to refuse what it wrote.
- **The recorder knows no protocol.** Secrets are the caller's `WsTap::redact`;
  protocol facts a replay needs go in `Manifest::ext`. Do not add a field to
  `Manifest` that only means something for one kind of feed.
- **The idle timeout is not optional in practice.** Venues routinely stop
  sending without closing the TCP connection, and no socket-level error will
  ever tell you. `idle_timeout` is the only thing that notices.
- **A `split()` socket does not auto-answer pings.** The pump replies to `Ping`
  with `Pong` explicitly; removing that silently breaks liveness on venues that
  reap unresponsive clients.
- **The select loop's outbound branch is guarded by `outbound_open`.** A closed
  `mpsc::Receiver::recv()` is *instantly ready* and would win the race against
  the socket read on every turn, starving the connection of frames. `ws_sub`
  drops its sender immediately, so this is the common path, not an edge case.
  It cost a full test-suite failure to find; do not replace the guard with a
  `pending()` await inside the branch handler (that wedges the loop instead).
- **Credentials never reach error context.** Venue URLs carry `?api_key=` and
  `wss://user:pass@host` routinely. Every error site formats
  `WsConfig::redacted()`; `wiring_errors_never_leak_credentials` pins it.
- **Jitter has no `rand` dependency** — a xorshift over a wall-clock read. Equal
  jitter (`[delay/2, delay]`; *full* jitter would be `[0, delay]`) matters
  because a venue restart disconnects every client at the same instant, and an
  unjittered fleet reconnects in lockstep forever.
- **`ws-tls` installs the ring crypto provider** on first use. rustls 0.23
  panics at connect time if a process links more than one provider and none was
  chosen — which happens as soon as a binary also pulls in `fix` or `web-tls`.
- `produce_async` ⇒ the `block_on` footgun (A5a): build, run and drop the graph
  from a **non-async** thread.

## Deviations from convention

The canonical list is the `# Deviations` discussion in the module `//!` header.
Three worth flagging here because they depart from `/new-adapter`:

1. **`ws_connect` returns a `WsConnection` struct, not a `*_with_status`
   tuple** (skill step 8a). Three parallel outputs (frames, status, sender)
   make a 3-tuple unreadable, and the primary `ws_sub` signature is left
   untouched exactly as the step requires.
2. **`WsItem` and `WsItemOps` are public** although they are plumbing. The
   `#[op(build = …)]` impls are public, so their input type cannot be private.
   No factory returns a `WsItem`.
3. **The tap has no Python binding** (register D31), and neither has `record`
   (D32).

## Tests

Tier 1 only — the loopback server is started by the test file.

- `src/adapters/ws/mod.rs` `mod tests` — URL redaction (userinfo, secret query
  keys, case-insensitivity, an `@` in the path), the backoff schedule
  (growth, cap, `u32::MAX` saturation, jitter bounds and variation, a
  multiplier below 1.0), `Debug`/`Clone` across the closure (the
  `<on_connect>` placeholder, and `Arc` sharing), and the tap over a *scripted*
  session under `HistoricalFrom`: exact order and engine times, redaction both
  ways and hook stacking, a failing tap. They are inline because they need the
  private `tap_items`.
- `tests/ws_adapter.rs`, `#![cfg(feature = "ws")]` — wiring rejections
  (historical, non-WS scheme, `wss://` without `ws-tls`, credential leaks),
  frame ordering, subscribe-on-connect, **resubscribe-after-reconnect**, the
  idle-timeout reconnect, status transitions, backoff exhaustion aborting the
  run (both for a refused port and for **a handshake that completes and then
  closes**), the outbound sender (including frames queued before connect), and
  the tap over a real socket (**order across a drop and reconnect**, times equal
  to the graph's own, redaction, no extra node when untapped), and
  on-connect payloads (**rendered fresh on every connect**, ahead of the queued
  backlog, appended after the static list, and not rendered for a connect that
  never completed).

- `src/adapters/ws/record/*.rs` `mod tests` — the codec byte for byte, segment
  names and the hole rule, the recorder's rotation, flushing, locking and refusals,
  the manifest, and `Captures`.
- `tests/ws_record_adapter.rs`, `#![cfg(feature = "ws-record")]` — **a live
  session against a loopback server and its replay computing and sending the same
  things at the same times**, then exact values and times over recordings written
  by hand: bursts, reconnects, an hour boundary, windows, tails, tears, holes,
  damage, unknown versions.

The `ws_adapter` socket tests assert **values, not tick times**: a realtime-only
source stamps wall-clock reads, so there is nothing deterministic to assert about
its timestamps. The historical-determinism convention applies to replay sources.

```bash
cargo test -p wingfoil --features ws --test ws_adapter
cargo test -p wingfoil --features ws --lib adapters::ws
cargo test -p wingfoil --features ws-record --test ws_record_adapter
cargo test -p wingfoil --features ws-record --lib adapters::ws::record
```

**Workflow:** none of its own — tier 1 runs in `rust-test.yml`'s `test` job
with every other adapter. There is no `ws-integration-test` feature because
there is no service to stand up.

## Example

`examples/adapters/ws/main.rs` → example `ws_adapter`,
`required-features = ["ws"]`. Self-contained: it runs a synthetic venue that
hangs up after three quotes, so the reconnect and resubscribe are visible in
the output. The README's sample output is a real run.

`examples/adapters/ws_record/main.rs` → example `ws_record`,
`required-features = ["ws-record"]`. Records a session, replays it, and fails if
the two differ. Only the replayed half of the output is pinned in the README.

## Python

`wingfoil-python` feature `ws = ["wingfoil/ws-tls", "_common"]` — note it turns
on **`ws-tls`**, not plain `ws`, for the same reason `web` turns on `web-tls`:
rustls is pure Rust, so it costs the wheel only build time, and every real venue
is `wss://`. **In `all-adapters` and in the wheel.**

- **A mixed binding**, following `fix`. `ws_sub` is `#[pyadapter]`-generated;
  `WsConnection` is a hand-written `#[pyclass]` (`.messages`, `.status`,
  `.send(msg)`, `.send_stream(stream)`) because `ws_connect` returns three
  things and the macro emits one function with one return type.
- Value edge: `Text` ↔ Python `str`, `Binary` ↔ Python `bytes` — exact in both
  directions, unlike `web`'s `bytes` → list-of-ints hop. Anything else raises,
  naming both accepted types.
- `WsStatus` erases to a **`dict`** (`{"state": …}`, plus `"attempt"` when
  reconnecting), not a string as `aeron`'s status does. A string would drop
  `Reconnecting`'s retry count, which is the reason to watch the stream at all.
- **`on_connect` is bound.** Both entry points take `on_connect=`, a callable
  rendered once per successful connect (reconnects included) into one frame or a
  `list`/`tuple` of them. It is the first Python callable the bindings hold in an
  adapter *config*: the Rust closure renders it on the connection task, so the
  binding calls it under one `Python::attach` per connect rather than on the
  graph thread. A callable that blocks stalls the connect sequence, and because
  `WsConfig::on_connect` is infallible an exception it raises is logged and that
  connect sends no rendered payloads. A non-callable raises at wiring. This is
  the one `Py<PyAny>` held off the graph thread; it is invoked in place and never
  crosses a channel, so the payload rule is untouched.
- **The tap is not bound** (register D31). `WsConnection` wraps the untapped
  `ws_connect`, unchanged.
- Tests: `crates/wingfoil-python/tests/test_ws.py` — **one group, no marker,
  no service, run by default** in `python-test.yml`. The round trips use a
  ~70-line stdlib WebSocket server in the test file. That is the mirror image
  of `web`: testing a *server* binding needs a real WebSocket client (hence its
  `requires_web` marker and the `websockets` package), while testing a *client*
  binding only needs a server, which is small enough to hand-roll. There is
  therefore **no `ws-integration.yml`** and no marked tier.
- Rust-side marshaling tests live in `src/adapters/ws.rs`'s `mod tests` and run
  in `python-test.yml` via `--features all-adapters`.

```bash
cd crates/wingfoil-python && maturin develop -F extension-module,ws && pytest -q tests/test_ws.py
```

## Not done yet

- **Recordings do not hold timer ticks**, so whatever a `ticker` triggers can land
  at a different instant in a replay. See `record`'s module docs.
- **No `wss://` test.** Tier 1 is plaintext loopback. The TLS path is exercised
  only by compiling under `ws-tls`; a self-signed fixture like `web-tls`'s
  (`rcgen`) would close that gap.
- **No automatic re-request hook after a gap.** A venue adapter pairing this
  with `market`'s `OrderBook` still has to re-request its snapshot on
  `WsStatus::Connected`; the transport cannot know what a snapshot is.
