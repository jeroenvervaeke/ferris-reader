use md5::{Digest, Md5};

use crate::{
    layout::{MAX_FLASH_ADDRESS, SECTOR_SIZE},
    slip::{encode_frame, take_frame},
    ConfirmationPlan, FlashResult, InstallPlan, RomSession, SerialChannel,
};

mod jedec;
mod program;

pub(crate) const FLASH_BEGIN: u8 = 0x02;
pub(crate) const FLASH_DATA: u8 = 0x03;
pub(crate) const SYNC: u8 = 0x08;
pub(crate) const WRITE_REGISTER: u8 = 0x09;
pub(crate) const READ_REGISTER: u8 = 0x0a;
pub(crate) const SET_FLASH_PARAMETERS: u8 = 0x0b;
pub(crate) const ATTACH_FLASH: u8 = 0x0d;
pub(crate) const READ_FLASH: u8 = 0x0e;
pub(crate) const FLASH_MD5: u8 = 0x13;
pub(crate) const SECURITY_INFO: u8 = 0x14;
pub(crate) const WRITE_BLOCK_SIZE: usize = 0x400;
const EFUSE_BLOCK1_READ_BASE: u32 = 0x6000_8844;
const EFUSE_BLOCK1_WORD3: u32 = EFUSE_BLOCK1_READ_BASE + 0x0c;
const EFUSE_BLOCK1_WORD5: u32 = EFUSE_BLOCK1_READ_BASE + 0x14;

impl<C: SerialChannel> RomSession<C> {
    pub(crate) async fn read_chip_revision(&mut self) -> FlashResult<u16> {
        let word3 = self.read_register(EFUSE_BLOCK1_WORD3).await?;
        let word5 = self.read_register(EFUSE_BLOCK1_WORD5).await?;
        let minor_lo = (word3 >> 18) & 0x7;
        let minor_hi = (word5 >> 23) & 0x1;
        let major = (word5 >> 24) & 0x3;
        u16::try_from(major * 100 + ((minor_hi << 3) | minor_lo))
            .map_err(|_| "The reader reported an invalid chip revision.".into())
    }

    pub(crate) async fn read_register(&mut self, address: u32) -> FlashResult<u32> {
        let value = self
            .command(READ_REGISTER, &address.to_le_bytes(), 0, 3_000)
            .await?;
        let bytes: [u8; 4] = value
            .try_into()
            .map_err(|_| "The reader returned an invalid register value.".to_owned())?;
        Ok(u32::from_le_bytes(bytes))
    }

    pub(crate) async fn write_register(&mut self, address: u32, value: u32) -> FlashResult<()> {
        let mut payload = Vec::with_capacity(16);
        payload.extend(address.to_le_bytes());
        payload.extend(value.to_le_bytes());
        payload.extend(u32::MAX.to_le_bytes());
        payload.extend(0u32.to_le_bytes());
        self.command(WRITE_REGISTER, &payload, 0, 3_000)
            .await
            .map(|_| ())
    }

    pub(crate) async fn read_flash(&mut self, offset: u32, size: usize) -> FlashResult<Vec<u8>> {
        let mut output = Vec::with_capacity(size);
        while output.len() < size {
            let count = (size - output.len()).min(64);
            let mut payload = Vec::with_capacity(16);
            payload.extend((offset + output.len() as u32).to_le_bytes());
            payload.extend((count as u32).to_le_bytes());
            payload.extend(64u32.to_le_bytes());
            payload.extend(1u32.to_le_bytes());
            let data = self.command(READ_FLASH, &payload, 0, 3_000).await?;
            if data.len() < count {
                return Err("The reader returned an incomplete flash block.".into());
            }
            output.extend_from_slice(&data[..count]);
        }
        Ok(output)
    }

    pub(crate) async fn write_flash<F>(
        &mut self,
        offset: u32,
        data: &[u8],
        mut report: F,
    ) -> FlashResult<()>
    where
        F: FnMut(usize),
    {
        let block_count = data.len().div_ceil(WRITE_BLOCK_SIZE);
        let erase_size = data.len().div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        let mut begin = Vec::with_capacity(20);
        for value in [
            erase_size as u32,
            block_count as u32,
            WRITE_BLOCK_SIZE as u32,
            offset,
            0,
        ] {
            begin.extend(value.to_le_bytes());
        }
        self.command(
            FLASH_BEGIN,
            &begin,
            0,
            operation_timeout(erase_size, 30_000),
        )
        .await?;

        for (sequence, chunk) in data.chunks(WRITE_BLOCK_SIZE).enumerate() {
            let mut padded = [0xff; WRITE_BLOCK_SIZE];
            padded[..chunk.len()].copy_from_slice(chunk);
            let mut payload = Vec::with_capacity(16 + WRITE_BLOCK_SIZE);
            payload.extend((WRITE_BLOCK_SIZE as u32).to_le_bytes());
            payload.extend((sequence as u32).to_le_bytes());
            payload.extend([0; 8]);
            payload.extend(padded);
            let checksum = padded.iter().fold(0xef_u8, |value, byte| value ^ byte);
            self.command(FLASH_DATA, &payload, u32::from(checksum), 5_000)
                .await?;
            report(((sequence + 1) * WRITE_BLOCK_SIZE).min(data.len()));
        }
        Ok(())
    }

