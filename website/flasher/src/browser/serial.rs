use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use wasm_bindgen::JsValue;

use super::js::{
    await_call, call, js_message, number_field, pause, promise_call, window, with_timeout,
};
use crate::{
    identity::{parse_status_identity, FirmwareIdentity},
    FlashResult, SerialChannel, DOWNLOAD_MODE_SIGNALS,
};

const USB_VENDOR: u16 = 0x303a;
const USB_PRODUCT: u16 = 0x1001;
const MAX_STATUS_BYTES: usize = 32 * 1024;
const READ_TIMEOUT: &str = "The reader stopped responding over USB.";

pub(super) struct BrowserSerial {
    port: JsValue,
    reader: JsValue,
    writer: JsValue,
    pending_read: Option<Promise>,
}

impl BrowserSerial {
    pub(super) async fn open(port: JsValue) -> FlashResult<Self> {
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
        Ok(Self {
            port,
            reader,
            writer,
            pending_read: None,
        })
    }

    pub(super) fn port_clone(&self) -> JsValue {
        self.port.clone()
    }

    pub(super) async fn reopen(port: JsValue) -> FlashResult<Self> {
        let mut last_error = "The reader did not reconnect after restarting.".to_owned();
        for _ in 0..20 {
            match Self::open(port.clone()).await {
                Ok(serial) => return Ok(serial),
                Err(error) => last_error = error,
            }
            pause(500).await;
        }
        Err(format!(
            "The reader did not reconnect after restarting: {last_error}"
        ))
    }

    pub(super) async fn query_identity(&mut self) -> FlashResult<FirmwareIdentity> {
        self.query_identity_with(40, 500).await
    }

    async fn query_identity_with(
        &mut self,
        attempts: u8,
        timeout_ms: u32,
    ) -> FlashResult<FirmwareIdentity> {
        let mut output = Vec::new();
        for attempt in 0..attempts {
            if attempt % 4 == 0 {
                self.write(b"status\n").await?;
            }
            match self.read(timeout_ms).await {
                Ok(bytes) if bytes.is_empty() => break,
                Ok(bytes) => {
                    if bytes.len() > MAX_STATUS_BYTES.saturating_sub(output.len()) {
                        return Err("The reader firmware produced too much status output.".into());
                    }
                    output.extend(bytes);
                    if let Some(identity) = parse_status_identity(&output)? {
                        return Ok(identity);
                    }
                }
                Err(error) if error == READ_TIMEOUT => continue,
                Err(error) => return Err(error),
            }
        }
        Err("The reader firmware did not report a valid identity before the timeout.".into())
    }

    pub(super) async fn enter_recovery(&mut self) -> FlashResult<()> {
        for (dtr, rts, delay_ms) in DOWNLOAD_MODE_SIGNALS {
            self.signals(dtr, rts).await?;
            if delay_ms > 0 {
                pause(delay_ms).await;
            }
        }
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

    async fn signals(&mut self, dtr: bool, rts: bool) -> FlashResult<()> {
        let values = Object::new();
        Reflect::set(&values, &"dataTerminalReady".into(), &dtr.into()).map_err(js_message)?;
        Reflect::set(&values, &"requestToSend".into(), &rts.into()).map_err(js_message)?;
        await_call(&self.port, "setSignals", &[values.into()])
            .await
            .map(|_| ())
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
