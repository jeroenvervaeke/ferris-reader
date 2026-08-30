mod js;
mod recovery;
mod release;
mod resync;
mod retry;
mod serial;
mod ui;

use js_sys::Promise;
use wasm_bindgen::{closure::Closure, prelude::*, JsCast};
use wasm_bindgen_futures::{spawn_local, JsFuture};

use self::{
    js::js_message,
    release::Release,
    resync::inspect_with_boot_resync,
    retry::{
        complete_after_boot, complete_legacy_after_install, continue_after_install,
        handle_confirmation,
    },
    serial::{browser_support, request_port, BrowserSerial},
    ui::Ui,
};
use crate::{FlashResult, RecoveryAction, RomSession};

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
                Ok(completed) if completed => ui.complete(),
                Ok(_) => ui.cancelled(),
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
    ui.downloading(&release.version);
    let image = release.download().await?;
    let mut serial = BrowserSerial::open(port).await?;

    ui.checking();
    if let Err(error) = serial.enter_recovery().await {
        return Err(close_only(serial, error).await);
    }

    let (mut session, action) = inspect_with_boot_resync(RomSession::new(serial)).await?;
    if let Err(error) = release.verify_image(&image, &action) {
        return Err(close_only(session.into_channel(), error).await);
    }

    match action {
        RecoveryAction::Install(plan) => {
            match session.booted_image_matches(&plan, &image).await {
                Ok(true) => {
                    if plan.legacy {
                        session.into_channel().close().await;
                        return Ok(true);
                    }
                    return complete_after_boot(&ui, session.into_channel(), &release).await;
                }
                Ok(false) => {}
                Err(error) => return Err(close_only(session.into_channel(), error).await),
            }
            ui.installing(image.len());
            let progress_ui = ui.clone();
            if let Err(error) = session
                .install(&plan, &image, move |progress| {
                    progress_ui.progress(progress)
                })
                .await
            {
                return Err(close_only(session.into_channel(), error).await);
            }
            if plan.legacy {
                complete_legacy_after_install(session.into_channel()).await?;
                return Ok(true);
            }
            continue_after_install(&ui, session.into_channel(), &release, &image).await
        }
        RecoveryAction::Confirm(plan) => {
            handle_confirmation(&ui, session, plan, &release, &image).await
        }
    }
}

async fn close_only(mut serial: BrowserSerial, error: String) -> String {
    serial.close().await;
    error
}
