//! psched – Random-walk cooperative thread scheduler, C-compatible library.
//!
//! Exports `psched_pthread_*` / `psched_sched_yield` symbols.
//! A companion C header (`include/psched.h`) maps those over the standard
//! pthread names so that C programs can link against this library without
//! any LD_PRELOAD trickery.
#![allow(unsafe_op_in_unsafe_fn)]
#![allow(internal_features)]
#![allow(clippy::missing_safety_doc)]
#![cfg_attr(feature = "tsan", feature(linkage))]
#![feature(link_llvm_intrinsics)]

use std::cell::RefCell;
use std::collections::{BTreeMap as HashMap, BTreeSet as HashSet};
use std::ptr::addr_of_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

mod scheduler;
use scheduler::{Scheduler, SchedulerImpl};

mod event;
mod exec;
mod files;
mod launch;
pub use event::{AccessKind, Event, EventKind};

mod fuzzing;
mod io;
mod kernel_thread;
mod locks;
mod pshared;
mod seccomp;
mod signals;
mod sync;
mod sys;
mod task_provider;
mod tsan;
mod virt;
#[cfg(all(feature = "instrumented-libc", feature = "coro"))]
use task_provider::CloneArgs;
use task_provider::{
    ParkingHandle, ProcessTaskProvider, SwitchMode, SwitchResult, TaskChoice, TaskHandle,
    Departure, deactivate_current_domain_tasks, default_task_provider, exit_current_domain,
};

// ── Type aliases ──────────────────────────────────────────────────────────

type PthreadT = libc::pthread_t;
type MutexT = libc::pthread_mutex_t;
type CondT = libc::pthread_cond_t;
type BarrierT = libc::pthread_barrier_t;
type AttrT = libc::pthread_attr_t;
type MutexAttrT = libc::pthread_mutexattr_t;
type StartRoutine = unsafe extern "C" fn(*mut libc::c_void) -> *mut libc::c_void;
type CloneStart = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;

#[cfg(feature = "instrumented-libc")]
#[repr(C)]
struct LinuxCloneArgs {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    stack: u64,
    stack_size: u64,
    tls: u64,
    set_tid: u64,
    set_tid_size: u64,
    cgroup: u64,
}

// ── Thread descriptor ─────────────────────────────────────────────────────

struct Thread {
    task: Option<TaskHandle>,
    tid: libc::pid_t,
    pthread: PthreadT,
    /// Condition the scheduler uses to suspend/resume this thread.
    /// All suspensions wait on this cond with GMTX held.
    suspend_cond: CondT,
    /// Thread waiting on this one via pthread_join.
    joiner: Option<PthreadT>,
    /// The user start routine has returned.  Keep the record around until
    /// reinit because thread/runtime teardown can still touch pthread state.
    is_exited: bool,
    /// What this thread is about to do at the next scheduling point.
    /// Set before each context switch, cleared after the operation completes.
    pub next_event: Option<Event>,
    /// Set when the thread's timed wait expired; see `State::block_on`.
    timed_out: bool,
}

impl Thread {
    fn new(pt: PthreadT) -> Self {
        Self::new_with_tid(pt, unsafe {
            libc::syscall(libc::SYS_gettid) as libc::pid_t
        })
    }

    fn new_with_tid(pt: PthreadT, tid: libc::pid_t) -> Self {
        Thread {
            task: None,
            tid,
            pthread: pt,
            suspend_cond: libc::PTHREAD_COND_INITIALIZER,
            joiner: None,
            is_exited: false,
            next_event: None,
            timed_out: false,
        }
    }
}

// ── Mutex / Cond / Barrier state ──────────────────────────────────────────

struct SMutex {
    owner_tid: libc::pid_t, // 0 = unlocked
    recursive_count: u32,
    waiters: Vec<PthreadT>,
}

struct SCond {
    waiters: Vec<PthreadT>,
}

struct SBarrier {
    count: u32,
    waiters: Vec<PthreadT>,
}

// ── Scheduler state ───────────────────────────────────────────────────────

struct State {
    scheduler: SchedulerImpl,
    task_provider: ProcessTaskProvider,
    threads: Vec<PthreadT>,
    info: HashMap<PthreadT, Box<Thread>>,
    mutexes: HashMap<usize, SMutex>,
    recursive_mutexes: HashSet<usize>,
    recursive_mutex_attrs: HashSet<usize>,
    conds: HashMap<usize, SCond>,
    barriers: HashMap<usize, SBarrier>,
    /// Tasks blocked on each semaphore; see `sync`.
    sem_waiters: HashMap<usize, Vec<PthreadT>>,
    /// Tasks blocked on each futex word, in the order they queued, with the
    /// bitset each waits for; see `sync`.
    futex_waiters: HashMap<usize, Vec<(PthreadT, u32)>>,
    rwlocks: HashMap<usize, sync::SRwLock>,
    /// pthread_once controls being initialized, with the tasks waiting.
    once_running: HashMap<usize, Vec<PthreadT>>,
    /// What init calls said about synchronization objects; a forked child
    /// keeps it.
    inits: pshared::Inits,
    /// Blocked tasks whose wait has a deadline.
    timed_waits: Vec<sync::TimedWait>,
    /// A child thread created but not yet processed at a scheduling point.
    /// psched_pthread_create stores the (StartArg*, child pthread_t) here and
    /// returns immediately so sanitiser post-create hooks can run.  The next
    /// context_switch call drains the slot: it waits for the child's ready_cond
    /// signal (if not already fired), frees the StartArg, and marks the child's
    /// startup_done = true.
    pending_child: Option<(*mut StartArg, PthreadT)>,
    #[cfg(all(feature = "instrumented-libc", feature = "coro"))]
    pending_pthread_clones: Vec<PthreadT>,
}

impl State {
    fn new(seed: u64) -> Self {
        let scheduler = SchedulerImpl::new(seed);
        let task_provider = default_task_provider();
        State {
            scheduler,
            task_provider,
            threads: Vec::new(),
            info: HashMap::new(),
            mutexes: HashMap::new(),
            recursive_mutexes: HashSet::new(),
            recursive_mutex_attrs: HashSet::new(),
            conds: HashMap::new(),
            barriers: HashMap::new(),
            sem_waiters: HashMap::new(),
            futex_waiters: HashMap::new(),
            rwlocks: HashMap::new(),
            once_running: HashMap::new(),
            inits: pshared::Inits::default(),
            timed_waits: Vec::new(),
            pending_child: None,
            #[cfg(all(feature = "instrumented-libc", feature = "coro"))]
            pending_pthread_clones: Vec::new(),
        }
    }

    unsafe fn add(&mut self, mut t: Thread) {
        let pt = t.pthread;
        let task = self.task_provider.register_task(pt);
        t.task = Some(task);
        if scheduler::logging_enabled() {
            log_line!(
                "[psched] TaskRegistered(tid={}) task={}",
                t.tid,
                task.creation_idx()
            );
        }
        self.threads.push(pt);
        self.info.insert(pt, Box::new(t));
    }

    fn remove(&mut self, pt: PthreadT) {
        self.threads.retain(|&x| x != pt);
        if let Some(t) = self.info.get_mut(&pt) {
            t.is_exited = true;
            if scheduler::logging_enabled()
                && let Some(task) = t.task
            {
                log_line!("[psched] TaskExit task={}", task.creation_idx());
            }
            unsafe {
                t.task
                    .expect("psched: registered thread has no task handle")
                    .deactivate();
            }
        }
    }

    fn t(&mut self, pt: PthreadT) -> &mut Thread {
        self.info
            .get_mut(&pt)
            .expect("psched: unknown thread")
            .as_mut()
    }

    fn task(&self, pt: PthreadT) -> TaskHandle {
        self.info
            .get(&pt)
            .and_then(|t| t.task)
            .expect("psched: unknown task")
    }

    fn choose_index(&mut self, blocking: &[bool]) -> Option<usize> {
        self.scheduler.choose(blocking)
    }

    /// Complete a deferred child startup handshake.
    ///
    /// `psched_pthread_create` cannot always wait for the child immediately
    /// because sanitizer runtimes have post-create handshakes to complete.
    /// Before the next scheduling decision, or before storing another pending
    /// child, we wait until the child has registered and then mark it runnable.
    unsafe fn drain_pending_child(&mut self) {
        if let Some((sa, child_pt)) = self.pending_child.take() {
            while !(*sa).ready {
                self.task_provider
                    .park(ParkingHandle::new(addr_of_mut!((*sa).ready_cond)));
            }
            drop(Box::from_raw(sa));
            if self.info.contains_key(&child_pt) {
                self.task(child_pt).set_startup_done(true);
            }
        }
    }

    /// Signal `next`'s suspend_cond and, if `suspend_caller` and next≠caller,
    /// suspend `caller` by waiting on its own cond (releases GMTX atomically).
    /// Must be called with GMTX held.
    unsafe fn wake_local(&mut self, next: PthreadT, suspend_caller: bool, caller: PthreadT) {
        if next != caller {
            let cond_ptr = addr_of_mut!(self.info.get_mut(&next).unwrap().suspend_cond);
            self.task_provider.wake(ParkingHandle::new(cond_ptr));
            if suspend_caller {
                let my_cond = addr_of_mut!(self.info.get_mut(&caller).unwrap().suspend_cond);
                self.task_provider.park(ParkingHandle::new(my_cond));
            }
        }
    }

    unsafe fn mark_waiting(&mut self, pt: PthreadT, is_waiting: bool) {
        if self.info.contains_key(&pt) {
            self.task(pt).set_waiting(is_waiting);
        }
    }

    unsafe fn park_if_blocked(&mut self, caller: PthreadT) {
        // A retired task, such as one running thread-exit destructors, is
        // marked blocking but nothing will ever wake it; as in
        // context_switch, it runs straight through.
        if self.threads.contains(&caller) && self.task(caller).is_blocking() {
            self.task(caller).set_waiting(true);
            let cond = addr_of_mut!(self.t(caller).suspend_cond);
            self.task_provider.park(ParkingHandle::new(cond));
            self.task(caller).set_waiting(false);
            self.reap_remote_expiries();
        }
    }

