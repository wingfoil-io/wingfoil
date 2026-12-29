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

#[test]
fn an_error_as_a_failed_run_winds_down_is_logged() {
    log::set_logger(&Capture).expect("the only logger in this process");
    log::set_max_level(log::LevelFilter::Error);

    let run = |fail_cycle: bool| {
        let g = GraphBuilder::new();
        let ticks = g.ticker(Duration::from_nanos(10)).count();
        let _failing = ticks.try_map(move |n: &u64| {
            anyhow::ensure!(!(fail_cycle && *n == 2), "the cycle failed");
            Ok(*n)
        });
        let _sink = ticks.finally(|_| anyhow::bail!("the sink could not write its last rows"));
        g.build()
            .run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(3))
            .expect_err("it fails either way")
    };

    // On its own the late error is the run's, and there is nothing to log.
    let err = format!("{:#}", run(false));
    assert!(err.contains("could not write its last rows"), "{err}");
    assert!(LOGGED.lock().unwrap().is_empty());

    // Behind another it is not returned, and is logged.
    let err = format!("{:#}", run(true));
    assert!(err.contains("the cycle failed"), "{err}");
    assert!(!err.contains("could not write"), "{err}");
    let logged = LOGGED.lock().unwrap();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0].contains("could not write its last rows"),
        "{logged:?}"
    );
    assert!(logged[0].contains("already failed"), "{logged:?}");
}
