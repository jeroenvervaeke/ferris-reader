//! Boot splash. Shown while the shell initializes storage etc.; advances to
//! Home on the first tick (the shell decides how long that takes).

use core::fmt::Write;

use embedded_graphics::pixelcolor::BinaryColor;

use ferris_hal::Storage;

use crate::activity::{Activity, ActivityKind, Ctx, Event, Outcome};
use crate::framebuffer::FrameBuffer;
use crate::ui::text;
use crate::{FIRMWARE_NAME, FIRMWARE_VERSION};

#[derive(Default)]
pub struct BootActivity;

impl Activity for BootActivity {
    fn name(&self) -> &'static str {
        "boot"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event, _storage: &mut dyn Storage) -> Outcome {
        match event {
            // First tick or any key skips straight to Home.
            Event::Tick | Event::Input(_) => Outcome::Replace(ActivityKind::Home),
        }
    }

    fn render(&self, ctx: Ctx, fb: &mut FrameBuffer) {
        fb.clear_white();
        let (w, h) = fb.size();
        let center_x = (w / 2) as i32;
        let ink = BinaryColor::On;

        text::draw_centered(
            &text::title_font(),
            FIRMWARE_NAME,
            center_x,
            (h / 2) as i32 - 20,
            ink,
            fb,
        );

        let mut version = heapless::String::<32>::new();
        let _ = write!(version, "v{FIRMWARE_VERSION}");
        text::draw_centered(
            &text::body_font(),
            &version,
            center_x,
            (h / 2) as i32 + 24,
            ink,
            fb,
        );

        text::draw_centered(
            &text::small_font(),
            ctx.model.name(),
            center_x,
            h as i32 - 30,
            ink,
            fb,
        );
    }
}
