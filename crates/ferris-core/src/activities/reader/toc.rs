//! Reader Contents state and table-of-contents navigation.

use core::fmt::Write as _;

use ferris_hal::{Button, InputEvent, Storage};

use crate::activity::{Event, RenderRequest};
use crate::book::Toc;
use crate::doc::paginate::Pager;
use crate::doc::structured;
use crate::doc::Position;
use crate::typography::{text_width, Font, Weight};

pub(super) const CONTENTS_ROWS: usize = 9;

/// The complete Contents lifecycle. Every variant is a real UI/background
/// phase, and every live TOC is owned by the phase displaying or retaining it.
pub(super) enum ContentsState {
    Closed(Option<Toc>),
    Menu {
        selected: usize,
        message: Option<&'static str>,
        toc: Option<Toc>,
    },
    LoadingDecode,
    LoadingMap,
    Open(ContentsSheet),
    OpenDecode(ContentsSheet),
    OpenMap(ContentsSheet),
    ParkedDecode(Toc),
    MenuDecode {
        selected: usize,
        toc: Toc,
    },
    ResumingDecode,
    ResumingMap,
}

impl ContentsState {
    pub(super) fn is_overlay_visible(&self) -> bool {
        matches!(
            self,
            Self::Menu { .. }
                | Self::MenuDecode { .. }
                | Self::LoadingDecode
                | Self::LoadingMap
                | Self::Open(_)
                | Self::OpenDecode(_)
                | Self::OpenMap(_)
        )
    }

    pub(super) fn is_transition(&self) -> bool {
        matches!(
            self,
            Self::LoadingDecode | Self::LoadingMap | Self::ResumingDecode | Self::ResumingMap
        )
    }

    pub(super) fn owns_foreground(&self) -> bool {
        matches!(
            self,
            Self::Open(_)
                | Self::OpenDecode(_)
                | Self::OpenMap(_)
                | Self::ParkedDecode(_)
                | Self::MenuDecode { .. }
        )
    }
}

pub(super) struct ContentsSheet {
    pub(super) toc: Toc,
    pub(super) branch: Option<usize>,
    pub(super) selected: usize,
    pub(super) current: usize,
    pub(super) status: heapless::String<24>,
    pub(super) breadcrumb: heapless::String<96>,
}

pub(super) enum SheetAction {
    Stay(RenderRequest),
    Jump(Position),
}

impl ContentsSheet {
    pub(super) fn handle(mut self, event: Event, content_width: u32) -> (Self, SheetAction) {
        let total = branch_len(&self.toc, self.branch);
        let truncated = self.toc.truncated();
        let move_to = match event {
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                Some(self.selected.saturating_sub(1))
            }
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                Some((self.selected + 1).min(total - 1))
            }
            Event::Action(InputEvent::LongPress(Button::Up | Button::Left)) => {
                Some(self.selected.saturating_sub(CONTENTS_ROWS))
            }
            Event::Action(InputEvent::LongPress(Button::Down | Button::Right)) => {
                Some(self.selected.saturating_add(CONTENTS_ROWS).min(total - 1))
            }
            _ => None,
        };
        if let Some(selected) = move_to {
            let before = self.selected;
            self.selected = selected;
            if selected == before {
                return (self, SheetAction::Stay(RenderRequest::None));
            }
            if selected / CONTENTS_ROWS != before / CONTENTS_ROWS {
                self.status = status(selected, total, truncated);
            }
            return (self, SheetAction::Stay(RenderRequest::Fast));
        }
        if !matches!(event, Event::Action(InputEvent::Press(Button::Confirm))) {
            return (self, SheetAction::Stay(RenderRequest::None));
        }
        if self.selected == 0 {
            if let Some(branch) = self.branch {
                let parent = parent(&self.toc, branch);
                let current = self.current;
                let next = sheet(self.toc, current, parent, Some(branch), content_width);
                return (next, SheetAction::Stay(RenderRequest::Fast));
            }
        }
        let Some(index) = branch_entry(&self.toc, self.branch, self.selected) else {
            return (self, SheetAction::Stay(RenderRequest::None));
        };
        let open_branch = self.branch == Some(index) && self.selected == 1;
        if !open_branch && has_children(&self.toc, index) {
            let current = self.current;
            let next = sheet(self.toc, current, Some(index), Some(current), content_width);
            return (next, SheetAction::Stay(RenderRequest::Fast));
        }
        let Some(target) = self.toc.entries().get(index).map(|entry| entry.target()) else {
            return (self, SheetAction::Stay(RenderRequest::None));
        };
        (self, SheetAction::Jump(target))
    }
}

