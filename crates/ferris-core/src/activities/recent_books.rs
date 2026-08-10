//! Recent Books screen: the persisted most-recent-first list as rows.
//!
//! The persisted list is pruned (files that vanished drop out) and re-saved
//! on entry; long-press Confirm removes the selected entry. Confirm re-records the selection as most
//! recent and opens it in the reader. Two-line rows show the book's title,
//! author, and saved progress from its cache metadata sidecar
//! ([`crate::book::book_meta`]), falling back to the file name without
//! extension; the selected entry's full path runs along the footer.

use alloc::borrow::Cow;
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
use crate::Direction;

struct RecentDetails {
    meta: Option<BookMeta>,
    percent: Option<u8>,
    progress: heapless::String<4>,
}

pub struct RecentBooksActivity {
    recents: RecentBooks,
    /// Metadata and progress per entry, aligned with `recents.paths()` and
    /// refreshed after list mutations because `scene` has no storage access.
    details: Vec<RecentDetails>,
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
        let details = load_details(&recents, storage);
        Self {
            recents,
            details,
            selected: 0,
        }
    }

    fn step(&mut self, direction: Direction) -> Outcome {
        let len = self.recents.paths().len();
        if len == 0 {
            return Outcome::Stay(RenderRequest::None);
        }
        self.selected = match (direction, self.selected) {
            (Direction::Forward, i) => (i + 1) % len,
            (Direction::Backward, 0) => len - 1,
            (Direction::Backward, i) => i - 1,
        };
        Outcome::Stay(RenderRequest::Fast)
    }

    /// Refresh the display metadata after a reader child saves its latest
    /// place and this existing activity is revealed again.
    pub(super) fn reload(&mut self, storage: &mut dyn Storage) {
        self.details = load_details(&self.recents, storage);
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
        self.details = load_details(&self.recents, storage);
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
        self.details = load_details(&self.recents, storage);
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
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                self.step(Direction::Forward)
            }
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                self.step(Direction::Backward)
            }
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
            let details = self.details.get(i);
            let meta = details.and_then(|details| details.meta.as_ref());
            let title = meta
                .and_then(|m| m.title.as_deref())
                .unwrap_or_else(|| display_name(path));
            let author = meta.and_then(|m| m.author.as_deref()).unwrap_or("");
            let progress = details.map_or("", |details| details.progress.as_str());
            let percent = details.and_then(|details| details.percent);
            body.push(widgets::recent_book_row(
                Cow::Borrowed(title),
                author,
                progress,
                percent,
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

    fn book_hint(&self) -> Option<&str> {
        self.recents
            .paths()
            .get(self.selected)
            .map(|path| path.as_str())
    }
}

/// The display details for each entry, aligned with `recents.paths()`.
fn load_details(recents: &RecentBooks, storage: &mut dyn Storage) -> Vec<RecentDetails> {
    let progress = Progress::load(storage).ok();
    recents
        .paths()
        .iter()
        .map(|path| {
            let meta = book_meta(path, storage);
            let percent = progress
                .as_ref()
                .and_then(|progress| progress.percent_for(path));
            recent_details(meta, percent)
        })
        .collect()
}

fn recent_details(meta: Option<BookMeta>, percent: Option<u8>) -> RecentDetails {
    let mut progress = heapless::String::new();
    if let Some(percent) = percent {
        let _ = write!(progress, "{percent}%");
    }
    RecentDetails {
        meta,
        percent,
        progress,
    }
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

    use alloc::string::String;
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
    fn row_details_keep_author_and_saved_progress_separate() {
        let meta = BookMeta {
            title: Some(String::from("The Book")),
            author: Some(String::from("A. Reader")),
        };
        let details = recent_details(Some(meta), Some(42));
        assert_eq!(
            details.meta.and_then(|meta| meta.author),
            Some(String::from("A. Reader"))
        );
        assert_eq!(details.progress.as_str(), "42%");
        assert_eq!(details.percent, Some(42));
    }
}
