use crate::{FlashResult, RomSession, SerialChannel};

const SPI_BASE: u32 = 0x6000_2000;
const SPI_COMMAND: u32 = SPI_BASE;
const SPI_ADDRESS: u32 = SPI_BASE + 0x04;
const SPI_USER: u32 = SPI_BASE + 0x18;
const SPI_USER1: u32 = SPI_BASE + 0x1c;
const SPI_USER2: u32 = SPI_BASE + 0x20;
const SPI_MOSI_LENGTH: u32 = SPI_BASE + 0x24;
const SPI_MISO_LENGTH: u32 = SPI_BASE + 0x28;
const SPI_WORD0: u32 = SPI_BASE + 0x58;
const USER_COMMAND: u32 = 1 << 31;
const USER_ADDRESS: u32 = 1 << 30;
const USER_READ: u32 = 1 << 28;
const USER_WRITE: u32 = 1 << 27;
const START_USER_TRANSACTION: u32 = 1 << 18;
const FLASH_PROGRAM_ENABLE: u32 = 1 << 17;
const READ_STATUS: u8 = 0x05;
const WRITE_ENABLE: u8 = 0x06;
const WRITE_DISABLE: u8 = 0x04;
const PAGE_PROGRAM: u8 = 0x02;
const STATUS_BUSY: u32 = 1;
const STATUS_WRITE_ENABLED: u32 = 2;

impl<C: SerialChannel> RomSession<C> {
    pub(crate) async fn program_flash_word(&mut self, address: u32, value: u32) -> FlashResult<()> {
        if address & 3 != 0 || address > 0x00ff_fffc || address & 0xff > 0xfc {
            return Err("The OTA metadata commit address is invalid.".into());
        }
        let saved = [
            (SPI_USER, self.read_register(SPI_USER).await?),
            (SPI_USER1, self.read_register(SPI_USER1).await?),
            (SPI_USER2, self.read_register(SPI_USER2).await?),
            (SPI_MOSI_LENGTH, self.read_register(SPI_MOSI_LENGTH).await?),
            (SPI_MISO_LENGTH, self.read_register(SPI_MISO_LENGTH).await?),
            (SPI_ADDRESS, self.read_register(SPI_ADDRESS).await?),
            (SPI_WORD0, self.read_register(SPI_WORD0).await?),
        ];

        let mut uncertain = false;
        let mut result = self
            .program_word_inner(address, value, &mut uncertain)
            .await;
        if result.is_err() && !uncertain {
            append_error(&mut result, self.disarm_flash_write(&mut uncertain).await);
        }
        if uncertain {
            let error = result
                .err()
                .unwrap_or_else(|| "The SPI transaction completion is unproved.".into());
            return Err(format!(
                "{error} Reset and reconnect before retrying; SPI state is unknown."
            ));
        }
        for (register, value) in saved.into_iter().rev() {
            append_error(&mut result, self.write_register(register, value).await);
        }
        result
    }

    async fn program_word_inner(
        &mut self,
        address: u32,
        value: u32,
        uncertain: &mut bool,
    ) -> FlashResult<()> {
        let status = self.wait_until_ready(uncertain).await?;
        if status & STATUS_WRITE_ENABLED != 0 {
            return Err("The SPI flash was unexpectedly write-enabled.".into());
        }
        self.spi_transaction(WRITE_ENABLE, None, None, false, uncertain)
            .await?;
        if self.wait_until_ready(uncertain).await? & STATUS_WRITE_ENABLED == 0 {
            return Err("The SPI flash rejected write-enable.".into());
        }
        self.spi_transaction(PAGE_PROGRAM, Some(address), Some(value), false, uncertain)
            .await?;
        if self.wait_until_ready(uncertain).await? & STATUS_WRITE_ENABLED != 0 {
            return Err("The SPI flash rejected the metadata commit.".into());
        }
        Ok(())
    }

    async fn disarm_flash_write(&mut self, uncertain: &mut bool) -> FlashResult<()> {
        let mut result = self.wait_until_ready(uncertain).await.map(|_| ());
        if *uncertain || result.is_err() {
            return result;
        }
        append_error(
            &mut result,
            self.spi_transaction(WRITE_DISABLE, None, None, false, uncertain)
                .await
                .map(|_| ()),
        );
        if *uncertain {
            return result;
        }
        let status = self.wait_until_ready(uncertain).await;
        match status {
            Ok(value) if value & STATUS_WRITE_ENABLED == 0 => {}
            Ok(_) => append_error(
                &mut result,
                Err("The SPI flash remained write-enabled after an error.".into()),
            ),
            Err(error) => append_error(&mut result, Err(error)),
        }
        result
    }

    async fn wait_until_ready(&mut self, uncertain: &mut bool) -> FlashResult<u32> {
        for _ in 0..64 {
            let status = self
                .spi_transaction(READ_STATUS, None, None, true, uncertain)
                .await?;
            if status & STATUS_BUSY == 0 {
                return Ok(status);
            }
        }
        Err("The SPI flash metadata command timed out.".into())
    }

    async fn spi_transaction(
        &mut self,
        command: u8,
        address: Option<u32>,
        output: Option<u32>,
        read_status: bool,
        uncertain: &mut bool,
    ) -> FlashResult<u32> {
        let mut user = USER_COMMAND;
        if address.is_some() {
            user |= USER_ADDRESS;
        }
        if output.is_some() {
            user |= USER_WRITE;
        }
        if read_status {
            user |= USER_READ;
        }
        self.write_register(SPI_USER, user).await?;
        self.write_register(SPI_USER1, address.map_or(0, |_| 23 << 26))
            .await?;
        self.write_register(SPI_USER2, (7 << 28) | u32::from(command))
            .await?;
        self.write_register(SPI_MOSI_LENGTH, output.map_or(0, |_| 31))
            .await?;
        self.write_register(SPI_MISO_LENGTH, u32::from(read_status) * 7)
            .await?;
        self.write_register(SPI_ADDRESS, address.unwrap_or(0))
            .await?;
        self.write_register(SPI_WORD0, output.unwrap_or(0)).await?;
        let trigger = START_USER_TRANSACTION
            | if command == PAGE_PROGRAM {
                FLASH_PROGRAM_ENABLE
            } else {
                0
            };
        *uncertain = true;
        self.write_register(SPI_COMMAND, trigger).await?;
        for _ in 0..11 {
            if self.read_register(SPI_COMMAND).await? & START_USER_TRANSACTION == 0 {
                *uncertain = false;
                return if read_status {
                    self.read_register(SPI_WORD0)
                        .await
                        .map(|value| value & 0xff)
                } else {
                    Ok(0)
                };
            }
        }
        Err("The SPI flash transaction timed out.".into())
    }
}

fn append_error(result: &mut FlashResult<()>, next: FlashResult<()>) {
    if let Err(next) = next {
        *result = Err(match std::mem::replace(result, Ok(())).err() {
            Some(first) => format!("{first} Cleanup also failed: {next}"),
            None => next,
        });
    }
}
