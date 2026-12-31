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

use std::os::raw::c_char;
use std::sync::atomic::Ordering;

use super::*;

// ---------------------------------------------------------------
// Signal notifier table - `os::signal::on` / `Notifier::wait`
// ---------------------------------------------------------------

struct SignalNotifier {
    // A target without signal delivery (wasm32) records the number but
    // never reads it back.
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    sig: i32,
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    waiter: std::sync::Arc<SignalWaiter>,
    /// Whether the relay delivers this signal and counts this notifier among
    /// its subscribers.
    #[cfg(unix)]
    relayed: bool,
}

/// Where a notifier's waiters sleep: OS threads on `cv`, goroutines parked
/// with their gids in `parked`. Both are woken under `mu`, the lock a waiter
/// holds while it tests the flag, so a delivery between the test and the
/// sleep still reaches it.
#[derive(Default)]
struct SignalWaiter {
    mu: parking_lot::Mutex<()>,
    cv: parking_lot::Condvar,
    parked: parking_lot::Mutex<Vec<crate::sched::Gid>>,
    /// Set by `stop`: the notifier delivers nothing more.
    stopped: std::sync::atomic::AtomicBool,
}

impl SignalWaiter {
    /// Wakes every waiter to re-check the flag and its cohort.
    fn wake_all(&self) {
        let _g = self.mu.lock();
        self.cv.notify_all();
        for gid in std::mem::take(&mut *self.parked.lock()) {
            crate::sched_global::unpark(gid);
        }
    }
}

/// Wakes the waiters of every notifier, so each re-checks whether the cohort
/// it waits under was cancelled.
pub fn wake_waiters() {
    let waiters: Vec<std::sync::Arc<SignalWaiter>> = signal_registry()
        .notifiers
        .lock()
        .iter()
        .flatten()
        .map(|n| std::sync::Arc::clone(&n.waiter))
        .collect();
    for waiter in waiters {
        waiter.wake_all();
    }
}

struct SignalRegistry {
    notifiers: parking_lot::Mutex<Vec<Option<SignalNotifier>>>,
}

fn signal_registry() -> &'static SignalRegistry {
    static REGISTRY: std::sync::OnceLock<SignalRegistry> = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| SignalRegistry {
        notifiers: parking_lot::Mutex::new(Vec::new()),
    })
}

/// Live notifiers per signal number. A signal with none takes its default
/// disposition again, as it had before the first subscription.
#[cfg(unix)]
static SUBSCRIBERS: [std::sync::atomic::AtomicUsize; 65] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 65];

#[cfg(unix)]
fn subscribers(sig_raw: i32) -> Option<&'static std::sync::atomic::AtomicUsize> {
    SUBSCRIBERS.get(usize::try_from(sig_raw).ok()?)
}

/// Registers, once per signal, the handler action that performs the
/// signal's default disposition while no notifier subscribes to it. The
/// handler signal-hook installs stays in place after the last notifier
/// stops, so without this action the signal would be ignored instead.
#[cfg(unix)]
fn install_default_fallback(sig_raw: i32) {
    static INSTALLED: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<i32>>> =
        std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashSet::new()));
    if !INSTALLED.lock().insert(sig_raw) {
        return;
    }
    let Some(count) = subscribers(sig_raw) else {
        return;
    };
    // SAFETY: the action only loads an atomic and calls
    // `emulate_default_handler`, both async-signal-safe.
    let _ = unsafe {
        signal_hook::low_level::register(sig_raw, move || {
            if count.load(Ordering::Acquire) == 0 {
                let _ = signal_hook::low_level::emulate_default_handler(sig_raw);
            }
        })
    };
}

/// The one relay every subscription shares: a thread blocked in signal-hook
/// that, for each delivered signal, flags and wakes the notifiers subscribed
/// to it. A signal joins the relay's set at its first subscription and stays
/// in it; with no subscriber left, the fallback action takes its default
/// disposition.
#[cfg(unix)]
fn signal_relay() -> Option<&'static signal_hook::iterator::Handle> {
    static RELAY: std::sync::OnceLock<Option<signal_hook::iterator::Handle>> =
        std::sync::OnceLock::new();
    RELAY
        .get_or_init(|| {
            let mut signals =
                signal_hook::iterator::Signals::new(std::iter::empty::<i32>()).ok()?;
            let handle = signals.handle();
            std::thread::Builder::new()
                .name("gos-sig".to_string())
                .spawn(move || {
                    for sig in signals.forever() {
                        deliver(sig);
                    }
                })
                .ok()?;
            Some(handle)
        })
        .as_ref()
}

/// Runtime reactions to a signal, such as an HTTP server's graceful
/// shutdown, run after the program's notifiers are woken.
#[cfg(any(unix, windows))]
static INTERNAL_ACTIONS: parking_lot::Mutex<Vec<InternalAction>> =
    parking_lot::Mutex::new(Vec::new());

/// A signal number and what the runtime does when it arrives.
#[cfg(any(unix, windows))]
type InternalAction = (i32, fn());

/// The runtime's reactions to `sig`.
#[cfg(any(unix, windows))]
fn internal_actions_for(sig: i32) -> Vec<fn()> {
    INTERNAL_ACTIONS
        .lock()
        .iter()
        .filter(|(on, _)| *on == sig)
        .map(|(_, action)| *action)
        .collect()
}

/// Runs `action` on the relay at every delivery of `sig_raw` for the rest of
/// the process, which also keeps the signal from its default disposition.
/// Answers whether the relay delivers it.
#[cfg(unix)]
pub(crate) fn on_signal_internal(sig_raw: i32, action: fn()) -> bool {
    INTERNAL_ACTIONS.lock().push((sig_raw, action));
    subscribe_signal(sig_raw)
}

/// Runs `action` from the console-control handler whenever the event
/// mapped onto `sig_raw` arrives (Ctrl-C onto SIGINT and SIGTERM, Ctrl-Break
/// onto SIGBREAK and SIGTERM), which also keeps the process from ending.
#[cfg(windows)]
pub(crate) fn on_signal_internal(sig_raw: i32, action: fn()) -> bool {
    INTERNAL_ACTIONS.lock().push((sig_raw, action));
    install_console_ctrl_handler();
    true
}

/// Flags and wakes every notifier subscribed to `sig`, then runs the
/// runtime's own reactions to it.
#[cfg(unix)]
fn deliver(sig: i32) {
    let waiters: Vec<std::sync::Arc<SignalWaiter>> = signal_registry()
        .notifiers
        .lock()
        .iter()
        .flatten()
        .filter(|n| n.sig == sig)
        .map(|n| {
            n.flag.store(true, Ordering::Release);
            std::sync::Arc::clone(&n.waiter)
        })
        .collect();
    for waiter in waiters {
        waiter.wake_all();
    }
    for action in internal_actions_for(sig) {
        action();
    }
}

/// Counts one more subscriber to `sig_raw` and adds it to the shared relay.
/// Answers whether the relay delivers it. The count rises first, so a signal
/// arriving while the relay takes it on is not handed its default action.
#[cfg(unix)]
fn subscribe_signal(sig_raw: i32) -> bool {
    static RELAYED: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<i32>>> =
        std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashSet::new()));
    let Some(relay) = signal_relay() else {
        return false;
    };
    let Some(count) = subscribers(sig_raw) else {
        return false;
    };
    count.fetch_add(1, Ordering::AcqRel);
    let mut relayed = RELAYED.lock();
    if !relayed.contains(&sig_raw) {
        if relay.add_signal(sig_raw).is_err() {
            count.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        relayed.insert(sig_raw);
    }
    drop(relayed);
    install_default_fallback(sig_raw);
    true
}

// On Windows there is no POSIX signal delivery; the console
// control handler is the closest equivalent. Ctrl-C raises
// CTRL_C_EVENT and Ctrl-Break raises CTRL_BREAK_EVENT - both are
// mapped onto notifiers subscribed to SIGINT (2), SIGTERM (15),
// or SIGBREAK (21) so graceful-shutdown code is portable. The
// handler is installed once on the first `signal::on` call.
#[cfg(windows)]
fn install_console_ctrl_handler() {
    use std::sync::Once;
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        // SAFETY: `console_ctrl_handler` is a valid `extern "system"`
        // routine and SetConsoleCtrlHandler only stores the pointer.
        unsafe {
            SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
        }
    });
}

// Fired by the OS on a console control event. Wakes every notifier
// whose subscribed signal is the Windows analogue of the event,
// then returns TRUE so the default terminate-the-process behaviour
// is suppressed (graceful shutdown owns the exit).
#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    // SIGINT for Ctrl-C; SIGBREAK + SIGTERM for Ctrl-Break.
    let want: &[i32] = match ctrl_type {
        CTRL_C_EVENT => &[2, 15],
        CTRL_BREAK_EVENT => &[21, 15],
        _ => return 0,
    };
    let mut handled = false;
    {
        let notifiers = signal_registry().notifiers.lock();
        for slot in notifiers.iter() {
            if let Some(n) = slot
                && want.contains(&n.sig)
            {
                n.flag.store(true, Ordering::Release);
                n.waiter.wake_all();
                handled = true;
            }
        }
    }
    // Each reaction runs once per event, though the event maps onto two
    // signals the reaction may watch both of.
    let mut actions: Vec<fn()> = want
        .iter()
        .flat_map(|sig| internal_actions_for(*sig))
        .collect();
    actions.sort_unstable_by_key(|action| *action as usize);
    actions.dedup_by_key(|action| *action as usize);
    for action in actions {
        action();
        handled = true;
    }
    i32::from(handled)
}

