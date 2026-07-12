//! The reader: paginate a plain-text book and page through it. It renders
//! `.txt` directly and EPUBs via their decoded text cache — the paging engine
//! is the same either way, because an EPUB is turned into plain text on open
//! (in [`crate::book`]) and this activity only ever pages plain text.
//!
//! Mirrors the role of CrossPoint's `TxtReaderActivity`. The book is never
//! held whole in RAM: a page is a byte *offset* into the (text) file, and
//! rendering one reads an 8 KiB window at that offset, word-wraps a screenful,
//! and records where the next page begins (`offset + bytes consumed`). Paging
//! forward walks offsets;
//! paging back pops a stack of page starts. On open that stack is rebuilt by
//! replaying page boundaries from the book's beginning up to the saved place
//! (word-wrap is path-dependent from byte 0, so the earlier page starts can
//! only be found by replaying), so paging back works after a resume too —
//! not just within a session. So any size of book fits the 380 KB budget; the
//! only cost is the one-time replay when resuming deep into a book.
//!
//! The reading position persists via [`Progress`]: restored on open, saved
//! on exit. Autosave on sleep/power-loss arrives with the device-services
//! phase (sleep/wake); until then a place is committed when you leave the
//! book, which is the normal way out.
//!
//! Layout ([`wrap_page`]) is a pure function of text + width + row count, so
//! it is unit-tested without any storage or panel.

use alloc::borrow::Cow;
use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::{Button, DeviceModel, InputEvent, Storage, StorageError, TiltDirection};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::progress::Progress;
use crate::render::{Align, Element, Font, RenderCtx};
use crate::ui::{text, widgets, METRICS};

/// Bytes read per page layout. Far larger than any one page of text (~2 KB of
/// Latin, a few KB of denser scripts), so a full window means "more follows"
/// and a short window means end-of-file — that gap is how [`ReaderActivity`]
/// knows it is on the last page without a separate file-size query.
const WINDOW_BYTES: usize = 8192;

/// Logical pixels per text line. A calibration knob, not just a constant: the
/// body font's real height on glass wants tuning against a device.
const LINE_HEIGHT: i32 = 28;

/// Top of the first text line, below the title strip.
const TEXT_TOP: i32 = 52;

/// Gap between the last text line and the button-sheet strip.
const BOTTOM_GAP: i32 = 8;

/// Cap on the back-navigation stack (one `u64` per page). Bounds memory on a
/// marathon single-session read — far more history than a reader ever pages
/// back through, so the only effect of the cap is how far back paging can
/// reach after thousands of pages.
const MAX_BACK: usize = 1024;

/// A plain-text book open at some page. Large enough (the window buffer) that
/// `activities` boxes this variant rather than bloating every `ActivityState`.
pub struct ReaderActivity {
    /// Absolute book path — the title and the saved reading place key off it
    /// (for an EPUB this is the `.epub` itself, not its text cache).
    path: String,
    /// Where the readable text actually lives, and what every streaming page
    /// read pages through: the book itself for `.txt`, or the decoded
    /// plain-text cache for an EPUB (built once, on open — see [`crate::book`]).
    content_path: String,
    /// Title shown at the top: the file name without directory or extension.
    title: String,
    /// Byte offset of the first character on the current page.
    offset: u64,
    /// Byte offset where the next page begins (== `offset` only on an empty
    /// book).
    next_offset: u64,
    /// Offsets of pages already shown, newest at the back — Prev pops the
    /// back, and [`MAX_BACK`] caps it by dropping the oldest at the front.
    back: VecDeque<u64>,
    /// The current page, word-wrapped and ready to draw. Recomputed on every
    /// navigation so `render` stays a pure function of state (never reads
    /// storage).
    lines: Vec<String>,
    /// No more content after this page.
    at_end: bool,
    /// Set when a read failed (card pulled mid-book); the screen says so.
    error: Option<StorageError>,
    /// Wrap width in pixels (screen width less both margins).
    content_width: u32,
    /// Text lines that fit between the title and the button sheet.
    lines_per_page: usize,
    /// `Some(message)` when the book can't be paged: Markdown (still awaiting a
    /// styling pass) or an EPUB that failed to decode. The reader shows the
    /// notice instead of rendering, and pages/persists nothing. `None` once
    /// there is text to page — a `.txt` or a decoded EPUB cache.
    notice: Option<&'static str>,
    /// Reusable [`WINDOW_BYTES`] read buffer, allocated for the reader's life.
    window: Vec<u8>,
}

