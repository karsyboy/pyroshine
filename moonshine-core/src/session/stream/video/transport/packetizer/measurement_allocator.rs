//! Counts this thread's allocations in tests.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
thread_local! {
	static COUNTS: Cell<[usize; 4]> = const { Cell::new([0; 4]) };
}
pub struct MeasuredAllocator;
fn record(index: usize, bytes: usize) {
	COUNTS.with(|counts| {
		let mut c = counts.get();
		c[index] += bytes;
		counts.set(c);
	});
}
// Delegates unchanged to System; thread-local counters require no allocation.
unsafe impl GlobalAlloc for MeasuredAllocator {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		record(0, 1);
		record(1, layout.size());
		unsafe { System.alloc(layout) }
	}
	unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
		record(0, 1);
		record(1, layout.size());
		unsafe { System.alloc_zeroed(layout) }
	}
	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		unsafe { System.dealloc(ptr, layout) }
	}
	unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
		record(0, 1);
		record(1, size);
		record(2, layout.size());
		unsafe { System.realloc(ptr, layout, size) }
	}
}
#[global_allocator]
static ALLOCATOR: MeasuredAllocator = MeasuredAllocator;
pub fn reset() {
	COUNTS.with(|c| c.set([0; 4]));
}
pub fn counts() -> [usize; 4] {
	COUNTS.with(Cell::get)
}
