use std::collections::VecDeque;

use md5::{Digest, Md5};

use crate::{
    device::ESP32_C3,
    layout::{ota_crc, ota_record, ota_sequence, PARTITION_TABLE_OFFSET},
    rom::{
        flash_parameters, operation_timeout, ATTACH_FLASH, FLASH_BEGIN, FLASH_DATA, FLASH_MD5,
        READ_FLASH, SECURITY_INFO, SET_FLASH_PARAMETERS, SYNC, WRITE_BLOCK_SIZE, WRITE_REGISTER,
    },
    slip::{encode_frame, take_frame},
    FlashResult, RomSession, SerialChannel, DOWNLOAD_MODE_SIGNALS,
};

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
                self.write_block = u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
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
                    format!("{:x}", Md5::digest(&self.flash[offset..offset + size])).into_bytes()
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
    assert_eq!(plan.destination.offset, 0x65_0000);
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

#[test]
fn production_rust_modules_stay_under_250_lines() {
    let mut directories = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && path.file_name().is_none_or(|name| name != "tests.rs")
            {
                let lines = std::fs::read_to_string(&path).unwrap().lines().count();
                assert!(lines < 250, "{} has {lines} lines", path.display());
            }
        }
    }
}
