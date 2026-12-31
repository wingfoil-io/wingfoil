//! The parents as a graph node: [`AlgoOp`], wired through [`AlgoOps`].
//!
//! [`Algos`] has four mutating entry points — [`land`](Algos::land),
//! [`apply`](Algos::apply), [`start`](Algos::start) and
//! [`decide`](Algos::decide) — and, as with the OMS, the order they are
//! called in within one instant is part of what they mean. It is the node's,
//! stated once:
//!
//! 1. **landed** — [`Algos::land`], the requests reaching the venue, so an
//!    order placed under a trigger is known before a report about it;
//! 2. **reports** — [`Algos::apply`], the whole burst in order, so a fill
//!    lands on the parent that was live when it happened;
//! 3. **parents** — [`Algos::start`], each in burst order, a later one on an
//!    instrument replacing an earlier;
//! 4. **clock** — a beat: it renews an iceberg's `as_of`, and runs the
//!    node with nothing new;
//!
//! then [`Algos::decide`] at the engine time, on **every** cycle the node
//! runs — the clock's included, which is what brings a TWAP clip due and
//! keeps an iceberg fresh against the OMS's `max_desired_age`.
//!
//! Its desireds go to the OMS node's desired input. The reports it reads
//! are the OMS's own — the venue's, the previous instant's requests
//! answered — and the requests it reads are the venue's, the cut's source,
//! so it sits on the forward side of the one feedback cut and adds none.

use std::marker::PhantomData;

use crate::op::{Activation, Ctx, Op, Tick};
use crate::prelude::*;
use anyhow::Result;

use super::{Algos, Parent, Progress};
use crate::trading::execution::edge::{Report, Request};
use crate::trading::execution::oms::Desired;
use crate::trading::execution::order::Instrument;

/// The algos as an op: an [`Algos`] held as node state, fed its four
/// inputs in the fixed order the [module docs](self) state, emitting the
/// instant's desireds and every parent's progress that moved.
///
/// Wire it with [`AlgoOps`]; the op itself is public so a compiled graph can
/// name it.
///
/// - `State` — the [`Algos`].
/// - `Out` — `(desireds, progress)`, every cycle the node runs; either burst
///   may be empty.
pub struct AlgoOp<I>(PhantomData<I>);

#[crate::op(build = algo_op)]
impl<I> Op for AlgoOp<I>
where
    I: Instrument + 'static,
{
    type Cfg = ();
    type State = Algos<I>;
    type In<'a> = (
        (&'a Burst<Request<I>>, bool),
        (&'a Burst<Report<I>>, bool),
        (&'a Burst<Parent<I>>, bool),
        (&'a (), bool),
    );
    type Out = (Burst<Desired<I>>, Burst<Progress<I>>);
    const ACTIVATION: Activation = Activation::NONE;

    fn cycle(
        _cfg: &mut (),
        algos: &mut Algos<I>,
        input: Self::In<'_>,
        ctx: &mut Ctx<'_>,
    ) -> Result<Tick<(Burst<Desired<I>>, Burst<Progress<I>>)>> {
        let ((requests, landed), (reports, reported), (parents, arrived), (_, beat)) = input;
        let now = ctx.time();
        let mut progress = Burst::new();
        if landed {
            algos.land(requests);
        }
        if reported {
            algos.apply(reports, now, &mut progress);
        }
        if arrived {
            for parent in parents {
                algos.start(*parent, now, &mut progress);
            }
        }
        let desired = algos.decide(now, beat, &mut progress);
        Ok(Tick::Value((desired, progress)))
    }
}

/// The parents node, wired on a stream of parents. Out of any prelude:
/// `use wingfoil::trading::execution::algo::AlgoOps;`.
///
/// Four inputs, applied within one instant in this order whichever of them
/// ticked:
///
/// 1. `landed` — the requests as they reach the venue, the source of the
///    feedback cut the venue is wired on
///    ([`OmsLoop::landed`](crate::trading::execution::oms::OmsLoop::landed),
///    or the caller's own cut): a place under a trigger names an order
///    whose fills no parent takes;
/// 2. `reports` — the venue's reports, the OMS's own stream: every fill on a
///    live parent's instrument and side is that parent's, but for those;
/// 3. `self` — new parents, each replacing whatever is live on its
///    instrument;
/// 4. `clock` — a beat: the decide runs on it, which is what sends a TWAP
///    clip when it falls due and renews an iceberg's `as_of`.
///
/// The clock is the caller's contract, and nothing here checks it: it has
/// to beat at least as often as the finest schedule wanted, inside the
/// OMS's `max_desired_age` for an iceberg to stay shown, and at or after a
/// parent's `by` for it to lapse — a parent only ends on a cycle.
///
/// Returns the desireds — for the OMS node's desired input, ticking only on
/// a cycle that decided any — and the progress of every parent that
/// started, filled, sent a clip or ended, ticking only when one did.
pub trait AlgoOps<I: Instrument + 'static> {
    /// The parents node: see the trait docs for the inputs and the order
    /// they are applied in.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn algo(
        &self,
        landed: &Stream<Burst<Request<I>>>,
        reports: &Stream<Burst<Report<I>>>,
        clock: &Stream<()>,
    ) -> (Stream<Burst<Desired<I>>>, Stream<Burst<Progress<I>>>);
}

impl<I: Instrument + 'static> AlgoOps<I> for Stream<Burst<Parent<I>>> {
    fn algo(
        &self,
        landed: &Stream<Burst<Request<I>>>,
        reports: &Stream<Burst<Report<I>>>,
        clock: &Stream<()>,
    ) -> (Stream<Burst<Desired<I>>>, Stream<Burst<Progress<I>>>) {
        algo(self, landed, reports, clock)
    }
}

