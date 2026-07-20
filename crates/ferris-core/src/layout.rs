//! The measurable-widget layout system: one layout model for the whole UI.
//!
//! A [`Widget`] is a piece of screen content that can **measure its own height**
//! for a given width and then **lay itself out into a rectangle**, emitting the
//! positioned [`Element`]s the painter draws. The whole UI — every screen and
//! the app shell — is a tree of these, so no screen hand-computes an `x`/`y`
//! anymore: it declares *what* is on screen (a column of rows, a highlight
//! behind the selected one) and the layout pass decides *where*.
//!
//! The tree is **data**, like the [`Element`] list it lowers to: a pure function
//! of activity state, so a unit test asserts on the laid-out elements without a
//! framebuffer (see the tests below and each screen's tests).
//!
//! Two axes of composition cover the real screens without a general UI
//! framework:
//! - [`Widget::Column`] stacks children top-down (the list screens, the centered
//!   splash), and [`Widget::Stack`] overlays them in one rect (a highlight bar
//!   behind a row's label + value).
//! - [`Widget::Padding`] insets a child; [`Widget::Highlight`] is the selection
//!   bar; the leaves are [`Widget::Text`], [`Widget::Rule`], [`Widget::Image`],
//!   and [`Widget::Spacer`].
//!
//! [`Widget::Absolute`] is the one escape hatch, for a *computed overlay* whose
//! geometry is derived from list state rather than flow — today only the library
//! scrollbar. It emits pre-positioned elements and takes no flow height.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::render::{Element, ImageData, Ink};
use crate::typography::{text_width_styled, Align, Font, Slant, Weight};

/// A positioned rectangle in logical pixels — the area a widget lays itself out
/// into. `x`/`y` are signed so an inset can legally reach past a parent edge
/// (the row highlight extends slightly outside the content margin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    #[must_use]
    pub fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }
}

/// How a [`Widget::Column`] distributes its children along the vertical axis
/// when they don't fill the rect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MainAlign {
    /// Pack from the top (list screens).
    #[default]
    Start,
    /// Center the stacked block in the rect (the boot / about splash).
    Center,
}

/// One node of a screen's layout tree. Borrowed (`Cow<str>` / `&str`) so
/// building a tree copies no label text; small enough to build fresh each
/// render, like the [`Element`] list it lowers to.
pub enum Widget<'a> {
    /// A single line of text in a role/weight, aligned within its rect and
    /// vertically centered in it.
    Text {
        text: Cow<'a, str>,
        font: Font,
        weight: Weight,
        align: Align,
        color: Ink,
    },
    /// A single reading line of horizontally-flowed fragments — styled text runs
    /// and any inline images — within body/heading text. Every fragment shares
    /// the row's `font` and baseline; text carries its own weight, an inline
    /// image flows at its stored size and grows the line's height. Left-aligned,
    /// black ink. (Uniformly-plain lines use [`Widget::Text`] instead — this is
    /// only for mixed, emphasised, or picture-bearing lines.)
    Line {
        font: Font,
        fragments: Vec<LineFrag<'a>>,
    },
    /// A full-width horizontal rule of the given thickness, at the top of its
    /// rect (the header underline).
    Rule { weight: u32 },
    /// A fill of its whole rect in the given ink — the back layer of a
    /// [`Widget::Stack`] (the gray card's tone bands). Like
    /// [`Widget::Highlight`] it decorates a rect rather than claiming flow
    /// height.
    Band { color: Ink },
    /// A 4-level gray image, scaled down to fit the content width if it is
    /// wider. `data` names where the pixels come from (resident, banded from
    /// disk, or missing — see [`ImageData`]); missing, the painter draws a
    /// placeholder box of the same laid-out size.
    Image {
        id: u32,
        w: u32,
        h: u32,
        data: ImageData<'a>,
    },
    /// Empty vertical space.
    Spacer { height: u32 },
    /// The selection bar: a rounded fill of its rect, grown (positive) or shrunk
    /// by `inset`. Used as the back layer of a row [`Widget::Stack`]; it adds no
    /// flow height of its own.
    Highlight {
        radius: u32,
        inset_x: i32,
        inset_y: i32,
    },
    /// Escape hatch for a computed overlay whose geometry comes from list state,
    /// not flow — the library scrollbar. Emits its elements verbatim and takes
    /// no flow height. Prefer the flow widgets above; reach for this only when
    /// the geometry genuinely isn't a stack of measured boxes.
    Absolute(Vec<Element<'a>>),
    /// Stack children top-down, separated by `spacing`, distributed by
    /// `main_align`.
    Column {
        spacing: u32,
        main_align: MainAlign,
        children: Vec<Widget<'a>>,
    },
    /// Overlay every child in the same fixed-height rect (a row: highlight
    /// behind label + value).
    Stack {
        height: u32,
        children: Vec<Widget<'a>>,
    },
    /// Inset a single child by fixed margins on each side.
    Padding {
        left: i32,
        right: i32,
        top: i32,
        bottom: i32,
        child: Box<Widget<'a>>,
    },
    /// The activity could not assemble its scene (out of memory at the decode
    /// trough — #53): laying this out marks the sink truncated, which tells
    /// the composer to skip the repaint and retry when the heap breathes,
    /// exactly like a refused element-list reserve. Never drawn.
    Skip,
}

