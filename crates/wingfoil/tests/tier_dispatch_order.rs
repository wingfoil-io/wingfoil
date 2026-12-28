//! Every tier runs the nodes of one cycle in wiring order.
//!
//! A tier always runs a node after everything it reads, so they agree on
//! *values* whatever else they do. This pins the part values cannot see: the
//! relative order of two nodes with no path between them. The interpreted
//! engine used to drain by longest path from a source and only then by wiring
//! order, which ran two side-effecting branches of different depth in the
//! opposite order to the compiled tiers (issue #1087).
//!
//! Each block's sinks record their own name into `SEEN`, so the assertion is
//! on the order the side effects actually happened in.

use std::sync::Mutex;
use std::time::Duration;

use wingfoil::interp::Dispatch;
use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor, RunMode};

const HISTORICAL: RunMode = RunMode::HistoricalFrom(NanoTime::ZERO);
const CYCLES: RunFor = RunFor::Cycles(3);

/// One log shared by every block, so the tests that write it take `SERIAL`.
static SEEN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
static SERIAL: Mutex<()> = Mutex::new(());

fn seen(name: &'static str) {
    SEEN.lock().expect("SEEN mutex poisoned").push(name);
}

fn take() -> Vec<&'static str> {
    std::mem::take(&mut *SEEN.lock().expect("SEEN mutex poisoned"))
}

// Two branches off one source, the deeper one wired first. Depth order would be
// `shallow, deep`.
wingfoil::nitro! {
    fn unequal_depth(g: &GraphBuilder) -> Stream<u64> {
        let src = g.ticker(Duration::from_nanos(100)).count();
        let deep = src.map(|n| *n).map(|n| *n);
        let shallow = src.map(|n| *n);
        let sink_deep = deep.for_each(|_| { seen("deep"); Ok(()) });
        let sink_shallow = shallow.for_each(|_| { seen("shallow"); Ok(()) });
        src
    }
}

// Equal depth: any order that breaks ties by wiring passes this one.
wingfoil::nitro! {
    fn equal_depth(g: &GraphBuilder) -> Stream<u64> {
        let src = g.ticker(Duration::from_nanos(100)).count();
        let first = src.map(|n| *n);
        let second = src.map(|n| *n);
        let sink_first = first.for_each(|_| { seen("first"); Ok(()) });
        let sink_second = second.for_each(|_| { seen("second"); Ok(()) });
        src
    }
}

// `sampled` is triggered by the ticker alone and reads `deep` without being
// triggered by it. It still runs after `deep`, and its sink, the deepest node
// here, still runs first of the three because it was wired first.
wingfoil::nitro! {
    fn passive_depth(g: &GraphBuilder) -> Stream<u64> {
        let tick = g.ticker(Duration::from_nanos(100));
        let src = tick.count();
        let deep = src.map(|n| *n).map(|n| *n);
        let sampled = deep.sample(&tick);
        let sink_sampled = sampled.for_each(|_| { seen("sampled"); Ok(()) });
        let sink_deep = deep.for_each(|_| { seen("deep"); Ok(()) });
        let sink_src = src.for_each(|_| { seen("src"); Ok(()) });
        src
    }
}

// A variadic fan-in and a join of unequal branches, each with its sink wired
// ahead of the sink on the shorter leg.
wingfoil::nitro! {
    fn joins(g: &GraphBuilder) -> Stream<u64> {
        let src = g.ticker(Duration::from_nanos(100)).count();
        let deep = src.map(|n| *n).map(|n| *n);
        let short = src.map(|n| *n);
        let merged = deep.merge_all(&[&short, &src]);
        let sink_merged = merged.for_each(|_| { seen("merged"); Ok(()) });
        let joined = deep.join(&short, |a, b| *a + *b);
        let sink_joined = joined.for_each(|_| { seen("joined"); Ok(()) });
        let sink_short = short.for_each(|_| { seen("short"); Ok(()) });
        src
    }
}

// An island with two inputs and a sink on each.
wingfoil::nitro! {
    fn two_inputs(g: &GraphBuilder, a: &Stream<u64>, b: &Stream<u64>) -> Stream<u64> {
        let sink_a = a.for_each(|_| { seen("a"); Ok(()) });
        let sink_b = b.for_each(|_| { seen("b"); Ok(()) });
        let out = a.map(|n| *n);
        out
    }
}