/// [`AlgoOp`] by its build name, on its first edge: the one node behind
/// [`AlgoOps::algo`], with its edges in the op's order and no projection.
/// What the `algo` composite wires, and what a compiled graph wanting the
/// node's whole output names.
pub trait AlgoOpOps<I: Instrument + 'static> {
    /// The parents node, unsplit: see [`AlgoOps`] for the inputs.
    #[must_use = "a dropped stream stays wired and cycles every tick, producing an unread value"]
    fn algo_op(
        &self,
        reports: &Stream<Burst<Report<I>>>,
        parents: &Stream<Burst<Parent<I>>>,
        clock: &Stream<()>,
    ) -> Stream<(Burst<Desired<I>>, Burst<Progress<I>>)>;
}

impl<I: Instrument + 'static> AlgoOpOps<I> for Stream<Burst<Request<I>>> {
    fn algo_op(
        &self,
        reports: &Stream<Burst<Report<I>>>,
        parents: &Stream<Burst<Parent<I>>>,
        clock: &Stream<()>,
    ) -> Stream<(Burst<Desired<I>>, Burst<Progress<I>>)> {
        let (reports, parents, clock) = (reports.handle(), parents.handle(), clock.handle());
        self.wire(move |b, landed| b.algo_op(landed, reports, parents, clock))
    }
}

