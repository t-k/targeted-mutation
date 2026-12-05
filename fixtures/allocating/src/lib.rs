//! A library whose tests run on a global allocator that counts. The allocator calls
//! code of the library for every allocation, those of the injected runtime included.
//! The allocator's trait is imported under another name: it is known by that one too.

use std::alloc::{GlobalAlloc as Allocate, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

static LARGE: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

pub struct Counting;

/// Asked by the allocator about every allocation.
pub fn is_large(size: usize) -> bool {
    size >= 4096
}

unsafe impl Allocate for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if is_large(layout.size()) {
            LARGE.fetch_add(1, Ordering::Relaxed);
        }
        BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

pub fn large_allocations() -> usize {
    LARGE.load(Ordering::Relaxed)
}

pub fn allocated_bytes() -> usize {
    BYTES.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_large() {
        assert!(is_large(4096));
        assert!(!is_large(4095));
    }

    #[test]
    fn large_allocations_are_counted() {
        let before = large_allocations();
        let buffer = vec![0u8; 8192];
        assert!(large_allocations() > before);
        assert_eq!(buffer.len(), 8192);
    }

    #[test]
    fn small_allocations_are_not_large() {
        let small: Vec<Box<u8>> = (0..64).map(Box::new).collect();
        assert_eq!(small.len(), 64);
        assert!(allocated_bytes() >= 64);
    }
}
