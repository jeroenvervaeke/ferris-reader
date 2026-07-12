//! The reader: page through a book and render one screen at a time.
//!
//! This activity is a thin controller now. It resolves what to read (a `.txt`
//! directly, or an EPUB via its decoded text cache — see [`crate::book`]),
//! restores and persists the reading position, turns button/tilt input into
//! page moves, and draws the current page. All the layout work — streaming the
//! book, wrapping it, and tracking the resumable position and back-stack —
//! lives in the format-agnostic [`Pager`], which pages any [`Document`].
//!
//! [`Document`]: crate::doc::Document

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::{Button, DeviceModel, InputEvent, Storage, TiltDirection};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::doc::paginate::Pager;
use crate::doc::text::TextDocument;
use crate::progress::Progress;
use crate::render::{Align, Element, Font, RenderCtx};
use crate::ui::{widgets, METRICS};

/// Logical pixels per text line. A calibration knob, not just a constant: the
/// body font's real height on glass wants tuning against a device.
const LINE_HEIGHT: i32 = 28;

/// Top of the first text line, below the title strip.
const TEXT_TOP: i32 = 52;

/// Gap between the last text line and the button-sheet strip.
const BOTTOM_GAP: i32 = 8;

/// A book open at some page. Boxed by `activities` (it carries the pager's page
/// buffers) rather than widening every other, small `ActivityState` variant.
pub struct ReaderActivity {
    /// Absolute book path — the title and the saved reading place key off it
    /// (for an EPUB this is the `.epub` itself, not its text cache).
    path: String,
    /// Title shown at the top: the file name without directory or extension.
    title: String,
    /// `Some(message)` when the book can't be paged: Markdown (still awaiting a
    /// styling pass) or an EPUB that failed to decode. The reader shows the
    /// notice instead of a page, and persists nothing. `None` once there is text
    /// to page — a `.txt` or a decoded EPUB cache — and then [`pager`] is set.
    ///
    /// [`pager`]: Self::pager
    notice: Option<&'static str>,
    /// The layout engine over the book's text; `None` exactly when [`notice`] is
    /// set.
    ///
    /// [`notice`]: Self::notice
    pager: Option<Pager>,
}

impl ReaderActivity {
    /// Open `path`, resuming at its saved place (or the start). `model` fixes
    /// the wrap geometry for the session. An EPUB is decoded to a plain-text
    /// cache here (once); the reader then pages that cache like a `.txt`.
    pub fn open(path: String, model: DeviceModel, storage: &mut dyn Storage) -> Self {
        let title = display_name(&path).to_string();
        let (content_path, notice) = resolve_content(&path, storage);
        let pager = notice.is_none().then(|| {
            let (content_width, lines_per_page) = geometry(model);
            let doc = Box::new(TextDocument::new(content_path));
            let mut pager = Pager::open(doc, content_width, lines_per_page, storage);
            if let Some(saved) = Progress::load(storage).position_for(&path) {
                pager.resume(storage, saved);
            }
            pager
        });
        Self {
            path,
            title,
            notice,
            pager,
        }
    }

    /// Commit the current place and leave the book. A book showing a notice has
    /// no place worth saving.
    fn exit(&mut self, storage: &mut dyn Storage) -> Outcome {
        if let Some(pager) = &self.pager {
            let mut progress = Progress::load(storage);
            progress.set(&self.path, pager.position());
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
        let back_pressed = matches!(
            event,
            Event::Input(InputEvent::Press(Button::Back) | InputEvent::LongPress(Button::Back))
        );

        let Some(pager) = &mut self.pager else {
            // A notice screen: only Back does anything (return to the list).
            return if back_pressed {
                Outcome::Pop
            } else {
                Outcome::Stay(RenderRequest::None)
            };
        };

        let turned = match event {
            Event::Input(InputEvent::Press(Button::Down | Button::Right))
            | Event::Input(InputEvent::Tilt(TiltDirection::Forward)) => pager.next_page(storage),
            Event::Input(InputEvent::Press(Button::Up | Button::Left))
            | Event::Input(InputEvent::Tilt(TiltDirection::Backward)) => pager.prev_page(storage),
            _ if back_pressed => return self.exit(storage),
            _ => return Outcome::Stay(RenderRequest::None),
        };
        // A move at the first/last page changes nothing, so don't repaint.
        Outcome::Stay(if turned {
            RenderRequest::Fast
        } else {
            RenderRequest::None
        })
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
        }];

        if let Some(message) = self.notice {
            widgets::note_below_rows(&mut elements, message, 0, w);
            return elements;
        }
        let pager = self.pager.as_ref().expect("no notice implies a pager");
        if pager.errored() {
            widgets::note_below_rows(&mut elements, "Can't read book", 0, w);
            return elements;
        }

        for i in 0..pager.line_count() {
            let y = TEXT_TOP + i as i32 * LINE_HEIGHT + LINE_HEIGHT / 2;
            elements.push(Element::Text {
                text: Cow::Borrowed(pager.line(i).unwrap_or("")),
                font: Font::Body,
                align: Align::Left,
                x: METRICS.margin,
                y,
                color: BinaryColor::On,
            });
        }

        // A quiet end-of-book marker under the last line.
        if pager.at_end() {
            let y = TEXT_TOP + pager.line_count() as i32 * LINE_HEIGHT + LINE_HEIGHT / 2;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_gives_a_sane_page_on_both_devices() {
        for model in [DeviceModel::X3, DeviceModel::X4] {
            let (width, rows) = geometry(model);
            assert!(width > 200, "content width too small: {width}");
            assert!((10..40).contains(&rows), "unexpected row count: {rows}");
        }
    }

    #[test]
    fn display_name_strips_directory_and_extension() {
        assert_eq!(display_name("/Books/War and Peace.txt"), "War and Peace");
        assert_eq!(display_name("/notes"), "notes");
        assert_eq!(display_name("plain.md"), "plain");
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
