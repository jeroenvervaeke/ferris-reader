use crate::{FlashResult, RomSession, SerialChannel};

const SPI_BASE: u32 = 0x6000_2000;
const SPI_COMMAND: u32 = SPI_BASE;
const SPI_USER: u32 = SPI_BASE + 0x18;
const SPI_USER2: u32 = SPI_BASE + 0x20;
const SPI_MISO_LENGTH: u32 = SPI_BASE + 0x28;
const SPI_WORD0: u32 = SPI_BASE + 0x58;
const USER_COMMAND: u32 = 1 << 31;
const USER_READ: u32 = 1 << 28;
const START_USER_TRANSACTION: u32 = 1 << 18;
const REQUIRED_CAPACITY: u8 = 0x18;

impl<C: SerialChannel> RomSession<C> {
    pub(crate) async fn require_16_mib_flash(&mut self) -> FlashResult<()> {
        let saved = [
            (SPI_USER, self.read_register(SPI_USER).await?),
            (SPI_USER2, self.read_register(SPI_USER2).await?),
            (SPI_MISO_LENGTH, self.read_register(SPI_MISO_LENGTH).await?),
            (SPI_WORD0, self.read_register(SPI_WORD0).await?),
        ];
        let mut transfer = self.read_jedec_id().await;
        for (address, value) in saved.into_iter().rev() {
            if let Err(restore) = self.write_register(address, value).await {
                transfer = Err(match transfer {
                    Ok(_) => format!("The SPI flash registers could not be restored: {restore}"),
                    Err(error) => {
                        format!("{error} SPI flash register restoration also failed: {restore}")
                    }
                });
            }
        }
        let id = transfer?;

        let capacity = (id >> 16) as u8;
        if capacity != REQUIRED_CAPACITY {
            return Err(format!(
                "Unsupported flash capacity code 0x{capacity:02x} (JEDEC ID 0x{id:06x}); exactly 16 MiB is required."
            ));
        }
        Ok(())
    }

    async fn read_jedec_id(&mut self) -> FlashResult<u32> {
        self.write_register(SPI_USER, USER_COMMAND | USER_READ)
            .await?;
        self.write_register(SPI_USER2, (7 << 28) | 0x9f).await?;
        self.write_register(SPI_MISO_LENGTH, 23).await?;
        self.write_register(SPI_WORD0, 0).await?;
        self.write_register(SPI_COMMAND, START_USER_TRANSACTION)
            .await?;

        for _ in 0..11 {
            if self.read_register(SPI_COMMAND).await? & START_USER_TRANSACTION == 0 {
                return self.read_register(SPI_WORD0).await;
            }
        }
        Err("The SPI flash identification command timed out.".into())
    }
}
