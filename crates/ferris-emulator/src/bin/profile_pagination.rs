//! A tight driver for the pagination hot path, meant to be profiled:
//!
//!   cargo flamegraph --bin profile_pagination
//!   # or: perf record --call-graph dwarf target/release/profile_pagination
//!
//! It repeatedly opens a large document and resumes at a deep saved position —
//! the "reopen a book you'd read far into" path, which re-lays every page up to
//! the position and so hammers `place::measure_line` / the text measurer. The
//! store is in-memory, so the flamegraph attributes time to the wrapping and
//! glyph-advance code, not SD I/O.
//!
//! Build with debuginfo in release for readable frames (see the `[profile.release]`
//! in the workspace `Cargo.toml`, or `RUSTFLAGS=-g`).

use std::time::Instant;

use ferris_core::doc::paginate::Pager;
use ferris_core::doc::text::TextDocument;
use ferris_core::doc::Position;
use ferris_core::typography::{Font, ReadSize};
use ferris_emulator::MemoryStorage;

const WIDTH: u32 = 480;
const HEIGHT: u32 = 700;
const BODY: Font = Font::Reading(ReadSize::Large);
const PATH: &str = "/bench.txt";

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

fn open(storage: &mut MemoryStorage) -> Pager {
    let doc = Box::new(TextDocument::new(PATH.to_string()));
    Pager::open(doc, WIDTH, HEIGHT, BODY, storage)
}

fn main() {
    // Iterations: override with an arg for a longer/shorter capture.
    let iters: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(400);

    let mut store = MemoryStorage::new();
    store.seed(PATH, big_prose().as_bytes());

    // A deep target to resume to.
    let target: Position = {
        let mut pager = open(&mut store);
        for _ in 0..80 {
            if !pager.next_page(&mut store) {
                break;
            }
        }
        pager.position()
    };

    let start = Instant::now();
    let mut sink = 0usize;
    for _ in 0..iters {
        let mut pager = open(&mut store);
        pager.resume(&mut store, target);
        sink = sink.wrapping_add(pager.item_count());
    }
    let elapsed = start.elapsed();

    // Print so nothing is optimized away, plus a per-iteration figure.
    println!(
        "profile_pagination: {iters} resume(deep) iterations in {:.3}s = {:.2} ms/iter (sink={sink})",
        elapsed.as_secs_f64(),
        elapsed.as_secs_f64() * 1000.0 / iters as f64,
    );
}
