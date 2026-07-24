//! Library file browser screen: the *view* over a [`FileBrowser`].
//!
//! File browser UX: wrap-around selection,
//! long-press Next/Prev jumps a page, Confirm descends into directories,
//! Back climbs one level (re-selecting the directory you came out of; at
//! the root it leaves the browser), long-press Back jumps to the root.
//! Rows show the file name without its extension, the extension as the
//! right-aligned value, directories as `[name]`; the footer shows the full
//! current path, left-truncated so the deepest directory stays visible.
//!
//! Navigation and directory reads live in [`browser::FileBrowser`]; this
//! module only translates input into browser calls and draws its state.
//! Opening a book records it in the recent-books list and pushes the TXT
//! reader on it; Back from the reader returns here.

mod browser;

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;

use crate::render::Ink;
use ferris_hal::{Button, DeviceModel, InputEvent, Storage, StorageError};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::recents::RecentBooks;
use crate::render::{Element, RenderCtx};
use crate::ui::{widgets, METRICS};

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

    /// Confirm: descend into a directory, or open the chosen book.
    fn open_selected(&mut self, storage: &mut dyn Storage) -> Outcome {
        match self.browser.open_selected(storage) {
            // Navigate, not Full: a directory change swaps the whole list, but
            // paying a ~2.7s full flash on every descent makes browsing crawl.
            // It counts toward the every-N streak (like a page turn) so its
            // ghosting still clears; cursor moves within the folder stay quiet.
            Some(Opened::Directory) => Outcome::Stay(RenderRequest::Navigate),
            Some(Opened::Book(path)) => {
                // Record the pick as most-recent (failures tolerated — nothing
                // for this screen to show), then open it in the reader.
                let mut recents = RecentBooks::load(storage);
                recents.record(&path);
                let _ = recents.save(storage);
                Outcome::Push(ActivityKind::Reader { path })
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
        let Ctx { model, storage, .. } = ctx;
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
            Event::Input(InputEvent::Press(Button::Confirm)) => self.open_selected(storage),
            Event::Input(InputEvent::Press(Button::Back)) => match self.browser.ascend(storage) {
                // Ascending swaps the whole list like a descent — a Navigate
                // (counts); leaving the root pops out of the Library entirely.
                Ascend::Moved => Outcome::Stay(RenderRequest::Navigate),
                Ascend::LeftRoot => Outcome::Pop,
            },
            Event::Input(InputEvent::LongPress(Button::Back)) => {
                stay_if(self.browser.jump_to_root(storage))
            }
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let w = ctx.dimensions.width;
        let content_w = w - 2 * METRICS.margin as u32;
        let path = self.browser.path();

        // Header: the current folder name; the storage medium at the root.
        let title = match path.rfind('/') {
            _ if path == "/" => "SD Card",
            // `cut` is an ASCII '/' byte index, so slicing past it is a valid
            // char boundary; the "" fallback is unreachable.
            Some(cut) => path.get(cut + 1..).unwrap_or(""),
            None => path,
        };

        let entries = self.browser.entries();
        let page = rows_per_page(ctx.model);
        let selected = self.browser.selected();
        let page_start = (selected / page) * page;

        let mut body: Vec<Widget<'_>> = Vec::new();
        if body.try_reserve_exact(page + 3).is_err() {
            return Widget::Skip;
        }
        if entries.is_empty() {
            body.push(widgets::note(self.empty_message()));
        } else {
            for (row, entry) in entries.iter().skip(page_start).take(page).enumerate() {
                let index = page_start + row;
                let (label, value) = row_content(entry);
                body.push(widgets::list_row(
                    label,
                    value,
                    index == selected,
                    content_w,
                ));
            }
        }

        // Right-edge scrollbar overlay, aligned to the first row (the header's
        // measured height), only when the list spans multiple pages.
        let list_top = crate::layout::screen_header_height() as i32;
        if let Some(bar) = scrollbar(entries.len(), page, page_start, w, list_top) {
            body.push(bar);
        }

        // Full path under the list; a trailing `+` marks a capped listing.
        // Left-truncation happens in the widget, and the marker sits at the
        // tail, so it survives truncation.
        body.push(Widget::Spacer { height: 12 });
        if self.browser.truncated() {
            let mut path_line = String::from(path);
            path_line.push_str(" +");
            body.push(widgets::path_footer(Cow::Owned(path_line), content_w));
        } else {
            body.push(widgets::path_footer(Cow::Borrowed(path), content_w));
        }
        widgets::screen(title, body)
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

/// Row label/value: `[name]` for directories (owned, brackets added); the
/// name-without-extension (borrowed straight from the entry — zero-copy for
/// the common case) plus the lowercase extension as the value for files.
fn row_content(entry: &Entry) -> (Cow<'_, str>, &'static str) {
    if entry.is_dir {
        let mut label = String::from("[");
        label.push_str(&entry.name);
        label.push(']');
        (Cow::Owned(label), "")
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
        (Cow::Borrowed(stem), value)
    }
}

/// Right-edge scrollbar overlay, only when the list spans multiple pages: a thin
/// track over the list area with a thumb marking the current page. Returns a
/// [`Widget::Absolute`] (a computed overlay, not flow content) anchored at
/// `list_top`, or `None` when everything fits one page.
fn scrollbar(
    total: usize,
    page: usize,
    page_start: usize,
    screen_w: u32,
    list_top: i32,
) -> Option<Widget<'static>> {
    if total <= page {
        return None;
    }
    let pages = total.div_ceil(page);
    let current = page_start / page;
    let track_height = (page * METRICS.row_height as usize) as u32;
    let x = screen_w as i32 - 8;
    let thumb_height = (track_height / pages as u32).max(8);
    let thumb_top = list_top + (current as u32 * track_height / pages as u32) as i32;
    let mut elements = Vec::new();
    if elements.try_reserve_exact(2).is_err() {
        return Some(Widget::Skip);
    }
    elements.push(Element::Fill {
        x,
        y: list_top,
        w: 2,
        h: track_height,
        color: Ink::Black,
    });
    elements.push(Element::Fill {
        x: x - 2,
        y: thumb_top,
        w: 6,
        h: thumb_height,
        color: Ink::Black,
    });
    Some(Widget::Absolute(elements))
}
