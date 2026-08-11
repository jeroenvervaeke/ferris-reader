//! The reader's view: page geometry, and lowering the pager's current page
//! (plus any progress banner) into a widget tree.
//!
//! Every allocation in the assembly big enough to fail on the fragmented
//! trough (~896 bytes up — see `oom_turn_survival`) is **fallible**: the
//! reader repaints at the background decode's heap trough (the progress
//! banner moving, a turn landing mid-decode), where an infallible allocation
//! panicked the executor and froze the device (#53). Assembly that cannot
//! get memory returns [`Widget::Skip`] — the composer skips the repaint and
//! retries when the heap breathes; the previous frame stays on the glass.
//! (Tiny allocations — a truncated title, the banner pill's two elements —
//! stay plain: the trough always keeps holes that small.)

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use ferris_hal::DeviceModel;

use crate::doc::paginate::{LineFragment, PageItem, Pager};
use crate::doc::{ImageId, InlineStyle, ListMarker};
use crate::layout::{BookThumbnail, LineFrag, MainAlign, Segment, TableLineCell, Widget};
use crate::render::{Dimensions, RenderCtx};
use crate::typography::{Align, Font, Slant, Weight};
use crate::ui::{widgets, METRICS};

use super::decode::DecodeRetry;
use super::toc::{self, ContentsState, CONTENTS_ROWS};
use super::{ReaderActivity, ReaderBody};

/// Height of the title strip (the centered book name plus the gap under it),
/// above the page content.
const TITLE_STRIP: u32 = 44;

/// Vertical gap under the title line before the page body.
const TITLE_GAP: u32 = 24;

/// Space reserved under the page for the end-of-book marker, so a full final
/// page plus the marker still clears the button sheet.
const END_ROOM: u32 = 28;

/// Gap between the page content and the button-sheet strip.
const BOTTOM_GAP: u32 = 6;

const MENU_DETAILS_GAP: u32 = 8;
const MENU_HEIGHT: u32 = 300 + MENU_DETAILS_GAP;
const MENU_HEIGHT_WITH_COVER: u32 = 344 + MENU_DETAILS_GAP;
const READING_SETTINGS_HEIGHT: u32 = 304;
const DETAILS_HEIGHT: u32 = 100;
const DETAILS_HEIGHT_WITH_COVER: u32 = 136;
const CONTENTS_HEIGHT: u32 = 480;
const BREADCRUMB_BOTTOM: u32 = 9;

/// The reader's scene: title strip, then the current page's lines and images,
/// then whichever marker the state deserves (progress banner, retry banner, or
/// the quiet end-of-book flow marker). [`Widget::Skip`] when the heap refuses
/// the assembly (see the module docs).
pub(super) fn scene<'a>(reader: &'a ReaderActivity, ctx: RenderCtx) -> Widget<'a> {
    try_scene(reader, ctx).unwrap_or(Widget::Skip)
}

