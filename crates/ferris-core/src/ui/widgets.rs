//! The widget vocabulary: header, list row, notes/footers, button-sheet.
//! Every dimension comes from [`METRICS`](crate::ui::METRICS); look and
//! geometry follow the CrossPoint Lyra theme (`LyraTheme` in the reference
//! firmware).

use alloc::borrow::Cow;
use alloc::string::String;

use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{
    CornerRadiiBuilder, PrimitiveStyle, PrimitiveStyleBuilder, Rectangle, RoundedRectangle,
};
use ferris_hal::DeviceModel;

use crate::framebuffer::FrameBuffer;
use crate::ui::{text, METRICS};

/// Screen header: bold title with a bold rule under it.
pub fn header(title: &str, fb: &mut FrameBuffer) {
    let (w, _) = fb.size();
    text::draw_left(
        &text::title_font(),
        title,
        METRICS.margin,
        METRICS.header_title_y,
        BinaryColor::On,
        fb,
    );
    let _ = Rectangle::new(
        Point::new(METRICS.margin, METRICS.header_rule_y),
        Size::new(w - 2 * METRICS.margin as u32, METRICS.header_rule_weight),
    )
    .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
    .draw(fb);
}

/// One list row at `index` (0-based from `METRICS.list_top`): label left in
/// the body font, value right in the small font, rounded dark highlight
/// when selected. A label too long for the space left by `value` is
/// truncated with `...` so the two never collide.
pub fn row(index: usize, label: &str, value: &str, selected: bool, fb: &mut FrameBuffer) {
    let (w, _) = fb.size();
    let height = METRICS.row_height;
    let y = METRICS.list_top + index as i32 * height + height / 2;
    let ink = if selected {
        let radius = Size::new(METRICS.corner_radius, METRICS.corner_radius);
        let _ = RoundedRectangle::new(
            Rectangle::new(
                Point::new(METRICS.margin - 8, y - height / 2 + 3),
                Size::new(w - 2 * (METRICS.margin as u32 - 8), height as u32 - 6),
            ),
            CornerRadiiBuilder::new().all(radius).build(),
        )
        .into_styled(PrimitiveStyle::with_fill(BinaryColor::On))
        .draw(fb);
        BinaryColor::Off
    } else {
        BinaryColor::On
    };
    let label = fit_label(label, value, w);
    text::draw_left(&text::body_font(), &label, METRICS.margin + 4, y, ink, fb);
    text::draw_right(
        &text::small_font(),
        value,
        w as i32 - METRICS.margin - 4,
        y,
        ink,
        fb,
    );
}

/// Truncate `label` with a trailing `...` so it never collides with the
/// right-aligned `value` on a `screen_w`-wide row. Borrows the label
/// unchanged when it already fits (the common case), so short labels
/// don't allocate.
fn fit_label<'a>(label: &'a str, value: &str, screen_w: u32) -> Cow<'a, str> {
    let font = text::body_font();
    let value_w = text::width(&text::small_font(), value) as i32;
    // Label runs from `margin + 4` to where the value begins, less a gap.
    let available = screen_w as i32 - 2 * METRICS.margin - 8 - value_w - 16;
    if text::width(&font, label) as i32 <= available {
        return Cow::Borrowed(label);
    }
    let ellipsis_w = text::width(&font, "...") as i32;
    let mut out = String::new();
    for c in label.chars() {
        out.push(c);
        if text::width(&font, &out) as i32 + ellipsis_w > available {
            out.pop();
            break;
        }
    }
    out.push_str("...");
    Cow::Owned(out)
}

/// A centered helper sentence (medium font) under `count` list rows.
pub fn note_below_rows(message: &str, count: usize, fb: &mut FrameBuffer) {
    let (w, _) = fb.size();
    let y = METRICS.list_top + count as i32 * METRICS.row_height + 32;
    text::draw_centered(
        &text::medium_font(),
        message,
        (w / 2) as i32,
        y,
        BinaryColor::On,
        fb,
    );
}

/// A file path as small print just above the button-sheet strip,
/// left-truncated with `...` so the deepest path segment stays visible
/// (CrossPoint's ellipsized path line in the file browser).
pub fn path_footer(path: &str, fb: &mut FrameBuffer) {
    let (w, h) = fb.size();
    let font = text::small_font();
    let available = w as i32 - 2 * METRICS.margin;
    let mut line = alloc::string::String::from(path);
    if text::width(&font, path) as i32 > available {
        line = alloc::string::String::from("...");
        for (i, _) in path.char_indices().skip(1) {
            let mut out = alloc::string::String::from("...");
            out.push_str(&path[i..]);
            if text::width(&font, &out) as i32 <= available {
                line = out;
                break;
            }
        }
    }
    text::draw_centered(
        &font,
        &line,
        (w / 2) as i32,
        h as i32 - METRICS.sheet_height as i32 - METRICS.footer_gap,
        BinaryColor::On,
        fb,
    );
}

/// Centered small print just above the button-sheet strip.
pub fn footer_hint(message: &str, fb: &mut FrameBuffer) {
    let (w, h) = fb.size();
    text::draw_centered(
        &text::small_font(),
        message,
        (w / 2) as i32,
        h as i32 - METRICS.sheet_height as i32 - METRICS.footer_gap,
        BinaryColor::On,
        fb,
    );
}

/// Sheet tab x positions in portrait, in physical front-button order
/// (Back, Confirm, Left, Right) — Lyra's per-device tables.
fn sheet_tab_positions(model: DeviceModel) -> [i32; 4] {
    match model {
        DeviceModel::X3 => [65, 157, 291, 383],
        DeviceModel::X4 => [58, 146, 254, 342],
    }
}

/// The button-sheet: rounded tabs rising from the bottom edge showing what
/// each physical front button currently does. `labels` are per *physical
/// position* in hardware order; `None` = short stub tab, so the row of
/// four always shows which physical buttons exist.
///
/// Drawn by `App` as chrome after the activity renders — activities only
/// declare logical labels (`Activity::button_labels`) and never place tabs
/// themselves, which is what keeps the sheet truthful under any remap.
pub fn sheet(model: DeviceModel, labels: [Option<&str>; 4], fb: &mut FrameBuffer) {
    let (_, h) = fb.size();
    for (x, label) in sheet_tab_positions(model).into_iter().zip(labels) {
        let height = if label.is_some() {
            METRICS.sheet_height
        } else {
            METRICS.sheet_stub_height
        };
        let top = h as i32 - height as i32;
        // Top corners rounded, bottom square: the tab visually rises out of
        // the screen edge. The border is drawn one pixel taller than the
        // screen so its bottom edge lands off-panel — no bottom line.
        let radius = Size::new(METRICS.corner_radius, METRICS.corner_radius);
        let corners = CornerRadiiBuilder::new()
            .top_left(radius)
            .top_right(radius)
            .build();
        let style = PrimitiveStyleBuilder::new()
            .fill_color(BinaryColor::Off)
            .stroke_color(BinaryColor::On)
            .stroke_width(1)
            .build();
        let _ = RoundedRectangle::new(
            Rectangle::new(
                Point::new(x, top),
                Size::new(METRICS.sheet_tab_width, height + 1),
            ),
            corners,
        )
        .into_styled(style)
        .draw(fb);
        if let Some(label) = label {
            text::draw_centered(
                &text::small_font(),
                label,
                x + METRICS.sheet_tab_width as i32 / 2,
                top + METRICS.sheet_height as i32 / 2 - 4,
                BinaryColor::On,
                fb,
            );
        }
    }
}
