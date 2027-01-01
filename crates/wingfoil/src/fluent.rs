//! Fluent wiring sugar: the legacy wingfoil chaining style
//! (`ticker(d).count().map(f).filter(&cond)`) over the explicit
//! [`Builder`] core.
//!
//! Combinators are **extension traits**, not inherent methods, so the op set
//! is modular and open:
//!
//! - [`SourceOps`] — source constructors on [`GraphBuilder`]
//!   (`ticker`/`constant`/`external`/`channel`/`poll`/`feedback`, and
//!   `feedback_loop`, which wires a whole loop);
//! - [`StreamOps`] — the core combinators on [`Stream<T>`] (`map`/`fold`/
//!   `filter`/`join`/…);
//! - [`StatisticsOps`](crate::adapters::statistics::StatisticsOps) — a *separate* trait in
//!   `crate::adapters::statistics`, brought into scope only when you want EWMA / rolling ops.
//!
//! Bring in what you need (`use wingfoil::prelude::*` for the common
//! two, plus any extra trait), and add your own: a third-party op trait just
//! implements methods over the public [`Stream::wire`] / [`GraphBuilder::source`]
//! extension primitives — the same way `StreamOps` and `StatisticsOps` do.
//!
//! This layer is *wiring-time only* — it adds nothing to execution (the built
//! [`Runner`] is identical).
//!
//! # Combinators are `#[must_use]`
//!
//! Dropping a combinator's result is **not** a no-op: [`Stream::wire`] has
//! already registered the node with the shared [`Builder`], nothing prunes
//! unreachable nodes, so a discarded stream stays wired and cycles every tick
//! for the whole run producing a value nobody reads. Every transform and source
//! declaration here therefore carries `#[must_use]`.
//!
//! **Sinks deliberately do not.** `for_each` / `for_each_mut` / `print` /
//! `logged` / `inspect` / `timed` / `finally` — and `feedback`, which closes
//! the loop by sending to its sink whether or not you keep the pass-through,
//! and `SourceOps::feedback_loop`, which closes one the same way —
//! exist for their side effect, which happens regardless of what you do with
//! the handle they hand back, so `stream.logged("in", Level::Info);` as a bare
//! statement is correct code. Warning on it would train people to ignore the
//! warning that matters.
//!
//! # Single-threaded
//!
//! [`GraphBuilder`] and [`Stream<T>`] are **`!Send` and `!Sync`** — they share
//! an `Rc<RefCell<Builder>>` — so a graph is wired, built and run on one
//! thread. Cross-thread work goes through the channel layer instead:
//! [`SourceOps::channel`] / [`SourceOps::pooled_channel`] hand out a `Send`
//! sender, and [`SourceOps::spawn`] / [`StreamOps::spawn_map`] run a whole
//! sub-graph on a worker thread for you. See the crate docs' *"Threading: a
//! graph lives on one thread"* for the full table and a worked example.

use std::cell::{Cell, RefCell};
use std::fmt::{Debug, Display};
use std::ops::{Not, Sub};
use std::rc::Rc;
use std::time::Duration;

use anyhow::Result;
use wingfoil::{NanoTime, RunFor, RunMode};

use crate::Burst;
use crate::channel::ChannelSender;
use crate::interp::{
    AsHandle, Builder, ExternalSource, FeedbackSink, Handle, Runner, SlotRef, StopHandle,
};
use crate::op::{Activation, Ctx, Tick};
// Glob: `#[op]` hangs each generated `Builder` method on its own extension
// trait (`__WfBuild<Name>`), so every op this file wires needs that trait in
// scope. Naming ~70 of them one by one is churn with no reader value.
use crate::ops::*;
use crate::pool::{Pooled, PooledSender};

/// A graph under construction. Cheap to clone; all clones share the same
/// underlying builder.
///
/// # Not `Send`, by design
///
/// The shared `Rc<RefCell<Builder>>` makes this type — and every [`Stream`]
/// wired from it, and the [`Runner`] it builds — **`!Send` and `!Sync`**.
/// Wiring, [`build`](GraphBuilder::build) and [`Runner::run`] all happen on one
/// thread, and a closure capturing a `GraphBuilder` fails `std::thread::spawn`'s
/// `Send` bound with `` `Rc<RefCell<wingfoil::interp::Builder>>` cannot be sent
/// between threads safely ``.
///
/// The engine takes **no locks on the graph execution path**, which is what
/// this buys. Producers on other threads reach the graph through the channel
/// layer instead — [`SourceOps::channel`] and
/// [`SourceOps::pooled_channel`] return a `Send` sender to move across, and
/// [`SourceOps::spawn`] wires and runs an entire producer sub-graph on a
/// worker thread. Running several *separate* graphs on several threads is
/// fine; sharing one is what the bound rules out. The crate-level docs carry
/// the full table of crossings and a runnable example.
///
/// [`build`](GraphBuilder::build) **consumes** the wired graph, so it may be
/// called only once: the `built` flag (shared with every [`Stream`] wired from
/// this builder) poisons the builder afterwards, turning a second `build()` —
/// or any wiring from a retained `Stream` — into an explicit panic rather than
/// the silent empty-`Runner` / out-of-bounds-`slot()` footgun it would
/// otherwise be.
#[derive(Clone, Default)]
pub struct GraphBuilder {
    inner: Rc<RefCell<Builder>>,
    built: Rc<Cell<bool>>,
}

impl GraphBuilder {
    /// An empty graph, ready to wire. The entry point for everything in this
    /// module.
    pub fn new() -> Self {
        Self::default()
    }

    /// Extension point for source traits ([`SourceOps`] and third-party):
    /// wire a source from the builder and wrap the resulting handle as a
    /// [`Stream`]. Single-output sources are one-liners over this.
    pub fn source<T, F>(&self, f: F) -> Stream<T>
    where
        F: FnOnce(&mut Builder) -> Handle<T>,
    {
        self.assert_not_built();
        let handle = f(&mut self.inner.borrow_mut());
        self.wrap(handle)
    }

    /// Panic (with an explanatory message) if this builder has already been
    /// consumed by [`build`](GraphBuilder::build). Wiring after `build` would
    /// target an empty builder and later panic out-of-bounds inside `slot()`;
    /// failing loudly here names the precondition instead.
    fn assert_not_built(&self) {
        assert!(
            !self.built.get(),
            "invariant: GraphBuilder already consumed by build(); wire all \
             nodes before calling build() (build() may be called only once)"
        );
    }

    /// Run a closure with the underlying builder — for sources that return
    /// extra handles alongside the stream (external/channel/feedback).
    pub fn with_builder<R, F>(&self, f: F) -> R
    where
        F: FnOnce(&mut Builder) -> R,
    {
        self.assert_not_built();
        f(&mut self.inner.borrow_mut())
    }

    /// Resolve the tokio runtime handle the async adapters spawn onto: the
    /// caller override installed via [`with_async_runtime`](Self::with_async_runtime)
    /// if any, otherwise a runtime this graph creates lazily and owns for its
    /// lifetime (one per graph — every async adapter shares it, dropped at
    /// teardown). Used by [`produce_async`](crate::async_source::produce_async)
    /// and [`consume_async`](crate::async_source::consume_async); adapters rarely
    /// call it directly. See `docs/decisions/runtime-ownership.md`.
    #[cfg(feature = "async")]
    pub fn async_runtime_handle(&self) -> Result<tokio::runtime::Handle> {
        self.assert_not_built();
        self.inner.borrow_mut().async_runtime_handle()
    }

    /// Embed the graph's async adapters in a caller-supplied runtime instead of
    /// the graph's own. The override escape hatch (see `docs/decisions/runtime-ownership.md`):
    /// by default a graph lazily creates and owns one runtime shared by all its
    /// async adapters; call this to point them at your existing runtime for
    /// embedding in an async application or a custom runtime configuration.
    ///
    /// ```ignore
    /// let rt = tokio::runtime::Runtime::new()?;
    /// let g = GraphBuilder::new().with_async_runtime(rt.handle().clone());
    /// ```
    #[cfg(feature = "async")]
    pub fn with_async_runtime(self, handle: tokio::runtime::Handle) -> Self {
        self.inner.borrow_mut().set_async_runtime_override(handle);
        self
    }

    /// Wrap a handle from this builder as a [`Stream`].
    pub fn wrap<T>(&self, handle: Handle<T>) -> Stream<T> {
        Stream {
            inner: self.inner.clone(),
            built: self.built.clone(),
            handle,
        }
    }

