//! A run returns one error, the first. What fails after it, as the graph winds
//! down, used to be dropped without a word; it is logged.
//!
//! In a file of its own because it installs a logger, which a process has one
//! of.

use std::sync::Mutex;
use std::time::Duration;

use wingfoil::prelude::*;
use wingfoil::{NanoTime, RunFor, RunMode};

static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Error
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let mut logged = LOGGED.lock().expect("log mutex poisoned");
            logged.push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

wingfoil::nitro! {
    fn two_sinks_fail_late(g: &GraphBuilder) -> Stream<u64> {
        let count = g.ticker(Duration::from_nanos(10)).count();
        let checked = count.try_map(|n: &u64| {
            anyhow::ensure!(*n != 2, "the cycle failed");
            Ok(*n)
        });
        let a = count.finally(|_: &u64| anyhow::bail!("sink a could not write its last rows"));
        let b = count.finally(|_: &u64| anyhow::bail!("sink b could not write its last rows"));
        checked
    }
}

/// What was logged since the last call.
fn logged() -> Vec<String> {
    std::mem::take(&mut *LOGGED.lock().expect("log mutex poisoned"))
}

/// One test, so that one thing at a time writes to the log.
#[test]
fn an_error_as_a_failed_run_winds_down_is_logged() {
    log::set_logger(&Capture).expect("the only logger in this process");
    log::set_max_level(log::LevelFilter::Error);
    let historical = RunMode::HistoricalFrom(NanoTime::ZERO);

    // On its own a late error is the run's, and there is nothing to log.
    let g = GraphBuilder::new();
    let ticks = g.ticker(Duration::from_nanos(10)).count();
    let _sink = ticks.finally(|_| anyhow::bail!("the sink could not write its last rows"));
    let err = g
        .build()
        .run(historical, RunFor::Cycles(3))
        .expect_err("the sink failed");
    assert!(format!("{err:#}").contains("could not write its last rows"));
    assert_eq!(logged(), Vec::<String>::new());

    // Behind a cycle that failed, neither sink's error is the one returned,
    // and both are logged: by the interpreted runner, by a compiled graph and
    // by one nested in an interpreted graph.
    let interpreted = || {
        let (mut runner, _out) = two_sinks_fail_late::interpreted();
        runner.run(historical, RunFor::Cycles(3))
    };
    let compiled = || two_sinks_fail_late::compiled(historical, RunFor::Cycles(3)).map(|_| ());
    let nested = || {
        let g = GraphBuilder::new();
        let _island = two_sinks_fail_late::nested(&g);
        g.build().run(historical, RunFor::Cycles(3))
    };
    let tiers: [(&str, &dyn Fn() -> anyhow::Result<()>); 3] = [
        ("interpreted", &interpreted),
        ("compiled", &compiled),
        ("nested", &nested),
    ];
    for (tier, run) in tiers {
        let err = format!("{:#}", run().expect_err("the cycle failed"));
        assert!(err.contains("the cycle failed"), "{tier}: {err}");
        assert!(!err.contains("could not write"), "{tier}: {err}");
        let logged = logged();
        assert_eq!(logged.len(), 2, "{tier}: {logged:?}");
        // An island logs its second error itself and hands its first to the
        // graph around it, so the order is not the same in every tier.
        for sink in ["sink a", "sink b"] {
            let said = |line: &&String| line.contains(sink) && line.contains("already failed");
            assert_eq!(logged.iter().filter(said).count(), 1, "{tier}: {logged:?}");
        }
    }
}