pub(super) fn sheet(
    toc: Toc,
    current: usize,
    branch: Option<usize>,
    focus: Option<usize>,
    content_width: u32,
) -> ContentsSheet {
    let total = branch_len(&toc, branch);
    let selected = focus
        .and_then(|index| branch_row(&toc, branch, index))
        .unwrap_or_else(|| selected_for_branch(&toc, branch, current))
        .min(total.saturating_sub(1));
    ContentsSheet {
        status: status(selected, total, toc.truncated()),
        breadcrumb: breadcrumb(&toc, branch, content_width),
        toc,
        branch,
        selected,
        current,
    }
}

pub(super) fn status(selected: usize, total: usize, truncated: bool) -> heapless::String<24> {
    let mut status = heapless::String::new();
    let pages = total.div_ceil(CONTENTS_ROWS).max(1);
    let _ = write!(
        status,
        "Contents - Page {}/{}{}",
        selected / CONTENTS_ROWS + 1,
        pages,
        if truncated { "+" } else { "" }
    );
    status
}

pub(super) fn parent(toc: &Toc, index: usize) -> Option<usize> {
    let depth = toc.entries().get(index)?.depth();
    toc.entries()
        .get(..index)?
        .iter()
        .rposition(|entry| entry.depth() < depth)
}

pub(super) fn has_children(toc: &Toc, index: usize) -> bool {
    toc.entries()
        .get(index + 1)
        .zip(toc.entries().get(index))
        .is_some_and(|(next, entry)| next.depth() > entry.depth())
}

fn branch_spec(toc: &Toc, branch: Option<usize>) -> (usize, usize, u8, usize) {
    let entries = toc.entries();
    match branch {
        Some(index) => {
            let Some(parent) = entries.get(index) else {
                return (0, 0, 0, 0);
            };
            let end = entries
                .iter()
                .enumerate()
                .skip(index + 1)
                .find_map(|(index, entry)| (entry.depth() <= parent.depth()).then_some(index))
                .unwrap_or(entries.len());
            (index + 1, end, parent.depth().saturating_add(1), 2)
        }
        None => (
            0,
            entries.len(),
            entries.iter().map(|entry| entry.depth()).min().unwrap_or(0),
            0,
        ),
    }
}

pub(super) fn branch_len(toc: &Toc, branch: Option<usize>) -> usize {
    let (start, end, depth, own_row) = branch_spec(toc, branch);
    own_row
        + toc
            .entries()
            .get(start..end)
            .unwrap_or(&[])
            .iter()
            .filter(|entry| entry.depth() == depth)
            .count()
}

pub(super) fn branch_entry(toc: &Toc, branch: Option<usize>, row: usize) -> Option<usize> {
    if branch.is_some() && row < 2 {
        return branch;
    }
    let (start, end, depth, own_row) = branch_spec(toc, branch);
    toc.entries()
        .get(start..end)?
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.depth() == depth)
        .nth(row.checked_sub(own_row)?)
        .map(|(offset, _)| start + offset)
}

fn branch_row(toc: &Toc, branch: Option<usize>, index: usize) -> Option<usize> {
    if branch == Some(index) {
        return Some(1);
    }
    let (start, end, depth, own_row) = branch_spec(toc, branch);
    toc.entries()
        .get(start..end)?
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.depth() == depth)
        .position(|(offset, _)| start + offset == index)
        .map(|row| row + own_row)
}

