use super::{release::Release, serial::BrowserSerial, ui::Ui};
use crate::{
    layout::{OTA_NEW, OTA_PENDING_VERIFY},
    ConfirmationPlan, FlashResult, RecoveryAction, RomSession,
};

const ROLLBACK_ATTEMPTS: u8 = 3;

pub(super) async fn handle_confirmation(
    ui: &Ui,
    session: RomSession<BrowserSerial>,
    plan: ConfirmationPlan,
    release: &Release,
    image: &[u8],
) -> FlashResult<bool> {
    match plan.state {
        OTA_NEW => verify_new_then_continue(ui, session, plan, release, image).await,
        OTA_PENDING_VERIFY => rollback_and_reinstall(ui, session, plan, release, image).await,
        _ => Err(cleanup_unconfirmed(
            session.into_channel(),
            "The reader has an unsupported unconfirmed OTA state.".into(),
        )
        .await),
    }
}

async fn verify_new_then_continue(
    ui: &Ui,
    mut session: RomSession<BrowserSerial>,
    plan: ConfirmationPlan,
    release: &Release,
    image: &[u8],
) -> FlashResult<bool> {
    match session.candidate_image_matches(&plan, image).await {
        Ok(true) => continue_after_install(ui, session.into_channel(), release, image).await,
        Ok(false) => Err(cleanup_unconfirmed(
            session.into_channel(),
            "The NEW firmware on the reader does not match the verified download; no restart was attempted."
                .into(),
        )
        .await),
        Err(error) => Err(cleanup_unconfirmed(session.into_channel(), error).await),
    }
}

pub(super) async fn continue_after_install(
    ui: &Ui,
    serial: BrowserSerial,
    release: &Release,
    image: &[u8],
) -> FlashResult<bool> {
    ui.boot_verifying();
    let mut serial = restart_and_verify(serial, release)
        .await
        .map_err(unconfirmed)?;
    ui.confirming();
    if let Err(error) = serial.enter_recovery().await {
        return Err(cleanup_unconfirmed(serial, error).await);
    }

    let mut session = RomSession::new(serial);
    let action = match session.inspect_for_retry().await {
        Ok(action) => action,
        Err(error) => {
            return Err(cleanup_unconfirmed(session.into_channel(), error).await);
        }
    };
    if let Err(error) = release.verify_image(image, &action) {
        return Err(cleanup_unconfirmed(session.into_channel(), error).await);
    }
    let RecoveryAction::Confirm(plan) = action else {
        return Err(cleanup_unconfirmed(
            session.into_channel(),
            "The verified boot did not retain an OTA confirmation record.".into(),
        )
        .await);
    };
    confirm_then_complete(ui, session, plan, release, image).await
}

pub(super) async fn complete_after_boot(
    ui: &Ui,
    serial: BrowserSerial,
    release: &Release,
) -> FlashResult<bool> {
    ui.boot_verifying();
    let mut serial = restart_and_verify(serial, release).await?;
    serial.close().await;
    Ok(true)
}

pub(super) async fn complete_legacy_after_install(mut serial: BrowserSerial) -> FlashResult<()> {
    let result = serial.restart().await;
    serial.close().await;
    result
}

