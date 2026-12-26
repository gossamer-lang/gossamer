//! Goroutines on slots: a program that hands over a limit word runs each
//! goroutine on a short stack and continues on a large one when it runs low.
//! These run in a process of their own, because handing the word over
//! changes the stack every later goroutine starts on.

#![cfg(all(unix, not(miri), not(asan)))]

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gossamer_coro::{
    Goroutine, SLOT_RESERVE_BYTES, adopt_stack_limit_word, clear_current_yielder,
    current_stack_ptr, on_large_stack, packed_stacks, set_current_yielder, slot_runs_low,
    stack_limit, suspend,
};

thread_local! {
    static LIMIT_WORD: Cell<usize> = const { Cell::new(0) };
}

extern "C" fn limit_word() -> *mut usize {
    LIMIT_WORD.with(Cell::as_ptr)
}

fn program_word() -> usize {
    LIMIT_WORD.with(Cell::get)
}

fn packed() {
    adopt_stack_limit_word(limit_word);
    assert!(packed_stacks());
}

fn run(goroutine: &mut Goroutine) -> bool {
    set_current_yielder(goroutine.yielder_ptr());
    let done = goroutine.resume();
    clear_current_yielder();
    done
}

/// Touches `bytes` of stack below the caller and answers a value that
/// depends on every frame, so none of them is optimised away.
#[inline(never)]
fn recurse(bytes: usize) -> usize {
    let frame = [1u8; 1024];
    let below = if bytes > frame.len() {
        recurse(bytes - frame.len())
    } else {
        0
    };
    below + usize::from(std::hint::black_box(frame)[bytes % frame.len()])
}

#[test]
fn a_goroutine_on_a_slot_sees_its_limit_and_the_worker_sees_none() {
    packed();
    let seen = Arc::new(AtomicUsize::new(0));
    let mirrored = Arc::new(AtomicUsize::new(0));
    let (seen_in, mirrored_in) = (Arc::clone(&seen), Arc::clone(&mirrored));
    let mut goroutine = Goroutine::new(Box::new(move || {
        seen_in.store(stack_limit(), Ordering::Relaxed);
        mirrored_in.store(program_word(), Ordering::Relaxed);
        let room = current_stack_ptr() - stack_limit();
        assert!(
            room > 128 * 1024 && room < 512 * 1024,
            "room on a slot: {room}"
        );
        assert!(!slot_runs_low());
    }));
    assert_eq!(stack_limit(), 0);
    assert!(run(&mut goroutine));
    let limit = seen.load(Ordering::Relaxed);
    assert_ne!(limit, 0);
    assert_eq!(mirrored.load(Ordering::Relaxed), limit);
    assert_eq!(stack_limit(), 0);
    assert_eq!(program_word(), 0);
}

/// Stack a deep call uses, many times what a slot holds. `ThreadSanitizer`
/// keeps a call stack of about 64 thousand frames per thread, so the call
/// stays under that there.
const DEEP_CALL_BYTES: usize = if cfg!(tsan) {
    8 * 1024 * 1024
} else {
    64 * 1024 * 1024
};

#[test]
fn a_deep_call_continues_on_a_large_stack_and_comes_back() {
    packed();
    let answer = Arc::new(AtomicUsize::new(0));
    let answer_in = Arc::clone(&answer);
    let mut goroutine = Goroutine::new(Box::new(move || {
        let slot_limit = stack_limit();
        let deep = on_large_stack(|| {
            assert_eq!(stack_limit(), 0, "nothing continues from a large stack");
            assert_eq!(program_word(), 0);
            // Nested, it runs in place.
            on_large_stack(|| recurse(DEEP_CALL_BYTES))
        });
        assert_eq!(stack_limit(), slot_limit);
        assert_eq!(program_word(), slot_limit);
        answer_in.store(deep, Ordering::Relaxed);
    }));
    assert!(run(&mut goroutine));
    assert_eq!(answer.load(Ordering::Relaxed), DEEP_CALL_BYTES / 1024);
}

