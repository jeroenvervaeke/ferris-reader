use super::{close_only, serial::BrowserSerial};
use crate::{FlashResult, RecoveryAction, RetryInspection, RomSession};

const RESYNC_ATTEMPTS: u8 = 3;

pub(super) async fn inspect_with_boot_resync(
    mut session: RomSession<BrowserSerial>,
) -> FlashResult<(RomSession<BrowserSerial>, RecoveryAction)> {
    match session.inspect_for_resume().await {
        Ok(RetryInspection::Action(action)) => return Ok((session, action)),
        Ok(RetryInspection::StableBootMismatch) => {}
        Err(error) => return Err(close_only(session.into_channel(), error).await),
    }

    let mut serial = session.into_channel();
    let port = serial.port_clone();
    for attempt in 0..RESYNC_ATTEMPTS {
        let reset = serial.restart().await;
        serial.close().await;
        reset?;

        let mut connected = BrowserSerial::reopen(port.clone()).await?;
        connected.settle_normal_boot().await;
        if let Err(error) = connected.enter_recovery().await {
            return Err(close_only(connected, error).await);
        }

        let mut refreshed = RomSession::new(connected);
        match refreshed.inspect_for_resume().await {
            Ok(RetryInspection::Action(action)) => return Ok((refreshed, action)),
            Ok(RetryInspection::StableBootMismatch) if attempt + 1 < RESYNC_ATTEMPTS => {
                serial = refreshed.into_channel();
            }
            Ok(RetryInspection::StableBootMismatch) => {
                return Err(close_only(
                    refreshed.into_channel(),
                    format!(
                        "The reader still reported a stale boot slot after {RESYNC_ATTEMPTS} safe restart attempts. Disconnect and reconnect the USB cable, refresh this page, then try again. No firmware was written."
                    ),
                )
                .await);
            }
            Err(error) => return Err(close_only(refreshed.into_channel(), error).await),
        }
    }
    unreachable!()
}
