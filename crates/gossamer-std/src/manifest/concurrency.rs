#![allow(
    unused_imports,
    dead_code,
    unreachable_pub,
    missing_docs,
    clippy::wildcard_imports,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::similar_names,
    clippy::many_single_char_names,
    clippy::items_after_statements,
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::option_if_let_else,
    clippy::match_same_arms,
    clippy::if_not_else,
    clippy::single_match_else,
    clippy::needless_pass_by_value,
    clippy::manual_let_else,
    clippy::redundant_else,
    clippy::collapsible_if,
    clippy::collapsible_else_if,
    clippy::map_unwrap_or,
    clippy::struct_excessive_bools,
    clippy::module_name_repetitions,
    clippy::unnecessary_wraps,
    clippy::large_enum_variant,
    clippy::if_same_then_else,
    clippy::single_match,
    clippy::useless_conversion,
    clippy::needless_borrows_for_generic_args,
    clippy::let_and_return,
    clippy::needless_collect,
    clippy::elidable_lifetime_names,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::missing_const_for_fn,
    clippy::needless_range_loop,
    clippy::ptr_arg,
    clippy::ptr_as_ptr,
    clippy::redundant_closure,
    clippy::redundant_closure_for_method_calls,
    clippy::semicolon_if_nothing_returned,
    clippy::single_call_fn,
    clippy::unused_self,
    clippy::range_plus_one,
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    clippy::cast_ptr_alignment,
    clippy::manual_assert,
    clippy::manual_string_new,
    clippy::match_bool,
    clippy::nonminimal_bool,
    clippy::redundant_pattern_matching,
    clippy::useless_let_if_seq
)]
//! Static manifest of every registered stdlib module.
//! Each stdlib milestone extends this table with
//! the modules it adds. Entries are listed in phase-introduction order
//! so a `gos doc` walk renders modules in the same sequence as the
//! implementation plan.

#![forbid(unsafe_code)]
use crate::registry::{StdItem, StdItemKind, StdModule};

use super::*;

pub const CONTEXT: StdModule = StdModule {
    path: "std::context",
    summary: "Request-scoped cancellation, deadlines, and timeouts.",
    items: &[StdItem {
        name: "Context",
        kind: StdItemKind::Type,
        doc: "Cancellation-aware context handle.",
    }],
};

pub const THREAD: StdModule = StdModule {
    path: "std::thread",
    summary: "OS-thread scheduling hints and CPU introspection; user concurrency uses goroutines, not thread spawning.",
    items: &[
        StdItem {
            name: "yield_now",
            kind: StdItemKind::Function,
            doc: "Hints to the scheduler to switch to another runnable thread.",
        },
        StdItem {
            name: "num_cpus",
            kind: StdItemKind::Function,
            doc: "Returns the number of logical CPUs available.",
        },
    ],
};

