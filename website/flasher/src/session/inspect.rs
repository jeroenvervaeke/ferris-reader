use crate::{
    bootloader,
    device::{check_security, validate_header},
    layout::{
        parse_ota_records, parse_stock_ota_records, OtaRecord, PartitionLayout,
        PARTITION_TABLE_OFFSET, PARTITION_TABLE_SIZE, SECTOR_SIZE,
    },
    rom::{flash_parameters, ATTACH_FLASH, SECURITY_INFO, SET_FLASH_PARAMETERS},
    BootProof, FlashRegion, FlashResult, InstallPlan, RecoveryAction, RetryInspection, RomSession,
    SerialChannel,
};

impl<C: SerialChannel> RomSession<C> {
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
        let (layout, records, chip_revision, booted, healthy, legacy, boot_proof) =
            self.inspect_state().await?;
        let action =
            layout.retry_action(records, chip_revision, booted, healthy, legacy, boot_proof)?;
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
        BootProof,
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
        let records = if legacy {
            self.read_stock_ota_records(layout.metadata.offset).await?
        } else {
            self.read_ota_records(layout.metadata.offset).await?
        };
        if legacy {
            let booted = self.derive_booted(&layout, records, chip_revision).await?;
            return Ok((
                layout,
                records,
                chip_revision,
                booted,
                false,
                legacy,
                BootProof::Derived,
            ));
        }
        // A reader that has run other firmware comes back with the record
        // overwritten, because that firmware does not reserve the RTC range the
        // rollback bootloader owns. Refusing there leaves no way back to this
        // firmware from the browser, so fall back to the same derivation the
        // stock bootloader always uses. Confirmation is unaffected: it still
        // demands a valid record with the health word set, which only a real
        // boot of this firmware can produce.
        let words = self.read_retained_words().await?;
        match bootloader::booted_region(words, layout.slots) {
            Ok((booted, healthy)) => Ok((
                layout,
                records,
                chip_revision,
                booted,
                healthy,
                legacy,
                BootProof::Retained,
            )),
            Err(_) => {
                let booted = self.derive_booted(&layout, records, chip_revision).await?;
                Ok((
                    layout,
                    records,
                    chip_revision,
                    booted,
                    false,
                    legacy,
                    BootProof::Derived,
                ))
            }
        }
    }

    /// Which slot the OTA records select, confirmed by the app header actually
    /// present there. Used whenever the retained record cannot be trusted.
    async fn derive_booted(
        &mut self,
        layout: &PartitionLayout,
        records: [Option<OtaRecord>; 2],
        chip_revision: u16,
    ) -> FlashResult<FlashRegion> {
        let booted = layout.booted_region(records)?;
        let header = self.read_flash(booted.offset, 24).await?;
        validate_header(&header, booted, chip_revision).map_err(|_| {
            "The selected boot slot has no compatible ESP32-C3 app; use cable recovery.".to_owned()
        })?;
        Ok(booted)
    }

    /// Transport errors propagate; interpreting the words is the caller's job so
    /// an invalid record can be told apart from a reader that stopped answering.
    async fn read_retained_words(&mut self) -> FlashResult<[u32; bootloader::RETAINED_WORDS]> {
        let mut words = [0; bootloader::RETAINED_WORDS];
        for (index, word) in words.iter_mut().enumerate() {
            *word = self
                .read_register(bootloader::RETAINED_BASE + index as u32 * 4)
                .await?;
        }
        Ok(words)
    }

    async fn read_booted_region(
        &mut self,
        slots: [FlashRegion; 2],
    ) -> FlashResult<(FlashRegion, bool)> {
        bootloader::booted_region(self.read_retained_words().await?, slots)
    }

    pub(super) async fn require_booted_region(&mut self, expected: FlashRegion) -> FlashResult<()> {
        let (booted, _) = self.read_booted_region([expected, expected]).await?;
        (booted == expected)
            .then_some(())
            .ok_or_else(|| "The booted app partition changed; retry safely.".into())
    }

    pub(super) async fn require_healthy_boot(&mut self, expected: FlashRegion) -> FlashResult<()> {
        let (booted, healthy) = self.read_booted_region([expected, expected]).await?;
        if booted == expected && healthy {
            Ok(())
        } else {
            Err("The candidate firmware has not completed a verified status response.".into())
        }
    }

    pub(super) async fn read_ota_records(
        &mut self,
        metadata_offset: u32,
    ) -> FlashResult<[Option<OtaRecord>; 2]> {
        let (first, second) = self.read_ota_sectors(metadata_offset).await?;
        Ok(parse_ota_records(&first, &second))
    }

    /// For readers without the reviewed rollback bootloader, which keep their
    /// `otadata` in the stock format the hardened parser cannot read.
    async fn read_stock_ota_records(
        &mut self,
        metadata_offset: u32,
    ) -> FlashResult<[Option<OtaRecord>; 2]> {
        let (first, second) = self.read_ota_sectors(metadata_offset).await?;
        Ok(parse_stock_ota_records(&first, &second))
    }

    async fn read_ota_sectors(&mut self, metadata_offset: u32) -> FlashResult<(Vec<u8>, Vec<u8>)> {
        let first = self.read_flash(metadata_offset, 32).await?;
        let second = self
            .read_flash(metadata_offset + SECTOR_SIZE as u32, 32)
            .await?;
        Ok((first, second))
    }
}
