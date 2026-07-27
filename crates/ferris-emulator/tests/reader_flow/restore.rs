use super::*;

#[test]
fn resumes_at_the_saved_position_after_reopening() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let mut emu = open_book(store.clone());

    // Read forward two pages, remember the page, then leave the book.
    emu.press(Button::Down);
    emu.press(Button::Down);
    let resumed_page = frame(&emu);
    emu.press(Button::Back); // reader -> library (saves the place)
    assert_eq!(emu.activity(), "library");

    // A place was persisted for this book.
    assert!(
        store.file(PROGRESS_PATH).is_some(),
        "exiting the reader must persist the reading position"
    );

    // Reopen the same book: it resumes on the page we left, not the start.
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    assert_eq!(
        frame(&emu),
        resumed_page,
        "reopening resumes the saved page"
    );
}

#[test]
fn back_navigation_works_after_reopening() {
    // Regression: reopen on a later page, then page back through the earlier
    // pages you never turned this session. The back-stack is rebuilt from the
    // book's start on open, so Prev retraces pages 3 -> 2 -> 1 -> 0.
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());

    // First session: read forward to page 3, remembering every page.
    let pages: Vec<Vec<u8>> = {
        let mut emu = open_book(store.clone());
        let mut seen = vec![frame(&emu)]; // page 0
        for _ in 0..3 {
            emu.press(Button::Down);
            seen.push(frame(&emu)); // pages 1, 2, 3
        }
        emu.press(Button::Back); // exit, saving page 3
        seen
    };

    // Reopen: resumes on page 3, then Prev walks back to page 0.
    let mut emu = open_book(store);
    assert_eq!(frame(&emu), pages[3], "reopens on the saved page");
    for expected in (0..3).rev() {
        emu.press(Button::Up);
        assert_eq!(
            frame(&emu),
            pages[expected],
            "Prev must reach page {expected} after a resume"
        );
    }
    // At the first page, Prev is inert (nothing before it).
    let first = frame(&emu);
    emu.press(Button::Up);
    assert_eq!(frame(&emu), first, "Prev on the first page stays put");
}

#[test]
fn resumes_across_a_reboot() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let resumed_page = {
        let mut emu = open_book(store.clone());
        emu.press(Button::Down);
        emu.press(Button::Down);
        emu.press(Button::Down);
        let page = frame(&emu);
        emu.press(Button::Back); // save on exit
        page
    };

    // Fresh boot on the same card resumes where we stopped.
    let mut second = open_book(store);
    assert_eq!(
        frame(&second),
        resumed_page,
        "a reboot must not lose the reading position"
    );
    // And from there paging still works.
    second.press(Button::Down);
    assert_ne!(
        frame(&second),
        resumed_page,
        "paging continues after resume"
    );
}

#[test]
fn continue_reading_resumes_the_saved_page_after_a_reboot() {
    let store = MemoryStorage::new();
    store.seed("/book.txt", multi_page_book().as_bytes());
    let saved_page = {
        let mut emu = open_book(store.clone());
        emu.press(Button::Down);
        emu.press(Button::Down);
        let page = frame(&emu);
        emu.press(Button::Back);
        page
    };

    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
    emu.finish_boot();
    assert!(emu.scene().iter().any(|element| matches!(
        element,
        Element::Text {
            font: Font::Heading,
            ..
        }
    )));
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    common::settle_open(&mut emu);
    assert_eq!(
        frame(&emu),
        saved_page,
        "one Confirm from Home resumes the saved page"
    );
}

#[test]
fn autosave_never_overwrites_a_pending_restore() {
    // A cold reopen parks the reader on the first available page while the
    // saved place's section decodes. No autosave trigger — heartbeat, idle
    // slices, sleep — may overwrite the real bookmark with the parked page.
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..4 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Back); // pin the deep place
        page
    };
    // A CACHE_FORMAT-bump-style wipe: the reopen must re-decode and restore.
    for path in store.paths() {
        if path.starts_with("/ferris/cache") {
            store.delete(&path);
        }
    }
    {
        let mut emu = open_book(store.clone());
        emu.tick(); // dwell heartbeat while the restore is still pending
        for _ in 0..3 {
            emu.step_background();
        }
        emu.press(Button::Power); // and a sleep for good measure
                                  // closed mid-restore
    }
    let mut third = open_book(store);
    third.run_background_to_idle();
    assert_eq!(
        frame(&third),
        deep_page,
        "the bookmark survives every autosave trigger during a pending restore"
    );
}