impl ReaderActivity {
    /// Open `path`, resuming at its saved place (or the start), and lay out
    /// the first page. `model` fixes the wrap geometry for the session. An
    /// EPUB is decoded to a plain-text cache here (once), and the reader then
    /// pages that cache exactly like a `.txt`.
    pub fn open(path: String, model: DeviceModel, storage: &mut dyn Storage) -> Self {
        let title = display_name(&path).to_string();
        let (content_path, notice) = resolve_content(&path, storage);
        // A not-yet-renderable book opens at the start next time too; don't
        // disturb any saved place, and don't waste a read we won't render.
        let saved = if notice.is_some() {
            0
        } else {
            Progress::load(storage).position_for(&path).unwrap_or(0)
        };
        let (content_width, lines_per_page) = geometry(model);
        let mut reader = Self {
            path,
            content_path,
            title,
            offset: 0,
            next_offset: 0,
            back: VecDeque::new(),
            lines: Vec::new(),
            at_end: notice.is_some(),
            error: None,
            content_width,
            lines_per_page,
            notice,
            window: vec![0u8; WINDOW_BYTES],
        };
        if reader.notice.is_some() {
            return reader;
        }
        // Rebuild the back-navigation chain from the book's start up to the
        // saved place, so paging back works after a resume — not just within
        // one session. Word-wrap is path-dependent from byte 0, so the true
        // earlier page starts can only be found by replaying from there.
        reader.rebuild_to(storage, saved);
        reader.layout(storage);
        // A saved place past a shrunk/edited book lays out empty; fall back to
        // the start rather than stranding the reader on a blank end page.
        if reader.error.is_none() && reader.lines.is_empty() && reader.offset != 0 {
            reader.offset = 0;
            reader.back.clear();
            reader.layout(storage);
        }
        reader
    }

    /// Rebuild [`back`](Self::back) to the page starts from the book's
    /// beginning up to `target`, leaving [`offset`](Self::offset) on the page
    /// that contains `target` (its own start). Streams one page-measure read
    /// per page from 0 to `target`; a persisted page index would make this
    /// O(1) if deep-resume opens ever drag.
    fn rebuild_to(&mut self, storage: &mut dyn Storage, target: u64) {
        self.back.clear();
        let mut start = 0u64;
        while start < target {
            let Some(next) = self.page_end(storage, start) else {
                break; // end of file before `target` (book shrank): stop here
            };
            if next > target {
                break; // the page at `start` contains `target`
            }
            push_bounded(&mut self.back, start, MAX_BACK);
            start = next;
        }
        self.offset = start;
        self.next_offset = start;
    }

    /// Byte offset where the page starting at `start` ends (the next page's
    /// start), or `None` at end of file. Measures without building the display
    /// lines, so rebuilding the chain doesn't churn the heap.
    fn page_end(&mut self, storage: &mut dyn Storage, start: u64) -> Option<u64> {
        let n = storage
            .read_at(&self.content_path, start, &mut self.window)
            .ok()?;
        if n == 0 {
            return None;
        }
        let consumed = page_bytes(
            valid_prefix(&self.window[..n]),
            self.content_width,
            self.lines_per_page,
        );
        // Mirror `layout`: an invalid first byte advances one so nothing stalls.
        Some(if consumed == 0 {
            start + 1
        } else {
            start + consumed as u64
        })
    }

    /// Read the window at `offset` and wrap the current page from it.
    fn layout(&mut self, storage: &mut dyn Storage) {
        let n = match storage.read_at(&self.content_path, self.offset, &mut self.window) {
            Ok(n) => n,
            Err(e) => {
                self.error = Some(e);
                self.lines.clear();
                self.at_end = true;
                return;
            }
        };
        self.error = None;
        // A window can end mid-UTF-8 (or a corrupt byte can appear); wrap only
        // the valid prefix. A page consumes far less than the window, so
        // trimming the tail never changes the page's byte count.
        let text = valid_prefix(&self.window[..n]);
        let (lines, consumed) = wrap_page(text, self.content_width, self.lines_per_page);
        self.lines = lines;
        if consumed == 0 && n > 0 {
            // First byte was invalid UTF-8 (binary junk in a .txt): step past
            // it so paging never stalls. Real text never reaches here.
            // ponytail: 1 byte at a time through garbage; fine, it's an edge.
            self.next_offset = self.offset + 1;
            self.at_end = false;
        } else {
            self.next_offset = self.offset + consumed as u64;
            // Consumed everything we read *and* the read stopped short of a
            // full window => we reached EOF: this is the last page.
            self.at_end = consumed == n && n < WINDOW_BYTES;
        }
    }

