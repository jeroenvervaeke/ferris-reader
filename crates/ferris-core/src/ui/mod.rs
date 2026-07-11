//! The UI theme: one metric set and one widget vocabulary for every
//! screen, so spacing and typography cannot drift between activities —
//! the single-source-of-truth half of CrossPoint's `UITheme` (metrics from
//! its Lyra theme). Swappable theme *implementations* are deliberately
//! absent until a second theme exists.
//!
//! - [`METRICS`] — every shared dimension.
//! - [`text`] — font roles (title/body/medium/small) + aligned drawing.
//! - [`widgets`] — header, list row, footer hint, button-sheet.
//!
//! Rule: activities never hardcode a dimension that appears here, and new
//! shared dimensions land here, not inline.

pub mod text;
pub mod widgets;

/// Every shared layout dimension, in logical (portrait) pixels.
pub struct Metrics {
    /// Side margin for headers, list content, and rules.
    pub margin: i32,
    /// Vertical center of the header title.
    pub header_title_y: i32,
    /// Top of the rule under the header title.
    pub header_rule_y: i32,
    /// Thickness of that rule.
    pub header_rule_weight: u32,
    /// First list row starts here, under the header.
    pub list_top: i32,
    /// Row pitch (CrossPoint Lyra `listRowHeight`).
    pub row_height: i32,
    /// Corner radius for row highlights and sheet tabs (Lyra).
    pub corner_radius: u32,
    /// Full button-sheet tab height (Lyra `buttonHintsHeight`); activities
    /// keep this bottom strip clear.
    pub sheet_height: u32,
    /// Stub tab height for unlabeled sheet positions.
    pub sheet_stub_height: u32,
    /// Sheet tab width.
    pub sheet_tab_width: u32,
    /// Vertical center of footer-hint text, measured up from the top of
    /// the sheet strip.
    pub footer_gap: i32,
}

pub const METRICS: Metrics = Metrics {
    margin: 24,
    header_title_y: 48,
    header_rule_y: 76,
    header_rule_weight: 3,
    list_top: 110,
    row_height: 40,
    corner_radius: 6,
    sheet_height: 40,
    sheet_stub_height: 15,
    sheet_tab_width: 80,
    footer_gap: 20,
};