/// The fallible assembly behind [`scene`]: `None` exactly when an allocation
/// was refused.
fn try_scene<'a>(reader: &'a ReaderActivity, ctx: RenderCtx) -> Option<Widget<'a>> {
    if let Some(jump) = reader.jump_dialog() {
        return Some(jump.scene(ctx));
    }
    // Title strip: the book name, centered, small print, truncated so an
    // overlong OPF title (subtitle and all) never overruns the margins.
    let content_w = ctx.dimensions.width - 2 * METRICS.margin as u32;
    let item_count = reader.pager().map_or(0, Pager::item_count);
    // One reserve up front for the worst case this scene can push: title +
    // gap, every page item, and the banner (or the end marker's two
    // widgets). The pushes below then never allocate.
    let mut children = Vec::new();
    children.try_reserve_exact(2 + item_count + 2).ok()?;
    children.push(widgets::title_value(reader.book_title(), "", content_w));
    children.push(Widget::Spacer { height: TITLE_GAP });

    let pager = match &reader.body {
        ReaderBody::Loading => {
            children.push(widgets::note("Preparing book"));
            return with_overlay(reader, ctx, body(children));
        }
        ReaderBody::Notice { message, .. } => {
            children.push(widgets::note(message));
            return with_overlay(reader, ctx, body(children));
        }
        ReaderBody::Pager(pager) => pager,
    };
    if pager.errored() {
        children.push(widgets::note("Storage error reading book"));
        return with_overlay(reader, ctx, body(children));
    }

    for i in 0..pager.item_count().min(item_count) {
        match pager.item(i) {
            Some(PageItem::Line { text: "", font, .. }) => {
                // A blank spacer between paragraphs keeps its line height.
                children.push(Widget::Spacer {
                    height: font.line_advance(),
                });
            }
            Some(PageItem::Line {
                text: _,
                font,
                align,
                inset,
                marker,
                quote_depth,
            }) => {
                children.push(reading_line(
                    pager,
                    i,
                    font,
                    align,
                    inset,
                    marker,
                    quote_depth,
                    |id| reader.page_image(id),
                )?);
            }
            Some(PageItem::TableLine {
                cells,
                font,
                top,
                bottom,
                height,
            }) => {
                let mut lowered = heapless::Vec::new();
                for cell in cells {
                    let _ = lowered.push(TableLineCell {
                        text: cell.text,
                        x: cell.x,
                        width: cell.width,
                        header: cell.header,
                    });
                }
                children.push(Widget::TableLine {
                    cells: lowered,
                    font,
                    top,
                    bottom,
                    height: height as u32,
                });
            }
            Some(PageItem::Image(image)) => children.push(Widget::Image {
                id: image.id,
                w: image.width as u32,
                h: image.height as u32,
                align: Align::Left,
                data: reader.page_image(image.id),
            }),
            Some(PageItem::Rule) => children.push(Widget::Rule { weight: 2 }),
            None => {}
        }
    }

    // A working state gets the loud progress banner — a black pill over the
    // page bottom, impossible to read past (its predecessor was a Small
    // centered line that blended into the body text). While decoding toward
    // a saved place the reader hasn't reached (the page shown is the start,
    // not where they were) it says so — even mid-book, not just at the
    // frontier. The true end of the book keeps the quiet flow marker: that
    // one *should* be subtle.
    match &reader.build {
        Some(_) => {
            let pct = reader.present_percent(false);
            let message = if reader.pending_resume.is_some() {
                // Byte progress of the one section being awaited: the
                // section-count percentage stays 0 for the restore's whole
                // life (the target section decodes first, alone), which
                // read as frozen.
                let pct = reader.present_percent(true);
                // ASCII hyphen: an em dash has no glyph in the UI faces.
                Some(banner_text(format_args!("Restoring your place - {pct}%"))?)
            } else if pager.at_end() {
                Some(banner_text(format_args!("Decoding {pct}%"))?)
            } else {
                None
            };
            if let Some(message) = message {
                children.push(widgets::progress_banner(message, ctx.dimensions));
            }
        }
        // The decode died on a storage error: say so instead of silently
        // dropping the "Decoding N%" banner (the failure mode where a
        // reader sat overnight at 32% with no sign anything was wrong).
        None if reader.decode_retry.is_some() => {
            // Honest about the *reason*, not just the state: the reader
            // knows what killed the decode (out of memory vs a storage
            // error), and a banner that hides it reads as a shrug.
            let reason = match reader.last_decode_error {
                Some("out-of-memory") => "out of memory",
                Some("storage") => "storage error",
                _ => "decode error",
            };
            let message = if reader
                .decode_retry
                .as_ref()
                .is_some_and(DecodeRetry::exhausted)
            {
                banner_text(format_args!(
                    "Decoding stopped ({reason}) - reopen to retry"
                ))?
            } else {
                banner_text(format_args!("Decode hit {reason} - retrying"))?
            };
            children.push(widgets::progress_banner(message, ctx.dimensions));
        }
        None if pager.at_end() => {
            children.push(Widget::Spacer { height: 8 });
            children.push(widgets::text(
                Cow::Borrowed("· End ·"),
                Font::Small,
                Align::Center,
            ));
        }
        None => {}
    }
    with_overlay(reader, ctx, body(children))
}

