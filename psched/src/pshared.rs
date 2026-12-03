//! Process-shared mutexes, condition variables, rwlocks, and semaphores.
//!
//! psched's models of these objects keep their state in the calling
//! process, keyed by address, so a task in another process never sees it:
//! two processes could both hold one mutex, and a post or signal could not
//! wake a waiter in another process. Objects initialized process-shared
//! (`PTHREAD_PROCESS_SHARED`, `sem_init` with a nonzero `pshared`, and
//! `sem_open`) are instead passed through to libc: the real object, in the
//! memory the processes share, holds the state. Each operation is a
//! scheduling point and then runs in its non-blocking form (`trylock`,
//! `sem_trywait`). A task that would block waits, not runnable, like a task
//! waiting for a kernel lock (see `locks`): every release wakes all such
//! waiters, and a waiter that still cannot proceed waits again. The
//! kernel-lock deadlock check covers them.
//!
//! psched learns which objects are process-shared from the init functions,
//! through the public attribute getters, and records them per process; a
//! forked child inherits the record. An object no init call registered is
//! statically initialized and so private, unless some process initialized
//! a process-shared object and this one lies in a shared mapping: then it
//! was initialized where psched could not see it, such as in another
//! process after the fork, and psched stops the execution.
//!
//! A process-shared condition variable never touches the real object. Its
//! waiters wait for a counter in psched's shared state to change, which
//! every process-shared signal or broadcast increments, so a signal wakes
//! every waiter: a spurious wakeup POSIX allows.
//!
//! The unsafe operations are confined to a few places: the C entry points,
//! which receive raw pointers; the handle constructors ([`Mutex::get`] and
//! the like), which vouch that a pointer names a live object; and
//! [`with_state`], which holds GMTX around access to psched's state. The
//! operations on a handle are safe.

use crate::event::{Event, EventKind};
use crate::sync::Deadline;
use crate::{
    CondT, MutexAttrT, MutexT, State, ensure_init, my_pt, psched_glock, psched_gunlock, st,
    task_provider, with_internal_depth,
};
use libc::{c_char, c_int, c_uint, c_void, clockid_t};
use std::collections::{BTreeMap as HashMap, BTreeSet as HashSet};
use std::sync::atomic::Ordering;

/// What init calls said about synchronization objects, keyed by address.
#[derive(Default)]
pub(crate) struct Inits {
    /// Objects initialized process-shared.
    shared: HashMap<usize, Kind>,
    /// Objects initialized private, or found in private memory once some
    /// process-shared object exists (see [`is_shared`]).
    private: HashSet<usize>,
    /// Condition variables initialized on a clock other than
    /// CLOCK_REALTIME.
    cond_clocks: HashMap<usize, clockid_t>,
}

impl Inits {
    /// Records the object at `key` as initialized, process-shared or not.
    fn note(&mut self, key: usize, kind: Kind, shared: bool) {
        if shared {
            task_provider::note_process_shared();
            self.shared.insert(key, kind);
            self.private.remove(&key);
        } else {
            self.shared.remove(&key);
            self.private.insert(key);
        }
    }

    /// Forgets the object at `key`, after it is destroyed.
    fn forget(&mut self, key: usize) {
        self.shared.remove(&key);
        self.private.remove(&key);
    }
}

/// The kind of a registered object.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Mutex,
    Cond,
    RwLock,
    Sem,
}

// ── Safe wrappers around psched's state ───────────────────────────────────

/// Runs `f` on psched's state, holding GMTX until it returns. `f` must not
/// take GMTX again.
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    ensure_init();
    // SAFETY: psched is initialized, and GMTX, held until `f` returns,
    // serializes every access to its state.
    unsafe {
        psched_glock();
        let r = f(st());
        psched_gunlock();
        r
    }
}

/// A scheduling point for `kind`.
fn point(kind: EventKind, instr_addr: u64) {
    with_state(|s| {
        let caller = my_pt();
        s.set_event(caller, Event { instr_addr, kind });
        // SAFETY: GMTX is held; a task that parks here gives it up and
        // takes it back before it returns.
        unsafe { s.context_switch(caller) };
        s.clear_event(caller);
    });
}

/// Makes every task waiting on a process-shared object or a kernel lock
/// runnable. `held` shows that the caller holds GMTX.
fn wake_waiters(held: &mut State) {
    let _ = held;
    // SAFETY: GMTX is held.
    unsafe { task_provider::wake_lock_waiters() };
}

