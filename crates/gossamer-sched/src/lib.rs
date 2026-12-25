//! Re-export facade over the M:N scheduler that now lives inside the
//! `gossamer-runtime` crate.
//!
//! The scheduler core (the work-stealing M:N runtime and the netpoller)
//! lives in `gossamer-runtime`, so the static library every compiled
//! Gossamer binary links carries it. This crate gives its dependents
//! (`gossamer-std`, the interpreter, tests) the types under one name.

#![forbid(unsafe_code)]

pub use gossamer_runtime::sched::{
    Gid, Interest, MultiScheduler, MultiStats, OsPoller, ParkReason, PollSource, Poller, Readiness,
    SchedTask, SendTask, Step, Task,
};
