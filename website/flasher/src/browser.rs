use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use wasm_bindgen::{closure::Closure, prelude::*, JsCast};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{Document, HtmlButtonElement, HtmlElement, HtmlProgressElement, Response, Window};

use crate::{FlashResult, Progress, RomSession, SerialChannel};

const USB_VENDOR: u16 = 0x303a;
const USB_PRODUCT: u16 = 0x1001;
const RELEASE_IMAGE: &str = "ferris-reader-x3.bin";

#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    let ui = Ui::new().map_err(|error| JsValue::from_str(&error))?;
    if let Err(reason) = browser_support() {
        ui.unsupported(&reason);
        return Ok(());
    }
    ui.ready();

    let button = ui.button.clone();
    let click = Closure::<dyn FnMut()>::new(move || {
        let ui = ui.clone();
        if ui.button.disabled() {
            return;
        }
        ui.begin();
        let selection = match request_port() {
            Ok(selection) => selection,
            Err(error) => {
                ui.fail(&error);
                return;
            }
        };
        spawn_local(async move {
            match install(ui.clone(), selection).await {
                Ok(()) => ui.complete(),
                Err(error) => ui.fail(&error),
            }
        });
    });
    button.set_onclick(Some(click.as_ref().unchecked_ref()));
    click.forget();
    Ok(())
}

async fn install(ui: Ui, selection: Promise) -> FlashResult<()> {
    let port = JsFuture::from(selection).await.map_err(|error| {
        let error = js_message(error);
        if error.contains("NotFoundError") {
            "No reader was selected. Check the USB-C data cable, then try again.".into()
        } else {
            error
        }
    })?;
    ui.loading_release();
    let release = Release::fetch().await?;
    let mut serial = BrowserSerial::open(port).await?;
    if let Err(error) = serial.enter_recovery().await {
        serial.restart().await;
        serial.close().await;
        return Err(error);
    }

    ui.checking();
    let mut session = RomSession::new(serial);
    let plan = match session.inspect().await {
        Ok(plan) => plan,
        Err(error) => {
            let mut serial = session.into_channel();
            serial.restart().await;
            serial.close().await;
            return Err(error);
        }
    };

    ui.downloading(&release.version);
    let image = match release.download().await {
        Ok(image) => image,
        Err(error) => {
            let mut serial = session.into_channel();
            serial.restart().await;
            serial.close().await;
            return Err(error);
        }
    };
    let question = format!(
        "Install Ferris Reader {} to {}?\n\nThe current firmware stays in the other slot for recovery. Keep the USB cable connected until verification finishes.",
        release.version,
        plan.slot_name()
    );
    let confirmed = match window().confirm_with_message(&question) {
        Ok(confirmed) => confirmed,
        Err(error) => {
            let mut serial = session.into_channel();
            serial.restart().await;
            serial.close().await;
            return Err(js_message(error));
        }
    };
    if !confirmed {
        let mut serial = session.into_channel();
        serial.restart().await;
        serial.close().await;
        return Err("Installation cancelled before any firmware was written.".into());
    }

    ui.installing(image.len());
    let progress_ui = ui.clone();
    let result = session
        .install(&plan, &image, move |progress| {
            progress_ui.progress(progress)
        })
        .await;
    let mut serial = session.into_channel();
    serial.restart().await;
    serial.close().await;
    result
}

#[derive(Clone)]
struct Ui {
    document: Document,
    button: HtmlButtonElement,
}

impl Ui {
    fn new() -> FlashResult<Self> {
        let document = window()
            .document()
            .ok_or_else(|| "The installer page is unavailable.".to_owned())?;
        let button = document
            .get_element_by_id("flash-action")
            .ok_or_else(|| "The install button is missing.".to_owned())?
            .dyn_into::<HtmlButtonElement>()
            .map_err(|_| "The install button is invalid.".to_owned())?;
        Ok(Self { document, button })
    }

    fn ready(&self) {
        self.button.set_disabled(false);
        self.button.set_text_content(Some("Connect X3 / X4  →"));
        self.state("READY");
        self.step(1, "ready", "AVAILABLE", "Web Serial ready");
        self.message("Choose Connect when the reader is attached with a USB-C data cable.");
    }