    /// Mount a composite node (see [`Builder::composite`]). Used by the
    /// `nitro!` macro's `nested` expansion; not intended to be called by
    /// hand.
    #[doc(hidden)]
    pub fn __composite<T: Clone + Default + 'static>(
        &self,
        active_ups: Vec<usize>,
        passive_ups: Vec<usize>,
        callback_activated: bool,
        always: bool,
        node: impl FnMut(&mut crate::op::Ctx, crate::op::CompositePhase) -> Result<crate::op::Tick<T>>
        + 'static,
    ) -> Stream<T> {
        self.assert_not_built();
        let handle = self.inner.borrow_mut().composite(
            active_ups,
            passive_ups,
            callback_activated,
            always,
            node,
        );
        self.wrap(handle)
    }

    /// The shared per-cycle tick flags. Used by the `nitro!` macro's
    /// `nested` expansion.
    #[doc(hidden)]
    pub fn __ticked(&self) -> Rc<RefCell<Vec<bool>>> {
        self.inner.borrow().ticked_rc()
    }

    /// Consume the wired graph into a [`Runner`]. Streams stay usable as
    /// value handles (`runner.value(&stream)`).
    ///
    /// Also available at the end of a chain as [`Stream::build`], which builds
    /// this same graph — use it when nothing needs reading back and the whole
    /// program can be one expression.
    ///
    /// # Precondition
    ///
    /// May be called **once**: it takes the underlying [`Builder`], leaving the
    /// `GraphBuilder` (and every clone) empty. A second `build()` — or wiring a
    /// further node from a retained [`Stream`] afterwards — panics with an
    /// explanatory message rather than silently returning an empty [`Runner`]
    /// (the previous footgun, which later panicked out-of-bounds deep inside
    /// `slot()`).
    pub fn build(&self) -> Runner {
        assert!(
            !self.built.replace(true),
            "invariant: GraphBuilder::build() called twice; it consumes the \
             wired graph, so a second call would return an empty Runner"
        );
        std::mem::take(&mut *self.inner.borrow_mut()).build()
    }

    /// The wired topology so far, as data — see
    /// [`introspect`](crate::introspect) for the formats it renders to.
    ///
    /// Unlike [`build`](Self::build) this does **not** consume the graph, so
    /// it can be called at any point during wiring and as often as you like.
    /// After `build`, use [`Runner::snapshot`].
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    ///
    /// let g = GraphBuilder::new();
    /// let count = g.ticker(Duration::from_millis(10)).count();
    /// let _doubled = count.map(|n: &u64| n * 2);
    ///
    /// let snap = g.snapshot();
    /// assert_eq!(snap.node_count(), 3);
    /// assert_eq!(snap.sources().count(), 1);
    /// ```
    pub fn snapshot(&self) -> crate::introspect::GraphSnapshot {
        self.inner.borrow().snapshot()
    }

    /// Combine several same-type streams into a `Stream<Burst<T>>` (the legacy
    /// `combine`): each cycle gathers the current values of every input that
    /// ticked *this* instant into one [`Burst`], in argument order — same-instant
    /// values ride one burst, never latest-wins.
    ///
    /// Available in `nitro!` / `compiled()` / `nested()` too, spelled exactly
    /// as it is here — `g.combine(&[a, b])`, the one builder-rooted call in a
    /// `nitro!` block that is not a source. It sits on the builder rather than
    /// on a stream because no input is privileged; contrast
    /// [`StreamOps::merge_all`](crate::fluent::StreamOps::merge_all), which
    /// picks one winner and so has a natural receiver.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    pub fn combine<T: Clone + Default + 'static>(&self, streams: &[Stream<T>]) -> Stream<Burst<T>> {
        let handles: Vec<Handle<T>> = streams.iter().map(|s| s.handle()).collect();
        let handle = self.with_builder(|b| b.combine(&handles));
        self.wrap(handle)
    }

    /// Wire a **custom node** — the public extension point for a caller-driven
    /// graph node (the wingfoil equivalent of legacy `MutableNode` +
    /// `StreamPeekRef`). The node is activated by its `active` upstreams' ticks,
    /// reads any upstream's `passive` value without being triggered by it, and
    /// runs `cycle` each activation to produce a [`Tick<T>`].
    ///
    /// Upstreams are declared type-erased ([`Upstream`]), so inputs of different
    /// value types mix freely — only their node indices matter for dispatch. To
    /// read an upstream's value inside `cycle`, capture its
    /// [`SlotRef`](crate::interp::SlotRef) via [`Stream::value_slot`] at wiring
    /// time and `borrow()` it. `activation` declares scheduling behaviour
    /// ([`Activation::NONE`] for tick-driven, [`Activation::SCHEDULES`] for
    /// self-scheduling via [`Ctx::schedule`], …).
    ///
    /// A graph containing a custom node is single-run in v1 (caller-owned state
    /// has no engine reset hook — see [`Builder::custom_node`]).
    pub fn custom_node<T, F>(
        &self,
        active: &[Upstream],
        passive: &[Upstream],
        activation: Activation,
        cycle: F,
    ) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: FnMut(&mut Ctx<'_>) -> Result<Tick<T>> + 'static,
    {
        let active_ups: Vec<usize> = active.iter().map(|u| u.idx).collect();
        let passive_ups: Vec<usize> = passive.iter().map(|u| u.idx).collect();
        let handle =
            self.with_builder(|b| b.custom_node(active_ups, passive_ups, activation, cycle));
        self.wrap(handle)
    }

    /// Replay a finite, non-decreasing sequence of `(value, time)` rows as a
    /// historical [`Burst`] source: each value is delivered on the graph clock
    /// at its time, and rows sharing a time ride one burst. The infallible
    /// form of [`replay_results`](Self::replay_results), for rows that are
    /// already in hand — a scripted market, a test's inputs, data generated
    /// to write to a sink.
    ///
    /// ```
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    ///
    /// let g = GraphBuilder::new();
    /// let prices = g.replay([(100, NanoTime::new(10)), (101, NanoTime::new(20))]);
    /// let seen = prices.with_time().accumulate();
    ///
    /// let mut runner = g.build();
    /// runner
    ///     .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
    ///     .unwrap();
    /// let seen: Vec<(NanoTime, Vec<i32>)> = runner
    ///     .value(&seen)
    ///     .into_iter()
    ///     .map(|(t, burst)| (t, burst.to_vec()))
    ///     .collect();
    /// assert_eq!(
    ///     seen,
    ///     vec![(NanoTime::new(10), vec![100]), (NanoTime::new(20), vec![101])]
    /// );
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    pub fn replay<T, I>(&self, rows: I) -> Stream<Burst<T>>
    where
        T: Clone + Default + 'static,
        I: IntoIterator<Item = (T, NanoTime)>,
    {
        self.replay_results(rows.into_iter().map(Ok))
    }

    /// Queue a finite, non-decreasing timestamped sequence onto a
    /// [`channel`](SourceOps::channel) source and close it, returning the
    /// historical-replay [`Burst`] source. Row `(value, time)` is delivered on
    /// the graph clock at `time` (records sharing a timestamp ride one atomic
    /// burst); the sender is closed once the sequence is exhausted so the
    /// historical receiver stops collecting.
    ///
    /// Rows are `Result`, for a producer that can fail part-way — a decoder
    /// over rows already in memory, say: an error is forwarded through
    /// [`ChannelSender::send_error`](crate::channel::ChannelSender::send_error)
    /// — aborting the run with that error's context — and iteration stops
    /// there. Rows that cannot fail take [`replay`](Self::replay). The file
    /// readers (`csv_read`, `replay_lines`) do not come through here: they
    /// read lazily on a `produce_async` producer, so a large file is never
    /// queued whole at wiring.
    ///
    /// Because it sits on [`channel`](SourceOps::channel), a `RunFor::Forever`
    /// historical run over this feed ends once the queued rows — and every
    /// callback with work behind them — have drained, unless something that
    /// never runs out (a `ticker`) is in the graph too; a bounded run keeps
    /// its bound.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    pub fn replay_results<T, I>(&self, rows: I) -> Stream<Burst<T>>
    where
        T: Clone + Default + 'static,
        I: IntoIterator<Item = Result<(T, NanoTime)>>,
    {
        let (stream, sender) = self.channel::<T>();
        for row in rows {
            match row {
                Ok((value, time)) => {
                    sender.send_at(value, time);
                }
                // Mirror the legacy adapters: forward the producer error into
                // the graph (it aborts the run with context) and stop queueing.
                Err(error) => {
                    sender.send_error(error);
                    break;
                }
            }
        }
        // Queue the end-of-stream so the historical receiver stops collecting.
        sender.close();
        stream
    }
}

/// What a [`feedback_loop`](SourceOps::feedback_loop) body returns: the stream
/// to send round alone, or a [`FeedbackLoop`] naming it beside anything else
/// the loop built that is wanted outside it — or either of those in a
/// `Result`, for a body that wires something fallible and uses `?`.
///
/// Implemented for exactly those shapes, and sealed: the loop closes on the
/// stream and hands back its pass-through — alone, or as a plain tuple
/// `(feedback, out)` for a [`FeedbackLoop`], since the names have done their
/// job once the loop is closed (an `Err` comes back as it was, with nothing
/// sent round).
pub trait LoopBody<T>: loop_body::Sealed {
    /// What [`feedback_loop`](SourceOps::feedback_loop) hands back.
    type Out;

    /// Send this body's stream round through `sink`, returning the loop's
    /// pass-through in place of it.
    fn close(self, sink: &FeedbackSink<T>) -> Self::Out;
}

impl<T> LoopBody<T> for Stream<T>
where
    T: Clone + Default + PartialEq + 'static,
{
    type Out = Stream<T>;

    fn close(self, sink: &FeedbackSink<T>) -> Stream<T> {
        self.feedback(sink)
    }
}

/// A [`feedback_loop`](SourceOps::feedback_loop) body that hands something
/// out besides the stream it sends round. The names say which is which where
/// it matters — inside the body: `feedback` goes round the loop, `out` does
/// not. The loop hands the two back as a plain `(feedback, out)` tuple.
///
/// ```ignore
/// let (requests, reports) = g.feedback_loop(|sent| {
///     let reports = venue.wire(sent).reports;
///     let requests = strategy(&reports);
///     FeedbackLoop { feedback: requests, out: reports }
/// });
/// ```
#[derive(Clone)]
pub struct FeedbackLoop<T, R> {
    /// The stream sent round: the body sees it one instant late. Handed back
    /// first, as the loop's pass-through — the same values, ready to print or
    /// read.
    pub feedback: Stream<T>,
    /// Anything else the body built that is wanted outside it, handed back
    /// second, as it was.
    pub out: R,
}

impl<T, R> LoopBody<T> for FeedbackLoop<T, R>
where
    T: Clone + Default + PartialEq + 'static,
{
    type Out = (Stream<T>, R);

    fn close(self, sink: &FeedbackSink<T>) -> (Stream<T>, R) {
        (self.feedback.feedback(sink), self.out)
    }
}

impl<T, B, E> LoopBody<T> for Result<B, E>
where
    B: LoopBody<T>,
{
    type Out = Result<B::Out, E>;

    fn close(self, sink: &FeedbackSink<T>) -> Result<B::Out, E> {
        self.map(|body| body.close(sink))
    }
}

/// Seals [`LoopBody`]: its shapes are this module's to add, so adding one is
/// never a break for a downstream crate that wrote its own.
mod loop_body {
    use super::{FeedbackLoop, Stream};

    pub trait Sealed {}
    impl<T> Sealed for Stream<T> {}
    impl<T, R> Sealed for FeedbackLoop<T, R> {}
    impl<B: Sealed, E> Sealed for Result<B, E> {}
}

/// Source constructors — the graph's entry points. An extension trait on
/// [`GraphBuilder`] so the source vocabulary is open the same way the
/// combinator vocabulary is.
pub trait SourceOps {
    /// A source that ticks at a fixed interval. The first tick is at the
    /// run's start time — engine time zero under
    /// `RunMode::HistoricalFrom(NanoTime::ZERO)` — and the next `period`
    /// after it.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn ticker(&self, period: Duration) -> Stream<()>;

    /// A source that ticks once with `value` on the first cycle.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn constant<T: Clone + Default + 'static>(&self, value: T) -> Stream<T>;

    /// An external source: values sent through the returned [`ExternalSource`]
    /// (from any thread or async task) tick the stream. Emits a [`Burst`] of
    /// every value that arrived since the last cycle — never latest-wins.
    /// Realtime mode only.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn external<T: Clone + Default + 'static>(&self) -> (Stream<Burst<T>>, ExternalSource<T>);

    /// A channel source fed by the returned [`ChannelSender`] (moved to
    /// another thread). Emits a [`Burst`] (never latest-wins) and runs in
    /// **both** modes — realtime (waker-driven) and historical (timestamped
    /// sends replayed deterministically on the graph clock; see
    /// [`Builder::channel`](crate::interp::Builder::channel)).
    ///
    /// # A historical run needs the sender closed
    ///
    /// A historical source reads ahead from `start` — before the first cycle —
    /// so it waits there for input. [`close`](ChannelSender::close) at the end
    /// of the feed is what ends the replay; dropping every sender does the same
    /// thing (mpsc disconnect). If a sender is still alive and silent the run
    /// parks in `start` indefinitely, and **`RunFor` cannot bound it**: no cycle
    /// has been counted and no engine time has advanced. After ten seconds the
    /// engine logs a `warn!` naming this, but the wait itself does not end.
    ///
    /// The shape that catches people is a sender bound but unused, which stays
    /// alive to the end of the enclosing scope:
    ///
    /// ```ignore
    /// let (incoming, _tx) = g.channel::<f64>();   // `_tx` is still a live sender
    /// runner.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(2))?;
    /// ```
    ///
    /// Realtime is unaffected — it is waker-driven and honours its bound whether
    /// or not anything ever arrives.
    ///
    /// # Ending a `RunFor::Forever` run
    ///
    /// A **`RunFor::Forever`** historical run ends when nothing is left
    /// scheduled: once every receiver has reached end-of-stream and every
    /// callback with work behind it — a `delay`, a `feedback` — has run. A
    /// `ticker` never runs out, so a backtest with one in it is bounded with
    /// `RunFor::Duration` / `Cycles`, which also keep ticking past the data
    /// for an explicit tail. See
    /// [`Builder::channel`](crate::interp::Builder::channel).
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn channel<T: Clone + Default + 'static>(&self) -> (Stream<Burst<T>>, ChannelSender<T>);

