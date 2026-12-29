//! Graph thread affinity is a property of the calling thread. Pick CPUs from
//! its allowed set so the tests work inside a restricted container.

use wingfoil::prelude::*;
use wingfoil::runtime::pin_current_thread;
use wingfoil::{NanoTime, RunFor, RunMode};

const HISTORICAL: RunMode = RunMode::HistoricalFrom(NanoTime::ZERO);

#[test]
fn empty_core_list_is_a_noop() {
    pin_current_thread(&[]).unwrap();
}

#[cfg(not(target_os = "linux"))]
#[test]
fn pinning_is_a_noop_off_linux() {
    let g = GraphBuilder::new();
    let tick = g.constant(7u64).with_time();
    let mut runner = g.build().pin_to_cores(&[usize::MAX]);
    runner.run(HISTORICAL, RunFor::Cycles(1)).unwrap();
    assert_eq!(runner.value(&tick), (NanoTime::ZERO, 7));
}

#[cfg(target_os = "linux")]
fn allowed_cpus() -> Vec<usize> {
    // SAFETY: the set is writable for its full size and every index is in range.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        assert_eq!(libc::sched_getaffinity(0, size_of_val(&set), &mut set), 0);
        (0..libc::CPU_SETSIZE as usize)
            .filter(|&cpu| libc::CPU_ISSET(cpu, &set))
            .collect()
    }
}

#[cfg(target_os = "linux")]
#[test]
fn pins_at_run_time_on_every_run() {
    // A dedicated thread keeps the test harness's own affinity intact.
    std::thread::spawn(|| {
        let original = allowed_cpus();
        let cpu = original[0];
        let g = GraphBuilder::new();
        let tick = g.constant(7u64).map(|_| allowed_cpus()).with_time();
        let mut runner = g.build().pin_to_cores(&[cpu]);
        assert_eq!(allowed_cpus(), original);
        for _ in 0..2 {
            runner.run(HISTORICAL, RunFor::Cycles(1)).unwrap();
            assert_eq!(runner.value(&tick), (NanoTime::ZERO, vec![cpu]));
            pin_current_thread(&original).unwrap();
            assert_eq!(allowed_cpus(), original);
        }
    })
    .join()
    .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn invalid_core_does_not_consume_a_single_run_graph() {
    let g = GraphBuilder::new();
    let (values, sender) = g.channel::<u64>();
    let tick = values.with_time();
    sender.send_at(7, NanoTime::new(10));
    sender.close();
    let original = allowed_cpus();
    let mut runner = g
        .build()
        .pin_to_cores(&[original[0], libc::CPU_SETSIZE as usize]);
    let err = runner.run(HISTORICAL, RunFor::Forever).unwrap_err();
    assert!(err.to_string().contains("out of range"), "{err}");
    assert_eq!(allowed_cpus(), original);

    runner = runner.pin_to_cores(&[]);
    runner.run(HISTORICAL, RunFor::Forever).unwrap();
    let (time, burst) = runner.value(&tick);
    assert_eq!(time, NanoTime::new(10));
    assert_eq!(burst.as_slice(), &[7]);
}

#[cfg(target_os = "linux")]
fn check_spawn_affinity(run: fn(&mut wingfoil::interp::Runner)) {
    std::thread::spawn(move || {
        let original = allowed_cpus();
        let cpu = original[0];
        let g = GraphBuilder::new();
        let worker = g.spawn(|w| w.constant(allowed_cpus())).with_time();
        let graph = g.constant(7u64).map(|_| allowed_cpus()).with_time();
        let mut runner = g.build().pin_to_cores(&[cpu]);
        run(&mut runner);

        assert_eq!(runner.value(&graph), (NanoTime::ZERO, vec![cpu]));
        let (time, masks) = runner.value(&worker);
        assert_eq!(time, NanoTime::ZERO);
        assert_eq!(masks.as_slice(), &[original]);
    })
    .join()
    .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn spawn_keeps_the_original_affinity() {
    check_spawn_affinity(|runner| runner.run(HISTORICAL, RunFor::Forever).unwrap());
}

#[cfg(all(target_os = "linux", feature = "dynamic-graph"))]
#[test]
fn dynamic_spawn_keeps_the_original_affinity() {
    check_spawn_affinity(|runner| {
        runner
            .run_dynamic(HISTORICAL, RunFor::Forever, |_, _| Ok(()))
            .unwrap();
    });
}
