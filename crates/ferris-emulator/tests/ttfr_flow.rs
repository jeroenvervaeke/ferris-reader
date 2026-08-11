//! Deterministic TTFR I/O-shape regression for the real image-bearing corpus.

use ferris_core::doc::structured::section_position;
use ferris_core::progress::Progress;
use ferris_emulator::{
    CountingStorage, DeviceProfile, Emulator, LatencyModel, MemoryStorage, PacedEmulator,
    StorageMetrics,
};
use ferris_hal::Button;

const BOOK: &str = "/pg30155-images.epub";
const EPUB: &[u8] = include_bytes!("../../../testdata/books/pg30155-images.epub");

#[test]
fn cold_mid_book_restore_has_pinned_readable_and_complete_io_shape() {
    let store = MemoryStorage::new();
    store.seed(BOOK, EPUB);
    let mut progress = Progress::default();
    progress.set(
        BOOK,
        ferris_core::doc::Position {
            block: section_position(21, 3_081),
            within: 0,
        },
    );
    progress
        .save(&mut store.clone())
        .expect("seed current-format bookmark");
    let counted = CountingStorage::new(store, LatencyModel::X3_SD);
    let probe = counted.probe();
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(counted));
    emu.finish_boot();
    emu.press(Button::Confirm);

    probe.reset();
    emu.press(Button::Confirm);
    let readable = loop {
        if emu.reader_page_state().is_some_and(|s| s.readable()) {
            break probe.snapshot();
        }
        assert!(emu.step_background(), "restored text must land");
    };
    let readable_state = emu.reader_page_state().unwrap();
    assert_eq!(
        readable_state.images, 1,
        "bookmark must remain image-bearing"
    );
    assert_eq!(
        readable_state.missing_images, 1,
        "readable must precede image completion"
    );

    let complete = loop {
        if emu.reader_page_state().is_some_and(|s| s.complete()) {
            break probe.snapshot();
        }
        assert!(emu.step_background(), "restored image must land");
    };

    assert_eq!(
        readable,
        StorageMetrics {
            read_file_calls: 10,
            read_file_bytes: 106,
            read_at_calls: 22,
            read_at_bytes: 20_766,
            len_calls: 4,
            write_file_calls: 5,
            write_file_bytes: 4_506,
            create_dir_calls: 5,
            remove_file_calls: 1,
            read_us: 46_000,
            write_us: 22_000,
            metadata_us: 20_000,
            ..StorageMetrics::default()
        },
        "TTFR-readable I/O shape changed"
    );
    assert_eq!(
        complete,
        StorageMetrics {
            read_file_calls: 19,
            read_file_bytes: 5_512,
            read_at_calls: 26,
            read_at_bytes: 34_896,
            len_calls: 13,
            write_file_calls: 7,
            write_file_bytes: 9_932,
            create_dir_calls: 5,
            remove_file_calls: 1,
            read_us: 68_750,
            write_us: 38_000,
            metadata_us: 38_000,
            ..StorageMetrics::default()
        },
        "TTFR-complete I/O shape changed"
    );
}

#[test]
fn warm_mid_book_restore_streams_the_visible_image_for_first_present() {
    let store = MemoryStorage::new();
    store.seed(BOOK, EPUB);
    let mut progress = Progress::default();
    progress.set(
        BOOK,
        ferris_core::doc::Position {
            block: section_position(21, 3_081),
            within: 0,
        },
    );
    progress
        .save(&mut store.clone())
        .expect("seed current-format bookmark");
    let counted = CountingStorage::new(store, LatencyModel::X3_SD);
    let probe = counted.probe();
    let mut emu = Emulator::with_storage(DeviceProfile::x3(), Box::new(counted));
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    emu.run_background_to_idle();
    emu.press(Button::Back);
    let mut emu = PacedEmulator::new(emu);

    probe.reset();
    emu.press(Button::Confirm);
    emu.step_background();
    let used = probe.snapshot();

    emu.advance_ms(ferris_core::present::RENDER_DEBOUNCE_MS);
    assert!(
        emu.reader_page_state().is_some_and(|page| page.complete()),
        "the warm restored page must be complete on its first present"
    );
    assert!(
        used.read_file_bytes + used.read_at_bytes < 64 * 1024,
        "first present eagerly read a full resident image: {used:?}"
    );
}