    /// [`channel`](Self::channel) with an optional transport bound. `None` is the
    /// unbounded default; `Some(n)` makes the producer→graph transport a bounded
    /// `sync_channel(n)`, so a producer sending faster than the graph drains
    /// **blocks** on `send` (back-pressure) instead of queueing an unbounded
    /// backlog. **Do not** bound a producer that fills the buffer *before the run
    /// starts* (e.g. a `replay_results` feed queued at wiring — with no running
    /// consumer to drain it, a bounded send blocks at wiring); use plain
    /// [`channel`](Self::channel) there.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn channel_bounded<T: Clone + Default + 'static>(
        &self,
        buffer: Option<usize>,
    ) -> (Stream<Burst<T>>, ChannelSender<T>);

    /// A [`channel`](Self::channel) whose payloads are **pooled**: the
    /// producer loans recycled buffers ([`PooledSender::loan`]), writes them
    /// in place, and sends the unique owner; the graph receives
    /// [`Pooled<T>`] handles (cheap non-atomic clones, `Deref<Target = T>`)
    /// whose last drop returns the buffer to the pool. Payload allocations
    /// are zero at steady state; the bounded pool (`capacity` buffers) is
    /// the backpressure. Note the bounds: `T` needs **no `Clone`** — the
    /// handle is what the graph clones. See the [`pool`](crate::pool)
    /// module docs for the design and the loan-budget rules.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn pooled_channel<T: Default + Send + 'static>(
        &self,
        capacity: usize,
    ) -> (Stream<Burst<Pooled<T>>>, PooledSender<T>);

    /// [`pooled_channel`](Self::pooled_channel) with a custom buffer
    /// constructor, called once per pool slot up front. Use it to pre-size
    /// interior capacity (e.g. `|| Book::with_depth(256)` backed by
    /// `Vec::with_capacity`) so even first uses avoid growth reallocation —
    /// and for payload types with no `Default`.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn pooled_channel_with<T, F>(
        &self,
        capacity: usize,
        init: F,
    ) -> (Stream<Burst<Pooled<T>>>, PooledSender<T>)
    where
        T: Send + 'static,
        F: Fn() -> T;

    /// A busy-poll source: `f` runs once per engine cycle, ticking on `Some`.
    /// Lossless and ordered — one value per cycle, no coalescing. The graph
    /// becomes a busy-spin loop: the kernel never parks. Realtime runs only.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn poll<T, F>(&self, f: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn() -> Option<T> + 'static;

    /// A [`channel`](SourceOps::channel)-fed source whose producer (thread /
    /// socket) is established in `start()` rather than at wiring — the
    /// **deferred-connection** primitive for I/O adapters. `setup` runs on each
    /// run start, is handed the [`ChannelSender`], connects/spawns the live
    /// producer, and returns a [`StopHandle`] dropped at teardown to stop it.
    /// The factory itself does **no** I/O, so adapter wiring (address parse,
    /// registry lookup, historical-mode rejection) stays pure and unit-testable;
    /// a `setup` error aborts the run at start with node context. See
    /// [`Builder::source_at_start`](crate::interp::Builder::source_at_start).
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn source_at_start<T, Setup>(&self, setup: Setup) -> Stream<Burst<T>>
    where
        T: Clone + Default + 'static,
        Setup: FnMut(ChannelSender<T>) -> Result<StopHandle> + 'static;

    /// Open a feedback edge: a source stream (no upstreams — the graph stays
    /// acyclic) plus the [`FeedbackSink`] that feeds it. Close the loop with
    /// [`StreamOps::feedback`]; values arrive on the source one cycle later.
    ///
    /// The lower-level half of [`feedback_loop`](Self::feedback_loop), which
    /// opens and closes the edge around one closure and is what to reach for
    /// first. Use the pair where a single closure cannot hold the loop — two
    /// cuts whose wiring interleaves.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn feedback<T>(&self) -> (Stream<T>, FeedbackSink<T>)
    where
        T: Clone + Default + PartialEq + 'static;

    /// Wire a feedback loop in one place: `body` is handed the fed-back
    /// stream — what the loop sent last cycle, one cycle late — and returns
    /// the stream to send round, or a [`FeedbackLoop`] naming that stream
    /// beside anything else it built that is wanted outside the loop.
    ///
    /// The edge is opened before `body` runs and closed on what it returns, so
    /// a loop cannot be left open (with the [`feedback`](Self::feedback) pair,
    /// a sink never closed compiles and sends nothing), and the fed-back type
    /// needs no turbofish: it is the type of the stream `body` returns. A
    /// closure inside `body` that reads the fed-back value may still need its
    /// parameter's type written (`|on: &bool| ..`), since rustc checks it
    /// before it reaches the return. What comes back is the loop's
    /// pass-through — the same values, ready to print or read — alone, or
    /// first in a `(feedback, out)` tuple for a [`FeedbackLoop`].
    ///
    /// A thermostat: each second the room warms half a degree if the heater
    /// was on and cools three tenths if not, and the heater is on while the
    /// room is below twenty degrees. The heater reads the temperature and the
    /// temperature reads the heater — a cycle, cut by the loop. In tenths of
    /// a degree:
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    ///
    /// let g = GraphBuilder::new();
    /// let (_heater, temp) = g.feedback_loop(|heater_was| {
    ///     let temp = g
    ///         .ticker(Duration::from_secs(1))
    ///         .join_passive(heater_was, |_, on: &bool| if *on { 5 } else { -3 })
    ///         .fold(200, |t: &mut i64, change: &i64| *t += change);
    ///     let heater = temp.map(|t: &i64| *t < 200);
    ///     FeedbackLoop { feedback: heater, out: temp }
    /// });
    /// let temps = temp.accumulate();
    ///
    /// let mut runner = g.build();
    /// runner
    ///     .run(
    ///         RunMode::HistoricalFrom(NanoTime::ZERO),
    ///         RunFor::Duration(Duration::from_secs(5)),
    ///     )
    ///     .unwrap();
    /// assert_eq!(runner.value(&temps), vec![197, 202, 199, 204, 201, 198]);
    /// ```
    ///
    /// A loop with nothing to hand out returns the stream alone:
    /// `g.feedback_loop(|was| was.map(..))`. A body that wires something
    /// fallible returns a `Result` and uses `?` inside — `Result` is
    /// `#[must_use]`, so the error cannot be dropped. Like closing a cut with
    /// [`StreamOps::feedback`], it is not `#[must_use]`: a loop whose
    /// outputs are all read inside `body` is a statement.
    fn feedback_loop<T, B, F>(&self, body: F) -> B::Out
    where
        T: Clone + Default + PartialEq + 'static,
        B: LoopBody<T>,
        F: FnOnce(&Stream<T>) -> B;

    /// A source that never ticks (the legacy `never`). Useful as an inert
    /// trigger — e.g. a [`delay_with_reset`](StreamOps::delay_with_reset) that
    /// never resets behaves like a plain [`delay`](StreamOps::delay).
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn never(&self) -> Stream<()>;

    /// Run a producer sub-graph on its own worker thread and surface its output
    /// here as a [`Burst`] stream.
    ///
    /// `build` runs **on the worker thread** at run start: it wires a fresh graph
    /// with the [`GraphBuilder`] it is handed and returns the stream to forward.
    /// The worker runs that graph under the *same* run mode and bound as this one
    /// and sends each value back over the channel layer — timestamped, so a
    /// historical replay stays deterministic (one value per instant, grouped into
    /// the delivered burst). The worker thread is joined at teardown; a worker
    /// error aborts this run, and so does a panic in the worker, if it comes
    /// while this run is still reading from it.
    ///
    /// wingfoil's ergonomic twin of legacy `producer()` — the thread-offload half of
    /// `graph_node`. It wraps the channel + `send_at` + `close` + join plumbing
    /// the `threading` example otherwise spells out by hand.
    fn spawn<U, F>(&self, build: F) -> Stream<Burst<U>>
    where
        U: Clone + Default + Send + 'static,
        F: FnOnce(&GraphBuilder) -> Stream<U> + Send + 'static;

    /// [`spawn`](Self::spawn) with an optional bound on the worker→graph channel:
    /// `None` unbounded (default), `Some(n)` back-pressures the worker (it blocks
    /// producing once `n` values are queued unread, in realtime — historical
    /// drains in lock-step regardless).
    fn spawn_bounded<U, F>(&self, buffer: Option<usize>, build: F) -> Stream<Burst<U>>
    where
        U: Clone + Default + Send + 'static,
        F: FnOnce(&GraphBuilder) -> Stream<U> + Send + 'static;
}

/// Joins a [`SourceOps::spawn`] worker thread when the run tears down — held only
/// for its `Drop` by a [`StopHandle`]. The `spawn` worker is a self-bounded
/// producer (it ends at its inherited run bound), so a plain join suffices.
struct JoinOnDrop(Option<std::thread::JoinHandle<()>>, Stopping);

/// Set as a run's teardown is about to join a worker: the graph has stopped
/// reading, so a worker with a panic to report must not wait on a full buffer.
type Stopping = std::sync::Arc<std::sync::atomic::AtomicBool>;

impl Drop for JoinOnDrop {
    fn drop(&mut self) {
        self.1.store(true, std::sync::atomic::Ordering::Release);
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

/// Tears down a [`StreamOps::spawn_map`] worker: closes its **input** so the
/// lock-step reader sees end-of-stream and its run ends, *then* joins. Without the
/// close the worker would block forever awaiting an input the driving graph has
/// stopped sending (e.g. after a `limit`), and the join would hang.
struct WorkerGuard<I> {
    input: Rc<RefCell<Option<ChannelSender<I>>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    stopping: Stopping,
}

impl<I> Drop for WorkerGuard<I> {
    fn drop(&mut self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(s) = self.input.borrow().as_ref() {
            s.close();
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// What a panic said, for an error message.
pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = panic.downcast_ref::<&str>() {
        message
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message
    } else {
        "(no message)"
    }
}

/// Run a worker thread's body, and hand a panic in it to `report` as an error.
///
/// A worker that panics closes nothing and sends nothing, and its channel stays
/// open, because the source on the graph's side keeps a sender of its own. The
/// graph would wait on it for ever in a backtest, and in real time run on
/// without its source. Nothing the worker held is used again, so unwind safety
/// is not in question.
fn report_panic(what: &str, body: impl FnOnce(), report: impl FnOnce(anyhow::Error)) {
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        report(anyhow::anyhow!(
            "{what}: the worker panicked: {}",
            panic_message(&*panic)
        ));
    }
}

/// The worker-thread body of [`SourceOps::spawn`]: wire the producer sub-graph,
/// forward each timestamped value over `sender`, run under the caller's bound,
/// and close (or surface a worker error) on the way out.
fn run_worker_source<U, F>(build: F, sender: ChannelSender<U>, run_mode: RunMode, run_for: RunFor)
where
    U: Clone + Default + Send + 'static,
    F: FnOnce(&GraphBuilder) -> Stream<U>,
{
    let wg = GraphBuilder::new();
    let out = build(&wg);
    let forward = sender.clone();
    let _sink = out.with_time().for_each(move |tv: &(NanoTime, U)| {
        // send_at replays deterministically at graph time in historical mode and
        // is treated as a plain send (stamp ignored) in realtime.
        forward.send_at(tv.1.clone(), tv.0);
        Ok(())
    });
    let mut runner = wg.build();
    match runner.run(run_mode, run_for) {
        // Signal end-of-stream so the receiving graph winds down once drained.
        Ok(()) => {
            sender.close();
        }
        // Propagate the worker's failure into the driving graph, aborting its run.
        Err(e) => {
            sender.send_error(e);
        }
    }
}

/// The worker-thread body of [`StreamOps::spawn_map`]: build a graph whose source
/// is a lock-step input channel (fed by the driving graph), run `build` over it,
/// forward each timestamped result back over `to_main`, and hand the input sender
/// back to the driving graph over `sender_back` so it can start feeding.
fn run_worker_map<I, O, F>(
    build: F,
    to_main: ChannelSender<O>,
    sender_back: std::sync::mpsc::Sender<ChannelSender<I>>,
    buffer: Option<usize>,
    run_mode: RunMode,
    run_for: RunFor,
) where
    I: Clone + Default + Send + 'static,
    O: Clone + Default + Send + 'static,
    F: FnOnce(Stream<Burst<I>>) -> Stream<O>,
{
    let wg = GraphBuilder::new();
    // Lock-step input: one value per instant, no read-ahead, so the worker never
    // blocks on input the driving graph cannot send while it awaits this output.
    let (in_handle, sender_in) = wg.with_builder(|b| b.channel_lockstep::<I>(buffer));
    let in_stream: Stream<Burst<I>> = wg.wrap(in_handle);
    // Hand the input sender back; if the driving graph has gone, there is nothing
    // to run.
    if sender_back.send(sender_in).is_err() {
        return;
    }
    let out = build(in_stream);
    let forward = to_main.clone();
    let _sink = out.with_time().for_each(move |tv: &(NanoTime, O)| {
        forward.send_at(tv.1.clone(), tv.0);
        Ok(())
    });
    let mut runner = wg.build();
    match runner.run(run_mode, run_for) {
        Ok(()) => {
            to_main.close();
        }
        Err(e) => {
            to_main.send_error(e);
        }
    }
}

impl SourceOps for GraphBuilder {
    __wf_fluent_ticker!();

    __wf_fluent_constant!();

    fn external<T: Clone + Default + 'static>(&self) -> (Stream<Burst<T>>, ExternalSource<T>) {
        let (handle, source) = self.with_builder(|b| b.external());
        (self.wrap(handle), source)
    }

    fn channel<T: Clone + Default + 'static>(&self) -> (Stream<Burst<T>>, ChannelSender<T>) {
        self.channel_bounded(None)
    }

    fn channel_bounded<T: Clone + Default + 'static>(
        &self,
        buffer: Option<usize>,
    ) -> (Stream<Burst<T>>, ChannelSender<T>) {
        let (handle, sender) = self.with_builder(|b| b.channel_bounded::<T>(buffer));
        (self.wrap(handle), sender)
    }