pub const SYNC: StdModule = StdModule {
    path: "std::sync",
    summary: "Synchronisation primitives beyond channels. State goroutines share and change together lives in a `MutexCell`; `Mutex` guards code. See https://gossamer-lang.org/docs/stdlib/mutex_cell/.",
    items: &[
        StdItem {
            name: "Pool",
            kind: StdItemKind::Type,
            doc: "Idle values kept for reuse, sharded by worker thread: `Pool::new()`; `get()` answers one from the calling worker's shard, or another's, or `None` when every shard is empty, and `put(v)` returns one to the caller's shard. A pool never drops what it holds, so it suits connections.",
        },
        StdItem {
            name: "Semaphore",
            kind: StdItemKind::Type,
            doc: "A weighted counting semaphore: `Semaphore::new(n)`; `acquire(weight = 1)` waits for that many permits and answers a `Permit`, `try_acquire(weight = 1)` answers `None` at once when they are not free, `size()`. The permits go back when the last reference to the `Permit` goes, so an early `return` or `?` cannot leak one.",
        },
        StdItem {
            name: "Permit",
            kind: StdItemKind::Type,
            doc: "Permits a `Semaphore` handed out, given back when the last reference goes: `weight()`.",
        },
        StdItem {
            name: "Channel",
            kind: StdItemKind::Type,
            doc: "Bidirectional channel handle.",
        },
        StdItem {
            name: "Sender",
            kind: StdItemKind::Type,
            doc: "The sending end of a channel: `send(v)`, `close()`.",
        },
        StdItem {
            name: "Receiver",
            kind: StdItemKind::Type,
            doc: "The receiving end of a channel: `recv() -> Option<T>` waits for a value, `None` once it is closed and drained; `try_recv() -> Option<T>` answers at once, `None` when nothing is queued.",
        },
        StdItem {
            name: "Mutex",
            kind: StdItemKind::Type,
            doc: "Mutual-exclusion lock: `lock()` / `unlock()` around the code it guards. It owns no value; state that goroutines change together belongs in a `MutexCell` (https://gossamer-lang.org/docs/stdlib/mutex_cell/).",
        },
        StdItem {
            name: "RwLock",
            kind: StdItemKind::Type,
            doc: "A value of any type that many goroutines read at once and one at a time writes: `RwLock::new(v)`. `read()` returns a copy and `write(v)` replaces the value. `with_read(|v| ..)` runs the closure while other readers may run too and returns what it returns. `with_write(|mut v| { ..; v })` runs the closure alone and stores what it returns; if the closure panics, the value stays as it was. Use it over `MutexCell` when reads far outnumber writes.",
        },
        StdItem {
            name: "MutexCell",
            kind: StdItemKind::Type,
            doc: "A value of any type several goroutines reach, every write taken under one lock that readers share while no write runs: the place for state that must change together. Build with `MutexCell::new(v)`; read a copy with `get` or read in place with `with`, which other readers may run beside, replace with `set`, and read-modify-write with `update(|mut v| { ..; v })`, which runs the callback on a copy under the lock and stores what it answers only when it returns, so a panic inside leaves the old value and the lock free. `x.set(x.get() + 1)` takes the lock twice and loses a write made in between (`GL0066`). When to use it over `Mutex` and `RwLock`: https://gossamer-lang.org/docs/stdlib/mutex_cell/.",
        },
        StdItem {
            name: "Once",
            kind: StdItemKind::Type,
            doc: "One-shot initialisation latch: `call(f)` runs `f` the first time and answers whether this call ran it.",
        },
        StdItem {
            name: "WaitGroup",
            kind: StdItemKind::Type,
            doc: "Counts goroutines and waits for them to finish: `add(n)`, `done()`, `wait()`, and `wait_ctx(ctx)`, which answers whether the group finished before `ctx` ended.",
        },
        StdItem {
            name: "Barrier",
            kind: StdItemKind::Type,
            doc: "Synchronisation barrier across goroutines: `wait()` returns once every party has arrived.",
        },
        StdItem {
            name: "AtomicI64",
            kind: StdItemKind::Type,
            doc: "Atomic 64-bit signed integer. Build with `AtomicI64::new(v)`; `load()`, `store(v)`, `compare_exchange(current, new)` (stores `new` and answers true when the value was `current`), `fetch_add(v)` and `fetch_sub(v)` (answer the value before the change).",
        },
        StdItem {
            name: "AtomicI32",
            kind: StdItemKind::Type,
            doc: "Atomic 32-bit signed integer. Build with `AtomicI32::new(v)`; `load()`, `store(v)`, `compare_exchange(current, new)` (stores `new` and answers true when the value was `current`), `fetch_add(v)` and `fetch_sub(v)` (answer the value before the change).",
        },
        StdItem {
            name: "AtomicU64",
            kind: StdItemKind::Type,
            doc: "Atomic 64-bit unsigned integer. Build with `AtomicU64::new(v)`; `load()`, `store(v)`, `compare_exchange(current, new)` (stores `new` and answers true when the value was `current`), `fetch_add(v)` and `fetch_sub(v)` (answer the value before the change).",
        },
        StdItem {
            name: "AtomicBool",
            kind: StdItemKind::Type,
            doc: "Atomic boolean. Build with `AtomicBool::new(v)`; `load()`, `store(v)`, `compare_exchange(current, new)` (stores `new` and answers true when the value was `current`).",
        },
        StdItem {
            name: "Map",
            kind: StdItemKind::Type,
            doc: "A map of any key and value types that goroutines share: `sync::Map::new()`, then `insert(k, v)` or `set(k, v)`, `get(k) -> Option<V>` (a copy of the value), `remove(k)`, `contains_key`, `len`, `is_empty`, `keys()`, and `update(k, |v| ..)`, which replaces one value with what the closure returns. Reads run at the same time and each write runs alone; an `update` whose closure panics leaves the map as it was. `sync::Map` with no type arguments maps `String` to `String`.",
        },
        StdItem {
            name: "channel",
            kind: StdItemKind::Function,
            doc: "Creates a typed channel, returning (Sender, Receiver).",
        },
        StdItem {
            name: "channel_unbounded",
            kind: StdItemKind::Function,
            doc: "Creates an explicit unbounded typed channel, returning (Sender, Receiver).",
        },
        StdItem {
            name: "shield",
            kind: StdItemKind::Function,
            doc: "Runs a callable in a cohort exempt from cancellation and answers its value: a cancel landing on an enclosing cohort does not reach the work inside. The shielded region is still counted and still drained.",
        },
        StdItem {
            name: "with_timeout",
            kind: StdItemKind::Function,
            doc: "Runs a callable on a child of a cohort bounded by a millisecond deadline, answering `Ok(value)` when it finished inside the bound and `Err` naming the bound when it did not. Cancellation is cooperative: a child that reaches no cancellation point runs on and is named in the cohort's drain report.",
        },
    ],
};