#[test]
fn epub_resume_uses_a_persisted_page_map() {
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());

    // First session: decode the whole book, then let the background page-map build
    // finish, and read a few pages in before leaving.
    let (saved_page, earlier_pages) = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        assert!(
            !emu.has_background_work(),
            "the decode and the page-map build both complete"
        );
        assert!(
            store.paths().iter().any(|p| p.ends_with("/pages.idx")),
            "the background build persists a page-map next to the block cache"
        );

        let mut seen = vec![frame(&emu)]; // page 0
        for _ in 0..4 {
            emu.press(Button::Down);
            seen.push(frame(&emu)); // pages 1..=4
        }
        let saved = frame(&emu);
        emu.press(Button::Back); // save the place, deep in the book
        assert_eq!(emu.activity(), "library");
        (saved, seen)
    };

    // Second session: the book is fully decoded and a valid map exists, so the
    // reader resumes straight from the map. The only background work owed is
    // the single neighbour-image prefetch slice every page change schedules —
    // a missing map would instead kick off a many-slice rebuild here.
    let mut emu = open_book(store);
    assert_eq!(emu.activity(), "reader");
    emu.step_background();
    assert!(
        !emu.has_background_work(),
        "a cached page-map is reused, not rebuilt"
    );
    assert_eq!(
        frame(&emu),
        saved_page,
        "a mapped resume lands on the saved page"
    );

    // The Prev history seeded from the map retraces every earlier page to the start.
    for expected in (0..earlier_pages.len() - 1).rev() {
        emu.press(Button::Up);
        assert_eq!(
            frame(&emu),
            earlier_pages[expected],
            "Prev must retrace page {expected} from the mapped history"
        );
    }
}