    fn pooled_channel<T: Default + Send + 'static>(
        &self,
        capacity: usize,
    ) -> (Stream<Burst<Pooled<T>>>, PooledSender<T>) {
        self.pooled_channel_with(capacity, T::default)
    }

    fn pooled_channel_with<T, F>(
        &self,
        capacity: usize,
        init: F,
    ) -> (Stream<Burst<Pooled<T>>>, PooledSender<T>)
    where
        T: Send + 'static,
        F: Fn() -> T,
    {
        let (handle, sender) = self.with_builder(|b| b.pooled_channel(capacity, init));
        (self.wrap(handle), sender)
    }

    fn poll<T, F>(&self, f: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn() -> Option<T> + 'static,
    {
        self.source(|b| b.poll(f))
    }

    fn source_at_start<T, Setup>(&self, setup: Setup) -> Stream<Burst<T>>
    where
        T: Clone + Default + 'static,
        Setup: FnMut(ChannelSender<T>) -> Result<StopHandle> + 'static,
    {
        let handle = self.with_builder(|b| b.source_at_start(setup));
        self.wrap(handle)
    }

    fn feedback<T>(&self) -> (Stream<T>, FeedbackSink<T>)
    where
        T: Clone + Default + PartialEq + 'static,
    {
        let (handle, sink) = self.with_builder(|b| b.feedback::<T>());
        (self.wrap(handle), sink)
    }

    fn feedback_loop<T, B, F>(&self, body: F) -> B::Out
    where
        T: Clone + Default + PartialEq + 'static,
        B: LoopBody<T>,
        F: FnOnce(&Stream<T>) -> B,
    {
        let (was, sink) = self.feedback::<T>();
        body(&was).close(&sink)
    }

    fn never(&self) -> Stream<()> {
        self.source(|b| b.never())
    }

    fn spawn<U, F>(&self, build: F) -> Stream<Burst<U>>
    where
        U: Clone + Default + Send + 'static,
        F: FnOnce(&GraphBuilder) -> Stream<U> + Send + 'static,
    {
        self.spawn_bounded(None, build)
    }

    fn spawn_bounded<U, F>(&self, buffer: Option<usize>, build: F) -> Stream<Burst<U>>
    where
        U: Clone + Default + Send + 'static,
        F: FnOnce(&GraphBuilder) -> Stream<U> + Send + 'static,
    {
        // `build` runs once, on the worker thread, at run start; wrap it so the
        // `FnMut` setup can move it out (the backing channel source is single-run,
        // so `setup` fires exactly once). The `Rc` stays on this thread; only the
        // moved-out `F` (which is `Send`) crosses to the worker.
        let build = Rc::new(RefCell::new(Some(build)));
        let handle = self.with_builder(move |b| {
            b.source_at_start_with_params(buffer, move |sender, run_mode, run_for, _start_time| {
                let build = build.borrow_mut().take().expect(
                    "invariant: spawn worker built once per run (backing channel is single-run)",
                );
                let on_panic = sender.clone();
                let stopping = Stopping::default();
                let give_up = stopping.clone();
                let worker = std::thread::spawn(move || {
                    let run = || run_worker_source(build, sender, run_mode, run_for);
                    report_panic("spawn", run, |e| {
                        on_panic.send_error_unless(e, &give_up);
                    });
                });
                Ok(StopHandle::new(JoinOnDrop(Some(worker), stopping)))
            })
        });
        self.wrap(handle)
    }
}

/// A typed stream in a graph under construction. Combinators live in the
/// [`StreamOps`] extension trait (and others), so `use`ing the trait enables
/// chaining: `g.ticker(p).count().map(|i| i * 2)`. [`build`](Stream::build)
/// closes the chain, so wiring, building and running can be one expression.
///
/// Like the [`GraphBuilder`] it came from, a `Stream` is **`!Send` and
/// `!Sync`** (it holds the same `Rc<RefCell<Builder>>`), so it cannot be moved
/// to another thread — see [`GraphBuilder`]'s *"Not `Send`, by design"* for
/// why, and for the channel-layer crossings to use instead. A closure passed
/// to a combinator runs on the graph thread and so needs no `Send` bound
/// either; the ones that *do* require `Send` ([`StreamOps::spawn_map`],
/// [`SourceOps::spawn`]) say so in their signatures, because those are exactly
/// the ones that cross.
pub struct Stream<T> {
    inner: Rc<RefCell<Builder>>,
    /// Shared with the owning [`GraphBuilder`]: set once the graph is built, so
    /// wiring from a retained `Stream` afterwards fails loudly (see
    /// [`Stream::wire`]).
    built: Rc<Cell<bool>>,
    handle: Handle<T>,
}

impl<T> Clone for Stream<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            built: self.built.clone(),
            handle: self.handle,
        }
    }
}

impl<T> AsHandle<T> for Stream<T> {
    fn as_handle(&self) -> Handle<T> {
        self.handle
    }
}

impl<T> AsHandle<T> for &Stream<T> {
    fn as_handle(&self) -> Handle<T> {
        self.handle
    }
}

impl<T> Stream<T> {
    /// The underlying engine handle (for [`Runner::value`]).
    pub fn handle(&self) -> Handle<T> {
        self.handle
    }

    /// A [`GraphBuilder`] view onto the same graph this stream belongs to.
    /// Sink combinators (e.g. the async adapter `*_pub`/`*_write` traits) use it
    /// to reach builder-level services such as the graph-owned async runtime,
    /// since they receive `self: Stream`, not the builder. Cheap — clones the two
    /// shared `Rc`s.
    pub fn graph(&self) -> GraphBuilder {
        GraphBuilder {
            inner: self.inner.clone(),
            built: self.built.clone(),
        }
    }

    /// Extension point for combinator traits ([`StreamOps`],
    /// [`StatisticsOps`](crate::adapters::statistics::StatisticsOps), and third-party op
    /// traits): run a wiring closure with the [`Builder`] and this stream's
    /// handle, wrapping the produced handle as a new stream. Every combinator
    /// is a one-liner over this — e.g. `self.wire(|b, h| b.map(h, f))` — so an
    /// op trait never touches the builder's internals.
    pub fn wire<B, F>(&self, f: F) -> Stream<B>
    where
        F: FnOnce(&mut Builder, Handle<T>) -> Handle<B>,
    {
        assert!(
            !self.built.get(),
            "invariant: wiring a Stream after GraphBuilder::build(); the graph \
             is already consumed. Wire all nodes before calling build()"
        );
        let handle = f(&mut self.inner.borrow_mut(), self.handle);
        Stream {
            inner: self.inner.clone(),
            built: self.built.clone(),
            handle,
        }
    }

    /// The shared value slot backing this stream. Used by the `nitro!`
    /// macro's `nested` expansion to read composite inputs. Returns a
    /// [`SlotRef`] — the frozen access boundary — not the concrete cell, so the
    /// value store can move to an arena later without changing this hook.
    #[doc(hidden)]
    pub fn __slot(&self) -> SlotRef<T>
    where
        T: 'static,
    {
        self.inner.borrow().slot(self.handle)
    }

    /// The value slot backing this stream, for reading its current value from
    /// inside a [`custom_node`](GraphBuilder::custom_node) cycle closure.
    ///
    /// Capture the returned [`SlotRef`] at wiring time and `borrow()` it each
    /// cycle to read the upstream's current value — this is how a custom node
    /// reaches its upstreams, the wingfoil analogue of a legacy `MutableNode`
    /// reading the `Rc<dyn Stream>`s it holds. The scheduler's single-fire,
    /// wiring-ordered dispatch guarantees the upstream has already written its
    /// slot this cycle before the custom node reads it.
    pub fn value_slot(&self) -> SlotRef<T>
    where
        T: 'static,
    {
        self.inner.borrow().slot(self.handle)
    }

    /// Consume the wired graph this stream belongs to into a [`Runner`] —
    /// [`GraphBuilder::build`] reached from the end of a chain, so a whole
    /// program can be one expression:
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{RunFor, RunMode};
    ///
    /// GraphBuilder::new()
    ///     .ticker(Duration::from_secs(1))
    ///     .count()
    ///     .map(|i| format!("hello, world {i}"))
    ///     .print()
    ///     .build()
    ///     .run(RunMode::RealTime, RunFor::Cycles(3))
    ///     .unwrap();
    /// ```
    ///
    /// It builds the *graph*, not this stream: which stream you call it on
    /// makes no difference, and every other stream wired from the same
    /// [`GraphBuilder`] stays usable as a value handle
    /// (`runner.value(&stream)`). Carries the same **call-once** precondition
    /// as [`GraphBuilder::build`] — a second `build()`, from any stream or the
    /// builder itself, panics rather than returning an empty [`Runner`]. When
    /// you need to read values back, keep the builder and the streams in
    /// bindings instead of chaining.
    pub fn build(&self) -> Runner {
        self.graph().build()
    }

    /// Erase this stream to an [`Upstream`] edge for
    /// [`custom_node`](GraphBuilder::custom_node). A custom node's upstreams may
    /// have different value types, so they are declared type-erased; only the
    /// node index matters for dispatch.
    pub fn upstream(&self) -> Upstream {
        Upstream {
            idx: self.handle.index(),
        }
    }
}

/// A type-erased reference to an already-wired node, used to declare a
/// [`custom_node`](GraphBuilder::custom_node)'s upstream edges regardless of
/// the upstreams' value types (only the node index matters for scheduling).
/// Build one with [`Stream::upstream`] or the `From<&Stream<T>>` impl.
#[derive(Clone, Copy)]
pub struct Upstream {
    idx: usize,
}

impl<T> From<&Stream<T>> for Upstream {
    fn from(stream: &Stream<T>) -> Self {
        stream.upstream()
    }
}

/// The core stream combinators — an extension trait on [`Stream<T>`]. `use`
/// it (or `wingfoil::prelude::*`) to chain. Adapter-specific ops live in
/// their own traits (e.g. [`StatisticsOps`](crate::adapters::statistics::StatisticsOps)).
pub trait StreamOps<T>: Sized {
    /// Apply a closure to each value.
    ///
    /// The closure runs for every value and each result ticks downstream. It
    /// takes the value by **reference** — `|n: &u64| n * 2`, or a pattern
    /// like `|(time, value)|` after [`with_time`](StreamOps::with_time) — as
    /// every combinator's closure here does.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    ///
    /// let g = GraphBuilder::new();
    /// let doubled = g.ticker(Duration::from_nanos(10)).count().map(|n| n * 2).accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(3)).unwrap();
    /// assert_eq!(vec![2u64, 4, 6], r.value(&doubled));
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn map<B, F>(&self, f: F) -> Stream<B>
    where
        B: Clone + Default + 'static,
        F: Fn(&T) -> B + 'static;

    /// Apply a fallible closure to each value; a returned `Err` aborts the
    /// run with context.
    ///
    /// Successful values emit normally; returning `Err` stops the run after
    /// preserving the values already produced.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    ///
    /// let g = GraphBuilder::new();
    /// let values = g.ticker(Duration::from_nanos(10)).count().try_map(|n: &u64| {
    ///     (*n < 3).then_some(n * 10).ok_or_else(|| anyhow::anyhow!("count reached {n}"))
    /// }).accumulate();
    /// let mut r = g.build();
    /// let error = r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(3)).unwrap_err();
    /// assert_eq!(vec![10u64, 20], r.value(&values));
    /// assert!(format!("{error:#}").contains("count reached 3"));
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn try_map<B, F>(&self, f: F) -> Stream<B>
    where
        B: Clone + Default + 'static,
        F: Fn(&T) -> Result<B> + 'static;

