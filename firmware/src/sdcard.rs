//! Embassy/embedded-hal I/O shell for the Sans-I/O `ferris-sdspi` core.

use aligned::{Aligned, Alignment};
use block_device_driver::BlockDevice;
use embedded_hal_async::spi::SpiDevice;
use ferris_sdspi::{
    Action, Command, Init, Progress, ReadPlan, Response, Speed, WritePlan, BLOCK_LEN,
};

const RESPONSE_POLL_BYTES: usize = 128;
const DATA_POLL_BYTES: usize = 4096;
const BUSY_POLL_BYTES: usize = 100_000;
const MAX_INIT_POLLS: u16 = 10_000;
/// Response scratch bound: the widest command response plus token and CRC16.
/// This was `BLOCK_LEN + 4` (516 bytes) — but block payloads are read straight
/// into the caller's aligned buffer, never through a `RawResponse`, so 448 of
/// those bytes were pure waste: memset to 0xFF on every command and carried in
/// the stack-critical read/write future frames.
const MAX_RESPONSE: usize = Response::MAX_DATA_LEN + 4;

/// SD transport failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Spi,
    Protocol(ferris_sdspi::Error),
    InitCommand(u8, ferris_sdspi::Error),
    Timeout,
    NotInitialized,
}

impl From<ferris_sdspi::Error> for Error {
    fn from(error: ferris_sdspi::Error) -> Self {
        Self::Protocol(error)
    }
}

struct RawResponse {
    bytes: [u8; MAX_RESPONSE],
    len: usize,
}

