//! Waiting for a changing set of tasks to become empty.

use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::{Condvar, Mutex};

use crate::sched::{Gid, ParkReason};

/// A count of open tasks that a goroutine or a thread can wait on to reach
/// zero.
#[derive(Debug, Default)]
pub(crate) struct Drain {
    open: AtomicUsize,
    /// Goroutines parked in [`Drain::wait`].
    parked: Mutex<Vec<Gid>>,
    /// Threads outside any goroutine waiting the same way.
    emptied: Condvar,
}

impl Drain {
    /// Counts one more open task.
    pub(crate) fn enter(&self) {
        self.open.fetch_add(1, Ordering::SeqCst);
    }

    /// Counts one task ended, waking every waiter when it was the last.
    pub(crate) fn leave(&self) {
        if self.open.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        // A waiter lists itself under this lock only after reading a count
        // above zero, so taking the lock after the count reached zero finds
        // every waiter that did.
        let parked = std::mem::take(&mut *self.parked.lock());
        self.emptied.notify_all();
        for gid in parked {
            crate::sched_global::unpark(gid);
        }
    }

    /// Whether no task is open.
    pub(crate) fn is_empty(&self) -> bool {
        self.open.load(Ordering::SeqCst) == 0
    }

    /// Waits until no task is open. A goroutine parks and gives its worker
    /// back; any other thread waits on a condvar.
    pub(crate) fn wait(&self) {
        if !gossamer_coro::in_goroutine() {
            let mut parked = self.parked.lock();
            while !self.is_empty() {
                self.emptied.wait(&mut parked);
            }
            return;
        }
        while !self.is_empty() {
            let mut listed = None;
            crate::sched_global::park(ParkReason::Sync, |parker| {
                let mut parked = self.parked.lock();
                if self.is_empty() {
                    drop(parked);
                    crate::sched_global::unpark(parker.gid);
                } else {
                    parked.push(parker.gid);
                    listed = Some(parker.gid);
                }
            });
            if let Some(gid) = listed {
                self.parked.lock().retain(|waiter| *waiter != gid);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::Drain;

    #[test]
    fn an_empty_drain_is_not_waited_for() {
        Drain::default().wait();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // spawns goroutines on the mmap-stack scheduler; Miri can't
    fn a_goroutine_and_a_thread_both_wait_for_the_last_task() {
        let drain = Arc::new(Drain::default());
        for _ in 0..64 {
            drain.enter();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = Arc::clone(&drain);
        let _ = crate::sched_global::spawn(Box::new(move || {
            waiting.wait();
            let _ = tx.send(waiting.is_empty());
        }));
        for _ in 0..64 {
            let ending = Arc::clone(&drain);
            let _ = crate::sched_global::spawn(Box::new(move || ending.leave()));
        }
        drain.wait();
        assert!(drain.is_empty());
        assert_eq!(rx.recv(), Ok(true));
    }
}