    /// Map and filter in one pass: `f` returns `(value, emit?)`.
    ///
    /// A false emit flag stays quiet without stopping later values.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    ///
    /// let g = GraphBuilder::new();
    /// let even_tens = g.ticker(Duration::from_nanos(10)).count()
    ///     .map_filter(|n: &u64| (n * 10, n % 2 == 0)).accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(vec![20u64, 40], r.value(&even_tens));
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn map_filter<B, F>(&self, f: F) -> Stream<B>
    where
        B: Clone + Default + 'static,
        F: Fn(&T) -> (B, bool) + 'static;

    /// Fallible [`map_filter`](StreamOps::map_filter): `f` returns
    /// `Result<(value, emit?)>`, mapping and filtering in one pass. `Ok((v,
    /// true))` ticks `v`; `Ok((_, false))` means no value this tick and the
    /// run continues; `Err(e)` aborts the run with `e` as context — `false`
    /// and `Err` are not interchangeable.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn try_map_filter<B, F>(&self, f: F) -> Stream<B>
    where
        B: Clone + Default + 'static,
        F: Fn(&T) -> Result<(B, bool)> + 'static;

    /// Map and filter in one pass with an `Option`, spelled the way
    /// [`Iterator::filter_map`](std::iter::Iterator::filter_map) is: tick the
    /// returned `Some`, and stay **quiet** on `None` — the downstream does not
    /// tick at all on a dropped value.
    ///
    /// Sugar over [`map_filter`](StreamOps::map_filter), which is the same op
    /// with the emit decision carried beside the value as `(B, bool)`. Reach
    /// for `map_filter` when there is a meaningful value to carry on the
    /// don't-emit branch; reach for this one — and for
    /// [`Stream::filter_none`] when the stream is already `Stream<Option<B>>`
    /// — the rest of the time. `B: Default` is not a hidden cost of the sugar:
    /// every op's output slot is seeded with `Out::default()`, so `map_filter`
    /// requires it too.
    ///
    /// **This spelling has no fallible twin, deliberately.**
    /// [`try_map_filter`](StreamOps::try_map_filter) is the `try_` counterpart
    /// of `map_filter` — `try_` plus the exact base name — and mirrors that
    /// method's `Result<(value, emit?)>` shape, not this one's `Option`. The
    /// two are neighbours here, not an infallible/fallible pair; for a fallible
    /// `Option` decision, return `Ok((v, true))` / `Ok((_, false))` from
    /// `try_map_filter`.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    ///
    /// let g = GraphBuilder::new();
    /// // counts 1..=4; keep the squares of the odd counts → 1, 9
    /// let odd_squares = g
    ///     .ticker(Duration::from_nanos(10))
    ///     .count()
    ///     .filter_map(|n: &u64| if n % 2 == 1 { Some(n * n) } else { None })
    ///     .accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4))
    ///     .unwrap();
    /// assert_eq!(vec![1u64, 9], r.value(&odd_squares));
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn filter_map<B, F>(&self, f: F) -> Stream<B>
    where
        B: Clone + Default + 'static,
        F: Fn(&T) -> Option<B> + 'static;

    /// Pair each value with the current engine time: `(time, value)`.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let timed = g.ticker(Duration::from_nanos(10)).count().with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::new(100)), RunFor::Cycles(3)).unwrap();
    /// assert_eq!(vec![(NanoTime::new(100), 1), (NanoTime::new(110), 2),
    ///     (NanoTime::new(120), 3)], r.value(&timed));
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn with_time(&self) -> Stream<(NanoTime, T)>
    where
        T: Clone + 'static;

    /// Emit the current engine time whenever this stream ticks.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let times = g.ticker(Duration::from_nanos(10)).ticked_at().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::new(100)), RunFor::Cycles(3)).unwrap();
    /// assert_eq!(vec![NanoTime::new(100), NanoTime::new(110), NanoTime::new(120)],
    ///     r.value(&times));
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn ticked_at(&self) -> Stream<NanoTime>
    where
        T: 'static;

    /// Emit elapsed engine time (`now - start`) whenever this stream ticks.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let elapsed = g.ticker(Duration::from_nanos(10)).ticked_at_elapsed().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::new(100)), RunFor::Cycles(3)).unwrap();
    /// assert_eq!(vec![NanoTime::ZERO, NanoTime::new(10), NanoTime::new(20)],
    ///     r.value(&elapsed));
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn ticked_at_elapsed(&self) -> Stream<NanoTime>
    where
        T: 'static;

    /// Running count of ticks: 1, 2, 3, … — regardless of what this stream
    /// carries. The values are counted, not inspected, so this is the tick
    /// count of any stream, not just a `Stream<()>` clock.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn count(&self) -> Stream<u64>
    where
        T: 'static;

    /// Fold values into an accumulator, emitting it after each fold. The
    /// closure mutates the accumulator in place; [`scan`](StreamOps::scan) is
    /// the same op with the closure returning the new accumulator instead.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn fold<B, F>(&self, init: B, f: F) -> Stream<B>
    where
        B: Clone + 'static,
        F: Fn(&mut B, &T) + 'static;

    /// Fold values into an accumulator, the closure **returning** the new
    /// accumulator; emits it after each fold.
    ///
    /// The value-returning twin of [`fold`](StreamOps::fold) — same
    /// semantics, same tick behaviour, the closure spelled the way
    /// [`Iterator::fold`](std::iter::Iterator::fold) and Rx's `scan` spell it:
    ///
    /// ```text
    /// count.fold(0u64, |acc, v| *acc += v)   // mutate in place
    /// count.scan(0u64, |acc, v| acc + v)     // return the new value
    /// ```
    ///
    /// Prefer `fold` when the accumulator is expensive to rebuild (a `Vec`, a
    /// map, an order book) and `scan` when it is a small `Copy` value. See
    /// [`Scan`](crate::ops::Scan) for the full cost note.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn scan<B, F>(&self, init: B, f: F) -> Stream<B>
    where
        B: Clone + 'static,
        F: Fn(&B, &T) -> B + 'static;

    /// Collect every emitted value into a `Vec`.
    ///
    /// **A test/inspection instrument, not an output edge.** It grows one
    /// entry per tick for the whole run and clones the whole `Vec` on every
    /// tick, so it is unbounded in a realtime graph. Use it where a bounded
    /// run needs its entire sequence in one value afterwards — asserting
    /// values *and* tick times (`with_time().accumulate()`), or tying two runs
    /// out against each other. To emit values as the run progresses, use
    /// [`print`](StreamOps::print), [`logged`](StreamOps::logged),
    /// [`for_each`](StreamOps::for_each) /
    /// [`for_each_mut`](StreamOps::for_each_mut) or
    /// [`inspect`](StreamOps::inspect); for a bounded look-back, use
    /// [`window`](StreamOps::window) or [`buffer`](StreamOps::buffer). See
    /// [`ops::Accumulate`](crate::ops::Accumulate).
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn accumulate(&self) -> Stream<Vec<T>>
    where
        T: Clone + Default + 'static;

    /// Combine with another stream; ticks when either input ticks.
    ///
    /// Compare the same inputs under [`join_passive`](StreamOps::join_passive):
    /// here the fast input also triggers output, reading the slow held value.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let slow = g.ticker(Duration::from_nanos(20)).count();
    /// let fast = g.ticker(Duration::from_nanos(10)).count();
    /// let joined = slow.join(&fast, |s, f| (*s, *f)).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(r.value(&joined), vec![
    ///     (NanoTime::new(0), (1, 1)), (NanoTime::new(10), (1, 2)),
    ///     (NanoTime::new(20), (2, 3)), (NanoTime::new(30), (2, 4)),
    /// ]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn join<B, C, F>(&self, other: &Stream<B>, f: F) -> Stream<C>
    where
        B: 'static,
        C: Clone + Default + 'static,
        F: Fn(&T, &B) -> C + 'static;

    /// Combine with another stream read *passively*: this stream triggers the
    /// combine, `other`'s current value is read but does not trigger — the
    /// `bimap(Active, Passive)` shape a feedback input takes.
    ///
    /// Unlike [`join`](StreamOps::join) on these same inputs, the fast ticks
    /// at 10ns and 30ns do not emit. At 20ns both tick, so the fresh fast value
    /// is read rather than its previous value.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let slow = g.ticker(Duration::from_nanos(20)).count();
    /// let fast = g.ticker(Duration::from_nanos(10)).count();
    /// let joined = slow.join_passive(&fast, |s, f| (*s, *f)).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(r.value(&joined), vec![
    ///     (NanoTime::new(0), (1, 1)), (NanoTime::new(20), (2, 3)),
    /// ]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn join_passive<B, C, F>(&self, other: &Stream<B>, f: F) -> Stream<C>
    where
        B: 'static,
        C: Clone + Default + 'static,
        F: Fn(&T, &B) -> C + 'static;

    /// Combine three streams (all active); ticks when any input ticks.
    ///
    /// The second and third inputs tick alone at 10ns and 15ns; at 20ns the
    /// first two tick together, combining their fresh values with the held third.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::{prelude::*, NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let a = g.ticker(Duration::from_nanos(20)).count();
    /// let b = g.ticker(Duration::from_nanos(10)).count();
    /// let c = g.ticker(Duration::from_nanos(15)).count();
    /// let joined = a.join3(&b, &c, |a, b, c| (*a, *b, *c)).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap();
    /// assert_eq!(r.value(&joined), vec![
    ///     (NanoTime::new(0), (1, 1, 1)), (NanoTime::new(10), (1, 2, 1)),
    ///     (NanoTime::new(15), (1, 2, 2)), (NanoTime::new(20), (2, 3, 2)),
    ///     (NanoTime::new(30), (2, 4, 3)),
    /// ]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn join3<B, C, D, F>(&self, b: &Stream<B>, c: &Stream<C>, f: F) -> Stream<D>
    where
        B: 'static,
        C: 'static,
        D: Clone + Default + 'static,
        F: Fn(&T, &B, &C) -> D + 'static;

    /// Combine with another stream via a *fallible* closure — the `try_`
    /// counterpart to [`join`](StreamOps::join). Both inputs active; a returned
    /// `Err` aborts the run with context (the legacy `try_bimap`).
    ///
    /// Both inputs trigger output until the fast counter reaches 3 at 20ns.
    /// The earlier outputs remain readable after the error.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::{prelude::*, NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let slow = g.ticker(Duration::from_nanos(20)).count();
    /// let fast = g.ticker(Duration::from_nanos(10)).count();
    /// let joined = slow.try_join(&fast, |s, f| {
    ///     anyhow::ensure!(*f < 3, "fast limit reached");
    ///     Ok((*s, *f))
    /// }).with_time().accumulate();
    /// let mut r = g.build();
    /// let err = r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap_err();
    /// assert!(err.to_string().contains("cycle"));
    /// assert_eq!(err.root_cause().to_string(), "fast limit reached");
    /// assert_eq!(r.value(&joined), vec![(NanoTime::new(0), (1, 1)), (NanoTime::new(10), (1, 2))]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn try_join<B, C, F>(&self, other: &Stream<B>, f: F) -> Stream<C>
    where
        B: 'static,
        C: Clone + Default + 'static,
        F: Fn(&T, &B) -> Result<C> + 'static;

    /// [`join_passive`](StreamOps::join_passive) with a *fallible* closure:
    /// this stream triggers the combine, `other` is read passively, and a
    /// returned `Err` aborts the run with context.
    ///
    /// With the same inputs and closure as [`try_join`](StreamOps::try_join),
    /// the passive tick at 10ns emits nothing; the active tick at 20ns errors.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::{prelude::*, NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let slow = g.ticker(Duration::from_nanos(20)).count();
    /// let fast = g.ticker(Duration::from_nanos(10)).count();
    /// let joined = slow.try_join_passive(&fast, |s, f| {
    ///     anyhow::ensure!(*f < 3, "fast limit reached");
    ///     Ok((*s, *f))
    /// }).with_time().accumulate();
    /// let mut r = g.build();
    /// let err = r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap_err();
    /// assert!(err.to_string().contains("cycle"));
    /// assert_eq!(err.root_cause().to_string(), "fast limit reached");
    /// assert_eq!(r.value(&joined), vec![(NanoTime::new(0), (1, 1))]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn try_join_passive<B, C, F>(&self, other: &Stream<B>, f: F) -> Stream<C>
    where
        B: 'static,
        C: Clone + Default + 'static,
        F: Fn(&T, &B) -> Result<C> + 'static;