    fn next_page(&mut self, storage: &mut dyn Storage) -> Outcome {
        if self.at_end {
            return Outcome::Stay(RenderRequest::None);
        }
        push_bounded(&mut self.back, self.offset, MAX_BACK);
        self.offset = self.next_offset;
        self.layout(storage);
        Outcome::Stay(RenderRequest::Fast)
    }

    fn prev_page(&mut self, storage: &mut dyn Storage) -> Outcome {
        let Some(previous) = self.back.pop_back() else {
            return Outcome::Stay(RenderRequest::None);
        };
        self.offset = previous;
        self.layout(storage);
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Commit the current place and leave the book. A not-yet-renderable book
    /// has no place worth saving.
    fn exit(&mut self, storage: &mut dyn Storage) -> Outcome {
        if self.notice.is_none() {
            let mut progress = Progress::load(storage);
            progress.set(&self.path, self.offset);
            let _ = progress.save(storage);
        }
        Outcome::Pop
    }
}

impl Activity for ReaderActivity {
    fn name(&self) -> &'static str {
        "reader"
    }

    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        let storage = ctx.storage;
        match event {
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => {
                self.next_page(storage)
            }
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => self.prev_page(storage),
            Event::Input(InputEvent::Tilt(TiltDirection::Forward)) => self.next_page(storage),
            Event::Input(InputEvent::Tilt(TiltDirection::Backward)) => self.prev_page(storage),
            // Back (tap or hold) saves the place and returns to the list.
            Event::Input(InputEvent::Press(Button::Back) | InputEvent::LongPress(Button::Back)) => {
                self.exit(storage)
            }
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Vec<Element<'_>> {
        let w = ctx.dimensions.width;

        // Title strip: the book name, centered, small print.
        let mut elements = alloc::vec![Element::Text {
            text: Cow::Borrowed(self.title.as_str()),
            font: Font::Small,
            align: Align::Center,
            x: (w / 2) as i32,
            y: 24,
            color: BinaryColor::On,
        },];

        if let Some(message) = self.notice {
            widgets::note_below_rows(&mut elements, message, 0, w);
            return elements;
        }

        if self.error.is_some() {
            widgets::note_below_rows(&mut elements, "Can't read book", 0, w);
            return elements;
        }

        for (i, line) in self.lines.iter().enumerate() {
            let y = TEXT_TOP + i as i32 * LINE_HEIGHT + LINE_HEIGHT / 2;
            elements.push(Element::Text {
                text: Cow::Borrowed(line.as_str()),
                font: Font::Body,
                align: Align::Left,
                x: METRICS.margin,
                y,
                color: BinaryColor::On,
            });
        }

        // A quiet end-of-book marker under the last line.
        if self.at_end {
            let y = TEXT_TOP + self.lines.len() as i32 * LINE_HEIGHT + LINE_HEIGHT / 2;
            elements.push(Element::Text {
                text: Cow::Borrowed("· End ·"),
                font: Font::Small,
                align: Align::Center,
                x: (w / 2) as i32,
                y,
                color: BinaryColor::On,
            });
        }
        elements
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: None,
            left: Some("Prev"),
            right: Some("Next"),
        }
    }
}

/// Wrap width and rows-per-page for a device, in portrait. The panel is
/// natively landscape, so the logical (portrait) width is its native height.
fn geometry(model: DeviceModel) -> (u32, usize) {
    let g = model.geometry();
    let screen_w = g.height; // portrait width
    let screen_h = g.width as i32; // portrait height
    let content_width = screen_w - 2 * METRICS.margin as u32;
    let text_bottom = screen_h - METRICS.sheet_height as i32 - BOTTOM_GAP;
    let lines_per_page = ((text_bottom - TEXT_TOP) / LINE_HEIGHT).max(1) as usize;
    (content_width, lines_per_page)
}

/// Book title for the strip: file name without directory or extension.
fn display_name(path: &str) -> &str {
    let name = path.rsplit_once('/').map(|(_, n)| n).unwrap_or(path);
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

/// Push `value` as the newest back-nav entry, dropping the oldest once the
/// stack reaches `cap`. Keeps the back stack bounded without affecting the
/// correctness of paging back through recent pages.
fn push_bounded(stack: &mut VecDeque<u64>, value: u64, cap: usize) {
    if stack.len() >= cap {
        stack.pop_front();
    }
    stack.push_back(value);
}

/// A recognised book format, by file extension.
enum Format {
    /// Plain text (`.txt` and anything unrecognised): read directly.
    Text,
    /// Markdown: still awaits a real styling pass, so it shows a notice.
    Markdown,
    /// EPUB: decoded to a plain-text cache, which is then read as text.
    Epub,
}

fn format_of(path: &str) -> Format {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some(ext) if ext.eq_ignore_ascii_case("epub") => Format::Epub,
        Some(ext) if ext.eq_ignore_ascii_case("md") => Format::Markdown,
        _ => Format::Text,
    }
}

