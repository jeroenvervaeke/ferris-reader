//! Pagination hot-path micro-benchmarks.
//!
//! The reader's slow spot is laying out pages: `Pager::open` lays the first page,
//! and `Pager::resume` re-lays every page up to a saved position — each one runs
//! the line-wrapping measurer (`place::measure_line`) over the text. This bench
//! drives those through the public `Pager` API over an in-memory store, so it
//! isolates the **CPU** cost (no SD I/O) — exactly what `cargo flamegraph` should
//! attribute to the wrapping/measurement functions.
//!
//! Run: `cargo bench -p ferris-emulator`
//! Profile: `cargo flamegraph --bin profile_pagination` (the sibling binary).

use criterion::{black_box, criterion_group, criterion_main, Criterion};

use ferris_core::doc::paginate::Pager;
use ferris_core::doc::structured::{write_paragraph, StructuredDocument};
use ferris_core::doc::text::TextDocument;
use ferris_core::doc::Position;
use ferris_core::typography::{Font, ReadSize};
use ferris_emulator::MemoryStorage;

/// Logical page geometry — a portrait X3-ish content box.
const WIDTH: u32 = 480;
const HEIGHT: u32 = 700;
const BODY: Font = Font::Reading(ReadSize::Large);
const PATH: &str = "/bench.txt";
const STRUCTURED_PATH: &str = "/bench.fbk";

/// Prose with the smart punctuation real books are full of (curly quotes, em/en
/// dashes, ellipsis) — codepoints no bundled face has, so they exercise the
/// missing-glyph measurement fallback, the hottest wrapping case.
fn big_prose() -> String {
    let para = "The morning’s light fell across the harbour — grey, uncertain — while the \
        crowd murmured about the “new order” and its many promises… a hundred small doubts, \
        each of them unspoken, drifting between the shuttered stalls like coal smoke on the wind. \
        No one moved to speak; no one dared to; and the bells, when they came, were late.";
    let mut s = String::new();
    for i in 0..500 {
        s.push_str(para);
        s.push_str(&format!(" (paragraph {i} ends here.)\n\n"));
    }
    s
}

fn storage() -> MemoryStorage {
    let s = MemoryStorage::new();
    s.seed(PATH, big_prose().as_bytes());
    s
}

fn open(storage: &mut MemoryStorage) -> Pager {
    let doc = Box::new(TextDocument::new(PATH.to_string()));
    Pager::open(doc, WIDTH, HEIGHT, BODY, storage)
}

fn structured_storage() -> MemoryStorage {
    let sentence =
        "Long structured paragraphs expose repeated validation of the remaining UTF-8 suffix. ";
    let mut paragraph = String::new();
    while paragraph.len() + sentence.len() <= 4_000 {
        paragraph.push_str(sentence);
    }
    let mut records = Vec::new();
    for _ in 0..4 {
        write_paragraph(&mut records, &paragraph, &[], &[], false).unwrap();
    }
    let storage = MemoryStorage::new();
    storage.seed(STRUCTURED_PATH, &records);
    storage
}

fn open_structured(storage: &mut MemoryStorage) -> Pager {
    let doc = Box::new(StructuredDocument::new(STRUCTURED_PATH.to_string()));
    Pager::open(doc, WIDTH, HEIGHT, BODY, storage)
}

/// A page start ~`pages` in, for the resume benchmark.
fn deep_target(storage: &mut MemoryStorage, pages: usize) -> Position {
    let mut pager = open(storage);
    for _ in 0..pages {
        if !pager.next_page(storage) {
            break;
        }
    }
    pager.position()
}

/// Every page start of the book, in reading order — the data a persisted
/// page-map holds, and the seed a mapped resume consumes.
fn all_page_starts(storage: &mut MemoryStorage) -> Vec<Position> {
    let mut pager = open(storage);
    let mut starts = std::vec![pager.position()];
    while pager.next_page(storage) {
        starts.push(pager.position());
    }
    starts
}

fn benches(c: &mut Criterion) {
    let mut store = storage();

    // Laying out just the first page — the fresh-open cost.
    c.bench_function("open_first_page", |b| {
        b.iter(|| black_box(open(&mut store)));
    });

    // Streaming forward 30 pages — steady-state per-page pagination.
    c.bench_function("paginate_30_pages", |b| {
        b.iter(|| {
            let mut pager = open(&mut store);
            for _ in 0..30 {
                pager.next_page(&mut store);
            }
            black_box(pager.position());
        });
    });

    // Worst ordinary cache shape for UTF-8 validation: a near-cap text record
    // that wraps across many display lines and pages.
    let mut structured = structured_storage();
    c.bench_function("paginate_30_pages_long_structured_blocks", |b| {
        b.iter(|| {
            let mut pager = open_structured(&mut structured);
            for _ in 0..30 {
                pager.next_page(&mut structured);
            }
            black_box(pager.position());
        });
    });

    // Resuming at a deep saved position — re-lays every page up to it (the slow
    // "reopen a book you'd read far into" path).
    let target = deep_target(&mut store, 80);
    c.bench_function("resume_deep_position", |b| {
        b.iter(|| {
            let mut pager = open(&mut store);
            pager.resume(&mut store, black_box(target));
            black_box(pager.position());
        });
    });

    // The same resume, but seeded from a precomputed page-map: the back-stack is
    // filled from the map in memory, so only the target page is laid out. This is
    // the fast path the persisted page-map buys — contrast with `resume_deep_position`.
    let starts = all_page_starts(&mut store);
    c.bench_function("resume_deep_position_mapped", |b| {
        b.iter(|| {
            let mut pager = open(&mut store);
            pager.resume_from_starts(&mut store, black_box(target), black_box(&starts));
            black_box(pager.position());
        });
    });
}

criterion_group!(pagination, benches);
criterion_main!(pagination);
