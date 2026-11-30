// Integration test for the locked uniform interleaving fixture.

use std::collections::HashSet;
use std::os::raw::c_int;
use std::sync::Mutex;

unsafe extern "C" {
    fn run_uniform_lock_dfs() -> c_int;
}

// Force psched_* symbols into this binary (see tests/uniform.rs for details).
#[used]
static _PSCHED_ANCHOR: unsafe extern "C" fn() = psched::psched_init;

// Serialize tests to avoid races on global psched state.
static PSCHED_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn uniform_lock_dfs_explores_multiple_interleavings() {
    let _g = PSCHED_LOCK.lock().unwrap();
    unsafe {
        std::env::set_var("PSCHED_SCHEDULER", "dfs");
        psched::psched_dfs_reset();
    }

    let mut outcomes = HashSet::new();
    let mut runs = 0usize;
    while unsafe { psched::psched_dfs_has_next() } {
        outcomes.insert(unsafe { run_uniform_lock_dfs() });
        unsafe {
            psched::psched_dfs_finish_current();
        }
        runs += 1;
    }
    unsafe {
        std::env::remove_var("PSCHED_SCHEDULER");
    }

    assert!(
        outcomes.len() > 1,
        "expected >1 distinct outcome under DFS, got {} across {runs} runs: {:?}",
        outcomes.len(),
        outcomes,
    );
    assert_eq!(runs, unsafe { psched::psched_dfs_completed_schedules() });
}