    /// Combine three streams (all active) via a *fallible* closure — the
    /// `try_` counterpart to [`join3`](StreamOps::join3). A returned `Err`
    /// aborts the run with context (the legacy `try_trimap`).
    ///
    /// The third input triggers the error at 15ns; earlier outputs are kept.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::{prelude::*, NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let a = g.ticker(Duration::from_nanos(20)).count();
    /// let b = g.ticker(Duration::from_nanos(10)).count();
    /// let c = g.ticker(Duration::from_nanos(15)).count();
    /// let joined = a.try_join3(&b, &c, |a, b, c| {
    ///     anyhow::ensure!(*c < 2, "third input limit reached"); Ok((*a, *b, *c))
    /// }).with_time().accumulate();
    /// let mut r = g.build();
    /// let err = r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap_err();
    /// assert!(err.to_string().contains("cycle"));
    /// assert_eq!(err.root_cause().to_string(), "third input limit reached");
    /// assert_eq!(r.value(&joined), vec![(NanoTime::new(0), (1, 1, 1)), (NanoTime::new(10), (1, 2, 1))]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn try_join3<B, C, D, F>(&self, b: &Stream<B>, c: &Stream<C>, f: F) -> Stream<D>
    where
        B: 'static,
        C: 'static,
        D: Clone + Default + 'static,
        F: Fn(&T, &B, &C) -> Result<D> + 'static;

    /// Emit when either this stream or `condition` ticks while the condition's
    /// current value is true. Condition ticks resample the held source after the
    /// first source tick; before that, the filter stays quiet.
    ///
    /// Gates on a *stream*. When the test is a pure function of this stream's
    /// own value, [`filter_value`](StreamOps::filter_value) says it in one
    /// node and without a second stream.
    ///
    /// The true condition cannot emit before the first source tick. At 30ns
    /// the source ticks while the condition is false; at 40ns the condition
    /// alone ticks true and emits that held value.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let source = g.ticker(Duration::from_nanos(30)).count().skip(1);
    /// let condition = g.ticker(Duration::from_nanos(10)).count().map(|n| n % 2 == 1);
    /// let filtered = source.filter(&condition).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(7)).unwrap();
    /// assert_eq!(r.value(&filtered), vec![
    ///     (NanoTime::new(40), 2), (NanoTime::new(60), 3),
    /// ]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn filter(&self, condition: &Stream<bool>) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Emit only the values `predicate` accepts — the predicate twin of
    /// [`filter`](StreamOps::filter).
    /// The predicate runs only when this stream ticks, so it never resamples a
    /// held value.
    ///
    /// ```text
    /// price.filter_value(|p| *p > 100.0)
    /// ```
    ///
    /// Use this when the condition is a pure function of the value being
    /// gated, and [`filter`](StreamOps::filter) when the condition is itself a
    /// stream — derived from other inputs, shared between gates, or ticking on
    /// its own schedule. Neither is sugar for the other: a `Stream<bool>`
    /// deliberately carries a value that may be stale relative to this tick (it
    /// is a latch), where a predicate always sees the value it is gating.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn filter_value<F>(&self, predicate: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn(&T) -> bool + 'static;

    /// Emit the current value whenever `trigger` ticks (passive read).
    ///
    /// The trigger does not wait for the source's first tick: here it reads
    /// the initial zero. Source-only ticks at 20ns and 40ns do not emit;
    /// when both tick at 60ns, the trigger reads the fresh source value.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let source = g.ticker(Duration::from_nanos(20)).count().skip(1);
    /// let trigger = g.ticker(Duration::from_nanos(30));
    /// let sampled = source.sample(&trigger).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap();
    /// assert_eq!(r.value(&sampled), vec![
    ///     (NanoTime::new(0), 0), (NanoTime::new(30), 2), (NanoTime::new(60), 4),
    /// ]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn sample(&self, trigger: &Stream<()>) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Merge with another stream; the earliest-supplied ticked input wins.
    ///
    /// **Lossy on a same-cycle tie.** A merge emits at most one value per
    /// cycle, so when both inputs tick in the same cycle this stream's value is
    /// emitted and `other`'s is *dropped* — not queued, not emitted next cycle.
    /// `other`'s own slot still holds the value, so anything reading *that*
    /// stream sees it; nothing downstream of the merge does. Same shape as
    /// [`collapse`](StreamOps::collapse)'s loss: fine for a
    /// latest-value-wins signal, wrong for an event stream where every value
    /// must arrive — and load-dependent, so the ties (and the loss) may not
    /// appear until a producer speeds up. There is no merge variant that keeps
    /// both — [`merge_all`](StreamOps::merge_all) and
    /// [`MergeN`](crate::ops::MergeN) have the same one-winner rule. Where
    /// nothing may be dropped, use [`join`](StreamOps::join) instead: it ticks
    /// when either input ticks and its closure is handed *both* values, so a
    /// tie is something you handle rather than something you lose.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let slow = g.ticker(Duration::from_nanos(20)).count();
    /// let fast = g.ticker(Duration::from_nanos(10)).count().map(|n| *n + 100);
    /// let merged = slow.merge(&fast).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(r.value(&merged), vec![
    ///     (NanoTime::new(0), 1), (NanoTime::new(10), 102),
    ///     (NanoTime::new(20), 2), (NanoTime::new(30), 104),
    /// ]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn merge(&self, other: &Stream<T>) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Merge this stream with every stream in `others` into one — the n-ary
    /// `merge`. On a same-cycle tie the earliest-supplied ticked input wins:
    /// this stream first, then `others` in slice order. `merge_all(&[])` is
    /// just this stream.
    ///
    /// Wires a **single** n-ary [`MergeN`](crate::ops::MergeN) node — legacy
    /// `merge(vec)`'s twin — not a left-associated chain of 2-ary
    /// [`merge`](StreamOps::merge)s. The two are semantically identical (2-ary
    /// merge's earliest-wins tie-break is associative), but a chain costs
    /// `n - 1` extra nodes and `n - 1` extra depth, which measured 1.86x
    /// legacy on a busy 256-wide fan-in; see [`MergeN`](crate::ops::MergeN).
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let a = g.ticker(Duration::from_nanos(30)).count();
    /// let b = g.ticker(Duration::from_nanos(20)).count().map(|n| *n + 100);
    /// let c = g.ticker(Duration::from_nanos(10)).count().map(|n| *n + 200);
    /// let merged = a.merge_all(&[&b, &c]).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(r.value(&merged), vec![
    ///     (NanoTime::new(0), 1), (NanoTime::new(10), 202),
    ///     (NanoTime::new(20), 102), (NanoTime::new(30), 2),
    /// ]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn merge_all(&self, others: &[&Stream<T>]) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Chain the same endomorphic `map` `n` times. `map_n(0, f)` is the
    /// identity (a pass-through). Bounded repetition sugar for a straight deep
    /// chain; inside `nitro!` the count must be a literal so the DAG stays
    /// static.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn map_n<F>(&self, n: usize, f: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn(&T) -> T + Clone + 'static;

    /// Fan out into `n` parallel branches — each built by `branch` from a copy
    /// of this stream — and merge their outputs back into one stream (earliest-
    /// supplied ticked branch wins, as `merge`). `n` must be at least 1. Inside
    /// `nitro!` the count must be a literal so the DAG stays static.
    ///
    /// The fan-in is one n-ary [`merge_all`](StreamOps::merge_all) node, so a
    /// 256-way fan costs 256 branch tails plus **one** merge — not the
    /// 255-node, 255-deep binary chain it used to build.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn fan<B, F>(&self, n: usize, branch: F) -> Stream<B>
    where
        B: Clone + Default + 'static,
        F: Fn(Stream<T>) -> Stream<B>;

    /// Pass through the first `limit` values, then stay quiet.
    ///
    /// The limit counts input values, not engine cycles. Reaching it stops
    /// this stream from emitting, not the graph: five cycles below still
    /// run, but only the first three values pass through.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let values = g.ticker(Duration::from_nanos(10)).count();
    /// let limited = values.limit(3).accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap();
    /// assert_eq!(r.value(&limited), vec![1u64, 2, 3]);
    /// assert_eq!(r.value(&values), 5);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn limit(&self, limit: usize) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Suppress the first `n` values, then pass every later value through.
    ///
    /// Skipping counts input values, not engine cycles. The first value to
    /// pass is the `(n + 1)`th input: skipping two below starts with `3`.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let values = g.ticker(Duration::from_nanos(10)).count();
    /// let skipped = values.skip(2).accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap();
    /// assert_eq!(r.value(&skipped), vec![3u64, 4, 5]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn skip(&self, n: usize) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Suppress values while `predicate` returns `true`, then permanently
    /// pass through the first rejected value and every value after it. The
    /// predicate is not called again after the latch opens. Use
    /// [`filter_value`](StreamOps::filter_value) for non-latching filtering.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let values = g.ticker(Duration::from_nanos(10)).count()
    ///     .map(|n| match n { 1 | 2 => *n, 3 => 9, _ => 1 });
    /// let skipped = values.skip_while(|n| *n < 5).accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(r.value(&skipped), vec![9u64, 1]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn skip_while<F>(&self, predicate: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn(&T) -> bool + 'static;

    /// Emit the first value, then every `n`th value after it. A zero `n`
    /// returns an error when the graph runs instead of panicking.
    ///
    /// The first input is always emitted, and the stride starts there:
    /// stepping by two below produces `[1, 3, 5]`, not `[2, 4]`.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let values = g.ticker(Duration::from_nanos(10)).count();
    /// let stepped = values.step_by(2).accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap();
    /// assert_eq!(r.value(&stepped), vec![1u64, 3, 5]);
    ///
    /// let g = GraphBuilder::new();
    /// let _bad = g.ticker(Duration::from_nanos(10)).count().step_by(0);
    /// let mut r = g.build();
    /// assert!(r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(1)).is_err());
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn step_by(&self, n: usize) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Emit values while `predicate` returns `true`, then stay quiet after its
    /// first `false`. The rejected value and every later value are suppressed;
    /// the run itself continues. This is the predicate-shaped counterpart to
    /// [`limit`](StreamOps::limit).
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let values = g.ticker(Duration::from_nanos(10)).count()
    ///     .map(|n| match n { 1 | 2 => *n, 3 => 9, _ => 1 });
    /// let taken = values.take_while(|n| *n < 5).accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(r.value(&taken), vec![1u64, 2]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn take_while<F>(&self, predicate: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn(&T) -> bool + 'static;

