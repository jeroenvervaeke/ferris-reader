//! Library file browser: walk the storage medium and pick a book.
//!
//! Mirrors the CrossPoint `FileBrowserActivity` UX: wrap-around selection,
//! long-press Next/Prev jumps a page, Confirm descends into directories,
//! Back climbs one level (re-selecting the directory you came out of; at
//! the root it leaves the browser), long-press Back jumps to the root.
//! Rows show the file name without its extension, the extension as the
//! right-aligned value, directories as `[name]`; the footer shows the full
//! current path, left-truncated so the deepest directory stays visible.
//!
//! Opening a book currently records it in the recent-books list and stays
//! on the browser — the reader engine that consumes the selection is the
//! next roadmap phase, and this wiring is what it will hook into.
//!
//! Directories are read on demand (one `read_dir` per entry): measured at
//! ~6-9ms over the shared SPI SD card, dwarfed by the e-ink refresh, so no
//! prefetch/caching is worth the complexity.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{PrimitiveStyle, Rectangle};
use ferris_hal::{Button, DeviceModel, DirEntry, InputEvent, Storage, StorageError};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::framebuffer::FrameBuffer;
use crate::recents::RecentBooks;
use crate::ui::{text, widgets, METRICS};

/// File extensions the browser shows (case-insensitive), matching the
/// formats the reader roadmap targets (TXT first, then EPUB; `.md` reads
/// as text). CrossPoint's extra `.xtc`/`.bmp` formats have no planned
/// viewer here.
const BOOK_EXTENSIONS: [&str; 3] = ["epub", "txt", "md"];

/// Listing cap per directory, same value as CrossPoint's `listFiles`
/// (`maxFiles = 200`). The footer shows a `+` when a directory got cut.
pub const MAX_DIR_ENTRIES: usize = 200;

/// Vertical strip reserved above the button sheet for the path footer.
const PATH_FOOTER_RESERVED: i32 = 28;

/// One visible entry of the current directory.
struct Entry {
    name: String,
    is_dir: bool,
}

pub struct LibraryActivity {
    /// Current directory, absolute; `"/"` is the storage root.
    path: String,
    /// Visible entries: filtered, capped, directories first, names
    /// case-insensitively sorted.
    entries: Vec<Entry>,
    selected: usize,
    /// Why the listing is empty, when it failed (no card / IO error).
    error: Option<StorageError>,
    /// The directory holds more than [`MAX_DIR_ENTRIES`] entries.
    truncated: bool,
}

impl LibraryActivity {
    /// Open the browser at the storage root.
    pub fn new(storage: &mut dyn Storage) -> Self {
        let mut activity = Self {
            path: String::from("/"),
            entries: Vec::new(),
            selected: 0,
            error: None,
            truncated: false,
        };
        activity.load(storage);
        activity
    }

