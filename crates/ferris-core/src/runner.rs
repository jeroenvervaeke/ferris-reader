//! The async shell around [`App`], shared by firmware and emulator.
//!
//! On the device this runs inside an Embassy executor task; the input task
//! feeds the channel via `try_send`. Headless tests skip this entirely and
//! drive `App` synchronously — determinism is the point.

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use ferris_hal::EinkPanel;

use crate::activity::Event;
use crate::app::App;
use crate::framebuffer::FrameBuffer;

/// Depth of the input event queue. Button events are tiny; 16 is generous
/// for a human mashing buttons while a refresh is in flight.
pub const EVENT_QUEUE_DEPTH: usize = 16;

/// The input event channel type shared between the input driver (producer)
/// and [`run_app`] (consumer).
pub type EventChannel = Channel<CriticalSectionRawMutex, Event, EVENT_QUEUE_DEPTH>;

/// Main application loop: receive events, update state, repaint.
///
/// Runs until the panel reports a transport error — the shell decides what
/// recovery means (log + reset on device). The panel's busy waits are
/// awaited here, so producer tasks keep running during refreshes.
pub async fn run_app<P: EinkPanel>(
    mut app: App,
    events: &'static EventChannel,
    fb: &mut FrameBuffer,
    panel: &mut P,
) -> Result<core::convert::Infallible, P::Error> {
    // Initial boot splash paint.
    app.render_if_needed(fb, panel).await?;
    loop {
        let event = events.receive().await;
        app.handle_event(event);
        app.render_if_needed(fb, panel).await?;
    }
}
