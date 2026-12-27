# ws Recording Example (wingfoil)

A live WebSocket session recorded to disk, then replayed through the same graph
as a historical run.

**No service to start.** The example runs its own server in-process, which
publishes three made-up prices per connection and hangs up once along the way.
The graph keeps a running average that starts again on every drop, so the replay
only matches if the drop is replayed too, in the right place.

## Prerequisites

None.

## Run

```sh
cargo run -p wingfoil --example ws_record --features ws-record
```

## Code

The graph is written against the three things a connection is: frames, status,
and a sender. It does not know where they came from.

```rust
impl PriceAverage {
    fn from_connection(connection: WsTappedConnection) -> Self { /* ... */ }
}
```

`Session` supplies those three from a socket, with a recorder on its tap, or from
a recording:

```rust
let live = run(&Session::from(recorder), port)?;
let replayed = run(&Session::from(opened), port)?;
```

and `run` is the same code both times:

```rust
let connection = session.connect(&g, config, |_direction, _message| WsRedaction::Keep)?;
let average = PriceAverage::from_connection(connection);
// ...
g.build().run(session.run_mode(), session.run_for(live_duration))?;
```

The closure is where a protocol with secrets in its frames would replace them
before they are written down.

## Output

The replayed half:

```text
== replayed
recorded: {"feed":"prices"}
-- connected
#1 px 101.50 average 101.50
#2 px 102.50 average 102.00
#3 px 103.50 average 102.50
-- dropped
-- connected
#4 px 104.50 average 104.50
#5 px 105.50 average 105.00
#6 px 106.50 average 105.50
== same results at the same times: true
```

The live half is printed above it, under `== live, recording`. It normally reads
the same, but it is a real socket on a real clock: when each frame arrives, and
which of them share an engine cycle, depends on scheduling and differs from run to
run. Whatever happened, the replay does exactly that again, which is what the last
line checks, engine times included.

## Recording a feed of your own

- Put anything a replay needs in order to make sense of the frames in the
  manifest (`Manifest::with_ext`), as the example does with the feed's name.
- `Replay::new(dir).between(from, to)` replays part of a recording.
- `Captures` manages a directory of recordings for a recorder that runs
  unattended and gets restarted.
- Timers are not recorded. A `ticker` in the graph keeps its own time in a replay,
  so what it triggers can land between different frames than it did live.

The [`ws::record`](../../../src/adapters/ws/record/mod.rs) module docs have the
details. The recorder and the file format underneath know nothing about
WebSockets: see [`adapters::record`](../../../src/adapters/record/mod.rs).
