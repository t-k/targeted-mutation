//! One test per row of `tests/data/fork-child-probes.pict.tsv` (in the repository of
//! targeted-mutation): `child_<table>_<used before the fork>_<new site>`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use fork_allocator::*;

/// Set in the child only: the parent's memory is not shared after the fork.
static IN_CHILD: AtomicBool = AtomicBool::new(false);

/// An allocator that must not be used between `fork` and `exec`, as one that takes a lock
/// a thread of the parent may hold. The child ends with 77 if it is.
struct ForkUnsafe;

unsafe impl GlobalAlloc for ForkUnsafe {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if IN_CHILD.load(Ordering::Relaxed) {
            extern "C" {
                fn _exit(code: i32) -> !;
            }
            _exit(77)
        }
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: ForkUnsafe = ForkUnsafe;

/// Starts `true` with `hook` run in the child before the `exec`; whether the child got there.
fn in_child(hook: fn()) -> bool {
    assert_eq!(std::thread::spawn(|| warm(7)).join().unwrap(), 7);
    let mut command = Command::new("true");
    // SAFETY: the hook runs the code under test, which allocates nothing itself.
    unsafe {
        command.pre_exec(move || {
            IN_CHILD.store(true, Ordering::Relaxed);
            hook();
            IN_CHILD.store(false, Ordering::Relaxed);
            Ok(())
        });
    }
    command.status().unwrap().success()
}

fn used_compare() {
    assert!(compare_low(4));
}

fn used_bits() {
    bits_low(&Cell::new(0));
}

fn used_cast() {
    assert_eq!(cast_low(4), 5);
}

#[test]
fn child_compare_used_new() {
    used_compare();
    assert!(in_child(|| {
        compare_high(4);
    }));
}

#[test]
fn child_compare_used_old() {
    used_compare();
    assert!(in_child(|| {
        compare_low(4);
    }));
}

#[test]
fn child_compare_unused_new() {
    assert!(in_child(|| {
        compare_high(4);
    }));
}

#[test]
fn child_bits_used_new() {
    used_bits();
    assert!(in_child(|| bits_high(&Cell::new(0))));
}

#[test]
fn child_bits_used_old() {
    used_bits();
    assert!(in_child(|| bits_low(&Cell::new(0))));
}

#[test]
fn child_bits_unused_new() {
    assert!(in_child(|| bits_high(&Cell::new(0))));
}

#[test]
fn child_cast_used_new() {
    used_cast();
    assert!(in_child(|| {
        cast_high(4);
    }));
}

#[test]
fn child_cast_used_old() {
    used_cast();
    assert!(in_child(|| {
        cast_low(4);
    }));
}

#[test]
fn child_cast_unused_new() {
    assert!(in_child(|| {
        cast_high(4);
    }));
}

/// What the parent runs, pinned down.
#[test]
fn values() {
    assert!(compare_low(4) && !compare_low(3));
    assert!(compare_high(4) && !compare_high(3));
    assert_eq!((cast_low(4), cast_low(5)), (5, 4));
    assert_eq!((cast_high(4), cast_high(5)), (5, 4));
    let seen = Cell::new(0);
    bits_low(&seen);
    assert_eq!(seen.get(), 1);
    let seen = Cell::new(0);
    bits_high(&seen);
    assert_eq!(seen.get(), 1);
}