/// Blocks the calling task until a release wakes it, `deadline` passes, or
/// a signal interrupts it. Returns whether the deadline passed.
fn wait_for_release(deadline: Option<Deadline>) -> bool {
    // SAFETY: psched is initialized, and the caller does not hold GMTX.
    unsafe { crate::locks::wait_for_release(deadline) }
}

/// After a wait returns: runs the handler of a signal that woke the task,
/// and returns whether the call must fail with EINTR.
fn signal_interrupts(restartable: bool) -> bool {
    // SAFETY: the caller does not hold GMTX.
    unsafe { crate::signals::interrupts(restartable) }
}

/// Runs `attempt`, the non-blocking form of an operation, which returns 0,
/// `busy` while the object is held, or another error, until it no longer
/// returns `busy`. In between, the task waits for a release. Returns
/// ETIMEDOUT once `deadline` passes, and EINTR when `interruptible` and a
/// signal handler ran; otherwise a handler runs and the wait goes on.
fn acquire(
    mut attempt: impl FnMut() -> c_int,
    busy: c_int,
    deadline: Option<Deadline>,
    interruptible: bool,
) -> c_int {
    let mut first = true;
    loop {
        let r = attempt();
        // Taking the object, or starting to wait for it, is progress; a
        // woken waiter that waits again is not.
        if r == 0 || first {
            // SAFETY: only clears a flag in psched's shared state, which
            // one task at a time changes.
            unsafe { task_provider::lock_progress() };
        }
        first = false;
        if r != busy {
            return r;
        }
        // A bad deadline is an error only when the call would block.
        if !crate::sync::valid_deadline(deadline) {
            return libc::EINVAL;
        }
        if wait_for_release(deadline) {
            return libc::ETIMEDOUT;
        }
        if signal_interrupts(!interruptible) && interruptible {
            return libc::EINTR;
        }
    }
}

/// The errno of the libc call that just failed.
fn last_errno() -> c_int {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

// ── The registry ──────────────────────────────────────────────────────────

/// The mapping holding `addr`, from /proc/self/maps: its start, end, and
/// whether it is shared.
pub(crate) fn mapping_of(addr: usize) -> Option<(usize, usize, bool)> {
    let maps = with_internal_depth(|| std::fs::read_to_string("/proc/self/maps")).ok()?;
    maps.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (range, perms) = (fields.next()?, fields.next()?);
        let (lo, hi) = range.split_once('-')?;
        let (lo, hi) = (
            usize::from_str_radix(lo, 16).ok()?,
            usize::from_str_radix(hi, 16).ok()?,
        );
        (lo..hi)
            .contains(&addr)
            .then(|| (lo, hi, perms.as_bytes().get(3) == Some(&b's')))
    })
}

/// Whether the mapping holding `addr` is shared.
pub(crate) fn in_shared_mapping(addr: usize) -> bool {
    mapping_of(addr).is_some_and(|(_, _, shared)| shared)
}

/// Whether the object at `obj` was initialized as a process-shared `kind`.
/// An object no init call registered is private, unless some process
/// initialized a process-shared object and `obj` lies in a shared mapping:
/// then psched cannot tell what it is and ends the execution.
fn is_shared(obj: *const c_void, kind: Kind) -> bool {
    let key = obj as usize;
    with_state(|s| match s.inits.shared.get(&key) {
        Some(&known) => known == kind,
        None => {
            // Before any process-shared object exists, an unknown object can
            // only be a statically initialized private one. The answer is
            // cached only after that, so it cannot go stale.
            if task_provider::process_shared_initialized() && !s.inits.private.contains(&key) {
                if in_shared_mapping(key) {
                    task_provider::fail_execution(&format!(
                        "psched: a synchronization object at {key:#x} in shared memory was \
                         initialized where psched could not see it, such as in another \
                         process after the fork, or was copied there\n"
                    ));
                }
                s.inits.private.insert(key);
            }
            false
        }
    })
}

/// Forgets the object at `obj`, after it is destroyed.
pub(crate) fn forget(obj: *const c_void) {
    with_state(|s| s.inits.forget(obj as usize));
}

