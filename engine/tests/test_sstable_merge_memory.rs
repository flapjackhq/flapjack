//! Long raw filter values must not leave a whole record allocation behind per block.
use sstable::{SSTable, VoidSSTable};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct TrackedAllocator;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn allocated(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for TrackedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe {
            System.dealloc(ptr, layout);
        }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            if size >= layout.size() {
                allocated(size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - size, Ordering::Relaxed);
            }
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: TrackedAllocator = TrackedAllocator;

#[test]
fn sstable_writer_keeps_long_boundary_allocations_bounded() {
    const KEY_BYTES: usize = 64 * 1024;
    // The sink discards serialized bytes: this measures the SSTable writer,
    // not an output Vec or a collection of source records. One key is reused.
    let mut key = vec![b'x'; KEY_BYTES];
    for blocks in [512u32, 4096] {
        let baseline = LIVE.load(Ordering::Relaxed);
        PEAK.store(baseline, Ordering::Relaxed);
        let mut writer = VoidSSTable::writer(std::io::sink());
        for i in 0..blocks {
            key[..4].copy_from_slice(&i.to_be_bytes());
            writer.insert(&key, &()).unwrap();
        }
        writer.finish().unwrap();
        let growth = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
        println!("keys={blocks} key_bytes={KEY_BYTES} peak_live_rust_growth={growth}");
        assert!(
            growth < 16 * 1024 * 1024,
            "shortened dictionary boundaries retained long record buffers: {growth} bytes"
        );
    }
}
