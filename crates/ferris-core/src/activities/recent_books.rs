//! Recent Books screen: the persisted most-recent-first list as rows.
//!
//! The persisted list is pruned (files that vanished drop out) and re-saved
//! on entry; long-press Confirm removes the selected entry. Confirm re-records the selection as most
//! recent and opens it in the reader. Rows show the book's title and author
//! from its cache metadata sidecar ([`crate::book::book_meta`]), falling back
//! to the file name without extension; the selected entry's full path runs
//! along the footer.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use ferris_hal::{Button, InputEvent, Storage};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::book::{book_meta, BookMeta};
use crate::layout::Widget;
use crate::progress::Progress;
use crate::recents::RecentBooks;
use crate::render::RenderCtx;
use crate::typography::{Align, Font};
use crate::ui::{widgets, METRICS};

pub struct RecentBooksActivity {
    recents: RecentBooks,
    /// The metadata sidecar per entry, aligned with `recents.paths()` —
    /// looked up on entry and after every list mutation, because `scene`
    /// has no storage access.
    metas: Vec<Option<BookMeta>>,
    selected: usize,
}

impl RecentBooksActivity {
    /// Load the persisted list, prune-and-save (pruning on entry so stale
    /// rows never render).
    pub fn new(storage: &mut dyn Storage) -> Self {
        let recents = match RecentBooks::load(storage) {
            Ok(recents) => {
                // Pruning may have shrunk the list; persisting here keeps the
                // file honest without waiting for the next record().
                let _ = recents.save(storage);
                recents
            }
            Err(_) => RecentBooks::default(),
        };
        let metas = load_metas(&recents, storage);
        Self {
            recents,
            metas,
            selected: 0,
        }
    }

    fn step(&mut self, forward: bool) -> Outcome {
        let len = self.recents.paths().len();
        if len == 0 {
            return Outcome::Stay(RenderRequest::None);
        }
        self.selected = match (forward, self.selected) {
            (true, i) => (i + 1) % len,
            (false, 0) => len - 1,
            (false, i) => i - 1,
        };
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Refresh the display metadata after a reader child saves its latest
    /// place and this existing activity is revealed again.
    pub(super) fn reload(&mut self, storage: &mut dyn Storage) {
        self.metas = load_metas(&self.recents, storage);
    }

    /// Confirm: bump the selection to most-recent and open it in the reader.
    fn activate(&mut self, storage: &mut dyn Storage) -> Outcome {
        let Some(path) = self.recents.paths().get(self.selected) else {
            return Outcome::Stay(RenderRequest::None);
        };
        let path = path.clone();
        self.recents.record(&path);
        let _ = self.recents.save(storage);
        // The record() reordered the list under the rows.
        self.metas = load_metas(&self.recents, storage);
        self.selected = 0;
        Outcome::Push(ActivityKind::Reader { path })
    }

    /// Long-press Confirm: remove the selected entry from the list.
    fn remove_selected(&mut self, storage: &mut dyn Storage) -> Outcome {
        if self.recents.paths().is_empty() {
            return Outcome::Stay(RenderRequest::None);
        }
        self.recents.remove(self.selected);
        let _ = self.recents.save(storage);
        self.metas = load_metas(&self.recents, storage);
        if self.selected >= self.recents.paths().len() {
            self.selected = self.recents.paths().len().saturating_sub(1);
        }
        // Fast like every other in-list change; the streak escalation
        // handles ghosting cleanup.
        Outcome::Stay(RenderRequest::Fast)
    }
}

impl Activity for RecentBooksActivity {
    fn name(&self) -> &'static str {
        "recent-books"
    }