    fn unsupported(&self, reason: &str) {
        self.button.set_disabled(true);
        self.button.set_text_content(Some("Browser unsupported"));
        self.state("UNAVAILABLE");
        self.step(1, "error", "BLOCKED", "Browser check failed");
        self.message(reason);
    }

    fn begin(&self) {
        self.button.set_disabled(true);
        self.button.set_text_content(Some("Select reader…"));
        let flasher = self.element("flasher");
        flasher.set_attribute("aria-busy", "true").ok();
        flasher.remove_attribute("data-state").ok();
        self.state("SELECT DEVICE");
        self.step(2, "active", "NEXT", "Waiting for device permission");
        self.step(3, "muted", "LOCKED", "No firmware writes yet");
        self.message("Select your X3 or X4 in the browser prompt.");
        self.hide_progress();
    }

    fn loading_release(&self) {
        self.button.set_text_content(Some("Checking release…"));
        self.state("PREPARING");
        self.step(2, "active", "SELECTED", "Device permission granted");
        self.message("Loading the released firmware manifest…");
    }

    fn checking(&self) {
        self.button.set_text_content(Some("Checking reader…"));
        self.state("READ-ONLY CHECK");
        self.step(
            2,
            "active",
            "CHECKING",
            "Reading chip security and recovery layout",
        );
        self.message("The installer is checking compatibility. Nothing is being written.");
    }

    fn downloading(&self, version: &str) {
        self.step(
            2,
            "done",
            "VERIFIED",
            "Unlocked ESP32-C3 with two recovery slots",
        );
        self.step(3, "active", "READY", "Awaiting explicit confirmation");
        self.state("DEVICE SAFE");
        self.button.set_text_content(Some("Verifying release…"));
        self.message(&format!(
            "Downloading and checking release {version} before confirmation…"
        ));
    }

    fn installing(&self, total: usize) {
        self.button.set_text_content(Some("Do not disconnect"));
        self.state("WRITING");
        self.step(3, "active", "0%", "Writing the inactive recovery slot");
        let progress = self.progress_element();
        progress.set_max(total as f64);
        progress.set_value(0.0);
        progress.remove_attribute("hidden").ok();
        self.message("Installing to the inactive slot. The current firmware remains untouched.");
    }

    fn progress(&self, progress: Progress) {
        match progress {
            Progress::Writing { written, total } => {
                let percent = written.saturating_mul(100) / total.max(1);
                self.progress_element().set_value(written as f64);
                self.step(
                    3,
                    "active",
                    &format!("{percent}%"),
                    "Writing the inactive recovery slot",
                );
                self.element("flash-progress-label")
                    .set_text_content(Some(&format!("{written} / {total} bytes")));
            }
            Progress::Verifying => {
                self.state("VERIFYING");
                self.step(
                    3,
                    "active",
                    "VERIFY",
                    "Comparing the on-device image checksum",
                );
                self.message("Write complete. Verifying every byte before changing the boot slot…");
            }
            Progress::Activating => {
                self.state("ACTIVATING");
                self.step(3, "active", "FINAL", "Selecting the verified recovery slot");
                self.message("Verification passed. Selecting the new firmware for the next boot…");
            }
        }
    }

    fn complete(&self) {
        self.button.set_disabled(false);
        self.button.set_text_content(Some("Install again  →"));
        let flasher = self.element("flasher");
        flasher.set_attribute("aria-busy", "false").ok();
        flasher.set_attribute("data-state", "complete").ok();
        self.state("COMPLETE");
        self.step(3, "done", "DONE", "Verified, selected, and restarted");
        self.message("Ferris Reader is installed. If startup fails, reconnect here to reinstall; the previous slot was preserved.");
    }

    fn fail(&self, error: &str) {
        self.button.set_disabled(false);
        self.button.set_text_content(Some("Try again  →"));
        let flasher = self.element("flasher");
        flasher.set_attribute("aria-busy", "false").ok();
        flasher.set_attribute("data-state", "error").ok();
        self.state("STOPPED SAFELY");
        self.step(3, "error", "STOPPED", "No unverified firmware was selected");
        self.message(error);
    }

