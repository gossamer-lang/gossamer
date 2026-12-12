//! Runtime support for `std::thread` on the compiled tiers.

#![allow(clippy::missing_safety_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_possible_wrap)]

/// `thread::num_cpus() -> i64` - logical CPU count, at least 1.
/// Mirrors `gossamer_std::thread::num_cpus` so the compiled tiers
/// agree bit-for-bit with the interpreter.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_thread_num_cpus() -> i64 {
    ffi_entry!({ std::thread::available_parallelism().map_or(1, |n| n.get() as i64) })
}

/// The scheduler's counters and the blocking pool's load as one compact JSON
/// object: what `runtime::scheduler_stats_json()` answers on the compiled
/// tiers and from Rust.
#[must_use]
pub fn scheduler_stats_json() -> String {
    let scheduler = crate::sched_global::scheduler();
    let stats = scheduler.stats();
    let blocking = crate::blocking_pool::stats();
    format!(
        "{{\"spawned\":{},\"finished\":{},\"steps\":{},\"yields\":{},\"steals\":{},\"injects\":{},\"parks\":{},\"unparks\":{},\"live_goroutines\":{},\"worker_count\":{},\"worker_count_cap\":{},\"blocking_threads\":{},\"blocking_queued\":{},\"blocking_admission_waiters\":{},\"blocking_oldest_queued_ms\":{}}}",
        stats.spawned,
        stats.finished,
        stats.steps,
        stats.yields,
        stats.steals,
        stats.injects,
        stats.parks,
        stats.unparks,
        scheduler.live_goroutines(),
        scheduler.worker_count(),
        crate::sched::MultiScheduler::worker_count_cap(),
        blocking.threads,
        blocking.queued,
        blocking.admission_waiters,
        blocking.oldest_queued_ms,
    )
}

/// `runtime::scheduler_stats_json() -> String` - low-overhead snapshot
/// of the global goroutine scheduler counters.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_runtime_scheduler_stats_json() -> *mut std::os::raw::c_char {
    ffi_entry!({ crate::c_abi::alloc_cstring(scheduler_stats_json().as_bytes()) })
}

/// `runtime::version() -> String` - the Gossamer release of this runtime.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_runtime_version() -> *mut std::os::raw::c_char {
    crate::c_abi::alloc_cstring(crate::VERSION.as_bytes())
}

/// `runtime::worker_index() -> i64`: the index of the worker thread running
/// the caller.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_runtime_worker_index() -> i64 {
    i64::try_from(crate::sched_global::worker_index()).unwrap_or(0)
}

/// `runtime::max_procs() -> i64`: the most workers that run goroutines at
/// once.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_runtime_max_procs() -> i64 {
    i64::try_from(crate::sched_global::max_procs()).unwrap_or(i64::MAX)
}

/// `runtime::set_max_procs(n) -> i64`: the cap before the call, set to `n`
/// when `n` is at least 1, as Go's `runtime.GOMAXPROCS(n)`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_runtime_set_max_procs(n: i64) -> i64 {
    let prev = match usize::try_from(n) {
        Ok(n) if n >= 1 => crate::sched_global::set_max_procs(n),
        _ => crate::sched_global::max_procs(),
    };
    i64::try_from(prev).unwrap_or(i64::MAX)
}

/// `runtime::is_main_thread() -> bool` - whether the caller runs on the
/// thread the program's `main` runs on.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_runtime_is_main_thread() -> i64 {
    i64::from(crate::sched_global::on_main_thread())
}

/// `runtime::cycle_collection_supported() -> bool` - compiled tiers run the
/// native trial-deletion collector, unlike the Arc-backed bytecode VM.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_runtime_cycle_collection_supported() -> bool {
    true
}