/// `signal::on(sig_raw) -> i64` - registers a notifier for the
/// given raw signal number and returns an opaque handle.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_signal_on(sig_raw: i32) -> i64 {
    ffi_entry!({
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiter = std::sync::Arc::new(SignalWaiter::default());
        // On Windows the console-control bridge maps Ctrl-C /
        // Ctrl-Break onto SIGINT / SIGTERM / SIGBREAK notifiers.
        #[cfg(windows)]
        install_console_ctrl_handler();
        let notifier = SignalNotifier {
            sig: sig_raw,
            flag,
            waiter,
            #[cfg(unix)]
            relayed: false,
        };
        // The notifier is listed before its signal reaches the relay, so the
        // first delivery finds it.
        let index = {
            let mut notifiers = signal_registry().notifiers.lock();
            notifiers.push(Some(notifier));
            notifiers.len() - 1
        };
        #[cfg(unix)]
        {
            let relayed = subscribe_signal(sig_raw);
            if let Some(Some(n)) = signal_registry().notifiers.lock().get_mut(index) {
                n.relayed = relayed;
            } else if relayed && let Some(count) = subscribers(sig_raw) {
                // Stopped before the subscription finished: give the count back.
                count.fetch_sub(1, Ordering::AcqRel);
            }
        }
        i64::try_from(index).unwrap_or(-1)
    })
}

/// The flag and waiter of notifier `handle`, if it is one.
fn notifier_parts(
    handle: i64,
) -> Option<(
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<SignalWaiter>,
)> {
    let notifiers = signal_registry().notifiers.lock();
    let n = notifiers.get(usize::try_from(handle).ok()?)?.as_ref()?;
    Some((
        std::sync::Arc::clone(&n.flag),
        std::sync::Arc::clone(&n.waiter),
    ))
}

/// Blocks the calling OS thread until notifier `handle` fires (`true`) or
/// `cancelled` holds (`false`). `cancelled` is re-checked whenever
/// [`wake_waiters`] runs.
pub fn wait_until(handle: i64, cancelled: impl Fn() -> bool) -> bool {
    // wasm32 delivers no signals, so a subscription there is over from the
    // start, and the browser build cannot block a thread to wait.
    if cfg!(target_arch = "wasm32") {
        return false;
    }
    let Some((flag, waiter)) = notifier_parts(handle) else {
        return false;
    };
    let mut g = waiter.mu.lock();
    loop {
        if flag.swap(false, Ordering::AcqRel) {
            return true;
        }
        if cancelled() || waiter.stopped.load(Ordering::Acquire) {
            return false;
        }
        waiter.cv.wait(&mut g);
    }
}

/// Parks the running goroutine until notifier `handle` fires (`true`) or
/// its cohort is cancelled (`false`), leaving its worker free meanwhile.
fn park_until_signal(handle: i64) -> bool {
    let Some((flag, waiter)) = notifier_parts(handle) else {
        return false;
    };
    loop {
        let guard = waiter.mu.lock();
        if flag.swap(false, Ordering::AcqRel) {
            return true;
        }
        if super::cohort::current_is_cancelled() || waiter.stopped.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = Some(guard);
        let mut parked_as = None;
        let mut cohort_wait = 0i64;
        crate::sched_global::park(crate::sched::ParkReason::Other, |parker| {
            parked_as = Some(parker.gid);
            waiter.parked.lock().push(parker.gid);
            cohort_wait = super::cohort::register_waiter(parker.gid);
            drop(guard.take());
        });
        if let Some(gid) = parked_as {
            super::cohort::deregister_waiter(cohort_wait, gid);
            waiter.parked.lock().retain(|parked| *parked != gid);
        }
    }
}

/// `signal::wait(handle) -> bool` - blocks until the registered signal fires
/// (`true`) or the caller's cohort is cancelled (`false`).
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_signal_wait(handle: i64) -> i32 {
    ffi_entry!({
        let fired = if gossamer_coro::in_goroutine() {
            park_until_signal(handle)
        } else {
            wait_until(handle, super::cohort::caller_is_cancelled)
        };
        i32::from(fired)
    })
}

/// `signal::stop(handle)` - the notifier delivers nothing more: its waits
/// answer `false`, and a signal no notifier subscribes to any longer takes
/// its default disposition again.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_signal_stop(handle: i64) {
    ffi_entry!({
        let Some(notifier) = usize::try_from(handle)
            .ok()
            .and_then(|index| signal_registry().notifiers.lock().get_mut(index)?.take())
        else {
            return;
        };
        #[cfg(unix)]
        if notifier.relayed
            && let Some(count) = subscribers(notifier.sig)
        {
            count.fetch_sub(1, Ordering::AcqRel);
        }
        notifier.waiter.stopped.store(true, Ordering::Release);
        notifier.waiter.wake_all();
    });
}

/// `signal::try_wait(handle) -> i32` - returns 1 if the signal
/// fired since the last check, 0 otherwise. Non-blocking.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_signal_try_wait(handle: i64) -> i32 {
    ffi_entry!({
        let notifiers = signal_registry().notifiers.lock();
        let Some(Some(n)) = notifiers.get(handle as usize) else {
            return 0;
        };
        let flag = std::sync::Arc::clone(&n.flag);
        drop(notifiers);
        i32::from(flag.swap(false, Ordering::AcqRel))
    })
}

/// Sorts a flat `[i64; len]` buffer in place using the closure
/// callback at `env`. The env's first word is the closure body
/// address; the body has signature `(env, i64, i64) -> i64`
/// (negative if a < b, positive if a > b, zero if equal),
/// matching `slice::sort_by`'s comparator contract.
///
/// Used by the MIR-side `xs.sort_by(closure)` lowering for fixed-
/// size arrays. The `Vec<T>` case routes through
/// `gos_rt_vec_sort_by_i64` instead. We pass the elements by
/// value (not pointer) because the typechecker today leaves the
/// closure params as plain `i64` rather than `&i64`, so the
/// closure body reads them as direct register values.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_arr_sort_by_i64(p: *mut i64, len: i64, env: *const u8) {
    ffi_entry_passthrough!({
        if p.is_null() || len <= 0 || env.is_null() {
            return;
        }
        let len_usize = len.max(0) as usize;
        // SAFETY: `p` is non-null (checked above) and addresses `len` elements (C-ABI contract).
        let buf = unsafe { std::slice::from_raw_parts_mut(p, len_usize) };
        // Closure body sig: (env, i64, i64) -> i64.
        type CmpFn = unsafe extern "C-unwind" fn(env: *const u8, a: i64, b: i64) -> i64;
        // env[0] holds the body address (cranelift / LLVM both use
        // this layout for Fn(...)-shaped values).
        // SAFETY: `env` is non-null (checked above) and a live closure environment, whose first
        // word is the body address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return;
        }
        super::fn_registry::verify(fn_addr_raw, super::fn_registry::FnKind::SortCmp);
        // SAFETY: the address is a compiled comparator of `CmpFn`'s signature (C-ABI contract),
        // which `fn_registry::verify` has checked.
        let cmp: CmpFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        buf.sort_by(|a, b| {
            // SAFETY: `cmp` is the comparator whose environment `env` is live for the call (C-ABI
            // contract).
            let r = unsafe { cmp(env, *a, *b) };
            r.cmp(&0)
        });
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_arr_sort_i64(p: *mut i64, len: i64) {
    ffi_entry!({
        if p.is_null() || len <= 1 {
            return;
        }
        // SAFETY: `p` is non-null (checked above) and addresses `len` elements (C-ABI contract).
        unsafe { std::slice::from_raw_parts_mut(p, len as usize) }.sort_unstable();
    });
}

/// Sorts a flat fixed-size float array in place, in the total order
/// `f64::total_cmp` defines, which is how every tier orders floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_arr_sort_f64(p: *mut i64, len: i64) {
    ffi_entry!({
        if p.is_null() || len <= 1 {
            return;
        }
        // SAFETY: `p` is non-null (checked above) and addresses `len` elements (C-ABI contract).
        sort_float_words(unsafe { std::slice::from_raw_parts_mut(p, len as usize) });
    });
}

/// Orders float slot words by the values they hold. An `f32` sits in its
/// slot at double width, where it keeps its own order.
fn sort_float_words(words: &mut [i64]) {
    words.sort_unstable_by(|a, b| {
        crate::c_abi::sort::float_order(f64::from_bits(*a as u64), f64::from_bits(*b as u64))
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_arr_sort_str(p: *mut usize, len: i64) {
    ffi_entry!({
        if p.is_null() || len <= 1 {
            return;
        }
        // SAFETY: `p` is non-null (checked above) and addresses `len` elements (C-ABI contract).
        let slots = unsafe { std::slice::from_raw_parts_mut(p, len as usize) };
        slots.sort_by(|&a, &b| {
            // SAFETY: each slot of a `String` array holds a live string body (C-ABI contract).
            let a = unsafe { crate::c_abi::gos_str_arg_bytes(a as *const c_char) };
            // SAFETY: each slot of a `String` array holds a live string body (C-ABI contract).
            let b = unsafe { crate::c_abi::gos_str_arg_bytes(b as *const c_char) };
            a.cmp(b)
        });
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_arr_reverse(p: *mut u8, len: i64, elem_bytes: i64) {
    ffi_entry!({
        if p.is_null() || len <= 1 || elem_bytes <= 0 {
            return;
        }
        let width = elem_bytes as usize;
        for i in 0..(len as usize / 2) {
            // SAFETY: `p` is non-null (checked above) and addresses `len` elements of `width`
            // bytes, and `i` and `len - 1 - i` are distinct indices below `len`.
            unsafe {
                std::ptr::swap_nonoverlapping(
                    p.add(i * width),
                    p.add((len as usize - 1 - i) * width),
                    width,
                );
            }
        }
    });
}

/// Sorts a word-element `Vec` (heap `GosVec`) in place using the closure
/// callback at `env`. Mirrors [`gos_rt_arr_sort_by_i64`] for the
/// growable-vec receiver shape. Elements move through the header's own
/// `elem_bytes`, so a byte-strided `bool` or `u8` sequence sorts within its
/// own storage.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_sort_by_i64(v: *mut GosVec, env: *const u8) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: `v`, `env` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `sortable_elems` accepts.
        let Some(mut elems) = (unsafe { sortable_elems(v, env) }) else {
            return;
        };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `sort_cmp_addr` accepts.
        let Some(cmp_addr) = (unsafe { sort_cmp_addr(env) }) else {
            return;
        };
        // SAFETY: the address is the closure body the sort lowering stored,
        // whose comparator shape `fn_registry::verify` has just confirmed.
        let cmp: WordCmpFn = unsafe { std::mem::transmute(cmp_addr) };
        // SAFETY: `cmp` is the comparator whose environment `env` is live for the call (C-ABI
        // contract).
        elems.sort_by(|a, b| unsafe { cmp(env, *a, *b) }.cmp(&0));
        // SAFETY: `v` is non-null (`sortable_elems` answered `Some`) and live for the call, and
        // `elems` holds its own elements.
        unsafe { store_elems(v, &elems) };
    });
}

/// Sorts an `f64`-element `Vec` in place. The comparator takes its two
/// elements in SSE registers, which an integer-shaped signature never fills.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_sort_by_f64(v: *mut GosVec, env: *const u8) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: `v`, `env` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `sortable_elems` accepts.
        let Some(mut elems) = (unsafe { sortable_elems(v, env) }) else {
            return;
        };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `sort_cmp_addr` accepts.
        let Some(cmp_addr) = (unsafe { sort_cmp_addr(env) }) else {
            return;
        };
        // SAFETY: as in `gos_rt_vec_sort_by_i64`, for the float comparator.
        let cmp: FloatCmpFn = unsafe { std::mem::transmute(cmp_addr) };
        elems.sort_by(|a, b| {
            let (a, b) = (f64::from_bits(*a as u64), f64::from_bits(*b as u64));
            // SAFETY: `cmp` is the comparator whose environment `env` is live for the call (C-ABI
            // contract).
            unsafe { cmp(env, a, b) }.cmp(&0)
        });
        // SAFETY: `v` is non-null (`sortable_elems` answered `Some`) and live for the call, and
        // `elems` holds its own elements.
        unsafe { store_elems(v, &elems) };
    });
}

