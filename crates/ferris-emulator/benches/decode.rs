//! Time-to-first-restored-page benchmarks through the real application core
//! (boot → library → reader → background decode → panel present).
//!
//! The corpus is Project Gutenberg #30155 with its 61 JPEGs. The bookmark is
//! page 180/397 under the X3 layout: section 21, 3,081 cache bytes into the
//! section, on a page containing both prose and an image. This is deliberately
//! neither a section boundary nor a text-only synthetic happy path.
//!
//! Each scenario has two views:
//! - `host`: actual CPU time on this machine;
//! - `x3_sd_model`: deterministic storage latency plus emulated panel-busy
//!   time. No sleeps are involved, so call/byte changes remain reproducible.
//!
//! Run: `cargo bench -p ferris-emulator --bench decode`

use std::time::Duration;

use criterion::{black_box, criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion};

use ferris_core::doc::structured::section_position;
use ferris_core::progress::Progress;
use ferris_core::state_paths::PROGRESS_PATH;
use ferris_emulator::{
    CountingStorage, DeviceProfile, Emulator, LatencyModel, MemoryStorage, StorageMetrics,
};
use ferris_hal::Button;

#[path = "../tests/common/mod.rs"]
mod common;

const BOOK: &str = "/pg30155-images.epub";
const EPUB: &[u8] = include_bytes!("../../../testdata/books/pg30155-images.epub");
const LARGE_BOOK: &str = "/large-single-section.epub";
const MANY_IMAGES_BOOK: &str = "/many-images.epub";

/// Page 180/397 in the checked-in fixture under the X3/default-font layout.
fn mid_book_position() -> u64 {
    section_position(21, 3_081)
}

#[derive(Clone, Copy)]
enum Milestone {
    Content,
    Readable,
    Complete,
}

struct Run {
    storage: StorageMetrics,
    panel_us: u64,
}

impl Run {
    fn modelled_us(&self) -> u64 {
        self.storage.total_us().saturating_add(self.panel_us)
    }
}

fn fixture(resume: bool) -> MemoryStorage {
    let store = MemoryStorage::new();
    store.seed(BOOK, EPUB);
    if resume {
        seed_current_position(&store, BOOK, mid_book_position());
    }
    store
}

/// A >500 KiB single XHTML section with repeated visible images throughout.
/// The restore target is 400 KiB into the emitted cache, forcing a late
/// in-section cold restore instead of merely seeking to a section boundary.
fn large_section_fixture() -> MemoryStorage {
    let para = "The measured restore must cross enough compressed prose to expose fixed SD \
        latency, archive reads, inflate work, cache batching, and page layout before this \
        deliberately late bookmark can become readable. ";
    let mut body = String::with_capacity(700 * 1024);
    let mut prefix = Vec::new();
    let mut target = 0;
    for i in 0..3_200 {
        if i == 2_400 {
            target = prefix.len() as u64;
        }
        body.push_str("<p>");
        body.push_str("<img src=\"target.png\"/>");
        body.push_str(para);
        body.push_str(para);
        body.push_str("</p>");
        ferris_core::doc::structured::write_image(
            &mut prefix,
            ferris_core::doc::ImageRef {
                id: ferris_core::doc::ImageId::NONE,
                width: 0,
                height: 0,
            },
        )
        .expect("image record");
        ferris_core::doc::structured::write_paragraph(
            &mut prefix,
            &format!("{para}{para}"),
            &[],
            &[],
            false,
        )
        .expect("paragraph record");
    }
    assert!(body.len() > 500 * 1024);
    assert!(target > 400 * 1024, "late target must exceed 400 KiB");
    let image = common::four_tone_png(32, 32);
    let epub =
        common::epub_bytes_deflated_with_images(&[("large", &body)], &[("target.png", &image)]);
    let store = MemoryStorage::new();
    store.seed(LARGE_BOOK, &epub);
    seed_current_position(&store, LARGE_BOOK, section_position(0, target));
    store
}

/// Central-directory and image lookup stress: the visible image is the last
/// of 2,050 archive image entries, beyond the old 2,048-entry assumption.
fn many_image_archive_fixture() -> MemoryStorage {
    const IMAGE_COUNT: usize = 2_050;
    let image = common::four_tone_png(8, 8);
    let names: Vec<_> = (0..IMAGE_COUNT)
        .map(|n| format!("image-{n:04}.png"))
        .collect();
    let images: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), image.as_slice()))
        .collect();
    let body = format!(
        "<p>Archive lookup beyond two thousand images. <img src=\"{}\"/></p>",
        names.last().expect("at least one image")
    );
    let epub = common::epub_bytes_with_images(&[("many", &body)], &images);
    let store = MemoryStorage::new();
    store.seed(MANY_IMAGES_BOOK, &epub);
    seed_current_position(&store, MANY_IMAGES_BOOK, section_position(0, 1));
    store
}

fn seed_current_position(store: &MemoryStorage, book: &str, block: u64) {
    let mut progress = Progress::default();
    progress.set(book, ferris_core::doc::Position { block, within: 0 });
    let mut storage = store.clone();
    progress.save(&mut storage).expect("seed progress");
}

/// A tagged bookmark whose section exists but whose local cache offset is far
/// beyond it. The restore must finish the target section, snap to a valid
/// record, and still reach readable pixels.
fn stale_bookmark_fixture() -> MemoryStorage {
    let store = fixture(false);
    let line = format!("{}.0 {BOOK}\n", section_position(21, u32::MAX as u64 - 127));
    store.seed(PROGRESS_PATH, line.as_bytes());
    store
}