// `AlgoOps::algo` as a composite: written once, in `nitro!`'s grammar, so a
// compiled graph that calls `.algo(..)` inlines exactly the nodes the fluent
// face wires. See `wingfoil_derive`'s `composite` module for the shell.
#[doc(hidden)]
#[macro_export]
macro_rules! __wf_composite_algo {
    ($($cb:tt)*) => {
        $crate::composite! { [$($cb)*]
            /// [`AlgoOps::algo`]'s wiring: the node, then each half of its
            /// output on a cycle it is not empty.
            pub fn algo<I: Instrument + 'static>(
                parents: &Stream<Burst<Parent<I>>>,
                landed: &Stream<Burst<Request<I>>>,
                reports: &Stream<Burst<Report<I>>>,
                clock: &Stream<()>,
            ) -> (Stream<Burst<Desired<I>>>, Stream<Burst<Progress<I>>>) {
                let node = landed.algo_op(reports, parents, clock);
                let desired = node.map_filter(|(desired, _)| (desired.clone(), !desired.is_empty()));
                let progress =
                    node.map_filter(|(_, progress)| (progress.clone(), !progress.is_empty()));
                (desired, progress)
            }
        }
    };
}
#[doc(hidden)]
pub use crate::__wf_composite_algo;
__wf_composite_algo!(define);

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::trading::market::{Level, Px, Qty, Side};
    use crate::{NanoTime, RunFor, RunMode};

    use super::*;
    use crate::trading::execution::algo::Status;
    use crate::trading::execution::edge::{Ack, Request, Retired};
    use crate::trading::execution::exec_id::{ExecId, VenueId};
    use crate::trading::execution::oms::{Config, Intent, Ladder, OmsOps, Pacing};
    use crate::trading::execution::order::{
        ClientOrderId, Epoch, Fill, Liquidity, Reference, Trigger,
    };
    use crate::trading::execution::rate_limit::{OrderRate, Terms};

    /// A venue listing tickers by number.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
    struct Ticker(u8);

    const A: Ticker = Ticker(1);
    const B: Ticker = Ticker(2);

    type Desired = crate::trading::execution::oms::Desired<Ticker>;
    type Parent = crate::trading::execution::algo::Parent<Ticker>;
    type Report = crate::trading::execution::edge::Report<Ticker>;

    const SECOND: u64 = 1_000_000_000;

    /// Nothing here waits on a token.
    const RATE: OrderRate =
        OrderRate::stated(Terms::per_second(50, 100), Terms::per_second(5, 20), 0.8);

    fn config() -> Config {
        Config::unmetered()
            .with_rate(RATE)
            .with_max_desired_age(Duration::from_secs(5))
            .with_retake(Duration::from_millis(100))
    }

    fn t(nanos: u64) -> NanoTime {
        NanoTime::new(nanos)
    }

    fn q(text: &str) -> Qty {
        Qty::parse(text).unwrap()
    }

    fn px(text: &str) -> Px {
        Px::parse(text).unwrap()
    }

    fn id(n: u32) -> ClientOrderId {
        ClientOrderId::new(Epoch::ZERO, n)
    }

    fn fill(order: ClientOrderId, side: Side, qty: &str, remaining: &str, at: u64) -> Report {
        Report::Fill(Fill {
            order,
            exec_id: ExecId::new("e").unwrap(),
            instrument: A,
            side,
            qty: q(qty),
            filled: q(qty),
            remaining: q(remaining),
            price: px("100"),
            liquidity: Liquidity::Taker,
            recv_time: t(at),
            ..Default::default()
        })
    }

    fn killed(order: ClientOrderId, remaining: &str, at: u64) -> Report {
        Report::Cancelled(Retired {
            order,
            remaining: q(remaining),
            recv_time: t(at),
            ..Retired::default()
        })
    }

    fn ack(order: ClientOrderId, at: u64) -> Report {
        Report::Ack(Ack {
            order,
            venue_id: VenueId::new("v").unwrap(),
            recv_time: t(at),
            ..Ack::default()
        })
    }

    /// What one run is fed, each row at its engine instant.
    #[derive(Clone, Default)]
    struct Script {
        parents: Vec<(Parent, u64)>,
        /// Decisions of the strategy's own, beside the parents', into the
        /// OMS — each at an instant no parent decides at.
        desired: Vec<(Desired, u64)>,
        reports: Vec<(Report, u64)>,
        clock: Vec<u64>,
    }

    /// What one run emitted, each with the instant it ticked at.
    #[derive(Debug, PartialEq)]
    struct Run {
        desired: Vec<(NanoTime, Burst<Desired>)>,
        progress: Vec<(NanoTime, Burst<Progress<Ticker>>)>,
        requests: Vec<(NanoTime, Burst<Request<Ticker>>)>,
    }

    fn rows<T: Clone + Default + 'static>(
        g: &GraphBuilder,
        rows: Vec<(T, u64)>,
    ) -> Stream<Burst<T>> {
        g.replay(rows.into_iter().map(|(row, at)| (row, t(at))))
    }

    /// The parents node into an OMS, its requests through the feedback cut
    /// back into the parents node, scripted reports standing in for the
    /// venue: what the parents decide, and what the OMS then sends.
    fn run(script: Script) -> Run {
        let g = GraphBuilder::new();
        let reports = rows(&g, script.reports);
        let parents = rows(&g, script.parents);
        let others = rows(&g, script.desired);
        let clock =
            rows(&g, script.clock.into_iter().map(|at| ((), at)).collect()).map(|_: &Burst<()>| ());
        let (landed, cut) = g.feedback::<Burst<Request<Ticker>>>();
        let (desired, progress) = parents.algo(&landed, &reports, &clock);
        let (requests, _pacing): (_, Stream<Pacing>) = desired
            .merge(&others)
            .wire_oms(config(), Epoch::ZERO, &reports)
            .sweep(&clock)
            .build();
        let requests = requests.feedback(&cut);
        let desired = desired.with_time().accumulate();
        let progress = progress.with_time().accumulate();
        let requests = requests.with_time().accumulate();
        let mut runner = g.build();
        runner
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Forever)
            .unwrap();
        Run {
            desired: runner.value(&desired),
            progress: runner.value(&progress),
            requests: runner.value(&requests),
        }
    }

    fn cross(side: Side, qty: &str, as_of: u64) -> Desired {
        let mut want = Desired::nothing(A, t(as_of));
        let level = Ladder::one(Level::new(px("101"), q(qty)));
        match side {
            Side::Bid => want.bids = level,
            Side::Ask => want.asks = level,
        }
        want.intent = Intent::Cross;
        want
    }

    /// `(id, side, qty)` of a place, or a panic naming
    /// what it was.
    fn place(request: &Request<Ticker>) -> (ClientOrderId, Side, Qty) {
        match request {
            Request::Place(order) => (order.id, order.side, order.qty),
            other => panic!("expected a place, got {other:?}"),
        }
    }

    /// A TWAP of four clips over four seconds on a clock of one a second,
    /// against a venue that fills each IOC in part and kills the rest.
    fn twap_script() -> Script {
        let parent = Parent::twap(A, Side::Bid, q("8"), px("101"), t(4 * SECOND), 4).unwrap();
        Script {
            parents: vec![(parent, 0)],
            desired: Vec::new(),
            reports: vec![
                // Clip one: 2 asked, 1 filled, the rest killed.
                (fill(id(1), Side::Bid, "1", "1", 10), 10),
                (killed(id(1), "1", 11), 11),
                // Clip two: 3 asked (the carry), all filled.
                (fill(id(2), Side::Bid, "3", "0", SECOND + 10), SECOND + 10),
                // Clip three: 2 asked, killed unfilled.
                (killed(id(3), "2", 2 * SECOND + 10), 2 * SECOND + 10),
            ],
            clock: vec![SECOND, 2 * SECOND, 3 * SECOND, 4 * SECOND],
        }
    }

    /// Each clip crosses the schedule less what has filled, at the engine
    /// time it falls due; the OMS sends each as one IOC; what is unfilled at
    /// the deadline is reported and the run is left with nothing wanted.
    #[test]
    fn a_twap_crosses_its_clips_and_carries_what_the_cap_refused() {
        let run = run(twap_script());

        let desired: Vec<_> = run
            .desired
            .iter()
            .map(|(at, burst)| (*at, burst.to_vec()))
            .collect();
        assert_eq!(
            desired,
            [
                (t(0), vec![cross(Side::Bid, "2", 0)]),
                // The fill re-sizes the live clip at its own `as_of`.
                (t(10), vec![cross(Side::Bid, "1", 0)]),
                (t(SECOND), vec![cross(Side::Bid, "3", SECOND)]),
                (t(SECOND + 10), vec![Desired::nothing(A, t(SECOND))]),
                (t(2 * SECOND), vec![cross(Side::Bid, "2", 2 * SECOND)]),
                (t(3 * SECOND), vec![cross(Side::Bid, "4", 3 * SECOND)]),
                (t(4 * SECOND), vec![Desired::nothing(A, t(4 * SECOND))]),
            ]
        );

        // One IOC a clip, never a second inside one: the re-size at 10 is
        // the same decision, which the OMS has already crossed.
        let places: Vec<_> = run
            .requests
            .iter()
            .map(|(at, burst)| (*at, burst.iter().map(place).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            places,
            [
                (t(0), vec![(id(1), Side::Bid, q("2"))]),
                (t(SECOND), vec![(id(2), Side::Bid, q("3"))]),
                (t(2 * SECOND), vec![(id(3), Side::Bid, q("2"))]),
                (t(3 * SECOND), vec![(id(4), Side::Bid, q("4"))]),
            ]
        );

        let last = run.progress.last().unwrap();
        assert_eq!(last.0, t(4 * SECOND));
        let done = last.1[0];
        assert_eq!(done.status, Status::Lapsed);
        assert_eq!(
            (done.filled, done.remaining, done.clips),
            (q("4"), q("4"), 4)
        );
    }

    #[cfg(feature = "execution-testing")]
    #[test]
    fn a_twap_can_lapse_while_the_oms_holds_a_cross() {
        use crate::trading::execution::oms::OmsLoopOps;
        use crate::trading::execution::testing::{Profile, SimVenue, Touch};

        let ms = |n| NanoTime::ZERO + Duration::from_millis(n);
        let replay = |config| {
            let g = GraphBuilder::new();
            let touches = g.replay([(Touch::new(A, px("100"), px("100.25")), ms(0))]);
            let venue = SimVenue::new(Profile::EXCHANGE, Epoch::ZERO, &touches);
            let oms = g.oms(config, Epoch::ZERO).venue(&venue);
            let parent = Parent::twap(A, Side::Ask, q("100"), px("90"), ms(1_000), 10).unwrap();
            let parents = g.replay([(parent, ms(1))]);
            let clock = g.ticker(Duration::from_millis(10));
            let (desired, progress) = parents.algo(&oms.landed(), &oms.session().reports, &clock);
            let (requests, _pacing) = oms.desired(&desired).build();
            let requests = requests.with_time().accumulate();
            let last = progress.filter_map(|burst| burst.last().copied());
            let mut runner = g.build();
            runner
                .run(
                    RunMode::HistoricalFrom(NanoTime::ZERO),
                    RunFor::Duration(Duration::from_millis(1_500)),
                )
                .unwrap();
            let mut sent = Vec::new();
            for (at, burst) in runner.value(&requests) {
                for request in &burst {
                    sent.push((at, place(request).2));
                }
            }
            (sent, runner.value(&last))
        };

        // Known limitation (#1063): the parent decides all ten clips but
        // lapses at 1,000 ms. The 1 s retake ends at 1,001 ms.
        let (sent, done) = replay(Config::unmetered());
        assert_eq!(sent, [(ms(1), q("10"))]);
        assert_eq!(done.at, ms(1_000));
        assert_eq!(done.clips, 10);
        assert_eq!((done.filled, done.status), (q("10"), Status::Lapsed));

        // The second clip is due at 100.9 ms. The next clock beat is at 110 ms.
        let (sent, done) = replay(Config::unmetered().with_retake(Duration::from_millis(50)));
        assert_eq!(
            sent,
            [1, 110, 210, 310, 410, 510, 610, 710, 810, 910].map(|at| (ms(at), q("10")))
        );
        assert_eq!(done.clips, 10);
        assert_eq!((done.filled, done.status), (q("100"), Status::Filled));
    }

    /// A clip decided while the last IOC is still in flight is re-sized by
    /// that IOC's fill before the slot frees: the OMS sends what is short
    /// of the schedule, not what the clip first said.
    #[test]
    fn a_clip_waiting_on_an_ioc_in_flight_is_resized_by_its_fill() {
        let parent = Parent::twap(A, Side::Bid, q("4"), px("101"), t(2 * SECOND), 2).unwrap();
        let run = run(Script {
            parents: vec![(parent, 0)],
            desired: Vec::new(),
            reports: vec![(fill(id(1), Side::Bid, "2", "0", SECOND + 5), SECOND + 5)],
            clock: vec![SECOND],
        });
        let places: Vec<_> = run
            .requests
            .iter()
            .map(|(at, burst)| (*at, burst.iter().map(place).collect::<Vec<_>>()))
            .collect();
        // At one second the first IOC is still unanswered: the clip for 4
        // is remembered, and sent for 2 once the fill frees the slot.
        assert_eq!(
            places,
            [
                (t(0), vec![(id(1), Side::Bid, q("2"))]),
                (t(SECOND + 5), vec![(id(2), Side::Bid, q("2"))]),
            ]
        );
    }

    /// An iceberg rests its clip, refills on a fill through the OMS's amend,
    /// and withdraws when filled.
    #[test]
    fn an_iceberg_refills_and_withdraws() {
        let parent =
            Parent::iceberg(A, Side::Ask, q("3"), px("101"), t(10 * SECOND), q("2")).unwrap();
        let run = run(Script {
            parents: vec![(parent, 0)],
            desired: Vec::new(),
            reports: vec![
                (ack(id(1), 5), 5),
                (fill(id(1), Side::Ask, "1", "1", 100), 100),
                (ack(id(1), 105), 105),
                (fill(id(1), Side::Ask, "2", "0", 200), 200),
            ],
            clock: vec![SECOND],
        });
        let requests: Vec<_> = run
            .requests
            .iter()
            .map(|(at, burst)| (*at, burst.to_vec()))
            .collect();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(requests[0].0, t(0));
        assert_eq!(place(&requests[0].1[0]), (id(1), Side::Ask, q("2")));
        // After one of three fills, two are left: the part-filled order is
        // amended back up to two.
        match requests[1].1[..] {
            [Request::Amend(amend)] => {
                assert_eq!(requests[1].0, t(100));
                assert_eq!((amend.order, amend.qty), (id(1), q("2")));
            }
            ref other => panic!("expected one amend, got {other:?}"),
        }
        let statuses: Vec<_> = run
            .progress
            .iter()
            .flat_map(|(at, burst)| burst.iter().map(|p| (*at, p.status, p.filled)))
            .collect();
        assert_eq!(
            statuses,
            [
                (t(0), Status::Working, Qty::ZERO),
                (t(100), Status::Working, q("1")),
                (t(200), Status::Working, q("3")),
                (t(200), Status::Filled, q("3")),
            ]
        );
    }

    /// A refused iceberg place is not re-sent by the reject that answered
    /// it, nor by a report after it: it waits for the next beat, which is
    /// the strategy re-deciding.
    #[test]
    fn a_refused_iceberg_waits_for_the_next_beat() {
        let parent =
            Parent::iceberg(A, Side::Ask, q("3"), px("101"), t(10 * SECOND), q("2")).unwrap();
        let rejected = |order, at| {
            Report::Reject(crate::trading::execution::edge::Reject {
                order: Some(order),
                reason: crate::trading::execution::edge::RejectReason::PostOnlyWouldCross,
                venue_time: None,
                recv_time: t(at),
            })
        };
        let run = run(Script {
            parents: vec![(parent, 0)],
            desired: Vec::new(),
            reports: vec![(rejected(id(1), 5), 5), (ack(id(9), 50), 50)],
            clock: vec![SECOND],
        });
        let places: Vec<_> = run
            .requests
            .iter()
            .map(|(at, burst)| (*at, burst.iter().map(place).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            places,
            [
                (t(0), vec![(id(1), Side::Ask, q("2"))]),
                (t(SECOND), vec![(id(2), Side::Ask, q("2"))]),
            ]
        );
    }

    /// A parent on another instrument is its own; a second on one replaces
    /// the first, and the replacement is what the OMS diffs against.
    #[test]
    fn parents_are_keyed_on_the_instrument() {
        let first = Parent::sweep(A, Side::Bid, q("1"), px("101"), t(SECOND)).unwrap();
        let other = Parent::sweep(B, Side::Ask, q("1"), px("99"), t(SECOND)).unwrap();
        let second = Parent::sweep(A, Side::Ask, q("2"), px("101"), t(SECOND)).unwrap();
        let run = run(Script {
            parents: vec![(first, 0), (other, 0), (second, 500)],
            ..Script::default()
        });
        let desired: Vec<_> = run
            .desired
            .iter()
            .map(|(at, burst)| (*at, burst.iter().map(|d| d.instrument).collect::<Vec<_>>()))
            .collect();
        assert_eq!(desired, [(t(0), vec![A, B]), (t(500), vec![A])]);
        assert_eq!(run.desired[1].1[0], cross(Side::Ask, "2", 500));
        let replaced: Vec<_> = run
            .progress
            .iter()
            .flat_map(|(at, burst)| burst.iter().map(|p| (*at, p.parent.side, p.status)))
            .filter(|(_, _, status)| *status == Status::Replaced)
            .collect();
        assert_eq!(replaced, [(t(500), Side::Bid, Status::Replaced)]);
    }

    /// A stop resting on the TWAP's instrument and side fires and fills: its
    /// fills are not the TWAP's, whose progress counts its own clips' fills
    /// and whose next clip is sized by them alone.
    #[test]
    fn a_stop_beside_a_twap_does_not_fill_it() {
        let parent = Parent::twap(A, Side::Ask, q("100"), px("101"), t(4 * SECOND), 4).unwrap();
        let trigger = Trigger::stop(Reference::Mark, px("95"));
        let stop = Desired::stop(A, t(5), Side::Ask, trigger, Level::new(px("94"), q("50")));
        let run = run(Script {
            parents: vec![(parent, 0)],
            desired: vec![(stop.reduce_only(), 5)],
            reports: vec![
                // The first clip, id 1, fills in full.
                (fill(id(1), Side::Ask, "25", "0", 10), 10),
                // The stop, id 2, fires and fills in full.
                (fill(id(2), Side::Ask, "50", "0", 20), 20),
                // The second clip, id 3, fills in full; the third, id 4, is
                // killed unfilled.
                (fill(id(3), Side::Ask, "25", "0", SECOND + 10), SECOND + 10),
                (killed(id(4), "25", 2 * SECOND + 10), 2 * SECOND + 10),
            ],
            clock: vec![SECOND, 2 * SECOND, 3 * SECOND, 4 * SECOND],
        });

        let places: Vec<_> = run
            .requests
            .iter()
            .map(|(at, burst)| (*at, burst.iter().map(place).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            places,
            [
                (t(0), vec![(id(1), Side::Ask, q("25"))]),
                (t(5), vec![(id(2), Side::Ask, q("50"))]),
                (t(SECOND), vec![(id(3), Side::Ask, q("25"))]),
                (t(2 * SECOND), vec![(id(4), Side::Ask, q("25"))]),
                (t(3 * SECOND), vec![(id(5), Side::Ask, q("50"))]),
            ]
        );

        let progress: Vec<_> = run
            .progress
            .iter()
            .flat_map(|(at, burst)| burst.iter().map(|p| (*at, p.filled, p.clips, p.status)))
            .collect();
        assert_eq!(
            progress,
            [
                (t(0), Qty::ZERO, 0, Status::Working),
                (t(0), Qty::ZERO, 1, Status::Working),
                (t(10), q("25"), 1, Status::Working),
                (t(SECOND), q("25"), 2, Status::Working),
                (t(SECOND + 10), q("50"), 2, Status::Working),
                (t(2 * SECOND), q("50"), 3, Status::Working),
                (t(3 * SECOND), q("50"), 4, Status::Working),
                (t(4 * SECOND), q("50"), 4, Status::Lapsed),
            ]
        );
    }

    /// The same script twice is the same run, instant for instant.
    #[test]
    fn a_run_is_deterministic() {
        let mut script = twap_script();
        script.parents.push((
            Parent::iceberg(B, Side::Ask, q("5"), px("99"), t(3 * SECOND), q("1")).unwrap(),
            SECOND / 2,
        ));
        let first = run(script.clone());
        assert!(first.desired.len() >= 7, "{:?}", first.desired);
        assert_eq!(first, run(script));
    }
}