/// [`gos_rt_vec_sort_by_i64`] for a comparator that does not read `v`, so the
/// sort can work in `v`'s buffer instead of a copy. Packed vectors fall back
/// to [`gos_rt_vec_sort_by_i64`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_sort_by_i64_in_place(v: *mut GosVec, env: *const u8) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        let Some(words) = (unsafe { word_slice_for_sort(v, env) }) else {
            // SAFETY: forwarded from this shim's caller.
            unsafe { gos_rt_vec_sort_by_i64(v, env) };
            return;
        };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `sort_cmp_addr` accepts.
        let Some(cmp_addr) = (unsafe { sort_cmp_addr(env) }) else {
            return;
        };
        // SAFETY: as in `gos_rt_vec_sort_by_i64`.
        let cmp: WordCmpFn = unsafe { std::mem::transmute(cmp_addr) };
        // SAFETY: `cmp` is the comparator whose environment `env` is live for the call (C-ABI
        // contract).
        words.sort_by(|a, b| unsafe { cmp(env, *a, *b) }.cmp(&0));
    });
}

/// [`gos_rt_vec_sort_by_f64`] for a comparator that does not read `v`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_sort_by_f64_in_place(v: *mut GosVec, env: *const u8) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        let Some(words) = (unsafe { word_slice_for_sort(v, env) }) else {
            // SAFETY: forwarded from this shim's caller.
            unsafe { gos_rt_vec_sort_by_f64(v, env) };
            return;
        };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `sort_cmp_addr` accepts.
        let Some(cmp_addr) = (unsafe { sort_cmp_addr(env) }) else {
            return;
        };
        // SAFETY: as in `gos_rt_vec_sort_by_f64`.
        let cmp: FloatCmpFn = unsafe { std::mem::transmute(cmp_addr) };
        words.sort_by(|a, b| {
            let (a, b) = (f64::from_bits(*a as u64), f64::from_bits(*b as u64));
            // SAFETY: `cmp` is the comparator whose environment `env` is live for the call (C-ABI
            // contract).
            unsafe { cmp(env, a, b) }.cmp(&0)
        });
    });
}

/// `v`'s elements as a mutable word slice, after unsharing its buffer.
/// `None` when `v` is empty, packed, or has no comparator.
///
/// # Safety
/// `v` is null or a live vec this call may write, and nothing else reads its
/// buffer while the slice is in use.
unsafe fn word_slice_for_sort<'a>(v: *mut GosVec, env: *const u8) -> Option<&'a mut [i64]> {
    if v.is_null() || env.is_null() {
        return None;
    }
    // SAFETY: `v` is live and non-null (contract, checked above).
    let (len, elem_bytes) = unsafe { ((*v).len, (*v).elem_bytes) };
    if elem_bytes != 8 || len <= 0 {
        return None;
    }
    // SAFETY: `v` is live, and unsharing gives it a buffer no other vec uses.
    unsafe { crate::c_abi::vec::vec_unshare(v) };
    // SAFETY: `v` is live; unsharing keeps its length and stride.
    let ptr = unsafe { (*v).ptr.as_ptr() }.cast::<i64>();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the buffer is unshared (above) and holds `len` words, which nothing
    // else reads during the sort (contract).
    Some(unsafe { std::slice::from_raw_parts_mut(ptr, len as usize) })
}

/// Sorts a fixed `f64` array in place, the array counterpart of
/// [`gos_rt_vec_sort_by_f64`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_arr_sort_by_f64(p: *mut f64, len: i64, env: *const u8) {
    ffi_entry_passthrough!({
        if p.is_null() || len <= 0 {
            return;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `sort_cmp_addr` accepts.
        let Some(cmp_addr) = (unsafe { sort_cmp_addr(env) }) else {
            return;
        };
        // SAFETY: `p` is non-null (checked above) and addresses `len` elements (C-ABI contract).
        let buf = unsafe { std::slice::from_raw_parts_mut(p, len as usize) };
        // SAFETY: as in `gos_rt_vec_sort_by_f64`.
        let cmp: FloatCmpFn = unsafe { std::mem::transmute(cmp_addr) };
        // SAFETY: `cmp` is the comparator whose environment `env` is live for the call (C-ABI
        // contract).
        buf.sort_by(|a, b| unsafe { cmp(env, *a, *b) }.cmp(&0));
    });
}

type WordCmpFn = unsafe extern "C-unwind" fn(env: *const u8, a: i64, b: i64) -> i64;
type FloatCmpFn = unsafe extern "C-unwind" fn(env: *const u8, a: f64, b: f64) -> i64;

/// The comparator body address stored at `env[0]`, or `None` when there is
/// no callable to run.
unsafe fn sort_cmp_addr(env: *const u8) -> Option<*const ()> {
    if env.is_null() {
        return None;
    }
    // SAFETY: `env` is a live closure blob whose first word is the callable
    // address (the layout Cranelift and LLVM both build).
    let raw = unsafe { (env as *const usize).read() };
    if raw == 0 {
        return None;
    }
    super::fn_registry::verify(raw, super::fn_registry::FnKind::SortCmp);
    Some(std::ptr::with_exposed_provenance(raw))
}

/// Every element of `v` as a slot word, or `None` when there is nothing to
/// sort.
unsafe fn sortable_elems(v: *const GosVec, env: *const u8) -> Option<Vec<i64>> {
    if env.is_null() {
        return None;
    }
    // SAFETY: this `unsafe fn`'s caller passes `v` null or a live `Vec`.
    let vec = unsafe { crate::c_abi::vec::VecView::of(v) }?;
    (vec.len() > 0).then(|| vec.words().collect())
}

/// Writes `elems` back over `v`'s storage at the header's own stride.
unsafe fn store_elems(v: *mut GosVec, elems: &[i64]) {
    // SAFETY: caller supplies a live header whose length `elems` came from.
    let vec = unsafe { &mut *v };
    for (i, &value) in elems.iter().enumerate() {
        // SAFETY: `elems` came from this vec, so `i` is below its length.
        unsafe { crate::c_abi::vec::vec_elem_store_i64(vec, i as i64, value) };
    }
}

/// Sorts a float-element `Vec` in place, in the total order
/// `f64::total_cmp` defines.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_sort_f64(v: *mut GosVec) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if vec.len <= 1 || vec.ptr.is_null() {
            return;
        }
        let len = vec.len as usize;
        if vec.elem_bytes != 8 {
            // Packed `f32`s sort as the words they read as and go back at
            // their own width.
            // SAFETY: `v` is a live vec (checked non-null above).
            let Some(view) = (unsafe { crate::c_abi::vec::VecView::of(v) }) else {
                return;
            };
            let mut words: Vec<i64> = view.words().collect();
            sort_float_words(&mut words);
            // SAFETY: `words` came from this vec.
            unsafe { store_elems(v, &words) };
            return;
        }
        // SAFETY: the vec's buffer is non-null (checked above) and holds `len` initialized word
        // slots.
        sort_float_words(unsafe { std::slice::from_raw_parts_mut(vec.ptr.cast::<i64>(), len) });
    });
}

/// Sorts a `Vec<i64>` (heap `GosVec`) in ascending order in place.
/// Used by `xs.sort()` on integer vecs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_sort_i64(v: *mut GosVec) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if vec.len <= 0 || vec.ptr.is_null() {
            return;
        }
        let len_usize = vec.len.max(0) as usize;
        // A narrow element is sorted at its own width and signedness: reading
        // packed slots as `i64` would order several elements at a time and
        // write the combined words back over the buffer.
        let signed = vec.elem_kind == crate::c_abi::vec::vec_elem_kind::SIGNED;
        let data = vec.ptr.as_ptr();
        // SAFETY: the vec's buffer is non-null (checked above) and holds `len_usize` initialized
        // elements of `elem_bytes` each, aligned to that width as every vec buffer is.
        unsafe {
            match (vec.elem_bytes, signed) {
                (1, false) => sort_slots::<u8>(data, len_usize),
                (1, true) => sort_slots::<i8>(data, len_usize),
                (2, false) => sort_slots::<u16>(data, len_usize),
                (2, true) => sort_slots::<i16>(data, len_usize),
                (4, false) => sort_slots::<u32>(data, len_usize),
                (4, true) => sort_slots::<i32>(data, len_usize),
                _ => sort_slots::<i64>(data, len_usize),
            }
        }
    });
}

