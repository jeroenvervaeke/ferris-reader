//! The reader: page through a book and render one screen at a time.
//!
//! This activity is a thin controller now. It resolves what to read (a `.txt`
//! directly, or an EPUB via its decoded block cache — see [`crate::book`]),
//! restores and persists the reading position, turns button/tilt input into
//! page moves, and draws the current page. All the layout work — streaming the
//! book, wrapping it, and tracking the resumable position and back-stack —
//! lives in the format-agnostic [`Pager`], which pages any [`Document`].
//!
//! [`Document`]: crate::doc::Document

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;

use ferris_hal::{Button, DeviceModel, InputEvent, Storage, TiltDirection};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::doc::paginate::{PageItem, Pager};
use crate::doc::structured::StructuredDocument;
use crate::doc::text::TextDocument;
use crate::doc::Document;
use crate::layout::{MainAlign, Widget};
use crate::progress::Progress;
use crate::render::RenderCtx;
use crate::typography::{Align, Font};
use crate::ui::{widgets, METRICS};

/// Height of the title strip (the centered book name plus the gap under it),
/// above the page content.
const TITLE_STRIP: u32 = 44;

/// Vertical gap under the title line before the page body.
const TITLE_GAP: u32 = 24;

/// Space reserved under the page for the end-of-book marker, so a full final
/// page plus the marker still clears the button sheet.
const END_ROOM: u32 = 28;

/// Gap between the page content and the button-sheet strip.
const BOTTOM_GAP: u32 = 8;

/// A book open at some page. Boxed by `activities` (it carries the pager's page
/// buffers) rather than widening every other, small `ActivityState` variant.
pub struct ReaderActivity {
    /// Absolute book path — the title and the saved reading place key off it
    /// (for an EPUB this is the `.epub` itself, not its block cache).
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
    /// the wrap geometry for the session. An EPUB is decoded to a structured
    /// block cache here (once); the reader then pages that cache through a
    /// [`StructuredDocument`], a `.txt` through a [`TextDocument`].
    /// `disable_cache` (the debug setting) forces the EPUB to re-decode instead
    /// of reusing its cache.
    pub fn open(
        path: String,
        model: DeviceModel,
        disable_cache: bool,
        storage: &mut dyn Storage,
    ) -> Self {
        let title = display_name(&path).to_string();
        let (content, notice) = resolve_content(&path, disable_cache, storage);
        let pager = content.map(|content| {
            let (content_width, page_height) = geometry(model);
            let doc: Box<dyn Document + Send> = match content {
                Content::Text(p) => Box::new(TextDocument::new(p)),
                Content::Structured(p) => Box::new(StructuredDocument::new(p)),
            };
            let mut pager = Pager::open(doc, content_width, page_height, storage);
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

    fn scene(&self, _ctx: RenderCtx) -> Widget<'_> {
        // Title strip: the book name, centered, small print.
        let mut children = vec![
            widgets::text(
                Cow::Borrowed(self.title.as_str()),
                Font::Small,
                Align::Center,
            ),
            Widget::Spacer { height: TITLE_GAP },
        ];

        if let Some(message) = self.notice {
            children.push(widgets::note(message));
            return body(children);
        }
        let pager = self.pager.as_ref().expect("no notice implies a pager");
        if pager.errored() {
            children.push(widgets::note("Can't read book"));
            return body(children);
        }

        for i in 0..pager.item_count() {
            match pager.item(i) {
                Some(PageItem::Line { text: "", font }) => {
                    // A blank spacer between paragraphs keeps its line height.
                    children.push(Widget::Spacer {
                        height: font.line_advance(),
                    });
                }
                Some(PageItem::Line { text, font }) => {
                    children.push(widgets::text(Cow::Borrowed(text), font, Align::Left));
                }
                Some(PageItem::Image(image)) => children.push(Widget::Image {
                    id: image.id,
                    w: image.width as u32,
                    h: image.height as u32,
                }),
                Some(PageItem::Rule) => children.push(Widget::Rule { weight: 2 }),
                None => {}
            }
        }

        // A quiet end-of-book marker under the last line.
        if pager.at_end() {
            children.push(Widget::Spacer { height: 8 });
            children.push(widgets::text(
                Cow::Borrowed("· End ·"),
                Font::Small,
                Align::Center,
            ));
        }
        body(children)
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

/// The reader body frame: `children` stacked from the top, inset by the side
/// margins. The app lays this into the area above the button sheet.
fn body(children: alloc::vec::Vec<Widget<'_>>) -> Widget<'_> {
    widgets::margin(Widget::Column {
        spacing: 0,
        main_align: MainAlign::Start,
        children,
    })
}

/// Wrap width and page-height budget for a device, in portrait. The panel is
/// natively landscape, so the logical (portrait) width is its native height. The
/// budget leaves room for the title strip, the bottom gap, and the end marker so
/// content never collides with the button sheet.
fn geometry(model: DeviceModel) -> (u32, u32) {
    let g = model.geometry();
    let screen_w = g.height; // portrait width
    let screen_h = g.width; // portrait height
    let content_width = screen_w - 2 * METRICS.margin as u32;
    // The app insets the body by content_top and the sheet; the title strip,
    // bottom gap and end-marker room live inside what's left.
    let reserved = METRICS.content_top + METRICS.sheet_height + TITLE_STRIP + BOTTOM_GAP + END_ROOM;
    let page_height = screen_h
        .saturating_sub(reserved)
        .max(Font::Body.line_advance());
    (content_width, page_height)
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
    /// EPUB: decoded to a structured block cache, then paged from it.
    Epub,
}

fn format_of(path: &str) -> Format {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some(ext) if ext.eq_ignore_ascii_case("epub") => Format::Epub,
        Some(ext) if ext.eq_ignore_ascii_case("md") => Format::Markdown,
        _ => Format::Text,
    }
}

/// A book's readable content: the path to page through, and which document
/// reads it — a plain-text file, or an EPUB's structured block cache.
enum Content {
    Text(String),
    Structured(String),
}

/// Decide where a book's readable content lives and whether it can be rendered.
/// Returns the content to page through (`None` when it can't be shown) and, in
/// that case, a notice to display instead. An EPUB is decoded to its block cache
/// here (built on first open, or every open when `disable_cache` is set); a
/// decode failure degrades to a notice rather than an error screen, and saves no
/// reading position.
fn resolve_content(
    path: &str,
    disable_cache: bool,
    storage: &mut dyn Storage,
) -> (Option<Content>, Option<&'static str>) {
    match format_of(path) {
        Format::Text => (Some(Content::Text(path.to_string())), None),
        Format::Markdown => (None, Some("Markdown support coming soon")),
        Format::Epub => match crate::book::open_epub(path, storage, disable_cache) {
            Ok(cache) => (Some(Content::Structured(cache)), None),
            // A decode that ran out of heap gets its own message; everything
            // else (bad zip, malformed EPUB) is one generic notice.
            Err(crate::book::EpubError::OutOfMemory) => (None, Some("Book too large to open")),
            Err(_) => (None, Some("Can't open this EPUB")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_gives_a_sane_page_on_both_devices() {
        for model in [DeviceModel::X3, DeviceModel::X4] {
            let (width, page_height) = geometry(model);
            assert!(width > 200, "content width too small: {width}");
            // The budget must hold a screenful of body lines, but not the whole
            // panel (the sheet, title strip and margins are reserved).
            let rows = page_height / Font::Body.line_advance();
            assert!((10..40).contains(&rows), "unexpected rows-per-page: {rows}");
            assert!(
                page_height < model.geometry().width,
                "budget leaves no chrome room"
            );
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