/// The clock a condition variable measures its deadlines on, as its init
/// call set it. Statically initialized ones use CLOCK_REALTIME.
pub(crate) fn cond_clock(cond: *const CondT) -> clockid_t {
    with_state(|s| {
        s.inits
            .cond_clocks
            .get(&(cond as usize))
            .copied()
            .unwrap_or(libc::CLOCK_REALTIME)
    })
}

// ── Init functions ────────────────────────────────────────────────────────

unsafe extern "C" {
    fn pthread_mutexattr_getpshared(attr: *const MutexAttrT, pshared: *mut c_int) -> c_int;
    fn pthread_condattr_getpshared(
        attr: *const libc::pthread_condattr_t,
        pshared: *mut c_int,
    ) -> c_int;
    fn pthread_condattr_getclock(
        attr: *const libc::pthread_condattr_t,
        clock: *mut clockid_t,
    ) -> c_int;
    fn pthread_rwlockattr_getpshared(
        attr: *const libc::pthread_rwlockattr_t,
        pshared: *mut c_int,
    ) -> c_int;
}

/// Whether `getpshared` reports a process-shared attribute.
fn attr_shared(getpshared: impl FnOnce(*mut c_int) -> c_int) -> bool {
    let mut pshared = libc::PTHREAD_PROCESS_PRIVATE;
    with_internal_depth(|| getpshared(&mut pshared)) == 0 && pshared == libc::PTHREAD_PROCESS_SHARED
}