/// Decide where a book's readable text lives and whether it can be rendered.
/// Returns the content path to page through and, if the book can't be shown, a
/// notice to display instead. An EPUB is decoded to its text cache here (built
/// on first open); a decode failure degrades to a notice rather than an error
/// screen, and saves no reading position.
fn resolve_content(path: &str, storage: &mut dyn Storage) -> (String, Option<&'static str>) {
    match format_of(path) {
        Format::Text => (path.to_string(), None),
        Format::Markdown => (path.to_string(), Some("Markdown support coming soon")),
        Format::Epub => match crate::book::open_epub_as_text(path, storage) {
            Ok(cache) => (cache, None),
            // A decode that ran out of heap gets its own message; everything
            // else (bad zip, malformed EPUB) is one generic notice.
            Err(crate::book::EpubError::OutOfMemory) => {
                (path.to_string(), Some("Book too large to open"))
            }
            Err(_) => (path.to_string(), Some("Can't open this EPUB")),
        },
    }
}

/// The valid UTF-8 prefix of `bytes` (everything up to the first invalid
/// byte, e.g. a window that ends mid-character), or `""` if the very first
/// byte is invalid.
fn valid_prefix(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes)
        .unwrap_or_else(|e| core::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or(""))
}

/// Wrap `text` into at most `lines_per_page` display lines that each fit
/// `max_width` pixels, returning the lines and how many bytes of `text` they
/// consumed (where the next page begins). Pure: same inputs, same output,
/// independent of any offset the caller reads `text` from.
fn wrap_page(text: &str, max_width: u32, lines_per_page: usize) -> (Vec<String>, usize) {
    let mut lines = Vec::new();
    let mut pos = 0;
    while lines.len() < lines_per_page && pos < text.len() {
        let (line, consumed) = next_line(&text[pos..], max_width);
        lines.push(line);
        // `next_line` always advances at least one byte while input remains,
        // so this loop cannot spin.
        pos += consumed;
    }
    (lines, pos)
}

/// How many bytes of `text` a page consumes — [`wrap_page`] without building
/// the display lines. Used to walk page boundaries when rebuilding the
/// back-navigation chain, where holding every page's lines would churn the
/// heap. Each line's `String` is built and dropped immediately, so at most
/// one is alive at a time.
fn page_bytes(text: &str, max_width: u32, lines_per_page: usize) -> usize {
    let mut rows = 0;
    let mut pos = 0;
    while rows < lines_per_page && pos < text.len() {
        let (_, consumed) = next_line(&text[pos..], max_width);
        pos += consumed;
        rows += 1;
    }
    pos
}