    fn state(&self, text: &str) {
        self.element("flash-state").set_text_content(Some(text));
    }

    fn step(&self, number: u8, class_name: &str, status: &str, detail: &str) {
        let step = self.element(&format!("flash-step-{number}"));
        step.set_class_name(&format!("flash-step {class_name}"));
        self.element(&format!("flash-step-{number}-status"))
            .set_text_content(Some(status));
        self.element(&format!("flash-step-{number}-detail"))
            .set_text_content(Some(detail));
    }

    fn message(&self, text: &str) {
        self.element("flash-message").set_text_content(Some(text));
    }

    fn hide_progress(&self) {
        self.progress_element().set_attribute("hidden", "").ok();
        self.element("flash-progress-label").set_text_content(None);
    }

    fn progress_element(&self) -> HtmlProgressElement {
        self.element("flash-progress")
            .dyn_into::<HtmlProgressElement>()
            .expect("flash progress must be a progress element")
    }

    fn element(&self, id: &str) -> HtmlElement {
        self.document
            .get_element_by_id(id)
            .unwrap_or_else(|| panic!("missing #{id}"))
            .dyn_into::<HtmlElement>()
            .unwrap_or_else(|_| panic!("#{id} must be an HTML element"))
    }
}

struct Release {
    version: String,
    size: usize,
    sha256: String,
}

impl Release {
    async fn fetch() -> FlashResult<Self> {
        let response = fetch("/firmware/release.json").await?;
        let manifest = JsFuture::from(response.json().map_err(js_message)?)
            .await
            .map_err(js_message)?;
        let version = string_field(&manifest, "version")?;
        let file = string_field(&manifest, "file")?;
        let sha256 = string_field(&manifest, "sha256")?.to_ascii_lowercase();
        let size = Reflect::get(&manifest, &"size".into())
            .map_err(js_message)?
            .as_f64()
            .filter(|value| {
                value.is_finite()
                    && value.fract() == 0.0
                    && *value >= 24.0
                    && *value <= 0x64_0000 as f64
            })
            .ok_or_else(|| "The release manifest has an invalid image size.".to_owned())?
            as usize;
        if file != RELEASE_IMAGE
            || sha256.len() != 64
            || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("The release manifest is invalid.".into());
        }
        Ok(Self {
            version,
            size,
            sha256,
        })
    }

    async fn download(&self) -> FlashResult<Vec<u8>> {
        let response = fetch(&format!("/firmware/{RELEASE_IMAGE}")).await?;
        let buffer = JsFuture::from(response.array_buffer().map_err(js_message)?)
            .await
            .map_err(js_message)?;
        let bytes = Uint8Array::new(&buffer).to_vec();
        if bytes.len() != self.size {
            return Err("The downloaded firmware size does not match the release manifest.".into());
        }
        let digest = sha256(&bytes).await?;
        if digest != self.sha256 {
            return Err(
                "The downloaded firmware checksum does not match the release manifest.".into(),
            );
        }
        Ok(bytes)
    }
}

struct BrowserSerial {
    port: JsValue,
    reader: JsValue,
    writer: JsValue,
    pending_read: Option<Promise>,
}

