mod js;
mod release;
mod serial;
mod ui;

use js_sys::Promise;
use wasm_bindgen::{closure::Closure, prelude::*, JsCast};
use wasm_bindgen_futures::{spawn_local, JsFuture};

use self::{
    js::js_message,
    release::Release,
    serial::{browser_support, request_port, BrowserSerial},
    ui::Ui,
};
use crate::{FlashResult, RomSession};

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
                Ok(true) => ui.complete(),
                Ok(false) => ui.cancelled(),
                Err(error) => ui.fail(&error),
            }
        });
    });
    button.set_onclick(Some(click.as_ref().unchecked_ref()));
    click.forget();
    Ok(())
}

async fn install(ui: Ui, selection: Promise) -> FlashResult<bool> {
    let port = match JsFuture::from(selection).await {
        Ok(port) => port,
        Err(error) => {
            let error = js_message(error);
            if error.contains("NotFoundError") {
                return Ok(false);
            }
            return Err(error);
        }
    };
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
    result?;
    Ok(true)
}
