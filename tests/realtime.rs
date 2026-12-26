//! The audio callback must never allocate: an allocation can wait on a lock another thread holds.
use audio_sender::audio::playout::{playout, PlayoutShared};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

thread_local!(static COUNT: Cell<Option<u32>> = const { Cell::new(None) });

struct Counting;

fn count() {
    let _ = COUNT.try_with(|c| c.set(c.get().map(|n| n + 1)));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count();
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn audio_callback_never_allocates_or_frees() {
    let shared = Arc::new(PlayoutShared::new(3.0, 40.0));
    let (mut writer, mut out) = playout(shared.clone(), 44_100);
    let block = [0.1f32; 960];
    let mut buf = [0f32; 441 * 2];
    COUNT.set(Some(0));
    // Normal play, an underrun, an overflow, a restart and an outage, over and over.
    for i in 0..5_000u64 {
        let t = i * 10_000;
        match i % 500 {
            100..=101 | 400..=430 => {}
            102 | 200 => {
                for _ in 0..if i % 500 == 102 { 3 } else { 20 } {
                    writer.write(&block, t, Some(t as i64));
                }
            }
            300 => {
                writer.restart();
                writer.write(&block, t, None);
            }
            _ => {
                writer.write(&block, t, Some(t as i64));
            }
        }
        out.render(&mut buf, 2, t + 2_000, 0);
    }
    let allocations = COUNT.replace(None).unwrap();
    let s = shared.stats();
    assert!(s.underruns > 0 && s.outages > 0 && s.trims > 0, "paths not exercised: {s:?}");
    assert_eq!(allocations, 0);
}