/// Run one block on every tier, and on the interpreted engine's full-sweep
/// oracle, and check that each recorded `$cycle` once per cycle.
macro_rules! assert_every_tier {
    ($module:ident, $cycle:expr) => {{
        let _serial = SERIAL.lock().expect("SERIAL mutex poisoned");
        take();

        let expected = $cycle.repeat(3);

        for dispatch in [Dispatch::Sparse, Dispatch::FullSweep] {
            let (runner, _out) = $module::interpreted();
            let mut runner = runner.with_dispatch(dispatch);
            runner.run(HISTORICAL, CYCLES).expect("interpreted run");
            assert_eq!(expected, take(), "interpreted, {dispatch:?}");
        }

        $module::compiled(HISTORICAL, CYCLES).expect("compiled run");
        assert_eq!(expected, take(), "compiled");

        let g = GraphBuilder::new();
        let _island = $module::nested(&g);
        g.build().run(HISTORICAL, CYCLES).expect("nested run");
        assert_eq!(expected, take(), "nested");
    }};
}

#[test]
fn branches_of_unequal_depth_run_in_wiring_order() {
    assert_every_tier!(unequal_depth, ["deep", "shallow"]);
}

#[test]
fn branches_of_equal_depth_run_in_wiring_order() {
    assert_every_tier!(equal_depth, ["first", "second"]);
}

#[test]
fn a_passive_reader_runs_in_wiring_order() {
    assert_every_tier!(passive_depth, ["sampled", "deep", "src"]);
}

#[test]
fn joins_of_unequal_branches_run_in_wiring_order() {
    assert_every_tier!(joins, ["merged", "joined", "short"]);
}

/// Run `two_inputs` flat and as an island, `a` being `extra` maps deeper than
/// `b` in the graph around it.
fn two_inputs_at(extra: usize) -> (Vec<&'static str>, Vec<&'static str>) {
    let _serial = SERIAL.lock().expect("SERIAL mutex poisoned");
    take();
    let mut logs = Vec::new();
    for island in [false, true] {
        let g = GraphBuilder::new();
        let src = g.ticker(Duration::from_nanos(100)).count();
        let mut a = src.map(|n| *n);
        for _ in 0..extra {
            a = a.map(|n| *n);
        }
        let b = src.map(|n| *n);
        let _out = if island {
            two_inputs::nested(&g, &a, &b)
        } else {
            two_inputs::wire(&g, &a, &b)
        };
        g.build().run(HISTORICAL, CYCLES).expect("run");
        logs.push(take());
    }
    let island = logs.pop().expect("two runs");
    (logs.pop().expect("two runs"), island)
}

#[test]
fn an_island_matches_the_flat_wiring_when_its_inputs_are_level() {
    let (flat, island) = two_inputs_at(0);
    assert_eq!(["a", "b"].repeat(3), flat);
    assert_eq!(flat, island);
}

/// An island cannot see how deep its inputs sit outside. Wiring order does not
/// depend on it, so the flat wiring agrees with the island here too.
#[test]
fn an_island_matches_the_flat_wiring_when_its_inputs_differ_in_depth() {
    let (flat, island) = two_inputs_at(2);
    assert_eq!(["a", "b"].repeat(3), flat);
    assert_eq!(flat, island);
}

/// Random static graphs whose every node logs itself, on both dispatchers. The
/// order a cycle runs in is then checked for what it claims to be: strictly
/// ascending wiring order, each node at most once.
#[test]
fn random_graphs_run_every_cycle_in_wiring_order_on_both_dispatchers() {
    use std::cell::RefCell;
    use std::rc::Rc;

    type Log = Rc<RefCell<Vec<(u64, usize, u64)>>>;

    fn run(seed: u64, dispatch: Dispatch) -> Vec<(u64, usize, u64)> {
        let mut rng = seed;
        let mut rand = move |n: usize| {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (rng >> 33) as usize % n
        };
        let log: Log = Log::default();
        let g = GraphBuilder::new();
        let mut pool: Vec<Stream<u64>> = Vec::new();
        for _ in 0..3 {
            let period = Duration::from_nanos(1 + rand(7) as u64);
            pool.push(g.ticker(period).count());
        }
        for id in 0..10 + rand(150) {
            // Mostly near the end of the pool, so depth builds up unevenly.
            let near = pool.len().min(if rand(3) == 0 { usize::MAX } else { 6 });
            let (a, b) = (&pool[pool.len() - 1 - rand(near)], &pool[rand(pool.len())]);
            let s = match rand(7) {
                0 => a.join(b, |x, y| x.wrapping_mul(31).wrapping_add(*y)),
                1 => a.join_passive(b, |x, y| x.wrapping_mul(31).wrapping_add(*y)),
                2 => a.merge(b),
                3 => a.delay(Duration::from_nanos(1 + rand(5) as u64)),
                4 => a.filter(&b.map(|v| v.is_multiple_of(2))),
                5 => a.merge_all(&[b, &pool[0]]),
                _ => a.map(|v| v.wrapping_add(7)),
            };
            let sink = log.clone();
            let _ = s.with_time().for_each(move |(t, v)| {
                sink.borrow_mut().push((u64::from(*t), id, *v));
                Ok(())
            });
            pool.push(s);
        }
        let mut runner = g.build().with_dispatch(dispatch);
        runner.run(HISTORICAL, RunFor::Cycles(30)).expect("run");
        drop(runner);
        log.take()
    }

    for seed in 0..100 {
        let sparse = run(seed, Dispatch::Sparse);
        assert!(!sparse.is_empty());
        // Engine time rises every cycle, so `(time, id)` is the cycle's order.
        assert!(
            sparse
                .windows(2)
                .all(|w| (w[0].0, w[0].1) < (w[1].0, w[1].1)),
            "seed {seed} left wiring order"
        );
        assert_eq!(sparse, run(seed, Dispatch::FullSweep), "seed {seed}");
    }
}