    /// Pick a random non-blocking thread and hand control to it, suspending caller.
    unsafe fn context_switch(&mut self, caller: PthreadT) {
        // Drain any pending child registration.  The cond_wait releases GMTX
        // while waiting, so the child's trampoline can acquire it to register.
        self.drain_pending_child();

        if !self.threads.contains(&caller) {
            return;
        }

        if !self.task(caller).startup_done() {
            self.task(caller).set_startup_done(true);
        }
        virt::tick();

        let event = self.info.get(&caller).and_then(|t| t.next_event);
        let caller_task = self.task(caller).creation_idx();
        self.scheduler.on_event(caller_task, event.as_ref());
        if event.is_some() {
            self.clear_event(caller);
        }

        let avoid_self = self.scheduler.avoid_self_on_stutter()
            && (event.is_none()
                || matches!(
                    event,
                    Some(Event {
                        kind: EventKind::SchedYield,
                        ..
                    })
                ));

        let choice = self.choose_task(caller, avoid_self);
        if scheduler::logging_enabled() {
            let blocked = if self.task(caller).is_blocking() {
                " blocked"
            } else {
                ""
            };
            match choice {
                Some(choice) if choice.pthread != caller => match choice.creation_idx {
                    Some(to) => log_line!("[psched] Switch(to={to}{blocked}) task={caller_task}"),
                    None => log_line!(
                        "[psched] Switch(to=domain {}{blocked}) task={caller_task}",
                        choice.domain
                    ),
                },
                Some(_) => {}
                None => log_line!("[psched] NoRunnableTask({blocked}) task={caller_task}"),
            }
        }
        if let Some(choice) = choice {
            self.mark_waiting(caller, true);
            if let SwitchResult::WakeLocal {
                pthread,
                suspend_caller,
            } = self
                .task_provider
                .switch_task(choice, caller, SwitchMode::SuspendCurrent)
            {
                self.reap_remote_expiries();
                self.wake_local(pthread, suspend_caller, caller);
            }
            self.reap_remote_expiries();
            self.mark_waiting(caller, false);
        }
    }

    /// Picks the next task to run. Tasks blocked on I/O become candidates
    /// once their descriptors are ready; when no task can run but some wait
    /// on I/O, this waits in the kernel for one of them.
    unsafe fn choose_task(&mut self, caller: PthreadT, avoid_self: bool) -> Option<TaskChoice> {
        task_provider::settle_exits();
        task_provider::wake_io_waiters(false);
        self.expire_due_waits();
        loop {
            if let Some(choice) = self.choose_runnable_task(caller, avoid_self) {
                return Some(choice);
            }
            // Deadlines pass in virtual time: once no task can run.
            if self.expire_timed_wait() {
                continue;
            }
            if task_provider::retry_lock_waiters() {
                continue;
            }
            if !task_provider::wake_io_waiters(true) {
                return None;
            }
        }
    }

    unsafe fn choose_runnable_task(
        &mut self,
        caller: PthreadT,
        avoid_self: bool,
    ) -> Option<TaskChoice> {
        if self.info.contains_key(&caller) {
            self.task(caller).set_waiting(true);
        }
        let scheduler = &mut self.scheduler;
        let mut choose_index = |n: usize| {
            let blocking = vec![false; n];
            scheduler.choose(&blocking)
        };
        if let Some(choice) =
            self.task_provider
                .choose_domain_task(caller, avoid_self, &mut choose_index)
        {
            return Some(choice);
        }
        if self.info.contains_key(&caller) {
            self.task(caller).set_waiting(false);
        }

        let current = self.task_provider.current_domain();
        {
            let mut tasks = Vec::new();
            for pt in self.threads.iter().copied() {
                let t = self.info[&pt].as_ref();
                let task = t
                    .task
                    .expect("psched: registered thread has no task handle");
                if !task.is_blocking() && task.startup_done() && (pt == caller || task.is_waiting())
                {
                    tasks.push(TaskChoice {
                        creation_idx: Some(task.creation_idx()),
                        domain: current,
                        pthread: pt,
                    });
                }
            }
            if avoid_self && tasks.len() > 1 {
                tasks.retain(|task| task.pthread != caller);
            }
            let blocking = vec![false; tasks.len()];
            self.choose_index(&blocking).map(|idx| tasks[idx])
        }
    }

    // ── event helpers ─────────────────────────────────────────────────

    fn set_event(&mut self, pt: PthreadT, ev: Event) {
        self.t(pt).next_event = Some(ev);
    }

    fn clear_event(&mut self, pt: PthreadT) {
        self.t(pt).next_event = None;
    }

    #[cfg(all(feature = "instrumented-libc", feature = "coro"))]
    unsafe fn attach_pthread_to_latest_clone(&mut self, pthread: PthreadT) {
        let Some(task_key) = self.pending_pthread_clones.pop().or_else(|| {
            self.threads
                .iter()
                .copied()
                .filter(|key| (*key as usize) >= 1_000_000)
                .max_by_key(|key| *key as usize)
        }) else {
            return;
        };
        if task_key == pthread {
            return;
        }
        let Some(mut thread) = self.info.remove(&task_key) else {
            return;
        };
        self.threads.retain(|&x| x != task_key);
        thread.pthread = pthread;
        self.threads.push(pthread);
        self.info.insert(pthread, thread);
        self.task_provider
            .attach_pthread(task_key as usize, pthread);
    }

    // ── mutex helpers ─────────────────────────────────────────────────

    fn will_block(&self, key: usize, tid: libc::pid_t) -> bool {
        match self.mutexes.get(&key) {
            Some(m) => m.owner_tid != 0 && m.owner_tid != tid,
            None => false,
        }
    }

    fn is_recursive_mutex(&self, key: usize) -> bool {
        self.recursive_mutexes.contains(&key)
    }

    unsafe fn mutex_lock(&mut self, key: usize, caller: PthreadT) {
        let tid = self.info[&caller].tid;
        loop {
            let e = self.mutexes.entry(key).or_insert(SMutex {
                owner_tid: tid,
                recursive_count: 0,
                waiters: Vec::new(),
            });
            if e.owner_tid == tid {
                e.recursive_count += 1;
                return;
            }
            if !e.waiters.contains(&caller) {
                e.waiters.push(caller);
            }
            self.task(caller).set_blocking(true);
            self.context_switch(caller);
            // context_switch may have returned immediately (None path) without
            // suspending us, e.g. when the mutex owner is running but not in
            // psched's cond_wait (common in TSAN mode where threads run freely).
            // In that case we must release GMTX by doing a real cond_wait so
            // the owner can acquire GMTX to call mutex_unlock.
            // mutex_unlock will signal our suspend_cond after transferring
            // ownership, so this wait is always eventually resolved.
            self.park_if_blocked(caller);
        }
    }

    unsafe fn mutex_unlock(&mut self, key: usize, caller: PthreadT) -> libc::c_int {
        let tid = self.info[&caller].tid;
        // Phase 1: validate and decrement. Produce waiter_count; borrow ends at block exit.
        let waiter_count = {
            let m = match self.mutexes.get_mut(&key) {
                Some(m) => m,
                None => return libc::EINVAL,
            };
            if m.owner_tid != tid {
                return libc::EPERM;
            }
            m.recursive_count -= 1;
            if m.recursive_count > 0 {
                return 0;
            }
            m.waiters.len()
        }; // borrow of self.mutexes released here
        if waiter_count == 0 {
            self.mutexes.remove(&key);
            return 0;
        }
        // Phase 2: pick a random waiter (needs self.scheduler, no mutexes borrow active).
        let blocking = vec![false; waiter_count];
        let idx = self
            .choose_index(&blocking)
            .expect("psched: non-empty waiter list");
        // Phase 3: transfer ownership to chosen waiter.
        let waiter = self.mutexes.get_mut(&key).unwrap().waiters.remove(idx);
        let waiter_tid = self.info[&waiter].tid;
        self.mutexes.get_mut(&key).unwrap().owner_tid = waiter_tid;
        self.task(waiter).set_blocking(false);
        0
    }
}