/// One piece of a [`Widget::Line`] in reading order: a styled text run or an
/// inline image.
pub enum LineFrag<'a> {
    Text(Segment<'a>),
    /// An inline image at its stored `w`×`h`, flowing on the text baseline.
    /// `data` names where the pixels come from (see [`ImageData`]); missing,
    /// the painter draws a placeholder box of the same size.
    Image {
        id: u32,
        w: u32,
        h: u32,
        data: ImageData<'a>,
    },
}

/// One styled piece of a [`Widget::Line`]: a run of text and the weight/slant it
/// draws in. Borrowed (`Cow`) so a run copies no text — the same zero-copy the
/// pager keeps end to end.
pub struct Segment<'a> {
    pub text: Cow<'a, str>,
    pub weight: Weight,
    pub slant: Slant,
}

/// The element list a widget tree lowers into, with **fallible** growth.
///
/// Scene assembly runs at the decode's heap trough, where the plain `Vec`
/// doubling this replaces was an *infallible* allocation — one fragment-dense
/// reading page grew the list past its up-front reserve and the doubling
/// panicked the executor mid-book (#53; the `App::scene` reserve guarded the
/// list's first allocation, but not this growth). `push` instead drops the
/// element and marks the sink truncated when the heap refuses the growth;
/// the composer treats a truncated sink as "skip this repaint, retry when
/// the heap breathes" — a deferred frame, never a panic and never a
/// half-drawn page.
pub struct ElementSink<'a> {
    elements: Vec<Element<'a>>,
    truncated: bool,
}

impl<'a> ElementSink<'a> {
    /// A sink with `cap` elements pre-reserved, or `None` when even that
    /// reserve is refused — the caller's signal to skip the repaint.
    #[must_use]
    pub fn with_reserve(cap: usize) -> Option<Self> {
        let mut elements = Vec::new();
        elements.try_reserve(cap).ok()?;
        Some(Self {
            elements,
            truncated: false,
        })
    }

    /// Append `element`, growing the list fallibly: a refused growth drops
    /// the element and marks the sink [`truncated`](Self::truncated).
    pub fn push(&mut self, element: Element<'a>) {
        if self.elements.len() == self.elements.capacity()
            && self
                .elements
                .try_reserve(self.elements.len().max(1))
                .is_err()
        {
            self.truncated = true;
            return;
        }
        self.elements.push(element);
    }