/// Graph sizes either side of a word (64) and of a summary word (4096) of the
/// sparse work set, plus none and one. Every node is dirty on a busy cycle and
/// only the first and last branch on the others.
#[test]
fn graph_sizes_at_word_boundaries_run_every_node_in_order() {
    for n in [
        0usize, 1, 2, 63, 64, 65, 127, 128, 129, 4_095, 4_096, 4_097, 8_192,
    ] {
        for dispatch in [Dispatch::Sparse, Dispatch::FullSweep] {
            let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let g = GraphBuilder::new();
            if n > 0 {
                let often = g.ticker(Duration::from_nanos(1));
                let seldom = (n > 1).then(|| g.ticker(Duration::from_nanos(4)));
                for id in 2..n {
                    let log = log.clone();
                    let src = match &seldom {
                        Some(seldom) if id > 2 && id < n - 1 => seldom,
                        _ => &often,
                    };
                    let _ = src.map(move |_| log.borrow_mut().push(id));
                }
            }
            let mut runner = g.build().with_dispatch(dispatch);
            assert_eq!(n, runner.node_count());
            runner.run(HISTORICAL, RunFor::Cycles(5)).expect("run");

            let mut expected = Vec::new();
            for cycle in 0..5 {
                expected.extend((2..n).filter(|&id| cycle % 4 == 0 || id == 2 || id == n - 1));
            }
            assert_eq!(expected, *log.borrow(), "{n} nodes, {dispatch:?}");
        }
    }
}

/// A cycle that fails part-way leaves nodes marked and ticked. The next run must
/// see none of it.
#[test]
fn a_run_after_one_that_failed_mid_cycle_starts_clean() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    for dispatch in [Dispatch::Sparse, Dispatch::FullSweep] {
        let log = Rc::new(RefCell::new(Vec::new()));
        let fail = Rc::new(Cell::new(true));
        let g = GraphBuilder::new();
        let src = g.ticker(Duration::from_nanos(1)).count();
        let seldom = g.ticker(Duration::from_nanos(3)).count();
        // Ticks on the failing cycle and does not run on a first: `merge` prefers it
        // to `src` by its tick flag, so a flag left set would show there.
        let late = src.delay(Duration::from_nanos(2)).map(|v| *v);
        let either = late.merge(&src);
        let failing = fail.clone();
        let mid = src.try_map(move |v| {
            anyhow::ensure!(!(failing.get() && *v == 4), "asked to");
            Ok(*v)
        });
        // Dirty, and not yet run, when `mid` fails on the cycle `seldom` ticks.
        for (name, s) in [("seldom", &seldom), ("mid", &mid), ("either", &either)] {
            let log = log.clone();
            let _ = s.for_each(move |v| {
                log.borrow_mut().push((name, *v));
                Ok(())
            });
        }
        let mut runner = g.build().with_dispatch(dispatch);
        runner
            .run(HISTORICAL, RunFor::Cycles(5))
            .expect_err("cycle 4 fails");
        assert_eq!(7, log.take().len(), "{dispatch:?}");

        fail.set(false);
        runner.run(HISTORICAL, RunFor::Cycles(5)).expect("run");
        assert_eq!(
            vec![
                ("seldom", 1),
                ("mid", 1),
                ("either", 1),
                ("mid", 2),
                ("either", 2),
                ("mid", 3),
                ("either", 1),
                ("seldom", 2),
                ("mid", 4),
                ("either", 2),
                ("mid", 5),
                ("either", 3),
            ],
            log.take(),
            "{dispatch:?}"
        );
    }
}
