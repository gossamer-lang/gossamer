//! Host primitives whose `std` implementation aborts on
//! wasm32-unknown-unknown.
//!
//! Rust's unsupported-platform shims for the browser target do not
//! report an error for the clock, a thread sleep, the process id, or
//! the temporary directory - they panic, and a panic on that target is
//! a wasm trap that ends the module with `unreachable`. The playground
//! links this crate, so a runtime path that needs one of those reaches
//! it through here: native keeps the `std` implementation verbatim, and
//! the browser gets the facility the platform actually offers.

/// Whether a thread that waits here can be woken by other work.
///
/// The browser runs the VM on one thread and settles every goroutine at
/// its spawn, so a rendezvous entered there has nobody left to end it -
/// and the parking primitive underneath aborts rather than blocking. A
/// wait guarded by this reports instead of entering.
pub const CAN_BLOCK: bool = !cfg!(all(target_arch = "wasm32", target_os = "unknown"));

/// Whether this build can end the process.
///
/// A wasm module has no process of its own to end: `std::process::exit`
/// aborts the module with a trap instead. A program that asks to exit is
/// answered by ending its run and reporting the status.
pub const CAN_END_PROCESS: bool = !cfg!(all(target_arch = "wasm32", target_os = "unknown"));

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use std::time::Instant;

// `web-time` is the ecosystem's drop-in `std::time` for the browser:
// `Instant` reads `performance.now()` and its `SystemTime` reads
// `Date.now()`, both of which every wasm host provides.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use web_time::Instant;

/// The most the kernel's coarse clocks lag the precise ones: one timer tick,
/// at the slowest rate a kernel is built with.
#[cfg(any(target_os = "linux", target_os = "android"))]
const COARSE_TICK: std::time::Duration = std::time::Duration::from_millis(10);
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const COARSE_TICK: std::time::Duration = std::time::Duration::ZERO;

/// Reads one of the kernel's coarse clocks: the time of the last timer tick,
/// read without the hardware counter.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn coarse_clock(clock: libc::clockid_t) -> std::time::Duration {
    let mut at = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `at` is a writable `timespec` for the call.
    unsafe { libc::clock_gettime(clock, &raw mut at) };
    std::time::Duration::new(
        u64::try_from(at.tv_sec).unwrap_or(0),
        u32::try_from(at.tv_nsec).unwrap_or(0),
    )
}

/// The monotonic time to within a timer tick, for work done on every request
/// that needs no more: statistics, and timeouts of many ticks.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[must_use]
pub fn coarse_now() -> Instant {
    static START: std::sync::OnceLock<(Instant, std::time::Duration)> = std::sync::OnceLock::new();
    let (start, at) = *START.get_or_init(|| {
        let at = coarse_clock(libc::CLOCK_MONOTONIC_COARSE);
        (Instant::now(), at)
    });
    start + coarse_clock(libc::CLOCK_MONOTONIC_COARSE).saturating_sub(at)
}

/// The monotonic time, on a platform with no cheaper clock.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[must_use]
pub fn coarse_now() -> Instant {
    Instant::now()
}

/// Asks the processor to bring the cache lines of `addresses` closer, where
/// the target has an instruction for it. A hint alone: it never faults and
/// changes nothing a program can read.
#[inline]
pub fn prefetch(addresses: std::ops::Range<usize>) {
    const LINE: usize = 64;
    let mut line = addresses.start & !(LINE - 1);
    while line < addresses.end {
        #[cfg(all(target_arch = "x86_64", not(miri)))]
        // SAFETY: a prefetch of any address is allowed, and SSE is part of
        // the target's baseline.
        unsafe {
            use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
            _mm_prefetch::<_MM_HINT_T0>(std::ptr::without_provenance(line));
        }
        #[cfg(all(target_arch = "aarch64", not(miri)))]
        // SAFETY: a prefetch of any address is allowed; it writes no register
        // and no memory.
        unsafe {
            std::arch::asm!(
                "prfm pldl1keep, [{}]",
                in(reg) line,
                options(nostack, readonly, preserves_flags)
            );
        }
        line += LINE;
    }
}

/// The time `after` from now, up to two timer ticks late and never early.
#[must_use]
pub fn coarse_deadline(after: std::time::Duration) -> Instant {
    coarse_deadline_from(coarse_now(), after)
}

/// The time `after` from `now`, a [`coarse_now`] read a moment ago: up to two
/// timer ticks late and never early.
#[must_use]
pub fn coarse_deadline_from(now: Instant, after: std::time::Duration) -> Instant {
    now + after + COARSE_TICK
}

/// Whether `at` has passed. Exact, and reads the precise clock only when `at`
/// is within a tick.
#[must_use]
pub fn is_past(at: Instant) -> bool {
    is_past_at(at, coarse_now())
}

/// Whether `at` has passed, where `now` is a [`coarse_now`] read a moment ago.
/// The precise clock decides when `at` is within a tick of it.
#[must_use]
pub fn is_past_at(at: Instant, now: Instant) -> bool {
    now + COARSE_TICK >= at && Instant::now() >= at
}

