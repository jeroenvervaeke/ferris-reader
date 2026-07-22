//! Deterministic TTFR I/O-shape regression for the real image-bearing corpus.

use ferris_core::doc::structured::section_position;
use ferris_core::state_paths::PROGRESS_PATH;
use ferris_emulator::{
    CountingStorage, DeviceProfile, Emulator, LatencyModel, MemoryStorage, StorageMetrics,
};
use ferris_hal::Button;

const BOOK: &str = "/pg30155-images.epub";
const EPUB: &[u8] = include_bytes!("../../../testdata/books/pg30155-images.epub");

#[test]
fn cold_mid_book_restore_has_pinned_readable_and_complete_io_shape() {
    let store = MemoryStorage::new();
    store.seed(BOOK, EPUB);
    store.seed(
        PROGRESS_PATH,
        format!("{}.0 {BOOK}\n", section_position(21, 3_081)).as_bytes(),
    );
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
            read_file_calls: 14,
            read_file_bytes: 131,
            read_at_calls: 26,
            read_at_bytes: 24_543,
            len_calls: 3,
            write_file_calls: 5,
            write_file_bytes: 3_534,
            append_file_calls: 1,
            append_file_bytes: 971,
            create_dir_calls: 5,
            remove_file_calls: 1,
            read_us: 56_750,
            write_us: 24_000,
            metadata_us: 18_000,
            ..StorageMetrics::default()
        },
        "TTFR-readable I/O shape changed"
    );
    assert_eq!(
        complete,
        StorageMetrics {
            read_file_calls: 23,
            read_file_bytes: 5_537,
            read_at_calls: 32,
            read_at_bytes: 38_770,
            len_calls: 12,
            write_file_calls: 6,
            write_file_bytes: 8_940,
            append_file_calls: 1,
            append_file_bytes: 971,
            create_dir_calls: 5,
            remove_file_calls: 1,
            read_us: 82_000,
            write_us: 37_000,
            metadata_us: 36_000,
            ..StorageMetrics::default()
        },
        "TTFR-complete I/O shape changed"
    );
}
