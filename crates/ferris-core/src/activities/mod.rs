//! Built-in activities. Grows toward the CrossPoint activity surface
//! (library browser, reader, settings, network flows) as the port proceeds.

mod about;
mod boot;
mod home;

use alloc::boxed::Box;

use crate::activity::{Activity, ActivityKind};

pub use about::AboutActivity;
pub use boot::BootActivity;
pub use home::HomeActivity;

/// Construct an activity by kind. The single place navigation targets are
/// wired up.
pub fn create(kind: ActivityKind) -> Box<dyn Activity> {
    match kind {
        ActivityKind::Boot => Box::new(BootActivity::new()),
        ActivityKind::Home => Box::new(HomeActivity::new()),
        ActivityKind::About => Box::new(AboutActivity::new()),
    }
}
