//! The async shell around [`App`]: event channel + main loop.
//!
//! This lives in the firmware crate (not ferris-core) on purpose: the queue
//! depth, mutex flavor, and loop policy are firmware wiring decisions, and
//! keeping them here keeps ferris-core to its charter — no executors, no
//! channels, no time. Producer tasks (input, tickers) feed the channel via
//! `try_send`; [`run_app`] consumes it.

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use esp_println::println;
use ferris_core::activity::Event;
use ferris_core::{App, FrameBuffer};
use ferris_hal::{EinkPanel, Storage};

/// Depth of the input event queue. Button events are tiny; 16 is generous
/// for a human mashing buttons while a refresh is in flight.
pub const EVENT_QUEUE_DEPTH: usize = 16;

/// The input event channel type shared between the input driver (producer)
/// and [`run_app`] (consumer).
pub type EventChannel = Channel<CriticalSectionRawMutex, Event, EVENT_QUEUE_DEPTH>;

/// Main application loop: receive events, update state, repaint, persist.
///
/// Runs until the panel reports a transport error — the shell decides what
/// recovery means (currently: log + panic with backtrace during bring-up).
/// The panel's busy waits are awaited here, so producer tasks keep running
/// during refreshes.
///
/// Settings persistence happens here because it is shell wiring: the core
/// flags a change (`take_dirty_settings`), the shell owns the storage.
/// Saved after the repaint so the screen responds before the ~ms-scale SD
/// write; writes only happen on an actual value change, and a failed save
/// (no card) is logged — the in-memory settings keep working.
pub async fn run_app<P: EinkPanel, S: Storage>(
    mut app: App,
    events: &'static EventChannel,
    fb: &mut FrameBuffer,
    panel: &mut P,
    storage: &mut S,
) -> Result<core::convert::Infallible, P::Error> {
    // Initial boot splash paint.
    app.render_if_needed(fb, panel, storage).await?;
    loop {
        let event = events.receive().await;
        app.handle_event(event, storage);
        app.render_if_needed(fb, panel, storage).await?;
        if let Some(settings) = app.take_dirty_settings() {
            match settings.save_to(storage) {
                Ok(()) => println!("[SETTINGS] saved"),
                Err(e) => println!("[SETTINGS] save failed: {e:?}"),
            }
        }
    }
}
