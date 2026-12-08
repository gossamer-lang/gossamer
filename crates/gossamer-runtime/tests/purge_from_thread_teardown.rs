//! A large block freed by a thread-local destructor, while its thread is being
//! torn down, starts the purger from there: the thread's start reads no
//! thread-local the teardown has already destroyed.

/// Size of the block the destructor frees: far past the size the runtime maps.
const BLOCK: usize = 16 << 20;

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

/// Frees its block when the thread that holds it ends.
struct Holder(Vec<u8>);

impl Drop for Holder {
    fn drop(&mut self) {
        std::hint::black_box(&self.0);
    }
}

thread_local! {
    static HELD: std::cell::RefCell<Option<Holder>> = const { std::cell::RefCell::new(None) };
}

#[test]
fn a_large_block_freed_by_a_thread_local_destructor_starts_the_purger() {
    // Thread names come from `/proc`, which only Linux provides; elsewhere the
    // test only checks that the teardown completes.
    let linux = std::path::Path::new("/proc/self/task").exists();
    if gossamer_runtime::allocator_purge_delay().is_zero() {
        return;
    }
    if linux {
        assert!(
            !purger_running(),
            "a process that freed nothing runs a purger"
        );
    }
    std::thread::spawn(|| {
        HELD.with(|held| *held.borrow_mut() = Some(Holder(vec![1u8; BLOCK])));
    })
    .join()
    .expect("the thread and its teardown complete");
    if linux {
        assert!(purger_running(), "the teardown's free started no purger");
    }
}
