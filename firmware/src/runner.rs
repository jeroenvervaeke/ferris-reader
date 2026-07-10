//! The async shell around [`App`]: event channel + main loop.
//!
//! This lives in the firmware crate (not ferris-core) on purpose: the queue
//! depth, mutex flavor, and loop policy are firmware wiring decisions, and
//! keeping them here keeps ferris-core to its charter — no executors, no
//! channels, no time. Producer tasks (input, tickers) feed the channel via
//! `try_send`; [`run_app`] consumes it.

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use ferris_core::activity::Event;
use ferris_core::{App, FrameBuffer};
use ferris_hal::EinkPanel;

/// Depth of the input event queue. Button events are tiny; 16 is generous
/// for a human mashing buttons while a refresh is in flight.
pub const EVENT_QUEUE_DEPTH: usize = 16;

/// The input event channel type shared between the input driver (producer)
/// and [`run_app`] (consumer).
pub type EventChannel = Channel<CriticalSectionRawMutex, Event, EVENT_QUEUE_DEPTH>;

/// Main application loop: receive events, update state, repaint.
///
/// Runs until the panel reports a transport error — the shell decides what
/// recovery means (currently: log + panic with backtrace during bring-up).
/// The panel's busy waits are awaited here, so producer tasks keep running
/// during refreshes.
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
