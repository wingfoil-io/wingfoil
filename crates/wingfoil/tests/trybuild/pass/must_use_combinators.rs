// Check the lint at each call site (#830). A `#[must_use]` on a trait impl
// instead of the trait declaration would silently stop warning here.
//
// Each transform and source needs its own expectation. Sharing one across a
// function would let a single warning satisfy it for every call. Sinks have
// no expectation, so discarding their handles must compile without a warning.
#![deny(unused_must_use, unfulfilled_lint_expectations)]

use std::time::Duration;

use wingfoil::log::Level;
use wingfoil::prelude::*;

fn transforms(g: &GraphBuilder) {
    let count = g.ticker(Duration::from_nanos(10)).count();

    // Each of these wires a node that will cycle every tick for the whole run
    // and produce a value nobody reads.
    #[expect(unused_must_use)]
    count.map(|i: &u64| i * 2);
    #[expect(unused_must_use)]
    count.filter_value(|i: &u64| *i > 2);
    #[expect(unused_must_use)]
    count.accumulate();
    #[expect(unused_must_use)]
    count.with_time();
    #[expect(unused_must_use)]
    count.fold(0u64, |acc: &mut u64, v: &u64| *acc += v);
    #[expect(unused_must_use)]
    count.delay(Duration::from_nanos(10));
    #[expect(unused_must_use)]
    count.audit(Duration::from_nanos(10));
    #[expect(unused_must_use)]
    count.debounce(Duration::from_nanos(10));
    #[expect(unused_must_use)]
    count.pairwise();
    #[expect(unused_must_use)]
    count.try_map_filter(|i: &u64| Ok((i * 2, *i > 2)));
    #[expect(unused_must_use)]
    count.filter_map(|i: &u64| (*i > 2).then(|| i * 2));

    // These four first shipped without the attribute (#903).
    #[expect(unused_must_use)]
    count.take_while(|i: &u64| *i < 5);
    #[expect(unused_must_use)]
    count.enumerate();
    #[expect(unused_must_use)]
    count.step_by(2);
    #[expect(unused_must_use)]
    count.skip_while(|i: &u64| *i < 5);
}

fn sources(g: &GraphBuilder) {
    // A source is the same bug with nothing upstream of it.
    #[expect(unused_must_use)]
    g.ticker(Duration::from_nanos(10));
    #[expect(unused_must_use)]
    g.constant(1u64);
    #[expect(unused_must_use)]
    g.never();
    #[expect(unused_must_use)]
    g.channel::<u64>();
}

// Sinks: no warning, so `deny(unused_must_use)` leaves them alone.
fn sinks(g: &GraphBuilder) {
    let count = g.ticker(Duration::from_nanos(10)).count();
    count.print();
    count.logged("count", Level::Info);
    count.inspect(|_: &u64| {});
    count.timed();
    count.for_each(|_: &u64| Ok(()));
    count.for_each_mut(Vec::<u64>::new(), |w: &mut Vec<u64>, v: &u64| {
        w.push(*v);
        Ok(())
    });
    count.finally(|_: &u64| Ok(()));

    let (loop_in, sink) = g.feedback::<u64>();
    let _ = loop_in;
    count.feedback(&sink);
    g.feedback_loop(|was: &Stream<u64>| was.map(|v: &u64| v + 1));
}

fn start_with_is_must_use(g: &GraphBuilder) {
    #[expect(unused_must_use)]
    g.constant(7u64).start_with(1);
}

fn main() {}