fn with_overlay<'a>(
    reader: &'a ReaderActivity,
    ctx: RenderCtx,
    page: Widget<'a>,
) -> Option<Widget<'a>> {
    if let Some(sheet) = &reader.reading_settings {
        let content_w = ctx.dimensions.width - 2 * METRICS.margin as u32;
        let mut children = Vec::new();
        let shows_antialias = reader.model == DeviceModel::X4;
        children
            .try_reserve_exact(6 + usize::from(shows_antialias))
            .ok()?;
        if sheet.failed() {
            children.push(widgets::note("The book could not be read."));
            children.push(widgets::text(
                Cow::Borrowed("The previous view is still available."),
                Font::Small,
                Align::Center,
            ));
            children.push(Widget::Spacer { height: 12 });
        }
        children.push(widgets::list_row(
            Cow::Borrowed("Font size"),
            sheet.draft_font.label(),
            !sheet.failed() && sheet.selected == 0,
            content_w,
        ));
        if shows_antialias {
            children.push(widgets::list_row(
                Cow::Borrowed("Text smoothing"),
                if reader.settings.text_antialias {
                    "On"
                } else {
                    "Off"
                },
                !sheet.failed() && sheet.selected == 1,
                content_w,
            ));
        }
        children.push(widgets::list_row(
            Cow::Borrowed("Images"),
            reader.settings.image_tones.label(),
            !sheet.failed() && sheet.selected == 1 + u8::from(shows_antialias),
            content_w,
        ));
        if !sheet.failed() {
            children.push(Widget::Spacer { height: 12 });
            children.push(widgets::text(
                Cow::Borrowed("Preview is live. Apply saves the changes."),
                Font::Small,
                Align::Left,
            ));
        }
        return widgets::bottom_sheet(
            page,
            Cow::Borrowed(if sheet.failed() {
                "Couldn't update preview"
            } else {
                "Reading settings"
            }),
            READING_SETTINGS_HEIGHT,
            children,
            ctx.dimensions,
        );
    }
    if !reader.contents.is_overlay_visible() {
        return Some(page);
    }

    let menu_visible = matches!(
        reader.contents,
        ContentsState::Menu { .. }
            | ContentsState::MenuDecode { .. }
            | ContentsState::LoadingDecode
            | ContentsState::LoadingMap
    );
    let (height, title) = match &reader.contents {
        ContentsState::Open(sheet)
        | ContentsState::OpenDecode(sheet)
        | ContentsState::OpenMap(sheet) => (CONTENTS_HEIGHT, Cow::Borrowed(sheet.status.as_str())),
        ContentsState::Menu { .. }
        | ContentsState::MenuDecode { .. }
        | ContentsState::LoadingDecode
        | ContentsState::LoadingMap => (
            if reader.menu_cover().is_some() {
                MENU_HEIGHT_WITH_COVER
            } else {
                MENU_HEIGHT
            },
            Cow::Borrowed(""),
        ),
        ContentsState::Closed(_)
        | ContentsState::ParkedDecode(_)
        | ContentsState::ResumingDecode
        | ContentsState::ResumingMap => unreachable!(),
    };
    let mut children = Vec::new();
    children.try_reserve_exact(CONTENTS_ROWS + 10).ok()?;

    let content_w = ctx.dimensions.width - 2 * METRICS.margin as u32;
    if menu_visible {
        let cover = reader.menu_cover().map(|cover| BookThumbnail {
            id: cover.image.id,
            width: u32::from(cover.image.width),
            height: u32::from(cover.image.height),
            data: cover.pixels.data(),
        });
        let text_w = content_w.saturating_sub(if cover.is_some() { 112 } else { 8 });
        let page = reader.menu_page_text();
        children.push(Widget::BookDetails {
            cover,
            title: widgets::fit_prefix(Cow::Borrowed(reader.book_title()), Font::Medium, text_w),
            author: widgets::fit_prefix(
                Cow::Borrowed(reader.author().unwrap_or("")),
                Font::Small,
                text_w,
            ),
            progress: if !page.is_empty() {
                ""
            } else if reader.reading_progress.text().is_empty() {
                "Progress unavailable"
            } else {
                reader.reading_progress.text()
            },
            page,
            height: if cover.is_some() {
                DETAILS_HEIGHT_WITH_COVER
            } else {
                DETAILS_HEIGHT
            },
        });
        children.push(Widget::Spacer {
            height: MENU_DETAILS_GAP,
        });
    }
    match &reader.contents {
        ContentsState::Menu {
            selected, message, ..
        } => {
            if reader.has_contents() {
                children.push(widgets::list_row(
                    Cow::Borrowed("Contents"),
                    if reader.build.is_some() {
                        reader.decode_status()
                    } else {
                        ""
                    },
                    *selected == 0,
                    content_w,
                ));
            }
            let jump_index = usize::from(reader.has_contents());
            children.push(widgets::list_row(
                Cow::Borrowed("Jump to page"),
                reader.jump_menu_status(),
                *selected == jump_index,
                content_w,
            ));
            let settings_index = jump_index + 1;
            children.push(widgets::list_row(
                Cow::Borrowed("Reading settings"),
                "",
                *selected == settings_index,
                content_w,
            ));
            let refresh_index = settings_index + 1;
            children.push(widgets::list_row(
                Cow::Borrowed("Clean screen"),
                "",
                *selected == refresh_index,
                content_w,
            ));
            if let Some(message) = message {
                children.push(widgets::text(
                    Cow::Borrowed(message),
                    Font::Small,
                    Align::Center,
                ));
            }
        }
        ContentsState::MenuDecode { selected, .. } => {
            children.push(widgets::list_row(
                Cow::Borrowed("Contents"),
                "",
                *selected == 0,
                content_w,
            ));
            children.push(widgets::list_row(
                Cow::Borrowed("Jump to page"),
                reader.jump_menu_status(),
                *selected == 1,
                content_w,
            ));
            children.push(widgets::list_row(
                Cow::Borrowed("Reading settings"),
                "",
                *selected == 2,
                content_w,
            ));
            children.push(widgets::list_row(
                Cow::Borrowed("Clean screen"),
                "",
                *selected == 3,
                content_w,
            ));
        }
        ContentsState::LoadingDecode | ContentsState::LoadingMap => {
            children.push(widgets::list_row(
                Cow::Borrowed("Contents"),
                if reader.build.is_some() {
                    reader.decode_status()
                } else {
                    ""
                },
                true,
                content_w,
            ));
            children.push(widgets::list_row(
                Cow::Borrowed("Jump to page"),
                reader.jump_menu_status(),
                false,
                content_w,
            ));
            children.push(widgets::list_row(
                Cow::Borrowed("Reading settings"),
                "",
                false,
                content_w,
            ));
            children.push(widgets::list_row(
                Cow::Borrowed("Clean screen"),
                "",
                false,
                content_w,
            ));
            children.push(widgets::text(
                Cow::Borrowed("Loading contents"),
                Font::Small,
                Align::Center,
            ));
        }
        ContentsState::Open(sheet)
        | ContentsState::OpenDecode(sheet)
        | ContentsState::OpenMap(sheet) => {
            let toc = &sheet.toc;
            let entries = toc.entries();
            let total = toc::branch_len(toc, sheet.branch);
            children.push(widgets::text(
                Cow::Borrowed(sheet.breadcrumb.as_str()),
                Font::Small,
                Align::Left,
            ));
            children.push(Widget::Spacer { height: 4 });
            children.push(Widget::Rule { weight: 1 });
            children.push(Widget::Spacer { height: 4 });
            let first = sheet.selected / CONTENTS_ROWS * CONTENTS_ROWS;
            for row in first..(first + CONTENTS_ROWS).min(total) {
                let index = toc::branch_entry(toc, sheet.branch, row)?;
                let entry = entries.get(index)?;
                let goes_up = sheet.branch.is_some() && row == 0;
                let opens_current_branch = sheet.branch == Some(index) && row == 1;
                let has_children =
                    !goes_up && !opens_current_branch && toc::has_children(toc, index);
                children.push(widgets::list_row(
                    if goes_up {
                        Cow::Borrowed("Up one level")
                    } else if opens_current_branch {
                        Cow::Borrowed("Open this section")
                    } else {
                        Cow::Borrowed(entry.label())
                    },
                    if goes_up {
                        ""
                    } else {
                        match (index == sheet.current, has_children) {
                            (true, true) => "Here >",
                            (true, false) => "Here",
                            (false, true) => ">",
                            (false, false) => "",
                        }
                    },
                    row == sheet.selected,
                    content_w,
                ));
            }
            let list_top = widgets::bottom_sheet_content_top(ctx.dimensions, height)
                + Font::Small.line_advance() as i32
                + BREADCRUMB_BOTTOM as i32;
            if let Some(bar) =
                widgets::scrollbar(total, CONTENTS_ROWS, first, ctx.dimensions.width, list_top)
            {
                children.push(bar);
            }
        }
        ContentsState::Closed(_)
        | ContentsState::ParkedDecode(_)
        | ContentsState::ResumingDecode
        | ContentsState::ResumingMap => {}
    }

    widgets::bottom_sheet(page, title, height, children, ctx.dimensions)
}

