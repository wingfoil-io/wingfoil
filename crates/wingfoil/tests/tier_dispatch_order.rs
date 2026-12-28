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
