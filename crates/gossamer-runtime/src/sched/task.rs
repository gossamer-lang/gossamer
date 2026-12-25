//! Goroutine task primitive used by the scheduler.

#![forbid(unsafe_code)]

/// Opaque identifier for a goroutine inside a [`crate::sched::MultiScheduler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Gid(pub u32);

/// Hashes a [`Gid`] with one multiplication: ids are small sequential
/// integers, which a keyed hash buys nothing over.
#[derive(Default, Clone, Copy)]
pub struct GidHasher(u64);

impl std::hash::Hasher for GidHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(byte)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u32(&mut self, value: u32) {
        self.0 = u64::from(value).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// A map keyed by goroutine id.
pub type GidMap<V> = std::collections::HashMap<Gid, V, std::hash::BuildHasherDefault<GidHasher>>;

/// A set of goroutine ids.
pub type GidSet = std::collections::HashSet<Gid, std::hash::BuildHasherDefault<GidHasher>>;

impl Gid {
    /// Returns the raw numeric index of this goroutine.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

/// Result of advancing a [`Task`] by one unit of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The task yielded at a safepoint; it will be re-enqueued.
    Yield,
    /// The task finished. Its value is observable through the
    /// completion handle when the scheduler stores one.
    Done,
}

/// Cooperative task run by a [`crate::sched::MultiScheduler`]. Each call to
/// `step` advances the task's internal state machine by one quantum.
pub trait Task {
    /// Advances the task. Returning [`Step::Yield`] cedes control back
    /// to the scheduler; returning [`Step::Done`] removes the task
    /// from the run queue.
    fn step(&mut self) -> Step;

    /// Whether the task has run. One that has not holds no state bound to a
    /// worker's thread, so it may start on any worker.
    fn started(&self) -> bool {
        true
    }

    /// Gives up the worker placement the task was spawned with, before it
    /// moves to another worker.
    fn release_placement(&mut self) {}

    /// The cohort a parked task waits under at a cancellation point, or 0 when
    /// it waits at none: a cancellation of that cohort wakes it.
    fn waiting_under(&self) -> i64 {
        0
    }

    /// The addresses of the stack frames a suspended task returns through once
    /// it resumes, or an empty range when it keeps none.
    fn live_frames(&self) -> std::ops::Range<usize> {
        0..0
    }
}

impl<F> Task for F
where
    F: FnMut() -> Step,
{
    fn step(&mut self) -> Step {
        self()
    }
}
