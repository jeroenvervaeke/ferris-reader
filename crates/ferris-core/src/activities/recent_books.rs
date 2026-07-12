//! Recent Books screen: the persisted most-recent-first list as rows.
//!
//! Mirrors CrossPoint's `RecentBooksActivity`: the list is pruned (files
//! that vanished drop out) and re-saved on entry; long-press Confirm
//! removes the selected entry. Confirm re-records the selection as most
//! recent and opens it in the reader. Rows show the file name without
//! extension; the selected entry's full path runs along the footer.

use alloc::borrow::Cow;
use alloc::vec;
use alloc::vec::Vec;

use ferris_hal::{Button, InputEvent, Storage};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::recents::RecentBooks;
use crate::render::RenderCtx;
use crate::ui::{widgets, METRICS};

pub struct RecentBooksActivity {
    recents: RecentBooks,
    selected: usize,
}

impl RecentBooksActivity {
    /// Load the persisted list, prune-and-save (CrossPoint prunes on
    /// entry so stale rows never render).
    pub fn new(storage: &mut dyn Storage) -> Self {
        let recents = RecentBooks::load(storage);
        // Pruning may have shrunk the list; persisting here keeps the file
        // honest without waiting for the next record().
        let _ = recents.save(storage);
        Self {
            recents,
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

    /// Confirm: bump the selection to most-recent and open it in the reader.
    fn activate(&mut self, storage: &mut dyn Storage) -> Outcome {
        let Some(path) = self.recents.paths().get(self.selected) else {
            return Outcome::Stay(RenderRequest::None);
        };
        let path = path.clone();
        self.recents.record(&path);
        let _ = self.recents.save(storage);
        self.selected = 0;
        Outcome::Push(ActivityKind::Reader { path })
    }

    /// Long-press Confirm: remove the selected entry (CrossPoint's
    /// remove-from-list action).
    fn remove_selected(&mut self, storage: &mut dyn Storage) -> Outcome {
        if self.recents.paths().is_empty() {
            return Outcome::Stay(RenderRequest::None);
        }
        self.recents.remove(self.selected);
        let _ = self.recents.save(storage);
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
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => self.step(true),
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => self.step(false),
            Event::Input(InputEvent::Tilt(direction)) => {
                self.step(direction == ferris_hal::TiltDirection::Forward)
            }
            Event::Input(InputEvent::Press(Button::Confirm)) => self.activate(storage),
            Event::Input(InputEvent::LongPress(Button::Confirm)) => self.remove_selected(storage),
            Event::Input(InputEvent::Press(Button::Back)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let content_w = ctx.dimensions.width - 2 * METRICS.margin as u32;
        if self.recents.paths().is_empty() {
            return widgets::screen("Recent Books", vec![widgets::note("No recent books")]);
        }
        let mut body: Vec<Widget<'_>> = self
            .recents
            .paths()
            .iter()
            .enumerate()
            .map(|(i, path)| {
                widgets::list_row(
                    Cow::Borrowed(display_name(path)),
                    "",
                    i == self.selected,
                    content_w,
                )
            })
            .collect();
        // The selected entry's full path under the list, like the browser.
        if let Some(path) = self.recents.paths().get(self.selected) {
            body.push(Widget::Spacer { height: 16 });
            body.push(widgets::path_footer(path, content_w));
        }
        widgets::screen("Recent Books", body)
    }

    fn button_labels(&self) -> ButtonLabels {
        ButtonLabels {
            back: Some("Back"),
            confirm: Some("Select"),
            left: Some("Up"),
            right: Some("Down"),
        }
    }
}

/// Row label for a book path: file name without directory or extension.
fn display_name(path: &str) -> &str {
    let name = path.rsplit_once('/').map(|(_, n)| n).unwrap_or(path);
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}
