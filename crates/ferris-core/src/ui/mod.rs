//! The UI theme: one metric set and one widget vocabulary for every
//! screen, so spacing and typography cannot drift between activities —
//! the single-source-of-truth half of CrossPoint's `UITheme` (metrics from
//! its Lyra theme). Swappable theme *implementations* are deliberately
//! absent until a second theme exists.
//!
//! - [`METRICS`] — every shared dimension.
//! - [`widgets`] — header, list row, footer hint, button-sheet.
//!
//! Font roles and text drawing live in [`crate::typography`] (the measurement
//! vocabulary) and [`crate::render`] (the painter), not here.
//!
//! Rule: activities never hardcode a dimension that appears here, and new
//! shared dimensions land here, not inline.

pub mod widgets;

/// Every shared layout dimension, in logical (portrait) pixels.
pub struct Metrics {
    /// Side margin for headers, list content, and rules.
    pub margin: i32,
    /// Top margin above a screen's content, so titles clear the panel edge.
    pub content_top: u32,
    /// Thickness of the rule under the header title.
    pub header_rule_weight: u32,
    /// Where the first list row sits under the header — used to size how many
    /// rows a browsing screen shows per page.
    pub list_top: i32,
    /// Row pitch (CrossPoint Lyra `listRowHeight`).
    pub row_height: i32,
    /// Corner radius for row highlights and sheet tabs (Lyra).
    pub corner_radius: u32,
    /// Full button-sheet tab height (Lyra `buttonHintsHeight`); the app reserves
    /// this bottom strip so screens never overlap it.
    pub sheet_height: u32,
    /// Stub tab height for unlabeled sheet positions.
    pub sheet_stub_height: u32,
    /// Sheet tab width.
    pub sheet_tab_width: u32,
    /// Top edge of the side-button tabs (the `-`/`+` step buttons on the screen
    /// edges). Tuned on hardware to line up with the physical side buttons.
    pub side_button_top: u32,
    /// Vertical length of a side-button tab.
    pub side_button_len: u32,
    /// How far a side-button tab protrudes from the screen edge.
    pub side_button_depth: u32,
}

pub const METRICS: Metrics = Metrics {
    margin: 24,
    content_top: 28,
    header_rule_weight: 3,
    list_top: 110,
    row_height: 40,
    corner_radius: 6,
    sheet_height: 40,
    sheet_stub_height: 15,
    sheet_tab_width: 80,
    side_button_top: 112,
    side_button_len: 152,
    side_button_depth: 44,
};