    /// Rate-limit to the **leading edge**: emit the first value of a burst, then
    /// at most once per `interval`. The rest of the burst is dropped, including
    /// the last value — suppressed values are discarded, not deferred. Use
    /// [`audit`](Self::audit) for the latest value of a fixed window, or
    /// [`debounce`](Self::debounce) for the value after the source goes quiet.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn throttle(&self, interval: Duration) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Emit `initial` at the run's declared start time unless this stream also
    /// ticks then; a source tick wins that tie. Later source values pass
    /// through unchanged.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn start_with(&self, initial: T) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Emit the latest value at the trailing edge of each fixed `window`.
    /// New values replace the pending value without moving the armed deadline;
    /// use `debounce` when the window should slide until the source goes quiet.
    /// A pending value is also flushed on the last cycle in interpreted and
    /// standalone compiled runs. Ending the outer run does not flush a pending
    /// value inside a `nested()` island: its final-cycle flag is not propagated.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let audited = g.ticker(Duration::from_nanos(10)).count()
    ///     .audit(Duration::from_nanos(25)).with_time().accumulate();
    /// let mut r = g.build();
    /// // Eight cycles include six source ticks and audit's deadlines at 25ns and 55ns.
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(8)).unwrap();
    /// // audit keeps the latest value; throttle would pass the first and drop the rest.
    /// assert_eq!(r.value(&audited), vec![(NanoTime::new(25), 3u64),
    ///     (NanoTime::new(55), 6)]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn audit(&self, window: Duration) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Emit the latest value after no new input has arrived for
    /// `quiet_period`. Each input moves the deadline; use [`audit`](Self::audit)
    /// for fixed trailing-edge windows that still emit while a source stays
    /// continuously busy.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn debounce(&self, quiet_period: Duration) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Buffer values and flush them as a `Vec` on the first input at or after
    /// each `interval` boundary. That input starts the next batch. On the last
    /// cycle of an interpreted or standalone compiled run, flush the partial
    /// batch if a boundary has not already emitted. Inside a `nested()` island,
    /// only input-driven boundaries flush; the outer run's final-cycle flag
    /// is not propagated, so a trailing partial batch remains un-emitted.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let batches = g.ticker(Duration::from_nanos(10)).count()
    ///     .window(Duration::from_nanos(25)).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(5)).unwrap();
    /// // The 25ns boundary is observed at 30ns; the last cycle flushes [4, 5].
    /// assert_eq!(r.value(&batches), vec![(NanoTime::new(30), vec![1u64, 2, 3]),
    ///     (NanoTime::new(40), vec![4, 5])]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn window(&self, interval: Duration) -> Stream<Vec<T>>
    where
        T: Clone + Default + 'static;

    /// Buffer values and flush them as a `Vec` once `capacity` accumulate
    /// (and flush a partial batch on the last cycle of an interpreted or
    /// standalone compiled run). Inside a `nested()` island, only full batches
    /// flush: the island does not receive the outer run's final-cycle flag.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let batches = g.ticker(Duration::from_nanos(10)).count()
    ///     .buffer(3).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(7)).unwrap();
    /// // Two full batches, then the final partial batch rather than dropping it.
    /// assert_eq!(r.value(&batches), vec![(NanoTime::new(20), vec![1u64, 2, 3]),
    ///     (NanoTime::new(50), vec![4, 5, 6]), (NanoTime::new(60), vec![7])]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn buffer(&self, capacity: usize) -> Stream<Vec<T>>
    where
        T: Clone + Default + 'static;

    /// Observe each value with a side-effecting closure, passing it through
    /// unchanged (a debug tap).
    fn inspect<F>(&self, f: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn(&T) + 'static;

    /// Log each value as it ticks — `"{time} {label} {value:?}"` at `level`,
    /// through the `log` crate (target `"wingfoil"`) — passing it through
    /// unchanged (the legacy `logged` debug tap). Wire up any `log`-compatible
    /// backend (e.g. `env_logger`) to see the output.
    fn logged(&self, label: &str, level: log::Level) -> Stream<T>
    where
        T: Clone + Default + Debug + 'static;

    /// Suppress consecutive duplicate values (emit on change only).
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn distinct(&self) -> Stream<T>
    where
        T: Clone + Default + PartialEq + 'static;

    /// Suppress ticks while the change from the **last emitted** value is
    /// small: `is_small(current, last_emitted)` returning `true` drops the
    /// tick. The first value always ticks; the reference is the last value
    /// emitted, not the last seen, so a slow drift still eventually ticks.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn drop_small_change<F>(&self, is_small: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn(&T, &T) -> bool + 'static;

    /// Emit the successive difference `value - previous`; quiet on the first.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let deltas = g.ticker(Duration::from_nanos(10)).count()
    ///     .map(|i| i * i).difference().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(r.value(&deltas), vec![3u64, 5, 7]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn difference(&self) -> Stream<T>
    where
        T: Clone + Default + Sub<Output = T> + 'static;

    /// Emit pairs of successive values `(previous, current)`.
    /// Quiet on the first value.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let pairs = g.ticker(Duration::from_nanos(10)).count()
    ///     .pairwise().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(4)).unwrap();
    /// assert_eq!(r.value(&pairs), vec![(1u64, 2), (2, 3), (3, 4)]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn pairwise(&self) -> Stream<(T, T)>
    where
        T: Clone + 'static,
        (T, T): Default + 'static;

    /// Emit every value as `(index, value)`, starting at index zero.
    /// The index advances per input value, not per engine cycle.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let indexed = g.ticker(Duration::from_nanos(10)).count()
    ///     .enumerate().with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(3)).unwrap();
    /// assert_eq!(r.value(&indexed), vec![(NanoTime::ZERO, (0, 1u64)),
    ///     (NanoTime::new(10), (1, 2)), (NanoTime::new(20), (2, 3))]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn enumerate(&self) -> Stream<(u64, T)>
    where
        T: Clone + Default + 'static;

    /// Negate each value (`!value`) — sugar over `map`.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn not(&self) -> Stream<T>
    where
        T: Clone + Default + Not<Output = T> + 'static;

    /// Pass each value through unchanged, printing it (`{value:?}` per line) to
    /// stdout as it ticks (the legacy `print`). Unlike legacy, which buffers
    /// and dumps at teardown, wingfoil prints per-tick — a justified deviation (see
    /// the [`Print`](crate::ops::Print) op docs).
    fn print(&self) -> Stream<T>
    where
        T: Clone + Default + Debug + 'static;

    /// Pass each value through unchanged, printing each of its items on a
    /// line of its own (`{elapsed} {label} {item}`, `elapsed` the engine
    /// time since the run's start in seconds, to the nanosecond) as it ticks
    /// — [`print`](StreamOps::print) for a `Stream<Burst<T>>`, with `Display`
    /// items and a label to tell two printed streams apart. See the
    /// [`PrintItems`](crate::ops::PrintItems) op docs.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// // prints "0.000_000_000 sent 1", "0.000_000_000 sent 2", then
    /// // "0.005_000_000 sent 3"
    /// g.replay(vec![(1, NanoTime::ZERO), (2, NanoTime::ZERO), (3, NanoTime::new(5_000_000))])
    ///     .print_items("sent");
    /// g.build().run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever).unwrap();
    /// ```
    fn print_items<OUT>(&self, label: &'static str) -> Stream<T>
    where
        T: Clone + Default + 'static,
        for<'b> &'b T: IntoIterator<Item = &'b OUT>,
        OUT: Display + 'static;

    /// [`print_items`](StreamOps::print_items) with the prefix the caller's:
    /// each item prints as `{prefix} {item}`, `prefix` what `prefix` makes
    /// of the tick's engine time — a wall clock, a trading day, anything
    /// the elapsed seconds of `print_items` do not say. See the
    /// [`PrintItemsWith`](crate::ops::PrintItemsWith) op docs.
    ///
    /// ```
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// // prints "at 7ns: 1"
    /// g.replay(vec![(1, NanoTime::new(7))])
    ///     .print_items_with(|t| format!("at {t}ns:"));
    /// g.build().run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever).unwrap();
    /// ```
    fn print_items_with<OUT, F>(&self, prefix: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        for<'b> &'b T: IntoIterator<Item = &'b OUT>,
        OUT: Display + 'static,
        F: Fn(NanoTime) -> String + 'static;

    /// Pass each value through unchanged, printing a performance summary at
    /// the end of the run (the legacy `timed`).
    fn timed(&self) -> Stream<T>
    where
        T: Clone + Default + 'static;

    /// Re-emit each value `delay` later. For a nonzero delay, the first input
    /// seeds the value slot silently; downstream ticks only when a scheduled
    /// value re-emerges. A zero delay emits inline in the same cycle.
    /// `T: PartialEq` lets the `TimeQueue` deduplicate equal values scheduled
    /// for the same instant.
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    /// use wingfoil::{NanoTime, RunFor, RunMode};
    /// let g = GraphBuilder::new();
    /// let delayed = g.ticker(Duration::from_nanos(10)).count()
    ///     .delay(Duration::from_nanos(25)).with_time().accumulate();
    /// let mut r = g.build();
    /// r.run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(8)).unwrap();
    /// assert_eq!(r.value(&delayed), vec![(NanoTime::new(25), 1u64),
    ///     (NanoTime::new(35), 2), (NanoTime::new(45), 3)]);
    /// ```
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn delay(&self, delay: Duration) -> Stream<T>
    where
        T: Clone + Default + PartialEq + 'static;

    /// [`delay`](StreamOps::delay) with a reset trigger (the legacy
    /// `delay_with_reset`): when `trigger` ticks, the output snaps to the
    /// current value and any pending (delayed) values are dropped. `trigger`
    /// is read for its tick only, so its value type is irrelevant.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn delay_with_reset<U>(&self, delay: Duration, trigger: &Stream<U>) -> Stream<T>
    where
        T: Clone + Default + PartialEq + 'static,
        U: 'static;

    /// Collapse a burst/iterator value into a single tick of its **last** item
    /// (the legacy `collapse`); stays quiet when the iterator is empty. Sugar
    /// over [`map_filter`](StreamOps::map_filter).
    ///
    /// **Every other item is dropped.** That is correct for a
    /// latest-value-wins signal and wrong for an event stream — orders, fills,
    /// control messages — where it becomes silent, load-dependent data loss:
    /// bursts are single-item until a producer outruns the graph cycle, so the
    /// loss never shows up in a quiet test. See [`ops::Collapse`](crate::ops::Collapse)
    /// for the burst-shaped alternatives to reach for instead.
    ///
    /// The receiver is iterated by **reference** (`for<'b> &'b T:
    /// IntoIterator<Item = &'b OUT>`), so only the emitted item is cloned —
    /// [`Burst<T>`](crate::Burst) and `Vec<T>` both satisfy that through their
    /// slice iterators.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn collapse<OUT>(&self) -> Stream<OUT>
    where
        T: 'static,
        for<'b> &'b T: IntoIterator<Item = &'b OUT>,
        OUT: Clone + Default + 'static;

    /// Run a side-effecting (fallible) closure on each tick — the graph's
    /// outbound edge (print, send, record). A returned `Err` aborts the run
    /// with context. Emits `()` per tick.
    ///
    /// The closure takes the value by **reference** and returns
    /// `anyhow::Result<()>`, so a closure that only prints ends in `Ok(())`.
    /// After [`with_time`](StreamOps::with_time) the reference is to a
    /// `(NanoTime, T)` tuple, which a pattern destructures in place:
    ///
    /// ```
    /// use std::time::Duration;
    /// use wingfoil::prelude::*;
    ///
    /// let g = GraphBuilder::new();
    /// g.ticker(Duration::from_secs(1))
    ///     .count()
    ///     .with_time()
    ///     .for_each(|(time, n)| {
    ///         println!("{time:?} {n}");
    ///         Ok(())
    ///     });
    /// g.build()
    ///     .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(3))
    ///     .unwrap();
    /// ```
    fn for_each<F>(&self, f: F) -> Stream<()>
    where
        T: 'static,
        F: Fn(&T) -> Result<()> + 'static;

    /// Side-effecting sink over an owned, mutable resource opened at wiring
    /// time — the `&mut` counterpart to [`for_each`](StreamOps::for_each).
    /// `writer` is moved in and wrapped in a `RefCell`; `f` runs once per tick
    /// with a `&mut W` to it, and a returned `Err` aborts the run with context.
    /// Spares every file/socket sink the "`for_each` takes an `Fn` but my
    /// writer needs `&mut`, so wrap it in a `RefCell`" boilerplate. Emits `()`
    /// per tick.
    fn for_each_mut<W, F>(&self, writer: W, f: F) -> Stream<()>
    where
        T: 'static,
        W: 'static,
        F: Fn(&mut W, &T) -> Result<()> + 'static;

    /// Run `f` once at teardown — after the run ends, even if a cycle aborted
    /// it. Observes this stream's last value; emits nothing.
    fn finally<F>(&self, f: F) -> Stream<()>
    where
        T: Clone + Default + 'static,
        F: Fn(&T) -> Result<()> + 'static;

    /// Close a feedback loop: a pass-through of this stream that also sends
    /// each value to `sink`, to arrive on the paired source one cycle later.
    fn feedback(&self, sink: &FeedbackSink<T>) -> Stream<T>
    where
        T: Clone + Default + PartialEq + 'static;

    /// Map this stream through a sub-graph running on its own worker thread,
    /// surfacing the result here as a [`Burst`] stream.
    ///
    /// `build` runs **on the worker thread** at run start: it is handed a
    /// [`Burst`] stream of this stream's values (delivered into the worker over
    /// the channel layer) and returns the stream to send back. The worker runs
    /// under the *same* run mode and bound as this graph and forwards each result
    /// — timestamped — so a historical replay stays deterministic.
    ///
    /// wingfoil's ergonomic twin of legacy `mapper()` (the map half of `graph_node`).
    /// The two graphs run concurrently and touch only at the channel layer, in
    /// lock-step by graph time: each instant, this graph sends the input value and
    /// the worker sends the corresponding result. Like legacy, the sub-graph is
    /// expected to produce a result per input instant (a filtering/delaying
    /// sub-graph desynchronises the lock-step); bound the run by duration (not a
    /// raw cycle count) for exact historical parity — see `docs/planning/port-plan.md`.
    /// A worker that fails or panics while this run is still reading from it
    /// aborts the run.
    fn spawn_map<O, F>(&self, build: F) -> Stream<Burst<O>>
    where
        T: Clone + Default + Send + 'static,
        O: Clone + Default + Send + 'static,
        F: FnOnce(Stream<Burst<T>>) -> Stream<O> + Send + 'static;

    /// [`spawn_map`](Self::spawn_map) with an optional bound (`None` unbounded,
    /// the default) applied to **both** worker channels — this graph's input to
    /// the worker and the worker's result back — so a slow side back-pressures the
    /// other in realtime. Historical mode is already lock-step, so the bound only
    /// caps in-flight messages there.
    fn spawn_map_bounded<O, F>(&self, buffer: Option<usize>, build: F) -> Stream<Burst<O>>
    where
        T: Clone + Default + Send + 'static,
        O: Clone + Default + Send + 'static,
        F: FnOnce(Stream<Burst<T>>) -> Stream<O> + Send + 'static;
}

impl<T: 'static> StreamOps<T> for Stream<T> {
    __wf_fluent_map!(T);

    __wf_fluent_try_map!(T);

    __wf_fluent_map_filter!(T);

    __wf_fluent_try_map_filter!(T);

    // Sugar, not an op: `MapFilter` already carries the semantics, so this is
    // the same node with the emit decision spelled as an `Option`. See
    // `filter_none`, which is the same one-liner on a `Stream<Option<T>>`.
    fn filter_map<B, F>(&self, f: F) -> Stream<B>
    where
        B: Clone + Default + 'static,
        F: Fn(&T) -> Option<B> + 'static,
    {
        self.map_filter(move |v| match f(v) {
            Some(out) => (out, true),
            None => (B::default(), false),
        })
    }

    fn with_time(&self) -> Stream<(NanoTime, T)>
    where
        T: Clone + 'static,
    {
        self.wire(|b, h| b.with_time(h))
    }

    // Hand-written rather than `__wf_fluent_count!`: `Count` is declared
    // `#[op(build = count)]` without `fluent`, and its `In` is `(&'a T,)` for
    // any `T` — the op counts ticks and never reads the value.
    fn count(&self) -> Stream<u64>
    where
        T: 'static,
    {
        self.wire(|b, h| b.count(h))
    }

    __wf_fluent_ticked_at!(T);

    __wf_fluent_ticked_at_elapsed!(T);

    __wf_fluent_fold!(T);

    __wf_fluent_scan!(T);

    __wf_fluent_accumulate!(T);

    __wf_fluent_join!(T);

    __wf_fluent_join_passive!(T);

    __wf_fluent_join3!(T);

    __wf_fluent_try_join!(T);

    __wf_fluent_try_join_passive!(T);

    __wf_fluent_try_join3!(T);

    __wf_fluent_filter!(T);

    __wf_fluent_filter_value!(T);

    __wf_fluent_sample!(T);

    __wf_fluent_merge!(T);

    fn merge_all(&self, others: &[&Stream<T>]) -> Stream<T>
    where
        T: Clone + Default + 'static,
    {
        // No node at all for the degenerate case: `merge_all(&[])` is this
        // stream, exactly as the old empty fold produced.
        if others.is_empty() {
            return self.clone();
        }
        let rest: Vec<Handle<T>> = others.iter().map(|s| s.handle()).collect();
        self.wire(move |b, h| {
            let mut srcs = Vec::with_capacity(rest.len() + 1);
            srcs.push(h);
            srcs.extend(rest);
            b.merge_n(&srcs)
        })
    }

    fn map_n<F>(&self, n: usize, f: F) -> Stream<T>
    where
        T: Clone + Default + 'static,
        F: Fn(&T) -> T + Clone + 'static,
    {
        let mut s = self.clone();
        for _ in 0..n {
            s = s.map(f.clone());
        }
        s
    }

    fn fan<B, F>(&self, n: usize, branch: F) -> Stream<B>
    where
        B: Clone + Default + 'static,
        F: Fn(Stream<T>) -> Stream<B>,
    {
        assert!(n >= 1, "`fan` requires at least one branch");
        // Build every branch first, then fan them in through a single n-ary
        // merge — the branch tails are the merge's upstreams, in branch order,
        // so the tie-break stays "earliest branch that ticked wins".
        let branches: Vec<Stream<B>> = (0..n).map(|_| branch(self.clone())).collect();
        let rest: Vec<&Stream<B>> = branches[1..].iter().collect();
        branches[0].merge_all(&rest)
    }

    __wf_fluent_limit!(T);

    __wf_fluent_skip!(T);

    __wf_fluent_skip_while!(T);

    __wf_fluent_step_by!(T);

    __wf_fluent_take_while!(T);

    __wf_fluent_throttle!(T);

    __wf_fluent_start_with!(T);

    __wf_fluent_audit!(T);

    __wf_fluent_debounce!(T);

    __wf_fluent_window!(T);

    __wf_fluent_buffer!(T);

    __wf_fluent_inspect!(T);

    fn logged(&self, label: &str, level: log::Level) -> Stream<T>
    where
        T: Clone + Default + Debug + 'static,
    {
        self.wire(|b, h| b.logged(h, (label.to_string(), level)))
    }

    __wf_fluent_distinct!(T);

    __wf_fluent_drop_small_change!(T);

    __wf_fluent_difference!(T);

    __wf_fluent_pairwise!(T);

    __wf_fluent_enumerate!(T);

    __wf_fluent_not!(T);

    __wf_fluent_print!(T);

    __wf_fluent_print_items!(T);

    __wf_fluent_print_items_with!(T);

    __wf_fluent_timed!(T);

    __wf_fluent_delay!(T);

    fn delay_with_reset<U>(&self, delay: Duration, trigger: &Stream<U>) -> Stream<T>
    where
        T: Clone + Default + PartialEq + 'static,
        U: 'static,
    {
        let trig = trigger.handle();
        self.wire(|b, h| b.delay_with_reset(h, trig, delay))
    }

    __wf_fluent_collapse!(T);

    __wf_fluent_for_each!(T);

    fn for_each_mut<W, F>(&self, writer: W, f: F) -> Stream<()>
    where
        T: 'static,
        W: 'static,
        F: Fn(&mut W, &T) -> Result<()> + 'static,
    {
        // The one place the RefCell dance lives: a sink hands in an owned `&mut`
        // resource and a plain `Fn(&mut W, &T)`, and this wraps it for `for_each`.
        let writer = RefCell::new(writer);
        self.for_each(move |value: &T| {
            let mut w = writer.borrow_mut();
            f(&mut w, value)
        })
    }

    __wf_fluent_finally!(T);

    fn feedback(&self, sink: &FeedbackSink<T>) -> Stream<T>
    where
        T: Clone + Default + PartialEq + 'static,
    {
        self.wire(|b, h| b.feedback_send(h, sink))
    }

    fn spawn_map<O, F>(&self, build: F) -> Stream<Burst<O>>
    where
        T: Clone + Default + Send + 'static,
        O: Clone + Default + Send + 'static,
        F: FnOnce(Stream<Burst<T>>) -> Stream<O> + Send + 'static,
    {
        self.spawn_map_bounded(None, build)
    }

    fn spawn_map_bounded<O, F>(&self, buffer: Option<usize>, build: F) -> Stream<Burst<O>>
    where
        T: Clone + Default + Send + 'static,
        O: Clone + Default + Send + 'static,
        F: FnOnce(Stream<Burst<T>>) -> Stream<O> + Send + 'static,
    {
        // The worker's input sender, handed back at run start; the send-sink
        // reads it each cycle. Stays on this thread (not `Send`).
        let to_worker: Rc<RefCell<Option<ChannelSender<T>>>> = Rc::new(RefCell::new(None));
        // Send-sink: forward each input value (timestamped, one per instant) to
        // the worker. The receiver is wired after it and triggered by it, so
        // each cycle sends its input before the receiver blocks for output.
        let cell = to_worker.clone();
        let sink = self.with_time().for_each(move |tv: &(NanoTime, T)| {
            if let Some(s) = cell.borrow().as_ref() {
                s.send_at(tv.1.clone(), tv.0);
            }
            Ok(())
        });
        let trigger_idx = sink.handle.index();
        // Triggered output receiver + the sender the worker writes results to
        // (the worker→graph direction of the bound).
        let (out_handle, to_main) = self
            .inner
            .borrow_mut()
            .channel_triggered::<O>(trigger_idx, buffer);
        let recv_idx = out_handle.index();
        // Launch the worker at run start (the run params are known only then); it
        // hands its input sender back over a one-shot, which we store for the sink.
        let build = Rc::new(RefCell::new(Some(build)));
        self.inner.borrow_mut().compose_spawn_at_start(
            recv_idx,
            move |run_mode, run_for, _start_time| {
                let build = build
                    .borrow_mut()
                    .take()
                    .expect("invariant: spawn_map worker built once per run (single-run channels)");
                let (back_tx, back_rx) = std::sync::mpsc::channel::<ChannelSender<T>>();
                let to_main = to_main.clone();
                let on_panic = to_main.clone();
                let stopping = Stopping::default();
                let give_up = stopping.clone();
                let worker = std::thread::spawn(move || {
                    // `buffer` bounds the graph→worker direction too.
                    let run = || run_worker_map(build, to_main, back_tx, buffer, run_mode, run_for);
                    report_panic("spawn_map", run, |e| {
                        on_panic.send_error_unless(e, &give_up);
                    });
                });
                let sender_in = back_rx
                    .recv()
                    .map_err(|_| anyhow::anyhow!("spawn_map: worker thread failed to start"))?;
                *to_worker.borrow_mut() = Some(sender_in);
                Ok(StopHandle::new(WorkerGuard {
                    input: to_worker.clone(),
                    worker: Some(worker),
                    stopping,
                }))
            },
        );
        Stream {
            inner: self.inner.clone(),
            built: self.built.clone(),
            handle: out_handle,
        }
    }
}

impl<T: Clone + Default + 'static> Stream<Burst<T>> {
    /// Accumulate every value from every burst into one `Vec`, losslessly and
    /// in order — the burst-aware counterpart to
    /// [`accumulate`](StreamOps::accumulate), and a test/inspection instrument
    /// for the same reasons: it grows for the whole run. To emit burst values
    /// as they arrive, `collapse()` into a streaming edge
    /// (`print` / `logged` / `for_each`) instead.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    pub fn collapse_accumulate(&self) -> Stream<Vec<T>> {
        self.fold(Vec::new(), |acc, burst: &Burst<T>| {
            acc.extend(burst.iter().cloned())
        })
    }
}

impl<A, B> Stream<(A, B)>
where
    A: Clone + Default + 'static,
    B: Clone + Default + 'static,
{
    /// Decompose a stream of pairs into its two component streams (the legacy
    /// `split`) — sugar over two [`map`](StreamOps::map)s. Both branches tick
    /// whenever the source does.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    pub fn split(&self) -> (Stream<A>, Stream<B>) {
        (self.map(|t| t.0.clone()), self.map(|t| t.1.clone()))
    }
}

impl<T: Clone + Default + 'static> Stream<Option<T>> {
    /// Drop `None` values, yielding a `Stream<T>` of just the `Some` payloads
    /// (the legacy `filter_none`) — sugar over
    /// [`map_filter`](StreamOps::map_filter). A node that has nothing to say
    /// this cycle emits `None` and the downstream simply does not tick.
    ///
    /// The already-`Option` case of [`filter_map`](StreamOps::filter_map),
    /// which produces the `Option` from a closure instead.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    pub fn filter_none(&self) -> Stream<T> {
        self.map_filter(|opt: &Option<T>| match opt.clone() {
            Some(v) => (v, true),
            None => (T::default(), false),
        })
    }
}