/// Sorts the `len` elements of type `T` at `data` ascending, in place.
///
/// # Safety
/// `data` addresses `len` initialized, `T`-aligned elements nothing else
/// reads or writes during the call.
unsafe fn sort_slots<T: Ord>(data: *mut u8, len: usize) {
    // SAFETY: this `unsafe fn`'s caller makes `data` `len` aligned, initialized `T`s.
    unsafe { std::slice::from_raw_parts_mut(data.cast::<T>(), len) }.sort_unstable();
}

/// Sorts a `Vec<String>` (heap `GosVec` whose 8-byte slots hold
/// `*const c_char` element pointers) lexicographically in place by
/// UTF-8 byte order, matching the VM's `xs.sort()`. `xs.sort()` on a
/// string vec routes here instead of the i64 sort, which would order
/// the elements by pointer address rather than by value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_sort_str(v: *mut GosVec) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if vec.len <= 1 || vec.ptr.is_null() {
            return;
        }
        let len_usize = vec.len.max(0) as usize;
        // SAFETY: the vec's buffer is non-null (checked above) and holds `len_usize` initialized
        // word slots.
        let slots = unsafe { std::slice::from_raw_parts_mut(vec.ptr.cast::<usize>(), len_usize) };
        slots.sort_by(|&a, &b| {
            // SAFETY: each slot of a `Vec<String>` holds a live string body (C-ABI contract).
            let sa = unsafe { crate::c_abi::gos_str_arg_bytes(a as *const c_char) };
            // SAFETY: each slot of a `Vec<String>` holds a live string body (C-ABI contract).
            let sb = unsafe { crate::c_abi::gos_str_arg_bytes(b as *const c_char) };
            sa.cmp(sb)
        });
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_reverse(v: *mut GosVec) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if vec.ptr.is_null() || vec.len <= 1 || vec.elem_bytes == 0 {
            return;
        }
        // SAFETY: the vec's buffer is non-null (checked above) and holds `len` elements of
        // `elem_bytes` each.
        unsafe {
            gos_rt_arr_reverse(vec.ptr.as_ptr(), vec.len, i64::from(vec.elem_bytes));
        }
    });
}

/// Sorts a flat `[T; len]` buffer of `elem_bytes`-wide elements in
/// place using the closure callback at `env`. The closure body sig
/// is `(env, *const T, *const T) -> i64` - multi-slot aggregates
/// (Tuple / struct) are passed as pointers because the cranelift /
/// LLVM ABI already routes by-value aggregates that way. Used by
/// `xs.sort_by(closure)` for fixed-size arrays whose element type
/// is not single-slot scalar.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_arr_sort_by_aggr(
    p: *mut u8,
    len: i64,
    elem_bytes: i64,
    env: *const u8,
) {
    ffi_entry_passthrough!({
        if p.is_null() || len <= 0 || elem_bytes <= 0 || env.is_null() {
            return;
        }
        let len_usize = len.max(0) as usize;
        let stride = elem_bytes.max(0) as usize;
        type CmpFn = unsafe extern "C-unwind" fn(env: *const u8, a: *const u8, b: *const u8) -> i64;
        // SAFETY: `env` is non-null (checked above) and a live closure environment, whose first
        // word is the body address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return;
        }
        super::fn_registry::verify(fn_addr_raw, super::fn_registry::FnKind::SortCmpAggr);
        // SAFETY: the address is a compiled comparator of `CmpFn`'s signature (C-ABI contract),
        // which `fn_registry::verify` has checked.
        let cmp: CmpFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        // Indirect sort: rank the indices, then permute the buffer.
        // Sorting indices keeps the comparator pointer-stable across
        // swaps and avoids `unsafe` slice juggling for variable
        // strides that `slice::sort_by` doesn't support natively.
        let mut indices: Vec<usize> = (0..len_usize).collect();
        indices.sort_by(|&ai, &bi| {
            // SAFETY: `ai` is an index below `len`, and `p` addresses `len` elements of `stride`
            // bytes (C-ABI contract).
            let pa = unsafe { p.add(ai * stride) };
            // SAFETY: `bi` is an index below `len`, and `p` addresses `len` elements of `stride`
            // bytes (C-ABI contract).
            let pb = unsafe { p.add(bi * stride) };
            // SAFETY: `cmp` is the comparator whose environment `env` is live for the call, and
            // `pa` and `pb` address elements of the array.
            let r = unsafe { cmp(env, pa, pb) };
            r.cmp(&0)
        });
        // Permute via a temp buffer rather than in-place cycle
        // following - simpler, still O(n * stride) bytes and one
        // memcpy per element on the way back. Cycle-following would
        // halve peak memory but adds index bookkeeping that doesn't
        // earn its complexity at the sizes the comparator surface
        // sees in practice.
        let total = len_usize.checked_mul(stride).unwrap_or(0);
        let mut tmp: Vec<u8> = vec![0u8; total];
        for (new_idx, &old_idx) in indices.iter().enumerate() {
            // SAFETY: `old_idx` and `new_idx` are indices below `len`, so both windows lie inside
            // `p`'s `total` bytes and `tmp`'s.
            unsafe {
                let src = p.add(old_idx * stride);
                let dst = tmp.as_mut_ptr().add(new_idx * stride);
                std::ptr::copy_nonoverlapping(src, dst, stride);
            }
        }
        // SAFETY: `tmp` and `p` each hold `total` bytes, and `tmp` is this function's own buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(tmp.as_ptr(), p, total);
        }
    });
}

/// Sorts a `Vec<T>` (heap `GosVec`) of multi-slot aggregate
/// elements in place. Stride comes from `vec.elem_bytes`, so the
/// MIR side doesn't have to thread it through separately.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_sort_by_aggr(v: *mut GosVec, env: *const u8) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() || env.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if vec.len <= 0 || vec.ptr.is_null() {
            return;
        }
        // SAFETY: the vec's buffer is non-null (checked above) and holds `len` elements of
        // `elem_bytes` each, and `env` is this shim's live closure environment (C-ABI contract).
        unsafe {
            gos_rt_arr_sort_by_aggr(vec.ptr.as_ptr(), vec.len, i64::from(vec.elem_bytes), env);
        }
    });
}

/// Handle table for the ABI 0.4 compiled-tier callback
/// dispatcher Each registration produces a `u64`
/// handle that compiled code can pass across an FFI boundary and
/// later invoke via [`gos_rt_callback_invoke`]. The table is
/// process-global; lookups acquire the mutex briefly to clone the
/// callback reference, then drop the lock before invocation so
/// the callback can register / unregister sibling handles
/// without deadlocking.
#[repr(C)]
struct CallbackEntry {
    /// Caller-supplied context pointer passed unchanged on every
    /// invocation. Typically a pointer to a heap-allocated
    /// closure environment owned by the binding crate.
    ctx: SyncRawPtr<u8>,
    /// C-ABI entry point - receives `(ctx, args, args_len,
    /// result_out)` and returns a status code (0 = ok, non-zero
    /// = caller-defined error).
    invoke: unsafe extern "C" fn(*const u8, *const u8, u32, *mut u8) -> i32,
    state: parking_lot::Mutex<CallbackState>,
    idle: parking_lot::Condvar,
}

#[derive(Default)]
struct CallbackState {
    closing: bool,
    /// Who is running the callback, once per call in progress.
    callers: Vec<CallbackCaller>,
}

/// What a callback was called from. A goroutine may finish the call on another
/// thread than it started on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallbackCaller {
    Goroutine(u32),
    /// A thread outside any goroutine, by the address of one of its
    /// thread-locals.
    Thread(usize),
}

impl CallbackCaller {
    fn current() -> Self {
        thread_local! {
            static MARK: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
        }
        crate::sched_global::current_gid().map_or_else(
            || Self::Thread(MARK.with(|mark| std::ptr::from_ref(mark).addr())),
            |gid| Self::Goroutine(gid.as_u32()),
        )
    }
}

static CALLBACK_TABLE: std::sync::OnceLock<
    parking_lot::Mutex<std::collections::HashMap<u64, std::sync::Arc<CallbackEntry>>>,
> = std::sync::OnceLock::new();
static NEXT_CALLBACK_HANDLE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn callback_table()
-> &'static parking_lot::Mutex<std::collections::HashMap<u64, std::sync::Arc<CallbackEntry>>> {
    CALLBACK_TABLE.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
}

/// Registers a callback in the process-global handle table.
/// Returns the assigned handle (non-zero on success; 0 reserved
/// for "no callback"). The caller is responsible for
/// [`gos_rt_callback_unregister`]ing when the closure's lifetime
/// ends - `BindingCallback`'s `Drop` impl handles this for
/// bindings that use the ABI 0.4 surface.
#[allow(unsafe_code, reason = "no_mangle FFI entry; raw fn pointer + ctx")]
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_callback_register(
    ctx: *const u8,
    invoke: unsafe extern "C" fn(*const u8, *const u8, u32, *mut u8) -> i32,
) -> u64 {
    ffi_entry!({
        let handle = NEXT_CALLBACK_HANDLE.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        callback_table().lock().insert(
            handle,
            std::sync::Arc::new(CallbackEntry {
                ctx: SyncRawPtr::new(ctx.cast_mut()),
                invoke,
                state: parking_lot::Mutex::new(CallbackState::default()),
                idle: parking_lot::Condvar::new(),
            }),
        );
        handle
    })
}

/// Removes a callback from the handle table. Idempotent on
/// unknown handles. After this call returns, no invocation that began before
/// removal is still executing, so the binding may release its context safely.
/// A callback may unregister itself to prevent future calls, but must defer
/// freeing its own context until the invocation returns.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_callback_unregister(handle: u64) {
    ffi_entry!({
        if handle == 0 {
            return;
        }
        let Some(entry) = callback_table().lock().remove(&handle) else {
            return;
        };
        let mut state = entry.state.lock();
        state.closing = true;
        // A callback may unregister itself to prevent future calls. Waiting for
        // that call to end would never finish, so it only closes the handle, and
        // the binding frees `ctx` after the callback returns.
        if state.callers.contains(&CallbackCaller::current()) {
            return;
        }
        while !state.callers.is_empty() {
            entry.idle.wait(&mut state);
        }
    });
}

