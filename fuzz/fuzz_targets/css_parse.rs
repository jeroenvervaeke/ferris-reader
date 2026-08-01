#![no_main]

mod common;

use ferris_core::book::fuzzing;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > common::MAX_SECTION_INPUT {
        return;
    }
    let valid = std::str::from_utf8(data).is_ok();
    let mut css = data.to_vec();
    let (preserved, peak) = common::with_faults(data, || fuzzing::css_parse(&mut css));
    assert!(
        peak <= common::MAX_HEAP_DELTA,
        "heap growth exceeded fuzz budget"
    );
    assert_eq!(preserved, !valid || std::str::from_utf8(&css).is_ok());
});