/// Build the valid-complete-cache scenario once; Criterion forks this snapshot
/// outside each timed iteration.
fn complete_cache_fixture() -> MemoryStorage {
    let store = fixture(true);
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(store.clone()));
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    emu.run_background_to_idle();
    let state = emu.reader_page_state().expect("reader page");
    assert!(
        state.complete(),
        "complete cache setup must settle the page"
    );
    assert_eq!(state.images, 1, "the bookmark must stay image-bearing");
    emu.press(Button::Back);
    store
}

/// Start timing immediately before Confirm is accepted, then stop only when
/// the requested state has been presented by the emulated panel.
fn run(store: MemoryStorage, milestone: Milestone, expect_image: bool) -> Run {
    let counted = CountingStorage::new(store, LatencyModel::X3_SD);
    let probe = counted.probe();
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(counted));
    emu.finish_boot();
    emu.press(Button::Confirm); // Library

    probe.reset();
    let panel_before = emu.display_busy_ms();
    emu.press(Button::Confirm); // selected book -> Reader
    loop {
        if let Some(state) = emu.reader_page_state() {
            let reached = match milestone {
                Milestone::Content => {
                    state.restored && (state.text_present || state.images > state.missing_images)
                }
                Milestone::Readable => state.readable(),
                Milestone::Complete => state.complete(),
            };
            if reached {
                if expect_image {
                    assert!(state.images > 0, "restore target must contain an image");
                }
                break;
            }
        }
        assert!(emu.step_background(), "TTFR milestone must be reachable");
    }

    Run {
        storage: probe.snapshot(),
        panel_us: u64::from(emu.display_busy_ms() - panel_before) * 1_000,
    }
}

fn wall_benchmark(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    name: &str,
    baseline: &MemoryStorage,
    milestone: Milestone,
    expect_image: bool,
) {
    group.bench_with_input(BenchmarkId::new(name, "host"), baseline, |b, baseline| {
        b.iter_batched(
            || baseline.fork(),
            |store| black_box(run(store, milestone, expect_image)),
            BatchSize::SmallInput,
        );
    });
}

fn model_benchmark(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    name: &str,
    baseline: &MemoryStorage,
    milestone: Milestone,
    expect_image: bool,
) {
    group.bench_with_input(
        BenchmarkId::new(name, "x3_sd_model"),
        baseline,
        |b, baseline| {
            b.iter_custom(|iterations| {
                let total_us = (0..iterations)
                    .map(|_| run(baseline.fork(), milestone, expect_image).modelled_us())
                    .fold(0u64, u64::saturating_add);
                Duration::from_micros(total_us)
            });
        },
    );
}

fn benches(c: &mut Criterion) {
    let fresh = fixture(false);
    let cold_restore = fixture(true);
    let complete_cache = complete_cache_fixture();
    let large_section = large_section_fixture();
    let many_images = many_image_archive_fixture();
    let stale_bookmark = stale_bookmark_fixture();
    let mut group = c.benchmark_group("ttfr_pg30155_mid_book");
    group.sample_size(10);

    wall_benchmark(
        &mut group,
        "fresh_cold_content",
        &fresh,
        Milestone::Content,
        false,
    );
    model_benchmark(
        &mut group,
        "fresh_cold_content",
        &fresh,
        Milestone::Content,
        false,
    );
    wall_benchmark(
        &mut group,
        "restore_cold_readable",
        &cold_restore,
        Milestone::Readable,
        true,
    );
    model_benchmark(
        &mut group,
        "restore_cold_readable",
        &cold_restore,
        Milestone::Readable,
        true,
    );
    wall_benchmark(
        &mut group,
        "restore_cold_complete",
        &cold_restore,
        Milestone::Complete,
        true,
    );
    model_benchmark(
        &mut group,
        "restore_cold_complete",
        &cold_restore,
        Milestone::Complete,
        true,
    );
    wall_benchmark(
        &mut group,
        "restore_cached_complete",
        &complete_cache,
        Milestone::Complete,
        true,
    );
    model_benchmark(
        &mut group,
        "restore_cached_complete",
        &complete_cache,
        Milestone::Complete,
        true,
    );
    group.finish();

    let mut group = c.benchmark_group("ttfr_large_single_section_late");
    group.sample_size(10);
    wall_benchmark(
        &mut group,
        "restore_cold_readable",
        &large_section,
        Milestone::Readable,
        true,
    );
    model_benchmark(
        &mut group,
        "restore_cold_readable",
        &large_section,
        Milestone::Readable,
        true,
    );
    wall_benchmark(
        &mut group,
        "restore_cold_complete",
        &large_section,
        Milestone::Complete,
        true,
    );
    model_benchmark(
        &mut group,
        "restore_cold_complete",
        &large_section,
        Milestone::Complete,
        true,
    );
    group.finish();

    let mut group = c.benchmark_group("ttfr_restore_fallbacks");
    group.sample_size(10);
    wall_benchmark(
        &mut group,
        "stale_local_offset_readable",
        &stale_bookmark,
        Milestone::Readable,
        false,
    );
    model_benchmark(
        &mut group,
        "stale_local_offset_readable",
        &stale_bookmark,
        Milestone::Readable,
        false,
    );
    wall_benchmark(
        &mut group,
        "archive_2050_images_complete",
        &many_images,
        Milestone::Complete,
        true,
    );
    model_benchmark(
        &mut group,
        "archive_2050_images_complete",
        &many_images,
        Milestone::Complete,
        true,
    );
    group.finish();
}

criterion_group!(decode, benches);
criterion_main!(decode);
