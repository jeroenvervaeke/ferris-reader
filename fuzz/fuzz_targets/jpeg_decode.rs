#![no_main]

mod common;

use ferris_core::book::{image, InflatePool};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > common::MAX_IMAGE_INPUT || !data.starts_with(&[0xFF, 0xD8]) {
        return;
    }
    let budget = data
        .len()
        .saturating_mul(16)
        .saturating_add(2 * 1024 * 1024);
    let mut storage = common::FuzzStorage::new("/input", data, budget);
    let mut pool = InflatePool::new();
    let path = String::from("/output.fim");
    let source = image::Source::File {
        path: String::from("/input"),
        offset: 0,
        len: data.len() as u64,
    };
    let (result, peak) =
        common::with_faults(data, || decode(source, &mut storage, &mut pool, &path));
    assert!(
        peak <= common::MAX_HEAP_DELTA,
        "heap growth exceeded fuzz budget"
    );
    assert!(
        storage.written() <= budget,
        "image output exceeded fuzz budget"
    );
    let _ = result;
});

fn decode(
    source: image::Source,
    storage: &mut common::FuzzStorage,
    pool: &mut InflatePool,
    path: &str,
) -> Result<(), image::ImageError> {
    let mut build = image::ImageBuild::new(source, storage, 480, path, pool)?;
    loop {
        match build.step(storage, pool)? {
            ferris_core::book::StepState::More => {}
            ferris_core::book::StepState::Done => {
                build.reclaim(pool);
                return Ok(());
            }
        }
    }
}
