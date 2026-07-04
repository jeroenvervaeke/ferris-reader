//! The async shell around [`App`], shared by firmware and emulator.
//!
//! On the device this runs inside an Embassy executor task; input ISRs feed
//! the channel via `try_send`. On the host, the interactive emulator feeds
//! the same channel from its front-end. Headless tests skip this entirely
//! and drive `App` synchronously — determinism is the point.

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use ferris_hal::{EinkPanel, InputEvent};

use crate::activity::Event;
use crate::app::App;
use crate::framebuffer::FrameBuffer;

/// Depth of the input event queue. Button events are tiny; 16 is generous
/// for a human mashing buttons while a refresh is in flight.
pub const EVENT_QUEUE_DEPTH: usize = 16;

/// The input event channel type shared between the input driver (producer)
/// and [`run_app`] (consumer).
pub type EventChannel = Channel<CriticalSectionRawMutex, Event, EVENT_QUEUE_DEPTH>;

/// Convenience for input drivers: wrap a raw HAL input event.
pub fn input(event: InputEvent) -> Event {
    Event::Input(event)
}

/// Main application loop: receive events, update state, repaint.
///
/// Never returns; the caller decides task/stack placement (Embassy task on
/// device, plain thread or executor on host).
pub async fn run_app<P: EinkPanel>(
    mut app: App,
    events: &'static EventChannel,
    fb: &mut FrameBuffer,
    panel: &mut P,
) -> ! {
    // Initial boot splash paint.
    app.render_if_needed(fb, panel);
    loop {
        let event = events.receive().await;
        app.handle_event(event);
        app.render_if_needed(fb, panel);
    }
}
