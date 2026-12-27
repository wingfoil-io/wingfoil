//! The tiers run the nodes of one cycle in the same order.
//!
//! Every tier runs a node after everything it reads, so they always agree on
//! *values*. This pins the part values cannot see: the relative order of two
//! nodes with no path between them. The interpreted engine drains a cycle by
//! ascending `(layer, index)` — shallowest branch first, wiring order within
//! a layer — and the compiled and nested tiers emit the same schedule. Wiring
//! order alone is a valid schedule too, and it is what those tiers used to
//! emit; it differs from the interpreted one as soon as two side-effecting
//! branches differ in depth (issue #1087).
//!
//! Each block's sinks record their own name into `SEEN`, so the assertion is
//! on the order the side effects actually happened in.

use std::sync::Mutex;
use std::time::Duration;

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

// Two branches off one source, the deeper one wired first. Wiring order is
// `deep, shallow`; layer order is `shallow, deep`.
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

// Equal depth: nothing separates the branches but wiring order, which is the
// tie-break on every tier.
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

// A passive edge raises a layer exactly as an active one does: `sampled` is
// triggered by the ticker alone, one hop from the root, and reads `deep`
// without being triggered by it. Counting only its active edge would put its
// sink level with `sink_src` and, being wired first, ahead of it.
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

// A join sits below its *deepest* input, and a variadic fan-in below every
// leg, so each lands after the lone sink on the short leg.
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

// An island with two inputs and a sink on each. Inside, the inputs are level.
wingfoil::nitro! {
    fn two_inputs(g: &GraphBuilder, a: &Stream<u64>, b: &Stream<u64>) -> Stream<u64> {
        let sink_a = a.for_each(|_| { seen("a"); Ok(()) });
        let sink_b = b.for_each(|_| { seen("b"); Ok(()) });
        let out = a.map(|n| *n);
        out
    }
}

/// Run one block on all three tiers and return what each recorded.
macro_rules! all_tiers {
    ($module:ident) => {{
        let _serial = SERIAL.lock().expect("SERIAL mutex poisoned");
        take();

        let (mut runner, _out) = $module::interpreted();
        runner.run(HISTORICAL, CYCLES).expect("interpreted run");
        let interpreted = take();

        $module::compiled(HISTORICAL, CYCLES).expect("compiled run");
        let compiled = take();

        let g = GraphBuilder::new();
        let _island = $module::nested(&g);
        g.build().run(HISTORICAL, CYCLES).expect("nested run");
        let nested = take();

        (interpreted, compiled, nested)
    }};
}

#[test]
fn branches_of_unequal_depth_run_shallowest_first_on_every_tier() {
    let (interpreted, compiled, nested) = all_tiers!(unequal_depth);
    assert_eq!(
        vec!["shallow", "deep", "shallow", "deep", "shallow", "deep"],
        interpreted
    );
    assert_eq!(interpreted, compiled, "compiled must match interpreted");
    assert_eq!(interpreted, nested, "nested must match interpreted");
}

#[test]
fn branches_of_equal_depth_run_in_wiring_order_on_every_tier() {
    let (interpreted, compiled, nested) = all_tiers!(equal_depth);
    assert_eq!(
        vec!["first", "second", "first", "second", "first", "second"],
        interpreted
    );
    assert_eq!(interpreted, compiled, "compiled must match interpreted");
    assert_eq!(interpreted, nested, "nested must match interpreted");
}

#[test]
fn a_passive_edge_counts_toward_depth_on_every_tier() {
    let (interpreted, compiled, nested) = all_tiers!(passive_depth);
    let cycle = ["src", "deep", "sampled"];
    assert_eq!(cycle.repeat(3), interpreted);
    assert_eq!(interpreted, compiled, "compiled must match interpreted");
    assert_eq!(interpreted, nested, "nested must match interpreted");
}

#[test]
fn a_join_runs_below_its_deepest_input_on_every_tier() {
    let (interpreted, compiled, nested) = all_tiers!(joins);
    let cycle = ["short", "merged", "joined"];
    assert_eq!(cycle.repeat(3), interpreted);
    assert_eq!(interpreted, compiled, "compiled must match interpreted");
    assert_eq!(interpreted, nested, "nested must match interpreted");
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

/// The island's one documented difference: it cannot see how deep its inputs
/// sit outside, so it keeps its own order where the flat wiring follows the
/// outer depths. Pinned so a change to either side is a decision.
#[test]
fn an_island_orders_its_interior_without_regard_to_outer_depth() {
    let (flat, island) = two_inputs_at(2);
    assert_eq!(["b", "a"].repeat(3), flat);
    assert_eq!(["a", "b"].repeat(3), island);
}
