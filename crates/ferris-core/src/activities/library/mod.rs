//! Library file browser screen: the *view* over a [`FileBrowser`].
//!
//! File browser UX: wrap-around selection,
//! long-press Next/Prev jumps a page, Confirm descends into directories,
//! Back climbs one level (re-selecting the directory you came out of; at
//! the root it leaves the browser), long-press Back jumps to the root.
//! Rows show a folder/document icon, the file name without its extension, and
//! the extension or directory chevron as the right-aligned value; the footer
//! shows the full current path, left-truncated so the deepest directory stays
//! visible.
//!
//! Navigation and directory reads live in [`browser::FileBrowser`]; this
//! module only translates input into browser calls and draws its state.
//! Opening a book records it in the recent-books list and pushes the TXT
//! reader on it; Back from the reader returns here.

mod browser;

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::{Button, DeviceModel, InputEvent, Storage, StorageError};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::recents::RecentBooks;
use crate::render::RenderCtx;
use crate::typography::{Align, Font};
use crate::ui::{widgets, METRICS};
use crate::Direction;

use browser::{Ascend, Entry, FileBrowser, Opened, BOOK_EXTENSIONS};

/// Vertical strip reserved above the button sheet for the path footer.
const PATH_FOOTER_RESERVED: i32 = 28;
/// Extra footer strip used only when a contextual long-press hint is visible.
const LONG_PRESS_HINT_RESERVED: i32 = 24;

pub struct LibraryActivity {
    browser: FileBrowser,
    decode_hint: String,
}

impl LibraryActivity {
    /// Open the browser at the storage root.
    pub fn new(storage: &mut dyn Storage) -> Self {
        let mut activity = Self {
            browser: FileBrowser::open(storage),
            decode_hint: String::new(),
        };
        activity.refresh_decode_hint();
        activity
    }

    fn refresh_decode_hint(&mut self) {
        self.decode_hint.clear();
        let Some((dir, name)) = self.browser.selected_book() else {
            return;
        };
        let Some(needed) = dir
            .len()
            .checked_add(name.len())
            .and_then(|len| len.checked_add(1))
        else {
            return;
        };
        if self.decode_hint.try_reserve(needed).is_err() {
            return;
        }
        if dir != "/" {
            self.decode_hint.push_str(dir);
        }
        self.decode_hint.push('/');
        self.decode_hint.push_str(name);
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
                if let Ok(mut recents) = RecentBooks::load(storage) {
                    recents.record(&path);
                    let _ = recents.save(storage);
                }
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

    fn page_and_hint(&self, model: DeviceModel) -> (usize, Option<&'static str>) {
        let entries = self.browser.entries();
        if entries.is_empty() {
            return (rows_per_page(model, false), None);
        }

        let root_jump = self.browser.path() != "/";
        let mut page = rows_per_page(model, root_jump);
        let mut page_jump = entries.len() > page;
        if page_jump && !root_jump {
            page = rows_per_page(model, true);
            page_jump = entries.len() > page;
        }
        let hint = match (page_jump, root_jump) {
            (true, true) => Some("Hold Up/Down: page | Hold Back: root"),
            (true, false) => Some("Hold Up/Down: page"),
            (false, true) => Some("Hold Back: root"),
            (false, false) => None,
        };
        (page, hint)
    }
}

impl Activity for LibraryActivity {
    fn name(&self) -> &'static str {
        "library"
    }

    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        let Ctx { model, storage, .. } = ctx;
        let outcome = match event {
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                stay_if(self.browser.move_selection(Direction::Forward))
            }
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                stay_if(self.browser.move_selection(Direction::Backward))
            }
            Event::Action(InputEvent::LongPress(Button::Down | Button::Right)) => stay_if(
                self.browser
                    .page(self.page_and_hint(model).0, Direction::Forward),
            ),
            Event::Action(InputEvent::LongPress(Button::Up | Button::Left)) => stay_if(
                self.browser
                    .page(self.page_and_hint(model).0, Direction::Backward),
            ),
            Event::Action(InputEvent::Press(Button::Confirm)) => {
                if self.browser.error().is_some() {
                    self.browser.reload(storage);
                    Outcome::Stay(RenderRequest::Navigate)
                } else {
                    self.open_selected(storage)
                }
            }
            Event::Action(InputEvent::Press(Button::Back)) => match self.browser.ascend(storage) {
                // Ascending swaps the whole list like a descent — a Navigate
                // (counts); leaving the root pops out of the Library entirely.
                Ascend::Moved => Outcome::Stay(RenderRequest::Navigate),
                Ascend::LeftRoot => Outcome::Pop,
            },
            Event::Action(InputEvent::LongPress(Button::Back)) => {
                stay_if(self.browser.jump_to_root(storage))
            }
            _ => Outcome::Stay(RenderRequest::None),
        };
        self.refresh_decode_hint();
        outcome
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
        let (page, long_press_hint) = self.page_and_hint(ctx.model);
        let selected = self.browser.selected();
        let page_start = (selected / page) * page;

        let mut body: Vec<Widget<'_>> = Vec::new();
        if body
            .try_reserve_exact(page + 3 + usize::from(long_press_hint.is_some()) * 2)
            .is_err()
        {
            return Widget::Skip;
        }
        if entries.is_empty() {
            body.push(widgets::note(self.empty_message()));
        } else {
            for (row, entry) in entries.iter().skip(page_start).take(page).enumerate() {
                let index = page_start + row;
                let (label, value) = row_content(entry);
                body.push(widgets::library_row(
                    Cow::Borrowed(label),
                    value,
                    entry.is_dir,
                    index == selected,
                    content_w,
                ));
            }
        }

        // Right-edge scrollbar overlay, aligned to the first row (the header's
        // measured height), only when the list spans multiple pages.
        let list_top = crate::layout::screen_header_height() as i32;
        if let Some(bar) = widgets::scrollbar(entries.len(), page, page_start, w, list_top) {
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
        if let Some(hint) = long_press_hint {
            body.push(Widget::Spacer { height: 8 });
            body.push(widgets::text(
                Cow::Borrowed(hint),
                Font::Small,
                Align::Center,
            ));
        }
        widgets::screen(title, body)
    }

    fn button_labels(&self) -> ButtonLabels {
        let has_entries = !self.browser.entries().is_empty();
        ButtonLabels {
            back: Some("Back"),
            confirm: if self.browser.error().is_some() {
                Some("Retry")
            } else {
                self.browser.selected_entry().map(
                    |entry| {
                        if entry.is_dir {
                            "Open"
                        } else {
                            "Select"
                        }
                    },
                )
            },
            left: has_entries.then_some("Up"),
            right: has_entries.then_some("Down"),
        }
    }

    fn book_hint(&self) -> Option<&str> {
        (!self.decode_hint.is_empty()).then_some(self.decode_hint.as_str())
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
fn rows_per_page(model: DeviceModel, long_press_hint: bool) -> usize {
    let h = model.geometry().width() as i32;
    let list_space = h
        - METRICS.list_top
        - METRICS.sheet_height as i32
        - PATH_FOOTER_RESERVED
        - if long_press_hint {
            LONG_PRESS_HINT_RESERVED
        } else {
            0
        };
    ((list_space / METRICS.row_height) as usize).max(1)
}

/// Bare directory name plus a chevron, or the file stem plus extension.
fn row_content(entry: &Entry) -> (&str, &'static str) {
    if entry.is_dir {
        (&entry.name, ">")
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
        (stem, value)
    }
}
