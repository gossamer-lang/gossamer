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

#[test]
fn a_large_block_freed_before_an_idle_wait_leaves_resident_memory() {
    // Resident memory comes from `/proc`, which only Linux provides; elsewhere
    // the test has nothing to measure and passes vacuously.
    let Some(before) = resident_bytes() else {
        return;
    };
    let delay = gossamer_runtime::allocator_purge_delay();
    if delay.is_zero() {
        return;
    }
    gossamer_runtime::start_memory_purger();

    let block = std::hint::black_box(vec![1u8; BLOCK]);
    let touched = resident_bytes().expect("read resident memory");
    assert!(
        touched >= before + BLOCK / 2,
        "the block's pages were not touched"
    );
    drop(block);

    // The purge runs one delay after the free; the bound leaves room for a
    // loaded machine.
    let deadline = std::time::Instant::now() + delay * 10;
    let mut now = resident_bytes().expect("read resident memory");
    while now >= before + BLOCK / 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(delay / 10);
        now = resident_bytes().expect("read resident memory");
    }
    assert!(
        now < before + BLOCK / 2,
        "{now} bytes resident {:?} after freeing a {BLOCK}-byte block (was {before})",
        delay * 10
    );
}