async fn rollback_and_reinstall(
    ui: &Ui,
    session: RomSession<BrowserSerial>,
    pending: ConfirmationPlan,
    release: &Release,
    image: &[u8],
) -> FlashResult<bool> {
    ui.boot_verifying();
    let candidate = pending.destination;
    let mut serial = Some(session.into_channel());
    let port = serial.as_ref().unwrap().port_clone();
    let mut last_error = "The rollback state was not yet visible.".to_owned();

    for _ in 0..ROLLBACK_ATTEMPTS {
        let mut connected = match serial.take() {
            Some(connected) => connected,
            None => match BrowserSerial::reopen(port.clone()).await {
                Ok(connected) => connected,
                Err(error) => {
                    last_error = error;
                    continue;
                }
            },
        };
        let reset = connected.restart().await;
        connected.close().await;
        if let Err(error) = reset {
            last_error = error;
            continue;
        }
        let mut connected = match BrowserSerial::reopen(port.clone()).await {
            Ok(connected) => connected,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        // ESP-IDF writes PENDING -> ABORTED before selecting and validating the old app.
        connected.settle_normal_boot().await;
        if let Err(error) = connected.enter_recovery().await {
            last_error = error;
            serial = Some(connected);
            continue;
        }

        let mut attempt = RomSession::new(connected);
        let action = match attempt.inspect_for_retry().await {
            Ok(action) => action,
            Err(error) => {
                last_error = error;
                serial = Some(attempt.into_channel());
                continue;
            }
        };
        let Some(plan) = action.rollback_install_for(candidate).cloned() else {
            last_error = "The rollback firmware has not published the expected boot slot.".into();
            serial = Some(attempt.into_channel());
            continue;
        };
        if let Err(error) = release.verify_image(image, &action) {
            return Err(cleanup_unconfirmed(attempt.into_channel(), error).await);
        }
        ui.installing(image.len());
        let progress_ui = ui.clone();
        if let Err(error) = attempt
            .install(&plan, image, move |progress| progress_ui.progress(progress))
            .await
        {
            return Err(cleanup_unconfirmed(attempt.into_channel(), error).await);
        }
        return continue_after_install(ui, attempt.into_channel(), release, image).await;
    }

    let error = format!(
        "Could not prove rollback after {ROLLBACK_ATTEMPTS} safe attempts: {last_error} Disconnect and reconnect the USB cable, refresh this page, then try again. No firmware was written."
    );
    match serial {
        Some(serial) => Err(cleanup_unconfirmed(serial, error).await),
        None => Err(unconfirmed(error)),
    }
}

async fn confirm_then_complete(
    ui: &Ui,
    mut session: RomSession<BrowserSerial>,
    plan: ConfirmationPlan,
    release: &Release,
    image: &[u8],
) -> FlashResult<bool> {
    ui.confirming();
    if let Err(error) = session.confirm(&plan, image).await {
        return Err(cleanup_unconfirmed(session.into_channel(), error).await);
    }
    complete_after_boot(ui, session.into_channel(), release)
        .await
        .map_err(|error| {
            format!("Firmware was confirmed, but final boot verification failed: {error}")
        })
}

async fn restart_and_verify(
    serial: BrowserSerial,
    release: &Release,
) -> FlashResult<BrowserSerial> {
    let (mut serial, identity) = restart_and_query(serial).await?;
    if let Err(error) = release.require_runtime(&identity) {
        serial.close().await;
        return Err(error);
    }
    Ok(serial)
}

async fn restart_and_query(
    serial: BrowserSerial,
) -> FlashResult<(BrowserSerial, crate::identity::FirmwareIdentity)> {
    let mut serial = restart_and_reopen(serial).await?;
    match serial.query_identity().await {
        Ok(identity) => Ok((serial, identity)),
        Err(error) => {
            serial.close().await;
            Err(error)
        }
    }
}

/// Reopening the port is itself the restart: the browser asserts DTR and RTS
/// on `open`, and dropping them back to idle resets the reader into a normal
/// boot. Pulsing `restart()` as well would spend a second reset, and a
/// candidate only survives one — the bootloader promotes NEW to PENDING_VERIFY
/// on the boot it launches, then aborts it and rolls back on the next one,
/// destroying the very state this is about to confirm.
async fn restart_and_reopen(mut serial: BrowserSerial) -> FlashResult<BrowserSerial> {
    let port = serial.port_clone();
    serial.close().await;
    BrowserSerial::reopen(port).await
}

async fn cleanup_unconfirmed(serial: BrowserSerial, error: String) -> String {
    let mut serial = serial;
    serial.close().await;
    unconfirmed(error)
}

fn unconfirmed(error: String) -> String {
    format!("Firmware is not confirmed, so installation is not complete: {error}")
}
