//! Offline Recorder microbenchmark, matching pinned payload sizes and batches.
use nib::sandbox::record::Recorder;
use ring::digest::{SHA256, digest};
use serde_json::json;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Instant,
};

struct Counted;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static RESIZES: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: Counted = Counted;

// Count actual global Rust allocator operations, not estimates from capacities.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            ALLOCS.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size(), Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
    }
    unsafe fn realloc(&self, p: *mut u8, old: Layout, size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(p, old, size) };
        if !p.is_null() {
            RESIZES.fetch_add(1, Relaxed);
        }
        p
    }
}

fn counts() -> [usize; 3] {
    [
        ALLOCS.load(Relaxed),
        BYTES.load(Relaxed),
        RESIZES.load(Relaxed),
    ]
}

fn main() {
    let smoke = std::env::args().any(|arg| arg == "--smoke");
    for size in [128, 1024 * 1024] {
        for enabled in [true, false] {
            for duplicate in [false, true] {
                for cold in [false, true] {
                    let mut recorder = Recorder::new(enabled);
                    let mut payload = "x".repeat(size);
                    let calls = if size == 128 { 64 } else { 8 };
                    let batches = if smoke {
                        2
                    } else if size == 128 {
                        2000
                    } else {
                        30
                    };
                    let (mut elapsed, mut recorded_bytes) = (0, 0);
                    let mut totals = [0; 3];
                    for batch in 0..=batches {
                        recorder.begin(1, 0);
                        recorder.reset_seen(cold);
                        let before = counts();
                        let start = Instant::now();
                        for index in 0..calls {
                            let pair = if duplicate {
                                *b"xx"
                            } else {
                                [b'A' + (index % 26) as u8, b'A' + (index / 26) as u8]
                            };
                            payload.replace_range(..2, std::str::from_utf8(&pair).unwrap());
                            recorder.capture(
                                index,
                                "read",
                                r#"{"path":"fixture"}"#,
                                true,
                                &payload,
                            );
                        }
                        let ns = start.elapsed().as_nanos();
                        let after = counts();
                        assert!(!enabled || recorder.enabled() && recorder.count() == calls);
                        if batch > 0 {
                            elapsed += ns;
                            recorded_bytes += recorder.rows().len();
                            for i in 0..3 {
                                totals[i] += after[i] - before[i];
                            }
                        }
                    }
                    let hash = digest(&SHA256, recorder.rows())
                        .as_ref()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>();
                    println!(
                        "{}",
                        json!({"size":size,"enabled":enabled,"duplicate":duplicate,"cold":cold,"calls":batches*calls,"ns":elapsed,
                        "allocations":totals[0],"allocated_bytes":totals[1],"resizes":totals[2],"recorded_bytes":recorded_bytes,"buffer_sha256":hash})
                    );
                }
            }
        }
    }
}