impl RawResponse {
    fn empty() -> Self {
        Self {
            bytes: [0xFF; MAX_RESPONSE],
            len: 0,
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Async physical shell around the synchronous SD SPI protocol core.
pub struct SdCard<SPI, ALIGN> {
    spi: SPI,
    card: Option<ferris_sdspi::Card>,
    _align: core::marker::PhantomData<ALIGN>,
}

impl<SPI, ALIGN> SdCard<SPI, ALIGN>
where
    SPI: SpiDevice,
    ALIGN: Alignment,
{
    pub fn new(spi: SPI) -> Self {
        Self {
            spi,
            card: None,
            _align: core::marker::PhantomData,
        }
    }

    /// Initialize after the caller has supplied the spec-mandated 74+
    /// deselected clocks. The closure maps protocol speed requests to the
    /// transport's concrete clock configuration.
    pub async fn init_after_preamble(
        &mut self,
        request_high_speed: bool,
        mut set_speed: impl FnMut(Speed, &mut SPI),
    ) -> Result<(), Error> {
        let mut init = Init::new(request_high_speed, MAX_INIT_POLLS);
        while let Some(action) = init.action() {
            let command_index = match action {
                Action::Command { command, .. } => command.index(),
                _ => u8::MAX,
            };
            let mut response = RawResponse::empty();
            match action {
                Action::SetSpeed(speed) => set_speed(speed, &mut self.spi),
                Action::Clock {
                    selected: false, ..
                } => {
                    // The raw shared bus supplied this before CS was handed
                    // to the SpiDevice; see SdFs::init.
                }
                Action::Clock { .. } => {
                    return Err(Error::Protocol(ferris_sdspi::Error::Response(0)))
                }
                Action::Command {
                    command,
                    response: shape,
                } => response = self.command(command, shape).await?,
            }
            let progress = init
                .accept(response.as_slice())
                .map_err(|error| Error::InitCommand(command_index, error))?;
            if let Progress::Ready(card) = progress {
                self.card = Some(card);
            }
        }
        self.card.ok_or(Error::NotInitialized).map(|_| ())
    }

    pub async fn size(&mut self) -> Result<u64, Error> {
        Ok(self.card.ok_or(Error::NotInitialized)?.size_bytes())
    }

    pub async fn read(
        &mut self,
        block_address: u32,
        blocks: &mut [Aligned<ALIGN, [u8; BLOCK_LEN]>],
    ) -> Result<(), Error> {
        let plan = ReadPlan::new(
            self.card.ok_or(Error::NotInitialized)?,
            block_address,
            blocks.len(),
        )?;
        self.command_r1(plan.command()).await?;
        for block in blocks {
            self.read_block(&mut block[..]).await?;
        }
        if let Some(stop) = plan.stop() {
            self.command_r1(stop).await?;
        }
        Ok(())
    }

    pub async fn write(
        &mut self,
        block_address: u32,
        blocks: &[Aligned<ALIGN, [u8; BLOCK_LEN]>],
    ) -> Result<(), Error> {
        let plan = WritePlan::new(
            self.card.ok_or(Error::NotInitialized)?,
            block_address,
            blocks.len(),
        )?;
        if blocks.len() > 1 {
            self.command_r1(Command::new(55, 0)).await?;
            self.command_r1(Command::new(23, blocks.len() as u32))
                .await?;
        }
        self.command_r1(plan.command()).await?;
        for block in blocks {
            self.wait_idle().await?;
            self.write_bytes(&[plan.token()]).await?;
            self.write_bytes(&block[..]).await?;
            self.write_bytes(&ferris_sdspi::crc16(&block[..]).to_be_bytes())
                .await?;
            self.read_write_response().await?;
        }
        if let Some(token) = plan.stop_token() {
            self.wait_idle().await?;
            self.write_bytes(&[token]).await?;
        }
        self.wait_idle().await
    }

    async fn command(&mut self, command: Command, shape: Response) -> Result<RawResponse, Error> {
        if command.index() != 0 {
            self.wait_idle().await?;
        }
        self.write_bytes(&command.frame()).await?;
        if command.index() == 12 {
            let _ = self.read_byte().await?;
        }

        let mut response = RawResponse::empty();
        response.bytes[0] = self.read_r1().await?;
        response.len = 1;
        match shape {
            Response::R1 => {}
            Response::R3 | Response::R7 => {
                self.read_bytes(&mut response.bytes[1..5]).await?;
                response.len = 5;
            }
            Response::Data(len) => {
                if len + 4 > response.bytes.len() {
                    return Err(Error::Protocol(ferris_sdspi::Error::Truncated));
                }
                response.bytes[1] = self.read_data_token().await?;
                self.read_bytes(&mut response.bytes[2..2 + len]).await?;
                self.read_bytes(&mut response.bytes[2 + len..4 + len])
                    .await?;
                response.len = len + 4;
            }
        }
        Ok(response)
    }

    async fn command_r1(&mut self, command: Command) -> Result<(), Error> {
        let response = self.command(command, Response::R1).await?;
        ferris_sdspi::expect_r1(response.as_slice(), 0)?;
        Ok(())
    }

    async fn read_block(&mut self, block: &mut [u8]) -> Result<(), Error> {
        let token = self.read_data_token().await?;
        ferris_sdspi::expect_data_token(token)?;
        self.read_bytes(block).await?;
        let mut crc = [0xFF; 2];
        self.read_bytes(&mut crc).await?;
        ferris_sdspi::validate_crc(block, u16::from_be_bytes(crc))?;
        Ok(())
    }

    async fn read_r1(&mut self) -> Result<u8, Error> {
        for _ in 0..RESPONSE_POLL_BYTES {
            let byte = self.read_byte().await?;
            if byte & 0x80 == 0 {
                return Ok(byte);
            }
        }
        Err(Error::Timeout)
    }

    async fn read_data_token(&mut self) -> Result<u8, Error> {
        for _ in 0..DATA_POLL_BYTES {
            let byte = self.read_byte().await?;
            if byte != 0xFF {
                return Ok(byte);
            }
        }
        Err(Error::Timeout)
    }

    async fn read_write_response(&mut self) -> Result<(), Error> {
        let response = self.read_data_token().await?;
        let mut released = false;
        for _ in 0..BUSY_POLL_BYTES {
            if self.read_byte().await? == 0xFF {
                released = true;
                break;
            }
        }
        let bytes = [response, if released { 0xFF } else { 0 }];
        ferris_sdspi::parse_write_response(&bytes)?;
        Ok(())
    }

    async fn wait_idle(&mut self) -> Result<(), Error> {
        for _ in 0..BUSY_POLL_BYTES {
            if self.read_byte().await? == 0xFF {
                return Ok(());
            }
        }
        Err(Error::Timeout)
    }

    async fn read_byte(&mut self) -> Result<u8, Error> {
        let mut byte = [0xFF];
        self.read_bytes(&mut byte).await?;
        Ok(byte[0])
    }

    async fn read_bytes(&mut self, bytes: &mut [u8]) -> Result<(), Error> {
        bytes.fill(0xFF);
        self.spi
            .transfer_in_place(bytes)
            .await
            .map_err(|_| Error::Spi)
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.spi.write(bytes).await.map_err(|_| Error::Spi)
    }
}

impl<SPI, ALIGN> BlockDevice<BLOCK_LEN> for SdCard<SPI, ALIGN>
where
    SPI: SpiDevice,
    ALIGN: Alignment,
{
    type Error = Error;
    type Align = ALIGN;

    async fn read(
        &mut self,
        block_address: u32,
        data: &mut [Aligned<ALIGN, [u8; BLOCK_LEN]>],
    ) -> Result<(), Self::Error> {
        self.read(block_address, data).await
    }

    async fn write(
        &mut self,
        block_address: u32,
        data: &[Aligned<ALIGN, [u8; BLOCK_LEN]>],
    ) -> Result<(), Self::Error> {
        self.write(block_address, data).await
    }

    async fn size(&mut self) -> Result<u64, Self::Error> {
        self.size().await
    }
}
