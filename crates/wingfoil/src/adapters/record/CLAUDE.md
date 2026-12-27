# record adapter (wingfoil)

`src/adapters/record/mod.rs`, feature `record`. **No legacy twin** —
wingfoil-only.

Writes what crosses a live connection to disk and replays it historically, at the
same engine times. It gives a live-only adapter, which has to refuse
`RunMode::HistoricalFrom`, a history to run on.

**It is transport-neutral, and that is the rule to keep.** Nothing here may name
or depend on another adapter; `cargo test -p wingfoil --features record` has to
build with everything else off. A transport binds it from its own module: today
that is only [`ws`](../ws/CLAUDE.md) (`ws::record`, feature `ws-record`).

## Entry points

| Item | Kind | Notes |
|---|---|---|
| `Recorder::new(dir)` + `.describing(Manifest)` / `.flushing_every()` | recorder | `.frame(time, direction, tag, payload)`, `.session(time, event)`; `.close()` after the run |
| `Replay::new(dir)` + `.between()` / `.tail()` / `.buffer_frames()` + `.open()` | replay | `Result<Opened>`; run under `opened.run_mode()` / `.run_for()` |
| `Opened::records(&g)` | source | `Stream<Burst<Record>>`, whoever wrote it |
| `Opened::replay_as(&g, transport, convert)` | source | what a binding is built on: refuses another transport's recording, and records `convert` refuses |
| `Captures::lock(root)` + `.open(&manifest, now)` | recorder | starts a new directory when the newest cannot be continued |
| `Manifest::new(transport, endpoint)` + `.with_ext(json)` | value | `manifest.json`; the endpoint is masked by `common::redact_url` |
| `codec`, `segments` | format | the bytes, the names and the hole rule |

## What to know before changing it

- **The format is a contract** with files already written. The magic, the header
  and the record kinds are pinned by `codec.rs` tests; change them only by adding
  a `FormatVersion`.
- **The record kind is the format's and the tag is the transport's.** A new
  transport takes tags and a manifest name, not record kinds. Do not interpret a
  tag here.
- **`segments.rs` states the hole rule, and the recorder enforces it on writing**,
  so that a replay never has to refuse what it wrote.
- **`Manifest` holds only what means something for any transport.** What a
  protocol needs back on replay goes in `ext`.
- **`Unconvertible` is not `Damaged`.** A transport refusing a record says nothing
  about the file, so `pump` returns it ahead of the hole rule.
- **A panicking reader thread must fail the run** (`deliver`), not look like the
  end of the recording.

## Tests

Tier 1 only.

- `mod tests` in each file — the codec byte for byte, segment names and the hole
  rule, the recorder's rotation, flushing, locking and refusals, the manifest,
  and `Captures`.
- `tests/record_adapter.rs`, `#![cfg(feature = "record")]` — exact values and
  times over recordings written by hand, through the neutral API only:
  **`a_transport_can_be_built_on_the_neutral_api`**, bursts, an hour boundary,
  windows, tails, tears, holes, damage, unknown versions.
- Live against replayed is `tests/ws_record_adapter.rs`, since that needs a
  transport.

```bash
cargo test -p wingfoil --features record --test record_adapter
cargo test -p wingfoil --features record --lib adapters::record
```

## Example

`examples/adapters/ws_record/`, through the `ws` binding.

## Python

Not bound (register D32).