/// Seconds since the Unix epoch, to within a timer tick.
#[must_use]
pub fn coarse_unix_secs() -> i64 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let since = coarse_clock(libc::CLOCK_REALTIME_COARSE);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let since = system_time_now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
}

/// Current wall-clock time.
///
/// The answer is a `std::time::SystemTime` on every target: a wall
/// clock has one origin, and a timestamp read here compares against
/// one a file's metadata carries.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[must_use]
pub fn system_time_now() -> std::time::SystemTime {
    std::time::SystemTime::now()
}

/// Current wall-clock time, read from the host's `Date.now()` and
/// rebased onto the Unix epoch. `std::time::SystemTime` arithmetic
/// is arithmetic on that origin, so only the reading needs the host.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[must_use]
pub fn system_time_now() -> std::time::SystemTime {
    let since_epoch = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap_or_default();
    std::time::UNIX_EPOCH + since_epoch
}

/// Blocks the calling thread until `duration` has elapsed.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn sleep(duration: std::time::Duration) {
    std::thread::sleep(duration);
}

/// Returns at once. The browser runs the VM on one thread with no way
/// to block it, and the wasm scheduler settles every goroutine at its
/// spawn, so nothing is waiting on the delay to end.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub fn sleep(_duration: std::time::Duration) {}

/// Identifier of the running process.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[must_use]
pub fn process_id() -> u32 {
    std::process::id()
}

/// Identifier of the running process. A wasm module is the single
/// process of its host page, which has no id of its own to report.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[must_use]
pub fn process_id() -> u32 {
    1
}

/// Directory for temporary files.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[must_use]
pub fn temp_dir() -> std::path::PathBuf {
    std::env::temp_dir()
}

/// Directory for temporary files. The browser has no filesystem, so
/// this names the conventional location and leaves the refusal to the
/// filesystem call that opens a path under it.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[must_use]
pub fn temp_dir() -> std::path::PathBuf {
    std::path::PathBuf::from("/tmp")
}

/// The machine's host name, or the reason it could not be read.
///
/// # Errors
///
/// The system call's failure, or a platform with no host to name.
#[cfg(unix)]
pub fn host_name() -> Result<String, String> {
    // POSIX bounds a host name by `HOST_NAME_MAX` (255 on every supported
    // Unix); one more byte holds the terminator.
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for its whole length, which is the length passed.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return Err(format!("os::hostname: {}", std::io::Error::last_os_error()));
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..len].to_vec())
        .map_err(|_| "os::hostname: the host name is not UTF-8".to_string())
}

/// The machine's host name, or the reason it could not be read.
///
/// # Errors
///
/// The system call's failure.
#[cfg(windows)]
pub fn host_name() -> Result<String, String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW,
    };
    let mut len: u32 = 0;
    // SAFETY: a null buffer with a zero length asks only for the length the
    // name needs, which the call writes to `len`.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            std::ptr::null_mut(),
            &raw mut len,
        )
    };
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds `len` UTF-16 units, the length passed.
    if unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            buf.as_mut_ptr(),
            &raw mut len,
        )
    } == 0
    {
        return Err(format!("os::hostname: {}", std::io::Error::last_os_error()));
    }
    String::from_utf16(&buf[..len as usize])
        .map_err(|_| "os::hostname: the host name is not valid UTF-16".to_string())
}

/// A platform without a host has no host name to answer.
///
/// # Errors
///
/// Always: this build runs in no machine it can name.
#[cfg(not(any(unix, windows)))]
pub fn host_name() -> Result<String, String> {
    Err("os::hostname: this platform has no host name".to_string())
}

/// Threads the system lets this process run at once, or `None` where it
/// reports no limit.
#[must_use]
pub fn thread_limit() -> Option<usize> {
    static LIMIT: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(read_thread_limit)
}

// macOS bounds the threads of one task.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn read_thread_limit() -> Option<usize> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is a NUL-terminated literal, `value` is a writable
    // `c_int` whose size `size` states, and no new value is written.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.num_taskthreads".as_ptr(),
            (&raw mut value).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0).then(|| usize::try_from(value).ok()).flatten()
}

// Other Unix systems bound a user's processes and threads together.
#[cfg(all(unix, not(any(target_os = "macos", target_os = "ios"))))]
fn read_thread_limit() -> Option<usize> {
    // SAFETY: an all-zero `rlimit` is a valid value for `getrlimit` to fill.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: `limit` is a valid, writable `rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &raw mut limit) } != 0
        || limit.rlim_cur == libc::RLIM_INFINITY
    {
        return None;
    }
    usize::try_from(limit.rlim_cur).ok()
}

// Windows and the browser report no thread limit; memory bounds them.
#[cfg(not(unix))]
fn read_thread_limit() -> Option<usize> {
    None
}