/// Invokes the callback registered under `handle`. Returns the
/// status code from the callback (0 = ok, non-zero = error), or
/// `-1` when the handle is unknown.
///
/// The handle table mutex is released before the callback runs,
/// so the callback can register / unregister sibling handles
/// without deadlocking. `result_out` is zero-filled before
/// invocation so a callback that returns an error sentinel
/// (without touching the slot) leaves the caller observing zero
/// bytes instead of garbage.
#[allow(unsafe_code, reason = "no_mangle FFI entry; invokes raw fn pointer")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_callback_invoke(
    handle: u64,
    args: *const u8,
    args_len: u32,
    result_out: *mut u8,
) -> i32 {
    ffi_entry!({
        if handle == 0 {
            return -1;
        }
        // Best-effort zero of the first 16 bytes of result_out so an
        // error-path return doesn't leave stack garbage observable.
        if !result_out.is_null() {
            // SAFETY: caller declares result_out as a write-only
            // slot per the ABI. 16 bytes is the documented minimum.
            unsafe { std::ptr::write_bytes(result_out, 0, 16) };
        }
        // Clone the Arc so table removal can happen without holding its mutex
        // during user code. Mark the invocation in-flight before releasing the
        // entry state lock; unregister waits for that count to reach zero
        // before it lets a binding free `ctx`.
        let entry = {
            let table = callback_table().lock();
            table.get(&handle).cloned()
        };
        let Some(entry) = entry else { return -1 };
        let caller = CallbackCaller::current();
        {
            let mut state = entry.state.lock();
            if state.closing {
                return -1;
            }
            state.callers.push(caller);
        }
        // SAFETY: `invoke` was registered with `ctx`, and `args` / `result_out` are this shim's
        // arguments for it (C-ABI contract).
        let result =
            unsafe { (entry.invoke)(entry.ctx.as_const_ptr(), args, args_len, result_out) };
        let mut state = entry.state.lock();
        if let Some(at) = state.callers.iter().position(|other| *other == caller) {
            state.callers.swap_remove(at);
        }
        if state.callers.is_empty() {
            entry.idle.notify_all();
        }
        result
    })
}

/// A heap-allocated iterator over a `GosVec`. Created by
/// `gos_rt_arr_iter`; advanced one element at a time by
/// `gos_rt_arr_iter_next`.
#[repr(C)]
pub struct GosArrIter {
    /// Pointer to the vec being iterated. The caller must keep the
    /// vec alive for the iterator's lifetime.
    pub vec: SyncRawPtr<GosVec>,
    /// Next element index to yield.
    pub idx: i64,
}

/// Creates an iterator over `vec`, starting at index 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_arr_iter(vec: *mut GosVec) -> *mut GosArrIter {
    ffi_entry!({
        Box::into_raw(Box::new(GosArrIter {
            vec: SyncRawPtr::new(vec),
            idx: 0,
        }))
    })
}

/// Advances the iterator by one and returns `GosResult { disc=0,
/// payload=element }` (Some) or `GosResult { disc=1, payload=0 }`
/// (None) when exhausted. Reads 8-byte-wide element slots only;
/// callers with other element widths must use a lower-level helper.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_arr_iter_next(iter: *mut GosArrIter) -> i128 {
    ffi_entry!({
        if iter.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `iter` is a handle from compiled code, checked non-null above and live for the whole call.
        let iter_ref = unsafe { &mut *iter };
        if iter_ref.vec.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: a non-null iterator vec is the live vector the iterator was built over (C-ABI
        // contract).
        let vec_ref = unsafe { &*iter_ref.vec.as_ptr() };
        if iter_ref.idx >= vec_ref.len {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `iter_ref.vec` is non-null (checked above) and live.
        let value = unsafe { gos_rt_vec_get_i64(iter_ref.vec.as_ptr(), iter_ref.idx) };
        iter_ref.idx += 1;
        gos_rt_result_new(0, value)
    })
}

/// Frees a `GosArrIter` allocated by [`gos_rt_arr_iter`]. Does NOT
/// free the underlying vec - the vec is owned by the original local.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_arr_iter_free(iter: *mut GosArrIter) {
    ffi_entry!({
        if iter.is_null() {
            return;
        }
        // SAFETY: `iter` is non-null (checked above), and a non-null iterator handle is the `Box`
        // `gos_rt_arr_iter` allocated, which this call consumes.
        drop(unsafe { Box::from_raw(iter) });
    });
}

/// Reads an `i64`-shaped element from a `Vec` (or any
/// 8-byte-elem `GosVec`) by index. Invalid scalar indexing is a
/// bounds panic, matching fixed-array and aggregate Vec indexing on
/// every execution tier. Use an explicit `get`-style API where a
/// non-panicking probe is intended.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_get_i64(v: *const GosVec, idx: i64) -> i64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            crate::c_abi::panic::panic_oob_text("vec index", idx, 0);
        }
        // SAFETY: `v` is non-null (the null case panics above) and live for the call (C-ABI
        // contract).
        let vec = unsafe { &*v };
        if idx < 0 || idx >= vec.len {
            crate::c_abi::panic::panic_oob_text("vec index", idx, vec.len);
        }
        // SAFETY: `idx` is in `[0, len)` (the other cases panic above).
        unsafe { crate::c_abi::vec::vec_elem_load_i64(vec, idx) }
    })
}

/// Reads an `i64`-shaped element from a `Vec` WITHOUT the null/bounds
/// guard of [`gos_rt_vec_get_i64`]. Emitted only by the counted-loop
/// element read, where the index is proven in `[0, len)` against this
/// same vec and the receiver is non-null. The LLVM tier inlines this
/// branch-free; the symbol exists so that AOT declare/link resolves.
///
/// # Safety
/// `v` must be a non-null `GosVec` and `idx` in `[0, v.len)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_get_i64_unchecked(v: *const GosVec, idx: i64) -> i64 {
    ffi_entry!({
        // SAFETY: this `unsafe fn`'s contract makes `v` a non-null `GosVec`.
        let vec = unsafe { &*v };
        // SAFETY: this `unsafe fn`'s contract puts `idx` in `[0, v.len)`.
        unsafe { crate::c_abi::vec::vec_elem_load_i64(vec, idx) }
    })
}

/// Address of element `idx` of `v`, for an index already proven in
/// `[0, v.len)` on a non-null vector. The LLVM tier inlines it; the symbol
/// exists so that declarations resolve.
///
/// # Safety
/// `v` must be a non-null `GosVec` and `idx` in `[0, v.len)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_get_ptr_unchecked(v: *const GosVec, idx: i64) -> *mut u8 {
    ffi_entry!({
        // SAFETY: this `unsafe fn`'s contract makes `v` a non-null `GosVec`.
        let vec = unsafe { &*v };
        // SAFETY: this `unsafe fn`'s contract puts `idx` in `[0, v.len)`, so the offset stays
        // inside the buffer.
        unsafe { vec.ptr.add(idx as usize * vec.elem_bytes as usize) }
    })
}

/// Writes an `i64`-shaped element to a `Vec` at `idx`. Invalid scalar
/// indexing is a bounds panic; it is never silently ignored.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_set_i64(v: *mut GosVec, idx: i64, value: i64) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            crate::c_abi::panic::panic_oob_text("vec index", idx, 0);
        }
        // SAFETY: `v` is non-null (the null case panics above) and live for the call (C-ABI
        // contract).
        let vec = unsafe { &mut *v };
        if idx < 0 || idx >= vec.len {
            crate::c_abi::panic::panic_oob_text("vec index", idx, vec.len);
        }
        // SAFETY: `idx` is in `[0, len)` (the other cases panic above).
        unsafe { crate::c_abi::vec::vec_store_owned_word(vec, idx, value) };
    });
}

/// Writes an `i64`-shaped element to a `Vec` at `idx` WITHOUT the
/// null/bounds guard of [`gos_rt_vec_set_i64`]. Emitted only by the
/// counted-loop bounds-check elision, where the index is proven in
/// `[0, len)` against this same vec and the receiver is non-null. The
/// LLVM tier inlines this branch-free; the symbol exists so AOT
/// declare/link resolves.
///
/// # Safety
/// `v` must be a non-null `GosVec` and `idx` in `[0, v.len)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_set_i64_unchecked(v: *mut GosVec, idx: i64, value: i64) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: this `unsafe fn`'s contract makes `v` a non-null `GosVec`.
        let vec = unsafe { &mut *v };
        // SAFETY: this `unsafe fn`'s contract puts `idx` in `[0, v.len)`.
        unsafe { crate::c_abi::vec::vec_store_owned_word(vec, idx, value) };
    });
}

/// Swaps two Vec elements. No-op for null receivers or out-of-range
/// indices, matching the old MIR expansion through get plus set calls.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_swap_i64(v: *mut GosVec, i: i64, j: i64) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if i < 0 || i >= vec.len || j < 0 || j >= vec.len || i == j {
            return;
        }
        let elem_bytes = vec.elem_bytes as usize;
        if elem_bytes == 0 {
            return;
        }
        // SAFETY: `i` is in `[0, len)` (checked above), so the offset stays inside the buffer.
        let i_addr = unsafe { vec.ptr.add((i as usize) * elem_bytes) };
        // SAFETY: `j` is in `[0, len)` (checked above), so the offset stays inside the buffer.
        let j_addr = unsafe { vec.ptr.add((j as usize) * elem_bytes) };
        let mut tmp = vec![0u8; elem_bytes];
        // SAFETY: `i` and `j` are distinct indices below `len` (checked above), so the two slots
        // do not overlap, and `tmp` holds `elem_bytes` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(i_addr, tmp.as_mut_ptr(), elem_bytes);
            std::ptr::copy_nonoverlapping(j_addr, i_addr, elem_bytes);
            std::ptr::copy_nonoverlapping(tmp.as_ptr(), j_addr, elem_bytes);
        }
    });
}

