#![no_main]

mod common;

use ferris_core::book::{fuzzing, InflatePool};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > common::MAX_SECTION_INPUT {
        return;
    }
    let book = fuzzing::section_epub(data);
    let mut storage = common::FuzzStorage::new(
        fuzzing::INPUT_PATH,
        &book,
        data.len().saturating_mul(16).saturating_add(512 * 1024),
    );
    let record_budget = data.len().saturating_mul(8).saturating_add(64 * 1024);
    let mut records = Vec::with_capacity(record_budget);
    let mut pool = InflatePool::new();
    let (result, peak) = common::with_faults(data, || {
        fuzzing::section_decode(&mut storage, &mut pool, &mut records)
    });
    assert!(
        peak <= common::MAX_HEAP_DELTA,
        "heap growth exceeded fuzz budget"
    );
    assert!(
        records.len() <= record_budget,
        "section output exceeded fuzz budget"
    );
    let _ = result;
});
