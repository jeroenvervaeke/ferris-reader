//! EPUB decode & deep-restore benchmarks, driven through the real application
//! core (boot → library → reader), exactly the way the firmware runs it.
//!
//! The headline number is `open_restore_deep` vs `decode_full_book`: restoring
//! a saved place deep in a book used to cost a full sequential decode of every
//! section before it (the whole book, for a place near the end); the targeted
//! decoder brings the saved place's *section* in first, so the restore costs
//! one section no matter how deep the place is. `open_fresh` is the reference
//! cost of opening a never-read book (decode of the first readable flush).
//!
//! Run: `cargo bench -p ferris-emulator --bench decode`

use criterion::{black_box, criterion_group, criterion_main, Criterion};

use ferris_core::doc::structured::section_position;
use ferris_core::render::Element;
use ferris_core::state_paths::PROGRESS_PATH;
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::Button;

#[path = "../tests/common/mod.rs"]
mod common;

/// Spine sections in the benchmark book. The restore target sits at the 26th,
/// so the sequential-vs-targeted gap is ~25 sections' worth of decode.
const SECTIONS: usize = 30;

/// The saved place: start of section 25, deep in the book.
const DEEP_SECTION: usize = 25;

const BOOK: &str = "/bench.epub";

/// A book of realistic prose: `SECTIONS` chapters, each a few KB of paragraphs
/// with the smart punctuation real books carry.
fn bench_epub() -> Vec<u8> {
    let para = "The morning’s light fell across the harbour — grey, uncertain — while the \
        crowd murmured about the “new order” and its many promises… a hundred small doubts, \
        each of them unspoken, drifting between the shuttered stalls like coal smoke. ";
    let bodies: Vec<String> = (0..SECTIONS)
        .map(|n| {
            (0..12)
                .map(|i| format!("<p>Chapter {n}, paragraph {i}. {para}</p>"))
                .collect()
        })
        .collect();
    let sections: Vec<(&str, &str)> = bodies.iter().map(|b| ("s", b.as_str())).collect();
    common::epub_bytes(&sections)
}

/// A fresh storage holding the book — and, optionally, a saved reading place at
/// the start of `DEEP_SECTION` (the section-encoded position the reader
/// persists). No cache: every open decodes from scratch, the worst case the
/// user meets after a fresh install or a `CACHE_FORMAT` bump.
fn storage(epub: &[u8], deep_place: bool) -> MemoryStorage {
    let store = MemoryStorage::new();
    store.seed(BOOK, epub);
    if deep_place {
        let line = format!("{}.0 {}\n", section_position(DEEP_SECTION, 0), BOOK);
        store.seed(PROGRESS_PATH, line.as_bytes());
    }
    store
}

/// Boot the device and open the single book from the library.
fn open_book(store: MemoryStorage) -> Emulator {
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
    emu.finish_boot();
    emu.press(Button::Confirm); // Library
    emu.press(Button::Confirm); // the one book -> reader
    emu
}

/// Whether the reader is still parked waiting for the saved place ("Restoring
/// your place — N%" on the glass).
fn restoring(emu: &Emulator) -> bool {
    emu.scene()
        .iter()
        .any(|e| matches!(e, Element::Text { text, .. } if text.contains("Restoring")))
}

fn benches(c: &mut Criterion) {
    let epub = bench_epub();

    // Opening a never-read book: decode of the first readable flush only.
    c.bench_function("open_fresh", |b| {
        b.iter(|| black_box(open_book(storage(&epub, false))));
    });

    // Restoring a place 25 sections deep on a cold cache: the saved section
    // decodes first, so this stays in the same league as `open_fresh` and far
    // under `decode_full_book` — the sequential decoder's cost for the same
    // restore (it had to decode every earlier section before the place).
    c.bench_function("open_restore_deep", |b| {
        b.iter(|| {
            let mut emu = open_book(storage(&epub, true));
            let mut guard = 0u32;
            while restoring(&emu) && emu.step_background() {
                guard += 1;
                assert!(guard < 1_000_000, "restore must land");
            }
            black_box(emu);
        });
    });

    // Decoding the whole book (open + background to idle, including the
    // page-map build): the upper bound a deep restore used to approach.
    c.bench_function("decode_full_book", |b| {
        b.iter(|| {
            let mut emu = open_book(storage(&epub, false));
            emu.run_background_to_idle();
            black_box(emu);
        });
    });
}

criterion_group!(decode, benches);
criterion_main!(decode);