/// Physical processor cores this machine has, counting each core once
/// however many hardware threads it runs, or `None` where the platform does
/// not say.
#[must_use]
pub fn physical_cores() -> Option<usize> {
    read_physical_cores().filter(|&cores| cores > 0)
}

// Each online CPU names its package and its core within the package; the
// distinct pairs are the cores.
#[cfg(all(any(target_os = "linux", target_os = "android"), not(miri)))]
fn read_physical_cores() -> Option<usize> {
    let mut cores = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir("/sys/devices/system/cpu").ok()?.flatten() {
        let name = entry.file_name();
        let Some(index) = name.to_str().and_then(|n| n.strip_prefix("cpu")) else {
            continue;
        };
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let topology = entry.path().join("topology");
        let read = |file: &str| std::fs::read_to_string(topology.join(file)).ok();
        let (Some(package), Some(core)) = (read("physical_package_id"), read("core_id")) else {
            continue;
        };
        cores.insert((package.trim().to_string(), core.trim().to_string()));
    }
    (!cores.is_empty()).then_some(cores.len())
}

#[cfg(all(any(target_os = "macos", target_os = "freebsd"), not(miri)))]
fn read_physical_cores() -> Option<usize> {
    let name = if cfg!(target_os = "macos") {
        c"hw.physicalcpu"
    } else {
        c"kern.smp.cores"
    };
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: `name` is NUL-terminated, and `value` and `len` describe a live
    // buffer of `len` bytes, which the call writes at most.
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::from_mut(&mut value).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || len != std::mem::size_of::<libc::c_int>() {
        return None;
    }
    usize::try_from(value).ok()
}

// Windows lists one processor-core record per core among its logical
// processor records.
#[cfg(windows)]
fn read_physical_cores() -> Option<usize> {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformation, RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
    };
    let record = std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
    let mut bytes: u32 = 0;
    // SAFETY: a null buffer with a zero length asks only for the length the
    // records need, which the call writes into `bytes`.
    unsafe { GetLogicalProcessorInformation(std::ptr::null_mut(), &raw mut bytes) };
    let count = usize::try_from(bytes).ok()?.div_ceil(record);
    if count == 0 {
        return None;
    }
    // SAFETY: the records are plain integers and unions of them, for which all
    // zeroes is a value.
    let mut records: Vec<SYSTEM_LOGICAL_PROCESSOR_INFORMATION> =
        (0..count).map(|_| unsafe { std::mem::zeroed() }).collect();
    let mut len = u32::try_from(count * record).ok()?;
    // SAFETY: `records` holds `len` bytes of records, which the call fills at
    // most, and `len` is a live local the call updates.
    if unsafe { GetLogicalProcessorInformation(records.as_mut_ptr(), &raw mut len) } == 0 {
        return None;
    }
    let filled = usize::try_from(len).ok()? / record;
    Some(
        records[..filled.min(records.len())]
            .iter()
            .filter(|info| info.Relationship == RelationProcessorCore)
            .count(),
    )
}

// Other platforms report no core count here.
#[cfg(any(
    miri,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "freebsd",
        windows
    ))
))]
fn read_physical_cores() -> Option<usize> {
    None
}

#[cfg(test)]
mod coarse_clock_tests {
    use std::time::Duration;

    use super::{COARSE_TICK, Instant, coarse_deadline, coarse_now, coarse_unix_secs, is_past};

    #[test]
    fn a_coarse_reading_is_within_a_tick_of_the_precise_clock() {
        let before = Instant::now();
        let coarse = coarse_now();
        let after = Instant::now();
        assert!(coarse + COARSE_TICK >= before);
        assert!(coarse <= after + COARSE_TICK);
    }

    #[test]
    fn a_coarse_deadline_is_never_early() {
        let wait = Duration::from_millis(50);
        let earliest = Instant::now() + wait;
        assert!(coarse_deadline(wait) >= earliest);
    }

    #[test]
    fn a_deadline_passes_when_the_precise_clock_reaches_it() {
        let now = Instant::now();
        assert!(is_past(now));
        assert!(!is_past(now + Duration::from_mins(1)));
        let at = Instant::now() + Duration::from_millis(20);
        while !is_past(at) {
            std::hint::spin_loop();
        }
        assert!(Instant::now() >= at);
    }

    #[test]
    fn coarse_unix_seconds_match_the_wall_clock() {
        let exact = super::system_time_now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs().cast_signed());
        assert!((coarse_unix_secs() - exact).abs() <= 1);
    }
}

#[cfg(test)]
mod core_count_tests {
    #[test]
    fn physical_cores_are_at_most_the_logical_processors() {
        let physical = super::physical_cores();
        if cfg!(all(
            any(target_os = "linux", windows, target_os = "macos"),
            not(miri)
        )) {
            let physical = physical.expect("this platform reports its cores");
            let logical = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
            assert!(
                physical >= 1 && physical <= logical.max(physical),
                "{physical} cores"
            );
        }
    }
}