// ── pthread mutex metadata ─────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_note_pthread_mutexattr_init(attr: *mut MutexAttrT) {
    ensure_init();
    psched_glock();
    st().recursive_mutex_attrs.remove(&(attr as usize));
    psched_gunlock();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_note_pthread_mutexattr_settype(
    attr: *mut MutexAttrT,
    kind: libc::c_int,
) {
    ensure_init();
    psched_glock();
    let key = attr as usize;
    if kind == libc::PTHREAD_MUTEX_RECURSIVE {
        st().recursive_mutex_attrs.insert(key);
    } else {
        st().recursive_mutex_attrs.remove(&key);
    }
    psched_gunlock();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_note_pthread_mutexattr_destroy(attr: *mut MutexAttrT) {
    ensure_init();
    psched_glock();
    st().recursive_mutex_attrs.remove(&(attr as usize));
    psched_gunlock();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_note_pthread_mutex_init(
    lock: *mut MutexT,
    attr: *const MutexAttrT,
) {
    ensure_init();
    psched_glock();
    let key = lock as usize;
    if !attr.is_null() && st().recursive_mutex_attrs.contains(&(attr as usize)) {
        st().recursive_mutexes.insert(key);
    } else {
        st().recursive_mutexes.remove(&key);
    }
    psched_gunlock();
    pshared::note_mutex_init(lock, attr);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_note_pthread_mutex_destroy(lock: *mut MutexT) {
    ensure_init();
    psched_glock();
    let key = lock as usize;
    st().recursive_mutexes.remove(&key);
    st().mutexes.remove(&key);
    psched_gunlock();
    pshared::forget(lock.cast());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_mutexattr_init(attr: *mut MutexAttrT) -> libc::c_int {
    let r = with_internal_depth(|| libc::pthread_mutexattr_init(attr));
    if r == 0 {
        psched_note_pthread_mutexattr_init(attr);
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_mutexattr_settype(
    attr: *mut MutexAttrT,
    kind: libc::c_int,
) -> libc::c_int {
    let r = with_internal_depth(|| libc::pthread_mutexattr_settype(attr, kind));
    if r == 0 {
        psched_note_pthread_mutexattr_settype(attr, kind);
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_mutexattr_destroy(attr: *mut MutexAttrT) -> libc::c_int {
    let r = with_internal_depth(|| libc::pthread_mutexattr_destroy(attr));
    if r == 0 {
        psched_note_pthread_mutexattr_destroy(attr);
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_mutex_init(
    lock: *mut MutexT,
    attr: *const MutexAttrT,
) -> libc::c_int {
    let r = with_internal_depth(|| libc::pthread_mutex_init(lock, attr));
    if r == 0 {
        psched_note_pthread_mutex_init(lock, attr);
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_mutex_destroy(lock: *mut MutexT) -> libc::c_int {
    let r = with_internal_depth(|| libc::pthread_mutex_destroy(lock));
    if r == 0 {
        psched_note_pthread_mutex_destroy(lock);
    }
    r
}

// ── Globals ───────────────────────────────────────────────────────────────

static mut GMTX: MutexT = libc::PTHREAD_MUTEX_INITIALIZER;
static mut STATE: Option<State> = None;
static INITED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static MY_PT: RefCell<PthreadT> = const { RefCell::new(unsafe { std::mem::zeroed() }) };
}

fn my_pt() -> PthreadT {
    #[cfg(feature = "instrumented-libc")]
    {
        unsafe { libc::pthread_self() }
    }
    #[cfg(not(feature = "instrumented-libc"))]
    {
        MY_PT.with(|c| *c.borrow())
    }
}

// ── Logging ───────────────────────────────────────────────────────────────

/// Writes one log line to stderr with a single raw `write` syscall.
///
/// psched logs from inside libc, including from constructors that run before
/// the dynamic linker has set up thread-local storage. `eprintln!` takes
/// std's stderr lock, which reads a Rust thread-local and faults there (and
/// would re-enter libc's wrapped `write`). Lines longer than the buffer are
/// truncated.
pub(crate) fn write_log_line(args: core::fmt::Arguments<'_>) {
    struct Buf {
        bytes: [u8; 512],
        len: usize,
    }
    impl core::fmt::Write for Buf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            // Keep the last byte for the newline.
            let room = self.bytes.len() - 1 - self.len;
            let n = s.len().min(room);
            self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }
    let mut buf = Buf {
        bytes: [0; 512],
        len: 0,
    };
    let _ = core::fmt::Write::write_fmt(&mut buf, args);
    buf.bytes[buf.len] = b'\n';
    buf.len += 1;
    unsafe {
        seccomp::raw_syscall6(
            libc::SYS_write,
            2,
            buf.bytes.as_ptr() as libc::c_long,
            buf.len as libc::c_long,
            0,
            0,
            0,
        );
    }
}

/// `eprintln!` replacement that is safe inside instrumented libc; see
/// [`write_log_line`].
#[macro_export]
#[doc(hidden)]
macro_rules! log_line {
    ($($arg:tt)*) => {
        $crate::write_log_line(format_args!($($arg)*))
    };
}

// ── Return-address intrinsic ──────────────────────────────────────────────

unsafe extern "llvm-intrinsic" {
    /// LLVM intrinsic: address in the caller that the current function will
    /// return to.  Level 0 = immediate caller; equivalent to
    /// `__builtin_return_address(0)` in GCC/Clang or `@returnAddress()` in Zig.
    #[link_name = "llvm.returnaddress"]
    fn llvm_returnaddress(level: i32) -> *const u8;
}

/// Returns the address in the caller's code that triggered the current
/// scheduling point.  Must be `#[inline(always)]` so the captured address
/// belongs to the outermost exported function frame, not an psched helper.
#[inline(always)]
fn return_address() -> u64 {
    unsafe { llvm_returnaddress(0) as u64 }
}

// ── Direct libpthread bindings (bypass instrumented public wrappers) ──────
//
// psched uses its own internal synchronisation primitives (GMTX, suspend_cond,
// ready_cond) that must NOT go through instrumented libc's public wrappers.
// Otherwise psched's ordinary PLT calls can route:
//
//   psched glock() → PLT → pthread_mutex_lock wrapper
//                       → psched_pthread_mutex_lock
//                       → glock() …  (deadlock / depth-2 panic)
//
// Fetching the real libpthread symbols via dlopen/dlsym breaks the cycle:
// those raw function-pointer calls bypass both the PLT and the TSAN
// interceptors, so psched's internal calls reach libpthread directly.

#[allow(dead_code)] // `create` unused when --features asan routes through PLT
struct RealPt {
    mutex_lock: unsafe extern "C" fn(*mut MutexT) -> libc::c_int,
    mutex_unlock: unsafe extern "C" fn(*mut MutexT) -> libc::c_int,
    cond_wait: unsafe extern "C" fn(*mut CondT, *mut MutexT) -> libc::c_int,
    cond_signal: unsafe extern "C" fn(*mut CondT) -> libc::c_int,
    create: unsafe extern "C" fn(
        *mut PthreadT,
        *const AttrT,
        StartRoutine,
        *mut libc::c_void,
    ) -> libc::c_int,
    join: unsafe extern "C" fn(PthreadT, *mut *mut libc::c_void) -> libc::c_int,
}

static REAL_PT: std::sync::OnceLock<RealPt> = std::sync::OnceLock::new();

#[cfg(feature = "instrumented-libc")]
unsafe extern "C" {
    #[link_name = "__psched_real_pthread_mutex_lock"]
    fn instrumented_libc_mutex_lock(mutex: *mut MutexT) -> libc::c_int;
    #[link_name = "__psched_real_pthread_mutex_unlock"]
    fn instrumented_libc_mutex_unlock(mutex: *mut MutexT) -> libc::c_int;
    #[link_name = "__psched_real_pthread_cond_wait"]
    fn instrumented_libc_cond_wait(cond: *mut CondT, mutex: *mut MutexT) -> libc::c_int;
    #[link_name = "__psched_real_pthread_cond_signal"]
    fn instrumented_libc_cond_signal(cond: *mut CondT) -> libc::c_int;
    #[link_name = "__psched_real_pthread_create"]
    fn instrumented_libc_create(
        thread: *mut PthreadT,
        attr: *const AttrT,
        start: StartRoutine,
        arg: *mut libc::c_void,
    ) -> libc::c_int;
    #[link_name = "__psched_real_pthread_join"]
    fn instrumented_libc_join(thread: PthreadT, retval: *mut *mut libc::c_void) -> libc::c_int;
    #[cfg(not(feature = "coro"))]
    #[link_name = "__clone"]
    fn real_clone(
        func: CloneStart,
        stack: *mut libc::c_void,
        flags: libc::c_int,
        arg: *mut libc::c_void,
        ptid: *mut libc::pid_t,
        tls: *mut libc::c_void,
        ctid: *mut libc::c_void,
    ) -> libc::c_int;
}

unsafe fn rpt() -> &'static RealPt {
    REAL_PT.get_or_init(|| {
        #[cfg(feature = "instrumented-libc")]
        {
            RealPt {
                mutex_lock: instrumented_libc_mutex_lock,
                mutex_unlock: instrumented_libc_mutex_unlock,
                cond_wait: instrumented_libc_cond_wait,
                cond_signal: instrumented_libc_cond_signal,
                create: instrumented_libc_create,
                join: instrumented_libc_join,
            }
        }

        #[cfg(not(feature = "instrumented-libc"))]
        {
            // Try the traditional stub first; on glibc >= 2.34 the symbols live in
            // libc.so.6 and libpthread.so.0 is a forwarding stub that still responds
            // to dlsym correctly.  RTLD_NOLOAD avoids loading anything new.
            let mut lib = libc::dlopen(
                c"libpthread.so.0".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_NOLOAD,
            );
            if lib.is_null() {
                lib = libc::dlopen(c"libc.so.6".as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD);
            }
            assert!(
                !lib.is_null(),
                "psched: cannot resolve libpthread/libc via dlopen"
            );

            // Helper: look up one symbol and transmute to the target function-pointer
            // type.  Function pointers and data pointers share the same width on every
            // platform psched targets, so the transmute is sound.
            unsafe fn sym<T: Copy>(lib: *mut libc::c_void, name: &[u8]) -> T {
                let p = libc::dlsym(lib, name.as_ptr() as *const _);
                assert!(!p.is_null(), "psched: dlsym returned null");
                std::mem::transmute_copy::<*mut libc::c_void, T>(&p)
            }

            RealPt {
                mutex_lock: sym(lib, b"pthread_mutex_lock\0"),
                mutex_unlock: sym(lib, b"pthread_mutex_unlock\0"),
                cond_wait: sym(lib, b"pthread_cond_wait\0"),
                cond_signal: sym(lib, b"pthread_cond_signal\0"),
                create: sym(lib, b"pthread_create\0"),
                join: sym(lib, b"pthread_join\0"),
            }
        }
    })
}

pub(crate) unsafe fn thread_glock() {
    with_internal_depth(|| (rpt().mutex_lock)(addr_of_mut!(GMTX)));
}
pub(crate) unsafe fn thread_gunlock() {
    with_internal_depth(|| (rpt().mutex_unlock)(addr_of_mut!(GMTX)));
}

unsafe fn psched_glock() {
    st().task_provider.global_lock();
    tsan::sync_acquire();
}

unsafe fn psched_gunlock() {
    tsan::sync_release();
    st().task_provider.global_unlock();
}

pub(crate) unsafe fn thread_cond_wait(cond: *mut CondT) {
    signals::hold();
    tsan::sync_release();
    with_internal_depth(|| (rpt().cond_wait)(cond, addr_of_mut!(GMTX)));
    tsan::sync_acquire();
}

#[cfg(not(feature = "instrumented-libc"))]
extern "C" fn process_atexit() {
    unsafe {
        // Flushes stdio while the process still holds the turn, rather
        // than after it hands over, when its writes would race the tasks
        // that run next.
        libc::fflush(core::ptr::null_mut());
        psched_process_exit();
    }
}

pub(crate) unsafe fn reset_local_state_after_fork() {
    // The child's objects are the parent's, as initialized.
    let inits = (*addr_of_mut!(STATE)).take().map(|state| state.inits);
    INITED.store(false, Ordering::SeqCst);
    psched_init();
    if let Some(inits) = inits {
        st().inits = inits;
    }
}

#[cfg(feature = "tsan")]
pub unsafe fn psched_is_tsan_thread_start(start: StartRoutine, arg: *mut libc::c_void) -> bool {
    tsan::is_thread_start(start, arg)
}

#[cfg(feature = "tsan")]
pub unsafe fn psched_is_tsan_background_start(start: StartRoutine, arg: *mut libc::c_void) -> bool {
    tsan::is_background_start(start, arg)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_before_fork() {
    ensure_init();
    st().task_provider.before_fork();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_after_fork_parent(child: libc::pid_t) {
    if st().task_provider.after_fork_parent(child) {
        psched_glock();
        let caller = my_pt();
        st().context_switch(caller);
        psched_gunlock();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_after_fork_child() {
    st().task_provider.after_fork_child();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_process_exit() {
    // Called by the program, or by psched's atexit handler, as the program
    // goes on to run more code before it dies.
    leave_schedule(Departure::ExitRunningCode);
}

/// Hands the schedule on for good as the process departs.
pub(crate) unsafe fn leave_schedule(departure: Departure) {
    if !INITED.load(Ordering::Acquire) {
        // A program executed in a scheduled process holds that process's
        // turn from its start, and may exit before any other call to psched,
        // as `sh -c 'exit 3'` does: it joins the schedule now so that it
        // hands the turn on.
        if std::env::var_os("PSCHED_PROCESS_SLOT").is_none() {
            exit_current_domain(None, departure);
            return;
        }
        ensure_init();
    }

    psched_glock();
    // This process's tasks end with it, so only another process's task can
    // run next. Retire them first so that one of them blocked on I/O does
    // not make the scheduler wait for a descriptor nobody will touch.
    task_provider::deactivate_current_domain_tasks();
    // The exit itself can make a waiter's descriptor ready, such as a
    // parent's pidfd in waitpid or the other end of a pipe, but only once
    // this process is gone. Waiting for that here would deadlock, so wake
    // the waiters to check again in their own processes.
    task_provider::wake_all_io_waiters();
    // The exit also drops the process's kernel locks.
    task_provider::wake_lock_waiters();
    let next = st().choose_task(0 as PthreadT, false);
    st().task_provider.process_exit(next, departure);
    psched_gunlock();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_process_exit_status(status: libc::c_int) -> ! {
    leave_schedule(Departure::Exit);
    seccomp::raw_syscall6(libc::SYS_exit_group, status.into(), 0, 0, 0, 0, 0);
    core::hint::unreachable_unchecked()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_fork() -> libc::pid_t {
    ensure_init();
    st().task_provider.fork()
}

/// The caller's psched recursion depth, for a forked child to inherit with
/// [`inherit_depth`].
pub(crate) fn fork_depth() -> u32 {
    #[cfg(feature = "instrumented-libc")]
    {
        instrumented_depth_load()
    }
    #[cfg(not(feature = "instrumented-libc"))]
    {
        0
    }
}

/// Gives a forked child its parent's recursion depth. The instrumented-libc
/// depth is keyed by thread id, so the child's new thread starts without
/// one; it must inherit it before running any wrapped libc function, or a
/// call psched makes internally, such as the fork gate's `sem_wait`, looks
/// like an outermost application call and re-enters the scheduler.
pub(crate) fn inherit_depth(depth: u32) {
    #[cfg(feature = "instrumented-libc")]
    instrumented_depth_store(depth);
    #[cfg(not(feature = "instrumented-libc"))]
    let _ = depth;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_syscall(
    number: libc::c_long,
    a0: libc::c_long,
    a1: libc::c_long,
    a2: libc::c_long,
    a3: libc::c_long,
    a4: libc::c_long,
    a5: libc::c_long,
) -> libc::c_long {
    if number == libc::SYS_clone {
        ensure_init();
        return st().task_provider.clone_process(a0, a1, a2, a3, a4).into();
    }
    if number == libc::SYS_fork {
        return psched_fork().into();
    }
    if let Some(r) = virt_syscall(number, &[a0, a1, a2, a3, a4, a5]) {
        return io::libc_result(r);
    }
    if io::is_modeled(number) {
        return io::syscall(return_address(), number, [a0, a1, a2, a3, a4, a5]);
    }
    if locks::is_lock_syscall(number) {
        let args = [a0, a1, a2, a3, a4, a5];
        return io::libc_result(locks::syscall(return_address(), number, &args, true));
    }
    if let Some(r) = io::guarded_syscall(number, &[a0, a1, a2, a3, a4, a5]) {
        locks::after_close(number, r);
        return io::libc_result(r);
    }
    if virt::waits_in_kernel(number) {
        let args = [a0, a1, a2, a3, a4, a5];
        return virt::kernel_wait(number, args, || {
            libc::syscall(number, a0, a1, a2, a3, a4, a5)
        });
    }

    let r = libc::syscall(number, a0, a1, a2, a3, a4, a5);
    files::after_syscall(number, &[a0, a1, a2, a3, a4, a5], r);
    r
}

/// Runs a syscall instruction reached outside psched that psched must run
/// itself, seen by the seccomp trap or the e9patch hook: a raw `fork` or
/// process-style `clone` runs as a scheduled process clone, and a call that
/// closes descriptors spares psched's reserved ones. Stores the raw syscall
/// result (or -errno) in `ret` and returns true; returns false when the
/// instruction should run unchanged, including thread-style clones.
/// Runs `getrandom`, `clock_gettime`, or a sleep against psched's
/// deterministic models (see `virt` and `sync`), returning the raw result or
/// -errno; None for other syscalls and before psched starts.
unsafe fn virt_syscall(number: libc::c_long, args: &[libc::c_long; 6]) -> Option<libc::c_long> {
    match number {
        libc::SYS_getrandom if virt::models_random() => Some(virt::fill_random(
            args[0] as *mut libc::c_void,
            args[1] as usize,
            args[2] as libc::c_uint,
        )),
        libc::SYS_nanosleep => Some(
            match sync::psched_nanosleep(args[0] as *const _, args[1] as *mut _) {
                0 => 0,
                _ => -libc::c_long::from(*libc::__errno_location()),
            },
        ),
        libc::SYS_clock_nanosleep => Some(-libc::c_long::from(sync::psched_clock_nanosleep(
            args[0] as libc::clockid_t,
            args[1] as libc::c_int,
            args[2] as *const _,
            args[3] as *mut _,
        ))),
        libc::SYS_times => Some(match virt::psched_times(args[0] as *mut _) {
            -1 => -libc::c_long::from(*libc::__errno_location()),
            ticks => ticks,
        }),
        libc::SYS_getrusage => Some(
            match virt::psched_getrusage(args[0] as libc::c_int, args[1] as *mut _) {
                0 => 0,
                _ => -libc::c_long::from(*libc::__errno_location()),
            },
        ),
        libc::SYS_futex => sync::futex(args, return_address()),
        libc::SYS_clock_gettime => {
            let r = virt::psched_clock_gettime(args[0] as libc::clockid_t, args[1] as *mut _);
            Some(if r == 0 {
                0
            } else {
                -libc::c_long::from(*libc::__errno_location())
            })
        }
        _ => None,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_process_syscall(
    number: libc::c_long,
    args: *const libc::c_long,
    ret: *mut libc::c_long,
) -> bool {
    if is_in_psched() {
        return false;
    }
    let args = &*(args as *const [libc::c_long; 6]);
    if let Some(r) = io::guarded_syscall(number, args) {
        locks::after_close(number, r);
        *ret = r;
        return true;
    }
    if locks::is_lock_syscall(number) {
        *ret = locks::syscall(return_address(), number, args, true);
        return true;
    }
    if let Some(r) = virt_syscall(number, args) {
        *ret = r;
        return true;
    }
    let pid = match number {
        libc::SYS_fork => psched_fork(),
        libc::SYS_clone if args[0] & libc::c_long::from(libc::CLONE_VM) == 0 => {
            ensure_init();
            st().task_provider
                .clone_process(args[0], args[1], args[2], args[3], args[4])
        }
        _ => return false,
    };
    *ret = if pid < 0 {
        -libc::c_long::from(*libc::__errno_location())
    } else {
        pid.into()
    };
    true
}

#[cfg(feature = "instrumented-libc")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_libc_syscall(
    number: libc::c_long,
    a0: libc::c_long,
    a1: libc::c_long,
    a2: libc::c_long,
    a3: libc::c_long,
    a4: libc::c_long,
    a5: libc::c_long,
) -> libc::c_long {
    psched_activate_instrumented_libc();
    let outermost = psched_try_enter();
    let result = if outermost && number == libc::SYS_clone {
        psched_syscall(number, a0, a1, a2, a3, a4, a5)
    } else if outermost && let Some(r) = virt_syscall(number, &[a0, a1, a2, a3, a4, a5]) {
        io::libc_result(r)
    } else if outermost && io::is_modeled(number) {
        io::syscall(return_address(), number, [a0, a1, a2, a3, a4, a5])
    } else if outermost && locks::is_lock_syscall(number) {
        let args = [a0, a1, a2, a3, a4, a5];
        io::libc_result(locks::syscall(return_address(), number, &args, true))
    } else if let Some(r) = io::guarded_syscall(number, &[a0, a1, a2, a3, a4, a5])
        && outermost
    {
        locks::after_close(number, r);
        io::libc_result(r)
    } else if outermost && virt::waits_in_kernel(number) {
        let args = [a0, a1, a2, a3, a4, a5];
        virt::kernel_wait(number, args, || {
            psched_raw_syscall(number, a0, a1, a2, a3, a4, a5)
        })
    } else {
        psched_raw_syscall(number, a0, a1, a2, a3, a4, a5)
    };
    if outermost && number == libc::SYS_clone && result == 0 {
        instrumented_depth_store(1);
    }
    psched_exit();
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_raw_syscall(
    number: libc::c_long,
    a0: libc::c_long,
    a1: libc::c_long,
    a2: libc::c_long,
    a3: libc::c_long,
    a4: libc::c_long,
    a5: libc::c_long,
) -> libc::c_long {
    let result = seccomp::raw_syscall6(number, a0, a1, a2, a3, a4, a5);
    if (-4095..0).contains(&result) {
        *libc::__errno_location() = -result as libc::c_int;
        -1
    } else {
        result
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_execv(
    path: *const libc::c_char,
    argv: *const *const libc::c_char,
) -> libc::c_int {
    ensure_init();
    exec::execv(path, argv)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_execve(
    path: *const libc::c_char,
    argv: *const *const libc::c_char,
    envp: *const *const libc::c_char,
) -> libc::c_int {
    ensure_init();
    exec::execve(path, argv, envp)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_waitpid(
    pid: libc::pid_t,
    status: *mut libc::c_int,
    options: libc::c_int,
) -> libc::pid_t {
    ensure_init();
    task_provider::reap_handed_off(pid);
    if options & libc::WNOHANG != 0 {
        return with_internal_depth(|| libc::waitpid(pid, status, options));
    }

    loop {
        let r = with_internal_depth(|| libc::waitpid(pid, status, options | libc::WNOHANG));
        if r != 0 {
            return r;
        }
        // A blocked waiter lets the child's timed waits expire; one that
        // yields stays runnable and holds them off.
        if !io::wait_for_child(pid) {
            psched_sched_yield();
        }
        if signals::interrupts(true) {
            *libc::__errno_location() = libc::EINTR;
            return -1;
        }
    }
}

// ── Reentrancy depth tracking ─────────────────────────────────────────────────
//
// CALL_DEPTH is shared by instrumented libc's wrappers and psched's own
// trampoline/do_thread_exit.
//
// trampoline() and do_thread_exit() run in freshly created OS threads where
// CALL_DEPTH=0.  They call depth_enter() before any rpt() primitive so that
// any libc-internal re-entry through the instrumented wrappers is treated as
// non-outermost and forwarded to the preserved libc implementation instead of
// looping back into psched (which would deadlock on GMTX).

thread_local! {
    static CALL_DEPTH: AtomicU32 = const { AtomicU32::new(0) };
}

#[cfg(feature = "instrumented-libc")]
static INSTRUMENTED_LIBC_READY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "instrumented-libc")]
static INSTRUMENTED_DEPTH_TIDS: [AtomicI32; 128] = [const { AtomicI32::new(0) }; 128];
#[cfg(feature = "instrumented-libc")]
static INSTRUMENTED_DEPTHS: [AtomicU32; 128] = [const { AtomicU32::new(0) }; 128];
#[cfg(all(feature = "instrumented-libc", feature = "coro"))]
static PTHREAD_CREATE_DEPTH: AtomicU32 = AtomicU32::new(0);

#[cfg(feature = "instrumented-libc")]
#[unsafe(no_mangle)]
pub extern "C" fn psched_activate_instrumented_libc() {
    INSTRUMENTED_LIBC_READY.store(true, Ordering::Release);
}

#[cfg(feature = "instrumented-libc")]
fn instrumented_depth_slot() -> usize {
    let tid = unsafe { seccomp::raw_syscall6(libc::SYS_gettid, 0, 0, 0, 0, 0, 0) as libc::pid_t };
    for (idx, seen) in INSTRUMENTED_DEPTH_TIDS.iter().enumerate() {
        let value = seen.load(Ordering::Acquire);
        if value == tid {
            return idx;
        }
        if value == 0
            && seen
                .compare_exchange(0, tid, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return idx;
        }
    }
    0
}

#[cfg(feature = "instrumented-libc")]
fn instrumented_depth_fetch_add(delta: u32) -> u32 {
    #[cfg(feature = "coro")]
    if let Some(previous) = task_provider::coro_depth_fetch_add(delta) {
        return previous;
    }
    INSTRUMENTED_DEPTHS[instrumented_depth_slot()].fetch_add(delta, Ordering::Acquire)
}

#[cfg(feature = "instrumented-libc")]
fn instrumented_depth_fetch_sub(delta: u32) -> u32 {
    #[cfg(feature = "coro")]
    if let Some(previous) = task_provider::coro_depth_fetch_sub(delta) {
        return previous;
    }
    INSTRUMENTED_DEPTHS[instrumented_depth_slot()].fetch_sub(delta, Ordering::Release)
}

#[cfg(feature = "instrumented-libc")]
fn instrumented_depth_load() -> u32 {
    #[cfg(feature = "coro")]
    if let Some(depth) = task_provider::coro_depth_load() {
        return depth;
    }
    INSTRUMENTED_DEPTHS[instrumented_depth_slot()].load(Ordering::Relaxed)
}

#[cfg(feature = "instrumented-libc")]
fn instrumented_depth_store(depth: u32) {
    #[cfg(feature = "coro")]
    if task_provider::coro_depth_store(depth) {
        return;
    }
    INSTRUMENTED_DEPTHS[instrumented_depth_slot()].store(depth, Ordering::Relaxed);
}

#[inline]
fn instrumented_libc_ready() -> bool {
    #[cfg(feature = "instrumented-libc")]
    {
        INSTRUMENTED_LIBC_READY.load(Ordering::Acquire)
    }
    #[cfg(not(feature = "instrumented-libc"))]
    {
        true
    }
}

/// Increment depth; return true iff this is the outermost (non-reentrant) call.
/// Called by instrumented libc wrappers on every entry.
#[unsafe(no_mangle)]
pub extern "C" fn psched_try_enter() -> bool {
    if !instrumented_libc_ready() {
        return false;
    }
    #[cfg(feature = "instrumented-libc")]
    {
        instrumented_depth_fetch_add(1) == 0
    }
    #[cfg(not(feature = "instrumented-libc"))]
    {
        CALL_DEPTH.with(|d| d.fetch_add(1, Ordering::Acquire) == 0)
    }
}

/// Decrement depth. Called by instrumented libc wrappers on every exit.
#[unsafe(no_mangle)]
pub extern "C" fn psched_exit() {
    if !instrumented_libc_ready() {
        return;
    }
    #[cfg(feature = "instrumented-libc")]
    let previous = instrumented_depth_fetch_sub(1);
    #[cfg(not(feature = "instrumented-libc"))]
    let previous = CALL_DEPTH.with(|d| d.fetch_sub(1, Ordering::Release));
    if previous == 1 {
        // Back in the program: signals held while psched parked this
        // thread run now.
        unsafe { signals::deliver(false) };
    }
}

#[cfg(all(feature = "instrumented-libc", target_env = "musl"))]
#[unsafe(no_mangle)]
pub extern "C" fn _dl_find_object(
    address: *const libc::c_void,
    result: *mut libc::c_void,
) -> libc::c_int {
    unsafe { psched_musl_dl_find_object(address, result) }
}

#[cfg(target_env = "musl")]
#[repr(C)]
struct DlFindObject {
    flags: u64,
    map_start: *mut libc::c_void,
    map_end: *mut libc::c_void,
    link_map: *mut libc::c_void,
    eh_frame: *mut libc::c_void,
    reserved: [u64; 7],
}

#[cfg(target_env = "musl")]
struct DlFindContext {
    address: usize,
    result: *mut DlFindObject,
    found: bool,
}

#[cfg(target_env = "musl")]
unsafe extern "C" fn find_dl_object(
    info: *mut libc::dl_phdr_info,
    _size: libc::size_t,
    data: *mut libc::c_void,
) -> libc::c_int {
    let context = &mut *data.cast::<DlFindContext>();
    let info = &*info;
    let headers = core::slice::from_raw_parts(info.dlpi_phdr, info.dlpi_phnum as usize);
    let base = info.dlpi_addr as usize;
    let mut map_start = usize::MAX;
    let mut map_end = 0usize;
    let mut eh_frame = 0usize;
    let mut contains_address = false;

    for header in headers {
        let start = base.saturating_add(header.p_vaddr as usize);
        if header.p_type == libc::PT_LOAD {
            let end = start.saturating_add(header.p_memsz as usize);
            map_start = map_start.min(start);
            map_end = map_end.max(end);
            contains_address |= context.address >= start && context.address < end;
        } else if header.p_type == libc::PT_GNU_EH_FRAME {
            eh_frame = start;
        }
    }

    if !contains_address || eh_frame == 0 {
        return 0;
    }

    context.result.write(DlFindObject {
        flags: 0,
        map_start: map_start as *mut libc::c_void,
        map_end: map_end as *mut libc::c_void,
        link_map: core::ptr::null_mut(),
        eh_frame: eh_frame as *mut libc::c_void,
        reserved: [0; 7],
    });
    context.found = true;
    1
}

#[cfg(target_env = "musl")]
#[doc(hidden)]
pub unsafe fn psched_musl_dl_find_object(
    address: *const libc::c_void,
    result: *mut libc::c_void,
) -> libc::c_int {
    if address.is_null() || result.is_null() {
        return -1;
    }
    let mut context = DlFindContext {
        address: address as usize,
        result: result.cast(),
        found: false,
    };
    libc::dl_iterate_phdr(
        Some(find_dl_object),
        (&mut context as *mut DlFindContext).cast(),
    );
    if context.found { 0 } else { -1 }
}

/// Increment depth without checking. Used internally by trampoline/do_thread_exit.
#[inline]
fn depth_enter() {
    #[cfg(feature = "instrumented-libc")]
    instrumented_depth_fetch_add(1);
    #[cfg(not(feature = "instrumented-libc"))]
    CALL_DEPTH.with(|d| {
        d.fetch_add(1, Ordering::Acquire);
    });
}

/// Decrement depth. Paired with depth_enter().
#[inline]
fn depth_exit() {
    #[cfg(feature = "instrumented-libc")]
    instrumented_depth_fetch_sub(1);
    #[cfg(not(feature = "instrumented-libc"))]
    CALL_DEPTH.with(|d| {
        d.fetch_sub(1, Ordering::Release);
    });
}

/// Runs `f` at depth zero, as if called from the program, so that the libc
/// calls of a signal handler it runs reach psched's models.
pub(crate) fn with_outer_depth<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(feature = "instrumented-libc")]
    let saved = {
        let depth = instrumented_depth_load();
        instrumented_depth_store(0);
        depth
    };
    #[cfg(not(feature = "instrumented-libc"))]
    let saved = CALL_DEPTH.with(|d| d.swap(0, Ordering::AcqRel));
    let r = f();
    #[cfg(feature = "instrumented-libc")]
    instrumented_depth_store(saved);
    #[cfg(not(feature = "instrumented-libc"))]
    CALL_DEPTH.with(|d| d.store(saved, Ordering::Release));
    r
}

#[inline]
fn is_in_psched() -> bool {
    #[cfg(feature = "instrumented-libc")]
    {
        instrumented_depth_load() > 0
    }
    #[cfg(not(feature = "instrumented-libc"))]
    {
        CALL_DEPTH.with(|d| d.load(Ordering::Relaxed) > 0)
    }
}

#[inline]
fn with_internal_depth<T>(f: impl FnOnce() -> T) -> T {
    depth_enter();
    let r = f();
    depth_exit();
    r
}

/// Runs a scheduling point reached straight from application code, such as
/// an atomic or e9patch hook. With instrumented libc, psched's own libc
/// calls inside it, such as PSCHED_LOG's writes, must reach the real
/// implementations instead of re-entering psched through its wrappers. That
/// depth is tracked per task. Source integration has no wrappers, and its
/// depth is per OS thread, which coroutine tasks share, so it is left alone.
#[inline]
unsafe fn with_libc_wrappers_bypassed<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(feature = "instrumented-libc")]
    let r = with_internal_depth(f);
    #[cfg(not(feature = "instrumented-libc"))]
    let r = f();
    // Back in the program: signals held while psched parked this thread
    // run now.
    signals::deliver(false);
    r
}

unsafe fn st() -> &'static mut State {
    (*addr_of_mut!(STATE))
        .as_mut()
        .expect("psched not initialised")
}

#[cfg(feature = "instrumented-libc")]
unsafe fn seed_from_env() -> u64 {
    let ptr = libc::getenv(c"RANDOM_SEED".as_ptr());
    if ptr.is_null() {
        return 0x12345678abcdu64;
    }

    let mut seed = 0u64;
    let mut cursor = ptr.cast::<u8>();
    while cursor.read().is_ascii_digit() {
        seed = seed
            .saturating_mul(10)
            .saturating_add(u64::from(cursor.read() - b'0'));
        cursor = cursor.add(1);
    }
    seed
}

#[cfg(not(feature = "instrumented-libc"))]
fn seed_from_env() -> u64 {
    std::env::var("RANDOM_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x12345678abcdu64)
}

// ── psched_init ───────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_init() {
    if INITED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let seed = seed_from_env();
    STATE = Some(State::new(seed));
    virt::start(seed);
    let first_process = st().task_provider.current_domain() < 0;
    st().task_provider.register_current_domain(first_process);
    #[cfg(not(feature = "instrumented-libc"))]
    if first_process {
        with_internal_depth(|| libc::atexit(process_atexit));
    }

    let self_pt = libc::pthread_self();
    #[cfg(not(feature = "instrumented-libc"))]
    MY_PT.with(|c| *c.borrow_mut() = self_pt);
    psched_glock();
    st().add(Thread::new(self_pt));
    st().task(self_pt).set_startup_done(true);
    psched_gunlock();
    seccomp::install_tripwire_if_requested();
}

fn ensure_init() {
    if !INITED.load(Ordering::SeqCst) {
        unsafe {
            psched_init();
        }
    }
}

// ── psched_reinit ─────────────────────────────────────────────────────────

/// Reset the scheduler with a new seed.  Must be called from the main thread
/// only, after all previously-spawned threads have been joined.
/// Used by integration tests to run multiple scenarios in one process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_reinit(seed: u64) {
    if let Some(state) = (*addr_of_mut!(STATE)).as_mut() {
        state.scheduler.finish();
    }
    deactivate_current_domain_tasks();

    // Drop any existing state (previous test run's threads/mutexes/etc.).
    STATE = None;
    STATE = Some(State::new(seed));
    virt::start(seed);
    INITED.store(true, Ordering::SeqCst);
    if st().task_provider.current_domain() < 0 {
        st().task_provider.register_current_domain(true);
    }

    let self_pt = libc::pthread_self();
    #[cfg(not(feature = "instrumented-libc"))]
    MY_PT.with(|c| *c.borrow_mut() = self_pt);
    psched_glock();
    st().add(Thread::new(self_pt));
    st().task(self_pt).set_startup_done(true);
    psched_gunlock();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_dfs_reset() {
    scheduler::dfs_reset();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_dfs_has_next() -> bool {
    scheduler::dfs_has_next()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_dfs_finish_current() {
    if let Some(state) = (*addr_of_mut!(STATE)).as_mut() {
        state.scheduler.finish();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_dfs_completed_schedules() -> usize {
    scheduler::dfs_completed_schedules()
}

// ── Thread trampoline ─────────────────────────────────────────────────────

pub(crate) struct StartArg {
    pub(crate) routine: StartRoutine,
    pub(crate) arg: *mut libc::c_void,
    /// Signaled (with GMTX held) once the new thread has registered itself.
    pub(crate) ready_cond: CondT,
    pub(crate) ready: bool,
    /// The creator's program signal mask, if its signals were held (see
    /// `signals::adopt`).
    pub(crate) held: Option<u64>,
}
unsafe impl Send for StartArg {}

/// Shared cleanup logic for thread exit.  Must be called with GMTX *not* held.
pub(crate) unsafe fn do_thread_exit(caller: PthreadT) {
    // Raise CALL_DEPTH before acquiring GMTX so that any libc-internal PLT
    // re-entry through instrumented libc wrappers is treated as non-outermost.
    depth_enter();
    psched_glock();
    let joiner_opt = st().info.get(&caller).and_then(|t| t.joiner);
    if let Some(joiner) = joiner_opt {
        st().task(joiner).set_blocking(false);
    }
    st().remove(caller);
    task_provider::wake_io_waiters(false);
    let mut local_tasks = Vec::new();
    for pt in st().threads.iter().copied() {
        let task = st().task(pt);
        if !task.is_blocking() && task.startup_done() && task.is_waiting() {
            local_tasks.push(pt);
        }
    }
    if !local_tasks.is_empty() {
        let blocking = vec![false; local_tasks.len()];
        let idx = st()
            .choose_index(&blocking)
            .expect("psched: non-empty local exit task list");
        let next = local_tasks[idx];
        let cond_ptr = addr_of_mut!(st().t(next).suspend_cond);
        st().task_provider.wake(ParkingHandle::new(cond_ptr));
    } else if let Some(choice) = st().choose_task(0 as PthreadT, false) {
        let domain = st().task_provider.current_domain();
        let next = if choice.domain != domain && !st().threads.is_empty() {
            // This thread runs its process's turn, and the process's other
            // tasks are all blocked. Hand the turn to the other process and
            // wait for it to come back here, as a switching task does, then
            // pass it to the local task chosen then. Exiting at once would
            // leave no task to take the turn back; with coroutines, the
            // blocked task that resumed this one would run on without it.
            st().task_provider
                .hand_off_and_wait(choice)
                .and_then(|pthread| {
                    let local = TaskChoice {
                        creation_idx: None,
                        domain,
                        pthread,
                    };
                    match st().task_provider.switch_task(
                        local,
                        0 as PthreadT,
                        SwitchMode::ReleaseCurrent,
                    ) {
                        SwitchResult::WakeLocal { pthread, .. } => Some(pthread),
                        SwitchResult::Done => None,
                    }
                })
        } else {
            match st().task_provider.switch_task(
                choice,
                0 as PthreadT,
                SwitchMode::ReleaseCurrent,
            ) {
                SwitchResult::WakeLocal { pthread, .. } => Some(pthread),
                SwitchResult::Done => None,
            }
        };
        if let Some(pthread) = next
            && st().info.contains_key(&pthread)
        {
            let cond_ptr = addr_of_mut!(st().t(pthread).suspend_cond);
            st().task_provider.wake(ParkingHandle::new(cond_ptr));
        }
    }
    psched_gunlock();
    depth_exit();
}

// Safe fn required because libc::pthread_create takes a safe fn pointer.
#[allow(dead_code)]
pub(crate) extern "C" fn trampoline(raw: *mut libc::c_void) -> *mut libc::c_void {
    unsafe {
        let sa = &mut *(raw as *mut StartArg);
        let routine = sa.routine;
        let arg = sa.arg;
        signals::adopt(sa.held);

        let self_pt = libc::pthread_self();
        #[cfg(not(feature = "instrumented-libc"))]
        MY_PT.with(|c| *c.borrow_mut() = self_pt);

        // Raise CALL_DEPTH before calling any rpt() primitive so that any
        // libc-internal PLT re-entry (e.g. cond_wait releasing GMTX via
        // pthread_mutex_unlock through an instrumented wrapper) is seen as
        // non-outermost and forwarded to the preserved libc implementation
        // instead of routing back into psched (which would re-acquire GMTX).
        depth_enter();

        // Acquire GMTX (creator released it via pthread_cond_wait below).
        st().task_provider.global_lock();
        st().t(self_pt).tid = libc::syscall(libc::SYS_gettid) as libc::pid_t;

        // Signal parent that we are registered (parent may or may not be waiting).
        sa.ready = true;
        st().task_provider
            .wake(ParkingHandle::new(addr_of_mut!(sa.ready_cond)));

        // Under TSAN the parent returns from psched_pthread_create immediately
        // and the sanitiser runs its handshake (p->sync.Wait / p->start.Post)
        // before the parent issues any further pthread call.  If we entered an
        // initial cond_wait here, the child would never call the sanitiser's
        // start function (which does p->sync.Post) → deadlock.  Instead we
        // release GMTX and let the child run the user function immediately; the
        // first user pthread call will enter psched cooperative scheduling.
        //
        // Without TSAN we keep the initial cond_wait so cooperative scheduling
        // starts from the very beginning of the new thread's lifetime.
        #[cfg(not(feature = "tsan"))]
        {
            // Suspend until the scheduler picks us (releases GMTX atomically).
            st().task(self_pt).set_waiting(true);
            let cond_ptr = addr_of_mut!(st().t(self_pt).suspend_cond);
            st().task_provider.park(ParkingHandle::new(cond_ptr));
            st().task(self_pt).set_waiting(false);
        }

        st().task_provider.global_unlock();
        depth_exit();
        signals::deliver(false);

        // Run the user's thread function with CALL_DEPTH back to 0 so that
        // user calls to pthread_* are correctly intercepted by instrumented libc.
        let retval = routine(arg);
        // Scheduler cleanup then return naturally from the thread routine.
        // We intentionally do NOT call libc::pthread_exit here: doing so from
        // Rust conflicts with glibc's _Unwind_ForcedUnwind mechanism. With an
        // instrumented libc, the thread stays scheduled through libc's
        // teardown, such as TLS destructors and returning its stack and
        // malloc caches, and leaves at its exit syscall (psched_thread_exit).
        #[cfg(not(feature = "instrumented-libc"))]
        do_thread_exit(self_pt);
        retval
    }
}

// ── psched_pthread_create ─────────────────────────────────────────────────

#[unsafe(no_mangle)]
#[allow(unreachable_code)]
pub unsafe extern "C" fn psched_pthread_create(
    thread: *mut PthreadT,
    attr: *const AttrT,
    start_routine: StartRoutine,
    arg: *mut libc::c_void,
) -> libc::c_int {
    #[cfg(all(feature = "instrumented-libc", feature = "coro"))]
    {
        psched_activate_instrumented_libc();
        PTHREAD_CREATE_DEPTH.fetch_add(1, Ordering::AcqRel);
        let r = with_internal_depth(|| (rpt().create)(thread, attr, start_routine, arg));
        PTHREAD_CREATE_DEPTH.fetch_sub(1, Ordering::AcqRel);
        if r == 0 {
            ensure_init();
            psched_glock();
            st().attach_pthread_to_latest_clone(*thread);
            psched_gunlock();
        }
        return r;
    }

    ensure_init();

    #[cfg(feature = "tsan")]
    let tsan_gate = if tsan::is_thread_start(start_routine, arg) {
        Some(tsan::prepare_start_gate(arg))
    } else {
        None
    };

    let sa = Box::into_raw(Box::new(StartArg {
        routine: start_routine,
        arg,
        ready_cond: libc::PTHREAD_COND_INITIALIZER,
        ready: false,
        held: None,
    }));

    psched_glock();

    // `pending_child` is intentionally a single slot.  Consecutive
    // pthread_create calls can happen before any ordinary scheduling point, so
    // finish the previous child's registration before creating another OS
    // thread.  Doing this before the real create keeps registration order
    // deterministic instead of letting the old and new children race to GMTX.
    st().drain_pending_child();
    // Read after draining, which can park this thread and hold its signals:
    // the new thread starts with the mask the creator has now.
    (*sa).held = signals::held_mask();

    let r = st().task_provider.create(thread, attr, sa);

    if r != 0 {
        drop(Box::from_raw(sa));
        #[cfg(feature = "tsan")]
        if let Some(gate) = tsan_gate {
            tsan::restore_start_gate(arg, gate);
        }
        psched_gunlock();
        return r;
    }

    let child_tid = st().task_provider.task_tid(*thread);
    st().add(Thread::new_with_tid(*thread, child_tid));
    if st().task_provider.starts_waiting() {
        st().task(*thread).set_waiting(true);
    }

    // Return immediately without waiting for the child to register.  Sanitiser
    // runtimes (TSAN, ASAN) run their own post-create hooks (e.g. TSAN's
    // p->sync.Wait / p->start.Post handshake) between REAL(pthread_create)
    // returning and any subsequent pthread call.  If we block here waiting for
    // the child's ready_cond the child cannot make progress because it is
    // waiting for the sanitiser to complete its handshake — deadlock.
    //
    // Instead we stash (sa, child_pthread_t) in State::pending_child.  The
    // *next* scheduling point (any context_switch call) will drain the slot:
    // it waits for the child's ready_cond, frees sa, and marks startup_done.
    st().set_event(
        my_pt(),
        Event {
            instr_addr: return_address(),
            kind: EventKind::ThreadCreate,
        },
    );
    st().pending_child = Some((sa, *thread));
    psched_gunlock();
    r
}

#[cfg(feature = "instrumented-libc")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_clone(
    func: CloneStart,
    stack: *mut libc::c_void,
    flags: libc::c_int,
    arg: *mut libc::c_void,
    ptid: *mut libc::pid_t,
    tls: *mut libc::c_void,
    ctid: *mut libc::c_void,
) -> libc::c_int {
    psched_activate_instrumented_libc();

    #[cfg(not(feature = "coro"))]
    {
        return with_internal_depth(|| real_clone(func, stack, flags, arg, ptid, tls, ctid));
    }

    #[cfg(feature = "coro")]
    {
        ensure_init();
        psched_glock();
        let result = st().task_provider.clone_thread(CloneArgs {
            func,
            stack,
            stack_size: 0,
            flags,
            arg,
            ptid,
            tls,
            ctid,
        });
        let ret = match result {
            Ok(task) => {
                let task_key = task.task_key as PthreadT;
                st().add(Thread::new_with_tid(task_key, task.tid));
                if PTHREAD_CREATE_DEPTH.load(Ordering::Acquire) != 0 {
                    st().pending_pthread_clones.push(task_key);
                }
                st().task(task_key).set_startup_done(true);
                if st().task_provider.starts_waiting() {
                    st().task(task_key).set_waiting(true);
                }
                st().set_event(
                    my_pt(),
                    Event {
                        instr_addr: return_address(),
                        kind: EventKind::ThreadCreate,
                    },
                );
                task.tid
            }
            Err(errno) => -errno,
        };
        psched_gunlock();
        ret
    }
}

#[cfg(feature = "instrumented-libc")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_clone_internal(
    args: *mut libc::c_void,
    func: CloneStart,
    arg: *mut libc::c_void,
) -> libc::c_int {
    if args.is_null() {
        *libc::__errno_location() = libc::EINVAL;
        return -1;
    }
    let args = &*args.cast::<LinuxCloneArgs>();
    let flags = (args.flags | args.exit_signal) as libc::c_int;
    psched_activate_instrumented_libc();

    #[cfg(not(feature = "coro"))]
    let result = with_internal_depth(|| {
        real_clone(
            func,
            (args.stack as usize).saturating_add(args.stack_size as usize) as *mut libc::c_void,
            flags,
            arg,
            args.parent_tid as usize as *mut libc::pid_t,
            args.tls as usize as *mut libc::c_void,
            args.child_tid as usize as *mut libc::c_void,
        )
    });

    #[cfg(feature = "coro")]
    let result = {
        ensure_init();
        psched_glock();
        let result = st().task_provider.clone_thread(CloneArgs {
            func,
            stack: (args.stack as usize).saturating_add(args.stack_size as usize)
                as *mut libc::c_void,
            stack_size: args.stack_size as usize,
            flags,
            arg,
            ptid: args.parent_tid as usize as *mut libc::pid_t,
            tls: args.tls as usize as *mut libc::c_void,
            ctid: args.child_tid as usize as *mut libc::c_void,
        });
        let result = match result {
            Ok(task) => {
                let task_key = task.task_key as PthreadT;
                st().add(Thread::new_with_tid(task_key, task.tid));
                if PTHREAD_CREATE_DEPTH.load(Ordering::Acquire) != 0 {
                    st().pending_pthread_clones.push(task_key);
                }
                st().task(task_key).set_startup_done(true);
                if st().task_provider.starts_waiting() {
                    st().task(task_key).set_waiting(true);
                }
                st().set_event(
                    my_pt(),
                    Event {
                        instr_addr: return_address(),
                        kind: EventKind::ThreadCreate,
                    },
                );
                task.tid
            }
            Err(errno) => -errno,
        };
        psched_gunlock();
        result
    };
    if result < 0 {
        *libc::__errno_location() = -result;
        -1
    } else {
        result
    }
}

// ── psched_pthread_join ───────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_join(
    thread: PthreadT,
    retval: *mut *mut libc::c_void,
) -> libc::c_int {
    ensure_init();
    psched_glock();
    let caller = my_pt();
    st().context_switch(caller);

    if st().threads.contains(&thread) {
        st().t(thread).joiner = Some(caller);
        st().task(caller).set_blocking(true);
        while st().threads.contains(&thread) {
            st().context_switch(caller);
        }
    }

    psched_gunlock();
    st().task_provider.join(thread, retval)
}

// ── psched_pthread_exit ───────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_exit(retval: *mut libc::c_void) -> ! {
    ensure_init();
    task_provider::coro_exit_current(Some(retval), None);
    leave_thread_schedule();
    // Use the raw exit syscall to terminate this thread without going through
    // glibc's pthread_exit, which uses _Unwind_ForcedUnwind and conflicts with
    // Rust's own unwinding infrastructure.
    psched_thread_exit()
}

// ── Thread exit syscalls ──────────────────────────────────────────────────

/// Instrumented libcs call this in place of the `exit` syscall that ends a
/// thread. Under the coro provider every task shares one kernel thread, so
/// that syscall would end the process; the calling coroutine ends instead.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_thread_exit() -> ! {
    task_provider::coro_exit_current(None, None);
    leave_thread_schedule();
    loop {
        seccomp::raw_syscall6(libc::SYS_exit, 0, 0, 0, 0, 0, 0);
    }
}

/// musl's `__unmapself`: unmaps a detached thread's stack and exits without
/// touching the stack again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_unmapself(base: *mut libc::c_void, size: usize) -> ! {
    task_provider::coro_exit_current(None, Some((base as usize, size)));
    leave_thread_schedule();
    psched_raw_unmapself(base, size)
}

/// Hands the schedule on for good from a thread that runs nothing more than
/// the syscalls that end it, and has the tasks of this process that run
/// next wait until the kernel has ended it (see
/// `task_provider::settle_thread_exits`).
unsafe fn leave_thread_schedule() {
    // A thread psched never scheduled, or one that already left, such as
    // through psched_pthread_exit, has nothing to hand on. `info` keeps
    // exited threads, so ask `threads`: exiting twice would wake a second
    // task while the first still runs.
    if !INITED.load(Ordering::SeqCst) {
        return;
    }
    let caller = my_pt();
    psched_glock();
    let registered = st().threads.contains(&caller);
    psched_gunlock();
    if registered {
        task_provider::record_thread_exit();
        do_thread_exit(caller);
    }
}

core::arch::global_asm!(
    ".pushsection .text.psched_raw_unmapself,\"ax\",@progbits",
    ".hidden psched_raw_unmapself",
    ".type psched_raw_unmapself,@function",
    "psched_raw_unmapself:",
    "mov eax, {munmap}",
    "syscall",
    "xor edi, edi",
    "mov eax, {exit}",
    "syscall",
    ".popsection",
    munmap = const libc::SYS_munmap,
    exit = const libc::SYS_exit,
);

unsafe extern "C" {
    fn psched_raw_unmapself(base: *mut libc::c_void, size: usize) -> !;
}

// ── psched_pthread_mutex_lock ─────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_mutex_lock(lock: *mut MutexT) -> libc::c_int {
    ensure_init();
    if let Some(shared) = pshared::Mutex::get(lock) {
        return shared.lock(false, return_address());
    }
    let key = lock as usize;
    psched_glock();
    let caller = my_pt();
    st().set_event(
        caller,
        Event {
            instr_addr: return_address(),
            kind: EventKind::LockAcq {
                lock: lock as *const _,
            },
        },
    );
    let tid = st().info[&caller].tid;
    if !st().will_block(key, tid) {
        st().context_switch(caller);
    }
    st().mutex_lock(key, caller);
    // Inform TSAN that this thread has logically acquired the user mutex.
    // Called while GMTX is still held so the annotation is ordered relative
    // to the paired tsan_release in psched_pthread_mutex_unlock.
    tsan::user_acquire(lock as *mut libc::c_void);
    st().clear_event(caller);
    psched_gunlock();
    0
}

// ── psched_pthread_mutex_trylock ──────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_mutex_trylock(lock: *mut MutexT) -> libc::c_int {
    ensure_init();
    if let Some(shared) = pshared::Mutex::get(lock) {
        return shared.lock(true, return_address());
    }
    let key = lock as usize;
    psched_glock();
    let caller = my_pt();
    st().set_event(
        caller,
        Event {
            instr_addr: return_address(),
            kind: EventKind::LockAcq {
                lock: lock as *const _,
            },
        },
    );
    st().context_switch(caller);
    let tid = st().info[&caller].tid;
    if let Some(m) = st().mutexes.get(&key)
        && m.owner_tid == tid
    {
        if st().is_recursive_mutex(key) {
            st().mutex_lock(key, caller);
            tsan::user_acquire(lock as *mut libc::c_void);
            st().clear_event(caller);
            psched_gunlock();
            return 0;
        }
        st().clear_event(caller);
        psched_gunlock();
        return libc::EBUSY;
    }
    if st().will_block(key, tid) {
        st().clear_event(caller);
        psched_gunlock();
        return libc::EBUSY;
    }
    st().mutex_lock(key, caller);
    tsan::user_acquire(lock as *mut libc::c_void);
    st().clear_event(caller);
    psched_gunlock();
    0
}

// ── psched_pthread_mutex_unlock ───────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_mutex_unlock(lock: *mut MutexT) -> libc::c_int {
    ensure_init();
    if let Some(shared) = pshared::Mutex::get(lock) {
        return shared.unlock(return_address());
    }
    let key = lock as usize;
    psched_glock();
    let caller = my_pt();
    st().set_event(
        caller,
        Event {
            instr_addr: return_address(),
            kind: EventKind::LockRel {
                lock: lock as *const _,
            },
        },
    );
    // Unlock before context_switch so that when context_switch runs choose(),
    // the waiter's is_blocking is already false and it appears eligible.
    // tsan_release is called first so TSAN records the release edge before
    // any subsequent tsan_acquire in the new owner.
    tsan::user_release(lock as *mut libc::c_void);
    let r = st().mutex_unlock(key, caller);
    st().context_switch(caller);
    st().clear_event(caller);
    psched_gunlock();
    r
}

// ── psched_pthread_cond_wait ──────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_cond_wait(
    cond: *mut CondT,
    lock: *mut MutexT,
) -> libc::c_int {
    cond_wait_impl(cond, lock, None)
}

/// Waits on `cond`, which `deadline`, if any, ends with ETIMEDOUT.
pub(crate) unsafe fn cond_wait_impl(
    cond: *mut CondT,
    lock: *mut MutexT,
    deadline: Option<sync::Deadline>,
) -> libc::c_int {
    ensure_init();
    if !sync::valid_deadline(deadline) {
        return libc::EINVAL;
    }
    let shared_lock = pshared::Mutex::get(lock);
    if let Some(shared) = pshared::Cond::get(cond) {
        return shared.wait(shared_lock, lock as usize, deadline, return_address());
    }
    let ckey = cond as usize;
    let lkey = lock as usize;
    psched_glock();
    let caller = my_pt();
    let tid = st().info[&caller].tid;
    if !st().will_block(lkey, tid) {
        st().context_switch(caller);
    }
    let r = match shared_lock {
        Some(shared) => shared.release(st()),
        None => st().mutex_unlock(lkey, caller),
    };
    if r != 0 {
        psched_gunlock();
        return r;
    }
    st().conds
        .entry(ckey)
        .or_insert(SCond {
            waiters: Vec::new(),
        })
        .waiters
        .push(caller);
    let expired = st().block_on(caller, sync::WaitOn::Cond(ckey), deadline);

    match shared_lock {
        Some(shared) => {
            psched_gunlock();
            shared.relock();
        }
        None => {
            st().mutex_lock(lkey, caller);
            psched_gunlock();
        }
    }
    if expired { libc::ETIMEDOUT } else { 0 }
}

// ── psched_pthread_cond_signal ────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_cond_signal(cond: *mut CondT) -> libc::c_int {
    ensure_init();
    if let Some(shared) = pshared::Cond::get(cond) {
        return shared.wake("cond_signal", return_address());
    }
    let key = cond as usize;
    psched_glock();
    let caller = my_pt();
    // Use an immutable borrow scoped to a block to get the waiter count,
    // then release it before calling the scheduler.
    let n = { st().conds.get(&key).map_or(0, |c| c.waiters.len()) };
    if n > 0 {
        let blocking = vec![false; n];
        let idx = st()
            .choose_index(&blocking)
            .expect("psched: non-empty cond waiter list");
        let w = st().conds.get_mut(&key).unwrap().waiters.remove(idx);
        st().task(w).set_blocking(false);
    }
    st().context_switch(caller);
    psched_gunlock();
    0
}

// ── psched_pthread_cond_broadcast ─────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_cond_broadcast(cond: *mut CondT) -> libc::c_int {
    ensure_init();
    if let Some(shared) = pshared::Cond::get(cond) {
        return shared.wake("cond_broadcast", return_address());
    }
    let key = cond as usize;
    psched_glock();
    let caller = my_pt();
    if let Some(c) = st().conds.remove(&key) {
        for w in c.waiters {
            st().task(w).set_blocking(false);
        }
    }
    st().context_switch(caller);
    psched_gunlock();
    0
}

// ── psched_pthread_barrier_init ───────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_barrier_init(
    barrier: *mut BarrierT,
    attr: *const libc::pthread_barrierattr_t,
    count: libc::c_uint,
) -> libc::c_int {
    let result = with_internal_depth(|| libc::pthread_barrier_init(barrier, attr, count));
    if result != 0 {
        return result;
    }

    ensure_init();
    let key = barrier as usize;
    psched_glock();
    let caller = my_pt();
    st().context_switch(caller);
    st().barriers.insert(
        key,
        SBarrier {
            count,
            waiters: Vec::new(),
        },
    );
    psched_gunlock();
    result
}

// ── psched_pthread_barrier_wait ───────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_barrier_wait(barrier: *mut BarrierT) -> libc::c_int {
    ensure_init();
    let key = barrier as usize;
    psched_glock();
    let caller = my_pt();
    st().drain_pending_child();

    // Register as a waiter.
    {
        let b = match st().barriers.get_mut(&key) {
            Some(b) => b,
            None => {
                psched_gunlock();
                return libc::EINVAL;
            }
        };
        if !b.waiters.contains(&caller) {
            b.waiters.push(caller);
        }
        if b.waiters.len() < b.count as usize {
            st().task(caller).set_blocking(true);
        }
    }

    // If we are the Nth thread, release all waiters.
    let mut released = false;
    {
        let b = st().barriers.get_mut(&key).unwrap();
        if b.waiters.len() >= b.count as usize {
            let ws: Vec<PthreadT> = b.waiters.drain(..).collect();
            for w in ws {
                st().task(w).set_blocking(false);
            }
            released = true;
        }
    }

    // If the barrier is not full yet, this caller must remain blocked until
    // the releasing thread marks all waiters runnable.  If this caller released
    // the barrier, yielding gives the waiters a chance to run.
    st().context_switch(caller);
    st().park_if_blocked(caller);
    psched_gunlock();
    if released {
        libc::PTHREAD_BARRIER_SERIAL_THREAD
    } else {
        0
    }
}

// ── psched_sched_yield ────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_sched_yield() -> libc::c_int {
    ensure_init();
    psched_glock();
    let caller = my_pt();
    st().set_event(
        caller,
        Event {
            instr_addr: return_address(),
            kind: EventKind::SchedYield,
        },
    );
    st().context_switch(caller);
    st().clear_event(caller);
    psched_gunlock();
    0
}

// ── psched atomic operations ──────────────────────────────────────────────
//
// Each function is a cooperative scheduling point followed by the atomic
// operation itself.  The scheduling point fires *before* the memory access,
// so the scheduler may hand control to another thread between the yield and
// the actual load/store — exactly the interleaving window we want to explore.
//
// These are called by the _Generic dispatch in psched_atomic.h, which
// overrides atomic_load_explicit / atomic_store_explicit from <stdatomic.h>.
//
// Layout compatibility:
//   *mut AtomicI32  ↔  _Atomic int *            (both 4 bytes, align 4)
//   *mut AtomicU32  ↔  _Atomic unsigned int *    (both 4 bytes, align 4)
// The ptr variants accept void * so _Generic's default: arm can pass any
// pointer-to-atomic-pointer without requiring a cast in the macro.

use std::sync::atomic::AtomicUsize;

/// Internal scheduling point for atomic memory operations.
/// `instr_addr` must be obtained via `return_address()` at the call site of the
/// exported atomic function so that it points into user code, not into psched.
unsafe fn schedule_memop(
    instr_addr: u64,
    mem_addr: *const libc::c_void,
    size: usize,
    access: AccessKind,
) {
    if !instrumented_libc_ready() || is_in_psched() {
        return;
    }
    ensure_init();
    with_libc_wrappers_bypassed(|| {
        psched_glock();
        let caller = my_pt();
        st().set_event(
            caller,
            Event {
                instr_addr,
                kind: EventKind::MemOp {
                    mem_addr,
                    size,
                    access,
                },
            },
        );
        st().context_switch(caller);
        st().clear_event(caller);
        psched_gunlock();
    });
}

/// Generic hook used by the LLVM pass. It creates a scheduling point for an
/// atomic operation while leaving the original LLVM atomic instruction in place.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_instrument_ra(
    instr_addr: *const libc::c_void,
    ptr: *const libc::c_void,
    size: usize,
    access: libc::c_uint,
) {
    let access = match access {
        0 => AccessKind::Read,
        1 => AccessKind::Write,
        _ => AccessKind::ReadWrite,
    };
    schedule_memop(instr_addr as u64, ptr, size, access);
}
/// Generic hook used by the LLVM pass. It creates a scheduling point for an
/// atomic operation while leaving the original LLVM atomic instruction in place.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_instrument(
    ptr: *const libc::c_void,
    size: usize,
    access: libc::c_uint,
) {
    let access = match access {
        0 => AccessKind::Read,
        1 => AccessKind::Write,
        _ => AccessKind::ReadWrite,
    };
    schedule_memop(return_address(), ptr, size, access);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_load_i32(ptr: *const AtomicI32) -> libc::c_int {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::Read);
    (*ptr).load(Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_store_i32(ptr: *mut AtomicI32, val: libc::c_int) {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::Write);
    (*ptr).store(val, Ordering::SeqCst);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_load_u32(ptr: *const AtomicU32) -> libc::c_uint {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::Read);
    (*ptr).load(Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_store_u32(ptr: *mut AtomicU32, val: libc::c_uint) {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::Write);
    (*ptr).store(val, Ordering::SeqCst);
}

/// Load from an atomic pointer variable.
/// `ptr` is a type-erased pointer to any `T * _Atomic` variable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_load_ptr(ptr: *const libc::c_void) -> *mut libc::c_void {
    schedule_memop(
        return_address(),
        ptr,
        std::mem::size_of::<usize>(),
        AccessKind::Read,
    );
    let atomic = &*(ptr as *const AtomicUsize);
    atomic.load(Ordering::SeqCst) as *mut libc::c_void
}

/// Store to an atomic pointer variable.
/// `ptr` is a type-erased pointer to any `T * _Atomic` variable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_store_ptr(ptr: *mut libc::c_void, val: *mut libc::c_void) {
    schedule_memop(
        return_address(),
        ptr,
        std::mem::size_of::<usize>(),
        AccessKind::Write,
    );
    let atomic = &mut *(ptr as *mut AtomicUsize);
    atomic.store(val as usize, Ordering::SeqCst);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_compare_exchange_i32(
    ptr: *mut AtomicI32,
    expected: *mut libc::c_int,
    desired: libc::c_int,
) -> bool {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::ReadWrite);
    match (*ptr).compare_exchange(*expected, desired, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => true,
        Err(current) => {
            *expected = current;
            false
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_compare_exchange_u32(
    ptr: *mut AtomicU32,
    expected: *mut libc::c_uint,
    desired: libc::c_uint,
) -> bool {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::ReadWrite);
    match (*ptr).compare_exchange(*expected, desired, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => true,
        Err(current) => {
            *expected = current;
            false
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_fetch_add_i32(
    ptr: *mut AtomicI32,
    val: libc::c_int,
) -> libc::c_int {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::ReadWrite);
    (*ptr).fetch_add(val, Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_fetch_add_u32(
    ptr: *mut AtomicU32,
    val: libc::c_uint,
) -> libc::c_uint {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::ReadWrite);
    (*ptr).fetch_add(val, Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_fetch_xor_i32(
    ptr: *mut AtomicI32,
    val: libc::c_int,
) -> libc::c_int {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::ReadWrite);
    (*ptr).fetch_xor(val, Ordering::SeqCst)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_atomic_fetch_xor_u32(
    ptr: *mut AtomicU32,
    val: libc::c_uint,
) -> libc::c_uint {
    schedule_memop(return_address(), ptr as *const _, 4, AccessKind::ReadWrite);
    (*ptr).fetch_xor(val, Ordering::SeqCst)
}
