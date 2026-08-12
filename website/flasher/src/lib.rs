use md5::{Digest, Md5};

#[cfg(target_arch = "wasm32")]
mod browser;

const FRAME_END: u8 = 0xc0;
const FRAME_ESCAPE: u8 = 0xdb;
const ESCAPED_END: u8 = 0xdc;
const ESCAPED_ESCAPE: u8 = 0xdd;

const SYNC: u8 = 0x08;
const WRITE_REGISTER: u8 = 0x09;
const SET_FLASH_PARAMETERS: u8 = 0x0b;
const ATTACH_FLASH: u8 = 0x0d;
const READ_FLASH: u8 = 0x0e;
const FLASH_BEGIN: u8 = 0x02;
const FLASH_DATA: u8 = 0x03;
const FLASH_MD5: u8 = 0x13;
const SECURITY_INFO: u8 = 0x14;

const ESP32_C3: u32 = 5;
const PARTITION_TABLE_OFFSET: u32 = 0x8000;
const PARTITION_TABLE_SIZE: usize = 0xc00;
const SECTOR_SIZE: usize = 0x1000;
const WRITE_BLOCK_SIZE: usize = 0x400;
const MAX_FLASH_ADDRESS: u32 = 0x0100_0000;
#[cfg(any(target_arch = "wasm32", test))]
const DOWNLOAD_MODE_SIGNALS: [(bool, bool, i32); 5] = [
    (false, false, 100),
    (true, false, 100),
    (true, true, 0),
    (false, true, 100),
    (false, false, 0),
];

pub type FlashResult<T> = Result<T, String>;

