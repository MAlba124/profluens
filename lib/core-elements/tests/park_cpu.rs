//! Regression test. Idle group threads must park, not spin. Its own binary, so process CPU
//! counts only this pipeline.

// A test's own fixtures and sockets, not an element.
#![allow(clippy::disallowed_methods)]

use std::time::Duration;

use profluens_core::pipeline::Pipeline;
use profluens_core::time::Timestamp;
use profluens_core_elements::testing::{TimedTestSink, TimedTestSrc};

/// Process CPU time in ms, which unlike wall time ignores machine load. `getrusage(2)`, so it
/// reads the same on Linux and Darwin.
#[allow(unsafe_code)]
fn process_cpu_ms() -> u64 {
    // SAFETY: a zeroed struct the call fills.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0, "getrusage");
    let ms = |tv: libc::timeval| tv.tv_sec as u64 * 1000 + tv.tv_usec as u64 / 1000;
    ms(usage.ru_utime) + ms(usage.ru_stime)
}

#[test]
fn idle_groups_park_instead_of_spinning() {
    // Two pool slots keep the source starved most of each 50 ms period.
    let (sink, stats) = TimedTestSink::new();
    let mut p = Pipeline::new();
    p.set_pool(1024, 2);
    let src = p.add(TimedTestSrc::new(20, Timestamp::from_millis(50)));
    let snk = p.add(sink);
    p.link(src.src(TimedTestSrc::OUT), snk.sink(TimedTestSink::IN)).expect("link");

    let cpu_before = process_cpu_ms();
    let t0 = std::time::Instant::now();
    p.run().expect("run");
    let wall = t0.elapsed();
    let cpu = process_cpu_ms().saturating_sub(cpu_before);

    assert_eq!(stats.count(), 20, "every buffer rendered");
    assert!(wall >= Duration::from_millis(900), "sink did not pace: {wall:?}");
    // A spin burns > 900 ms. Parked groups measure ~10-40 ms.
    assert!(
        cpu < 500,
        "group threads burned {cpu} ms CPU over a ~{wall:?} idle-paced run, spinning?"
    );
}
