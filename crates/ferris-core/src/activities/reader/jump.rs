//! Button-only jump-to-page dialog.

use alloc::borrow::Cow;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::book::pagemap::PageMap;
use crate::doc::Position;
use crate::layout::Widget;
use crate::render::{Dimensions, Element, Ink, RenderCtx};
use crate::typography::{Align, Font, Slant, Weight};
use crate::ui::{widgets, METRICS};

pub(super) enum JumpDialog {
    Ready {
        map: PageMap,
        draft: u32,
        total: u32,
        current_label: heapless::String<48>,
        draft_label: heapless::String<16>,
        total_label: heapless::String<16>,
    },
    Unavailable {
        message: &'static str,
        hint: &'static str,
    },
}

impl JumpDialog {
    pub(super) fn ready(map: PageMap, position: Position) -> Option<Self> {
        let total = u32::try_from(map.starts().len()).ok()?;
        if total == 0 {
            return None;
        }
        let key = |position: Position| (position.block, position.within);
        let current = map
            .starts()
            .partition_point(|start| key(*start) <= key(position))
            .saturating_sub(1) as u32
            + 1;
        let mut dialog = Self::Ready {
            map,
            draft: current,
            total,
            current_label: heapless::String::new(),
            draft_label: heapless::String::new(),
            total_label: heapless::String::new(),
        };
        if let Self::Ready { current_label, .. } = &mut dialog {
            let _ = write!(current_label, "Current: Page {current} of {total}");
        }
        dialog.set_draft(current);
        Some(dialog)
    }

    pub(super) fn unavailable(message: &'static str, hint: &'static str) -> Self {
        Self::Unavailable { message, hint }
    }

    pub(super) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub(super) fn draft(&self) -> Option<u32> {
        match self {
            Self::Ready { draft, .. } => Some(*draft),
            Self::Unavailable { .. } => None,
        }
    }

    pub(super) fn adjusted(&self, delta: i32) -> Option<u32> {
        let Self::Ready { draft, total, .. } = self else {
            return None;
        };
        Some((i64::from(*draft) + i64::from(delta)).clamp(1, i64::from(*total)) as u32)
    }

    pub(super) fn set_draft(&mut self, draft: u32) {
        let Self::Ready {
            draft: value,
            draft_label,
            total_label,
            total,
            ..
        } = self
        else {
            return;
        };
        *value = draft;
        draft_label.clear();
        total_label.clear();
        let _ = write!(draft_label, "Page {draft}");
        let _ = write!(total_label, "of {total}");
    }

    pub(super) fn target(&self) -> Option<(Position, u32)> {
        let Self::Ready { map, draft, .. } = self else {
            return None;
        };
        map.starts()
            .get((*draft).saturating_sub(1) as usize)
            .copied()
            .map(|position| (position, *draft))
    }

    pub(super) fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        self.elements(ctx.dimensions)
            .map(Widget::Absolute)
            .unwrap_or(Widget::Skip)
    }

    fn elements(&self, dims: Dimensions) -> Option<Vec<Element<'_>>> {
        const TARGET_W: u32 = 180;
        const TARGET_H: u32 = 84;

        let width = dims.width as i32;
        let top = METRICS.content_top as i32;
        let center_x = width / 2;
        let center_y = widgets::side_button_center_y();
        let mut out = Vec::new();
        out.try_reserve_exact(8).ok()?;

        out.push(text(
            Cow::Borrowed("Jump to page"),
            Font::Title,
            Weight::Regular,
            Align::Left,
            METRICS.margin,
            top + 18,
            Ink::Black,
        ));
        out.push(Element::Fill {
            x: METRICS.margin,
            y: top + 40,
            w: dims
                .width
                .saturating_sub((METRICS.margin.saturating_mul(2)) as u32),
            h: METRICS.header_rule_weight,
            color: Ink::Black,
        });

        match self {
            Self::Ready {
                current_label,
                draft_label,
                total_label,
                ..
            } => {
                out.push(text(
                    Cow::Borrowed(current_label.as_str()),
                    Font::Small,
                    Weight::Regular,
                    Align::Center,
                    center_x,
                    center_y - 88,
                    Ink::Black,
                ));
                out.push(text(
                    Cow::Borrowed("Destination"),
                    Font::Small,
                    Weight::Regular,
                    Align::Center,
                    center_x,
                    center_y - 57,
                    Ink::Black,
                ));
                out.push(Element::FillRounded {
                    x: center_x - TARGET_W as i32 / 2,
                    y: center_y - TARGET_H as i32 / 2,
                    w: TARGET_W,
                    h: TARGET_H,
                    radius: 10,
                });
                out.push(text(
                    Cow::Borrowed(draft_label.as_str()),
                    Font::Title,
                    Weight::Bold,
                    Align::Center,
                    center_x,
                    center_y,
                    Ink::White,
                ));
                out.push(text(
                    Cow::Borrowed(total_label.as_str()),
                    Font::Small,
                    Weight::Regular,
                    Align::Center,
                    center_x,
                    center_y + 63,
                    Ink::Black,
                ));
            }
            Self::Unavailable { message, hint } => {
                out.push(text(
                    Cow::Borrowed(message),
                    Font::Medium,
                    Weight::Regular,
                    Align::Center,
                    center_x,
                    center_y - 16,
                    Ink::Black,
                ));
                out.push(text(
                    Cow::Borrowed(hint),
                    Font::Small,
                    Weight::Regular,
                    Align::Center,
                    center_x,
                    center_y + 26,
                    Ink::Black,
                ));
            }
        }
        Some(out)
    }
}

#[allow(clippy::too_many_arguments)]
fn text<'a>(
    text: Cow<'a, str>,
    font: Font,
    weight: Weight,
    align: Align,
    x: i32,
    y: i32,
    color: Ink,
) -> Element<'a> {
    Element::Text {
        text,
        font,
        weight,
        slant: Slant::Regular,
        align,
        x,
        y,
        color,
    }
}
