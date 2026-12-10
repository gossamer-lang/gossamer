#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::similar_names)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::same_length_and_capacity)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::cast_ptr_alignment)]
#![allow(clippy::ptr_as_ptr)]
#![allow(static_mut_refs)]
#![allow(clippy::wildcard_imports)]

use std::sync::atomic::{AtomicI64, Ordering};

// ---------------------------------------------------------------
// Mutex<T> primitive
// ---------------------------------------------------------------
//
// Naked synchronisation primitive - no payload, no RAII guard,
// the user follows lock/unlock discipline. A goroutine that finds
// the lock held parks, giving its worker back to the scheduler, and
// is counted among the program's waiters, so a lock nothing will
// release is reported as a deadlock. A thread that is not a
// goroutine waits on a condvar. The pointer is heap-allocated and
// shared by every goroutine that captures it.

pub struct GosMutex {
    gate: LockGate,
    /// Goroutine id of the most recent unlocker. Read by the next
    /// lock acquirer to record a happens-before edge into the race
    /// detector. `-1` means "never been locked".
    last_unlocker: AtomicI64,
    /// Who holds the lock (see [`holder`]), or `-1` when it is unlocked.
    /// Read by `unlock` to refuse a release from another goroutine.
    owner: AtomicI64,
    /// Counts acquisitions, so a guard releases only the hold it took.
    generation: AtomicI64,
    /// Whether [`Self::poison`] holds a cause, read on every acquisition so
    /// a healthy lock costs one load.
    is_poisoned: std::sync::atomic::AtomicBool,
    /// The panic a holder unwound with while releasing the lock. Every later
    /// `lock` panics naming it, since the state the lock guards may be half
    /// written.
    poison: parking_lot::Mutex<Option<String>>,
}

super::rc::managed_handle!(GosMutex);

#[derive(Default)]
struct MutexState {
    locked: bool,
    /// Goroutines parked waiting for the lock, in arrival order.
    parked: std::collections::VecDeque<crate::sched::Gid>,
    /// Threads of a [`ForeignLockHost`] waiting on the condvar.
    foreign_waiting: usize,
    /// Released while a foreign thread waits and not yet retaken: counted by
    /// the host as a pending handoff, so the woken waiter is not read as
    /// asleep before it runs.
    handoff: bool,
}

/// How a tier that runs goroutines on threads of its own (the bytecode
/// tier, and the JIT-compiled bodies it calls) takes part in a lock: who
/// holds it, how its waits are counted toward its deadlock check, and which
/// panic is unwinding through a release.
pub struct ForeignLockHost {
    /// The calling thread's id in the host tier, or `None` for a thread the
    /// host does not run.
    pub thread_id: fn() -> Option<u64>,
    /// Begins a wait for a lock; `false` when nothing left could release
    /// it, which is a deadlock.
    pub enter_wait: fn() -> bool,
    /// Ends the wait `enter_wait` began.
    pub leave_wait: fn(),
    /// A released lock is (`true`) or is no longer (`false`) waiting to be
    /// taken by a woken waiter.
    pub handoff: fn(bool),
    /// The panic unwinding through the calling thread, if any.
    pub unwinding_panic: fn() -> Option<String>,
}

static FOREIGN_LOCK_HOST: std::sync::OnceLock<ForeignLockHost> = std::sync::OnceLock::new();

/// Registers the tier whose threads take locks outside the scheduler. The
/// first registration stands.
pub fn set_foreign_lock_host(host: ForeignLockHost) {
    let _ = FOREIGN_LOCK_HOST.set(host);
}

/// The host and the caller's id in it, when the caller is one of its
/// threads rather than a scheduler goroutine.
fn foreign_caller() -> Option<(&'static ForeignLockHost, u64)> {
    if gossamer_coro::in_goroutine() {
        return None;
    }
    let host = FOREIGN_LOCK_HOST.get()?;
    Some((host, (host.thread_id)()?))
}

/// Why a lock was not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockFailure {
    /// Nothing left could release the lock.
    Deadlock,
    /// A holder panicked while holding it; the text is that panic.
    Poisoned(String),
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mutex_new() -> *mut GosMutex {
    ffi_entry!({
        super::rc::alloc_managed(GosMutex {
            gate: LockGate::default(),
            last_unlocker: AtomicI64::new(-1),
            owner: AtomicI64::new(-1),
            generation: AtomicI64::new(0),
            is_poisoned: std::sync::atomic::AtomicBool::new(false),
            poison: parking_lot::Mutex::new(None),
        })
    })
}

