//! Publication digests must stream file bytes: hashing a tree may not hold a
//! buffer proportional to any file in it (a 3 GB index once peaked at 3 GB).
use flapjack::index::manager::publication::{
    canonical_tenant_tree_digest, TantivyManagedInventory,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::path::PathBuf;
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
fn tree_digest_peak_allocation_does_not_grow_with_file_size() {
    const FILE_BYTES: usize = 300 * 1024 * 1024;
    const CHUNK_BYTES: usize = 1024 * 1024;
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().join("tree");
    std::fs::create_dir_all(&root).unwrap();
    let large = root.join("large.bin");
    {
        // Written in non-zero chunks so the bytes really come off the disk.
        let chunk: Vec<u8> = (0..CHUNK_BYTES).map(|i| (i % 251) as u8).collect();
        let mut file = std::fs::File::create(&large).unwrap();
        for _ in 0..(FILE_BYTES / CHUNK_BYTES) {
            file.write_all(&chunk).unwrap();
        }
        file.sync_all().unwrap();
    }
    let inventory = TantivyManagedInventory::new([PathBuf::from("large.bin")]).unwrap();

    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let digest = canonical_tenant_tree_digest(&root, &inventory).unwrap();
    let growth = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    std::fs::remove_file(&large).unwrap();

    println!("file_bytes={FILE_BYTES} peak_live_rust_growth={growth}");
    assert!(digest.as_str().starts_with("sha256:"));
    assert!(
        growth < 8 * 1024 * 1024,
        "hashing a {FILE_BYTES}-byte file allocated {growth} bytes at peak"
    );
}