/// Longest banner message the reader composes, with headroom ("Decoding
/// stopped (out of memory) - reopen to retry" is 50 ASCII bytes).
const BANNER_TEXT_CAP: usize = 64;

/// Format a banner message into a fallibly-reserved `String` — the trough-safe
/// stand-in for `format!`, whose growth is infallible. Every reader banner
/// fits [`BANNER_TEXT_CAP`] by construction, so the single reserve is the
/// only allocation.
fn banner_text(args: core::fmt::Arguments<'_>) -> Option<String> {
    let mut out = String::new();
    out.try_reserve_exact(BANNER_TEXT_CAP).ok()?;
    let _ = out.write_fmt(args); // cannot grow: see BANNER_TEXT_CAP
    Some(out)
}

/// Wrap width and page-height budget for a device, in portrait. The panel is
/// natively landscape, so the logical (portrait) width is its native height. The
/// budget leaves room for the title strip, the bottom gap, and the end marker so
/// content never collides with the button sheet. `body_font` is the reading face
/// the page is measured against, so the budget floor tracks the chosen size.
pub(super) fn geometry(model: DeviceModel, body_font: Font) -> Dimensions {
    let g = model.geometry();
    let screen_w = g.height(); // portrait width
    let screen_h = g.width(); // portrait height
    let content_width = screen_w - 2 * METRICS.margin as u32;
    // The app insets the body by content_top and the sheet; the title strip,
    // bottom gap and end-marker room live inside what's left.
    let reserved = METRICS.content_top + METRICS.sheet_height + TITLE_STRIP + BOTTOM_GAP + END_ROOM;
    let page_height = screen_h
        .saturating_sub(reserved)
        .max(body_font.line_advance());
    Dimensions {
        width: content_width,
        height: page_height,
    }
}