    /// (Re)list the current directory: filter to visible entries, cap at
    /// [`MAX_DIR_ENTRIES`], directories first then case-insensitive by name
    /// (CrossPoint's `sortFileList` order; ASCII-insensitive with byte
    /// order as a stable tiebreak for non-ASCII names).
    fn load(&mut self, storage: &mut dyn Storage) {
        self.selected = 0;
        let at_root = self.path == "/";
        let mut entries: Vec<Entry> = Vec::new();
        let mut truncated = false;
        let result = storage.read_dir(&self.path, &mut |entry| {
            if !is_visible(&entry, at_root) {
                return;
            }
            if entries.len() >= MAX_DIR_ENTRIES {
                truncated = true;
                return;
            }
            entries.push(Entry {
                name: entry.name.to_string(),
                is_dir: entry.is_dir,
            });
        });
        entries.sort_unstable_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let a = a.name.bytes().map(|c| c.to_ascii_lowercase());
                let b = b.name.bytes().map(|c| c.to_ascii_lowercase());
                a.cmp(b)
            })
        });
        self.entries = entries;
        self.error = result.err();
        self.truncated = truncated;
    }

    fn select(&mut self, index: usize) -> Outcome {
        self.selected = index;
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Wrapping ±1 selection move.
    fn step(&mut self, forward: bool) -> Outcome {
        let len = self.entries.len();
        if len == 0 {
            return Outcome::Stay(RenderRequest::None);
        }
        let next = match (forward, self.selected) {
            (true, i) => (i + 1) % len,
            (false, 0) => len - 1,
            (false, i) => i - 1,
        };
        self.select(next)
    }

    /// Long-press page jump: to the first entry of the next/previous page,
    /// wrapping (CrossPoint's held-button continuous page scroll).
    fn page_jump(&mut self, model: DeviceModel, forward: bool) -> Outcome {
        let len = self.entries.len();
        if len == 0 {
            return Outcome::Stay(RenderRequest::None);
        }
        let page = rows_per_page(model);
        let current_start = (self.selected / page) * page;
        let next = if forward {
            let start = current_start + page;
            if start >= len {
                0
            } else {
                start
            }
        } else if current_start == 0 {
            ((len - 1) / page) * page
        } else {
            current_start - page
        };
        self.select(next)
    }

    /// Confirm: descend into a directory, or record a book as opened.
    fn activate(&mut self, storage: &mut dyn Storage) -> Outcome {
        let Some(entry) = self.entries.get(self.selected) else {
            return Outcome::Stay(RenderRequest::None);
        };
        if entry.is_dir {
            self.path = self.child_path(&entry.name);
            self.load(storage);
            // Fast, not Full: a directory change swaps the whole list, but
            // paying a ~2.7s full flash on every descent makes browsing
            // crawl. The every-N refresh streak clears any ghosting.
            return Outcome::Stay(RenderRequest::Fast);
        }
        // A book: record it as the most recent. The reader engine (next
        // phase) will take the selection from here; until then the browser
        // stays put. Failures are tolerated at load (empty list); nothing
        // for this screen to display about them.
        let book_path = self.child_path(&entry.name);
        let mut recents = RecentBooks::load(storage);
        recents.record(&book_path);
        let _ = recents.save(storage);
        Outcome::Stay(RenderRequest::None)
    }

    /// Back: climb one level, re-selecting the directory we came out of;
    /// at the root, leave the browser.
    fn ascend(&mut self, storage: &mut dyn Storage) -> Outcome {
        if self.path == "/" {
            return Outcome::Pop;
        }
        let child = match self.path.rfind('/') {
            Some(0) => {
                let child = self.path[1..].to_string();
                self.path = String::from("/");
                child
            }
            Some(cut) => {
                let child = self.path[cut + 1..].to_string();
                self.path.truncate(cut);
                child
            }
            None => unreachable!("path is always absolute"),
        };
        self.load(storage);
        self.selected = self
            .entries
            .iter()
            .position(|e| e.is_dir && e.name == child)
            .unwrap_or(0);
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Long-press Back: jump straight to the root.
    fn jump_to_root(&mut self, storage: &mut dyn Storage) -> Outcome {
        if self.path == "/" {
            return Outcome::Stay(RenderRequest::None);
        }
        self.path = String::from("/");
        self.load(storage);
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Absolute path of a child of the current directory.
    fn child_path(&self, name: &str) -> String {
        let mut path = self.path.clone();
        if path != "/" {
            path.push('/');
        }
        path.push_str(name);
        path
    }

    /// What the empty screen should say instead of rows.
    fn empty_message(&self) -> &'static str {
        match self.error {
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
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => self.step(true),
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => self.step(false),
            Event::Input(InputEvent::LongPress(Button::Down | Button::Right)) => {
                self.page_jump(model, true)
            }
            Event::Input(InputEvent::LongPress(Button::Up | Button::Left)) => {
                self.page_jump(model, false)
            }
            Event::Input(InputEvent::Tilt(direction)) => {
                self.step(direction == ferris_hal::TiltDirection::Forward)
            }
            Event::Input(InputEvent::Press(Button::Confirm)) => self.activate(storage),
            Event::Input(InputEvent::Press(Button::Back)) => self.ascend(storage),
            Event::Input(InputEvent::LongPress(Button::Back)) => self.jump_to_root(storage),
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn render(&self, ctx: Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, _) = fb.size();

        // Header: the current folder name; the storage medium at the root.
        let title = match self.path.rfind('/') {
            _ if self.path == "/" => "SD Card",
            Some(cut) => &self.path[cut + 1..],
            None => &self.path,
        };
        widgets::header(title, fb);

        if self.entries.is_empty() {
            widgets::note_below_rows(self.empty_message(), 0, fb);
        }

        let page = rows_per_page(ctx.model);
        let page_start = (self.selected / page) * page;
        for (row, entry) in self.entries.iter().skip(page_start).take(page).enumerate() {
            let index = page_start + row;
            let (label, value) = row_content(entry);
            let label = truncated_label(&label, value, w);
            widgets::row(row, &label, value, index == self.selected, fb);
        }

        draw_scrollbar(self.entries.len(), page, page_start, fb);

        // Full path along the bottom; a trailing `+` marks a capped
        // listing. Left-truncation happens in the widget, and the marker
        // sits at the tail, so it survives truncation.
        if self.truncated {
            let mut path_line = self.path.clone();
            path_line.push_str(" +");
            widgets::path_footer(&path_line, fb);
        } else {
            widgets::path_footer(&self.path, fb);
        }
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: Some(match self.entries.get(self.selected) {
                Some(entry) if entry.is_dir => "Open",
                _ => "Select",
            }),
            left: Some("Up"),
            right: Some("Down"),
        }
    }
}

/// List rows that fit between the header and the path footer. The app is
/// portrait-only, so the logical height is the panel's native width.
fn rows_per_page(model: DeviceModel) -> usize {
    let h = model.geometry().width as i32;
    let list_space = h - METRICS.list_top - METRICS.sheet_height as i32 - PATH_FOOTER_RESERVED;
    ((list_space / METRICS.row_height) as usize).max(1)
}

/// Entry filter, CrossPoint semantics: dotfiles and the Windows metadata
/// directory never show; the ferris state directory hides at the root
/// (case-insensitive — FAT reports it as its uppercase short name); files
/// must carry a book extension; directories otherwise always show.
fn is_visible(entry: &DirEntry<'_>, at_root: bool) -> bool {
    if entry.name.starts_with('.') || entry.name == "System Volume Information" {
        return false;
    }
    if at_root && entry.is_dir && entry.name.eq_ignore_ascii_case("ferris") {
        return false;
    }
    if entry.is_dir {
        return true;
    }
    extension(entry.name)
        .map(|ext| BOOK_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
        .unwrap_or(false)
}

fn extension(name: &str) -> Option<&str> {
    name.rsplit_once('.').map(|(_, ext)| ext)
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
