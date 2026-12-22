//! A global allocator that counts the allocations of each thread.
//!
//! [`count_allocations`] and [`count_allocated_bytes`] measure the allocations of a function on the
//! current thread while [`CountingAllocator`] is the global allocator.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

std::thread_local! {
    /// The number of allocations of the current thread.
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };

    /// The number of bytes of all allocations of the current thread.
    static ALLOCATED_BYTES: Cell<usize> = const { Cell::new(0) };
}

/// The system allocator with a count of the allocations and their bytes of each thread.
pub struct CountingAllocator;

// SAFETY: Every call forwards to the system allocator with the same arguments.
unsafe impl GlobalAlloc for CountingAllocator {
    /// Counts the allocation and allocates with the system allocator.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: The caller upholds the contract of `GlobalAlloc::alloc`.
        unsafe { System.alloc(layout) }
    }

    /// Counts the allocation and allocates zeroed memory with the system allocator.
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: The caller upholds the contract of `GlobalAlloc::alloc_zeroed`.
        unsafe { System.alloc_zeroed(layout) }
    }

    /// Counts the reallocation and reallocates with the system allocator.
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        // SAFETY: The caller upholds the contract of `GlobalAlloc::realloc`.
        unsafe { System.realloc(pointer, layout, new_size) }
    }

    /// Frees the memory with the system allocator without a count.
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: The caller upholds the contract of `GlobalAlloc::dealloc`.
        unsafe { System.dealloc(pointer, layout) }
    }
}

/// The global allocator of the test binary of the crate.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Adds one allocation with a number of bytes to the counts of the current thread.
fn count(size: usize) {
    let _ = ALLOCATIONS.try_with(|allocations| allocations.set(allocations.get() + 1));
    let _ = ALLOCATED_BYTES.try_with(|bytes| bytes.set(bytes.get().wrapping_add(size)));
}

/// Runs a function and returns the number of allocations and reallocations it made on the
/// current thread together with its result.
///
/// Panics when [`CountingAllocator`] is not the global allocator of the binary.
pub fn count_allocations<T>(function: impl FnOnce() -> T) -> (usize, T) {
    assert_counts(|| drop(std::hint::black_box(Box::new(0_u64))));
    let before = ALLOCATIONS.with(Cell::get);
    let result = function();
    let after = ALLOCATIONS.with(Cell::get);
    (after - before, result)
}

/// Runs a function and returns the number of bytes of all allocations it made on the current
/// thread together with its result. A reallocation counts with its complete new size, and freed
/// memory stays in the count.
///
/// Panics when [`CountingAllocator`] is not the global allocator of the binary.
pub fn count_allocated_bytes<T>(function: impl FnOnce() -> T) -> (usize, T) {
    assert_counts(|| drop(std::hint::black_box(Box::new(0_u64))));
    let before = ALLOCATED_BYTES.with(Cell::get);
    let result = function();
    let after = ALLOCATED_BYTES.with(Cell::get);
    (after.wrapping_sub(before), result)
}

/// Runs a probe that makes exactly one allocation and panics when the counter does not count it.
fn assert_counts(probe: impl FnOnce()) {
    let before = ALLOCATIONS.with(Cell::get);
    probe();
    let after = ALLOCATIONS.with(Cell::get);
    assert_eq!(
        after - before,
        1,
        "the allocation counter counts no allocations: CountingAllocator is not the global allocator"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that the count of a function with one box is one and that the result returns.
    #[test]
    fn count_allocations_counts_a_box() {
        let (allocations, value) = count_allocations(|| *std::hint::black_box(Box::new(7_u32)));
        assert_eq!(allocations, 1);
        assert_eq!(value, 7);
    }

    /// Verifies that the count of a function without allocations is zero.
    #[test]
    fn count_allocations_counts_nothing_for_a_function_without_allocations() {
        let (allocations, value) = count_allocations(|| std::hint::black_box(3_u32) + 4);
        assert_eq!(allocations, 0);
        assert_eq!(value, 7);
    }

    /// Verifies that the bytes of an allocation and of a reallocation are counted.
    #[test]
    fn count_allocated_bytes_counts_all_sizes() {
        let (bytes, length) = count_allocated_bytes(|| {
            let mut values = std::hint::black_box(Vec::<u8>::with_capacity(100));
            values.extend_from_slice(&[1; 100]);
            values.reserve_exact(150);
            std::hint::black_box(values).len()
        });
        assert_eq!(bytes, 100 + 250);
        assert_eq!(length, 100);
    }

    /// Verifies that a probe without a counted allocation panics.
    #[test]
    #[should_panic(expected = "the allocation counter counts no allocations")]
    fn a_probe_that_is_not_counted_panics() {
        assert_counts(|| {
            std::hint::black_box(0_u64);
        });
    }
}
