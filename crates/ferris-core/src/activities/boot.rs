//! Boot splash. Shown while the shell initializes storage etc.; advances to
//! Home on the first tick (the shell decides how long that takes).

use alloc::borrow::Cow;
use alloc::vec;

use crate::activity::{Activity, ActivityKind, Ctx, Event, Outcome, RenderRequest};
use crate::layout::Widget;
use crate::render::RenderCtx;
use crate::typography::{Align, Font};
use crate::ui::widgets;
use crate::{FIRMWARE_NAME, FIRMWARE_VERSION};

#[derive(Default)]
pub struct BootActivity;

impl Activity for BootActivity {
    fn name(&self) -> &'static str {
        "boot"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            // First tick or any key skips straight to Home.
            Event::Tick | Event::Action(_) => Outcome::Replace(ActivityKind::Home),
            Event::PhysicalInput(_) => Outcome::Stay(RenderRequest::None),
            // The app intercepts battery and clock samples before any activity,
            // so these are unreachable in practice — but a background poll must
            // never dismiss the splash, so it stays put rather than falling
            // through to the wake-and-go-home arm above.
            Event::Battery(_)
            | Event::Clock(_)
            | Event::ClockWritten(_)
            | Event::InactivityTimeout => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        widgets::centered_screen(
            12,
            vec![
                widgets::text(Cow::Borrowed(FIRMWARE_NAME), Font::Title, Align::Center),
                widgets::text(
                    Cow::Owned(alloc::format!("v{FIRMWARE_VERSION}")),
                    Font::Body,
                    Align::Center,
                ),
                Widget::Spacer { height: 24 },
                widgets::text(Cow::Borrowed(ctx.model.name()), Font::Small, Align::Center),
            ],
        )
    }
}