#[allow(async_fn_in_trait)]
pub trait SerialChannel {
    async fn write(&mut self, bytes: &[u8]) -> FlashResult<()>;
    async fn read(&mut self, timeout_ms: u32) -> FlashResult<Vec<u8>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Writing { written: usize, total: usize },
    Verifying,
    Activating,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPlan {
    destination: FlashRegion,
    metadata_offset: u32,
    metadata_sector: u8,
    next_sequence: u32,
    slot: u8,
    chip_revision: u16,
}

impl InstallPlan {
    pub fn slot_name(&self) -> &'static str {
        if self.slot == 0 {
            "recovery slot A"
        } else {
            "recovery slot B"
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FlashRegion {
    offset: u32,
    size: u32,
}

pub struct RomSession<C> {
    channel: C,
    incoming: Vec<u8>,
}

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
        validate_image(&header, current.size, chip_revision).map_err(|_| {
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
        validate_image(image, plan.destination.size, plan.chip_revision)?;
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
        self.verify_flash(address, &metadata).await?;

        Ok(())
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

    async fn write_register(&mut self, address: u32, value: u32) -> FlashResult<()> {
        let mut payload = Vec::with_capacity(16);
        payload.extend(address.to_le_bytes());
        payload.extend(value.to_le_bytes());
        payload.extend(u32::MAX.to_le_bytes());
        payload.extend(0u32.to_le_bytes());
        self.command(WRITE_REGISTER, &payload, 0, 3_000)
            .await
            .map(|_| ())
    }

    async fn read_flash(&mut self, offset: u32, size: usize) -> FlashResult<Vec<u8>> {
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

    async fn write_flash<F>(&mut self, offset: u32, data: &[u8], mut report: F) -> FlashResult<()>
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

    async fn verify_flash(&mut self, offset: u32, expected: &[u8]) -> FlashResult<()> {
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
        let expected = format!("{:x}", Md5::digest(expected));
        if received.eq_ignore_ascii_case(&expected) {
            Ok(())
        } else {
            Err("Verification failed; the previous firmware is still selected.".into())
        }
    }

    async fn command(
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

fn check_security(data: &[u8]) -> FlashResult<u16> {
    if data.len() < 20 {
        return Err("The reader did not report its security state.".into());
    }
    let flags = u32::from_le_bytes(data[0..4].try_into().unwrap());
    let flash_crypt_count = data[4];
    let chip = u32::from_le_bytes(data[12..16].try_into().unwrap());
    if chip != ESP32_C3 {
        return Err("Unsupported device. Connect an unlocked Xteink X3 or X4.".into());
    }
    if flags & ((1 << 0) | (1 << 2) | (1 << 8)) != 0 || flash_crypt_count.count_ones() % 2 == 1 {
        return Err(
            "This reader is USB-locked or encrypted, so browser installation is unsafe.".into(),
        );
    }
    u16::try_from(u32::from_le_bytes(data[16..20].try_into().unwrap()))
        .map_err(|_| "The reader reported an invalid chip revision.".into())
}

fn validate_image(image: &[u8], capacity: u32, chip_revision: u16) -> FlashResult<()> {
    if image.len() < 24 || image[0] != 0xe9 || image[1] == 0 || image[1] > 16 {
        return Err("The released firmware image is invalid.".into());
    }
    if u16::from_le_bytes([image[12], image[13]]) != ESP32_C3 as u16 {
        return Err("The released firmware targets a different chip.".into());
    }
    if image.len() as u64 > u64::from(capacity) {
        return Err("The released firmware does not fit this reader's recovery slot.".into());
    }
    let minimum = u16::from_le_bytes([image[15], image[16]]);
    let maximum = u16::from_le_bytes([image[17], image[18]]);
    if chip_revision < minimum || (maximum != 0 && maximum != u16::MAX && chip_revision > maximum) {
        return Err("The released firmware does not support this chip revision.".into());
    }
    Ok(())
}

#[derive(Debug)]
struct PartitionLayout {
    slots: [FlashRegion; 2],
    metadata: FlashRegion,
    regions: Vec<FlashRegion>,
}

impl PartitionLayout {
    fn parse(bytes: &[u8]) -> FlashResult<Self> {
        let mut slots = [None, None];
        let mut metadata = None;
        let mut regions = Vec::new();
        let mut table_hash = Md5::new();

        for entry in bytes.chunks_exact(32) {
            if entry.iter().all(|byte| *byte == 0xff) {
                break;
            }
            match u16::from_le_bytes([entry[0], entry[1]]) {
                0xebeb => {
                    if table_hash.clone().finalize().as_slice() != &entry[16..32] {
                        return Err("The reader partition table checksum is invalid.".into());
                    }
                    break;
                }
                0x50aa => table_hash.update(entry),
                _ => return Err("The reader partition table is corrupt.".into()),
            }
            let region = FlashRegion {
                offset: u32::from_le_bytes(entry[4..8].try_into().unwrap()),
                size: u32::from_le_bytes(entry[8..12].try_into().unwrap()),
            };
            let flags = u32::from_le_bytes(entry[28..32].try_into().unwrap());
            let required = matches!((entry[2], entry[3]), (0, 0x10) | (0, 0x11) | (1, 0));
            if required && flags != 0 {
                return Err("The reader recovery partitions are encrypted or read-only.".into());
            }
            regions.push(region);
            match (entry[2], entry[3]) {
                (0, 0x10) => {
                    set_region(
                        &mut slots[0],
                        region,
                        "The reader has duplicate recovery slot A entries.",
                    )?;
                }
                (0, 0x11) => {
                    set_region(
                        &mut slots[1],
                        region,
                        "The reader has duplicate recovery slot B entries.",
                    )?;
                }
                (1, 0) => {
                    set_region(
                        &mut metadata,
                        region,
                        "The reader has duplicate OTA metadata entries.",
                    )?;
                }
                _ => {}
            }
        }

        let layout = Self {
            slots: [
                slots[0].ok_or("The reader has no recovery slot A.")?,
                slots[1].ok_or("The reader has no recovery slot B.")?,
            ],
            metadata: metadata.ok_or("The reader has no OTA boot metadata.")?,
            regions,
        };
        layout.validate()?;
        Ok(layout)
    }

    fn validate(&self) -> FlashResult<()> {
        for region in &self.regions {
            let end = region
                .offset
                .checked_add(region.size)
                .ok_or("The reader partition table is invalid.")?;
            if region.size == 0 || end > MAX_FLASH_ADDRESS {
                return Err("The reader partition table is invalid.".into());
            }
        }
        for (index, left) in self.regions.iter().enumerate() {
            if self.regions[index + 1..]
                .iter()
                .any(|right| overlaps(*left, *right))
            {
                return Err("The reader partition table contains overlapping regions.".into());
            }
        }
        if self.slots.iter().any(|slot| {
            slot.offset < 0x1_0000
                || !slot.offset.is_multiple_of(0x1_0000)
                || !slot.size.is_multiple_of(SECTOR_SIZE as u32)
        }) || self.metadata.offset < 0x9000
            || !self.metadata.offset.is_multiple_of(SECTOR_SIZE as u32)
            || !self.metadata.size.is_multiple_of(SECTOR_SIZE as u32)
            || self.metadata.size < (SECTOR_SIZE * 2) as u32
        {
            return Err("The reader partition table cannot support a safe install.".into());
        }
        Ok(())
    }

    fn plan(&self, records: [Option<u32>; 2], chip_revision: u16) -> FlashResult<InstallPlan> {
        let active_record = match records {
            [Some(left), Some(right)] if right > left => Some((1, right)),
            [Some(left), Some(_)] => Some((0, left)),
            [Some(left), None] => Some((0, left)),
            [None, Some(right)] => Some((1, right)),
            [None, None] => None,
        };
        let active_slot = active_record
            .map(|(_, sequence)| ((sequence - 1) % 2) as usize)
            .unwrap_or(0);
        let target_slot = 1 - active_slot;
        let metadata_sector = active_record.map(|(index, _)| 1 - index).unwrap_or(0) as u8;
        let mut next_sequence = active_record.map(|(_, sequence)| sequence).unwrap_or(0);
        loop {
            next_sequence = next_sequence
                .checked_add(1)
                .ok_or("The reader OTA sequence is exhausted.")?;
            if next_sequence == u32::MAX {
                return Err("The reader OTA sequence is exhausted.".into());
            }
            if (next_sequence - 1) % 2 == target_slot as u32 {
                break;
            }
        }

        Ok(InstallPlan {
            destination: self.slots[target_slot],
            metadata_offset: self.metadata.offset,
            metadata_sector,
            next_sequence,
            slot: target_slot as u8,
            chip_revision,
        })
    }
}

fn set_region(
    target: &mut Option<FlashRegion>,
    region: FlashRegion,
    duplicate_error: &'static str,
) -> FlashResult<()> {
    if target.replace(region).is_some() {
        Err(duplicate_error.into())
    } else {
        Ok(())
    }
}

fn overlaps(left: FlashRegion, right: FlashRegion) -> bool {
    left.offset < right.offset + right.size && right.offset < left.offset + left.size
}

fn operation_timeout(size: usize, milliseconds_per_megabyte: u32) -> u32 {
    (size as u64 * u64::from(milliseconds_per_megabyte))
        .div_ceil(1_000_000)
        .max(10_000) as u32
}

fn flash_parameters() -> [u8; 24] {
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

fn ota_sequence(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 32 {
        return None;
    }
    let sequence = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let state = u32::from_le_bytes(bytes[24..28].try_into().ok()?);
    let stored_crc = u32::from_le_bytes(bytes[28..32].try_into().ok()?);
    (sequence != 0
        && sequence != u32::MAX
        && state != 3
        && state != 4
        && stored_crc == ota_crc(sequence))
    .then_some(sequence)
}

fn ota_record(sequence: u32) -> [u8; 32] {
    let mut bytes = [0xff; 32];
    bytes[..4].copy_from_slice(&sequence.to_le_bytes());
    bytes[28..].copy_from_slice(&ota_crc(sequence).to_le_bytes());
    bytes
}

fn ota_crc(sequence: u32) -> u32 {
    let mut crc = 0_u32;
    for byte in sequence.to_le_bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn encode_frame(bytes: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(bytes.len() + 2);
    encoded.push(FRAME_END);
    for byte in bytes {
        match *byte {
            FRAME_END => encoded.extend([FRAME_ESCAPE, ESCAPED_END]),
            FRAME_ESCAPE => encoded.extend([FRAME_ESCAPE, ESCAPED_ESCAPE]),
            value => encoded.push(value),
        }
    }
    encoded.push(FRAME_END);
    encoded
}

fn take_frame(stream: &mut Vec<u8>) -> FlashResult<Option<Vec<u8>>> {
    loop {
        let Some(start) = stream.iter().position(|byte| *byte == FRAME_END) else {
            stream.clear();
            return Ok(None);
        };
        if start > 0 {
            stream.drain(..start);
        }
        let Some(relative_end) = stream[1..].iter().position(|byte| *byte == FRAME_END) else {
            return Ok(None);
        };
        let end = relative_end + 1;
        let escaped = stream[1..end].to_vec();
        stream.drain(..=end);
        if escaped.is_empty() {
            continue;
        }

        let mut decoded = Vec::with_capacity(escaped.len());
        let mut index = 0;
        while index < escaped.len() {
            if escaped[index] != FRAME_ESCAPE {
                decoded.push(escaped[index]);
                index += 1;
                continue;
            }
            if index + 1 >= escaped.len() {
                return Err("The reader returned a truncated serial frame.".into());
            }
            decoded.push(match escaped[index + 1] {
                ESCAPED_END => FRAME_END,
                ESCAPED_ESCAPE => FRAME_ESCAPE,
                _ => return Err("The reader returned an invalid serial frame.".into()),
            });
            index += 2;
        }
        return Ok(Some(decoded));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct MockReader {
        flash: Vec<u8>,
        responses: VecDeque<Vec<u8>>,
        operations: Vec<u8>,
        write_base: u32,
        write_block: usize,
        security_flags: u32,
        bad_digest: bool,
        flash_configured: bool,
    }

    impl MockReader {
        fn unlocked() -> Self {
            let mut reader = Self {
                flash: vec![0xff; 0xd0_0000],
                responses: VecDeque::new(),
                operations: Vec::new(),
                write_base: 0,
                write_block: 0,
                security_flags: 0,
                bad_digest: false,
                flash_configured: false,
            };
            reader.partition(0, 0x10, 0x1_0000, 0x64_0000);
            reader.partition(0, 0x11, 0x65_0000, 0x64_0000);
            reader.partition(1, 0, 0xe000, 0x2000);
            reader.finish_partition_table();
            reader.flash[0xe000..0xe020].copy_from_slice(&ota_record(1));
            reader.flash[0x1_0000..0x1_0800].copy_from_slice(&image(0x800));
            reader
        }

        fn partition(&mut self, kind: u8, subtype: u8, offset: u32, size: u32) {
            let start = PARTITION_TABLE_OFFSET as usize
                + self.flash[PARTITION_TABLE_OFFSET as usize..]
                    .chunks_exact(32)
                    .position(|entry| entry.iter().all(|byte| *byte == 0xff))
                    .unwrap()
                    * 32;
            let entry = &mut self.flash[start..start + 32];
            entry[0..4].copy_from_slice(&[0xaa, 0x50, kind, subtype]);
            entry[4..8].copy_from_slice(&offset.to_le_bytes());
            entry[8..12].copy_from_slice(&size.to_le_bytes());
            entry[12..18].copy_from_slice(b"mocked");
            entry[28..32].fill(0);
        }

        fn finish_partition_table(&mut self) {
            let table_start = PARTITION_TABLE_OFFSET as usize;
            let marker = table_start
                + self.flash[table_start..]
                    .chunks_exact(32)
                    .position(|entry| entry.iter().all(|byte| *byte == 0xff))
                    .unwrap()
                    * 32;
            let digest = Md5::digest(&self.flash[table_start..marker]);
            self.flash[marker..marker + 2].copy_from_slice(&0xebeb_u16.to_le_bytes());
            self.flash[marker + 16..marker + 32].copy_from_slice(&digest);
        }

        fn queue_response(&mut self, operation: u8, data: &[u8]) {
            let mut packet = Vec::with_capacity(12 + data.len());
            packet.extend([1, operation]);
            packet.extend(((data.len() + 4) as u16).to_le_bytes());
            packet.extend([0; 4]);
            packet.extend(data);
            packet.extend([0; 4]);
            let encoded = encode_frame(&packet);
            let split = encoded.len() / 2;
            self.responses.push_back(encoded[..split].to_vec());
            self.responses.push_back(encoded[split..].to_vec());
        }

        fn handle(&mut self, packet: &[u8]) -> FlashResult<Vec<u8>> {
            if packet.len() < 8 {
                return Err("mock received a short command".into());
            }
            let operation = packet[1];
            self.operations.push(operation);
            let payload = &packet[8..];
            let declared = u16::from_le_bytes(packet[2..4].try_into().unwrap()) as usize;
            if declared != payload.len() {
                return Err("mock received an invalid payload length".into());
            }
            if operation == FLASH_DATA {
                let checksum = u32::from_le_bytes(packet[4..8].try_into().unwrap());
                let expected = payload[16..]
                    .iter()
                    .fold(0xef_u8, |value, byte| value ^ byte);
                if checksum != u32::from(expected) {
                    return Err("mock received an invalid flash checksum".into());
                }
            }
            let response = match operation {
                SYNC | ATTACH_FLASH | WRITE_REGISTER => Vec::new(),
                SECURITY_INFO => {
                    let mut data = vec![0; 20];
                    data[..4].copy_from_slice(&self.security_flags.to_le_bytes());
                    data[12..16].copy_from_slice(&ESP32_C3.to_le_bytes());
                    data[16..20].copy_from_slice(&3u32.to_le_bytes());
                    data
                }
                READ_FLASH => {
                    let offset = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
                    let count = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                    let mut data = vec![0xff; 64];
                    data[..count].copy_from_slice(&self.flash[offset..offset + count]);
                    data
                }
                SET_FLASH_PARAMETERS => {
                    if payload != flash_parameters() {
                        return Err("mock received invalid flash parameters".into());
                    }
                    self.flash_configured = true;
                    Vec::new()
                }
                FLASH_BEGIN => {
                    if !self.flash_configured {
                        return Err("mock flash parameters were not configured".into());
                    }
                    let erase = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
                    self.write_block =
                        u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
                    self.write_base = u32::from_le_bytes(payload[12..16].try_into().unwrap());
                    let start = self.write_base as usize;
                    self.flash[start..start + erase].fill(0xff);
                    Vec::new()
                }
                FLASH_DATA => {
                    let count = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
                    let sequence = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                    let start = self.write_base as usize + sequence * self.write_block;
                    self.flash[start..start + count].copy_from_slice(&payload[16..16 + count]);
                    Vec::new()
                }
                FLASH_MD5 => {
                    let offset = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
                    let size = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                    if self.bad_digest {
                        b"00000000000000000000000000000000".to_vec()
                    } else {
                        format!("{:x}", Md5::digest(&self.flash[offset..offset + size]))
                            .into_bytes()
                    }
                }
                _ => {
                    return Err(format!(
                        "mock does not implement operation 0x{operation:02x}"
                    ))
                }
            };
            self.queue_response(operation, &response);
            Ok(Vec::new())
        }
    }

    impl SerialChannel for MockReader {
        async fn write(&mut self, bytes: &[u8]) -> FlashResult<()> {
            let mut stream = bytes.to_vec();
            let packet = take_frame(&mut stream)?.ok_or("mock received no serial frame")?;
            self.handle(&packet)?;
            Ok(())
        }

        async fn read(&mut self, _timeout_ms: u32) -> FlashResult<Vec<u8>> {
            self.responses
                .pop_front()
                .ok_or_else(|| "mock has no response".into())
        }
    }

    fn image(size: usize) -> Vec<u8> {
        let mut image = vec![0x5a; size];
        image[0] = 0xe9;
        image[1] = 5;
        image[12..14].copy_from_slice(&(ESP32_C3 as u16).to_le_bytes());
        image[15..17].fill(0);
        image[17..19].copy_from_slice(&u16::MAX.to_le_bytes());
        image
    }

    #[test]
    fn download_mode_keeps_boot_strap_low_while_reset_is_released() {
        assert_eq!(
            DOWNLOAD_MODE_SIGNALS,
            [
                (false, false, 100),
                (true, false, 100),
                (true, true, 0),
                (false, true, 100),
                (false, false, 0),
            ]
        );
    }

    #[tokio::test]
    async fn mock_flash_preserves_the_running_slot_until_verification() {
        assert_eq!(ota_crc(1), 0x4743_989a);
        assert_eq!(ota_crc(2), 0x55f6_3774);
        assert_eq!(operation_timeout(6_400_000, 30_000), 192_000);
        let mut session = RomSession::new(MockReader::unlocked());
        let plan = session.inspect().await.unwrap();
        assert_eq!(plan.slot_name(), "recovery slot B");
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        let original = session.channel.flash[0x1_0000..0x1_0800].to_vec();
        let firmware = image(WRITE_BLOCK_SIZE + 37);

        session.install(&plan, &firmware, |_| {}).await.unwrap();

        let configured = session
            .channel
            .operations
            .iter()
            .position(|operation| *operation == SET_FLASH_PARAMETERS)
            .unwrap();
        let erase = session
            .channel
            .operations
            .iter()
            .position(|operation| *operation == FLASH_BEGIN)
            .unwrap();
        assert!(configured < erase);

        assert_eq!(
            &session.channel.flash[0x65_0000..0x65_0000 + firmware.len()],
            firmware.as_slice()
        );
        assert_eq!(&session.channel.flash[0x1_0000..0x1_0800], original);
        assert_eq!(
            ota_sequence(&session.channel.flash[0xf000..0xf020]),
            Some(2)
        );
    }

    #[tokio::test]
    async fn mock_verification_failure_does_not_switch_boot_slots() {
        let mut session = RomSession::new(MockReader::unlocked());
        let plan = session.inspect().await.unwrap();
        let original_metadata = session.channel.flash[0xe000..0x1_0000].to_vec();
        session.channel.bad_digest = true;

        let error = session
            .install(&plan, &image(80), |_| {})
            .await
            .unwrap_err();

        assert!(error.contains("previous firmware is still selected"));
        assert_eq!(&session.channel.flash[0xe000..0x1_0000], original_metadata);
    }

    #[tokio::test]
    async fn mock_locked_reader_is_rejected_before_any_flash_command() {
        let mut reader = MockReader::unlocked();
        reader.security_flags = 1;
        let mut session = RomSession::new(reader);

        let error = session.inspect().await.unwrap_err();

        assert!(error.contains("USB-locked"));
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }

    #[tokio::test]
    async fn mock_corrupt_partition_table_is_rejected_before_writing() {
        let mut reader = MockReader::unlocked();
        reader.flash[PARTITION_TABLE_OFFSET as usize + 5] ^= 1;
        let mut session = RomSession::new(reader);

        let error = session.inspect().await.unwrap_err();

        assert!(error.contains("partition table checksum"));
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    }

    #[tokio::test]
    async fn mock_invalid_selected_app_is_rejected_before_writing() {
        let mut reader = MockReader::unlocked();
        reader.flash[0x1_0000] = 0;
        let mut session = RomSession::new(reader);

        let error = session.inspect().await.unwrap_err();

        assert!(error.contains("selected boot slot"));
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    }
}
