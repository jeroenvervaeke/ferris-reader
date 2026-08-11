//! The widget vocabulary: the shared building blocks every screen composes —
//! screen frame, header, list row, notes/footers, and the button-sheet. Every
//! dimension comes from [`METRICS`](crate::ui::METRICS); look and geometry
//! follow the app's UI theme.
//!
//! These build [`Widget`](crate::layout::Widget)s (a screen is a tree of them,
//! laid out by [`crate::layout`]) rather than drawing — so a screen stays
//! testable data. The exceptions are the chrome widgets ([`sheet`],
//! [`power_off_screen`], [`battery_indicator`], [`clock_indicator`]): they are
//! app-level chrome at absolute screen positions (not flow content), so they
//! append [`Element`](crate::render::Element)s directly, and the app composes
//! them over the laid-out body.

mod banner;
mod battery;
mod bottom_sheet;
mod clock;
mod frame;
mod list_row;
mod logo;
mod quote;
mod scrollbar;
mod sheet;
mod side_buttons;
mod sleep_badge;
mod text;

pub use banner::progress_banner;
pub use battery::battery_indicator;
pub use bottom_sheet::{bottom_sheet, bottom_sheet_content_top};
pub use clock::clock_indicator;
pub use frame::{centered_screen, screen};
pub use list_row::{library_row, list_row, list_row_inset, recent_book_row};
pub use logo::{home_logo, power_off_screen};
pub use quote::quote_line;
pub use scrollbar::scrollbar;
pub use sheet::sheet;
pub use side_buttons::{side_button_center_y, side_buttons};
pub use sleep_badge::lock_badge;
pub(crate) use text::fit_prefix;
pub use text::{colored, note, path_footer, text, title_value};

#[cfg(test)]
mod test_util;
