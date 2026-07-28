//! Button-only jump-to-position dialog.

use alloc::borrow::Cow;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::layout::Widget;
use crate::render::{Dimensions, Element, Ink, RenderCtx};
use crate::typography::{Align, Font, Slant, Weight};
use crate::ui::{widgets, METRICS};

pub(super) enum JumpDialog {
    Ready {
        draft: u8,
        current_label: heapless::String<48>,
        draft_label: heapless::String<4>,
        page_label: heapless::String<32>,
    },
    Unavailable {
        message: &'static str,
        hint: &'static str,
    },
}

impl JumpDialog {
    pub(super) fn ready(current: u8, page: Option<(u32, u32)>) -> Self {
        let mut dialog = Self::Ready {
            draft: current,
            current_label: heapless::String::new(),
            draft_label: heapless::String::new(),
            page_label: heapless::String::new(),
        };
        if let Self::Ready { current_label, .. } = &mut dialog {
            let _ = write!(current_label, "Current: {current}%");
            if let Some((page, total)) = page {
                let _ = write!(current_label, " - Page {page} of {total}");
            }
        }
        dialog.set_draft(current, page);
        dialog
    }

    pub(super) fn unavailable(message: &'static str, hint: &'static str) -> Self {
        Self::Unavailable { message, hint }
    }

    pub(super) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub(super) fn draft(&self) -> Option<u8> {
        match self {
            Self::Ready { draft, .. } => Some(*draft),
            Self::Unavailable { .. } => None,
        }
    }

    pub(super) fn adjusted(&self, delta: i16) -> Option<u8> {
        Some((i16::from(self.draft()?) + delta).clamp(0, 100) as u8)
    }

    pub(super) fn set_draft(&mut self, draft: u8, page: Option<(u32, u32)>) {
        let Self::Ready {
            draft: value,
            draft_label,
            page_label,
            ..
        } = self
        else {
            return;
        };
        *value = draft;
        draft_label.clear();
        page_label.clear();
        let _ = write!(draft_label, "{draft}%");
        if let Some((page, total)) = page {
            let _ = write!(page_label, "Page {page} of {total}");
        }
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
            Cow::Borrowed("Jump to"),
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
                page_label,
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
                if !page_label.is_empty() {
                    out.push(text(
                        Cow::Borrowed(page_label.as_str()),
                        Font::Small,
                        Weight::Regular,
                        Align::Center,
                        center_x,
                        center_y + 63,
                        Ink::Black,
                    ));
                }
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