fn selected_for_branch(toc: &Toc, branch: Option<usize>, current: usize) -> usize {
    if branch == Some(current) {
        return 1;
    }
    let mut child = current;
    loop {
        let parent = parent(toc, child);
        if parent == branch {
            return branch_row(toc, branch, child).unwrap_or(0);
        }
        let Some(parent) = parent else {
            return 0;
        };
        child = parent;
    }
}

fn breadcrumb_candidate(
    toc: &Toc,
    branch: usize,
    with_parent: bool,
    max_width: u32,
) -> Option<heapless::String<96>> {
    let mut text = heapless::String::new();
    let parent = parent(toc, branch);
    if with_parent {
        let parent = parent?;
        text.push_str("... > ").ok()?;
        text.push_str(toc.entries().get(parent)?.label()).ok()?;
        text.push_str(" > ").ok()?;
    } else {
        text.push_str(if parent.is_some() {
            "... > "
        } else {
            "Book > "
        })
        .ok()?;
    }
    text.push_str(toc.entries().get(branch)?.label()).ok()?;
    (text_width(Font::Small, Weight::Regular, text.as_str()) <= max_width).then_some(text)
}

fn breadcrumb(toc: &Toc, branch: Option<usize>, max_width: u32) -> heapless::String<96> {
    let Some(branch) = branch else {
        return heapless::String::try_from("Book").unwrap_or_default();
    };
    if let Some(text) = breadcrumb_candidate(toc, branch, true, max_width)
        .or_else(|| breadcrumb_candidate(toc, branch, false, max_width))
    {
        return text;
    }

    let mut text = heapless::String::new();
    let _ = text.push_str(if parent(toc, branch).is_some() {
        "... > "
    } else {
        "Book > "
    });
    let Some(label) = toc.entries().get(branch).map(|entry| entry.label()) else {
        return text;
    };
    let suffix_width = text_width(Font::Small, Weight::Regular, "...");
    let mut truncated = false;
    for character in label.chars() {
        let old_len = text.len();
        if text.push(character).is_err()
            || text_width(Font::Small, Weight::Regular, text.as_str()) + suffix_width > max_width
        {
            text.truncate(old_len);
            truncated = true;
            break;
        }
    }
    if truncated {
        let _ = text.push_str("...");
    }
    text
}

fn position_at_or_before(candidate: Position, current: Position) -> bool {
    match (
        structured::split_section_position(candidate.block),
        structured::split_section_position(current.block),
    ) {
        (Some((candidate_section, candidate_local)), Some((current_section, current_local))) => {
            (candidate_section, candidate_local, candidate.within)
                <= (current_section, current_local, current.within)
        }
        _ => (candidate.block, candidate.within) <= (current.block, current.within),
    }
}

pub(super) fn current_entry(toc: &Toc, position: Position) -> usize {
    let mut current = 0;
    let mut best = None;
    for (index, entry) in toc.entries().iter().enumerate() {
        let target = entry.target();
        if position_at_or_before(target, position)
            && best.is_none_or(|best| target != best && position_at_or_before(best, target))
        {
            current = index;
            best = Some(target);
        }
    }
    current
}

pub(super) fn resolve_targets(toc: &mut Toc, pager: &mut Pager, storage: &mut dyn Storage) {
    for index in 0..toc.entries().len() {
        let Some(section) = toc.entries().get(index).map(|entry| entry.section()) else {
            continue;
        };
        if toc
            .entries()
            .get(..index)
            .unwrap_or(&[])
            .iter()
            .any(|entry| entry.section() == section)
            || !toc
                .entries()
                .iter()
                .any(|entry| entry.section() == section && entry.anchor_record().is_some())
        {
            continue;
        }
        let entries = toc.entries_mut();
        pager.visit_section_records(section, storage, |ordinal, target| {
            for entry in entries.iter_mut().filter(|entry| {
                entry.section() == section && entry.anchor_record() == Some(ordinal)
            }) {
                entry.set_target(target);
            }
        });
    }
}
