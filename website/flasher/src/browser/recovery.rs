use js_sys::{Object, Reflect};
use wasm_bindgen::JsValue;

use super::js::{await_call, js_message, pause};
use super::serial::{granted_ports, BrowserSerial};
use crate::{FlashResult, RomSession, SerialChannel, DOWNLOAD_MODE_SIGNALS, READ_TIMEOUT};

/// How many times a reopen waits for the reader to come back before giving up.
const REOPEN_ATTEMPTS: u8 = 20;

/// How many times the recovery sequence is repeated before giving up on it.
const RECOVERY_ATTEMPTS: u8 = 3;

/// Enter ROM download mode and prove the loader is answering before handing the
/// session over. Whether the reader stays in download mode across the reopen
/// depends on the DTR/RTS state the browser leaves behind at `open`, which the
/// page cannot choose; when it lands back in the application instead, nothing
/// downstream can parse its log output and every command times out. Repeating
/// the sequence is what recovers it. On failure the port is closed, so callers
/// only have to report the error.
pub(super) async fn enter_recovery_confirmed(
    serial: BrowserSerial,
) -> FlashResult<RomSession<BrowserSerial>> {
    let mut serial = serial;
    let mut last_error = "The reader did not enter USB recovery mode.".to_owned();
    for _ in 0..RECOVERY_ATTEMPTS {
        if let Err(error) = serial.enter_recovery().await {
            serial.close().await;
            return Err(error);
        }
        let mut session = RomSession::new(serial);
        match session.confirm_recovery().await {
            Ok(()) => return Ok(session),
            Err(error) => {
                last_error = error;
                serial = session.into_channel();
            }
        }
    }
    serial.close().await;
    Err(last_error)
}

/// Open `port`, falling back to the already-granted port list when that handle
/// is stale. `idle_signals` picks between a fresh session (the reader runs) and
/// preserving a reader that is already sitting in ROM download mode.
async fn open_live(port: &JsValue, idle_signals: bool) -> FlashResult<BrowserSerial> {
    let open = |candidate: JsValue| async move {
        if idle_signals {
            BrowserSerial::open(candidate).await
        } else {
            BrowserSerial::open_preserving_signals(candidate).await
        }
    };
    let first = match open(port.clone()).await {
        Ok(serial) => return Ok(serial),
        Err(error) => error,
    };
    for candidate in granted_ports().await {
        if let Ok(serial) = open(candidate).await {
            return Ok(serial);
        }
    }
    Err(first)
}

impl BrowserSerial {
    pub(super) async fn reopen(port: JsValue) -> FlashResult<Self> {
        let mut last_error = "The reader did not reconnect after restarting.".to_owned();
        for _ in 0..REOPEN_ATTEMPTS {
            match open_live(&port, true).await {
                Ok(serial) => return Ok(serial),
                Err(error) => last_error = error,
            }
            pause(500).await;
        }
        Err(format!(
            "The reader did not reconnect after restarting: {last_error}"
        ))
    }

    async fn reopen_preserving_signals(port: JsValue) -> FlashResult<Self> {
        let mut last_error = "The reader did not come back in USB recovery mode.".to_owned();
        for _ in 0..REOPEN_ATTEMPTS {
            // Settle first. Entering download mode can re-enumerate the USB
            // device, and a handle grabbed during the re-attach opens against
            // the instance that is going away: the open succeeds and every
            // read then fails as a lost device.
            pause(500).await;
            let mut serial = match open_live(&port, false).await {
                Ok(serial) => serial,
                Err(error) => {
                    last_error = error;
                    continue;
                }
            };
            // Prove the handle is live before handing it back. A ROM loader
            // waiting for its first command is silent, so a read that times
            // out is the healthy answer here; only a transport error means we
            // opened a stale instance and have to try again.
            match serial.read(50).await {
                Ok(_) => return Ok(serial),
                Err(error) if error == READ_TIMEOUT => return Ok(serial),
                Err(error) => {
                    last_error = error;
                    serial.close().await;
                }
            }
        }
        Err(format!(
            "The reader did not come back in USB recovery mode: {last_error}"
        ))
    }

    pub(super) async fn enter_recovery(&mut self) -> FlashResult<()> {
        for (dtr, rts, delay_ms) in DOWNLOAD_MODE_SIGNALS {
            self.signals(dtr, rts).await?;
            if delay_ms > 0 {
                pause(delay_ms).await;
            }
        }
        // Entering download mode swaps the app's USB-Serial-JTAG stack for the
        // ROM's. The kernel rides that re-attach out, but the browser reports
        // it as "The device has been lost" and never revives the handle, so
        // every following read fails and the install dies before writing a
        // byte. Reopening is the only way back. It must not touch DTR or RTS:
        // idling them resets the reader out of download mode, which is why
        // this uses the signal-preserving open.
        let port = self.port.clone();
        self.close().await;
        *self = Self::reopen_preserving_signals(port).await?;
        Ok(())
    }

    pub(super) async fn settle_normal_boot(&self) {
        pause(2_000).await;
    }

    pub(super) async fn restart(&mut self) -> FlashResult<()> {
        pause(100).await;
        self.signals(false, false).await?;
        pause(100).await;
        self.signals(false, true).await?;
        pause(100).await;
        self.signals(false, false).await
    }

    pub(super) async fn signals(&mut self, dtr: bool, rts: bool) -> FlashResult<()> {
        let values = Object::new();
        Reflect::set(&values, &"dataTerminalReady".into(), &dtr.into()).map_err(js_message)?;
        Reflect::set(&values, &"requestToSend".into(), &rts.into()).map_err(js_message)?;
        await_call(&self.port, "setSignals", &[values.into()])
            .await
            .map(|_| ())
    }
}