    fn on_event(&mut self, ctx: Ctx, event: Event) -> Outcome {
        let storage = ctx.storage;
        match event {
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => self.step(true),
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => self.step(false),
            Event::Action(InputEvent::Press(Button::Confirm)) => self.activate(storage),
            Event::Action(InputEvent::LongPress(Button::Confirm)) => self.remove_selected(storage),
            Event::Action(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let content_w = ctx.dimensions.width - 2 * METRICS.margin as u32;
        if self.recents.paths().is_empty() {
            let mut body = Vec::new();
            if body.try_reserve_exact(1).is_err() {
                return Widget::Skip;
            }
            body.push(widgets::note("No recent books"));
            return widgets::screen("Recent Books", body);
        }
        let mut body = Vec::new();
        if body
            .try_reserve_exact(self.recents.paths().len() + 5)
            .is_err()
        {
            return Widget::Skip;
        }
        for (i, path) in self.recents.paths().iter().enumerate() {
            let meta = self.metas.get(i).and_then(Option::as_ref);
            let title = meta
                .and_then(|m| m.title.as_deref())
                .unwrap_or_else(|| display_name(path));
            let author = meta.and_then(|m| m.author.as_deref()).unwrap_or("");
            body.push(widgets::list_row(
                Cow::Borrowed(title),
                author,
                i == self.selected,
                content_w,
            ));
        }
        // The selected entry's full path under the list, like the browser.
        if let Some(path) = self.recents.paths().get(self.selected) {
            body.push(Widget::Spacer { height: 16 });
            body.push(widgets::path_footer(
                Cow::Borrowed(path.as_str()),
                content_w,
            ));
        }
        body.push(Widget::Spacer { height: 8 });
        body.push(widgets::text(
            Cow::Borrowed("Hold Select: remove"),
            Font::Small,
            Align::Center,
        ));
        widgets::screen("Recent Books", body)
    }

    fn button_labels(&self) -> ButtonLabels {
        let has_entries = !self.recents.paths().is_empty();
        ButtonLabels {
            back: Some("Back"),
            confirm: has_entries.then_some("Select"),
            left: has_entries.then_some("Up"),
            right: has_entries.then_some("Down"),
        }
    }
}

/// The metadata sidecar for each entry, aligned with `recents.paths()`.
fn load_metas(recents: &RecentBooks, storage: &mut dyn Storage) -> Vec<Option<BookMeta>> {
    let progress = Progress::load(storage).ok();
    recents
        .paths()
        .iter()
        .map(|path| {
            let meta = book_meta(path, storage);
            let percent = progress
                .as_ref()
                .and_then(|progress| progress.percent_for(path));
            decorate_meta(meta, percent)
        })
        .collect()
}

/// Reuse the author string as the row's secondary label, appending the saved
/// percentage without keeping a second aligned allocation per recent book.
fn decorate_meta(mut meta: Option<BookMeta>, percent: Option<u8>) -> Option<BookMeta> {
    let Some(percent) = percent else {
        return meta;
    };
    let row = meta.get_or_insert_with(BookMeta::default);
    let mut suffix = heapless::String::<4>::new();
    let _ = write!(suffix, "{percent}%");
    match &mut row.author {
        Some(author) => {
            const SEPARATOR: &str = " · ";
            if author
                .try_reserve_exact(SEPARATOR.len() + suffix.len())
                .is_ok()
            {
                author.push_str(SEPARATOR);
                author.push_str(&suffix);
            }
        }
        None => {
            let mut value = String::new();
            if value.try_reserve_exact(suffix.len()).is_ok() {
                value.push_str(&suffix);
                row.author = Some(value);
            }
        }
    }
    meta
}

/// Fallback row label for a book without a metadata sidecar: file name
/// without directory or extension.
pub(super) fn display_name(path: &str) -> &str {
    let name = path.rsplit_once('/').map(|(_, n)| n).unwrap_or(path);
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use ferris_hal::StorageError;

    use super::*;
    use crate::state_paths::RECENT_PATH;
    use crate::test_support::MemStorage;

    #[test]
    fn unavailable_load_does_not_replace_saved_recents() {
        let mut storage = MemStorage::default();
        storage.seed("/kept.epub", b"book");
        storage.seed(RECENT_PATH, b"/kept.epub\n");
        let saved = storage.files.get(RECENT_PATH).cloned();
        storage.fail_next_read = Some(StorageError::Io);

        let activity = RecentBooksActivity::new(&mut storage);

        assert!(activity.recents.paths().is_empty());
        assert_eq!(storage.files.get(RECENT_PATH).cloned(), saved);
    }

    #[test]
    fn row_metadata_combines_author_and_saved_progress() {
        let meta = BookMeta {
            title: Some(String::from("The Book")),
            author: Some(String::from("A. Reader")),
        };
        let decorated = decorate_meta(Some(meta), Some(42)).expect("metadata");
        assert_eq!(decorated.author.as_deref(), Some("A. Reader · 42%"));

        let decorated = decorate_meta(None, Some(7)).expect("progress-only metadata");
        assert_eq!(decorated.title, None);
        assert_eq!(decorated.author.as_deref(), Some("7%"));
    }
}
