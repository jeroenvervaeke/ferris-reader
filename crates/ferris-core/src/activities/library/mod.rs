//! Library file browser screen: the *view* over a [`FileBrowser`].
//!
//! Mirrors the CrossPoint `FileBrowserActivity` UX: wrap-around selection,
//! long-press Next/Prev jumps a page, Confirm descends into directories,
//! Back climbs one level (re-selecting the directory you came out of; at
//! the root it leaves the browser), long-press Back jumps to the root.
//! Rows show the file name without its extension, the extension as the
//! right-aligned value, directories as `[name]`; the footer shows the full
//! current path, left-truncated so the deepest directory stays visible.
//!
//! Navigation and directory reads live in [`browser::FileBrowser`]; this
//! module only translates input into browser calls and draws its state.
//! Opening a book records it in the recent-books list and stays on the
//! browser — the reader engine that consumes the selection is the next
//! roadmap phase, and this wiring is what it will hook into.

mod browser;

use alloc::string::String;

use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{PrimitiveStyle, Rectangle};
use ferris_hal::{Button, DeviceModel, InputEvent, Storage, StorageError};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::framebuffer::FrameBuffer;
use crate::recents::RecentBooks;
use crate::ui::{text, widgets, METRICS};

use browser::{Ascend, Entry, FileBrowser, Opened, BOOK_EXTENSIONS};

/// Vertical strip reserved above the button sheet for the path footer.
const PATH_FOOTER_RESERVED: i32 = 28;

pub struct LibraryActivity {
    browser: FileBrowser,
}

impl LibraryActivity {
    /// Open the browser at the storage root.
    pub fn new(storage: &mut dyn Storage) -> Self {
        Self {
            browser: FileBrowser::open(storage),
        }
    }

    /// Confirm: descend into a directory, or record the chosen book.
    fn open_selected(&mut self, storage: &mut dyn Storage) -> Outcome {
        match self.browser.open_selected(storage) {
            // Fast, not Full: a directory change swaps the whole list, but
            // paying a ~2.7s full flash on every descent makes browsing
            // crawl. The every-N refresh streak clears any ghosting.
            Some(Opened::Directory) => Outcome::Stay(RenderRequest::Fast),
            Some(Opened::Book(path)) => {
                // Record the pick as most-recent. The reader engine (next
                // phase) will take the selection from here; failures are
                // tolerated at load, nothing for this screen to show.
                let mut recents = RecentBooks::load(storage);
                recents.record(&path);
                let _ = recents.save(storage);
                Outcome::Stay(RenderRequest::None)
            }
            None => Outcome::Stay(RenderRequest::None),
        }
    }

    /// What the empty screen should say instead of rows.
    fn empty_message(&self) -> &'static str {
        match self.browser.error() {
            Some(StorageError::NotAvailable) => "No SD card",
            Some(_) => "Storage error",
            None => "No books here",
        }
    }
}

impl Activity for LibraryActivity {
    fn name(&self) -> &'static str {
        "library"
    }

    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        let Ctx { model, storage } = ctx;
        match event {
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => {
                stay_if(self.browser.move_selection(true))
            }
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => {
                stay_if(self.browser.move_selection(false))
            }
            Event::Input(InputEvent::LongPress(Button::Down | Button::Right)) => {
                stay_if(self.browser.page(rows_per_page(model), true))
            }
            Event::Input(InputEvent::LongPress(Button::Up | Button::Left)) => {
                stay_if(self.browser.page(rows_per_page(model), false))
            }
            Event::Input(InputEvent::Tilt(direction)) => stay_if(
                self.browser
                    .move_selection(direction == ferris_hal::TiltDirection::Forward),
            ),
            Event::Input(InputEvent::Press(Button::Confirm)) => self.open_selected(storage),
            Event::Input(InputEvent::Press(Button::Back)) => match self.browser.ascend(storage) {
                Ascend::Moved => Outcome::Stay(RenderRequest::Fast),
                Ascend::LeftRoot => Outcome::Pop,
            },
            Event::Input(InputEvent::LongPress(Button::Back)) => {
                stay_if(self.browser.jump_to_root(storage))
            }
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn render(&self, ctx: Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, _) = fb.size();
        let path = self.browser.path();

        // Header: the current folder name; the storage medium at the root.
        let title = match path.rfind('/') {
            _ if path == "/" => "SD Card",
            Some(cut) => &path[cut + 1..],
            None => path,
        };
        widgets::header(title, fb);

        let entries = self.browser.entries();
        if entries.is_empty() {
            widgets::note_below_rows(self.empty_message(), 0, fb);
        }

        let page = rows_per_page(ctx.model);
        let selected = self.browser.selected();
        let page_start = (selected / page) * page;
        for (row, entry) in entries.iter().skip(page_start).take(page).enumerate() {
            let index = page_start + row;
            let (label, value) = row_content(entry);
            let label = truncated_label(&label, value, w);
            widgets::row(row, &label, value, index == selected, fb);
        }

        draw_scrollbar(entries.len(), page, page_start, fb);

        // Full path along the bottom; a trailing `+` marks a capped
        // listing. Left-truncation happens in the widget, and the marker
        // sits at the tail, so it survives truncation.
        if self.browser.truncated() {
            let mut path_line = String::from(path);
            path_line.push_str(" +");
            widgets::path_footer(&path_line, fb);
        } else {
            widgets::path_footer(path, fb);
        }
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: Some(match self.browser.selected_entry() {
                Some(entry) if entry.is_dir => "Open",
                _ => "Select",
            }),
            left: Some("Up"),
            right: Some("Down"),
        }
    }
}

