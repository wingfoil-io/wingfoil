# ws Capture and Replay Example (wingfoil)

Capture a live WebSocket session to disk, then backtest the same graph on the
capture.

`ws` is realtime-only: a socket has no historical timeline. But nothing about
replaying one is special to `ws`, and there is no recorder here. A live source
is a stream, any sink can write a stream down, and that sink's reader is a
historical source of the same type. So the backtest is the same graph with its
source swapped:

| | Source | Run mode |
|---|---|---|
| live | `ws_items(..)`, with `arrow_write(..)` beside the graph | `RealTime` |
| backtest | `arrow_read(..)` | `HistoricalFrom` |

The [`arrow`](../arrow/) sink is the one to capture with. It puts every tick on
disk as it happens, and a file cut off by a crash still reads back to its last
complete tick. For a long-running capture use `arrow_write_partitioned`, which
rolls to a new file by hour or day, and give each run its own
`ArrowWriteOptions::file_name` so that a restart does not overwrite the hour it
restarted in.

**No service to start.** The example runs its own WebSocket server in-process,
which publishes three made-up prices, hangs up, and publishes three more to the
connection that replaces it.

## Prerequisites

None.

## Run

```sh
cargo run -p wingfoil --example ws_capture --features ws,arrow
```

## Code

The graph under test takes a connection and does not know whether it is a
socket or a file:

```rust
fn wire(items: &Stream<Burst<WsItem>>) -> Results {
    let (messages, status) = (items.ws_messages(), items.ws_status());
    // ... a running average of the prices, restarted on every `Connected`
}
```

Live, the connection is `ws_items`: frames and status transitions as one stream.
The capture is a sink beside the graph. A sink writes structs with named
fields, so each item is mapped to a flat `Row { kind, attempt, text }`:

```rust
let (items, _sender) = ws_items(&g, RunMode::RealTime, config)?;
let _capture = items
    .map(|burst| burst.iter().map(Row::from).collect::<Burst<Row>>())
    .arrow_write(&capture)?;
let live = wire(&items);
```

The backtest reads the rows back, stamps each with the `time` column the sink
wrote, and hands `wire` the same stream:

```rust
let items = arrow_read(&g, &capture, |row: &CapturedRow| row.at())?.map(|burst| {
    burst.iter().map(CapturedRow::item).collect::<Burst<WsItem>>()
});
let replayed = wire(&items);
g.build().run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)?;
```

Capture `ws_items` rather than the frames and the status separately. A
transition and a frame can arrive in the same cycle, and one stream keeps them
in their order; two files replayed by two readers would not.

What a replay reproduces is the run's **inputs**, at the engine times they
arrived. Anything the live graph did on a `ticker` is driven by the replay's own
timers, at their own instants.

## Output

The example compares the two runs itself, engine times included, and fails if
they differ.

```text
== live, capturing
-- connected
px 101.50 average 101.50
px 102.50 average 102.00
px 103.50 average 102.50
-- dropped
-- connected
px 104.50 average 104.50
px 105.50 average 105.00
px 106.50 average 105.50
== replayed
-- connected
px 101.50 average 101.50
px 102.50 average 102.00
px 103.50 average 102.50
-- dropped
-- connected
px 104.50 average 104.50
px 105.50 average 105.00
px 106.50 average 105.50
== same results at the same times: true
```