/// The wait a lock's taker goes through: a goroutine parks until the holder
/// lets go, a thread of the foreign tier waits on the condvar its host
/// counts, and `main` waits as it waits on a cohort, so a lock nothing left
/// can release is reported as a deadlock rather than a hang. `sync::Mutex`
/// and the hold `MutexCell` keeps across the program's closures both take
/// one, so neither blocks a scheduler thread while a holder is parked.
#[derive(Default)]
pub(crate) struct LockGate {
    state: parking_lot::Mutex<MutexState>,
    /// Signalled on release for a waiting thread that is not a goroutine.
    released: parking_lot::Condvar,
}

impl LockGate {
    /// Takes the gate, waiting until it is free. `what` names the operation
    /// a deadlock report blames.
    pub(crate) fn acquire(&self, what: &'static str) -> Result<(), LockFailure> {
        if let Some((host, _)) = foreign_caller() {
            return self.acquire_foreign(host);
        }
        if gossamer_coro::in_goroutine() {
            loop {
                let mut state = self.state.lock();
                if !state.locked {
                    state.locked = true;
                    return Ok(());
                }
                let mut guard = Some(state);
                crate::sched_global::park(crate::sched::ParkReason::Sync, |parker| {
                    if let Some(state) = guard.as_mut() {
                        state.parked.push_back(parker.gid);
                    }
                    drop(guard.take());
                });
            }
        }
        let mut state = self.state.lock();
        if !state.locked {
            state.locked = true;
            return Ok(());
        }
        drop(state);
        // `main` waiting on a lock is waiting on the program's goroutines, so
        // it is counted the way a cohort join is: a lock no goroutine left can
        // release is a deadlock rather than a hang.
        let addr = std::ptr::from_ref(self) as usize;
        crate::sched_global::main_waits_on(
            what,
            std::sync::Arc::new(move || {
                // SAFETY: the gate outlives this wait, which `main` ends with
                // `end_main_wait` before `acquire` returns.
                let gate = unsafe { &*(addr as *const LockGate) };
                gate.state.lock().locked
            }),
        );
        let mut state = self.state.lock();
        while state.locked {
            self.released.wait(&mut state);
        }
        state.locked = true;
        // `main` stops waiting before its own hold can be seen, so a deadlock
        // check never reads the lock `main` now holds as the one it waits for.
        crate::sched_global::end_main_wait();
        drop(state);
        Ok(())
    }

    /// [`Self::acquire`] for a thread of the foreign tier: it waits on the
    /// condvar, and the host counts the wait toward its own deadlock check.
    fn acquire_foreign(&self, host: &ForeignLockHost) -> Result<(), LockFailure> {
        let mut state = self.state.lock();
        while state.locked {
            state.foreign_waiting += 1;
            if !(host.enter_wait)() {
                state.foreign_waiting -= 1;
                return Err(LockFailure::Deadlock);
            }
            self.released.wait(&mut state);
            state.foreign_waiting -= 1;
            (host.leave_wait)();
        }
        if state.handoff {
            state.handoff = false;
            (host.handoff)(false);
        }
        state.locked = true;
        Ok(())
    }

    /// Frees the gate and wakes the next waiter.
    pub(crate) fn release(&self) {
        let mut state = self.state.lock();
        state.locked = false;
        let next = state.parked.pop_front();
        if state.foreign_waiting > 0
            && !state.handoff
            && let Some(host) = FOREIGN_LOCK_HOST.get()
        {
            state.handoff = true;
            (host.handoff)(true);
        }
        drop(state);
        if let Some(gid) = next {
            crate::sched_global::unpark(gid);
        }
        self.released.notify_one();
    }

    /// Whether a taker arriving now would have to wait.
    fn is_locked(&self) -> bool {
        self.state.lock().locked
    }
}

/// Takes `m`, waiting until it is free.
fn acquire(m: &GosMutex) -> Result<(), LockFailure> {
    m.gate.acquire("Mutex::lock")
}

/// The panic text a `lock` of a poisoned mutex raises.
pub fn poisoned_message(cause: &str) -> String {
    format!(
        "Mutex poisoned: a goroutine panicked while holding it: {cause}; keep values that \
         change together in a sync::MutexCell, whose update never poisons"
    )
}

/// The panic text an `unlock` of a mutex the caller does not hold raises.
pub const NOT_HELD_MESSAGE: &str = "Mutex::unlock of a lock this goroutine does not hold";

/// Who holds a lock: the calling goroutine's id plus one, or 0 for code
/// running outside any goroutine (`main` before the scheduler runs it). The
/// race detector's id reads 0 for both, so it cannot tell them apart.
fn holder() -> i64 {
    // A foreign thread's id is negative, below the `-1` of an unlocked mutex,
    // so it never equals a goroutine's.
    if let Some((_, id)) = foreign_caller() {
        return -2 - i64::try_from(id).unwrap_or(i64::MAX - 2);
    }
    crate::sched_global::current_gid().map_or(0, |gid| i64::from(gid.as_u32()) + 1)
}