/// Registers a mutex initialized with `attr`.
///
/// # Safety
///
/// `attr` is null or points to an initialized mutex attribute object.
pub(crate) unsafe fn note_mutex_init(lock: *mut MutexT, attr: *const MutexAttrT) {
    let shared = !attr.is_null() && attr_shared(|p| pthread_mutexattr_getpshared(attr, p));
    with_state(|s| s.inits.note(lock as usize, Kind::Mutex, shared));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_cond_init(
    cond: *mut CondT,
    attr: *const libc::pthread_condattr_t,
) -> c_int {
    let r = with_internal_depth(|| libc::pthread_cond_init(cond, attr));
    if r != 0 {
        return r;
    }
    let mut clock = libc::CLOCK_REALTIME;
    let shared = !attr.is_null() && {
        with_internal_depth(|| pthread_condattr_getclock(attr, &mut clock));
        attr_shared(|p| pthread_condattr_getpshared(attr, p))
    };
    let key = cond as usize;
    with_state(|s| {
        s.inits.note(key, Kind::Cond, shared);
        s.conds.remove(&key);
        if clock == libc::CLOCK_REALTIME {
            s.inits.cond_clocks.remove(&key);
        } else {
            s.inits.cond_clocks.insert(key, clock);
        }
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_pthread_rwlock_init(
    rwlock: *mut libc::pthread_rwlock_t,
    attr: *const libc::pthread_rwlockattr_t,
) -> c_int {
    let r = with_internal_depth(|| libc::pthread_rwlock_init(rwlock, attr));
    if r != 0 {
        return r;
    }
    let shared = !attr.is_null() && attr_shared(|p| pthread_rwlockattr_getpshared(attr, p));
    let key = rwlock as usize;
    with_state(|s| {
        s.inits.note(key, Kind::RwLock, shared);
        s.rwlocks.remove(&key);
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_sem_init(
    sem: *mut libc::sem_t,
    pshared: c_int,
    value: c_uint,
) -> c_int {
    let r = with_internal_depth(|| libc::sem_init(sem, pshared, value));
    if r == 0 {
        with_state(|s| s.inits.note(sem as usize, Kind::Sem, pshared != 0));
    }
    r
}

/// `sem_open`, whose mode and value arguments are variadic. Every named
/// semaphore is process-shared.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn psched_sem_open(
    name: *const c_char,
    oflag: c_int,
    mode: c_uint,
    value: c_uint,
) -> *mut libc::sem_t {
    let sem = with_internal_depth(|| libc::sem_open(name, oflag, mode, value));
    if sem != libc::SEM_FAILED {
        with_state(|s| s.inits.note(sem as usize, Kind::Sem, true));
    }
    sem
}

// ── Mutexes ───────────────────────────────────────────────────────────────

/// A process-shared mutex, passed through to libc.
#[derive(Clone, Copy)]
pub(crate) struct Mutex(*mut MutexT);

impl Mutex {
    /// The mutex at `lock`, if it was initialized process-shared.
    ///
    /// # Safety
    ///
    /// `lock` points to an initialized mutex that stays valid while the
    /// handle is used.
    pub(crate) unsafe fn get(lock: *mut MutexT) -> Option<Self> {
        is_shared(lock.cast(), Kind::Mutex).then_some(Self(lock))
    }

    fn try_lock(self) -> c_int {
        // SAFETY: `get`'s contract.
        with_internal_depth(|| unsafe { libc::pthread_mutex_trylock(self.0) })
    }

    fn acquired(self) {
        // SAFETY: TSAN annotations only record the address.
        unsafe { crate::tsan::user_acquire(self.0.cast()) };
    }

    /// `pthread_mutex_lock`, or `pthread_mutex_trylock` when `try_only`.
    pub(crate) fn lock(self, try_only: bool, instr_addr: u64) -> c_int {
        point(
            EventKind::LockAcq {
                lock: self.0.cast(),
            },
            instr_addr,
        );
        let r = if try_only {
            self.try_lock()
        } else {
            acquire(|| self.try_lock(), libc::EBUSY, None, false)
        };
        if r == 0 {
            self.acquired();
        }
        r
    }

    /// Unlocks the mutex and wakes its waiters, without a scheduling
    /// point. `held` shows that the caller holds GMTX.
    pub(crate) fn release(self, held: &mut State) -> c_int {
        // SAFETY: TSAN annotations only record the address, and `get`'s
        // contract covers the unlock.
        let r = unsafe {
            crate::tsan::user_release(self.0.cast());
            with_internal_depth(|| libc::pthread_mutex_unlock(self.0))
        };
        if r == 0 {
            wake_waiters(held);
        }
        r
    }

    /// Takes the mutex back after a condition wait, without a scheduling
    /// point of its own, as the model does for private mutexes.
    pub(crate) fn relock(self) {
        acquire(|| self.try_lock(), libc::EBUSY, None, false);
        self.acquired();
    }

    /// `pthread_mutex_unlock`.
    pub(crate) fn unlock(self, instr_addr: u64) -> c_int {
        let r = with_state(|s| self.release(s));
        point(
            EventKind::LockRel {
                lock: self.0.cast(),
            },
            instr_addr,
        );
        r
    }
}

// ── Condition variables ───────────────────────────────────────────────────

/// A process-shared condition variable. psched never touches the real one.
#[derive(Clone, Copy)]
pub(crate) struct Cond(*mut CondT);

impl Cond {
    /// The condition variable at `cond`, if it was initialized
    /// process-shared.
    ///
    /// # Safety
    ///
    /// `cond` points to an initialized condition variable that stays valid
    /// while the handle is used.
    pub(crate) unsafe fn get(cond: *mut CondT) -> Option<Self> {
        is_shared(cond.cast(), Kind::Cond).then_some(Self(cond))
    }

    fn event(self, op: &'static str) -> EventKind {
        EventKind::Sync {
            op,
            obj: self.0.cast(),
        }
    }

    /// Waits with the mutex at `lock_key`: `lock` when it is process-shared,
    /// otherwise the one psched models.
    pub(crate) fn wait(
        self,
        lock: Option<Mutex>,
        lock_key: usize,
        deadline: Option<Deadline>,
        instr_addr: u64,
    ) -> c_int {
        let wakeups = task_provider::cond_generation();
        point(self.event("cond_wait"), instr_addr);
        let (seen, r) = with_state(|s| {
            let seen = wakeups.load(Ordering::SeqCst);
            let r = match lock {
                Some(lock) => lock.release(s),
                // SAFETY: GMTX is held.
                None => unsafe { s.mutex_unlock(lock_key, my_pt()) },
            };
            (seen, r)
        });
        if r != 0 {
            return r;
        }
        let mut expired = false;
        while wakeups.load(Ordering::SeqCst) == seen {
            if wait_for_release(deadline) {
                expired = true;
                break;
            }
            // A handler runs inside the wait, which then goes on.
            signal_interrupts(true);
        }
        match lock {
            Some(lock) => lock.relock(),
            // SAFETY: GMTX is held.
            None => with_state(|s| unsafe { s.mutex_lock(lock_key, my_pt()) }),
        }
        if expired { libc::ETIMEDOUT } else { 0 }
    }

    /// `pthread_cond_signal` and `pthread_cond_broadcast`: both wake every
    /// waiter.
    pub(crate) fn wake(self, op: &'static str, instr_addr: u64) -> c_int {
        with_state(|s| {
            task_provider::cond_generation().fetch_add(1, Ordering::SeqCst);
            wake_waiters(s);
        });
        point(self.event(op), instr_addr);
        0
    }
}

// ── Reader-writer locks ───────────────────────────────────────────────────

/// A process-shared rwlock, passed through to libc.
#[derive(Clone, Copy)]
pub(crate) struct RwLock(*mut libc::pthread_rwlock_t);

impl RwLock {
    /// The rwlock at `rwlock`, if it was initialized process-shared.
    ///
    /// # Safety
    ///
    /// `rwlock` points to an initialized rwlock that stays valid while the
    /// handle is used.
    pub(crate) unsafe fn get(rwlock: *mut libc::pthread_rwlock_t) -> Option<Self> {
        is_shared(rwlock.cast(), Kind::RwLock).then_some(Self(rwlock))
    }

    fn try_lock(self, write: bool) -> c_int {
        // SAFETY: `get`'s contract.
        with_internal_depth(|| unsafe {
            if write {
                libc::pthread_rwlock_trywrlock(self.0)
            } else {
                libc::pthread_rwlock_tryrdlock(self.0)
            }
        })
    }

    /// The rdlock and wrlock functions, with their try and timed forms.
    pub(crate) fn lock(
        self,
        write: bool,
        try_only: bool,
        deadline: Option<Deadline>,
        op: &'static str,
        instr_addr: u64,
    ) -> c_int {
        point(
            EventKind::Sync {
                op,
                obj: self.0.cast(),
            },
            instr_addr,
        );
        if try_only {
            return self.try_lock(write);
        }
        acquire(|| self.try_lock(write), libc::EBUSY, deadline, false)
    }

    /// `pthread_rwlock_unlock`.
    pub(crate) fn unlock(self, instr_addr: u64) -> c_int {
        let r = with_state(|s| {
            // SAFETY: `get`'s contract.
            let r = with_internal_depth(|| unsafe { libc::pthread_rwlock_unlock(self.0) });
            if r == 0 {
                wake_waiters(s);
            }
            r
        });
        point(
            EventKind::Sync {
                op: "rwlock_unlock",
                obj: self.0.cast(),
            },
            instr_addr,
        );
        r
    }
}

// ── Semaphores ────────────────────────────────────────────────────────────

/// A process-shared semaphore, passed through to libc.
#[derive(Clone, Copy)]
pub(crate) struct Sem(*mut libc::sem_t);

impl Sem {
    /// The semaphore at `sem`, if it is process-shared.
    ///
    /// # Safety
    ///
    /// `sem` points to an initialized semaphore that stays valid while the
    /// handle is used.
    pub(crate) unsafe fn get(sem: *mut libc::sem_t) -> Option<Self> {
        is_shared(sem.cast(), Kind::Sem).then_some(Self(sem))
    }

    fn event(self, op: &'static str) -> EventKind {
        EventKind::Sync {
            op,
            obj: self.0.cast(),
        }
    }

    /// `sem_wait` and its timed forms. Returns 0 or the error for errno.
    pub(crate) fn wait(
        self,
        deadline: Option<Deadline>,
        op: &'static str,
        instr_addr: u64,
    ) -> c_int {
        point(self.event(op), instr_addr);
        let try_wait = || {
            // SAFETY: `get`'s contract.
            with_internal_depth(|| match unsafe { libc::sem_trywait(self.0) } {
                0 => 0,
                _ => last_errno(),
            })
        };
        // sem_wait fails with EINTR after a handler, even with SA_RESTART.
        acquire(try_wait, libc::EAGAIN, deadline, true)
    }

    /// `sem_post`, which wakes waiters in every process. Returns 0 or the
    /// error for errno.
    pub(crate) fn post(self, instr_addr: u64) -> c_int {
        let r = with_state(|s| {
            // SAFETY: `get`'s contract.
            let r = with_internal_depth(|| match unsafe { libc::sem_post(self.0) } {
                0 => 0,
                _ => last_errno(),
            });
            if r == 0 {
                wake_waiters(s);
            }
            r
        });
        point(self.event("sem_post"), instr_addr);
        r
    }
}
