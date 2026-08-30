mod inspect;

use crate::{
    device::validate_image,
    layout::{
        confirmation_is_current, legacy_ota_record, ota_record, OTA_CRC_OFFSET, OTA_NEW, OTA_VALID,
        SECTOR_SIZE,
    },
    rom::SYNC,
    BootProof, ConfirmationPlan, FlashResult, InstallPlan, Progress, RomSession, SerialChannel,
};

impl<C: SerialChannel> RomSession<C> {
    pub fn new(channel: C) -> Self {
        Self {
            channel,
            incoming: Vec::new(),
        }
    }

    pub fn into_channel(self) -> C {
        self.channel
    }

    pub async fn install<F>(
        &mut self,
        plan: &InstallPlan,
        image: &[u8],
        mut progress: F,
    ) -> FlashResult<()>
    where
        F: FnMut(Progress),
    {
        validate_image(image, plan.destination, plan.chip_revision)?;
        // Only re-checkable when the reader actually published a boot record.
        // With a derived slot there is nothing to re-read, and the header check
        // in `derive_booted` is what stands behind the choice instead.
        if !plan.legacy && plan.boot_proof == BootProof::Retained {
            self.require_booted_region(plan.booted).await?;
        }
        self.disable_watchdog().await?;

        progress(Progress::Writing {
            written: 0,
            total: image.len(),
        });
        self.write_flash(plan.destination.offset, image, |written| {
            progress(Progress::Writing {
                written,
                total: image.len(),
            });
        })
        .await?;

        progress(Progress::Verifying);
        self.verify_flash(plan.destination.offset, image).await?;

        progress(Progress::Activating);
        let metadata = if plan.legacy {
            legacy_ota_record(plan.next_sequence)
        } else {
            ota_record(plan.next_sequence, OTA_NEW)
        };
        let address = plan.metadata_offset + u32::from(plan.metadata_sector) * SECTOR_SIZE as u32;
        self.commit_ota_record(address, metadata).await
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn confirm(
        &mut self,
        plan: &ConfirmationPlan,
        image: &[u8],
    ) -> FlashResult<()> {
        validate_image(image, plan.destination, plan.chip_revision)?;
        self.require_healthy_boot(plan.destination).await?;
        self.verify_flash(plan.destination.offset, image).await?;
        let records = self.read_ota_records(plan.metadata_offset).await?;
        if !confirmation_is_current(records, plan) {
            return Err("The reader OTA state changed before confirmation; retry safely.".into());
        }

        self.disable_watchdog().await?;
        let metadata = ota_record(plan.sequence, OTA_VALID);
        let address = plan.metadata_offset + u32::from(plan.metadata_sector) * SECTOR_SIZE as u32;
        self.require_healthy_boot(plan.destination).await?;
        self.commit_ota_record(address, metadata).await
    }

    async fn commit_ota_record(&mut self, address: u32, record: [u8; 32]) -> FlashResult<()> {
        let mut staged = record;
        staged[OTA_CRC_OFFSET..].fill(0xff);
        self.write_flash(address, &staged, |_| {}).await?;
        self.require_exact_bytes(address, &staged).await?;
        let crc = u32::from_le_bytes([
            record[OTA_CRC_OFFSET],
            record[OTA_CRC_OFFSET + 1],
            record[OTA_CRC_OFFSET + 2],
            record[OTA_CRC_OFFSET + 3],
        ]);
        self.program_flash_word(address + OTA_CRC_OFFSET as u32, crc)
            .await?;
        self.require_exact_bytes(address, &record).await
    }

    async fn require_exact_bytes(&mut self, address: u32, expected: &[u8]) -> FlashResult<()> {
        (self.read_flash(address, expected.len()).await?.as_slice() == expected)
            .then_some(())
            .ok_or_else(|| "OTA metadata read-back verification failed; retry safely.".into())
    }

    /// Prove the ROM loader is answering. `inspect` does this on the way past;
    /// callers that have to retry recovery entry need it as its own step.
    #[cfg_attr(not(any(test, target_arch = "wasm32")), allow(dead_code))]
    pub(crate) async fn confirm_recovery(&mut self) -> FlashResult<()> {
        self.synchronize().await
    }

    async fn synchronize(&mut self) -> FlashResult<()> {
        let mut payload = vec![0x07, 0x07, 0x12, 0x20];
        payload.extend([0x55; 32]);
        let mut last_error = "no reply".to_owned();

        for _ in 0..5 {
            match self.command(SYNC, &payload, 0, 1_000).await {
                Ok(_) => return Ok(()),
                Err(error) => last_error = error,
            }
        }
        // A reader still running its application answers nothing a SLIP command
        // can parse, so the reads time out. Surfacing that raw timeout says the
        // reader stopped responding, when what actually happened is that it
        // never reached the ROM loader.
        Err(format!(
            "The reader did not enter USB recovery mode: {last_error}"
        ))
    }

    async fn disable_watchdog(&mut self) -> FlashResult<()> {
        self.write_register(0x6000_80a8, 0x50d8_3aa1).await?;
        self.write_register(0x6000_8090, 0).await?;
        self.write_register(0x6000_80a8, 0).await
    }
}