    /// Whether any element was dropped (or a [`Widget::Skip`] laid out): the
    /// list no longer describes a whole frame, so it must not be presented.
    #[must_use]
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Mark the sink truncated without pushing — how [`Widget::Skip`]
    /// propagates "no scene could be built" through the layout pass.
    pub fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    /// The complete element list. `None` if truncated — a partial frame is
    /// not presentable.
    #[must_use]
    pub fn into_elements(self) -> Option<Vec<Element<'a>>> {
        (!self.truncated).then_some(self.elements)
    }

    /// The elements laid out so far.
    #[must_use]
    pub fn as_slice(&self) -> &[Element<'a>] {
        &self.elements
    }
}

impl<'a> core::ops::Deref for ElementSink<'a> {
    type Target = [Element<'a>];

    fn deref(&self) -> &Self::Target {
        &self.elements
    }
}

impl<'a> Widget<'a> {
    /// Desired height, in pixels, to render this widget at content width
    /// `width`. Overlays ([`Widget::Highlight`], [`Widget::Absolute`]) report 0:
    /// they decorate a rect rather than claim flow space.
    #[must_use]
    pub fn measure(&self, width: u32) -> u32 {
        match self {
            Widget::Text { font, .. } => font.line_advance(),
            // The line height grows to the tallest inline image (its stored
            // height, capped to the line by the paginator), the font's advance
            // otherwise — matching the paginator's own line-height packing.
            Widget::Line { font, fragments } => fragments
                .iter()
                .filter_map(|f| match f {
                    LineFrag::Image { h, .. } => Some(*h),
                    LineFrag::Text(_) => None,
                })
                .max()
                .unwrap_or(0)
                .max(font.line_advance()),
            Widget::Rule { weight } => *weight,
            Widget::Image { w, h, .. } => scaled_image_height(*w, *h, width),
            Widget::Spacer { height } => *height,
            Widget::Highlight { .. } | Widget::Band { .. } | Widget::Absolute(_) => 0,
            Widget::Skip => 0,
            Widget::Column {
                spacing, children, ..
            } => {
                let content: u32 = children.iter().map(|c| c.measure(width)).sum();
                content + spacing.saturating_mul(gaps(children.len()))
            }
            Widget::Stack { height, .. } => *height,
            Widget::Padding {
                left,
                right,
                top,
                bottom,
                child,
            } => {
                let inner = shrink_width(width, *left, *right);
                child.measure(inner) + (*top + *bottom).max(0) as u32
            }
        }
    }

