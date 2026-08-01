#![no_main]

mod common;

use ferris_core::book::fuzzing;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > common::MAX_SECTION_INPUT {
        return;
    }
    let reference = std::str::from_utf8(data).ok();
    let mut output = Vec::with_capacity(data.len());
    let (complete, peak) = common::with_faults(data, || {
        fuzzing::utf8_feed(data, data.len() as u64, &mut output)
    });
    assert!(
        peak <= common::MAX_HEAP_DELTA,
        "heap growth exceeded fuzz budget"
    );
    if complete {
        let Some(reference) = reference else {
            return;
        };
        assert_eq!(
            output,
            reference.as_bytes(),
            "UTF-8 seam changed valid input"
        );
    }
});
