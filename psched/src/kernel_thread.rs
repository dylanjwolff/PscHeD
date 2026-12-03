//! pthread calls that name a thread to the kernel by its thread ID.
//!
//! Under the coro provider a process's tasks are coroutines on one kernel
//! thread, and libc's descriptors of the threads it started hold thread IDs
//! psched made up (see `task_provider`), which the kernel does not know:
//! libc's own calls would fail with ESRCH, as `pthread_getattr_np` did. These
//! calls name the calling kernel thread instead, which runs every task of the
//! process, so its CPU affinity, scheduling policy, name, and CPU clock are
//! every task's. Without coro they go to libc unchanged.

use crate::seccomp::raw_syscall6;
use crate::with_internal_depth;
use libc::{c_char, c_int, c_long, clockid_t, cpu_set_t, pthread_t, sched_param, size_t};

/// The kernel's limit on a thread name, including its terminating NUL.
const TASK_COMM_LEN: usize = 16;

fn kernel_tid() -> c_long {
    // SAFETY: gettid takes no arguments.
    unsafe { raw_syscall6(libc::SYS_gettid, 0, 0, 0, 0, 0, 0) }
}

/// A raw syscall result as a pthread error number.
fn error(r: c_long) -> c_int {
    if r < 0 { -r as c_int } else { 0 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_getaffinity_np(
    thread: pthread_t,
    size: size_t,
    set: *mut cpu_set_t,
) -> c_int {
    if !cfg!(feature = "coro") {
        return with_internal_depth(|| libc::pthread_getaffinity_np(thread, size, set));
    }
    let r = raw_syscall6(
        libc::SYS_sched_getaffinity,
        kernel_tid(),
        size as c_long,
        set as c_long,
        0,
        0,
        0,
    );
    if r < 0 {
        return error(r);
    }
    // As libc does: the kernel writes only the bytes of the CPUs it has.
    core::ptr::write_bytes(set.cast::<u8>().add(r as usize), 0, size - r as usize);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_setaffinity_np(
    thread: pthread_t,
    size: size_t,
    set: *const cpu_set_t,
) -> c_int {
    if !cfg!(feature = "coro") {
        return with_internal_depth(|| libc::pthread_setaffinity_np(thread, size, set));
    }
    error(raw_syscall6(
        libc::SYS_sched_setaffinity,
        kernel_tid(),
        size as c_long,
        set as c_long,
        0,
        0,
        0,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_getschedparam(
    thread: pthread_t,
    policy: *mut c_int,
    param: *mut sched_param,
) -> c_int {
    if !cfg!(feature = "coro") {
        return with_internal_depth(|| libc::pthread_getschedparam(thread, policy, param));
    }
    let tid = kernel_tid();
    let current = raw_syscall6(libc::SYS_sched_getscheduler, tid, 0, 0, 0, 0, 0);
    if current < 0 {
        return error(current);
    }
    let r = raw_syscall6(libc::SYS_sched_getparam, tid, param as c_long, 0, 0, 0, 0);
    if r < 0 {
        return error(r);
    }
    *policy = current as c_int;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_setschedparam(
    thread: pthread_t,
    policy: c_int,
    param: *const sched_param,
) -> c_int {
    if !cfg!(feature = "coro") {
        return with_internal_depth(|| libc::pthread_setschedparam(thread, policy, param));
    }
    error(raw_syscall6(
        libc::SYS_sched_setscheduler,
        kernel_tid(),
        policy.into(),
        param as c_long,
        0,
        0,
        0,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_setschedprio(thread: pthread_t, priority: c_int) -> c_int {
    if !cfg!(feature = "coro") {
        return with_internal_depth(|| libc::pthread_setschedprio(thread, priority));
    }
    // musl's sched_param has more fields, which the kernel ignores.
    let mut param: sched_param = core::mem::zeroed();
    param.sched_priority = priority;
    error(raw_syscall6(
        libc::SYS_sched_setparam,
        kernel_tid(),
        &param as *const sched_param as c_long,
        0,
        0,
        0,
        0,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_getname_np(
    thread: pthread_t,
    name: *mut c_char,
    len: size_t,
) -> c_int {
    if !cfg!(feature = "coro") {
        return with_internal_depth(|| libc::pthread_getname_np(thread, name, len));
    }
    if len < TASK_COMM_LEN {
        return libc::ERANGE;
    }
    error(raw_syscall6(
        libc::SYS_prctl,
        libc::PR_GET_NAME.into(),
        name as c_long,
        0,
        0,
        0,
        0,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_setname_np(
    thread: pthread_t,
    name: *const c_char,
) -> c_int {
    if !cfg!(feature = "coro") {
        return with_internal_depth(|| libc::pthread_setname_np(thread, name));
    }
    if libc::strlen(name) >= TASK_COMM_LEN {
        return libc::ERANGE;
    }
    error(raw_syscall6(
        libc::SYS_prctl,
        libc::PR_SET_NAME.into(),
        name as c_long,
        0,
        0,
        0,
        0,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_getcpuclockid(
    thread: pthread_t,
    clock: *mut clockid_t,
) -> c_int {
    if !cfg!(feature = "coro") {
        return with_internal_depth(|| libc::pthread_getcpuclockid(thread, clock));
    }
    // The kernel's ID of a thread's scheduler CPU clock (CPUCLOCK_SCHED,
    // with CPUCLOCK_PERTHREAD_MASK).
    *clock = ((!(kernel_tid() as clockid_t)) << 3) | 2 | 4;
    0
}