/// Swaps two `Vec` elements. `swap` is an indexed write, so an index
/// outside `[0, len)` is a bounds panic on every tier, matching `xs[i] = v`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_swap_safe(v: *mut GosVec, i: i64, j: i64) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            crate::c_abi::panic::panic_oob_text("vec swap index", i, 0);
        }
        // SAFETY: `v` is non-null (the null case panics above) and live for the call (C-ABI
        // contract).
        let len = unsafe { (*v).len };
        if i < 0 || i >= len {
            crate::c_abi::panic::panic_oob_text("vec swap index", i, len);
        }
        if j < 0 || j >= len {
            crate::c_abi::panic::panic_oob_text("vec swap index", j, len);
        }
        // SAFETY: `v` is this shim's live argument (C-ABI contract).
        unsafe { gos_rt_vec_swap_i64(v, i, j) };
    });
}

/// Swaps two `Vec` elements WITHOUT the null and bounds guards of
/// [`gos_rt_vec_swap_safe`]. Emitted only by the counted-loop versioner,
/// whose preheader proved both indices in `[0, len)` against this vec and
/// the receiver non-null; the swap it performs is the checked one's.
///
/// # Safety
/// `v` is a non-null `GosVec` and `i`, `j` lie in `[0, v.len)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_swap_unchecked(v: *mut GosVec, i: i64, j: i64) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: this `unsafe fn`'s contract makes `v` a non-null `GosVec` with `i` and `j` in
        // bounds.
        unsafe { gos_rt_vec_swap_i64(v, i, j) };
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_get_ptr(v: *const GosVec, idx: i64) -> *mut u8 {
    ffi_entry!({
        if v.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let len = unsafe { (*v).len };
        if idx < 0 || idx >= len {
            return std::ptr::null_mut();
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let ptr = unsafe { (*v).ptr };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let elem_bytes = unsafe { (*v).elem_bytes };
        // SAFETY: `idx` is in `[0, len)` (checked above), so the offset stays inside the buffer.
        unsafe { ptr.add((idx as usize) * (elem_bytes as usize)) }
    })
}

/// `vec[lo..hi]` - copies the subrange `[lo, hi)` of `v`'s
/// elements into a fresh `GosVec` and returns a pointer to it.
/// Out-of-range bounds are clamped. Element bytes are copied
/// directly (the i64-erased ABI matches the rest of the Vec
/// surface).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_slice(v: *const GosVec, lo: i64, hi: i64) -> *mut GosVec {
    ffi_entry!({
        if v.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let src = unsafe { &*v };
        let elem_bytes = src.elem_bytes;
        let len = src.len;
        let lo = lo.max(0).min(len);
        let hi = hi.max(lo).min(len);
        let count = hi - lo;
        let out = gos_rt_vec_with_capacity(elem_bytes, count);
        // Propagate the guarded-aggregate tag before the pushes so each
        // copied element retains its copy-blob children.
        if !out.is_null() && src.elem_kind == crate::c_abi::vec::vec_elem_kind::AGGR_GUARDED {
            // SAFETY: `v` is this shim's argument, as `vec_elem_meta` requires (C-ABI contract).
            let meta = unsafe { crate::c_abi::vec::vec_elem_meta(v) };
            if !meta.is_null() {
                // SAFETY: `out` is non-null (checked above) and `meta` is the source's non-null
                // element meta.
                unsafe { crate::c_abi::vec::gos_rt_vec_set_elem_meta(out, meta) };
            }
        }
        if !out.is_null() && count > 0 {
            for i in 0..count {
                // SAFETY: `lo + i` is below `hi`, which is clamped to the source's length, and
                // `out` is non-null (checked above).
                unsafe {
                    let src_ptr = src.ptr.add(((lo + i) as usize) * (elem_bytes as usize));
                    gos_rt_vec_push(out, src_ptr);
                }
            }
        }
        // STRING / VEC / AGGR_OWNED elements: the slice now shares the
        // copied slots' heap children with the source; re-tag and retain
        // so both vecs' deep-frees are balanced.
        // SAFETY: `v` is this shim's live argument (C-ABI contract), and
        // `vec_share_owned_elements` accepts a null `out`.
        unsafe { crate::c_abi::vec::vec_share_owned_elements(v, out) };
        out
    })
}

// --- 0.7.0 Vec method surface ---

/// `xs.first() -> Option<T>` packed as `*mut GosResult`. For
/// `Vec<i64>` / `Vec<*c_char>` / `Vec<f64>` (any 8-byte element)
/// the payload is the raw 8 bytes of element 0 cast to i64.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_first(v: *const GosVec) -> i128 {
    ffi_entry!({
        if v.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.len <= 0 {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: the vec holds at least one element (checked above).
        let value = unsafe { crate::c_abi::vec::vec_elem_shared_payload_word(vec, 0) };
        gos_rt_result_new(0, value)
    })
}

/// `xs.last() -> Option<T>` - sibling of `first`. Out-of-range on
/// an empty Vec returns None.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_last(v: *const GosVec) -> i128 {
    ffi_entry!({
        if v.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.len <= 0 {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: the vec holds at least one element (checked above), so `len - 1` is in bounds.
        let value = unsafe { crate::c_abi::vec::vec_elem_shared_payload_word(vec, vec.len - 1) };
        gos_rt_result_new(0, value)
    })
}

/// `xs.get(i) -> Option<T>`. Out-of-range and negative indices return None.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_get_opt(v: *const GosVec, idx: i64) -> i128 {
    ffi_entry!({
        if v.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if idx < 0 || idx >= vec.len {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `idx` is in `[0, len)` (checked above).
        let value = unsafe { crate::c_abi::vec::vec_elem_shared_payload_word(vec, idx) };
        gos_rt_result_new(0, value)
    })
}

/// `xs.rev() -> Vec<T>` - fresh Vec with the same elements in
/// reverse order. Element bytes are copied through the i64-erased
/// ABI matching the rest of the Vec surface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_reversed(v: *const GosVec) -> *mut GosVec {
    ffi_entry!({
        if v.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `v` is non-null (checked above), a live `Vec` for the call (C-ABI contract).
        let Some(src) = (unsafe { crate::c_abi::vec::VecView::of(v) }) else {
            return gos_rt_vec_new(8);
        };
        let out = gos_rt_vec_with_capacity(src.header().elem_bytes, src.header().len);
        if !out.is_null() {
            for i in (0..src.len()).rev() {
                // SAFETY: `out` is non-null (checked above), and the element holds one slot of the
                // source's width, which `out` shares.
                unsafe { gos_rt_vec_push(out, src.elem(i).as_ptr()) };
            }
        }
        // Same sharing contract as `gos_rt_vec_slice`: the rev copy
        // owns its own share of every element's heap children.
        // SAFETY: `v` is this shim's live argument (C-ABI contract), and
        // `vec_share_owned_elements` accepts a null `out`.
        unsafe { crate::c_abi::vec::vec_share_owned_elements(v, out) };
        out
    })
}

/// `xs.step_by(step) -> [T]`: every `step`-th element starting at
/// index 0, as a fresh Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_step_by(v: *const GosVec, step: i64) -> *mut GosVec {
    ffi_entry_passthrough!({
        if step <= 0 {
            crate::c_abi::panic::panic_text("Vec::step_by: count must be positive");
        }
        // SAFETY: `v` is this shim's argument, null or a live `Vec` for the call (C-ABI contract).
        let Some(src) = (unsafe { crate::c_abi::vec::VecView::of(v) }) else {
            return gos_rt_vec_new(8);
        };
        let out = gos_rt_vec_with_capacity(src.header().elem_bytes, src.header().len / step + 1);
        if !out.is_null() {
            for i in (0..src.len()).step_by(step as usize) {
                // SAFETY: `out` is non-null (checked above), and the element holds one slot of the
                // source's width, which `out` shares.
                unsafe { gos_rt_vec_push(out, src.elem(i).as_ptr()) };
            }
        }
        // Same sharing contract as `gos_rt_vec_slice`: the stepped copy
        // owns its own share of every element's heap children.
        // SAFETY: `v` is this shim's live argument (C-ABI contract), and
        // `vec_share_owned_elements` accepts a null `out`.
        unsafe { crate::c_abi::vec::vec_share_owned_elements(v, out) };
        out
    })
}

/// `xs.take(n) -> [T]`: the first `n` elements (clamped to the source
/// length) as a fresh Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_take(v: *const GosVec, n: i64) -> *mut GosVec {
    ffi_entry_passthrough!({
        if n < 0 {
            crate::c_abi::panic::panic_text("Vec::take: count must be non-negative");
        }
        // SAFETY: `v` is this shim's argument, null or a live `Vec` for the call (C-ABI contract).
        let Some(src) = (unsafe { crate::c_abi::vec::VecView::of(v) }) else {
            return gos_rt_vec_new(8);
        };
        let count = usize::try_from(n).unwrap_or(0).min(src.len());
        let out = gos_rt_vec_with_capacity(src.header().elem_bytes, (count as i64).max(1));
        if !out.is_null() {
            for i in 0..count {
                // SAFETY: `out` is non-null (checked above), and the element holds one slot of the
                // source's width, which `out` shares.
                unsafe { gos_rt_vec_push(out, src.elem(i).as_ptr()) };
            }
        }
        // Same sharing contract as `gos_rt_vec_slice`: the taken copy
        // owns its own share of every element's heap children.
        // SAFETY: `v` is this shim's live argument (C-ABI contract), and
        // `vec_share_owned_elements` accepts a null `out`.
        unsafe { crate::c_abi::vec::vec_share_owned_elements(v, out) };
        out
    })
}

/// `xs.skip(n)` - a fresh Vec of the elements past the first `n`, clamped to
/// `[0, len]`. The copy keeps the source's element width and takes its own
/// share of every element's heap children, exactly as `take` does.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_skip(v: *const GosVec, n: i64) -> *mut GosVec {
    ffi_entry_passthrough!({
        if n < 0 {
            crate::c_abi::panic::panic_text("Vec::skip: count must be non-negative");
        }
        // SAFETY: `v` is this shim's argument, null or a live `Vec` for the call (C-ABI contract).
        let Some(src) = (unsafe { crate::c_abi::vec::VecView::of(v) }) else {
            return gos_rt_vec_new(8);
        };
        let start = usize::try_from(n).unwrap_or(0).min(src.len());
        let count = (src.len() - start) as i64;
        let out = gos_rt_vec_with_capacity(src.header().elem_bytes, count.max(1));
        if !out.is_null() {
            for i in start..src.len() {
                // SAFETY: `out` is non-null (checked above), and the element holds one slot of the
                // source's width, which `out` shares.
                unsafe { gos_rt_vec_push(out, src.elem(i).as_ptr()) };
            }
        }
        // SAFETY: `v` is this shim's live argument (C-ABI contract), and
        // `vec_share_owned_elements` accepts a null `out`.
        unsafe { crate::c_abi::vec::vec_share_owned_elements(v, out) };
        out
    })
}

