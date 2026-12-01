//! The most memory one buffer can be given, and the panic for a buffer past
//! it.
//!
//! A buffer the machine cannot back is refused when it is asked for, with a
//! panic every tier words the same way, rather than mapped lazily and killed
//! by the system once it is filled. The limit is what the system can commit:
//! physical memory plus swap on Linux, the commit limit on Windows. Elsewhere
//! no limit is read and only the allocator's own refusal applies.

use std::sync::OnceLock;

/// Bytes the system can commit to this process at most, or `None` where the
/// platform does not say.
#[must_use]
pub fn commit_limit() -> Option<u64> {
    static LIMIT: OnceLock<Option<u64>> = OnceLock::new();
    *LIMIT.get_or_init(read_commit_limit)
}

/// Bytes of memory the system can give a new process now without swapping,
/// or `None` where the platform does not say.
#[must_use]
pub fn available_memory() -> Option<u64> {
    read_available_memory()
}

/// Whether a buffer of `bytes` is past what the system can ever back.
#[must_use]
pub fn exceeds_commit_limit(bytes: u128) -> bool {
    commit_limit().is_some_and(|limit| bytes > u128::from(limit))
}

/// The panic message for a buffer of `bytes` the system cannot back.
#[must_use]
pub fn out_of_memory_message(bytes: u128) -> String {
    format!("out of memory: cannot allocate {bytes} bytes")
}

// Linux reports physical memory and swap in units of `mem_unit` bytes.
#[cfg(all(any(target_os = "linux", target_os = "android"), not(miri)))]
fn read_commit_limit() -> Option<u64> {
    // SAFETY: `sysinfo` fills the zeroed struct it is handed and reads nothing else.
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid, writable `sysinfo` struct.
    if unsafe { libc::sysinfo(&raw mut info) } != 0 {
        return None;
    }
    // The fields are as wide as a C `unsigned long`, so the sum is taken in a
    // type wider than either width.
    let total =
        (u128::from(info.totalram) + u128::from(info.totalswap)) * u128::from(info.mem_unit.max(1));
    u64::try_from(total).ok()
}

// Windows reports the commit limit, physical memory plus the page file, as
// the total page file size.
#[cfg(windows)]
fn read_commit_limit() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: an all-zero `MEMORYSTATUSEX` is a valid value; its length is set below.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).ok()?;
    // SAFETY: `status` is a valid, writable struct whose length field is set.
    if unsafe { GlobalMemoryStatusEx(&raw mut status) } == 0 {
        return None;
    }
    Some(status.ullTotalPageFile)
}

// Linux counts reclaimable cache in `MemAvailable`, which is what a new
// process can take without pushing anything to swap.
#[cfg(all(any(target_os = "linux", target_os = "android"), not(miri)))]
fn read_available_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

// FreeBSD reclaims inactive pages before it swaps, so they count with the
// free ones.
#[cfg(all(target_os = "freebsd", not(miri)))]
fn read_available_memory() -> Option<u64> {
    let page = sysctl_u32(c"vm.stats.vm.v_page_size")?;
    let free = sysctl_u32(c"vm.stats.vm.v_free_count")?;
    let inactive = sysctl_u32(c"vm.stats.vm.v_inactive_count")?;
    (u64::from(free) + u64::from(inactive)).checked_mul(u64::from(page))
}

#[cfg(all(target_os = "freebsd", not(miri)))]
fn sysctl_u32(name: &std::ffi::CStr) -> Option<u32> {
    let mut value: u32 = 0;
    let mut len = std::mem::size_of::<u32>();
    // SAFETY: `name` is NUL-terminated, and `value` and `len` describe a
    // live buffer of `len` bytes, which the call writes at most.
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::from_mut(&mut value).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && len == std::mem::size_of::<u32>()).then_some(value)
}

// macOS reclaims inactive pages before it compresses or swaps, so they count
// with the free ones.
#[cfg(all(target_os = "macos", not(miri)))]
fn read_available_memory() -> Option<u64> {
    unsafe extern "C" {
        fn mach_host_self() -> libc::mach_port_t;
    }
    // SAFETY: `vm_statistics64` is plain integers, for which all zeroes is a
    // value.
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `mach_host_self` takes no arguments and answers the host port;
    // `stats` is a `vm_statistics64` of the `count` words the call fills.
    let status = unsafe {
        libc::host_statistics64(
            mach_host_self(),
            libc::HOST_VM_INFO64,
            std::ptr::from_mut(&mut stats).cast(),
            &raw mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: `sysconf` reads a configuration value and touches no memory.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    (u64::from(stats.free_count) + u64::from(stats.inactive_count)).checked_mul(page)
}

#[cfg(windows)]
fn read_available_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: an all-zero `MEMORYSTATUSEX` is a valid value; its length is set below.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).ok()?;
    // SAFETY: `status` is a valid, writable struct whose length field is set.
    if unsafe { GlobalMemoryStatusEx(&raw mut status) } == 0 {
        return None;
    }
    Some(status.ullAvailPhys)
}

// Other platforms report no free memory here.
#[cfg(any(
    miri,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "macos",
        windows
    ))
))]
fn read_available_memory() -> Option<u64> {
    None
}

// Other platforms grow swap on demand or report no total; only the
// allocator's refusal bounds a buffer there.
#[cfg(any(miri, not(any(target_os = "linux", target_os = "android", windows))))]
fn read_commit_limit() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn free_memory_is_reported_below_what_the_system_can_commit() {
        let available = super::available_memory();
        if cfg!(all(any(target_os = "linux", windows), not(miri))) {
            let bytes = available.expect("this platform reports free memory");
            assert!(bytes > 0);
            if let Some(limit) = super::commit_limit() {
                assert!(bytes <= limit, "{bytes} free of {limit}");
            }
        }
    }
}