/// A selection/navigation change repaints Fast; a no-op costs nothing.
fn stay_if(changed: bool) -> Outcome {
    if changed {
        Outcome::Stay(RenderRequest::Fast)
    } else {
        Outcome::Stay(RenderRequest::None)
    }
}

/// List rows that fit between the header and the path footer. The app is
/// portrait-only, so the logical height is the panel's native width.
fn rows_per_page(model: DeviceModel) -> usize {
    let h = model.geometry().width as i32;
    let list_space = h - METRICS.list_top - METRICS.sheet_height as i32 - PATH_FOOTER_RESERVED;
    ((list_space / METRICS.row_height) as usize).max(1)
}

/// Row label/value: `[name]` for directories; name-without-extension plus
/// the lowercase extension as the value for files.
fn row_content(entry: &Entry) -> (String, &'static str) {
    if entry.is_dir {
        let mut label = String::from("[");
        label.push_str(&entry.name);
        label.push(']');
        (label, "")
    } else {
        let (stem, ext) = match entry.name.rsplit_once('.') {
            Some((stem, ext)) => (stem, ext),
            None => (entry.name.as_str(), ""),
        };
        let value = BOOK_EXTENSIONS
            .iter()
            .find(|e| ext.eq_ignore_ascii_case(e))
            .copied()
            .unwrap_or("");
        (String::from(stem), value)
    }
}

/// Right-truncate a row label with `...` so it never collides with the
/// row's value text.
fn truncated_label(label: &str, value: &str, screen_w: u32) -> String {
    let font = text::body_font();
    let value_w = text::width(&text::small_font(), value);
    let available = screen_w as i32 - 2 * METRICS.margin - 8 - value_w as i32 - 16;
    if text::width(&font, label) as i32 <= available {
        return String::from(label);
    }
    let mut out = String::new();
    for c in label.chars() {
        out.push(c);
        if text::width(&font, &out) as i32 + text::width(&font, "...") as i32 > available {
            out.pop();
            break;
        }
    }
    out.push_str("...");
    out
}

/// Right-edge scrollbar, only when the list spans multiple pages: a thin
/// track over the list area with a thumb marking the current page.
fn draw_scrollbar(total: usize, page: usize, page_start: usize, fb: &mut FrameBuffer) {
    if total <= page {
        return;
    }
    let (w, _) = fb.size();
    let pages = total.div_ceil(page);
    let current = page_start / page;
    let track_top = METRICS.list_top;
    let track_height = (page * METRICS.row_height as usize) as u32;
    let x = w as i32 - 8;
    let _ = Rectangle::new(Point::new(x, track_top), Size::new(2, track_height))
        .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
        .draw(fb);
    let thumb_height = (track_height / pages as u32).max(8);
    let thumb_top = track_top + (current as u32 * track_height / pages as u32) as i32;
    let _ = Rectangle::new(Point::new(x - 2, thumb_top), Size::new(6, thumb_height))
        .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
        .draw(fb);
}
