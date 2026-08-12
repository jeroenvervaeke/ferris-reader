use crate::{
    device::{check_security, validate_image},
    layout::{
        ota_record, ota_sequence, PartitionLayout, PARTITION_TABLE_OFFSET, PARTITION_TABLE_SIZE,
        SECTOR_SIZE,
    },
    rom::{flash_parameters, ATTACH_FLASH, SECURITY_INFO, SET_FLASH_PARAMETERS, SYNC},
    FlashResult, InstallPlan, Progress, RomSession, SerialChannel,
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
        self.synchronize().await?;

        let security = self.command(SECURITY_INFO, &[], 0, 3_000).await?;
        let chip_revision = check_security(&security)?;
        self.command(ATTACH_FLASH, &[0; 8], 0, 3_000).await?;
        self.command(SET_FLASH_PARAMETERS, &flash_parameters(), 0, 3_000)
            .await?;

        let table = self
            .read_flash(PARTITION_TABLE_OFFSET, PARTITION_TABLE_SIZE)
            .await?;
        let layout = PartitionLayout::parse(&table)?;
        let first = self.read_flash(layout.metadata.offset, 32).await?;
        let second = self
            .read_flash(layout.metadata.offset + SECTOR_SIZE as u32, 32)
            .await?;

        let plan = layout.plan([ota_sequence(&first), ota_sequence(&second)], chip_revision)?;
        let current = layout.slots[1 - usize::from(plan.slot)];
        let header = self.read_flash(current.offset, 24).await?;
        validate_image(&header, current, chip_revision).map_err(|_| {
            "The selected boot slot has no compatible ESP32-C3 app; use cable recovery.".to_owned()
        })?;
        Ok(plan)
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
        let metadata = ota_record(plan.next_sequence);
        let address = plan.metadata_offset + u32::from(plan.metadata_sector) * SECTOR_SIZE as u32;
        self.write_flash(address, &metadata, |_| {}).await?;
        self.verify_flash(address, &metadata).await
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