/// Build the widget for one display line, borrowing the pager's page buffer.
/// A wholly-plain line (the common case) stays a single [`Widget::Text`] with no
/// per-segment allocation; a line carrying inline emphasis or an inline image
/// becomes a [`Widget::Line`] of styled segments and pictures. `image_data`
/// resolves each inline image's preloaded pixels (a placeholder box otherwise).
/// `None` when the heap refuses the fragment list (the caller skips the frame).
#[allow(clippy::too_many_arguments)]
fn reading_line<'a>(
    pager: &'a Pager,
    index: usize,
    font: Font,
    align: Align,
    inset: u16,
    marker: Option<ListMarker>,
    quote_depth: u8,
    image_data: impl Fn(ImageId) -> crate::render::ImageData<'a>,
) -> Option<Widget<'a>> {
    let text = pager.line(index)?;
    let fragments = pager.line_fragments(index);
    // Fast path: a plain line with no inline images renders as one Text widget.
    let plain_text_only = fragments
        .iter()
        .all(|f| matches!(f, LineFragment::Text(s) if s.style == InlineStyle::PLAIN));
    if plain_text_only && quote_depth > 0 {
        return Some(widgets::quote_line(Cow::Borrowed(text), font, quote_depth));
    }
    if plain_text_only && inset == 0 && marker.is_none() {
        return Some(widgets::text(Cow::Borrowed(text), font, align));
    }
    let marker = match marker {
        None => None,
        Some(ListMarker::Bullet) => Some(Cow::Borrowed("•")),
        Some(ListMarker::Ordinal(value)) => {
            let mut text = String::new();
            text.try_reserve_exact(11).ok()?;
            let _ = write!(text, "{value}.");
            Some(Cow::Owned(text))
        }
    };
    let mut lowered = Vec::new();
    lowered.try_reserve_exact(fragments.len()).ok()?;
    lowered.extend(fragments.iter().map(|frag| match frag {
        LineFragment::Text(span) => LineFrag::Text(Segment {
            text: Cow::Borrowed(span.text),
            font: span.style.font(font),
            weight: emphasis_weight(span.style),
            slant: emphasis_slant(span.style),
        }),
        LineFragment::Image(image) => LineFrag::Image {
            id: image.id,
            w: image.width as u32,
            h: image.height as u32,
            data: image_data(image.id),
        },
    }));
    Some(Widget::Line {
        font,
        inset,
        marker,
        quote_depth,
        fragments: lowered,
    })
}

