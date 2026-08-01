#![no_main]

mod common;

use ferris_core::book::{fuzzing, InflatePool};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > common::MAX_EPUB_INPUT {
        return;
    }
    let mut storage = common::FuzzStorage::new(
        fuzzing::INPUT_PATH,
        data,
        data.len().saturating_mul(8).saturating_add(256 * 1024),
    );
    let mut pool = InflatePool::new();
    let (_, peak) = common::with_faults(data, || fuzzing::epub_open(&mut storage, &mut pool));
    assert!(
        peak <= common::MAX_HEAP_DELTA,
        "heap growth exceeded fuzz budget"
    );
});
