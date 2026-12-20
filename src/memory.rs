//! Kernel heap. A fixed 32 MiB region in .bss for now; replace it with a real
//! physical memory manager (using Limine's memory map) when you get there.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;

use linked_list_allocator::LockedHeap;

pub const HEAP_SIZE: usize = 32 * 1024 * 1024;

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

#[repr(align(4096))]
struct HeapSpace(UnsafeCell<MaybeUninit<[u8; HEAP_SIZE]>>);

unsafe impl Sync for HeapSpace {}

static HEAP: HeapSpace = HeapSpace(UnsafeCell::new(MaybeUninit::uninit()));

/// Must be called once, before anything allocates.
pub fn init_heap() {
    unsafe {
        ALLOCATOR
            .lock()
            .init(HEAP.0.get().cast::<u8>(), HEAP_SIZE);
    }
}