/// `xs.index_of(&needle) -> Option<i64>` for an i64-shaped Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_index_of_i64(v: *const GosVec, needle: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `v` is this shim's argument, null or a live `Vec` for the call (C-ABI contract).
        let Some(vec) = (unsafe { crate::c_abi::vec::VecView::of(v) }) else {
            return gos_rt_result_new(1, 0);
        };
        match vec.words().position(|elem| elem == needle) {
            Some(i) => gos_rt_result_new(0, i as i64),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `xs.index_of(&needle) -> Option<i64>` for a Vec of c-string pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_index_of_str(v: *const GosVec, needle: *const c_char) -> i128 {
    ffi_entry!({
        if needle.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `v` is this shim's argument, null or a live `Vec<String>` for the call (C-ABI
        // contract).
        let Some(vec) = (unsafe { crate::c_abi::vec::StrVecView::of(v) }) else {
            return gos_rt_result_new(1, 0);
        };
        // SAFETY: `needle` is this shim's non-null string argument (checked above), live for the
        // call (C-ABI contract).
        let needle = unsafe { crate::c_abi::gos_str_arg_bytes(needle) };
        let found = (0..vec.len()).find(|&i| !vec.is_null(i) && vec.bytes(i) == needle);
        match found {
            Some(i) => gos_rt_result_new(0, i as i64),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `xs.count_of(&needle) -> i64` for an i64-shaped Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_count_of_i64(v: *const GosVec, needle: i64) -> i64 {
    ffi_entry!({
        // SAFETY: `v` is this shim's argument, null or a live `Vec` for the call (C-ABI contract).
        let Some(vec) = (unsafe { crate::c_abi::vec::VecView::of(v) }) else {
            return 0;
        };
        vec.words().filter(|&elem| elem == needle).count() as i64
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_count_of_str(v: *const GosVec, needle: *const c_char) -> i64 {
    ffi_entry!({
        if needle.is_null() {
            return 0;
        }
        // SAFETY: `v` is this shim's argument, null or a live `Vec<String>` for the call (C-ABI
        // contract).
        let Some(vec) = (unsafe { crate::c_abi::vec::StrVecView::of(v) }) else {
            return 0;
        };
        // SAFETY: `needle` is this shim's non-null string argument (checked above), live for the
        // call (C-ABI contract).
        let needle = unsafe { crate::c_abi::gos_str_arg_bytes(needle) };
        (0..vec.len())
            .filter(|&i| !vec.is_null(i) && vec.bytes(i) == needle)
            .count() as i64
    })
}

/// `xs.contains(&needle) -> bool` for an i64-shaped Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_contains_i64(v: *const GosVec, needle: i64) -> i8 {
    ffi_entry!({
        // SAFETY: `v` is this shim's argument, null or a live `Vec` for the call (C-ABI contract).
        let Some(vec) = (unsafe { crate::c_abi::vec::VecView::of(v) }) else {
            return 0;
        };
        i8::from(vec.words().any(|elem| elem == needle))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_contains_str(v: *const GosVec, needle: *const c_char) -> i8 {
    ffi_entry!({
        if needle.is_null() {
            return 0;
        }
        // SAFETY: `v` is this shim's argument, null or a live `Vec<String>` for the call (C-ABI
        // contract).
        let Some(vec) = (unsafe { crate::c_abi::vec::StrVecView::of(v) }) else {
            return 0;
        };
        // SAFETY: `needle` is this shim's non-null string argument (checked above), live for the
        // call (C-ABI contract).
        let needle = unsafe { crate::c_abi::gos_str_arg_bytes(needle) };
        i8::from((0..vec.len()).any(|i| !vec.is_null(i) && vec.bytes(i) == needle))
    })
}

/// `xs.slice(start, end) -> Result<Vec<T>, errors::Error>`.
/// Safe sub-range slicer. Inverted or out-of-range bounds return
/// `Err(errors::Error)`; valid bounds return `Ok(Vec<T>)` with the
/// elements byte-copied into a fresh Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_slice_result(v: *const GosVec, start: i64, end: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `v` is null or live for the call (C-ABI contract).
        let len = unsafe { v.as_ref() }.map_or(0, |vec| vec.len);
        if start < 0 || end < 0 || start > end || end > len {
            let msg = format!("slice: range [{start}, {end}) out of bounds for length {len}");
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            return gos_rt_result_new(1, err as i64);
        }
        // SAFETY: `v` is this shim's live argument (C-ABI contract), and `gos_rt_vec_slice`
        // accepts null.
        let out = unsafe { gos_rt_vec_slice(v, start, end) };
        gos_rt_result_new(0, out as i64)
    })
}

/// `xs.slice(start, end) -> Result<Vec<i64>, errors::Error>` for
/// fixed-size i64 array receivers. The buffer is the raw inline
/// `[i64; N]` storage (no length prefix); MIR splices the
/// statically-known `len` from `TyKind::Array { len }` as the
/// second argument. Routed from MIR dispatch when the receiver
/// type is `[i64; N]` / `&[i64]`. Returns the same
/// `Result<Vec<i64>, errors::Error>` shape as
/// [`gos_rt_vec_slice_result`] so callers don't need a separate
/// match arm.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_intarr_slice_result(
    p: *const i64,
    len: i64,
    start: i64,
    end: i64,
) -> i128 {
    ffi_entry!({
        if p.is_null() || start < 0 || end < 0 || start > end || end > len {
            let msg = format!("slice: range [{start}, {end}) out of bounds for length {len}");
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            return gos_rt_result_new(1, err as i64);
        }
        let count = end - start;
        let out = gos_rt_vec_with_capacity(8, count);
        if !out.is_null() && count > 0 {
            for i in 0..count {
                let element_index = (start + i) as usize;
                // SAFETY: `element_index` is below `end`, at most `len`, and `p` addresses `len`
                // words (C-ABI contract); `out` is non-null (checked above).
                unsafe {
                    let src_ptr = p.add(element_index) as *const u8;
                    gos_rt_vec_push(out, src_ptr);
                }
            }
        }
        gos_rt_result_new(0, out as i64)
    })
}

/// `xs.slice(start, end) -> Result<Vec<u8>, errors::Error>` for fixed-size
/// `[u8; N]` array receivers. Identical to [`gos_rt_intarr_slice_result`]
/// except the result is byte-packed (stride 1) instead of one 8-byte word per
/// element: a kept `[u8]` slice costs one byte per byte like Go's `[]byte`,
/// not 8x. The inline `[u8; N]` source still stores each element in an 8-byte
/// slot, so each push copies the low byte (`src_ptr` points at the element's
/// first byte; little-endian targets). The result's header carries
/// `elem_bytes == 1`, and every `Vec<u8>` reader takes the header-driven byte
/// path, so the narrower result round-trips identically.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_bytearr_slice_result(
    p: *const i64,
    len: i64,
    start: i64,
    end: i64,
) -> i128 {
    ffi_entry!({
        if p.is_null() || start < 0 || end < 0 || start > end || end > len {
            let msg = format!("slice: range [{start}, {end}) out of bounds for length {len}");
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            return gos_rt_result_new(1, err as i64);
        }
        let count = end - start;
        let out = gos_rt_vec_with_capacity(1, count);
        if !out.is_null() && count > 0 {
            // SAFETY: `out` is non-null (checked above).
            let dst = unsafe { (*out).ptr.as_ptr() };
            for i in 0..(count as usize) {
                // SAFETY: `i` is below `count`, the capacity `out` was allocated with, and `start
                // + i` is below `end`, at most `len`, the word count `p` addresses (C-ABI
                // contract).
                unsafe {
                    *dst.add(i) = *p.add(start as usize + i) as u8;
                }
            }
            // SAFETY: `out` is non-null (checked above), and its first `count` bytes were just
            // written.
            unsafe { (*out).len = count };
        }
        gos_rt_result_new(0, out as i64)
    })
}

/// `xs.slice(start, end) -> Result<Vec<f64>, errors::Error>` for
/// fixed-size f64 array receivers. Same layout contract as
/// [`gos_rt_intarr_slice_result`] - raw inline buffer plus a
/// statically-known length spliced by the MIR dispatcher.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_floatarr_slice_result(
    p: *const i64,
    len: i64,
    start: i64,
    end: i64,
) -> i128 {
    ffi_entry!({
        if p.is_null() || start < 0 || end < 0 || start > end || end > len {
            let msg = format!("slice: range [{start}, {end}) out of bounds for length {len}");
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            return gos_rt_result_new(1, err as i64);
        }
        let count = end - start;
        let out = gos_rt_vec_with_capacity(8, count);
        if !out.is_null() && count > 0 {
            for i in 0..count {
                let element_index = (start + i) as usize;
                // SAFETY: `element_index` is below `end`, at most `len`, and `p` addresses `len`
                // words (C-ABI contract); `out` is non-null (checked above).
                unsafe {
                    let src_ptr = p.add(element_index) as *const u8;
                    gos_rt_vec_push(out, src_ptr);
                }
            }
        }
        gos_rt_result_new(0, out as i64)
    })
}

/// Bounds-checked in-place insert returning `Result<(), errors::Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_insert_safe(v: *mut GosVec, idx: i64, value: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: `v` is null or live for the call (C-ABI contract).
        let len = unsafe { v.as_ref() }.map_or(0, |vec| vec.len);
        if idx < 0 || idx > len {
            let msg = format!("insert: index {idx} out of bounds for length {len}");
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            return gos_rt_result_new(1, err as i64);
        }
        // SAFETY: `v` is this shim's live argument (C-ABI contract), and `gos_rt_vec_insert_at`
        // accepts null.
        unsafe { gos_rt_vec_insert_at(v, idx, value) };
        gos_rt_result_new(0, 0)
    })
}

/// In-place insert at `idx`, shifting the tail up one slot and panicking on an
/// invalid index. `value` is the raw 8-byte payload used by the erased Vec ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_insert_at(v: *mut GosVec, idx: i64, value: i64) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: `v` is null or live for the call (C-ABI contract).
        let len = unsafe { v.as_ref() }.map_or(0, |vec| vec.len);
        if v.is_null() || idx < 0 || idx > len {
            let msg = format!("insert: index {idx} out of bounds for length {len}");
            crate::c_abi::panic::panic_text(&msg);
        }
        // Grow by one (handling region/global reallocation) with the new
        // element parked at the tail, then rotate it down to `idx`.
        // SAFETY: `v` is non-null (checked above): the word goes in at the vec's own width, and
        // an element wider than a word is inserted through `gos_rt_vec_insert_slots_safe`.
        unsafe { crate::c_abi::vec::gos_rt_vec_push_i64(v, value) };
        // SAFETY: `v` is non-null (checked above) and live for the call (C-ABI contract).
        let vec = unsafe { &mut *v };
        let stride = vec.elem_bytes as usize;
        if !vec.ptr.is_null() && stride > 0 && idx < len {
            let base = vec.ptr.as_ptr();
            let span = ((len - idx + 1) as usize) * stride;
            let region =
                // SAFETY: the push made the length `len + 1`, so the `len - idx + 1` elements
                // from `idx` lie inside the buffer.
                unsafe { std::slice::from_raw_parts_mut(base.add(idx as usize * stride), span) };
            region.rotate_right(stride);
        }
    });
}

