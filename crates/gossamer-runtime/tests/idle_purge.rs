//! A process that frees a large block and then waits gives the block's pages
//! back once the allocator's purge delay expires, with no further allocation
//! and no goroutine running.

/// Size of the block the test frees: far past the size the runtime maps.
const BLOCK: usize = 64 << 20;

/// Resident bytes of this process, from `/proc`; `None` where there is none.
fn resident_bytes() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kib: usize = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    Some(kib * 1024)
}

/// Whether a thread of this process is the runtime's purger.
fn purger_running() -> bool {
    std::fs::read_dir("/proc/self/task")
        .expect("list this process's threads")
        .filter_map(Result::ok)
        .any(|task| {
            std::fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|name| name.trim() == "gos-purge")
        })
}

/// Waits up to ten purge delays, leaving room for a loaded machine, for
/// resident memory to fall below `bound`; answers what it last read.
fn settle_below(bound: usize, delay: std::time::Duration) -> usize {
    let deadline = std::time::Instant::now() + delay * 10;
    let mut now = resident_bytes().expect("read resident memory");
    while now >= bound && std::time::Instant::now() < deadline {
        std::thread::sleep(delay / 10);
        now = resident_bytes().expect("read resident memory");
    }
    now
}

#[test]
fn a_large_block_freed_before_an_idle_wait_leaves_resident_memory() {
    // Resident memory and thread names come from `/proc`, which only Linux
    // provides; elsewhere the test has nothing to measure and passes vacuously.
    let Some(before) = resident_bytes() else {
        return;
    };
    let delay = gossamer_runtime::allocator_purge_delay();
    if delay.is_zero() {
        return;
    }
    assert!(
        !purger_running(),
        "a process that freed nothing runs a purger"
    );

    // The free starts the purger, and the block waits in the cache until the
    // purger returns it once the delay passes, with no further allocation.
    let block = std::hint::black_box(vec![1u8; BLOCK]);
    assert!(
        resident_bytes().expect("read resident memory") >= before + BLOCK / 2,
        "the block's pages were not touched"
    );
    drop(block);
    assert!(purger_running(), "freeing a large block started no purger");
    let now = settle_below(before + BLOCK / 2, delay);
    assert!(
        now < before + BLOCK / 2,
        "{now} bytes resident {:?} after freeing a {BLOCK}-byte block (was {before})",
        delay * 10
    );
}
