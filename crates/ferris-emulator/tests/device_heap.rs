//! The whole reading session inside a real device-sized heap.
//!
//! `ferris-devheap` routes every allocation the app core makes (and nothing
//! the host harness makes) into a 256 KB arena managed by the firmware's
//! exact allocator — `linked_list_allocator` first-fit, same crate, same
//! version — so fragmentation here is the device's fragmentation, not a
//! byte-counting model of it. Where `memory_budget` compares counted peaks
//! against a derived budget with fragmentation fudge factors, this test
//! simply *runs the session in the device's heap*: an infallible allocation
//! the fragmented arena refuses aborts the test naming the failing size (the
//! class of bug that shows on hardware as a silent freeze, #53), and fallible
//! paths must degrade gracefully against real first-fit holes.
//!
//! Unlike the counting test binaries, arenas are per-thread, so tests in this
//! file may run in parallel without sharing measurement state.
//!
//! Caveat (see `ferris-devheap`): the host is 64-bit, so pointer-dense
//! structures cost up to 2x what they cost the 32-bit device, while byte
//! buffers — the dominant costs — are identical. Passing in an unpadded
//! 256 KB arena is therefore a *stricter* result than the device needs.

use std::fs;

use ferris_devheap::DEVICE_HEAP_BYTES;
use ferris_emulator::{DeviceProfile, DirStorage, Emulator};
use ferris_hal::{Button, Storage};

mod common;

ferris_devheap::install_global!();

/// The contiguous room that must survive a full decode: the pooled DEFLATE
/// window class (~44 KB) plus the ~40 KB record-buffer regrow that killed a
/// device whose *counted* heap still looked healthy. If the largest hole
/// after a session drops below this, the next big carve is a coin flip on
/// hardware.
const MIN_LARGEST_HOLE_AFTER_SESSION: usize = 44 * 1024;

#[test]
fn a_chart_heavy_session_fits_the_real_device_heap() {
    let arena = ferris_devheap::limit_thread(DEVICE_HEAP_BYTES);

    // The same book shape that crashed the device (see `memory_budget`):
    // dozens of tiny inline images plus multi-megabyte incompressible charts.
    // Built host-side — fixture bytes never touch the arena.
    let root = std::env::temp_dir().join(format!("dh-{:08x}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create storage root");
    let tiny = common::bw_png(24, 16);
    let chart = common::noise_png(1200, 1600);
    let mut dense = String::from("<p>intro</p>");
    for i in 0..40 {
        dense.push_str(&format!("<p>eq {i} <img src=\"t{i}.png\"/> tail {i}</p>"));
    }
    let mut images: Vec<(String, &[u8])> = (0..40)
        .map(|i| (format!("t{i}.png"), tiny.as_slice()))
        .collect();
    for name in ["c1.png", "c2.png", "c3.png"] {
        images.push((name.to_string(), chart.as_slice()));
    }
    let book = {
        let image_refs: Vec<(&str, &[u8])> = images.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        common::epub_bytes_with_images(
            &[
                ("dense", &dense),
                (
                    "charts",
                    "<p>a</p><img src=\"c1.png\"/><p>b</p><img src=\"c2.png\"/>\
                     <p>c</p><img src=\"c3.png\"/><p>d</p>",
                ),
            ],
            &image_refs,
        )
    };
    let mut seed = DirStorage::new(root.clone());
    seed.write_file("/pictures.epub", &book).expect("seed book");
    drop(images);
    drop((book, dense, tiny, chart));

    // Boot carves the app's session-lifetime buffers from the whole arena,
    // exactly like the firmware boots into its whole 256 KB heap.
    let mut emu =
        Emulator::with_storage(DeviceProfile::x3(), Box::new(DirStorage::new(root.clone())));
    emu.finish_boot();
    eprintln!("after boot:   {}", arena.report());

    // Cold open: decode the whole book against the arena, then keep reading —
    // page turns render against whatever the decode left of the free list.
    emu.press(Button::Confirm); // Home -> Library
    emu.press(Button::Confirm); // book -> reader
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    eprintln!("after decode: {}", arena.report());
    for _ in 0..8 {
        emu.press(Button::Down);
    }

    // Close and re-open (warm cache): the second session must fit in the
    // heap the first one fragmented — the on-device sequence behind #53.
    emu.press(Button::Back); // reader -> Library
    emu.press(Button::Confirm); // re-open
    assert_eq!(emu.activity(), "reader");
    common::settle_open(&mut emu);
    emu.run_background_to_idle();
    assert!(
        common::page_has_content(&emu),
        "warm re-open produced no readable page inside the device heap"
    );
    eprintln!("after reopen: {}", arena.report());

    let largest = arena.largest_free_block();
    assert!(
        largest >= MIN_LARGEST_HOLE_AFTER_SESSION,
        "sessions shredded the free list: largest hole {largest} bytes \
         (< {MIN_LARGEST_HOLE_AFTER_SESSION}) — the next inflate-window carve \
         or record regrow would be refused on device"
    );

    let _ = fs::remove_dir_all(&root);
}
