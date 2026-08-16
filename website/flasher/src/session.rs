use crate::{
    bootloader,
    device::{check_security, validate_header, validate_image},
    layout::{
        confirmation_is_current, legacy_ota_record, ota_record, parse_ota_records, OtaRecord,
        PartitionLayout, OTA_CRC_OFFSET, OTA_NEW, OTA_VALID, PARTITION_TABLE_OFFSET,
        PARTITION_TABLE_SIZE, SECTOR_SIZE,
    },
    rom::{flash_parameters, ATTACH_FLASH, SECURITY_INFO, SET_FLASH_PARAMETERS, SYNC},
    ConfirmationPlan, FlashRegion, FlashResult, InstallPlan, Progress, RecoveryAction,
    RetryInspection, RomSession, SerialChannel,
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

    pub async fn inspect(&mut self) -> FlashResult<InstallPlan> {
        match self.inspect_for_retry().await? {
            RecoveryAction::Install(plan) => Ok(plan),
            RecoveryAction::Confirm(_) => Err("The active firmware is not confirmed.".into()),
        }
    }

    pub(crate) async fn inspect_for_retry(&mut self) -> FlashResult<RecoveryAction> {
        match self.inspect_for_resume().await? {
            RetryInspection::Action(action) => Ok(action),
            RetryInspection::StableBootMismatch => Err("The bootloader selected one app partition but started another; use cable recovery.".into()),
        }
    }

    #[cfg_attr(not(any(test, target_arch = "wasm32")), allow(dead_code))]
    pub(crate) async fn inspect_for_resume(&mut self) -> FlashResult<RetryInspection> {
        let (layout, records, chip_revision, booted, healthy, legacy) =
            self.inspect_state().await?;
        let action = layout.retry_action(records, chip_revision, booted, healthy, legacy)?;
        let expected = match &action {
            RecoveryAction::Install(plan) => plan.booted,
            RecoveryAction::Confirm(_) => return Ok(RetryInspection::Action(action)),
        };
        if booted != expected {
            return if records.iter().any(Option::is_some) {
                Ok(RetryInspection::StableBootMismatch)
            } else {
                Err("The bootloader selected one app partition but started another; use cable recovery.".into())
            };
        }
        Ok(RetryInspection::Action(action))
    }

    async fn inspect_state(
        &mut self,
    ) -> FlashResult<(
        PartitionLayout,
        [Option<OtaRecord>; 2],
        u16,
        FlashRegion,
        bool,
        bool,
    )> {
        self.synchronize().await?;

        let security = self.command(SECURITY_INFO, &[], 0, 3_000).await?;
        check_security(&security)?;
        let chip_revision = self.read_chip_revision().await?;
        self.command(ATTACH_FLASH, &[0; 8], 0, 3_000).await?;
        self.require_16_mib_flash().await?;
        self.command(SET_FLASH_PARAMETERS, &flash_parameters(), 0, 3_000)
            .await?;

        let installed_bootloader = self
            .read_flash(bootloader::OFFSET, bootloader::LENGTH)
            .await?;
        let legacy = bootloader::validate(&installed_bootloader).is_err();

        let table = self
            .read_flash(PARTITION_TABLE_OFFSET, PARTITION_TABLE_SIZE)
            .await?;
        let layout = PartitionLayout::parse(&table)?;
        let records = self.read_ota_records(layout.metadata.offset).await?;
        let (booted, healthy) = if legacy {
            let booted = layout.booted_region(records)?;
            let header = self.read_flash(booted.offset, 24).await?;
            validate_header(&header, booted, chip_revision).map_err(|_| {
                "The selected boot slot has no compatible ESP32-C3 app; use cable recovery."
                    .to_owned()
            })?;
            (booted, false)
        } else {
            self.read_booted_region(layout.slots).await?
        };
        Ok((layout, records, chip_revision, booted, healthy, legacy))
    }

    async fn read_booted_region(
        &mut self,
        slots: [FlashRegion; 2],
    ) -> FlashResult<(FlashRegion, bool)> {
        let mut words = [0; bootloader::RETAINED_WORDS];
        for (index, word) in words.iter_mut().enumerate() {
            *word = self
                .read_register(bootloader::RETAINED_BASE + index as u32 * 4)
                .await?;
        }
        bootloader::booted_region(words, slots)
    }

    async fn require_booted_region(&mut self, expected: FlashRegion) -> FlashResult<()> {
        let (booted, _) = self.read_booted_region([expected, expected]).await?;
        (booted == expected)
            .then_some(())
            .ok_or_else(|| "The booted app partition changed; retry safely.".into())
    }

    async fn require_healthy_boot(&mut self, expected: FlashRegion) -> FlashResult<()> {
        let (booted, healthy) = self.read_booted_region([expected, expected]).await?;
        if booted == expected && healthy {
            Ok(())
        } else {
            Err("The candidate firmware has not completed a verified status response.".into())
        }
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
        if !plan.legacy {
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

    async fn read_ota_records(
        &mut self,
        metadata_offset: u32,
    ) -> FlashResult<[Option<OtaRecord>; 2]> {
        let first = self.read_flash(metadata_offset, 32).await?;
        let second = self
            .read_flash(metadata_offset + SECTOR_SIZE as u32, 32)
            .await?;
        Ok(parse_ota_records(&first, &second))
    }

    async fn synchronize(&mut self) -> FlashResult<()> {
        let mut payload = vec![0x07, 0x07, 0x12, 0x20];
        payload.extend([0x55; 32]);
        let mut last_error = "The reader did not enter USB recovery mode.".to_owned();

        for _ in 0..5 {
            match self.command(SYNC, &payload, 0, 1_000).await {
                Ok(_) => return Ok(()),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    async fn disable_watchdog(&mut self) -> FlashResult<()> {
        self.write_register(0x6000_80a8, 0x50d8_3aa1).await?;
        self.write_register(0x6000_8090, 0).await?;
        self.write_register(0x6000_80a8, 0).await
    }
}