#[test]
fn resumes_background_decode_across_a_reboot() {
    let store = MemoryStorage::new();
    // Several sections, so decoding is meaningfully incremental.
    let body = "Body sentence for this chapter. ".repeat(40);
    let chapters: Vec<(String, String)> = (0..5)
        .map(|i| {
            (
                format!("Ch{i}"),
                format!("<h1>Chapter {i}</h1><p>{body}</p>"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    store.seed("/book.epub", &epub_bytes(&refs));

    // Open (decodes section 0), advance the background decode a little, then
    // close the book — which stops decoding.
    let mut emu = open_book(store.clone());
    assert!(emu.has_background_work(), "sections remain after the first");
    emu.step_background();
    emu.step_background();
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");

    // Reopen the same book: it resumes decoding the remaining sections (the core
    // guarantees it does not re-decode the ones already cached) and finishes.
    emu.press(Button::Confirm);
    emu.step_background(); // finish the detached close, then honor the queued open
    assert_eq!(emu.activity(), "reader");
    assert!(
        emu.has_background_work(),
        "resumes with sections still to decode"
    );
    emu.run_background_to_idle();
    assert!(!emu.has_background_work(), "resume completes the decode");
}

#[test]
fn resumes_deep_in_a_multi_section_epub() {
    let store = MemoryStorage::new();
    // Six distinct, page-filling sections, so paging crosses section boundaries.
    let chapters: Vec<(String, String)> = (0..6)
        .map(|i| {
            let body = format!(
                "<h1>Chapter {i}</h1><p>Chapter {i}. {}</p>",
                "A filler sentence for this chapter. ".repeat(40)
            );
            (format!("Ch{i}"), body)
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    store.seed("/book.epub", &epub_bytes(&refs));

    let mut emu = open_book(store.clone());
    emu.run_background_to_idle(); // fully decode all sections

    // Page several screens in, crossing at least one section boundary.
    for _ in 0..6 {
        emu.press(Button::Down);
    }
    let deep = frame(&emu);

    emu.press(Button::Back); // saves the reading place
    assert_eq!(emu.activity(), "library");
    emu.press(Button::Confirm); // reopen (fully cached now)
    assert_eq!(emu.activity(), "reader");
    assert_eq!(
        frame(&emu),
        deep,
        "must resume on the same deep page, across section boundaries"
    );
}

#[test]
fn resumes_while_still_decoding_in_the_background() {
    let store = MemoryStorage::new();
    let chapters: Vec<(String, String)> = (0..8)
        .map(|i| {
            let body = format!(
                "<h1>Chapter {i}</h1><p>Chapter {i}. {}</p>",
                "A filler sentence for this chapter. ".repeat(40)
            );
            (format!("Ch{i}"), body)
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    store.seed("/book.epub", &epub_bytes(&refs));

    // Read forward while the book is still decoding (interleave paging with a
    // few decode slices), then close mid-decode.
    let mut emu = open_book(store.clone());
    for _ in 0..10 {
        emu.press(Button::Down);
        emu.step_background();
        emu.step_background();
    }
    let here = frame(&emu);
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library");

    // Reopen and let it finish: must land on the same page it was closed on.
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        here,
        "resume mid-decode must land on the same page"
    );
}

#[test]
fn resumes_at_the_decoded_edge_when_paging_outran_decode() {
    let store = MemoryStorage::new();
    let chapters: Vec<(String, String)> = (0..8)
        .map(|i| {
            let body = format!(
                "<h1>Chapter {i}</h1><p>Chapter {i}. {}</p>",
                "A filler sentence for this chapter. ".repeat(40)
            );
            (format!("Ch{i}"), body)
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    store.seed("/book.epub", &epub_bytes(&refs));

    // Page hard with NO background decode: paging runs off the end of the only
    // decoded section and parks at the decoded edge.
    let mut emu = open_book(store.clone());
    for _ in 0..20 {
        emu.press(Button::Down);
    }
    let edge = frame(&emu);

    emu.press(Button::Back);
    emu.press(Button::Confirm); // reopen; still only section 0 cached
    emu.step_background(); // finish the detached close, then honor the queued open
    assert_eq!(
        frame(&emu),
        edge,
        "must resume at the same decoded-edge page"
    );
}

#[test]
fn resumes_an_epub_at_the_saved_position() {
    let store = MemoryStorage::new();
    let long = "Paragraph text that comfortably fills the reader. ".repeat(80);
    store.seed(
        "/book.epub",
        &epub_bytes(&[("Ch1", &format!("<p>{long}</p>"))]),
    );

    let mut emu = open_book(store.clone());
    emu.press(Button::Down);
    emu.press(Button::Down);
    let resumed = frame(&emu);
    emu.press(Button::Back); // saves the place, back to library
    assert_eq!(emu.activity(), "library");

    emu.press(Button::Confirm); // reopen the same epub
    assert_eq!(emu.activity(), "reader");
    assert_eq!(frame(&emu), resumed, "an epub resumes on the saved page");
}

/// Read `store`'s single book (cache on) to a page well past the first section,
/// remember that page, and save the place. Returns the deep page's pixels.
fn read_deep_and_save(store: &MemoryStorage) -> Vec<u8> {
    let mut emu = open_book(store.clone());
    emu.run_background_to_idle();
    for _ in 0..8 {
        emu.press(Button::Down);
    }
    let deep = frame(&emu);
    emu.press(Button::Back); // save the place
    deep
}

#[test]
fn a_re_decode_restores_the_reading_place_before_the_rest_decodes() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = read_deep_and_save(&store);

    // Simulate a CACHE_FORMAT bump / fresh install: every book re-decodes on open.
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    // Reopen: a page shows at once (not blank), and because the saved place's
    // *section* decodes first — out of order — the saved page appears while the
    // rest of the book is still decoding, not after it.
    let mut emu = open_book(store.clone());
    assert!(
        emu.ink_coverage() > 0.0,
        "a page shows immediately while re-decoding"
    );
    let mut landed = false;
    for _ in 0..10_000 {
        if frame(&emu) == deep_page {
            landed = true;
            break;
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(
        landed,
        "the reader restores to the saved reading place during the re-decode"
    );
    assert!(
        emu.has_background_work(),
        "the place appeared out of order — the rest of the book is still decoding"
    );

    // Finishing the decode (forward, then the backfill) leaves the page put.
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "the finished decode leaves the reader on the restored place"
    );
}

/// A tiny cover section, then one large chapter — big enough that the open's
/// eager first flush cannot reach a place saved deep inside it, so the reader
/// parks (with the restore banner) while the target section streams in.
fn big_section_epub() -> Vec<u8> {
    let para = "The lantern swayed against the low grey sky as the road wound down toward the \
        harbour, past shuttered houses and the long line of empty market stalls, while the wind \
        carried the smell of salt and coal smoke over the rooftops. ";
    let body: String = (0..160)
        .map(|i| format!("<p>Deep paragraph {i}. {para}</p>"))
        .collect();
    epub_bytes(&[("s0", "<p>Cover text.</p>"), ("s1", &body)])
}

fn unstamp_progress(store: &MemoryStorage) {
    let progress = store.file(PROGRESS_PATH).expect("progress file");
    let text = std::str::from_utf8(&progress).expect("utf-8 progress");
    let (position, path) = text.trim_end().split_once(' ').expect("progress entry");
    let position = position.split_once('@').map_or(position, |(pos, _)| pos);
    store.seed(PROGRESS_PATH, format!("{position} {path}\n").as_bytes());
}

#[test]
fn leaving_during_a_restore_keeps_the_saved_place() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let store = MemoryStorage::new();
    store.seed("/novel.epub", &big_section_epub());
    let deep_page = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..40 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Back); // save the place
        page
    };

    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    // The fast lane lands immediately, while the canonical section rebuild
    // continues in the background. Leaving during that rebuild must not
    // replace the saved place with the partial canonical cache.
    {
        let mut emu = open_book(store.clone());
        assert!(
            store.paths().iter().any(|path| path.ends_with(".frg")),
            "the fast restore uses a session-only target fragment"
        );
        let mut landed = false;
        for _ in 0..10_000 {
            if frame(&emu) == deep_page {
                landed = true;
                break;
            }
            if !emu.step_background() {
                break;
            }
        }
        assert!(landed, "fast restore lands on the place");
        assert!(
            emu.has_background_work(),
            "canonical rebuild is still active"
        );
        emu.press(Button::Back);
    }

    // The place survived the early exit: reopening (still re-decoding) restores it.
    let mut emu = open_book(store);
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "leaving mid-restore must not overwrite the bookmark with the first page"
    );
}

#[test]
fn back_during_a_cold_open_cancels_promptly_and_keeps_the_place() {
    // #48 acceptance: while a cold open's first slices are still decoding, a
    // Back press must cancel the open at once (the builder drops, resumable
    // via the marker) instead of waiting out the decode — without losing the
    // saved place, and without the reader ever showing a bare blank page (the
    // progress banner is up until content lands).
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = read_deep_and_save(&store);
    // Cold cache: what a fresh install or a CACHE_FORMAT bump leaves behind.
    for path in store.paths() {
        if path.starts_with("/ferris/cache") {
            store.delete(&path);
        }
    }

    // Open, and press Back before a single background slice has run.
    let mut emu = Emulator::with_storage(DeviceProfile::x4(), Box::new(store.clone()));
    emu.finish_boot();
    emu.press(Button::Down); // Continue reading -> Library
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    assert!(emu.has_background_work(), "the cold open decodes in slices");
    assert!(
        emu.scene()
            .iter()
            .any(|e| matches!(e, Element::Text { text, .. } if text.contains("Restoring"))),
        "the just-opened page wears the restore banner, not a bare blank"
    );
    let progress_before = store.file(PROGRESS_PATH).expect("saved place");
    emu.press(Button::Back);
    assert_eq!(emu.activity(), "library", "Back cancels the open at once");
    assert_eq!(
        store.file(PROGRESS_PATH),
        Some(progress_before),
        "cancelling the open must not touch the saved place"
    );

    // Reopen in the same session: closing returns the decoder's borrowed
    // buffers before the marker resumes the build.
    emu.run_background_to_idle();
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "the place survives the cancelled open"
    );
}

#[test]
fn a_legacy_flat_bookmark_past_the_decoded_prefix_restores_once_decode_reaches_it() {
    // A bookmark saved by pre-tag firmware is a flat byte offset over the
    // concatenated section files. When the cache must rebuild (here: a stale
    // format stamp) the offset can't be translated at open — the prefix hasn't
    // decoded yet — but the rebuild reproduces identical section lengths, so
    // the reader must keep the flat place pending, re-translate it as sections
    // complete, and land exactly on it. Losing it (restoring from the start and
    // then overwriting the bookmark) is the failure this guards against.
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = read_deep_and_save(&store);

    // Recover the tagged place the session saved, and flatten it: the global
    // byte offset = the lengths of the sections before it + the local offset.
    let progress = store.file(PROGRESS_PATH).expect("progress file");
    let progress = String::from_utf8(progress).expect("utf8");
    let (pos, _path) = progress
        .lines()
        .next()
        .and_then(|l| l.split_once(' '))
        .expect("a saved place");
    let block: u64 = pos
        .split_once('.')
        .expect("block.within")
        .0
        .parse()
        .unwrap();
    let (section, local) =
        ferris_core::doc::structured::split_section_position(block).expect("tagged place");
    let cache_dir = {
        let fbk = store
            .paths()
            .into_iter()
            .find(|p| p.ends_with(".fbk"))
            .expect("section files exist");
        fbk.rsplit_once('/').expect("dir").0.to_string()
    };
    let flat: u64 = (0..section)
        .map(|s| {
            store
                .file(&format!("{cache_dir}/{s}.fbk"))
                .map_or(0, |b| b.len() as u64)
        })
        .sum::<u64>()
        + local;
    store.seed(PROGRESS_PATH, format!("{flat}.0 /novel.epub\n").as_bytes());
    assert!(section > 0, "the saved place must be past section 0");

    // Force a rebuild the way a format bump does: restamp the marker stale.
    let marker_path = store
        .paths()
        .into_iter()
        .find(|p| p.ends_with(".don"))
        .expect("marker exists");
    let marker = store.file(&marker_path).expect("marker bytes");
    let counts = marker
        .iter()
        .position(|&b| b == b' ')
        .and_then(|space| marker.get(space..))
        .expect("marker holds counts");
    let mut restamped = b"3".to_vec();
    restamped.extend_from_slice(counts);
    store.seed(&marker_path, &restamped);

    let mut emu = open_book(store);
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "the flat bookmark translates as the rebuild passes it and restores exactly"
    );
}

#[test]
fn prev_works_shortly_after_a_deep_restore_before_the_backfill_finishes() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    // The restore window decodes a couple of pages *before* the place right
    // after the place itself, and page history walks back through the
    // contiguously decoded range — so a reader who lands and immediately
    // presses Prev gets the previous page while most of the book is still
    // decoding. (Before the window, the earlier sections decoded dead last and
    // Prev was a no-op until the whole backfill landed.)
    let para = "The lantern swayed against the low grey sky as the road wound down toward the \
        harbour, past shuttered houses and the long line of empty market stalls, while the wind \
        carried the smell of salt and coal smoke over the rooftops. ";
    let bodies: Vec<String> = (0..6)
        .map(|n| {
            (0..40)
                .map(|i| format!("<p>Chapter {n}, paragraph {i}. {para}</p>"))
                .collect()
        })
        .collect();
    let refs: Vec<(&str, &str)> = bodies.iter().map(|b| ("s", b.as_str())).collect();
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &epub_bytes(&refs));
    let deep_page = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..30 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Back);
        page
    };
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store);
    // Land on the restored place first.
    let mut landed = false;
    for _ in 0..50_000 {
        if frame(&emu) == deep_page {
            landed = true;
            break;
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(landed, "restore lands");

    // Prev succeeds once the window's backward step has decoded — well before
    // the decode finishes.
    let mut prev_worked = false;
    for _ in 0..50_000 {
        emu.press(Button::Up);
        if frame(&emu) != deep_page {
            prev_worked = true;
            break;
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(prev_worked, "Prev turns back within the restore window");
    assert!(
        emu.has_background_work(),
        "…while most of the book is still decoding"
    );
    // And Next returns to the restored page.
    emu.press(Button::Down);
    assert_eq!(frame(&emu), deep_page, "Next returns to the restored place");
}

#[test]
fn after_a_deep_restore_prev_pages_back_into_the_backfilled_sections() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    // The deep restore decodes the place's section first and backfills the
    // earlier sections last; once the backfill lands, Prev must walk back into
    // those sections exactly as if the book had decoded in order.
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let (deep_page, page_before) = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..7 {
            emu.press(Button::Down);
        }
        let before = frame(&emu);
        emu.press(Button::Down);
        let deep = frame(&emu);
        emu.press(Button::Back);
        (deep, before)
    };

    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store);
    emu.run_background_to_idle();
    assert_eq!(frame(&emu), deep_page, "restored to the place");
    emu.press(Button::Up);
    assert_eq!(
        frame(&emu),
        page_before,
        "Prev from a restored place pages back through the backfilled sections"
    );
}