/// Take one display line off the front of `s`: characters up to `max_width`
/// pixels, broken at the last space where possible, else hard-broken inside
/// an over-long word. A `\n` ends the line and is consumed; `\r` is dropped;
/// `\t` renders as a space. Returns the line text and the bytes of `s`
/// consumed (which includes any trailing break character).
fn next_line(s: &str, max_width: u32) -> (String, usize) {
    let font = text::body_font();
    let mut line = String::new();
    // The last soft break seen: (bytes of `line` to keep, bytes of `s` to
    // consume through the space).
    let mut soft_break: Option<(usize, usize)> = None;

    for (i, ch) in s.char_indices() {
        if ch == '\n' {
            return (line, i + ch.len_utf8());
        }
        if ch == '\r' {
            continue;
        }
        let display = if ch == '\t' { ' ' } else { ch };
        let before = line.len();
        line.push(display);
        if before > 0 && text::width(&font, &line) > max_width {
            line.truncate(before); // drop the char that overflowed
            return match soft_break {
                Some((keep, consumed)) => {
                    line.truncate(keep);
                    (line, consumed)
                }
                // No space to break on: hard-break right before this char.
                None => (line, i),
            };
        }
        if display == ' ' {
            soft_break = Some((before, i + ch.len_utf8()));
        }
    }
    (line, s.len())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;
    use std::vec::Vec;

    use super::*;

    /// Reconstruct the source text a page consumed, for asserting that
    /// `consumed` lands exactly where the visible characters end.
    fn joined(lines: &[String]) -> String {
        lines.join("|")
    }

    #[test]
    fn geometry_gives_a_sane_page_on_both_devices() {
        for model in [DeviceModel::X3, DeviceModel::X4] {
            let (width, rows) = geometry(model);
            assert!(width > 200, "content width too small: {width}");
            assert!((10..40).contains(&rows), "unexpected row count: {rows}");
        }
    }

    #[test]
    fn wraps_words_onto_multiple_lines_without_splitting_them() {
        // A width that fits a couple of words per line at the body font.
        let text = "the quick brown fox jumps over the lazy dog";
        let (lines, consumed) = wrap_page(text, 120, 10);
        assert_eq!(consumed, text.len(), "all text consumed");
        // No line exceeds the width and no word is broken (each token intact).
        for line in &lines {
            assert!(text::width(&text::body_font(), line) <= 120);
        }
        assert!(lines.len() > 1, "should wrap onto several lines");
        // Every original word survives, in order.
        let flat: String = joined(&lines).split('|').collect::<Vec<_>>().join(" ");
        assert_eq!(
            flat.split_whitespace().collect::<Vec<_>>(),
            text.split_whitespace().collect::<Vec<_>>()
        );
    }

    #[test]
    fn honors_explicit_newlines_and_blank_lines() {
        let text = "one\n\nthree";
        let (lines, consumed) = wrap_page(text, 1000, 10);
        assert_eq!(lines, ["one", "", "three"]);
        assert_eq!(consumed, text.len());
    }

    #[test]
    fn hard_breaks_a_word_longer_than_the_line() {
        // One word with no spaces, far wider than a narrow line: it must break
        // across lines instead of overflowing, and lose no characters.
        let text = "supercalifragilisticexpialidocious";
        let (lines, consumed) = wrap_page(text, 80, 10);
        assert!(lines.len() > 1, "long word must wrap");
        assert_eq!(lines.concat(), text, "no characters lost in a hard break");
        assert_eq!(consumed, text.len());
    }

    #[test]
    fn stops_after_filling_a_page_and_reports_the_boundary() {
        // Ten short lines but only room for three: consumed marks the start of
        // line four so the next page continues cleanly.
        let text = "a\nb\nc\nd\ne\n";
        let (lines, consumed) = wrap_page(text, 1000, 3);
        assert_eq!(lines, ["a", "b", "c"]);
        assert_eq!(consumed, 6, "consumed 'a\\nb\\nc\\n' (6 bytes)");
        // The next page picks up exactly where this one stopped.
        let (rest, _) = wrap_page(&text[consumed..], 1000, 3);
        assert_eq!(rest, ["d", "e"]);
    }

    #[test]
    fn empty_text_yields_no_lines() {
        let (lines, consumed) = wrap_page("", 500, 20);
        assert!(lines.is_empty());
        assert_eq!(consumed, 0);
    }

    #[test]
    fn multibyte_text_consumes_on_char_boundaries() {
        // Accented Latin (2-byte chars): consumed must be a valid byte index
        // so the next window starts on a char boundary.
        let text = "café crème brûlée déjà vu\nsuite";
        let (lines, consumed) = wrap_page(text, 90, 10);
        assert!(text.is_char_boundary(consumed));
        assert!(!lines.is_empty());
    }

    #[test]
    fn display_name_strips_directory_and_extension() {
        assert_eq!(display_name("/Books/War and Peace.txt"), "War and Peace");
        assert_eq!(display_name("/notes"), "notes");
        assert_eq!(display_name("plain.md"), "plain");
    }

    #[test]
    fn back_stack_is_bounded_and_drops_the_oldest() {
        let mut stack = VecDeque::new();
        for i in 0..5 {
            push_bounded(&mut stack, i, 3);
        }
        // Only the three newest survive, newest at the back (where Prev pops).
        assert_eq!(stack.into_iter().collect::<Vec<_>>(), [2, 3, 4]);
    }

    #[test]
    fn format_is_detected_by_extension() {
        assert!(matches!(format_of("/a.txt"), Format::Text));
        assert!(matches!(format_of("/README"), Format::Text)); // no extension
        assert!(matches!(format_of("/book.epub"), Format::Epub));
        assert!(matches!(format_of("/book.EPUB"), Format::Epub)); // case-insensitive
        assert!(matches!(format_of("/notes.md"), Format::Markdown));
        assert!(matches!(format_of("/notes.MD"), Format::Markdown));
    }
}