    #[cfg_attr(not(any(test, target_arch = "wasm32")), allow(dead_code))]
    pub(crate) async fn booted_image_matches(
        &mut self,
        plan: &InstallPlan,
        expected: &[u8],
    ) -> FlashResult<bool> {
        self.flash_matches(plan.booted.offset, expected).await
    }

    #[cfg_attr(not(any(test, target_arch = "wasm32")), allow(dead_code))]
    pub(crate) async fn candidate_image_matches(
        &mut self,
        plan: &ConfirmationPlan,
        expected: &[u8],
    ) -> FlashResult<bool> {
        self.flash_matches(plan.destination.offset, expected).await
    }

    async fn flash_matches(&mut self, offset: u32, expected: &[u8]) -> FlashResult<bool> {
        let mut payload = Vec::with_capacity(16);
        payload.extend(offset.to_le_bytes());
        payload.extend((expected.len() as u32).to_le_bytes());
        payload.extend([0; 8]);
        let received = self
            .command(
                FLASH_MD5,
                &payload,
                0,
                operation_timeout(expected.len(), 8_000),
            )
            .await?;
        let received = std::str::from_utf8(&received)
            .map_err(|_| "The reader returned an invalid verification result.".to_owned())?;
        if received.len() != 32 || !received.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("The reader returned an invalid verification result.".into());
        }
        let expected = format!("{:x}", Md5::digest(expected));
        Ok(received.eq_ignore_ascii_case(&expected))
    }

    pub(crate) async fn verify_flash(&mut self, offset: u32, expected: &[u8]) -> FlashResult<()> {
        if self.flash_matches(offset, expected).await? {
            Ok(())
        } else {
            Err("Verification failed; the previous firmware is still selected.".into())
        }
    }

    pub(crate) async fn command(
        &mut self,
        operation: u8,
        payload: &[u8],
        checksum: u32,
        timeout_ms: u32,
    ) -> FlashResult<Vec<u8>> {
        let payload_len = u16::try_from(payload.len())
            .map_err(|_| "A serial command was too large.".to_owned())?;
        let mut packet = Vec::with_capacity(8 + payload.len());
        packet.extend([0, operation]);
        packet.extend(payload_len.to_le_bytes());
        packet.extend(checksum.to_le_bytes());
        packet.extend(payload);
        self.channel.write(&encode_frame(&packet)).await?;

        for _ in 0..32 {
            let response = self.receive_frame(timeout_ms).await?;
            if response.len() < 8 || response[0] != 1 || response[1] != operation {
                continue;
            }
            let body_len = u16::from_le_bytes([response[2], response[3]]) as usize;
            if body_len < 4 || response.len() < 8 + body_len {
                return Err("The reader returned a malformed serial response.".into());
            }
            let body = &response[8..8 + body_len];
            if body[body.len() - 4] != 0 {
                return Err(format!(
                    "The reader rejected serial command 0x{operation:02x} (code {}).",
                    body[body.len() - 3]
                ));
            }
            if operation == READ_REGISTER {
                return Ok(response[4..8].to_vec());
            }
            return Ok(body[..body.len() - 4].to_vec());
        }
        Err("The reader did not answer the requested serial command.".into())
    }

    async fn receive_frame(&mut self, timeout_ms: u32) -> FlashResult<Vec<u8>> {
        loop {
            if let Some(frame) = take_frame(&mut self.incoming)? {
                return Ok(frame);
            }
            let bytes = self.channel.read(timeout_ms).await?;
            if bytes.is_empty() {
                return Err("The USB connection closed unexpectedly.".into());
            }
            self.incoming.extend(bytes);
        }
    }
}

pub(crate) fn operation_timeout(size: usize, milliseconds_per_megabyte: u32) -> u32 {
    (size as u64 * u64::from(milliseconds_per_megabyte))
        .div_ceil(1_000_000)
        .max(10_000) as u32
}

pub(crate) fn flash_parameters() -> [u8; 24] {
    let mut payload = [0; 24];
    for (chunk, value) in payload.chunks_exact_mut(4).zip([
        0,
        MAX_FLASH_ADDRESS,
        64 * 1024,
        SECTOR_SIZE as u32,
        256,
        0xffff,
    ]) {
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    payload
}