#[test]
fn a_cache_format_bump_restores_the_reading_place() {
    // Exactly what a firmware upgrade with a CACHE_FORMAT bump leaves on the
    // card: a complete cache whose marker carries the *old* format stamp, the
    // old section files, the old page-map, and a deep bookmark. The reader must
    // re-decode and land back on the saved page — never trust the stale map or
    // the stale section offsets (seen on device: resuming through a stale map
    // walked the bookmark onto wrong pages).
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &multi_page_epub());
    let deep_page = read_deep_and_save(&store);

    // "Upgrade": restamp the marker with an older format, leaving all cache
    // artifacts (section files, pages.idx) in place.
    let marker_path = store
        .paths()
        .into_iter()
        .find(|p| p.ends_with(".don"))
        .expect("completion marker exists");
    let marker = store.file(&marker_path).expect("marker bytes");
    let counts = marker
        .iter()
        .position(|&b| b == b' ')
        .and_then(|space| marker.get(space..))
        .expect("marker holds counts");
    let mut restamped = b"3".to_vec();
    restamped.extend_from_slice(counts);
    store.seed(&marker_path, &restamped);

    let mut emu = open_book(store);
    assert!(
        emu.has_background_work(),
        "a stale format stamp forces a re-decode"
    );
    emu.run_background_to_idle();
    assert_eq!(
        frame(&emu),
        deep_page,
        "after a format-bump re-decode the reader restores the saved page"
    );
}