impl BrowserSerial {
    async fn open(port: JsValue) -> FlashResult<Self> {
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

    async fn enter_recovery(&mut self) -> FlashResult<()> {
        self.signals(false, false).await?;
        pause(100).await;
        self.signals(true, false).await?;
        pause(100).await;
        self.signals(false, true).await?;
        pause(100).await;
        self.signals(false, false).await
    }

    async fn restart(&mut self) {
        pause(100).await;
        let _ = self.signals(false, false).await;
        pause(100).await;
        let _ = self.signals(false, true).await;
        pause(100).await;
        let _ = self.signals(false, false).await;
    }

    async fn signals(&mut self, dtr: bool, rts: bool) -> FlashResult<()> {
        let values = Object::new();
        Reflect::set(&values, &"dataTerminalReady".into(), &dtr.into()).map_err(js_message)?;
        Reflect::set(&values, &"requestToSend".into(), &rts.into()).map_err(js_message)?;
        await_call(&self.port, "setSignals", &[values.into()])
            .await
            .map(|_| ())
    }

    async fn close(&mut self) {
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
        let result = with_timeout(read, timeout_ms).await?;
        self.pending_read = None;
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

fn browser_support() -> FlashResult<()> {
    if !window().is_secure_context() {
        return Err("Open this installer over HTTPS (or localhost) to use USB safely.".into());
    }
    let navigator: JsValue = window().navigator().into();
    if !Reflect::has(&navigator, &"serial".into()).map_err(js_message)? {
        return Err("Web Serial is unavailable. Use Chrome or Edge on a desktop computer.".into());
    }
    Ok(())
}

fn request_port() -> FlashResult<Promise> {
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

async fn fetch(path: &str) -> FlashResult<Response> {
    let response = JsFuture::from(window().fetch_with_str(path))
        .await
        .map_err(js_message)?
        .dyn_into::<Response>()
        .map_err(|_| "The server returned an invalid response.".to_owned())?;
    if !response.ok() {
        return Err(format!(
            "The released firmware is unavailable (HTTP {}).",
            response.status()
        ));
    }
    Ok(response)
}

async fn sha256(bytes: &[u8]) -> FlashResult<String> {
    let window: JsValue = window().into();
    let crypto = Reflect::get(&window, &"crypto".into()).map_err(js_message)?;
    let subtle = Reflect::get(&crypto, &"subtle".into()).map_err(js_message)?;
    let data = Uint8Array::from(bytes);
    let digest = await_call(&subtle, "digest", &["SHA-256".into(), data.into()]).await?;
    Ok(Uint8Array::new(&digest)
        .to_vec()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn string_field(object: &JsValue, name: &str) -> FlashResult<String> {
    Reflect::get(object, &name.into())
        .map_err(js_message)?
        .as_string()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("The release manifest is missing {name}."))
}

fn number_field(object: &JsValue, name: &str) -> FlashResult<f64> {
    Reflect::get(object, &name.into())
        .map_err(js_message)?
        .as_f64()
        .ok_or_else(|| format!("The selected USB device did not report {name}."))
}

fn call(object: &JsValue, name: &str, arguments: &[JsValue]) -> FlashResult<JsValue> {
    let function = Reflect::get(object, &name.into())
        .map_err(js_message)?
        .dyn_into::<Function>()
        .map_err(|_| format!("The browser does not implement {name}()."))?;
    let args = Array::new();
    for argument in arguments {
        args.push(argument);
    }
    function.apply(object, &args).map_err(js_message)
}

fn promise_call(object: &JsValue, name: &str, arguments: &[JsValue]) -> FlashResult<Promise> {
    call(object, name, arguments)?
        .dyn_into::<Promise>()
        .map_err(|_| format!("The browser returned an invalid {name}() result."))
}

async fn await_call(object: &JsValue, name: &str, arguments: &[JsValue]) -> FlashResult<JsValue> {
    JsFuture::from(promise_call(object, name, arguments)?)
        .await
        .map_err(js_message)
}

async fn with_timeout(promise: Promise, timeout_ms: u32) -> FlashResult<JsValue> {
    let timeout = Promise::new(&mut |_, reject| {
        let _ = window()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&reject, timeout_ms as i32);
    });
    let choices = Array::new();
    choices.push(&promise);
    choices.push(&timeout);
    JsFuture::from(Promise::race(&choices))
        .await
        .map_err(|_| "The reader stopped responding over USB.".to_owned())
}

async fn pause(milliseconds: i32) {
    let delay = Promise::new(&mut |resolve, _| {
        let _ =
            window().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, milliseconds);
    });
    let _ = JsFuture::from(delay).await;
}

fn window() -> Window {
    web_sys::window().expect("browser window must exist")
}

fn js_message(value: JsValue) -> String {
    let name = Reflect::get(&value, &"name".into())
        .ok()
        .and_then(|value| value.as_string());
    let message = Reflect::get(&value, &"message".into())
        .ok()
        .and_then(|value| value.as_string())
        .or_else(|| value.as_string())
        .unwrap_or_else(|| "Unknown browser error".into());
    match name {
        Some(name) if !name.is_empty() => format!("{name}: {message}"),
        _ => message,
    }
}
