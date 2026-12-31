//! Panics that cross a runtime helper which cannot be left half done.
//!
//! A table keeps its order, and a list being built keeps its element layout,
//! only when the helper that changes it runs to its end. Such a helper records
//! the panic of the program's code it called and returns what it has. The
//! compiled code calls [`gos_rt_raise_recorded_panic`] next, where the partial
//! result is a value like any other and is freed as one.

use std::any::Any;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

thread_local! {
    /// The recorded panic. The goroutine stays on this thread until it is
    /// raised: no more of the program's code runs before then.
    static RECORDED: Cell<Option<Box<dyn Any + Send>>> = const { Cell::new(None) };
}

/// Runs `body`, which calls the program's code, and records its panic.
pub(crate) fn record_panic(body: impl FnOnce()) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(body)) {
        RECORDED.set(Some(panic));
    }
}

/// Runs a program's comparison. Once one has panicked, the values left to
/// compare count as equal.
pub(crate) fn compare_recording(compare: impl FnOnce() -> i64) -> i64 {
    let earlier = RECORDED.take();
    if earlier.is_some() {
        RECORDED.set(earlier);
        return 0;
    }
    let mut sign = 0;
    record_panic(|| sign = compare());
    sign
}

/// Raises the recorded panic, if there is one.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_raise_recorded_panic() {
    if let Some(panic) = RECORDED.take() {
        resume_unwind(panic);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_panic_is_raised_once_and_stops_later_comparisons() {
        assert_eq!(compare_recording(|| resume_unwind(Box::new("no order"))), 0);
        assert_eq!(compare_recording(|| unreachable!("a panic is recorded")), 0);
        assert!(catch_unwind(|| gos_rt_raise_recorded_panic()).is_err());
        gos_rt_raise_recorded_panic();
        assert_eq!(compare_recording(|| 5), 5);
    }
}