/// Map an inline style to the draw weight: bold emphasis draws bold, everything
/// else (italic, code, plain) keeps its weight regular — italic is a separate
/// axis now ([`emphasis_slant`]), so bold and italic no longer collapse.
fn emphasis_weight(style: InlineStyle) -> Weight {
    style.weight()
}

/// Map an inline style to the draw slant: italic emphasis draws italic (the
/// reading face has a true italic), on any role that has one; the UI roles
/// ignore it. `code` and plain text stay upright.
fn emphasis_slant(style: InlineStyle) -> Slant {
    style.slant()
}

/// The reader body frame: `children` stacked from the top, inset by the side
/// margins. The app lays this into the area above the button sheet.
fn body(children: Vec<Widget<'_>>) -> Widget<'_> {
    Widget::Column {
        spacing: 0,
        main_align: MainAlign::Start,
        inset: METRICS.margin,
        children,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::typography::ReadSize;

    #[test]
    fn geometry_gives_a_sane_page_on_both_devices() {
        assert_eq!(
            core::mem::size_of::<Dimensions>(),
            core::mem::size_of::<(u32, u32)>()
        );
        let body_font = Font::Reading(ReadSize::default());
        for model in [DeviceModel::X3, DeviceModel::X4] {
            let dimensions = geometry(model, body_font);
            assert!(
                dimensions.width > 200,
                "content width too small: {}",
                dimensions.width
            );
            // The budget must hold a screenful of body lines, but not the whole
            // panel (the sheet, title strip and margins are reserved).
            let rows = dimensions.height / body_font.line_advance();
            assert!((10..40).contains(&rows), "unexpected rows-per-page: {rows}");
            assert!(
                dimensions.height < model.geometry().width(),
                "budget leaves no chrome room"
            );
        }
    }

    #[test]
    fn x3_default_page_fits_nineteen_lines() {
        let body_font = Font::Reading(ReadSize::default());
        let dimensions = geometry(DeviceModel::X3, body_font);
        assert_eq!(dimensions.height / body_font.line_advance(), 19);
    }

    #[test]
    fn emphasis_weight_is_bold_only_for_bold_spans() {
        // Weight and slant are separate axes now: only bold emphasis draws bold.
        assert_eq!(emphasis_weight(InlineStyle::BOLD), Weight::Bold);
        assert_eq!(
            emphasis_weight(InlineStyle::BOLD.with(InlineStyle::ITALIC)),
            Weight::Bold
        );
        assert_eq!(emphasis_weight(InlineStyle::ITALIC), Weight::Regular);
        assert_eq!(emphasis_weight(InlineStyle::CODE), Weight::Regular);
        assert_eq!(emphasis_weight(InlineStyle::PLAIN), Weight::Regular);
    }

    #[test]
    fn emphasis_slant_is_italic_only_for_italic_spans() {
        // The reading face has a true italic, so italic emphasis draws italic —
        // combined with bold for a bold-italic span.
        assert_eq!(emphasis_slant(InlineStyle::ITALIC), Slant::Italic);
        assert_eq!(
            emphasis_slant(InlineStyle::BOLD.with(InlineStyle::ITALIC)),
            Slant::Italic
        );
        assert_eq!(emphasis_slant(InlineStyle::BOLD), Slant::Regular);
        assert_eq!(emphasis_slant(InlineStyle::CODE), Slant::Regular);
        assert_eq!(emphasis_slant(InlineStyle::PLAIN), Slant::Regular);
    }
}
