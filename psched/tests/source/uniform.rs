// Integration test for the uniform interleaving fixture.

use std::collections::HashSet;
use std::os::raw::{c_int, c_ulonglong};
use std::sync::Mutex;

unsafe extern "C" {
    fn run_uniform(seed: c_ulonglong) -> c_int;
    fn run_uniform_dfs() -> c_int;
}

// Force the psched_* CGU into this binary so that libcexamples.a can resolve
// its (undefined) psched_* symbols at link time.  Without this reference,
// rustc sees no Rust-side use of the psched crate and omits its object code.
#[used]
static _PSCHED_ANCHOR: unsafe extern "C" fn() = psched::psched_init;

// psched has global state; serialize all tests within this binary so they
// don't race on STATE / GMTX / INITED when the test framework threads them.
static PSCHED_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn uniform_dfs_explores_multiple_interleavings() {
    let _g = PSCHED_LOCK.lock().unwrap();
    unsafe {
        std::env::set_var("PSCHED_SCHEDULER", "dfs");
        psched::psched_dfs_reset();
    }

    let mut outcomes = HashSet::new();
    let mut runs = 0usize;
    while unsafe { psched::psched_dfs_has_next() } {
        outcomes.insert(unsafe { run_uniform_dfs() });
        unsafe {
            psched::psched_dfs_finish_current();
        }
        runs += 1;
    }
    unsafe {
        std::env::remove_var("PSCHED_SCHEDULER");
    }

    assert!(
        outcomes.len() > 3,
        "expected >3 distinct outcomes under DFS, got {} across {runs} runs: {:?}",
        outcomes.len(),
        outcomes,
    );
    assert_eq!(runs, unsafe { psched::psched_dfs_completed_schedules() });
}

#[test]
fn random_scheduler_is_deterministic_per_seed() {
    let _g = PSCHED_LOCK.lock().unwrap();
    for seed in 0..5 {
        let a = unsafe { run_uniform(seed) };
        let b = unsafe { run_uniform(seed) };
        assert_eq!(a, b, "seed {seed}: first run={a} but second run={b}");
    }
}
