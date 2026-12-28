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

The [`arrow`](../arrow/) sink is the one to capture with. It writes a batch at
least once a second, and a file cut off by a crash still reads back to its last
complete batch, so a kill costs at most the second in flight
(`flush_every_tick: true` makes that the tick in flight, in a much larger
file). This
example captures one short session to one file; see
[Long-running captures](#long-running-captures) for one that has to survive
restarts.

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

Capture `ws_items` rather than the frames and the status separately.
`Connected` and the first frame after it often arrive in the same cycle, and
live the graph sees the status first. Two files replayed by two readers deliver
them at the same engine time, but which the graph sees first then depends on
how each replayed branch is wired. With one extra operator on the status branch
the frame came first, and this graph's average restarted one price late. One
stream through the same split cannot differ.

What a replay reproduces is the run's **inbound** traffic, at the engine times
it arrived. Two things are outside it:

- **Timers.** Anything the live graph did on a `ticker` is driven by the
  replay's own timers, at their own instants.
- **What the graph sent.** A graph that uses `ws_send` leaves it unwired in the
  replay; capture the stream it sends, the same way, if the backtest needs it.

`Row` holds text frames only, which is all this feed sends. A feed with binary
frames needs a bytes column, or its binary frames replay as empty text.

## Long-running captures

`arrow_write` **truncates** the file it opens, so a recorder that is restarted
destroys what it had. For a capture of days, partition it and turn on
`segments`, which gives every run its own numbered files:

```rust
let _capture = rows.arrow_write_partitioned_with_options(
    "captures/prices",
    TimePartition::Hour,
    ArrowWriteOptions { segments: true, ..Default::default() },
)?;
```

`arrow_read("captures/prices", ..)` replays all of it as one stream, in time
order. But the rows alone do not say whether the feed was quiet at some point or
the recorder was down, and a backtest should not mistake the second for the
first. `arrow_read_capture` replays the same rows with the recorder's starts and
stops among them, and the natural thing to do with a stop is to treat it as the
connection dropping:

```rust
let items = arrow_read_capture::<CapturedRow>(&g, "captures/prices", ArrowReadOptions::default())?
    .map(|burst| {
        burst
            .iter()
            .filter_map(|item| match item {
                CaptureItem::Row(row) => Some(row.item()),
                CaptureItem::Stopped { .. } => Some(WsItem::Status(WsStatus::Disconnected)),
                // The capture goes on to say when the new run connected.
                CaptureItem::Started => None,
            })
            .collect::<Burst<WsItem>>()
    });
let replayed = wire(&items);
```

After a kill the gap is known to start no earlier than the last row, because a
killed recorder cannot say more; `Stopped { clean: false }` marks those.

The sink batches by default because a batch carries about a kilobyte of framing
whatever it holds: one row to a batch is mostly framing, and compressing it does
not help. Add `ArrowCompression::Zstd` (feature `arrow-zstd`) and a busy feed's
rows take a small fraction of the space. The
[adapter docs](../../../src/adapters/arrow/mod.rs) have the measurements.

## Output

The example compares the two runs itself, engine times included, and fails if
they differ. The replayed half is deterministic given the capture. The live half
is a realtime run: on a stalled machine a status line can swap with the price
beside it, or the session can be cut short, and the replayed half then shows the
same thing.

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
