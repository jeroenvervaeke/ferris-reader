use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;

use super::js::{
    await_call, call, js_message, now_ms, number_field, promise_call, window, with_timeout,
};
use crate::{
    identity::{self, FirmwareIdentity, IDENTITY_BUDGET_MS},
    FlashResult, SerialChannel, READ_TIMEOUT,
};

const USB_VENDOR: u16 = 0x303a;
const USB_PRODUCT: u16 = 0x1001;

pub(super) struct BrowserSerial {
    pub(super) port: JsValue,
    pub(super) reader: JsValue,
    pub(super) writer: JsValue,
    pub(super) pending_read: Option<Promise>,
}

impl BrowserSerial {
    /// Open for a fresh session and idle the reset signals, so the reader is
    /// running and `enter_recovery` starts from the state esptool assumes.
    pub(super) async fn open(port: JsValue) -> FlashResult<Self> {
        Self::open_with(port, true).await
    }

    /// Open without touching DTR or RTS, so a reader already sitting in ROM
    /// download mode stays there. Idling the pair would reset it straight back
    /// into a normal boot and the ROM loader would stop answering.
    pub(super) async fn open_preserving_signals(port: JsValue) -> FlashResult<Self> {
        Self::open_with(port, false).await
    }

    async fn open_with(port: JsValue, idle_signals: bool) -> FlashResult<Self> {
        let info = call(&port, "getInfo", &[])?;
        let vendor = number_field(&info, "usbVendorId")?;
        let product = number_field(&info, "usbProductId")?;
        if vendor != f64::from(USB_VENDOR) || product != f64::from(USB_PRODUCT) {
            return Err("Unsupported USB device. Select an Xteink X3 or X4.".into());
        }

        let options = Object::new();
        Reflect::set(&options, &"baudRate".into(), &115_200.into()).map_err(js_message)?;
        await_call(&port, "open", &[options.into()]).await?;
        let endpoints = (|| {
            Ok((
                Reflect::get(&port, &"readable".into()).map_err(js_message)?,
                Reflect::get(&port, &"writable".into()).map_err(js_message)?,
            ))
        })();
        let (readable, writable): (JsValue, JsValue) = match endpoints {
            Ok(endpoints) => endpoints,
            Err(error) => {
                let _ = await_call(&port, "close", &[]).await;
                return Err(error);
            }
        };
        let reader = match call(&readable, "getReader", &[]) {
            Ok(reader) => reader,
            Err(error) => {
                let _ = await_call(&port, "close", &[]).await;
                return Err(error);
            }
        };
        let writer = match call(&writable, "getWriter", &[]) {
            Ok(writer) => writer,
            Err(error) => {
                let _ = call(&reader, "releaseLock", &[]);
                let _ = await_call(&port, "close", &[]).await;
                return Err(error);
            }
        };
        let mut serial = Self {
            port,
            reader,
            writer,
            pending_read: None,
        };
        // Chromium leaves DTR and RTS asserted after `open()`, but
        // `enter_recovery` replays esptool's sequence, which assumes both are
        // already idle. Without this its first step is itself a signal change,
        // so the reader resets twice: once into a normal boot and only then
        // into download mode. That stray boot runs the rollback bootloader,
        // which aborts an installed-but-unconfirmed candidate before the
        // flasher can confirm it.
        if idle_signals {
            if let Err(error) = serial.signals(false, false).await {
                serial.close().await;
                return Err(error);
            }
        }
        Ok(serial)
    }

    pub(super) fn port_clone(&self) -> JsValue {
        self.port.clone()
    }

    pub(super) async fn query_identity(&mut self) -> FlashResult<FirmwareIdentity> {
        identity::query_identity(self, now_ms, IDENTITY_BUDGET_MS).await
    }

    pub(super) async fn close(&mut self) {
        let _ = await_call(&self.reader, "cancel", &[]).await;
        let _ = call(&self.reader, "releaseLock", &[]);
        let _ = call(&self.writer, "releaseLock", &[]);
        let _ = await_call(&self.port, "close", &[]).await;
    }
}

impl SerialChannel for BrowserSerial {
    async fn write(&mut self, bytes: &[u8]) -> FlashResult<()> {
        let chunk = Uint8Array::from(bytes);
        await_call(&self.writer, "write", &[chunk.into()])
            .await
            .map(|_| ())
    }

    async fn read(&mut self, timeout_ms: u32) -> FlashResult<Vec<u8>> {
        let read = match &self.pending_read {
            Some(read) => read.clone(),
            None => {
                let read = promise_call(&self.reader, "read", &[])?;
                self.pending_read = Some(read.clone());
                read
            }
        };
        let result = match with_timeout(read, timeout_ms).await {
            Ok(None) => return Err(READ_TIMEOUT.into()),
            Ok(Some(result)) => {
                self.pending_read = None;
                result
            }
            Err(error) => {
                self.pending_read = None;
                return Err(error);
            }
        };
        if Reflect::get(&result, &"done".into())
            .map_err(js_message)?
            .as_bool()
            .unwrap_or(false)
        {
            return Ok(Vec::new());
        }
        let value = Reflect::get(&result, &"value".into()).map_err(js_message)?;
        Ok(Uint8Array::new(&value).to_vec())
    }
}

pub(super) fn browser_support() -> FlashResult<()> {
    if !window().is_secure_context() {
        return Err("Open this installer over HTTPS (or localhost) to use USB safely.".into());
    }
    let navigator: JsValue = window().navigator().into();
    if !Reflect::has(&navigator, &"serial".into()).map_err(js_message)? {
        return Err("Web Serial is unavailable. Use Chrome or Edge on a desktop computer.".into());
    }
    Ok(())
}

/// Ports this origin already has permission for. Recovery entry can
/// re-enumerate the reader, and the handle the picker handed us stays bound to
/// the instance that went away - it can never be reopened. The live instance
/// shows up here instead, and needs no new user gesture because the permission
/// is already granted.
pub(super) async fn granted_ports() -> Vec<JsValue> {
    let Ok(navigator) = Ok::<JsValue, ()>(window().navigator().into()) else {
        return Vec::new();
    };
    let Ok(serial) = Reflect::get(&navigator, &"serial".into()) else {
        return Vec::new();
    };
    let Ok(promise) = promise_call(&serial, "getPorts", &[]) else {
        return Vec::new();
    };
    match JsFuture::from(promise).await {
        Ok(ports) => Array::from(&ports).iter().collect(),
        Err(_) => Vec::new(),
    }
}

pub(super) fn request_port() -> FlashResult<Promise> {
    let navigator: JsValue = window().navigator().into();
    let serial = Reflect::get(&navigator, &"serial".into()).map_err(js_message)?;
    let filter = Object::new();
    Reflect::set(&filter, &"usbVendorId".into(), &USB_VENDOR.into()).map_err(js_message)?;
    Reflect::set(&filter, &"usbProductId".into(), &USB_PRODUCT.into()).map_err(js_message)?;
    let filters = Array::new();
    filters.push(&filter);
    let options = Object::new();
    Reflect::set(&options, &"filters".into(), &filters).map_err(js_message)?;
    promise_call(&serial, "requestPort", &[options.into()])
}
