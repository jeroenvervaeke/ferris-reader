//! The background decode surviving storage errors: a transient SD failure
//! used to kill the whole build *silently* — no retry, no log, no banner (a
//! reader sat overnight at 32% with no sign anything was wrong). The reader
//! now backs off and rebuilds from the marker on the dwell heartbeat, and
//! says what it is doing on the page.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ferris_core::render::Element;
use ferris_emulator::{DeviceProfile, Emulator, MemoryStorage};
use ferris_hal::{Button, DirEntry, Storage, StorageError};

mod common;
use common::{epub_bytes_with_images, four_tone_png};

/// Storage whose every operation fails while the shared flag is set — the
/// transient-outage (loose card, bus hiccup) model.
struct FlakyStorage {
    inner: MemoryStorage,
    failing: Arc<AtomicBool>,
}

impl FlakyStorage {
    fn ok(&self) -> Result<(), StorageError> {
        if self.failing.load(Ordering::Relaxed) {
            Err(StorageError::Io)
        } else {
            Ok(())
        }
    }
}

impl Storage for FlakyStorage {
    fn read_dir(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(DirEntry<'_>),
    ) -> Result<(), StorageError> {
        self.ok()?;
        self.inner.read_dir(path, visit)
    }

    fn read_file(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.ok()?;
        self.inner.read_file(path, buf)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, StorageError> {
        self.ok()?;
        self.inner.read_at(path, offset, buf)
    }

    fn len(&mut self, path: &str) -> Result<u64, StorageError> {
        self.ok()?;
        self.inner.len(path)
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.ok()?;
        self.inner.write_file(path, bytes)
    }

    fn append_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), StorageError> {
        self.ok()?;
        self.inner.append_file(path, bytes)
    }

    fn create_dir(&mut self, path: &str) -> Result<(), StorageError> {
        self.ok()?;
        self.inner.create_dir(path)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), StorageError> {
        self.ok()?;
        self.inner.remove_file(path)
    }

    fn exists(&mut self, path: &str) -> bool {
        !self.failing.load(Ordering::Relaxed) && self.inner.exists(path)
    }
}

/// Several page-filling sections, so the decode takes many background slices
/// and an outage can hit mid-book. The first page carries a picture: after a
/// recovery its pixels must fill in on their own — the frozen-placeholder bug
/// left an empty box on screen until a manual page turn.
fn multi_section_epub() -> Vec<u8> {
    let chapters: Vec<(String, String)> = (0..8)
        .map(|i| {
            let picture = if i == 0 { "<img src=\"pic.png\"/>" } else { "" };
            (
                format!("Ch{i}"),
                format!(
                    "<h1>Chapter {i}</h1>{picture}<p>Chapter {i}. {}</p>",
                    "A filler sentence for this chapter. ".repeat(40)
                ),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(t, b)| (t.as_str(), b.as_str()))
        .collect();
    let png = four_tone_png(64, 48);
    epub_bytes_with_images(&refs, &[("pic.png", &png)])
}

fn banner_texts(emu: &Emulator) -> Vec<String> {
    emu.scene()
        .iter()
        .filter_map(|e| match e {
            Element::Text { text, .. } => Some(text.to_string()),
            _ => None,
        })
        .collect()
}

fn open_flaky_book(failing: &Arc<AtomicBool>) -> Emulator {
    let store = MemoryStorage::new();
    store.seed("/book.epub", &multi_section_epub());
    let mut emu = Emulator::with_storage(
        DeviceProfile::x4(),
        Box::new(FlakyStorage {
            inner: store,
            failing: Arc::clone(failing),
        }),
    );
    emu.finish_boot();
    emu.press(Button::Confirm); // Library
    emu.press(Button::Confirm); // the book -> reader
    assert_eq!(emu.activity(), "reader");
    emu
}

/// Drive background slices until the decode dies on the outage (bounded).
fn drain_until_dead(emu: &mut Emulator) {
    let mut guard = 0;
    while emu.has_background_work() {
        emu.step_background();
        guard += 1;
        assert!(
            guard < 10_000,
            "the dead decode must stop asking for slices"
        );
    }
}

#[test]
fn a_transient_storage_outage_is_retried_and_the_decode_completes() {
    let failing = Arc::new(AtomicBool::new(false));
    let mut emu = open_flaky_book(&failing);
    // Let the decode make some progress, then yank the card.
    for _ in 0..5 {
        emu.step_background();
    }
    failing.store(true, Ordering::Relaxed);
    drain_until_dead(&mut emu);
    assert!(
        banner_texts(&emu).iter().any(|t| t.contains("retrying")),
        "the page must say the decode hit a storage error: {:?}",
        banner_texts(&emu)
    );

    // Card back: the first heartbeat after the backoff rebuilds the decoder
    // and the book finishes.
    failing.store(false, Ordering::Relaxed);
    emu.tick(); // backoff for the first attempt is one heartbeat
    assert!(
        emu.has_background_work(),
        "the heartbeat must arm the rebuild"
    );
    emu.run_background_to_idle();
    // The first page's picture filled in without any user input — no frozen
    // placeholder once the decode (however it got there) is complete.
    let image_loaded = emu.scene().iter().any(|e| match e {
        Element::Image { data, .. } => !data.is_missing(),
        _ => false,
    });
    assert!(
        image_loaded,
        "the visible page's picture must load without a manual turn"
    );
    let texts = banner_texts(&emu);
    assert!(
        !texts
            .iter()
            .any(|t| t.contains("retrying") || t.contains("stopped") || t.contains("Decoding")),
        "recovered fully — no decode banner remains: {texts:?}"
    );
    // The whole book is readable: paging forward reaches the end marker.
    let mut saw_end = false;
    for _ in 0..200 {
        emu.press(Button::Down);
        emu.run_background_to_idle();
        if banner_texts(&emu).iter().any(|t| t.contains("End")) {
            saw_end = true;
            break;
        }
    }
    assert!(
        saw_end,
        "the recovered decode must reach the end of the book"
    );
}

#[test]
fn the_retry_also_works_with_the_cache_disabled() {
    // The regression that silently disabled recovery on the real device:
    // the retry borrowed its wrap width from the page-map context, which is
    // deliberately absent under the disable-cache debug mode - so exactly
    // the configuration that re-decodes on every open (and needs recovery
    // most) had none, ending every death in a quiet dead-end state.
    use ferris_core::state_paths::SETTINGS_PATH;
    use ferris_core::Settings;

    let failing = Arc::new(AtomicBool::new(false));
    let store = MemoryStorage::new();
    store.seed("/book.epub", &multi_section_epub());
    let settings = Settings {
        disable_cache: true,
        ..Settings::default()
    };
    store.seed(SETTINGS_PATH, &settings.encode());
    let mut emu = Emulator::with_storage(
        DeviceProfile::x4(),
        Box::new(FlakyStorage {
            inner: store,
            failing: Arc::clone(&failing),
        }),
    );
    emu.finish_boot();
    emu.press(Button::Confirm);
    emu.press(Button::Confirm);
    assert_eq!(emu.activity(), "reader");
    for _ in 0..5 {
        emu.step_background();
    }
    failing.store(true, Ordering::Relaxed);
    drain_until_dead(&mut emu);
    failing.store(false, Ordering::Relaxed);
    emu.tick();
    assert!(
        emu.has_background_work(),
        "the heartbeat must arm the rebuild even with the cache disabled"
    );
    emu.run_background_to_idle();
    let texts = banner_texts(&emu);
    assert!(
        !texts
            .iter()
            .any(|t| t.contains("retrying") || t.contains("stopped")),
        "recovered: no decode-error banner remains: {texts:?}"
    );
}

#[test]
fn a_persistent_storage_failure_exhausts_retries_and_says_so() {
    let failing = Arc::new(AtomicBool::new(false));
    let mut emu = open_flaky_book(&failing);
    for _ in 0..5 {
        emu.step_background();
    }
    failing.store(true, Ordering::Relaxed);
    drain_until_dead(&mut emu);

    // Card never recovers: every backed-off attempt fails until the budget
    // is spent. 1+2+4+8+16 heartbeats cover the whole schedule.
    for _ in 0..40 {
        emu.tick();
        while emu.has_background_work() {
            emu.step_background();
        }
    }
    assert!(
        banner_texts(&emu).iter().any(|t| t.contains("stopped")),
        "an exhausted retry budget must say the decode stopped: {:?}",
        banner_texts(&emu)
    );
    // And the reader stays quiet — no more wakeups, no spinning.
    emu.tick();
    assert!(
        !emu.has_background_work(),
        "an exhausted retry must not keep waking the loop"
    );
}
