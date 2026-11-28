use std::time::Duration;

pub struct PlannerTiming {
    pub stages: [(&'static str, Duration); 10],
    pub through_plan: Duration,
}

// Child milestones and parent milestones use the same host monotonic clock.
pub(super) fn monotonic_ns() -> u64 {
    let mut now = std::mem::MaybeUninit::uninit();
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, now.as_mut_ptr()) },
        0
    );
    let now = unsafe { now.assume_init() };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}