// `ThreadSanitizer` keeps a call stack per thread, pushed on each function
// entry and popped on each return. Thousands of frames entered on one thread
// and returned through on another run the second thread's stack out.
#[cfg(not(tsan))]
#[test]
fn a_goroutine_that_waits_on_a_large_stack_resumes_on_another_thread() {
    packed();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let trace_in = Arc::clone(&trace);
    let mut goroutine = Goroutine::new(Box::new(move || {
        let slot_limit = stack_limit();
        let deep = on_large_stack(|| {
            let before = recurse(8 * 1024 * 1024);
            suspend();
            assert_eq!(stack_limit(), 0);
            before + recurse(8 * 1024 * 1024)
        });
        assert_eq!(stack_limit(), slot_limit);
        assert_eq!(program_word(), slot_limit);
        trace_in.lock().unwrap().push(deep);
    }));
    assert!(!run(&mut goroutine));
    assert_eq!(stack_limit(), 0);
    let mut goroutine = std::thread::spawn(move || {
        assert!(run(&mut goroutine));
        assert_eq!(stack_limit(), 0);
        assert_eq!(program_word(), 0);
        goroutine
    })
    .join()
    .unwrap();
    assert!(goroutine.done());
    let _ = &mut goroutine;
    assert_eq!(*trace.lock().unwrap(), vec![16 * 1024]);
}

#[test]
fn a_panic_on_a_large_stack_unwinds_through_the_slot() {
    packed();
    let caught = Arc::new(AtomicUsize::new(0));
    let caught_in = Arc::clone(&caught);
    let mut goroutine = Goroutine::new(Box::new(move || {
        let slot_limit = stack_limit();
        let outcome = std::panic::catch_unwind(|| {
            on_large_stack(|| {
                recurse(1024 * 1024);
                std::panic::resume_unwind(Box::new(7usize));
            })
        });
        assert_eq!(stack_limit(), slot_limit);
        let payload = outcome.expect_err("the panic comes out");
        caught_in.store(*payload.downcast::<usize>().unwrap(), Ordering::Relaxed);
    }));
    assert!(run(&mut goroutine));
    assert_eq!(caught.load(Ordering::Relaxed), 7);
}

#[test]
fn the_runtime_is_told_when_a_slot_runs_low() {
    packed();
    let low = Arc::new(AtomicUsize::new(0));
    let low_in = Arc::clone(&low);
    let mut goroutine = Goroutine::new(Box::new(move || {
        #[inline(never)]
        fn down_to_the_reserve() -> bool {
            let frame = [0u8; 4096];
            if current_stack_ptr() < stack_limit() - SLOT_RESERVE_BYTES / 2 - 8192 {
                return slot_runs_low();
            }
            down_to_the_reserve() && std::hint::black_box(frame)[0] == 0
        }
        low_in.store(usize::from(down_to_the_reserve()), Ordering::Relaxed);
    }));
    assert!(run(&mut goroutine));
    assert_eq!(low.load(Ordering::Relaxed), 1);
}

// A parked goroutine leaves its frames on the thread sanitizer's call stack
// for the thread, which holds far fewer than twenty thousand goroutines' worth.
#[cfg(not(tsan))]
#[test]
fn many_parked_goroutines_share_their_mappings() {
    packed();
    let count = 20_000;
    let mut parked: Vec<Goroutine> = (0..count)
        .map(|_| Goroutine::new(Box::new(suspend)))
        .collect();
    for goroutine in &mut parked {
        assert!(!run(goroutine));
    }
    let mappings =
        std::fs::read_to_string("/proc/self/maps").map_or(0, |maps| maps.lines().count());
    // A stack reserved whole takes two mappings; with guard pages of their
    // own (an older kernel) slots still take no more than that.
    assert!(mappings < 2 * count + 2_000, "mappings: {mappings}");
    for goroutine in &mut parked {
        assert!(run(goroutine));
    }
}