#[test]
fn the_restore_banner_draws_in_a_pill_and_resolves_onto_the_place() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    // A place saved deep inside a large section parks the reader (briefly, on
    // that section's first page) wearing "Restoring your place — N%" in the
    // banner pill; the moment the place's content streams in, the banner
    // resolves onto the saved page. (This asserts the banner's form and its
    // resolution; the percent's movement has its own test below.)
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &big_section_epub());
    let deep_page = {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..40 {
            emu.press(Button::Down);
        }
        let page = frame(&emu);
        emu.press(Button::Back);
        page
    };
    unstamp_progress(&store);
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store);
    let marker = |emu: &Emulator| -> Option<String> {
        emu.scene().iter().find_map(|e| match e {
            Element::Text { text, .. } if text.contains("Restoring") => Some(text.to_string()),
            _ => None,
        })
    };
    marker(&emu).expect("parked with a restore marker");
    assert!(
        emu.scene()
            .iter()
            .any(|e| matches!(e, Element::FillRounded { .. })),
        "the restore marker draws inside a banner pill, not as a bare line"
    );

    // The restore resolves onto the saved page — and does so while the book
    // still has background work (the banner never waits for the whole book).
    let mut landed = false;
    for _ in 0..10_000 {
        if frame(&emu) == deep_page {
            landed = true;
            break;
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(landed, "the restore resolves onto the saved page");
    assert!(marker(&emu).is_none(), "the banner cleared on landing");
    emu.run_background_to_idle();
    assert_eq!(frame(&emu), deep_page);
}

#[test]
fn the_restore_banner_percent_moves_within_the_awaited_section() {
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    // The restore waits on exactly one section, so a section-count percent
    // sat at 0 for the banner's whole life. The percent is byte-granular now
    // (compressed input consumed) — it must visibly climb while that single
    // section decodes.
    let store = MemoryStorage::new();
    store.seed("/novel.epub", &big_section_epub());
    {
        let mut emu = open_book(store.clone());
        emu.run_background_to_idle();
        for _ in 0..40 {
            emu.press(Button::Down);
        }
        emu.press(Button::Back);
    }
    unstamp_progress(&store);
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());

    let mut emu = open_book(store);
    let pct = |emu: &Emulator| -> Option<u32> {
        emu.scene().iter().find_map(|e| match e {
            Element::Text { text, .. } if text.contains("Restoring") => {
                text.split(&['-', '%'][..]).nth(1)?.trim().parse().ok()
            }
            _ => None,
        })
    };
    let mut seen: std::vec::Vec<u32> = std::vec::Vec::new();
    for _ in 0..10_000 {
        match pct(&emu) {
            Some(p) if seen.last() != Some(&p) => seen.push(p),
            Some(_) => {}
            // Banner gone: the restore landed.
            None if !seen.is_empty() => break,
            None => {}
        }
        if !emu.step_background() {
            break;
        }
    }
    assert!(
        seen.len() >= 2,
        "the restore percent must move while its section decodes, saw {seen:?}"
    );
    assert!(
        seen.iter().zip(seen.iter().skip(1)).all(|(a, b)| a <= b),
        "the restore percent must be monotonic, saw {seen:?}"
    );
}