/// Takes `m` for the calling goroutine and answers the acquisition's
/// generation. A poisoned mutex is released again.
pub fn lock(m: &GosMutex) -> Result<i64, LockFailure> {
    acquire(m)?;
    if m.is_poisoned.load(Ordering::Acquire) {
        let cause = m.poison.lock().clone().unwrap_or_default();
        release(m);
        return Err(LockFailure::Poisoned(cause));
    }
    m.owner.store(holder(), Ordering::Release);
    let from = m.last_unlocker.load(Ordering::Acquire);
    if from >= 0 {
        crate::race::record_sync(u32::try_from(from).unwrap_or(0), crate::race::current_gid());
    }
    Ok(m.generation.fetch_add(1, Ordering::AcqRel) + 1)
}

/// [`lock`] for compiled code, where a failure is a panic of the calling
/// goroutine.
fn take(m: &GosMutex) -> i64 {
    match lock(m) {
        Ok(generation) => generation,
        Err(LockFailure::Poisoned(cause)) => {
            crate::c_abi::panic::panic_text(&poisoned_message(&cause))
        }
        Err(LockFailure::Deadlock) => {
            crate::c_abi::panic::panic_text(&deadlock_message("Mutex::lock"))
        }
    }
}

/// The panic text of a lock nothing left can release.
pub fn deadlock_message(op: &str) -> String {
    format!("all goroutines are asleep - deadlock! ({op} can never complete)")
}

/// Whether a `lock` entered now would have to wait.
pub fn would_block(m: &GosMutex) -> bool {
    m.gate.is_locked()
}

/// The generation of the calling goroutine's hold on `m`, if it holds it.
pub fn held_generation(m: &GosMutex) -> Option<i64> {
    (m.owner.load(Ordering::Acquire) == holder()).then(|| m.generation.load(Ordering::Acquire))
}

/// Releases the calling goroutine's hold on `m`; `false`, changing nothing,
/// when it does not hold it.
pub fn unlock(m: &GosMutex) -> bool {
    if m.owner.load(Ordering::Acquire) != holder() {
        return false;
    }
    give_up(m);
    true
}

/// Releases the hold `generation` names when the calling goroutine still
/// has it, and does nothing once that hold has been given up.
pub fn release_generation(m: &GosMutex, generation: i64) {
    if m.owner.load(Ordering::Acquire) == holder()
        && m.generation.load(Ordering::Acquire) == generation
    {
        give_up(m);
    }
}

/// Frees `m` and wakes the next waiter.
fn release(m: &GosMutex) {
    m.gate.release();
}

/// Gives up the calling goroutine's hold on `m`, poisoning it when the
/// release runs because a panic is unwinding.
fn give_up(m: &GosMutex) {
    let me = i64::from(crate::race::current_gid());
    let unwinding = crate::c_abi::panic::unwinding_panic()
        .or_else(|| foreign_caller().and_then(|(host, _)| (host.unwinding_panic)()));
    if let Some(cause) = unwinding {
        *m.poison.lock() = Some(cause);
        m.is_poisoned.store(true, Ordering::Release);
    }
    m.owner.store(-1, Ordering::Release);
    m.last_unlocker.store(me, Ordering::Release);
    release(m);
}

// The lock shims are bare (no `ffi_entry!`): their one fault is a Gossamer
// panic - a poisoned lock, or an unlock of a lock the caller does not hold -
// which unwinds to the goroutine as any panic in its code does.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_lock(m: *mut GosMutex) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    take(unsafe { &*m });
}

#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_unlock(m: *mut GosMutex) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    if !unlock(unsafe { &*m }) {
        crate::c_abi::panic::panic_text(NOT_HELD_MESSAGE);
    }
}

/// `m.lock()` bound by `let`: takes the lock and answers the acquisition's
/// generation, which the guard releases by.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_acquire(m: *mut GosMutex) -> i64 {
    if m.is_null() {
        return 0;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    take(unsafe { &*m })
}

/// A guard's release: frees `m` when the calling goroutine still holds the
/// acquisition `generation` named, and does nothing once that hold has been
/// given up.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_release(m: *mut GosMutex, generation: i64) {
    if m.is_null() {
        return;
    }
    // SAFETY: `m` is a handle from compiled code, checked non-null above and live for the whole call.
    release_generation(unsafe { &*m }, generation);
}