/// Bounds-checked in-place insert of an element the caller addresses in
/// place, returning `Result<(), errors::Error>`.
///
/// Companion to [`gos_rt_vec_insert_safe`], which takes the element as the
/// word itself. A struct, tuple, or array element is a flat slot block the
/// caller holds in its own frame - exactly the shape `gos_rt_vec_push` takes
/// and `remove` hands back - so `slots` is that block's address, and reading
/// the parameter instead would store the pointer and whatever sits beside it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_insert_slots_safe(
    v: *mut GosVec,
    idx: i64,
    slots: *const u8,
) -> i128 {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: `v` is null or live for the call (C-ABI contract).
        let len = unsafe { v.as_ref() }.map_or(0, |vec| vec.len);
        if idx < 0 || idx > len {
            let msg = format!("insert: index {idx} out of bounds for length {len}");
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            return gos_rt_result_new(1, err as i64);
        }
        if !v.is_null() && !slots.is_null() {
            // SAFETY: `v` and `slots` are non-null (checked above), and `slots` addresses one
            // element of the vec's width (C-ABI contract).
            unsafe { vec_insert_payload_at(v, idx, slots) };
        }
        gos_rt_result_new(0, 0)
    })
}

/// Shared body of the two insert entry points: grow by one with the new
/// element parked at the tail, then rotate it down to `idx`.
unsafe fn vec_insert_payload_at(v: *mut GosVec, idx: i64, payload: *const u8) {
    // SAFETY: this `unsafe fn`'s caller passes `v` non-null and live.
    let len = unsafe { (*v).len };
    // SAFETY: this `unsafe fn`'s caller passes `v`, `payload` live or null, which
    // `gos_rt_vec_push` accepts.
    unsafe { gos_rt_vec_push(v, payload) };
    // SAFETY: this `unsafe fn`'s caller passes `v` non-null and live.
    let vec = unsafe { &mut *v };
    let stride = vec.elem_bytes as usize;
    if !vec.ptr.is_null() && stride > 0 && idx < len {
        let base = vec.ptr.as_ptr();
        let span = ((len - idx + 1) as usize) * stride;
        let region =
            // SAFETY: the push made the length `len + 1`, so the `len - idx + 1` elements from
            // `idx` lie inside the buffer.
            unsafe { std::slice::from_raw_parts_mut(base.add(idx as usize * stride), span) };
        region.rotate_right(stride);
    }
}

/// The payload word for the element `remove` hands back.
///
/// A word-wide element is the value itself. A wider one is a flat slot block
/// the caller addresses in place, so it is copied out first: the shift that
/// closes the gap writes over the slot it was read from, and the payload has
/// to outlive that.
unsafe fn removed_elem_payload(vec: &GosVec, idx: i64) -> i64 {
    // SAFETY: this `unsafe fn`'s caller passes `idx` below the vec's length.
    unsafe { crate::c_abi::vec::vec_elem_owned_payload_word(vec, idx) }
}

/// Bounds-checked in-place removal returning `Result<T, errors::Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_remove_safe(v: *mut GosVec, idx: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: `v` is null or live for the call (C-ABI contract).
        let len = unsafe { v.as_ref() }.map_or(0, |vec| vec.len);
        if v.is_null() || idx < 0 || idx >= len {
            let msg = format!("remove: index {idx} out of bounds for length {len}");
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            return gos_rt_result_new(1, err as i64);
        }
        // SAFETY: `v` is non-null (checked above) and live for the call (C-ABI contract).
        let vec = unsafe { &mut *v };
        crate::c_abi::vec::bump_vec_mutation_generation(vec);
        // SAFETY: `idx` is in `[0, len)` (checked above).
        let removed = unsafe { removed_elem_payload(vec, idx) };
        // Shift the tail [idx+1, len) down one element so the removal is
        // reflected in place (the caller owns the returned element, so its
        // pointer-bearing payload is not freed here).
        let stride = vec.elem_bytes as usize;
        if !vec.ptr.is_null() && idx + 1 < len {
            let base = vec.ptr.as_ptr();
            // SAFETY: `idx` is below `len`, so the offset stays inside the buffer.
            let dst = unsafe { base.add(idx as usize * stride) };
            // SAFETY: `idx + 1` is below `len` (checked above), so the offset stays inside the
            // buffer.
            let src = unsafe { base.add((idx as usize + 1) * stride) };
            let count = ((len - idx - 1) as usize) * stride;
            // SAFETY: both windows lie inside the vec's `len` elements, and `ptr::copy` allows
            // the overlap.
            unsafe { std::ptr::copy(src, dst, count) };
        }
        vec.len = len - 1;
        gos_rt_result_new(0, removed)
    })
}

/// `xs.remove(i)` / `Vec::remove(&mut xs, i)` - removes and returns the
/// element. Invalid indices are invariant violations and panic.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_remove_at(v: *mut GosVec, idx: i64) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: `v` is null or live for the call (C-ABI contract).
        let len = unsafe { v.as_ref() }.map_or(0, |vec| vec.len);
        if v.is_null() || idx < 0 || idx >= len {
            let msg = format!("remove: index {idx} out of bounds for length {len}");
            crate::c_abi::panic::panic_text(&msg);
        }
        // SAFETY: `v` is non-null (the other case panics above) and live for the call (C-ABI
        // contract).
        let vec = unsafe { &mut *v };
        crate::c_abi::vec::bump_vec_mutation_generation(vec);
        // SAFETY: `idx` is in `[0, len)` (checked above).
        let removed = unsafe { removed_elem_payload(vec, idx) };
        let stride = vec.elem_bytes as usize;
        if !vec.ptr.is_null() && idx + 1 < len {
            let base = vec.ptr.as_ptr();
            // SAFETY: `idx` is below `len`, so the offset stays inside the buffer.
            let dst = unsafe { base.add(idx as usize * stride) };
            // SAFETY: `idx + 1` is below `len` (checked above), so the offset stays inside the
            // buffer.
            let src = unsafe { base.add((idx as usize + 1) * stride) };
            let count = ((len - idx - 1) as usize) * stride;
            // SAFETY: both windows lie inside the vec's `len` elements, and `ptr::copy` allows
            // the overlap.
            unsafe { std::ptr::copy(src, dst, count) };
        }
        vec.len = len - 1;
        removed
    })
}

/// `xs.pop() -> Option<T>` - removes the last element and returns it
/// packed as the 2-word Option (disc 0 = Some, 1 = None), honoring
/// the header's `elem_bytes` for the payload read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_pop_opt(v: *mut GosVec) -> i128 {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if vec.len <= 0 {
            return gos_rt_result_new(1, 0);
        }
        crate::c_abi::vec::bump_vec_mutation_generation(vec);
        vec.len -= 1;
        // SAFETY: the decremented length is the index of the last element, still inside the
        // buffer.
        let value = unsafe { crate::c_abi::vec::vec_elem_owned_payload_word(vec, vec.len) };
        gos_rt_result_new(0, value)
    })
}

/// `xs.pop()` whose element the caller already owns storage for: the last
/// element's slots move into `out` and the answer is the `Option`
/// discriminant (0 written, 1 empty). The element leaves the vec with its
/// bytes, so no share is taken and nothing is left behind to release.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_pop_into(v: *mut GosVec, out: *mut u8) -> i64 {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() || out.is_null() {
            return 1;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if vec.len <= 0 || vec.ptr.is_null() {
            return 1;
        }
        crate::c_abi::vec::bump_vec_mutation_generation(vec);
        vec.len -= 1;
        // SAFETY: the decremented length is the index of the last element, still inside the
        // buffer.
        let src = unsafe { vec.ptr.add((vec.len as usize) * (vec.elem_bytes as usize)) };
        // SAFETY: `out` is non-null (checked above) and addresses storage for one element of the
        // vec's width (C-ABI contract), apart from the vec's buffer.
        unsafe { std::ptr::copy_nonoverlapping(src, out, vec.elem_bytes as usize) };
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_pop(v: *mut GosVec, out: *mut u8) -> i32 {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() || out.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        if vec.len <= 0 {
            return 0;
        }
        crate::c_abi::vec::bump_vec_mutation_generation(vec);
        vec.len -= 1;
        // SAFETY: the decremented length is the index of the last element, still inside the
        // buffer.
        let src = unsafe { vec.ptr.add((vec.len as usize) * (vec.elem_bytes as usize)) };
        // SAFETY: `out` is non-null (checked above) and addresses storage for one element of the
        // vec's width (C-ABI contract), apart from the vec's buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(src, out, vec.elem_bytes as usize);
        }
        1
    })
}