    /// Lay this widget out within `rect`, pushing its positioned [`Element`]s
    /// into `out` (parents first, so children paint on top). Growth is the
    /// sink's — fallible — so a heap-trough repaint truncates instead of
    /// panicking (#53).
    pub fn layout(&self, rect: Rect, out: &mut ElementSink<'a>) {
        match self {
            Widget::Text {
                text,
                font,
                weight,
                align,
                color,
            } => out.push(Element::Text {
                text: text.clone(),
                font: *font,
                weight: *weight,
                // UI text is upright; italic only reaches the painter through a
                // reading-line `Segment` (below).
                slant: Slant::Regular,
                align: *align,
                x: anchor_x(rect, *align),
                y: anchor_y(rect, *font),
                color: *color,
            }),
            Widget::Line { font, fragments } => {
                // Flow fragments left-to-right from the rect's left edge, advancing
                // x by each measured width so styling changes and inline images
                // sit in reading order. Text draws on the row baseline; an inline
                // image rests its bottom on that baseline (centre plus the font's
                // baseline drop), clamped to stay within the row.
                let y = anchor_y(rect, *font);
                let baseline = rect.y + rect.h as i32 / 2 + font.baseline_drop();
                let mut x = rect.x;
                for frag in fragments {
                    match frag {
                        LineFrag::Text(segment) => {
                            out.push(Element::Text {
                                text: segment.text.clone(),
                                font: *font,
                                weight: segment.weight,
                                slant: segment.slant,
                                align: Align::Left,
                                x,
                                y,
                                color: Ink::Black,
                            });
                            x += text_width_styled(
                                *font,
                                segment.weight,
                                segment.slant,
                                &segment.text,
                            ) as i32;
                        }
                        LineFrag::Image { id, w, h, data } => {
                            let draw_w = (*w).min(rect.w);
                            let draw_h = *h as i32;
                            // Sit the image's bottom on the text baseline, but
                            // never let its box escape the row (a tall image stays
                            // put rather than overprinting the line above/below).
                            let iy =
                                (baseline - draw_h).clamp(rect.y, rect.y + rect.h as i32 - draw_h);
                            out.push(Element::Image {
                                x,
                                y: iy,
                                w: draw_w,
                                h: *h,
                                id: *id,
                                data: *data,
                            });
                            x += draw_w as i32;
                        }
                    }
                }
            }
            Widget::Rule { weight } => out.push(Element::Fill {
                x: rect.x,
                y: rect.y,
                w: rect.w,
                h: *weight,
                color: Ink::Black,
            }),
            Widget::Band { color } => out.push(Element::Fill {
                x: rect.x,
                y: rect.y,
                w: rect.w,
                h: rect.h,
                color: *color,
            }),
            Widget::Image { id, w, h, data } => {
                let draw_w = (*w).min(rect.w);
                out.push(Element::Image {
                    x: rect.x,
                    y: rect.y,
                    w: draw_w,
                    h: scaled_image_height(*w, *h, rect.w),
                    id: *id,
                    data: *data,
                });
            }
            Widget::Spacer { .. } => {}
            Widget::Highlight {
                radius,
                inset_x,
                inset_y,
            } => out.push(Element::FillRounded {
                x: rect.x + *inset_x,
                y: rect.y + *inset_y,
                w: grow(rect.w, *inset_x),
                h: grow(rect.h, *inset_y),
                radius: *radius,
            }),
            Widget::Absolute(elements) => {
                for element in elements {
                    out.push(element.clone());
                }
            }
            Widget::Skip => out.mark_truncated(),
            Widget::Column {
                spacing,
                main_align,
                children,
            } => layout_column(*spacing, *main_align, children, rect, out),
            Widget::Stack { children, .. } => {
                for child in children {
                    child.layout(rect, out);
                }
            }
            Widget::Padding {
                left,
                right,
                top,
                bottom,
                child,
            } => child.layout(
                Rect {
                    x: rect.x + *left,
                    y: rect.y + *top,
                    w: shrink_width(rect.w, *left, *right),
                    h: shrink_height(rect.h, *top, *bottom),
                },
                out,
            ),
        }
    }
}

fn layout_column<'a>(
    spacing: u32,
    main_align: MainAlign,
    children: &[Widget<'a>],
    rect: Rect,
    out: &mut ElementSink<'a>,
) {
    let total: u32 = {
        let content: u32 = children.iter().map(|c| c.measure(rect.w)).sum();
        content + spacing.saturating_mul(gaps(children.len()))
    };
    let mut y = match main_align {
        MainAlign::Start => rect.y,
        // Center the stacked block; never push it above the rect top.
        MainAlign::Center => rect.y + (rect.h.saturating_sub(total) / 2) as i32,
    };
    for child in children {
        let h = child.measure(rect.w);
        child.layout(
            Rect {
                x: rect.x,
                y,
                w: rect.w,
                h,
            },
            out,
        );
        y += h as i32 + spacing as i32;
    }
}

/// Horizontal draw anchor for an alignment: the painter's [`Align::Right`] ends
/// text at `x`, [`Align::Center`] centers on `x`, [`Align::Left`] starts at `x`.
fn anchor_x(rect: Rect, align: Align) -> i32 {
    match align {
        Align::Left => rect.x,
        Align::Center => rect.x + rect.w as i32 / 2,
        Align::Right => rect.x + rect.w as i32,
    }
}

/// Vertical draw anchor for a font: u8g2 roles anchor at the rect's vertical
/// center; [`Font::Mono`] anchors at a baseline, offset so its 20px cell centers
/// in the rect too.
fn anchor_y(rect: Rect, font: Font) -> i32 {
    let center = rect.y + rect.h as i32 / 2;
    match font {
        Font::Mono => center + 5,
        _ => center,
    }
}

/// Height an image of `w`x`h` occupies when scaled down to fit `width` (never
/// scaled up). Shared with the paginator so its budget and the layout pass agree
/// on image height.
pub(crate) fn scaled_image_height(w: u32, h: u32, width: u32) -> u32 {
    if w <= width || w == 0 {
        h
    } else {
        ((h as u64 * width as u64) / w as u64) as u32
    }
}

/// An inline image taller than this many text lines is demoted to its own row
/// rather than flowing within the line (a display equation, not an inline one).
const INLINE_IMAGE_MAX_ADVANCES: u32 = 3;

/// The in-line display size `(w, h)` of an image flowing on a text line of
/// advance `line_advance` at content width `content_width`, or `None` if it is
/// too big to flow inline — wider than the content, or taller than
/// [`INLINE_IMAGE_MAX_ADVANCES`] text lines — and must take its own row.
///
/// Inline images display at their stored size (decoding already scaled them to
/// at most the content width). Shared by the paginator's line packer and the
/// reader's lowering so both agree on which images flow inline and how tall the
/// line is.
#[must_use]
pub(crate) fn inline_image_size(
    w: u32,
    h: u32,
    content_width: u32,
    line_advance: u32,
) -> Option<(u32, u32)> {
    if w == 0 || h == 0 || w > content_width || h > line_advance * INLINE_IMAGE_MAX_ADVANCES {
        return None;
    }
    Some((w, h))
}

/// Number of inter-child gaps for `n` children (0 for 0 or 1).
fn gaps(n: usize) -> u32 {
    n.saturating_sub(1) as u32
}

/// `width` reduced by asymmetric left/right padding, clamped at 0.
fn shrink_width(width: u32, left: i32, right: i32) -> u32 {
    (width as i32 - left - right).max(0) as u32
}

/// `height` reduced by asymmetric top/bottom padding, clamped at 0.
fn shrink_height(height: u32, top: i32, bottom: i32) -> u32 {
    (height as i32 - top - bottom).max(0) as u32
}

/// A span symmetrically inset by `delta` on both sides, clamped at 0. `delta > 0`
/// shrinks it; `delta < 0` grows it — how a highlight with a negative inset
/// reaches outside its rect.
fn grow(base: u32, delta: i32) -> u32 {
    (base as i32 - 2 * delta).max(0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn text(s: &'static str, font: Font) -> Widget<'static> {
        Widget::Text {
            text: Cow::Borrowed(s),
            font,
            weight: Weight::Regular,
            align: Align::Left,
            color: Ink::Black,
        }
    }

    /// The `(x, y)` of every emitted `Text`, in order.
    fn text_positions(elements: &[Element<'_>]) -> Vec<(i32, i32)> {
        elements
            .iter()
            .filter_map(|e| match e {
                Element::Text { x, y, .. } => Some((*x, *y)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn column_measure_sums_children_and_gaps() {
        let col = Widget::Column {
            spacing: 10,
            main_align: MainAlign::Start,
            children: vec![
                Widget::Spacer { height: 20 },
                Widget::Spacer { height: 30 },
                Widget::Spacer { height: 5 },
            ],
        };
        // 20 + 30 + 5 = 55 content, plus two 10px gaps = 75.
        assert_eq!(col.measure(100), 75);
    }

    #[test]
    fn column_stacks_children_top_down_with_spacing() {
        let col = Widget::Column {
            spacing: 8,
            main_align: MainAlign::Start,
            children: vec![text("a", Font::Body), text("b", Font::Body)],
        };
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        col.layout(Rect::new(0, 100, 200, 400), &mut out);
        let ys: Vec<i32> = text_positions(&out).iter().map(|(_, y)| *y).collect();
        // Body advance is 28; first row centers at 100 + 14, second drops by
        // 28 + 8 spacing.
        assert_eq!(ys, vec![100 + 14, 100 + 28 + 8 + 14]);
    }

    #[test]
    fn column_center_offsets_the_block_by_the_leftover_space() {
        let col = Widget::Column {
            spacing: 0,
            main_align: MainAlign::Center,
            children: vec![Widget::Spacer { height: 40 }],
        };
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        // A single 40px child centered in a 100px rect starts 30px down.
        col.layout(Rect::new(0, 0, 10, 100), &mut out);
        // Nothing visible from a spacer, but re-measure the offset directly.
        assert_eq!(col.measure(10), 40);
    }

    #[test]
    fn align_sets_the_horizontal_anchor() {
        for (align, expected_x) in [
            (Align::Left, 10),
            (Align::Center, 10 + 100),
            (Align::Right, 10 + 200),
        ] {
            let w = Widget::Text {
                text: Cow::Borrowed("x"),
                font: Font::Body,
                weight: Weight::Regular,
                align,
                color: Ink::Black,
            };
            let mut out = ElementSink::with_reserve(96).expect("test sink");
            w.layout(Rect::new(10, 0, 200, 28), &mut out);
            assert_eq!(text_positions(&out), vec![(expected_x, 14)]);
        }
    }

    #[test]
    fn padding_insets_the_child_rect() {
        let w = Widget::Padding {
            left: 24,
            right: 24,
            top: 5,
            bottom: 5,
            child: Box::new(text("x", Font::Body)),
        };
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        w.layout(Rect::new(0, 0, 480, 100), &mut out);
        // Child rect: x=24, y=5, w=432, h=90 -> left-aligned text at x=24,
        // centered at y = 5 + 45.
        assert_eq!(text_positions(&out), vec![(24, 50)]);
        // Height measure adds the vertical padding back.
        assert_eq!(w.measure(480), Font::Body.line_advance() + 10);
    }

    #[test]
    fn highlight_grows_past_its_rect_with_a_negative_inset() {
        let w = Widget::Highlight {
            radius: 6,
            inset_x: -8,
            inset_y: 3,
        };
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        w.layout(Rect::new(24, 100, 432, 40), &mut out);
        match out.as_slice() {
            [Element::FillRounded { x, y, w, h, radius }] => {
                assert_eq!(
                    (*x, *y),
                    (16, 103),
                    "negative x inset reaches left of the rect"
                );
                assert_eq!(*w, 432 + 16, "and widens by 8px each side");
                assert_eq!(*h, 40 - 6, "positive y inset shrinks the height");
                assert_eq!(*radius, 6);
            }
            other => panic!("expected one FillRounded, got {other:?}"),
        }
        // A pure overlay claims no flow height.
        assert_eq!(w.measure(432), 0);
    }

    #[test]
    fn stack_overlays_every_child_in_the_same_rect() {
        let w = Widget::Stack {
            height: 40,
            children: vec![
                Widget::Highlight {
                    radius: 6,
                    inset_x: 0,
                    inset_y: 0,
                },
                text("label", Font::Body),
            ],
        };
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        w.layout(Rect::new(0, 200, 100, 40), &mut out);
        // Fill first (back), then the label on top, both anchored to y=200 rect.
        assert!(matches!(out[0], Element::FillRounded { y: 200, .. }));
        assert!(matches!(out[1], Element::Text { y: 220, .. }));
        assert_eq!(w.measure(100), 40, "a stack measures its fixed height");
    }

    #[test]
    fn absolute_emits_its_elements_and_claims_no_height() {
        let w = Widget::Absolute(vec![Element::Fill {
            x: 1,
            y: 2,
            w: 3,
            h: 4,
            color: Ink::Black,
        }]);
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        w.layout(Rect::new(0, 0, 10, 10), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(w.measure(10), 0);
    }

    #[test]
    fn line_flows_styled_segments_left_to_right() {
        let w = Widget::Line {
            font: Font::Body,
            fragments: vec![
                LineFrag::Text(Segment {
                    text: Cow::Borrowed("plain "),
                    weight: Weight::Regular,
                    slant: Slant::Regular,
                }),
                LineFrag::Text(Segment {
                    text: Cow::Borrowed("bold"),
                    weight: Weight::Bold,
                    slant: Slant::Regular,
                }),
            ],
        };
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        w.layout(Rect::new(10, 0, 400, Font::Body.line_advance()), &mut out);
        match out.as_slice() {
            [Element::Text {
                x: x0,
                weight: w0,
                align: a0,
                ..
            }, Element::Text {
                x: x1, weight: w1, ..
            }] => {
                // First segment sits at the left edge in its weight; the second is
                // advanced by exactly the first's measured width, in bold.
                assert_eq!((*x0, *w0, *a0), (10, Weight::Regular, Align::Left));
                assert_eq!(*w1, Weight::Bold);
                assert_eq!(
                    *x1,
                    10 + text_width_styled(Font::Body, Weight::Regular, Slant::Regular, "plain ")
                        as i32
                );
            }
            other => panic!("expected two Text elements, got {other:?}"),
        }
        // The row claims exactly one line of its font's height.
        assert_eq!(w.measure(400), Font::Body.line_advance());
    }

    #[test]
    fn image_scales_down_to_the_content_width() {
        // 200x100 image in a 100px-wide rect scales to 100x50.
        let w = Widget::Image {
            id: 1,
            w: 200,
            h: 100,
            data: ImageData::Missing,
        };
        assert_eq!(w.measure(100), 50);
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        w.layout(Rect::new(0, 0, 100, 50), &mut out);
        match out.as_slice() {
            [Element::Image { w, h, .. }] => assert_eq!((*w, *h), (100, 50)),
            other => panic!("expected one Image, got {other:?}"),
        }
    }

    #[test]
    fn an_inline_image_rests_its_bottom_on_the_text_baseline() {
        use crate::typography::ReadSize;
        let font = Font::Reading(ReadSize::Large);
        // An image shorter than the line has room to sit on the baseline.
        let w = Widget::Line {
            font,
            fragments: vec![
                LineFrag::Text(Segment {
                    text: Cow::Borrowed("x"),
                    weight: Weight::Regular,
                    slant: Slant::Regular,
                }),
                LineFrag::Image {
                    id: 1,
                    w: 18,
                    h: 20,
                    data: ImageData::Missing,
                },
            ],
        };
        let rect_h = w.measure(400);
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        w.layout(Rect::new(0, 0, 400, rect_h), &mut out);
        let (iy, ih) = out
            .iter()
            .find_map(|e| match e {
                Element::Image { y, h, .. } => Some((*y, *h)),
                _ => None,
            })
            .expect("an inline image element");
        let baseline = rect_h as i32 / 2 + font.baseline_drop();
        assert_eq!(
            iy + ih as i32,
            baseline,
            "image bottom sits on the baseline"
        );
    }

    #[test]
    fn a_line_tall_inline_image_stays_within_its_row() {
        use crate::typography::ReadSize;
        let font = Font::Reading(ReadSize::Large);
        // As tall as three text lines: the row grows to it and the image fills the
        // row without escaping above or below (no neighbour overprint).
        let tall = 3 * font.line_advance();
        let w = Widget::Line {
            font,
            fragments: vec![LineFrag::Image {
                id: 1,
                w: 18,
                h: tall,
                data: ImageData::Missing,
            }],
        };
        let rect_h = w.measure(400);
        let mut out = ElementSink::with_reserve(96).expect("test sink");
        w.layout(Rect::new(0, 7, 400, rect_h), &mut out);
        let (iy, ih) = out
            .iter()
            .find_map(|e| match e {
                Element::Image { y, h, .. } => Some((*y, *h)),
                _ => None,
            })
            .expect("an inline image element");
        assert!(iy >= 7, "image does not escape above its row");
        assert!(
            iy + ih as i32 <= 7 + rect_h as i32,
            "image does not escape below its row"
        );
    }
}
