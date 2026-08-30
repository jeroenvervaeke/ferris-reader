use std::{cell::Cell, collections::VecDeque, rc::Rc};

use md5::{Digest, Md5};
use sha2::Sha256;

use crate::{
    bootloader,
    device::{
        bind_release_identity, validate_image, validate_release_identity, ImageIdentity, ESP32_C3,
    },
    identity::{
        matches_expected, parse_status_identity, query_identity, FirmwareIdentity,
        IDENTITY_BUDGET_MS,
    },
    layout::{
        legacy_ota_record, ota_crc, ota_record, parse_ota_record, parse_ota_records,
        parse_stock_ota_records, OtaRecord, PartitionLayout, OTA_CRC_OFFSET, OTA_NEW,
        OTA_PENDING_VERIFY, OTA_VALID, PARTITION_TABLE_OFFSET, PARTITION_TABLE_SIZE, SECTOR_SIZE,
    },
    rom::{
        flash_parameters, operation_timeout, ATTACH_FLASH, FLASH_BEGIN, FLASH_DATA, FLASH_MD5,
        READ_FLASH, READ_REGISTER, SECURITY_INFO, SET_FLASH_PARAMETERS, SYNC, WRITE_BLOCK_SIZE,
        WRITE_REGISTER,
    },
    slip::{encode_frame, take_frame},
    BootProof, ConfirmationPlan, FlashRegion, FlashResult, InstallPlan, RecoveryAction,
    RetryInspection, RomSession, SerialChannel, DOWNLOAD_MODE_SIGNALS, READ_TIMEOUT,
};

const MOCK_SPI_BASE: u32 = 0x6000_2000;
const MOCK_SPI_ADDRESS: u32 = MOCK_SPI_BASE + 0x04;
const MOCK_SPI_USER: u32 = MOCK_SPI_BASE + 0x18;
const MOCK_SPI_USER1: u32 = MOCK_SPI_BASE + 0x1c;
const MOCK_SPI_USER2: u32 = MOCK_SPI_BASE + 0x20;
const MOCK_SPI_MOSI_LENGTH: u32 = MOCK_SPI_BASE + 0x24;
const MOCK_SPI_MISO_LENGTH: u32 = MOCK_SPI_BASE + 0x28;
const MOCK_SPI_WORD0: u32 = MOCK_SPI_BASE + 0x58;
const MOCK_SPI_ADDRESS_SAVED: u32 = 0x0012_3456;
const MOCK_SPI_USER_SAVED: u32 = 0xa5a5_0001;
const MOCK_SPI_USER1_SAVED: u32 = 0xd7d7_0003;
const MOCK_SPI_USER2_SAVED: u32 = 0xb6b6_0002;
const MOCK_SPI_MOSI_LENGTH_SAVED: u32 = 0x0000_001f;
const MOCK_SPI_MISO_LENGTH_SAVED: u32 = 0x0000_003f;
const MOCK_SPI_WORD0_SAVED: u32 = 0xcafe_babe;
const MOCK_EFUSE_BLOCK1_WORD3: u32 = 0x6000_8844 + 0x0c;
const MOCK_EFUSE_BLOCK1_WORD5: u32 = 0x6000_8844 + 0x14;
const PARTITION_ENTRY_SIZE: usize = 32;
const PARTITION_COUNT: usize = 6;

fn partition_entry(index: usize) -> std::ops::Range<usize> {
    let start = PARTITION_TABLE_OFFSET as usize + index * PARTITION_ENTRY_SIZE;
    start..start + PARTITION_ENTRY_SIZE
}

#[test]
fn status_identity_requires_the_exact_ordered_health_ack() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let image_id = "89abcdef".repeat(8);
    let log = format!(
        "booting\r\n[DBG] status activity=legacy\nnoise\n[DBG] status firmware_version=1.2.3 commit={commit} image_id={image_id} activity=Library\r\n[DBG] status complete\nmore\n"
    );

    let identity = parse_status_identity(log.as_bytes()).unwrap().unwrap();

    assert_eq!(identity.firmware_version, "1.2.3");
    assert_eq!(identity.commit, commit);
    assert_eq!(identity.image_id, image_id);
}

#[test]
fn identity_without_ack_and_partial_ack_do_not_pass() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let image_id = "89abcdef".repeat(8);
    let identity = format!(
        "[DBG] status firmware_version=1.2.3 commit={commit} image_id={image_id} activity=Library\n"
    );

    assert_eq!(parse_status_identity(identity.as_bytes()).unwrap(), None);
    assert_eq!(
        parse_status_identity(format!("{identity}[DBG] status complete").as_bytes()).unwrap(),
        None
    );
}

#[test]
fn stale_or_out_of_order_ack_does_not_pass() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let image_id = "89abcdef".repeat(8);
    let identity = format!(
        "[DBG] status firmware_version=1.2.3 commit={commit} image_id={image_id} activity=Library\n"
    );

    assert_eq!(
        parse_status_identity(format!("[DBG] status complete\n{identity}").as_bytes()).unwrap(),
        None
    );
    assert_eq!(
        parse_status_identity(
            format!("{identity}unrelated complete line\n[DBG] status complete\n").as_bytes()
        )
        .unwrap(),
        None
    );
}

#[test]
fn status_identity_waits_for_a_complete_identity_line() {
    let partial = b"noise\n[DBG] status firmware_version=1.2.3 commit=0123";
    assert_eq!(parse_status_identity(partial).unwrap(), None);
    assert_eq!(
        parse_status_identity(b"ordinary boot noise\n").unwrap(),
        None
    );
}

#[test]
fn malformed_or_truncated_status_identity_is_rejected() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let image_id = "89abcdef".repeat(8);
    for line in [
        format!("[DBG] status firmware_version= commit={commit} image_id={image_id} app=x\n"),
        format!(
            "[DBG] status firmware_version=1.2.3 commit={} image_id={image_id} app=x\n",
            &commit[..39]
        ),
        format!(
            "[DBG] status firmware_version=1.2.3 commit={} image_id={image_id} app=x\n",
            commit.to_ascii_uppercase()
        ),
        format!(
            "[DBG] status firmware_version=1.2.3 commit={commit} image_id={} app=x\n",
            &image_id[..63]
        ),
        format!(
            "[DBG] status firmware_version=1.2.3 commit={commit} image_id={} app=x\n",
            image_id.to_ascii_uppercase()
        ),
        format!("[DBG] status firmware_version=1.2.3 commit={commit} image_id={image_id}\n"),
    ] {
        assert!(parse_status_identity(line.as_bytes()).is_err(), "{line}");
    }
}

#[test]
fn runtime_identity_matching_is_exact() {
    let identity = FirmwareIdentity {
        firmware_version: "1.2.3".into(),
        commit: "ab".repeat(20),
        image_id: "cd".repeat(32),
    };

    assert!(matches_expected(
        &identity,
        "1.2.3",
        &"ab".repeat(20),
        &"cd".repeat(32),
    ));
    assert!(!matches_expected(
        &identity,
        "1.2.4",
        &"ab".repeat(20),
        &"cd".repeat(32),
    ));
    assert!(!matches_expected(
        &identity,
        "1.2.3",
        &"Ab".repeat(20),
        &"cd".repeat(32),
    ));
    assert!(!matches_expected(
        &identity,
        "1.2.3",
        &"ab".repeat(20),
        &"Cd".repeat(32),
    ));
}

struct MockReader {
    flash: Vec<u8>,
    responses: VecDeque<Vec<u8>>,
    operations: Vec<u8>,
    write_base: u32,
    write_block: usize,
    security_flags: u32,
    bad_digest: bool,
    malformed_digest: bool,
    flash_configured: bool,
    capacity_code: u8,
    spi_command: u32,
    spi_command_stuck: bool,
    spi_target_stuck: bool,
    spi_trigger_count: usize,
    stuck_spi_trigger: Option<usize>,
    lost_spi_trigger_response: Option<usize>,
    fail_spi_command_read: bool,
    spi_address: u32,
    spi_user: u32,
    spi_user1: u32,
    spi_user2: u32,
    spi_mosi_length: u32,
    spi_miso_length: u32,
    spi_word0: u32,
    spi_write_enabled: bool,
    fail_spi_opcode: Option<u8>,
    fail_spi_setup_opcode: Option<u8>,
    crc_program_bits: Option<usize>,
    partial_flash_data: Option<(usize, usize)>,
    eco_version: u32,
    efuse_word3: u32,
    efuse_word5: u32,
    retained_boot: [u32; bootloader::RETAINED_WORDS],
    clear_health_after_digest: bool,
    fail_after: Option<(u8, usize)>,
    flash_begins: Vec<u32>,
    register_reads: Vec<u32>,
    register_read_values: Vec<(u32, u32)>,
    register_writes: Vec<(u32, u32)>,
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
            malformed_digest: false,
            flash_configured: false,
            capacity_code: 0x18,
            spi_command: 0,
            spi_command_stuck: false,
            spi_target_stuck: false,
            spi_trigger_count: 0,
            stuck_spi_trigger: None,
            lost_spi_trigger_response: None,
            fail_spi_command_read: false,
            spi_address: MOCK_SPI_ADDRESS_SAVED,
            spi_user: MOCK_SPI_USER_SAVED,
            spi_user1: MOCK_SPI_USER1_SAVED,
            spi_user2: MOCK_SPI_USER2_SAVED,
            spi_mosi_length: MOCK_SPI_MOSI_LENGTH_SAVED,
            spi_miso_length: MOCK_SPI_MISO_LENGTH_SAVED,
            spi_word0: MOCK_SPI_WORD0_SAVED,
            spi_write_enabled: false,
            fail_spi_opcode: None,
            fail_spi_setup_opcode: None,
            crc_program_bits: None,
            partial_flash_data: None,
            eco_version: 3,
            efuse_word3: 3 << 18,
            efuse_word5: 0,
            retained_boot: [0; bootloader::RETAINED_WORDS],
            clear_health_after_digest: false,
            fail_after: None,
            flash_begins: Vec::new(),
            register_reads: Vec::new(),
            register_read_values: Vec::new(),
            register_writes: Vec::new(),
        };
        reader.flash[..bootloader::LENGTH].copy_from_slice(include_bytes!(
            "../../../firmware/bootloader/ferris-bootloader.bin"
        ));
        reader.partition("nvs", 1, 2, 0x9000, 0x5000);
        reader.partition("otadata", 1, 0, 0xe000, 0x2000);
        reader.partition("app0", 0, 0x10, 0x1_0000, 0x64_0000);
        reader.partition("app1", 0, 0x11, 0x65_0000, 0x64_0000);
        reader.partition("spiffs", 1, 0x82, 0xc9_0000, 0x36_0000);
        reader.partition("coredump", 1, 3, 0xff_0000, 0x1_0000);
        reader.finish_partition_table();
        reader.flash[0xe000..0xe020].copy_from_slice(&ota_record(1, OTA_VALID));
        reader.flash[0x1_0000..0x1_0800].copy_from_slice(&image(0x800));
        reader.set_booted(0x1_0000, 0x64_0000);
        reader
    }

    fn set_booted(&mut self, offset: u32, size: u32) {
        self.retained_boot = [offset, size, 1, 0, 0];
        self.seal_booted();
    }

    fn set_healthy(&mut self, healthy: bool) {
        self.retained_boot[3] = if healthy {
            bootloader::HEALTH_MARKER
        } else {
            0
        };
    }

    fn seal_booted(&mut self) {
        let mut protected = [0; 12];
        for (bytes, word) in protected
            .chunks_exact_mut(4)
            .zip(self.retained_boot[..3].iter())
        {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        self.retained_boot[4] = bootloader::crc32(&protected);
    }

    fn set_chip_revision(&mut self, major: u8, minor: u8) {
        assert!(major < 4 && minor < 16);
        self.efuse_word3 = u32::from(minor & 0x7) << 18;
        self.efuse_word5 = u32::from(minor >> 3) << 23 | u32::from(major) << 24;
    }

    fn partition(&mut self, label: &str, kind: u8, subtype: u8, offset: u32, size: u32) {
        let start = PARTITION_TABLE_OFFSET as usize
            + self.flash[PARTITION_TABLE_OFFSET as usize..]
                .chunks_exact(32)
                .position(|entry| entry.iter().all(|byte| *byte == 0xff))
                .unwrap()
                * 32;
        let entry = &mut self.flash[start..start + 32];
        entry.fill(0);
        entry[0..4].copy_from_slice(&[0xaa, 0x50, kind, subtype]);
        entry[4..8].copy_from_slice(&offset.to_le_bytes());
        entry[8..12].copy_from_slice(&size.to_le_bytes());
        entry[12..12 + label.len()].copy_from_slice(label.as_bytes());
    }

    fn finish_partition_table(&mut self) {
        let table_start = PARTITION_TABLE_OFFSET as usize;
        let marker = table_start
            + self.flash[table_start..]
                .chunks_exact(32)
                .position(|entry| {
                    entry.iter().all(|byte| *byte == 0xff) || entry[..2] == 0xebeb_u16.to_le_bytes()
                })
                .unwrap()
                * 32;
        let digest = Md5::digest(&self.flash[table_start..marker]);
        self.flash[marker..marker + 32].fill(0xff);
        self.flash[marker..marker + 2].copy_from_slice(&0xebeb_u16.to_le_bytes());
        self.flash[marker + 16..marker + 32].copy_from_slice(&digest);
    }

    fn queue_response(&mut self, operation: u8, data: &[u8], value: u32) {
        let mut packet = Vec::with_capacity(12 + data.len());
        packet.extend([1, operation]);
        packet.extend(((data.len() + 4) as u16).to_le_bytes());
        packet.extend(value.to_le_bytes());
        packet.extend(data);
        packet.extend([0; 4]);
        let encoded = encode_frame(&packet);
        let split = encoded.len() / 2;
        self.responses.push_back(encoded[..split].to_vec());
        self.responses.push_back(encoded[split..].to_vec());
    }

    fn write_register(&mut self, payload: &[u8]) -> FlashResult<()> {
        let address = u32::from_le_bytes(payload[..4].try_into().unwrap());
        let value = u32::from_le_bytes(payload[4..8].try_into().unwrap());
        self.register_writes.push((address, value));
        match address {
            MOCK_SPI_BASE => {
                self.start_spi_transaction(value)?;
            }
            MOCK_SPI_ADDRESS => {
                self.spi_address = value;
                let opcode = self.spi_user2 as u8;
                if self.fail_spi_setup_opcode == Some(opcode) {
                    self.fail_spi_setup_opcode = None;
                    return Err(format!("mock rejected SPI setup for opcode 0x{opcode:02x}"));
                }
            }
            MOCK_SPI_USER => self.spi_user = value,
            MOCK_SPI_USER1 => self.spi_user1 = value,
            MOCK_SPI_USER2 => self.spi_user2 = value,
            MOCK_SPI_MOSI_LENGTH => self.spi_mosi_length = value,
            MOCK_SPI_MISO_LENGTH => self.spi_miso_length = value,
            MOCK_SPI_WORD0 => self.spi_word0 = value,
            _ => {}
        }
        Ok(())
    }

    fn start_spi_transaction(&mut self, trigger: u32) -> FlashResult<()> {
        let occurrence = self.spi_trigger_count;
        self.spi_trigger_count += 1;
        let opcode = self.spi_user2 as u8;
        if self.fail_spi_opcode == Some(opcode) {
            self.fail_spi_opcode = None;
            return Err(format!("mock rejected SPI opcode 0x{opcode:02x}"));
        }
        let no_data = self.spi_user1 == 0 && self.spi_mosi_length == 0 && self.spi_address == 0;
        match opcode {
            0x9f => {
                if trigger != 1 << 18
                    || self.spi_user != (1 << 31) | (1 << 28)
                    || self.spi_miso_length != 23
                    || self.spi_word0 != 0
                {
                    return Err("mock received an invalid JEDEC command sequence".into());
                }
                self.spi_word0 = u32::from_le_bytes([0xef, 0x40, self.capacity_code, 0]);
            }
            0x05 => {
                if trigger != 1 << 18
                    || !no_data
                    || self.spi_user != (1 << 31) | (1 << 28)
                    || self.spi_miso_length != 7
                {
                    return Err("mock received an invalid status command".into());
                }
                self.spi_word0 = u32::from(self.spi_write_enabled) << 1;
            }
            0x06 | 0x04 => {
                if trigger != 1 << 18
                    || !no_data
                    || self.spi_user != 1 << 31
                    || self.spi_miso_length != 0
                {
                    return Err("mock received an invalid write-enable command".into());
                }
                self.spi_write_enabled = opcode == 0x06;
            }
            0x02 => {
                if trigger != (1 << 18) | (1 << 17)
                    || self.spi_user != (1 << 31) | (1 << 30) | (1 << 27)
                    || self.spi_user1 != 23 << 26
                    || self.spi_mosi_length != 31
                    || self.spi_miso_length != 0
                    || !self.spi_write_enabled
                {
                    return Err("mock received an invalid page-program command".into());
                }
                self.program_crc_bits()?;
                self.spi_write_enabled = false;
            }
            _ => return Err(format!("mock received unknown SPI opcode 0x{opcode:02x}")),
        }
        self.spi_command = trigger;
        self.spi_target_stuck = self.stuck_spi_trigger == Some(occurrence);
        if self.lost_spi_trigger_response == Some(occurrence) {
            return Err(format!(
                "mock lost SPI trigger response at occurrence {occurrence}"
            ));
        }
        Ok(())
    }

    fn program_crc_bits(&mut self) -> FlashResult<()> {
        let limit = self.crc_program_bits.take();
        let mut programmed = 0;
        let start = self.spi_address as usize;
        for (index, desired) in self.spi_word0.to_le_bytes().into_iter().enumerate() {
            for bit in 0..8 {
                if desired & (1 << bit) == 0 {
                    if limit == Some(programmed) {
                        self.spi_write_enabled = false;
                        return Err("mock power loss during CRC commit".into());
                    }
                    self.flash[start + index] &= !(1 << bit);
                    programmed += 1;
                }
            }
        }
        Ok(())
    }

    fn read_register(&mut self, payload: &[u8]) -> FlashResult<u32> {
        let address = u32::from_le_bytes(payload.try_into().unwrap());
        self.register_reads.push(address);
        let value = match address {
            MOCK_SPI_BASE => {
                if self.fail_spi_command_read {
                    self.fail_spi_command_read = false;
                    return Err("mock lost SPI command status".into());
                }
                let command = self.spi_command;
                if !self.spi_command_stuck && !self.spi_target_stuck {
                    self.spi_command = 0;
                    self.spi_target_stuck = false;
                }
                command
            }
            MOCK_SPI_ADDRESS => self.spi_address,
            MOCK_SPI_USER => self.spi_user,
            MOCK_SPI_USER1 => self.spi_user1,
            MOCK_SPI_USER2 => self.spi_user2,
            MOCK_SPI_MOSI_LENGTH => self.spi_mosi_length,
            MOCK_SPI_MISO_LENGTH => self.spi_miso_length,
            MOCK_SPI_WORD0 => self.spi_word0,
            MOCK_EFUSE_BLOCK1_WORD3 => self.efuse_word3,
            MOCK_EFUSE_BLOCK1_WORD5 => self.efuse_word5,
            address
                if (bootloader::RETAINED_BASE
                    ..bootloader::RETAINED_BASE + bootloader::RETAINED_WORDS as u32 * 4)
                    .contains(&address) =>
            {
                self.retained_boot[((address - bootloader::RETAINED_BASE) / 4) as usize]
            }
            _ => return Err("mock received an unknown register read".into()),
        };
        self.register_read_values.push((address, value));
        Ok(value)
    }

    fn handle(&mut self, packet: &[u8]) -> FlashResult<Vec<u8>> {
        if packet.len() < 8 {
            return Err("mock received a short command".into());
        }
        let operation = packet[1];
        let occurrence = self
            .operations
            .iter()
            .filter(|candidate| **candidate == operation)
            .count();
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
        let mut response_value = 0;
        let response = match operation {
            SYNC | ATTACH_FLASH => Vec::new(),
            WRITE_REGISTER => {
                self.write_register(payload)?;
                Vec::new()
            }
            READ_REGISTER => {
                response_value = self.read_register(payload)?;
                Vec::new()
            }
            SECURITY_INFO => {
                let mut data = vec![0; 20];
                data[..4].copy_from_slice(&self.security_flags.to_le_bytes());
                data[12..16].copy_from_slice(&ESP32_C3.to_le_bytes());
                data[16..20].copy_from_slice(&self.eco_version.to_le_bytes());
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
                self.flash_begins.push(self.write_base);
                let start = self.write_base as usize;
                self.flash[start..start + erase].fill(0xff);
                Vec::new()
            }
            FLASH_DATA => {
                let count = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
                let sequence = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                let start = self.write_base as usize + sequence * self.write_block;
                let limit = self
                    .partial_flash_data
                    .filter(|(target, _)| *target == occurrence)
                    .map_or(count, |(_, limit)| limit.min(count));
                for (stored, desired) in self.flash[start..start + limit]
                    .iter_mut()
                    .zip(&payload[16..16 + limit])
                {
                    *stored &= *desired;
                }
                if limit != count {
                    self.partial_flash_data = None;
                    return Err("mock power loss during flash payload".into());
                }
                Vec::new()
            }
            FLASH_MD5 => {
                let offset = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
                let size = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                let digest = if self.malformed_digest {
                    b"not-an-md5".to_vec()
                } else if self.bad_digest {
                    b"00000000000000000000000000000000".to_vec()
                } else {
                    format!("{:x}", Md5::digest(&self.flash[offset..offset + size])).into_bytes()
                };
                if self.clear_health_after_digest {
                    self.set_healthy(false);
                }
                digest
            }
            _ => {
                return Err(format!(
                    "mock does not implement operation 0x{operation:02x}"
                ))
            }
        };
        if self.fail_after == Some((operation, occurrence)) {
            return Err(format!(
                "mock injected failure after operation 0x{operation:02x} occurrence {occurrence}"
            ));
        }
        self.queue_response(operation, &response, response_value);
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

fn image(minimum_size: usize) -> Vec<u8> {
    let size = minimum_size.max(336).div_ceil(16) * 16;
    let checksum_end = size - 32;
    let executable_length = checksum_end - 300;
    let mut image = vec![0; size];
    image[0] = 0xe9;
    image[1] = 2;
    image[4..8].copy_from_slice(&0x4200_0128_u32.to_le_bytes());
    image[12..14].copy_from_slice(&(ESP32_C3 as u16).to_le_bytes());
    image[15..17].fill(0);
    image[17..19].copy_from_slice(&u16::MAX.to_le_bytes());
    image[23] = 1;
    image[24..28].copy_from_slice(&0x3c00_0020_u32.to_le_bytes());
    image[28..32].copy_from_slice(&256_u32.to_le_bytes());
    image[32..288].fill(0);
    image[32..36].copy_from_slice(&0xabcd_5432_u32.to_le_bytes());
    image[48..53].copy_from_slice(b"1.2.3");
    image[80..95].copy_from_slice(b"ferris-firmware");
    for (index, byte) in image[176..208].iter_mut().enumerate() {
        *byte = index as u8 + 1;
    }
    image[288..292].copy_from_slice(&0x4200_0128_u32.to_le_bytes());
    image[292..296].copy_from_slice(&(executable_length as u32).to_le_bytes());
    image[296..296 + executable_length].fill(0xa5);
    let checksum = image[32..288]
        .iter()
        .chain(&image[296..296 + executable_length])
        .fold(0xef_u8, |value, byte| value ^ byte);
    image[checksum_end - 1] = checksum;
    let digest = Sha256::digest(&image[..checksum_end]);
    image[checksum_end..].copy_from_slice(&digest);
    image
}

fn image_for_revisions(minimum: u16, maximum: u16) -> Vec<u8> {
    let mut firmware = image(512);
    firmware[15..17].copy_from_slice(&minimum.to_le_bytes());
    firmware[17..19].copy_from_slice(&maximum.to_le_bytes());
    reseal_image(&mut firmware);
    firmware
}

fn reseal_image(firmware: &mut [u8]) {
    let mut cursor = 24;
    let mut checksum = 0xef_u8;
    for _ in 0..firmware[1] {
        let length = u32::from_le_bytes(firmware[cursor + 4..cursor + 8].try_into().unwrap());
        let start = cursor + 8;
        cursor = start + length as usize;
        checksum = firmware[start..cursor]
            .iter()
            .fold(checksum, |value, byte| value ^ byte);
    }
    let checksum_end = (cursor + 16) & !15;
    firmware[checksum_end - 1] = checksum;
    let digest = Sha256::digest(&firmware[..checksum_end]);
    firmware[checksum_end..].copy_from_slice(&digest);
}

fn unconfirmed_reader(state: u32, firmware: &[u8]) -> MockReader {
    let mut reader = MockReader::unlocked();
    reader.flash[0xf000..0xf020].copy_from_slice(&ota_record(2, state));
    reader.flash[0x65_0000..0x65_0000 + firmware.len()].copy_from_slice(firmware);
    reader.set_booted(0x65_0000, 0x64_0000);
    reader.set_healthy(true);
    reader
}

async fn retry_plan(session: &mut RomSession<MockReader>) -> ConfirmationPlan {
    match session.inspect_for_retry().await.unwrap() {
        RecoveryAction::Confirm(plan) => plan,
        RecoveryAction::Install(_) => panic!("expected an OTA confirmation plan"),
    }
}

async fn rejected_before_erase(firmware: Vec<u8>) {
    let mut session = RomSession::new(MockReader::unlocked());
    let plan = session.inspect().await.unwrap();

    assert!(session.install(&plan, &firmware, |_| {}).await.is_err());
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

async fn rejected_with(firmware: Vec<u8>, message: &str) {
    let mut session = RomSession::new(MockReader::unlocked());
    let plan = session.inspect().await.unwrap();

    let error = session.install(&plan, &firmware, |_| {}).await.unwrap_err();
    assert!(error.contains(message), "{error}");
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

fn rollback_snapshot(reader: &MockReader) -> (Vec<u8>, Vec<u8>) {
    (
        Md5::digest(&reader.flash[0x1_0000..0x65_0000]).to_vec(),
        reader.flash[0xe000..0xf000].to_vec(),
    )
}

fn assert_rollback_preserved(reader: &MockReader, expected: &(Vec<u8>, Vec<u8>)) {
    let app_digest = Md5::digest(&reader.flash[0x1_0000..0x65_0000]);
    assert_eq!(&app_digest[..], expected.0.as_slice());
    assert_eq!(&reader.flash[0xe000..0xf000], expected.1);
    let record = parse_ota_record(&reader.flash[0xe000..0xe020]).unwrap();
    assert_eq!(record.sequence, 1);
    assert_eq!(record.state, OTA_VALID);
}

#[test]
fn ota_complements_reject_every_monotonic_logical_erase_cut() {
    let original = ota_record(0xa596_3cc3, OTA_NEW);
    assert!(parse_ota_record(&original).is_some());

    for (value_offset, inverse_offset) in [(0, 4), (24, 8)] {
        for bit in 0..32 {
            let value_mask = 1 << (bit % 8);
            let value_index = value_offset + bit / 8;
            let inverse_index = inverse_offset + bit / 8;
            let value_can_erase = original[value_index] & value_mask == 0;
            let inverse_can_erase = original[inverse_index] & value_mask == 0;
            for erase_value in 0..=usize::from(value_can_erase) {
                for erase_inverse in 0..=usize::from(inverse_can_erase) {
                    let mut cut = original;
                    if erase_value == 1 {
                        cut[value_index] |= value_mask;
                    }
                    if erase_inverse == 1 {
                        cut[inverse_index] |= value_mask;
                    }
                    assert_eq!(
                        parse_ota_record(&cut).is_some(),
                        erase_value == 0 && erase_inverse == 0,
                        "logical bit {bit}, value erase {erase_value}, inverse erase {erase_inverse}"
                    );
                }
            }
        }
    }

    for bit in 0..32 {
        let mask = 1 << (bit % 8);
        let index = OTA_CRC_OFFSET + bit / 8;
        if original[index] & mask == 0 {
            let mut cut = original;
            cut[index] |= mask;
            assert_eq!(parse_ota_record(&cut), None, "CRC bit {bit}");
        }
    }
}

#[test]
fn ota_crc_is_invalid_until_every_commit_bit_is_programmed() {
    let final_record = ota_record(2, OTA_VALID);
    let mut staged = final_record;
    staged[OTA_CRC_OFFSET..].fill(0xff);
    assert_eq!(parse_ota_record(&staged), None);

    let required: Vec<_> = (0..32)
        .filter(|bit| final_record[OTA_CRC_OFFSET + bit / 8] & (1 << (bit % 8)) == 0)
        .collect();
    for committed in 0..=required.len() {
        let mut cut = staged;
        for bit in &required[..committed] {
            cut[OTA_CRC_OFFSET + bit / 8] &= !(1 << (bit % 8));
        }
        assert_eq!(
            parse_ota_record(&cut).is_some(),
            committed == required.len(),
            "{committed} of {} required CRC bits",
            required.len()
        );
    }
}

fn foreign_record(previous: [u8; 32], sequence: u32, state: u32) -> [u8; 32] {
    let mut record = previous;
    record[..4].copy_from_slice(&sequence.to_le_bytes());
    record[24..28].copy_from_slice(&state.to_le_bytes());
    record[OTA_CRC_OFFSET..].copy_from_slice(&ota_crc(sequence).to_le_bytes());
    record
}

#[test]
fn contextual_standard_new_bridge_accepts_blank_and_stale_target_labels() {
    let current = ota_record(2, OTA_VALID);
    let blank = foreign_record([u8::MAX; 32], 3, OTA_NEW);
    let stale = foreign_record(ota_record(1, OTA_VALID), 3, OTA_NEW);

    for candidate in [blank, stale] {
        assert_eq!(parse_ota_record(&candidate), None);
        assert_eq!(
            parse_ota_records(&candidate, &current)[0],
            Some(OtaRecord {
                sequence: 3,
                state: OTA_NEW
            })
        );
    }

    let current_bridge = foreign_record(ota_record(2, OTA_PENDING_VERIFY), 2, OTA_VALID);
    assert_eq!(
        parse_ota_records(&stale, &current_bridge)[0]
            .unwrap()
            .sequence,
        3
    );
    let unrelated = ota_record(4, OTA_VALID);
    assert_eq!(parse_ota_records(&stale, &unrelated)[0], None);
}

#[test]
fn contextual_standard_new_requires_a_permanent_sequence_contradiction() {
    let candidate_sequence = 0xffff_fff0;
    let current = ota_record(candidate_sequence - 1, OTA_VALID);

    for inverse_sequence in 0..=0x0f_u32 {
        let mut candidate = foreign_record([u8::MAX; 32], candidate_sequence, OTA_NEW);
        candidate[4..24].fill(0x5a);
        candidate[4..8].copy_from_slice(&inverse_sequence.to_le_bytes());
        assert_eq!(candidate_sequence & inverse_sequence, 0);
        assert_eq!(parse_ota_record(&candidate), None);
        assert_eq!(
            parse_ota_records(&candidate, &current)[0],
            None,
            "inverse label {inverse_sequence:#010x}"
        );
    }

    let strict = ota_record(candidate_sequence, OTA_NEW);
    assert_eq!(
        parse_ota_record(&strict),
        Some(OtaRecord {
            sequence: candidate_sequence,
            state: OTA_NEW
        })
    );
    assert_eq!(
        parse_ota_records(&strict, &current)[0],
        parse_ota_record(&strict)
    );
}

fn assert_contextual_new_cut(
    candidate: &[u8; 32],
    current: &[u8; 32],
    expected_current: OtaRecord,
    context: &str,
) {
    let records = parse_ota_records(candidate, current);
    assert_eq!(records[1], Some(expected_current), "{context}: old slot");
    if let Some(record) = records[0] {
        assert_eq!(
            record,
            OtaRecord {
                sequence: expected_current.sequence + 1,
                state: OTA_NEW
            },
            "{context}: candidate"
        );
        assert_eq!(parse_ota_record(candidate), None, "{context}: strict");
    }
}

fn assert_standard_new_erase_cuts(candidate: [u8; 32], current: [u8; 32], name: &str) {
    let expected_current = OtaRecord {
        sequence: 2,
        state: OTA_VALID,
    };
    assert_eq!(
        parse_ota_records(&candidate, &current)[0],
        Some(OtaRecord {
            sequence: 3,
            state: OTA_NEW
        })
    );

    for byte in 0..candidate.len() {
        for mask in 0..=u8::MAX {
            let mut cut = candidate;
            cut[byte] |= mask;
            assert_contextual_new_cut(
                &cut,
                &current,
                expected_current,
                &format!("{name}: byte {byte}, mask {mask:#04x}"),
            );
        }
    }

    let mut seed = 0x70ad_3e91_u32;
    for sample in 0..4096 {
        let mut cut = candidate;
        for byte in &mut cut {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte |= seed as u8;
        }
        assert_contextual_new_cut(
            &cut,
            &current,
            expected_current,
            &format!("{name}: random mask {sample}"),
        );
    }
}

#[test]
fn accepted_standard_new_erase_cuts_never_select_an_unintended_state() {
    let current = ota_record(2, OTA_VALID);
    assert_standard_new_erase_cuts(
        foreign_record([u8::MAX; 32], 3, OTA_NEW),
        current,
        "blank label",
    );
    assert_standard_new_erase_cuts(
        foreign_record(ota_record(1, OTA_VALID), 3, OTA_NEW),
        current,
        "stale label",
    );
}

#[test]
fn pending_valid_bridge_remains_selectable_while_standard_new_is_normalized() {
    let bridge = foreign_record(ota_record(2, OTA_PENDING_VERIFY), 2, OTA_VALID);
    let intended = foreign_record(ota_record(1, OTA_VALID), 3, OTA_NEW);

    assert_eq!(
        parse_ota_records(&[u8::MAX; 32], &bridge)[1],
        Some(OtaRecord {
            sequence: 2,
            state: OTA_VALID
        })
    );
    for bit in 0..256 {
        let mut cut = intended;
        cut[bit / 8] |= 1 << (bit % 8);
        assert_contextual_new_cut(
            &cut,
            &bridge,
            OtaRecord {
                sequence: 2,
                state: OTA_VALID,
            },
            &format!("bridge current, candidate cut bit {bit}"),
        );
    }
}

#[test]
fn contextual_new_bridge_rejects_sequence_wrap_and_underflow_edges() {
    for (candidate_sequence, other_sequence) in [(u32::MAX, u32::MAX - 1), (0, u32::MAX), (1, 0)] {
        let candidate = foreign_record(ota_record(1, OTA_VALID), candidate_sequence, OTA_NEW);
        let other = ota_record(other_sequence, OTA_VALID);
        assert_eq!(parse_ota_records(&candidate, &other)[0], None);
    }
}

#[test]
fn foreign_new_erase_and_program_cuts_never_select_an_unintended_record() {
    let current = ota_record(2, OTA_VALID);
    let intended = foreign_record(ota_record(1, OTA_VALID), 3, OTA_NEW);

    let required: Vec<_> = (0..256)
        .filter(|bit| intended[bit / 8] & (1 << (bit % 8)) == 0)
        .collect();
    let mut cut = [u8::MAX; 32];
    for bit in required {
        cut[bit / 8] &= !(1 << (bit % 8));
        assert_contextual_new_cut(
            &cut,
            &current,
            OtaRecord {
                sequence: 2,
                state: OTA_VALID,
            },
            &format!("programmed bit {bit}"),
        );
    }
    for bit in (0..256).filter(|bit| {
        matches!(bit / 8, 0..=3 | 24..=31) && intended[bit / 8] & (1 << (bit % 8)) == 0
    }) {
        let mut missing = intended;
        missing[bit / 8] |= 1 << (bit % 8);
        assert_eq!(parse_ota_records(&missing, &current)[0], None);
    }
}

#[test]
fn pending_to_valid_bridge_rejects_every_incomplete_protected_program() {
    let pending = ota_record(2, OTA_PENDING_VERIFY);
    let intended = foreign_record(pending, 2, OTA_VALID);
    assert_eq!(parse_ota_record(&intended), None);
    assert_eq!(
        parse_ota_records(&intended, &[u8::MAX; 32])[0],
        Some(OtaRecord {
            sequence: 2,
            state: OTA_VALID
        })
    );

    for bit in 0..256 {
        let mut erase_cut = pending;
        erase_cut[bit / 8] |= 1 << (bit % 8);
        if let Some(record) = parse_ota_records(&erase_cut, &[u8::MAX; 32])[0] {
            assert_eq!(record, parse_ota_record(&pending).unwrap());
        }
    }
    for bit in (0..256).filter(|bit| intended[bit / 8] & (1 << (bit % 8)) == 0) {
        let mut cut = intended;
        cut[bit / 8] |= 1 << (bit % 8);
        assert_eq!(parse_ota_records(&cut, &[u8::MAX; 32])[0], None);
    }
}

#[test]
fn legacy_and_uncommitted_ota_records_are_rejected() {
    let mut legacy = ota_record(2, OTA_VALID);
    legacy[4..12].fill(0xff);
    assert_eq!(parse_ota_record(&legacy), None);

    let mut staged = ota_record(2, OTA_NEW);
    staged[OTA_CRC_OFFSET..].fill(0xff);
    assert_eq!(parse_ota_record(&staged), None);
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
    assert_eq!(MockReader::unlocked().retained_boot[4], 0x3be4_bee8);
    assert_eq!(operation_timeout(6_400_000, 30_000), 192_000);
    let mut session = RomSession::new(MockReader::unlocked());
    let plan = session.inspect().await.unwrap();
    assert_eq!(plan.destination.offset, 0x65_0000);
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    assert_spi_values_restored(&session.channel);
    let flash_before = session.channel.flash.clone();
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
    assert_eq!(&session.channel.flash[..0xf000], &flash_before[..0xf000]);
    assert_eq!(
        &session.channel.flash[0xf020..0x65_0000],
        &flash_before[0xf020..0x65_0000]
    );
    let activated = parse_ota_record(&session.channel.flash[0xf000..0xf020]).unwrap();
    assert_eq!(activated.sequence, 2);
    assert_eq!(activated.state, OTA_NEW);
    assert_eq!(session.channel.flash_begins, [0x65_0000, 0xf000]);
    assert!(session
        .channel
        .register_writes
        .contains(&(MOCK_SPI_ADDRESS, 0xf000 + OTA_CRC_OFFSET as u32)));
    assert!(session
        .channel
        .register_writes
        .contains(&(MOCK_SPI_BASE, (1 << 18) | (1 << 17))));
    assert_program_spi_restores_attempted(&session.channel);
}

#[tokio::test]
async fn install_rechecks_the_retained_boot_slot_before_erasing() {
    let mut session = RomSession::new(MockReader::unlocked());
    let plan = session.inspect().await.unwrap();
    session.channel.set_booted(0x65_0000, 0x64_0000);
    session.channel.operations.clear();

    let error = session
        .install(&plan, &image(512), |_| {})
        .await
        .unwrap_err();

    assert!(error.contains("unknown boot partition"), "{error}");
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    assert!(!session.channel.operations.contains(&FLASH_DATA));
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
async fn app_erase_and_every_write_fault_preserve_the_bootable_slot() {
    let firmware = image(WRITE_BLOCK_SIZE * 2 + 37);
    let blocks = firmware.len().div_ceil(WRITE_BLOCK_SIZE);
    let boundaries = std::iter::once((FLASH_BEGIN, 0))
        .chain((0..blocks).map(|occurrence| (FLASH_DATA, occurrence)));

    for boundary in boundaries {
        let mut session = RomSession::new(MockReader::unlocked());
        let plan = session.inspect().await.unwrap();
        let rollback = rollback_snapshot(&session.channel);
        let metadata = session.channel.flash[0xe000..0x1_0000].to_vec();
        session.channel.fail_after = Some(boundary);

        let error = session.install(&plan, &firmware, |_| {}).await.unwrap_err();

        assert!(error.contains("injected failure"), "{error}");
        assert_rollback_preserved(&session.channel, &rollback);
        assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
        let mut recovered = RomSession::new(session.into_channel());
        assert_eq!(
            recovered.inspect().await.unwrap().destination.offset,
            0x65_0000
        );
    }
}

#[tokio::test]
async fn activation_erase_and_write_faults_preserve_the_rollback_record() {
    let firmware = image(WRITE_BLOCK_SIZE * 2 + 37);
    let blocks = firmware.len().div_ceil(WRITE_BLOCK_SIZE);

    for boundary in [(FLASH_BEGIN, 1), (FLASH_DATA, blocks)] {
        let mut session = RomSession::new(MockReader::unlocked());
        let plan = session.inspect().await.unwrap();
        let rollback = rollback_snapshot(&session.channel);
        session.channel.fail_after = Some(boundary);

        let error = session.install(&plan, &firmware, |_| {}).await.unwrap_err();

        assert!(error.contains("injected failure"), "{error}");
        assert_rollback_preserved(&session.channel, &rollback);
        let activated = parse_ota_record(&session.channel.flash[0xf000..0xf020]);
        assert_eq!(activated, None);
        let mut recovered = RomSession::new(session.into_channel());
        assert_eq!(
            recovered.inspect().await.unwrap().destination.offset,
            0x65_0000
        );
    }
}

#[tokio::test]
async fn activation_stays_invalid_across_payload_and_crc_power_cuts() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    let blocks = firmware.len().div_ceil(WRITE_BLOCK_SIZE);

    let mut payload_cut = RomSession::new(MockReader::unlocked());
    let plan = payload_cut.inspect().await.unwrap();
    payload_cut.channel.partial_flash_data = Some((blocks, 17));
    assert!(payload_cut.install(&plan, &firmware, |_| {}).await.is_err());
    assert_eq!(
        parse_ota_record(&payload_cut.channel.flash[0xf000..0xf020]),
        None
    );

    let mut before_crc = RomSession::new(MockReader::unlocked());
    let plan = before_crc.inspect().await.unwrap();
    before_crc.channel.fail_spi_opcode = Some(0x06);
    assert!(before_crc.install(&plan, &firmware, |_| {}).await.is_err());
    assert_eq!(
        parse_ota_record(&before_crc.channel.flash[0xf000..0xf020]),
        None
    );
    assert_no_writes_after_spi_trigger(&before_crc.channel);

    let final_record = ota_record(2, OTA_NEW);
    let required_bits = final_record[OTA_CRC_OFFSET..]
        .iter()
        .map(|byte| byte.count_zeros() as usize)
        .sum::<usize>();
    for committed in 0..required_bits {
        let mut cut = RomSession::new(MockReader::unlocked());
        let plan = cut.inspect().await.unwrap();
        cut.channel.crc_program_bits = Some(committed);
        assert!(cut.install(&plan, &firmware, |_| {}).await.is_err());
        assert_eq!(
            parse_ota_record(&cut.channel.flash[0xf000..0xf020]),
            None,
            "{committed} programmed CRC bits"
        );
        assert_no_writes_after_spi_trigger(&cut.channel);
    }
}

#[tokio::test]
async fn uncertain_spi_trigger_never_attempts_cleanup_register_writes() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    for command_read_fails in [false, true] {
        let mut session = RomSession::new(MockReader::unlocked());
        let plan = session.inspect().await.unwrap();
        session.channel.spi_command_stuck = !command_read_fails;
        session.channel.fail_spi_command_read = command_read_fails;

        let error = session.install(&plan, &firmware, |_| {}).await.unwrap_err();

        assert!(error.contains("SPI state is unknown"), "{error}");
        assert_no_writes_after_spi_trigger(&session.channel);
        assert_eq!(
            parse_ota_record(&session.channel.flash[0xf000..0xf020]),
            None
        );
    }
}

#[tokio::test]
async fn lost_trigger_response_never_attempts_spi_cleanup() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    let mut session = RomSession::new(MockReader::unlocked());
    let plan = session.inspect().await.unwrap();
    let existing_writes = session
        .channel
        .operations
        .iter()
        .filter(|operation| **operation == WRITE_REGISTER)
        .count();
    // Three watchdog writes, then seven transaction registers before the trigger.
    session.channel.fail_after = Some((WRITE_REGISTER, existing_writes + 10));

    let error = session.install(&plan, &firmware, |_| {}).await.unwrap_err();

    assert!(error.contains("SPI state is unknown"), "{error}");
    assert_no_writes_after_spi_trigger(&session.channel);
    assert_eq!(
        parse_ota_record(&session.channel.flash[0xf000..0xf020]),
        None
    );
}

#[tokio::test]
async fn uncertain_cleanup_transactions_never_restore_spi_registers() {
    for stage in 0..3 {
        for lost_response in [false, true] {
            let mut reader = MockReader::unlocked();
            let (target, original_error) = match stage {
                0 => {
                    reader.spi_write_enabled = true;
                    (1, "unexpectedly write-enabled")
                }
                1 => {
                    reader.fail_spi_setup_opcode = Some(0x02);
                    (4, "rejected SPI setup")
                }
                _ => {
                    reader.fail_spi_setup_opcode = Some(0x02);
                    (5, "rejected SPI setup")
                }
            };
            if lost_response {
                reader.lost_spi_trigger_response = Some(target);
            } else {
                reader.stuck_spi_trigger = Some(target);
            }
            let mut session = RomSession::new(reader);

            let error = session
                .program_flash_word(0xf01c, ota_crc(2))
                .await
                .unwrap_err();

            assert!(error.contains(original_error), "{error}");
            assert!(error.contains("Cleanup also failed"), "{error}");
            assert!(error.contains("Reset and reconnect"), "{error}");
            assert!(error.contains("SPI state is unknown"), "{error}");
            assert_no_writes_after_spi_trigger(&session.channel);
            assert_eq!(session.channel.spi_trigger_count, target + 1);
            if stage == 2 {
                assert!(!session.channel.spi_write_enabled);
            }
        }
    }
}

#[tokio::test]
async fn confirmation_erase_and_write_faults_select_or_preserve_rollback() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);

    for boundary in [(FLASH_BEGIN, 0), (FLASH_DATA, 0)] {
        let mut session = RomSession::new(unconfirmed_reader(OTA_PENDING_VERIFY, &firmware));
        let plan = retry_plan(&mut session).await;
        let rollback = rollback_snapshot(&session.channel);
        session.channel.fail_after = Some(boundary);

        let error = session.confirm(&plan, &firmware).await.unwrap_err();

        assert!(error.contains("injected failure"), "{error}");
        assert_rollback_preserved(&session.channel, &rollback);
        let confirmation = parse_ota_record(&session.channel.flash[0xf000..0xf020]);
        assert_eq!(confirmation, None);
        session.channel.set_booted(0x1_0000, 0x64_0000);
        let mut recovered = RomSession::new(session.into_channel());
        assert_eq!(
            recovered.inspect().await.unwrap().destination.offset,
            0x65_0000
        );
    }
}

#[tokio::test]
async fn confirmation_stays_invalid_across_payload_and_crc_power_cuts() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);

    let mut payload_cut = RomSession::new(unconfirmed_reader(OTA_PENDING_VERIFY, &firmware));
    let plan = retry_plan(&mut payload_cut).await;
    payload_cut.channel.partial_flash_data = Some((0, 17));
    assert!(payload_cut.confirm(&plan, &firmware).await.is_err());
    assert_eq!(
        parse_ota_record(&payload_cut.channel.flash[0xf000..0xf020]),
        None
    );

    let final_record = ota_record(2, OTA_VALID);
    let required_bits = final_record[OTA_CRC_OFFSET..]
        .iter()
        .map(|byte| byte.count_zeros() as usize)
        .sum::<usize>();
    for committed in 0..required_bits {
        let mut cut = RomSession::new(unconfirmed_reader(OTA_PENDING_VERIFY, &firmware));
        let plan = retry_plan(&mut cut).await;
        cut.channel.crc_program_bits = Some(committed);
        assert!(cut.confirm(&plan, &firmware).await.is_err());
        assert_eq!(
            parse_ota_record(&cut.channel.flash[0xf000..0xf020]),
            None,
            "{committed} programmed CRC bits"
        );
        assert_no_writes_after_spi_trigger(&cut.channel);
    }
}

#[test]
fn valid_image_reports_its_version_and_elf_identity() {
    let identity = validate_image(
        &image(512),
        FlashRegion {
            offset: 0x65_0000,
            size: 0x64_0000,
        },
        3,
    )
    .unwrap();

    assert_eq!(identity.version, "1.2.3");
    assert_eq!(
        identity.elf_sha256,
        "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
    );
}

#[test]
fn release_identity_fields_are_strict() {
    assert!(validate_release_identity("1.2.3", &"ab".repeat(32), &"cd".repeat(20)).is_ok());
    assert!(validate_release_identity("", &"ab".repeat(32), &"cd".repeat(20)).is_err());
    assert!(validate_release_identity("1.2.3", &"AB".repeat(32), &"cd".repeat(20)).is_err());
    assert!(validate_release_identity("1.2.3", &"ab".repeat(31), &"cd".repeat(20)).is_err());
    assert!(validate_release_identity("1.2.3", &"ab".repeat(32), &"CD".repeat(20)).is_err());
}

#[test]
fn release_manifest_is_bound_to_both_descriptor_fields() {
    let mut identity = ImageIdentity {
        version: "1.2.3".into(),
        elf_sha256: "ab".repeat(32),
    };
    assert!(bind_release_identity(&identity, "1.2.3", &"ab".repeat(32)).is_ok());
    assert!(bind_release_identity(&identity, "1.2.4", &"ab".repeat(32)).is_err());
    identity.elf_sha256 = "ac".repeat(32);
    assert!(bind_release_identity(&identity, "1.2.3", &"ab".repeat(32)).is_err());
}

#[test]
fn browser_fetches_a_fresh_manifest_and_content_keyed_image() {
    let source = include_str!("browser/release.rs");
    let manifest = source
        .split("pub(super) async fn fetch")
        .nth(1)
        .unwrap()
        .split("pub(super) async fn download")
        .next()
        .unwrap();
    assert!(manifest.contains("fetch(\"/firmware/release.json\", RequestCache::NoStore)"));
    assert!(manifest.find("to_ascii_lowercase()") < manifest.find("sha256.len() != 64"));
    assert!(manifest.find("sha256.len() != 64") < manifest.find("Ok(Self {"));

    let download = source
        .split("pub(super) async fn download")
        .nth(1)
        .unwrap()
        .split("pub(super) fn verify_image")
        .next()
        .unwrap();
    assert!(download.contains("?sha256={}"));
    assert!(download.contains("self.sha256"));
    assert!(download.find("let path = format!") < download.find("fetch(&path"));
    assert!(download.contains("fetch(&path, RequestCache::Default)"));
    assert!(!download.contains("fetch(&format!"));

    let fetch = source.split("async fn fetch(path").nth(1).unwrap();
    assert!(fetch.find("init.set_cache(cache)") < fetch.find("fetch_with_str_and_init"));
    assert!(!source.contains("fetch_with_str(path)"));
}

#[tokio::test]
async fn corrupt_or_missing_app_descriptor_is_rejected_before_erasing() {
    let mut corrupt = image(512);
    corrupt[32] ^= 1;
    rejected_with(corrupt, "app descriptor").await;

    let mut missing = image(512);
    missing[28..32].copy_from_slice(&128_u32.to_le_bytes());
    rejected_with(missing, "app descriptor").await;
}

#[tokio::test]
async fn wrong_project_is_rejected_before_erasing() {
    let mut firmware = image(512);
    firmware[80..112].fill(0);
    firmware[80..85].copy_from_slice(b"other");

    rejected_with(firmware, "different project").await;
}

#[tokio::test]
async fn invalid_versions_are_rejected_before_erasing() {
    let mut empty = image(512);
    empty[48..80].fill(0);
    let mut invalid_utf8 = image(512);
    invalid_utf8[48..80].fill(0);
    invalid_utf8[48] = 0xff;
    let mut unterminated = image(512);
    unterminated[48..80].fill(b'x');

    for firmware in [empty, invalid_utf8, unterminated] {
        rejected_with(firmware, "invalid version").await;
    }
}

#[tokio::test]
async fn zero_elf_identity_is_rejected_before_erasing() {
    let mut firmware = image(512);
    firmware[176..208].fill(0);

    rejected_with(firmware, "no ELF identity").await;
}

#[tokio::test]
async fn malformed_segment_length_is_rejected_before_erasing() {
    let mut firmware = image(512);
    firmware[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
    rejected_before_erase(firmware).await;
}

#[tokio::test]
async fn corrupt_payload_checksum_is_rejected_before_erasing() {
    let mut firmware = image(512);
    firmware[40] ^= 1;
    rejected_before_erase(firmware).await;
}

#[tokio::test]
async fn corrupt_appended_hash_is_rejected_before_erasing() {
    let mut firmware = image(512);
    *firmware.last_mut().unwrap() ^= 1;
    rejected_before_erase(firmware).await;
}

#[tokio::test]
async fn appended_hash_is_mandatory_before_erasing() {
    for flag in [0, 2] {
        let mut firmware = image(512);
        firmware[23] = flag;
        rejected_before_erase(firmware).await;
    }

    let mut missing = image(512);
    missing.truncate(missing.len() - 32);
    rejected_before_erase(missing).await;
}

#[tokio::test]
async fn descriptor_text_requires_a_zero_filled_tail_before_erasing() {
    for (offset, message) in [(54, "invalid version"), (96, "different project")] {
        let mut firmware = image(512);
        firmware[offset] = b'x';
        reseal_image(&mut firmware);
        rejected_with(firmware, message).await;
    }
}

#[tokio::test]
async fn truncated_image_is_rejected_before_erasing() {
    let mut firmware = image(512);
    firmware.pop();
    rejected_before_erase(firmware).await;
}

#[tokio::test]
async fn trailing_image_data_is_rejected_before_erasing() {
    let mut firmware = image(512);
    firmware.push(0);
    rejected_before_erase(firmware).await;
}

#[tokio::test]
async fn invalid_load_and_entry_addresses_are_rejected_before_erasing() {
    let mut invalid_load = image(512);
    invalid_load[24..28].copy_from_slice(&0x6000_0000_u32.to_le_bytes());
    rejected_before_erase(invalid_load).await;

    let mut invalid_entry = image(512);
    invalid_entry[4..8].copy_from_slice(&0x3fc8_0000_u32.to_le_bytes());
    rejected_before_erase(invalid_entry).await;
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
async fn security_eco_version_is_ignored_for_chip_revision() {
    let mut reader = MockReader::unlocked();
    reader.eco_version = u32::MAX;
    let mut session = RomSession::new(reader);

    let plan = session.inspect().await.unwrap();

    assert_eq!(plan.chip_revision, 3);
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn efuse_revision_gates_image_minimum_and_maximum() {
    for (eco_version, minimum, maximum) in [(200, 110, u16::MAX), (3, 0, 108)] {
        let mut reader = MockReader::unlocked();
        reader.eco_version = eco_version;
        reader.set_chip_revision(1, 9);
        let mut session = RomSession::new(reader);
        let plan = session.inspect().await.unwrap();

        let error = session
            .install(&plan, &image_for_revisions(minimum, maximum), |_| {})
            .await
            .unwrap_err();

        assert_eq!(plan.chip_revision, 109);
        assert!(error.contains("chip revision"), "{error}");
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }
}

#[tokio::test]
async fn supported_reader_revision_must_be_in_the_full_image_range() {
    for (minimum, maximum) in [(4, 199), (0, 2)] {
        let mut session = RomSession::new(MockReader::unlocked());
        let plan = session.inspect().await.unwrap();
        assert_eq!(plan.chip_revision, 3);

        let error = session
            .install(&plan, &image_for_revisions(minimum, maximum), |_| {})
            .await
            .unwrap_err();

        assert!(error.contains("chip revision"), "{error}");
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }
}

#[test]
fn legacy_revision_byte_is_ignored() {
    let mut firmware = image(512);
    firmware[14] = u8::MAX;
    reseal_image(&mut firmware);
    assert!(validate_image(
        &firmware,
        FlashRegion {
            offset: 0x65_0000,
            size: 0x64_0000,
        },
        3,
    )
    .is_ok());
}

#[test]
fn supported_revision_accepts_bounded_and_unbounded_ranges() {
    for maximum in [0, 3, 199, u16::MAX] {
        assert!(validate_image(
            &image_for_revisions(0, maximum),
            FlashRegion {
                offset: 0x65_0000,
                size: 0x64_0000,
            },
            3,
        )
        .is_ok());
    }
}

fn assert_spi_values_restored(reader: &MockReader) {
    assert_eq!(reader.spi_address, MOCK_SPI_ADDRESS_SAVED);
    assert_eq!(reader.spi_user, MOCK_SPI_USER_SAVED);
    assert_eq!(reader.spi_user1, MOCK_SPI_USER1_SAVED);
    assert_eq!(reader.spi_user2, MOCK_SPI_USER2_SAVED);
    assert_eq!(reader.spi_mosi_length, MOCK_SPI_MOSI_LENGTH_SAVED);
    assert_eq!(reader.spi_miso_length, MOCK_SPI_MISO_LENGTH_SAVED);
    assert_eq!(reader.spi_word0, MOCK_SPI_WORD0_SAVED);
}

fn assert_program_spi_restores_attempted(reader: &MockReader) {
    assert_spi_values_restored(reader);
    assert!(reader.register_writes.ends_with(&[
        (MOCK_SPI_WORD0, MOCK_SPI_WORD0_SAVED),
        (MOCK_SPI_ADDRESS, MOCK_SPI_ADDRESS_SAVED),
        (MOCK_SPI_MISO_LENGTH, MOCK_SPI_MISO_LENGTH_SAVED),
        (MOCK_SPI_MOSI_LENGTH, MOCK_SPI_MOSI_LENGTH_SAVED),
        (MOCK_SPI_USER2, MOCK_SPI_USER2_SAVED),
        (MOCK_SPI_USER1, MOCK_SPI_USER1_SAVED),
        (MOCK_SPI_USER, MOCK_SPI_USER_SAVED),
    ]));
}

fn assert_no_writes_after_spi_trigger(reader: &MockReader) {
    let trigger = reader
        .register_writes
        .iter()
        .rposition(|(address, _)| *address == MOCK_SPI_BASE)
        .unwrap();
    assert_eq!(trigger + 1, reader.register_writes.len());
}

fn assert_all_spi_restores_attempted(reader: &MockReader) {
    assert_spi_values_restored(reader);
    assert!(reader.register_writes.ends_with(&[
        (MOCK_SPI_WORD0, MOCK_SPI_WORD0_SAVED),
        (MOCK_SPI_MISO_LENGTH, MOCK_SPI_MISO_LENGTH_SAVED),
        (MOCK_SPI_USER2, MOCK_SPI_USER2_SAVED),
        (MOCK_SPI_USER, MOCK_SPI_USER_SAVED),
    ]));
}

#[tokio::test]
async fn jedec_probe_polls_command_and_restores_every_changed_register() {
    let mut session = RomSession::new(MockReader::unlocked());

    session.require_16_mib_flash().await.unwrap();

    assert_eq!(
        session.channel.register_reads,
        [
            MOCK_SPI_USER,
            MOCK_SPI_USER2,
            MOCK_SPI_MISO_LENGTH,
            MOCK_SPI_WORD0,
            MOCK_SPI_BASE,
            MOCK_SPI_BASE,
            MOCK_SPI_WORD0,
        ]
    );
    assert_eq!(
        session.channel.register_read_values[3],
        (MOCK_SPI_WORD0, MOCK_SPI_WORD0_SAVED)
    );
    assert_eq!(
        session.channel.register_read_values[6],
        (MOCK_SPI_WORD0, 0x0018_40ef)
    );
    assert_all_spi_restores_attempted(&session.channel);
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn jedec_probe_timeout_restores_every_changed_register() {
    let mut reader = MockReader::unlocked();
    reader.spi_command_stuck = true;
    let mut session = RomSession::new(reader);

    let error = session.require_16_mib_flash().await.unwrap_err();

    assert!(
        error.contains("identification command timed out"),
        "{error}"
    );
    assert_eq!(
        session
            .channel
            .register_reads
            .iter()
            .filter(|address| **address == MOCK_SPI_BASE)
            .count(),
        11
    );
    assert_all_spi_restores_attempted(&session.channel);
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn jedec_probe_errors_fail_closed_and_attempt_every_needed_restore() {
    for occurrence in 0..7 {
        let mut reader = MockReader::unlocked();
        reader.fail_after = Some((READ_REGISTER, occurrence));
        let mut session = RomSession::new(reader);

        let error = session.require_16_mib_flash().await.unwrap_err();

        assert!(error.contains("mock injected failure"), "{error}");
        if occurrence < 4 {
            assert!(session.channel.register_writes.is_empty());
            assert_spi_values_restored(&session.channel);
        } else {
            assert_all_spi_restores_attempted(&session.channel);
        }
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    }

    for occurrence in 0..9 {
        let mut reader = MockReader::unlocked();
        reader.fail_after = Some((WRITE_REGISTER, occurrence));
        let mut session = RomSession::new(reader);

        let error = session.require_16_mib_flash().await.unwrap_err();

        assert!(error.contains("mock injected failure"), "{error}");
        if occurrence >= 5 {
            assert!(error.contains("could not be restored"), "{error}");
        }
        assert_all_spi_restores_attempted(&session.channel);
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    }
}

#[tokio::test]
async fn smaller_flash_is_rejected_before_configuration_or_reads() {
    let mut reader = MockReader::unlocked();
    reader.capacity_code = 0x17;
    let mut session = RomSession::new(reader);

    let error = session.inspect().await.unwrap_err();

    assert!(error.contains("capacity code 0x17"));
    assert!(error.contains("JEDEC ID 0x1740ef"));
    assert!(error.contains("exactly 16 MiB"));
    assert_all_spi_restores_attempted(&session.channel);
    assert!(session.channel.operations.contains(&READ_REGISTER));
    assert!(!session.channel.operations.contains(&SET_FLASH_PARAMETERS));
    assert!(!session.channel.operations.contains(&READ_FLASH));
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[test]
fn committed_bootloader_matches_the_browser_fingerprint() {
    let bytes = include_bytes!("../../../firmware/bootloader/ferris-bootloader.bin");

    assert_eq!(bytes.len(), bootloader::LENGTH);
    bootloader::validate(bytes).unwrap();
}

#[test]
fn bootloader_and_firmware_implement_the_health_handshake_in_order() {
    assert_eq!(bootloader::HEALTH_MARKER, 0x4652_4f4b);
    assert_eq!(bootloader::RETAINED_BASE + 12, 0x5000_1ff4);
    let patch = include_str!("../../../firmware/bootloader/record-loaded-partition.patch");
    let clear = "+    memset(bootloader_common_get_rtc_retain_mem()->custom, 0, CONFIG_BOOTLOADER_CUSTOM_RESERVE_RTC_SIZE);";
    assert!(patch.contains(clear));
    assert!(
        patch.find(clear)
            < patch.find("bootloader_common_update_rtc_retain_mem(&partition, true);")
    );
    assert!(patch.contains("offsetof(esp_ota_select_entry_t, seq_label) == 4"));
    assert!(patch.contains("offsetof(esp_ota_select_entry_t, ota_state) == 24"));
    assert!(patch.contains("offsetof(esp_ota_select_entry_t, crc) == 28"));
    assert!(patch.contains("inverse_seq == ~s->ota_seq &&"));
    assert!(patch.contains("inverse_state == ~s->ota_state ||"));
    assert!(patch.contains(
        "s->ota_state == ESP_OTA_IMG_VALID && inverse_state == ~ESP_OTA_IMG_PENDING_VERIFY"
    ));
    assert!(patch.contains("label_tail[2] == UINT32_MAX"));
    assert!(patch
        .contains("memset(&otadata->seq_label[8], UINT8_MAX, sizeof(otadata->seq_label) - 8);"));
    assert!(patch.contains("otadata->ota_seq == other->ota_seq + 1"));
    assert!(patch.contains("memcpy(&inverse_seq, &otadata->seq_label[0], sizeof(inverse_seq));"));
    assert!(patch.contains("otadata->ota_state == ESP_OTA_IMG_NEW &&"));
    assert!(patch.contains("(otadata->ota_seq & inverse_seq) != 0;"));
    let ota_parser = include_str!("layout/records.rs");
    assert!(ota_parser.contains("(record.sequence & inverse_sequence != 0).then_some(record)"));
    assert!(patch.contains("bootloader_common_ota_select_valid(&otadata[i])"));
    let bridge_new = patch.find("if (ota_is_standard_new").unwrap();
    let abort_pending = bridge_new
        + patch[bridge_new..]
            .find("otadata[i].ota_state == ESP_OTA_IMG_PENDING_VERIFY")
            .unwrap();
    assert!(bridge_new < abort_pending);
    assert!(!patch.contains("if (ota_is_pending_valid_bridge"));
    assert!(patch.contains("return !bootloader_common_ota_select_valid(otadata) &&"));
    let writer = patch
        .split("static esp_err_t write_otadata")
        .nth(1)
        .unwrap();
    let encryption_gate = writer
        .find("write_encrypted || otadata->crc == UINT32_MAX")
        .unwrap();
    let erase = writer[encryption_gate..]
        .find("bootloader_flash_erase_sector")
        .unwrap()
        + encryption_gate;
    let payload = writer
        .find("bootloader_flash_write(offset, &staged")
        .unwrap();
    let staged_read = writer.find("memcmp(&readback, &staged").unwrap();
    let commit = writer
        .find("offset + offsetof(esp_ota_select_entry_t, crc)")
        .unwrap();
    let final_read = writer.find("memcmp(&readback, otadata").unwrap();
    assert!(encryption_gate < erase);
    assert!(erase < payload && payload < staged_read);
    assert!(staged_read < commit && commit < final_read);
    assert!(writer.contains("if (write_otadata(&otadata[i]"));
    assert!(writer.contains("if (write_otadata(&otadata[active_otadata]"));
    assert!(writer.contains("if (write_otadata(&otadata,"));

    let runner = include_str!("../../../firmware/src/runner.rs");
    assert!(runner.contains("const WEB_FLASH_HEALTH: u32 = 0x4652_4f4b;"));
    assert!(runner.contains("const WEB_FLASH_HEALTH_ADDR: *mut u32 = 0x5000_1ff4 as *mut u32;"));
    assert!(runner.contains("WEB_FLASH_HEALTH_ADDR.write_volatile(WEB_FLASH_HEALTH)"));
    assert!(runner.contains("core::arch::asm!(\"fence iorw, iorw\", options(nostack))"));
    let dispatch = runner
        .split("let status = matches!(&other, Ok(DebugCommand::Status));")
        .nth(1)
        .unwrap();
    assert!(dispatch.find("handle_command(") < dispatch.find("let flushed = tx.flush();"));
    assert!(
        dispatch.find("let flushed = tx.flush();")
            < dispatch.find("if status && flushed && !tx.gave_up()")
    );
    assert!(
        dispatch.find("if status && flushed && !tx.gave_up()")
            < dispatch.find("mark_web_flash_healthy();")
    );
    let marker = dispatch.find("mark_web_flash_healthy();").unwrap();
    let ack = dispatch[marker..]
        .find("writeln!(tx, \"[DBG] status complete\")")
        .unwrap()
        + marker;
    assert!(marker < ack);
    assert!(dispatch[ack..].contains("tx.flush();"));
    assert_eq!(runner.matches("[DBG] status complete").count(), 1);
    let status = runner.split("DebugCommand::Status =>").nth(1).unwrap();
    assert!(status.find("write_firmware_identity(tx)") < status.find("writeln!("));
}

#[test]
fn browser_retry_is_one_click_and_pending_never_reboots_as_candidate() {
    let retry = include_str!("browser/retry.rs");
    assert!(!retry.contains("if plan.healthy"));
    assert!(!retry.contains("plan.healthy &&"));
    assert!(retry.contains("OTA_NEW => verify_new_then_continue"));
    assert!(retry.contains("OTA_PENDING_VERIFY => rollback_and_reinstall"));
    let new = retry
        .split("async fn verify_new_then_continue")
        .nth(1)
        .unwrap()
        .split("pub(super) async fn continue_after_install")
        .next()
        .unwrap();
    assert!(new.find("candidate_image_matches") < new.find("continue_after_install"));
    assert!(new.contains("Ok(false) => Err(cleanup_unconfirmed"));
    assert!(new.contains("Err(error) => Err(cleanup_unconfirmed"));
    assert!(!new.contains(".restart()"));
    let continuation = retry
        .split("pub(super) async fn continue_after_install")
        .nth(1)
        .unwrap()
        .split("pub(super) async fn complete_after_boot")
        .next()
        .unwrap();
    assert!(
        continuation.find("restart_and_verify").unwrap()
            < continuation.find("enter_recovery").unwrap()
    );
    assert!(
        continuation.find("enter_recovery").unwrap()
            < continuation.find("inspect_for_retry").unwrap()
    );
    assert!(
        continuation.find("inspect_for_retry").unwrap()
            < continuation.find("confirm_then_complete").unwrap()
    );
    // Reopening the port already resets the reader. A candidate survives only
    // the one boot the bootloader promotes it on, so a second reset here would
    // abort and roll it back before it could ever be confirmed.
    let reopen = retry
        .split("async fn restart_and_reopen")
        .nth(1)
        .unwrap()
        .split("async fn cleanup_unconfirmed")
        .next()
        .unwrap();
    assert!(!reopen.contains(".restart()"));
    assert!(reopen.find("serial.close().await") < reopen.find("BrowserSerial::reopen"));
    let runtime = retry
        .split("async fn restart_and_verify")
        .nth(1)
        .unwrap()
        .split("async fn restart_and_query")
        .next()
        .unwrap();
    assert!(runtime.contains("release.require_runtime(&identity)"));
    let rollback = retry
        .split("async fn rollback_and_reinstall")
        .nth(1)
        .unwrap()
        .split("async fn confirm_then_complete")
        .next()
        .unwrap();
    assert!(retry.contains("const ROLLBACK_ATTEMPTS: u8 = 3;"));
    assert!(rollback.contains("for _ in 0..ROLLBACK_ATTEMPTS"));
    assert!(rollback.find("connected.restart()") < rollback.find("settle_normal_boot()"));
    assert!(rollback.find("settle_normal_boot()") < rollback.find("enter_recovery()"));
    assert!(
        rollback.find("inspect_for_retry()") < rollback.find("rollback_install_for(candidate)")
    );
    assert!(rollback.find("rollback_install_for(candidate)") < rollback.find("verify_image"));
    assert!(rollback.find("verify_image") < rollback.find(".install(&plan"));
    assert!(rollback.find(".install(&plan") < rollback.find("continue_after_install"));
    assert!(!rollback.contains("query_identity"));
    assert!(!retry.contains("request_port"));
    assert!(retry.contains("No firmware was written."));
    let cleanup = retry
        .split("async fn cleanup_unconfirmed")
        .nth(1)
        .unwrap()
        .split("fn unconfirmed")
        .next()
        .unwrap();
    assert!(cleanup.contains("serial.close().await"));
    assert!(!cleanup.contains("restart"));
    let recovery = include_str!("browser/recovery.rs");
    let settle = recovery
        .split("async fn settle_normal_boot")
        .nth(1)
        .unwrap();
    assert!(settle.starts_with("(&self) {\n        pause(2_000).await;"));
    assert_eq!(
        include_str!("browser.rs").matches("request_port()").count(),
        1
    );
    let browser = include_str!("browser.rs");
    let preflight = browser
        .split("async fn install")
        .nth(1)
        .unwrap()
        .split("async fn close_only")
        .next()
        .unwrap();
    assert!(preflight.contains("inspect_with_boot_resync(session)"));
    // Recovery entry is proved before anything is inspected, so a reader that
    // landed back in its application is retried instead of reported as silent.
    assert!(
        preflight.find("enter_recovery_confirmed(serial)").unwrap()
            < preflight.find("inspect_with_boot_resync(session)").unwrap()
    );
    assert!(!preflight.contains("serial.restart()"));
}

#[test]
fn browser_resynchronizes_only_the_typed_stable_boot_mismatch() {
    let source = include_str!("browser/resync.rs");
    assert!(source.contains("const RESYNC_ATTEMPTS: u8 = 3;"));
    assert_eq!(source.matches(".restart().await").count(), 1);
    assert_eq!(source.matches("inspect_for_resume().await").count(), 2);
    assert!(source.contains("Ok(RetryInspection::StableBootMismatch) => {}"));
    assert!(source.contains("Err(error) => return Err(close_only"));

    let loop_body = source
        .split("for attempt in 0..RESYNC_ATTEMPTS")
        .nth(1)
        .unwrap();
    assert!(loop_body.find("serial.restart().await") < loop_body.find("serial.close().await"));
    assert!(loop_body.find("serial.close().await") < loop_body.find("BrowserSerial::reopen"));
    assert!(loop_body.find("BrowserSerial::reopen") < loop_body.find("settle_normal_boot"));
    assert!(loop_body.find("settle_normal_boot") < loop_body.find("enter_recovery"));
    assert!(loop_body.find("enter_recovery") < loop_body.find("inspect_for_resume"));
    assert!(loop_body.contains("attempt + 1 < RESYNC_ATTEMPTS"));
    assert!(loop_body.contains("No firmware was written."));
    assert!(!source.contains("request_port"));
    assert!(!source.contains("query_identity"));
    assert!(!source.contains("verify_image"));
    assert!(!source.contains(".install("));
    assert!(!source.contains("FLASH_BEGIN"));

    let browser = include_str!("browser.rs");
    let install = browser.split("async fn install").nth(1).unwrap();
    assert!(install.find("inspect_with_boot_resync") < install.find("release.verify_image"));
}

#[tokio::test]
async fn rollback_install_requires_the_original_candidate_and_old_boot_slot() {
    let candidate = FlashRegion {
        offset: 0x65_0000,
        size: 0x64_0000,
    };
    let rollback = FlashRegion {
        offset: 0x1_0000,
        size: 0x64_0000,
    };
    let plan = InstallPlan {
        destination: candidate,
        booted: rollback,
        metadata_offset: 0xe000,
        metadata_sector: 1,
        next_sequence: 4,
        chip_revision: 3,
        boot_proof: BootProof::Retained,
        legacy: false,
    };

    let action = RecoveryAction::Install(plan.clone());
    assert_eq!(action.rollback_install_for(candidate), Some(&plan));

    let mut wrong_boot = plan.clone();
    wrong_boot.booted = candidate;
    assert_eq!(
        RecoveryAction::Install(wrong_boot).rollback_install_for(candidate),
        None
    );
    assert_eq!(
        action.rollback_install_for(FlashRegion {
            offset: 0xc9_0000,
            size: 0x1000,
        }),
        None
    );

    let mut reader = unconfirmed_reader(OTA_PENDING_VERIFY, &image(512));
    reader.set_healthy(false);
    let confirm = RomSession::new(reader).inspect_for_retry().await.unwrap();
    assert!(matches!(confirm, RecoveryAction::Confirm(_)));
    assert_eq!(confirm.rollback_install_for(candidate), None);
}

#[tokio::test]
async fn pending_rollback_attempts_cannot_write_before_exact_proof() {
    let candidate = FlashRegion {
        offset: 0x65_0000,
        size: 0x64_0000,
    };
    let firmware = image(512);

    for attempt in 0..3 {
        let mut reader = match attempt {
            0 => unconfirmed_reader(OTA_PENDING_VERIFY, &firmware),
            1 => {
                let mut reader = MockReader::unlocked();
                reader.set_booted(candidate.offset, candidate.size);
                reader
            }
            2 => {
                let mut reader = MockReader::unlocked();
                reader.fail_after = Some((SECURITY_INFO, 0));
                reader
            }
            _ => unreachable!(),
        };
        reader.operations.clear();
        reader.flash_begins.clear();
        let original = reader.flash.clone();
        let mut session = RomSession::new(reader);

        let proof = session
            .inspect_for_retry()
            .await
            .ok()
            .and_then(|action| action.rollback_install_for(candidate).cloned());

        assert_eq!(proof, None);
        assert_eq!(session.channel.flash, original);
        assert!(session.channel.flash_begins.is_empty());
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }
}

#[tokio::test]
async fn completed_rollback_reinstalls_only_the_original_candidate() {
    let candidate = FlashRegion {
        offset: 0x65_0000,
        size: 0x64_0000,
    };
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    let mut session = RomSession::new(MockReader::unlocked());
    let action = session.inspect_for_retry().await.unwrap();
    let plan = action.rollback_install_for(candidate).unwrap().clone();
    let rollback = session.channel.flash[0x1_0000..0x65_0000].to_vec();
    session.channel.flash_begins.clear();

    session.install(&plan, &firmware, |_| {}).await.unwrap();

    assert_eq!(session.channel.flash_begins, [candidate.offset, 0xf000]);
    assert_eq!(&session.channel.flash[0x1_0000..0x65_0000], rollback);
    assert_eq!(
        &session.channel.flash
            [candidate.offset as usize..candidate.offset as usize + firmware.len()],
        firmware
    );
}

#[tokio::test]
async fn exact_booted_image_skips_install_and_preserves_the_rollback_slot() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    let reader = unconfirmed_reader(OTA_VALID, &firmware);
    let rollback = reader.flash[0x1_0000..0x65_0000].to_vec();
    let mut session = RomSession::new(reader);
    let RecoveryAction::Install(plan) = session.inspect_for_retry().await.unwrap() else {
        panic!("expected a stable install plan");
    };
    session.channel.operations.clear();
    session.channel.flash_begins.clear();

    assert!(session
        .booted_image_matches(&plan, &firmware)
        .await
        .unwrap());

    assert_eq!(plan.destination.offset, 0x1_0000);
    assert_eq!(&session.channel.flash[0x1_0000..0x65_0000], rollback);
    assert!(session.channel.flash_begins.is_empty());
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn identity_spoof_cannot_skip_a_booted_digest_mismatch() {
    let installed = image(512);
    let replacement = image(WRITE_BLOCK_SIZE + 37);
    let mut session = RomSession::new(unconfirmed_reader(OTA_VALID, &installed));
    let RecoveryAction::Install(plan) = session.inspect_for_retry().await.unwrap() else {
        panic!("expected a stable install plan");
    };
    session.channel.operations.clear();
    session.channel.flash_begins.clear();

    assert!(!session
        .booted_image_matches(&plan, &replacement)
        .await
        .unwrap());
    session.install(&plan, &replacement, |_| {}).await.unwrap();

    assert_eq!(session.channel.flash_begins, [0x1_0000, 0xe000]);
}

#[tokio::test]
async fn invalid_booted_digest_results_fail_before_any_write() {
    for transport_failure in [false, true] {
        let firmware = image(512);
        let mut session = RomSession::new(unconfirmed_reader(OTA_VALID, &firmware));
        let RecoveryAction::Install(plan) = session.inspect_for_retry().await.unwrap() else {
            panic!("expected a stable install plan");
        };
        session.channel.operations.clear();
        session.channel.flash_begins.clear();
        if transport_failure {
            session.channel.fail_after = Some((FLASH_MD5, 0));
        } else {
            session.channel.malformed_digest = true;
        }
        let original = session.channel.flash.clone();

        let error = session
            .booted_image_matches(&plan, &firmware)
            .await
            .unwrap_err();

        let expected = if transport_failure {
            "injected failure"
        } else {
            "invalid verification result"
        };
        assert!(error.contains(expected), "{error}");
        assert_eq!(session.channel.flash, original);
        assert!(session.channel.flash_begins.is_empty());
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }
}

#[tokio::test]
async fn new_candidate_digest_must_match_before_any_runtime_boot() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    for outcome in 0..3 {
        let mut session = RomSession::new(unconfirmed_reader(OTA_NEW, &firmware));
        let RecoveryAction::Confirm(plan) = session.inspect_for_retry().await.unwrap() else {
            panic!("expected a NEW confirmation plan");
        };
        session.channel.operations.clear();
        session.channel.flash_begins.clear();
        match outcome {
            0 => session.channel.flash[plan.destination.offset as usize + 300] ^= 1,
            1 => session.channel.malformed_digest = true,
            2 => session.channel.fail_after = Some((FLASH_MD5, 0)),
            _ => unreachable!(),
        }
        let original = session.channel.flash.clone();

        let result = session.candidate_image_matches(&plan, &firmware).await;

        match outcome {
            0 => assert!(!result.unwrap()),
            1 => assert!(result.unwrap_err().contains("invalid verification result")),
            2 => assert!(result.unwrap_err().contains("injected failure")),
            _ => unreachable!(),
        }
        assert_eq!(session.channel.flash, original);
        assert!(session.channel.flash_begins.is_empty());
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }

    let mut matching = RomSession::new(unconfirmed_reader(OTA_NEW, &firmware));
    let RecoveryAction::Confirm(plan) = matching.inspect_for_retry().await.unwrap() else {
        panic!("expected a NEW confirmation plan");
    };
    matching.channel.operations.clear();
    assert!(matching
        .candidate_image_matches(&plan, &firmware)
        .await
        .unwrap());
    assert_eq!(
        matching.channel.operations,
        [FLASH_MD5],
        "a matching page-refresh NEW needs only an exact ROM digest before boot"
    );

    let mut foreign = unconfirmed_reader(OTA_NEW, &firmware);
    let mut labels = [u8::MAX; 32];
    labels[4..24].fill(0x5a);
    foreign.flash[0xf000..0xf020].copy_from_slice(&foreign_record(labels, 2, OTA_NEW));
    foreign.set_booted(0x1_0000, 0x64_0000);
    let mut foreign = RomSession::new(foreign);
    let RecoveryAction::Confirm(plan) = foreign.inspect_for_retry().await.unwrap() else {
        panic!("expected a foreign NEW confirmation plan");
    };
    foreign.channel.operations.clear();
    assert!(foreign
        .candidate_image_matches(&plan, &firmware)
        .await
        .unwrap());
    assert_eq!(foreign.channel.operations, [FLASH_MD5]);
}

#[tokio::test]
async fn retry_after_a_lost_confirmation_response_preserves_the_old_slot() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    let mut session = RomSession::new(unconfirmed_reader(OTA_PENDING_VERIFY, &firmware));
    let plan = retry_plan(&mut session).await;
    let rollback = session.channel.flash[0x1_0000..0x65_0000].to_vec();
    let reads = session
        .channel
        .operations
        .iter()
        .filter(|operation| **operation == READ_FLASH)
        .count();
    session.channel.fail_after = Some((READ_FLASH, reads + 3));

    assert!(session.confirm(&plan, &firmware).await.is_err());
    assert_eq!(
        parse_ota_record(&session.channel.flash[0xf000..0xf020])
            .unwrap()
            .state,
        OTA_VALID
    );

    session.channel.fail_after = None;
    session.channel.operations.clear();
    session.channel.flash_begins.clear();
    let mut retry = RomSession::new(session.into_channel());
    let RecoveryAction::Install(plan) = retry.inspect_for_retry().await.unwrap() else {
        panic!("expected the confirmed image to be active");
    };
    retry.channel.operations.clear();

    assert!(retry.booted_image_matches(&plan, &firmware).await.unwrap());
    assert_eq!(plan.destination.offset, 0x1_0000);
    assert_eq!(&retry.channel.flash[0x1_0000..0x65_0000], rollback);
    assert!(retry.channel.flash_begins.is_empty());
    assert!(!retry.channel.operations.contains(&FLASH_BEGIN));
    assert!(!retry.channel.operations.contains(&FLASH_DATA));
}

#[test]
fn browser_identity_query_is_budgeted_without_replacing_a_pending_read() {
    let serial = include_str!("browser/serial.rs");
    assert!(!serial.contains("try_query_identity"));
    // A count of reads is not a budget: Chromium delivers the reader's boot log
    // in chunks as small as one byte, so counting spends it before boot ends.
    assert!(!serial.contains("for attempt in"));
    assert!(serial.contains("identity::query_identity(self, now_ms, IDENTITY_BUDGET_MS).await"));
    let read = serial
        .split("impl SerialChannel for BrowserSerial")
        .nth(1)
        .unwrap();
    assert!(read.contains("Some(read) => read.clone()"));
    assert!(read.contains("Ok(None) => return Err(READ_TIMEOUT.into())"));
}

#[test]
fn browser_open_idles_the_reset_signals_before_any_recovery_sequence() {
    let serial = include_str!("browser/serial.rs");
    let open = serial.split("async fn open_with").nth(1).unwrap();
    // A fresh session idles DTR/RTS, or `enter_recovery`'s own first step
    // becomes the signal change that resets the reader, adding a normal boot
    // that aborts an unconfirmed candidate.
    assert!(open.contains("if idle_signals {"));
    assert!(
        open.find("serial.signals(false, false).await").unwrap() < open.find("Ok(serial)").unwrap()
    );
    assert!(serial.contains("Self::open_with(port, true).await"));
    assert!(serial.contains("Self::open_with(port, false).await"));
}

#[test]
fn browser_recovery_entry_reopens_without_disturbing_download_mode() {
    let source = include_str!("browser/recovery.rs");
    let recovery = source
        .split("pub(super) async fn enter_recovery(")
        .nth(1)
        .unwrap()
        .split("pub(super) async fn settle_normal_boot")
        .next()
        .unwrap();
    assert!(recovery.contains("for (dtr, rts, delay_ms) in DOWNLOAD_MODE_SIGNALS"));
    // The browser drops the handle across the app-to-ROM USB handover, so the
    // port has to be reopened - and reopened without touching the signals,
    // since idling them resets the reader out of download mode.
    assert!(
        recovery.find("DOWNLOAD_MODE_SIGNALS").unwrap()
            < recovery.find("self.close().await").unwrap()
    );
    assert!(
        recovery.find("self.close().await").unwrap()
            < recovery
                .find("Self::reopen_preserving_signals(port)")
                .unwrap()
    );
    let reopen = source
        .split("async fn reopen_preserving_signals")
        .nth(1)
        .unwrap()
        .split("pub(super) async fn enter_recovery(")
        .next()
        .unwrap();
    assert!(reopen.contains("open_live(&port, false).await"));
    assert!(!reopen.contains("signals(false, false)"));
    // A re-enumeration during recovery entry leaves the picker's handle bound
    // to the device that went away, so a stale open falls back to the ports
    // this origin is already permitted to use.
    assert!(source.contains("for candidate in granted_ports().await"));
}

#[test]
fn browser_can_skip_install_only_after_the_booted_flash_digest_matches() {
    let browser = include_str!("browser.rs");
    let install = browser
        .split("async fn install")
        .nth(1)
        .unwrap()
        .split("async fn close_only")
        .next()
        .unwrap();
    assert!(!install.contains("try_query_identity"));
    assert!(!install.contains("query_identity"));
    assert!(!install.contains("runtime_matches"));
    let verified = install.find("release.verify_image").unwrap();
    let digest = install.find("session.booted_image_matches").unwrap();
    let matched = install.find("Ok(true)").unwrap();
    let completed = install.find("complete_after_boot").unwrap();
    let mismatched = install.find("Ok(false)").unwrap();
    let written = install.find(".install(&plan").unwrap();
    assert!(verified < digest && digest < matched && matched < completed);
    assert!(mismatched < written);
    let rom = include_str!("rom.rs");
    let matcher = rom.split("async fn booted_image_matches").nth(1).unwrap();
    assert!(matcher.starts_with("(\n        &mut self,\n        plan: &InstallPlan,"));
    assert!(matcher.contains("self.flash_matches(plan.booted.offset, expected).await"));
}

#[tokio::test]
async fn stock_bootloader_uses_the_legacy_browser_install_path() {
    let mut reader = MockReader::unlocked();
    reader.flash[..bootloader::LENGTH].fill(0xff);
    let mut session = RomSession::new(reader);

    let plan = session.inspect().await.unwrap();

    assert!(plan.legacy);
    session.install(&plan, &image(80), |_| {}).await.unwrap();
    assert_eq!(
        &session.channel.flash[plan.metadata_offset as usize
            + usize::from(plan.metadata_sector) * SECTOR_SIZE
            ..plan.metadata_offset as usize + usize::from(plan.metadata_sector) * SECTOR_SIZE + 32],
        &legacy_ota_record(plan.next_sequence)
    );
}

#[tokio::test]
async fn mock_corrupt_partition_table_is_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    reader.flash[partition_entry(PARTITION_COUNT).start + 16] ^= 1;
    let mut session = RomSession::new(reader);

    let error = session.inspect().await.unwrap_err();

    assert!(error.contains("partition table checksum"));
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn checksumless_partition_table_is_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    reader.flash[partition_entry(PARTITION_COUNT)].fill(0xff);
    let mut session = RomSession::new(reader);

    let error = session.inspect().await.unwrap_err();

    assert!(error.contains("no checksum"));
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn data_after_partition_checksum_is_rejected_before_writing() {
    for trailing_partition in [true, false] {
        let mut reader = MockReader::unlocked();
        if trailing_partition {
            reader.partition("ota_2", 0, 0x12, 0xc9_0000, 0x1000);
        } else {
            reader.flash[partition_entry(PARTITION_COUNT + 1).start + 9] = 0x7e;
        }
        let original = reader.flash.clone();
        let mut session = RomSession::new(reader);

        let error = session.inspect().await.unwrap_err();

        assert!(error.contains("data after its checksum"), "{error}");
        assert_eq!(session.channel.flash, original);
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }
}

#[test]
fn partition_table_requires_exact_size_and_accepts_an_erased_tail() {
    let reader = MockReader::unlocked();
    let start = PARTITION_TABLE_OFFSET as usize;
    let table = &reader.flash[start..start + PARTITION_TABLE_SIZE];

    assert!(PartitionLayout::parse(table).is_ok());

    let short_error = PartitionLayout::parse(&table[..table.len() - 1])
        .err()
        .unwrap();
    assert!(short_error.contains("invalid size"), "{short_error}");

    let mut oversized = table.to_vec();
    oversized.push(0xff);
    let long_error = PartitionLayout::parse(&oversized).err().unwrap();
    assert!(long_error.contains("invalid size"), "{long_error}");
}

async fn strict_layout_rejected(mut reader: MockReader) {
    reader.finish_partition_table();
    let metadata = reader.flash[0xe000..0x1_0000].to_vec();
    let mut session = RomSession::new(reader);

    let error = session.inspect().await.unwrap_err();

    assert!(
        error.contains("does not match the supported X3/X4 layout"),
        "{error}"
    );
    assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn missing_partition_entry_is_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    reader.flash[partition_entry(5)].fill(0xff);
    reader.flash[partition_entry(PARTITION_COUNT)].fill(0xff);

    strict_layout_rejected(reader).await;
}

#[tokio::test]
async fn reordered_partition_entries_are_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    let first: [u8; PARTITION_ENTRY_SIZE] = reader.flash[partition_entry(0)].try_into().unwrap();
    let second: [u8; PARTITION_ENTRY_SIZE] = reader.flash[partition_entry(1)].try_into().unwrap();
    reader.flash[partition_entry(0)].copy_from_slice(&second);
    reader.flash[partition_entry(1)].copy_from_slice(&first);

    strict_layout_rejected(reader).await;
}

#[tokio::test]
async fn renamed_partition_entry_is_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    reader.flash[partition_entry(2).start + 12] = b'x';

    strict_layout_rejected(reader).await;
}

#[tokio::test]
async fn flagged_partition_entry_is_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    let flags = partition_entry(4).start + 28;
    reader.flash[flags..flags + 4].copy_from_slice(&1_u32.to_le_bytes());

    strict_layout_rejected(reader).await;
}

#[tokio::test]
async fn wrong_recovery_geometry_is_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    let app1 = partition_entry(3).start;
    reader.flash[app1 + 8..app1 + 12].copy_from_slice(&0x63_0000_u32.to_le_bytes());
    reader.finish_partition_table();
    let mut session = RomSession::new(reader);

    let error = session.inspect().await.unwrap_err();

    assert!(error.contains("does not match the supported X3/X4 layout"));
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn bootloader_fallback_mismatch_is_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    reader.set_booted(0x65_0000, 0x64_0000);
    let mut session = RomSession::new(reader);

    let error = session.inspect().await.unwrap_err();

    assert!(error.contains("selected one app partition but started another"));
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn interrupted_confirmation_resynchronizes_only_after_old_slot_publication() {
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    let mut session = RomSession::new(unconfirmed_reader(OTA_PENDING_VERIFY, &firmware));
    let plan = retry_plan(&mut session).await;
    session.channel.fail_after = Some((FLASH_DATA, 0));

    assert!(session.confirm(&plan, &firmware).await.is_err());
    assert_eq!(
        parse_ota_record(&session.channel.flash[0xf000..0xf020]),
        None
    );
    session.channel.operations.clear();
    session.channel.flash_begins.clear();

    assert!(matches!(
        session.inspect_for_resume().await.unwrap(),
        RetryInspection::StableBootMismatch
    ));
    // Re-entering recovery before the rollback boot publishes RTC remains retry-only.
    assert!(matches!(
        session.inspect_for_resume().await.unwrap(),
        RetryInspection::StableBootMismatch
    ));
    assert!(session.channel.flash_begins.is_empty());
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    assert!(!session.channel.operations.contains(&FLASH_DATA));

    session.channel.set_booted(0x1_0000, 0x64_0000);
    let RetryInspection::Action(RecoveryAction::Install(recovered)) =
        session.inspect_for_resume().await.unwrap()
    else {
        panic!("expected a stable install action after RTC publication");
    };
    assert_eq!(recovered.booted.offset, 0x1_0000);
    assert_eq!(recovered.destination.offset, 0x65_0000);
    assert!(session.channel.flash_begins.is_empty());
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn retained_mismatch_without_a_stable_record_is_not_resumable() {
    let mut reader = MockReader::unlocked();
    reader.flash[0xe000..0x1_0000].fill(0xff);
    reader.set_booted(0x65_0000, 0x64_0000);
    let mut session = RomSession::new(reader);

    let error = session.inspect_for_resume().await.unwrap_err();

    assert!(error.contains("selected one app partition"), "{error}");
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn an_unreadable_boot_record_falls_back_to_the_derived_slot() {
    for mutation in 0..5 {
        let mut reader = MockReader::unlocked();
        match mutation {
            0 => reader.retained_boot[4] ^= 1,
            1 => reader.retained_boot.fill(u32::MAX),
            2 => reader.set_booted(0x1_0000, 0x63_0000),
            3 => {
                reader.retained_boot[2] = 0;
                reader.seal_booted();
            }
            4 => {
                reader.retained_boot[2] |= 2 << 16 | 1 << 24;
                reader.seal_booted();
            }
            _ => unreachable!(),
        }
        let mut session = RomSession::new(reader);

        // Firmware that does not reserve the bootloader's RTC range overwrites
        // this record, so refusing here would leave no route back from the
        // browser. The OTA records plus the app header in that slot stand in.
        let plan = session.inspect().await.expect("install stays possible");

        assert_eq!(plan.boot_proof, BootProof::Derived, "mutation {mutation}");
        assert_eq!(
            plan.booted,
            FlashRegion {
                offset: 0x1_0000,
                size: 0x64_0000,
            },
            "mutation {mutation}"
        );
        assert_ne!(plan.destination, plan.booted, "mutation {mutation}");
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }
}

/// The fallback covers inspection only. Marking an image valid still demands a
/// record this firmware wrote itself, so a reader can never be confirmed on the
/// strength of a derived guess.
#[tokio::test]
async fn confirmation_still_demands_a_valid_retained_boot_record() {
    let firmware = image(512);
    let mut session = RomSession::new(MockReader::unlocked());
    let plan = session.inspect().await.unwrap();
    session.install(&plan, &firmware, |_| {}).await.unwrap();
    let RecoveryAction::Confirm(confirmation) = session.inspect_for_retry().await.unwrap() else {
        panic!("expected a confirmation plan after installing");
    };
    session.channel.set_booted(
        confirmation.destination.offset,
        confirmation.destination.size,
    );
    session.channel.set_healthy(true);
    session.confirm(&confirmation, &firmware).await.unwrap();

    let mut clobbered = RomSession::new(MockReader::unlocked());
    let plan = clobbered.inspect().await.unwrap();
    clobbered.install(&plan, &firmware, |_| {}).await.unwrap();
    let RecoveryAction::Confirm(confirmation) = clobbered.inspect_for_retry().await.unwrap() else {
        panic!("expected a confirmation plan after installing");
    };
    clobbered.channel.set_booted(
        confirmation.destination.offset,
        confirmation.destination.size,
    );
    clobbered.channel.set_healthy(true);
    clobbered.channel.retained_boot[4] ^= 1;

    let error = clobbered
        .confirm(&confirmation, &firmware)
        .await
        .unwrap_err();

    assert!(error.contains("retained boot record"), "{error}");
}

#[tokio::test]
async fn documented_factory_reset_flag_is_allowed_in_the_boot_record() {
    let mut reader = MockReader::unlocked();
    reader.retained_boot[2] |= 1 << 16;
    reader.seal_booted();
    let mut session = RomSession::new(reader);

    assert!(session.inspect().await.is_ok());
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn another_firmware_custom_word_is_unhealthy_but_compatible() {
    let mut reader = MockReader::unlocked();
    reader.retained_boot[3] = 0x1234_5678;
    let mut session = RomSession::new(reader);

    assert!(matches!(
        session.inspect_for_retry().await.unwrap(),
        RecoveryAction::Install(_)
    ));
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn new_and_pending_records_expose_boot_and_health_for_safe_resume() {
    let firmware = image(512);
    for state in [OTA_NEW, OTA_PENDING_VERIFY] {
        let mut session = RomSession::new(unconfirmed_reader(state, &firmware));
        let RecoveryAction::Confirm(plan) = session.inspect_for_retry().await.unwrap() else {
            panic!("expected confirmation state");
        };
        assert_eq!(plan.booted, plan.destination);
        assert!(plan.healthy);
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));

        session.channel.set_booted(0x1_0000, 0x64_0000);
        let RetryInspection::Action(RecoveryAction::Confirm(plan)) =
            session.inspect_for_resume().await.unwrap()
        else {
            panic!("expected resumable confirmation state");
        };
        assert_ne!(plan.booted, plan.destination);
        assert!(!plan.healthy);
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    }
}

async fn unconfirmed_active_image_is_rejected(state: u32) {
    let mut reader = MockReader::unlocked();
    reader.flash[0xf000..0xf020].copy_from_slice(&ota_record(2, state));
    reader.set_booted(0x65_0000, 0x64_0000);
    let mut session = RomSession::new(reader);

    let error = session.inspect().await.unwrap_err();

    assert!(error.contains("not confirmed"));
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
}

#[tokio::test]
async fn new_active_image_preserves_the_rollback_slot() {
    unconfirmed_active_image_is_rejected(OTA_NEW).await;
}

#[tokio::test]
async fn pending_active_image_preserves_the_rollback_slot() {
    unconfirmed_active_image_is_rejected(OTA_PENDING_VERIFY).await;
}

#[tokio::test]
async fn confirmation_rechecks_the_retained_boot_slot() {
    let firmware = image(512);
    let mut session = RomSession::new(unconfirmed_reader(OTA_NEW, &firmware));
    let plan = retry_plan(&mut session).await;
    let metadata = session.channel.flash[0xe000..0x1_0000].to_vec();
    session.channel.set_booted(0x1_0000, 0x64_0000);
    session.channel.operations.clear();

    let error = session.confirm(&plan, &firmware).await.unwrap_err();

    assert!(error.contains("unknown boot partition"), "{error}");
    assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
    assert!(session.channel.flash_begins.is_empty());
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn missing_or_stale_health_proof_cannot_write_confirmation() {
    let firmware = image(512);
    for stale_slot in [false, true] {
        let mut session = RomSession::new(unconfirmed_reader(OTA_PENDING_VERIFY, &firmware));
        let plan = retry_plan(&mut session).await;
        if stale_slot {
            session.channel.set_booted(0x1_0000, 0x64_0000);
            session.channel.set_healthy(true);
        } else {
            session.channel.set_healthy(false);
        }
        let metadata = session.channel.flash[0xe000..0x1_0000].to_vec();
        session.channel.operations.clear();
        session.channel.flash_begins.clear();

        assert!(session.confirm(&plan, &firmware).await.is_err());
        assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
        assert!(session.channel.flash_begins.is_empty());
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }
}

#[tokio::test]
async fn confirmation_rechecks_health_immediately_before_metadata_write() {
    let firmware = image(512);
    let mut session = RomSession::new(unconfirmed_reader(OTA_NEW, &firmware));
    let plan = retry_plan(&mut session).await;
    let metadata = session.channel.flash[0xe000..0x1_0000].to_vec();
    session.channel.clear_health_after_digest = true;
    session.channel.operations.clear();
    session.channel.flash_begins.clear();

    let error = session.confirm(&plan, &firmware).await.unwrap_err();

    assert!(error.contains("verified status response"), "{error}");
    assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
    assert!(session.channel.flash_begins.is_empty());
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn equal_ota_sequences_are_rejected_without_writing() {
    for (left, right) in [
        (OTA_VALID, OTA_VALID),
        (OTA_NEW, OTA_PENDING_VERIFY),
        (OTA_VALID, OTA_NEW),
    ] {
        let mut reader = MockReader::unlocked();
        reader.flash[0xe000..0xe020].copy_from_slice(&ota_record(1, left));
        reader.flash[0xf000..0xf020].copy_from_slice(&ota_record(1, right));
        let metadata = reader.flash[0xe000..0x1_0000].to_vec();
        let mut session = RomSession::new(reader);

        let error = session.inspect_for_retry().await.unwrap_err();

        assert!(error.contains("same sequence"), "{error}");
        assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
        assert!(!session.channel.operations.contains(&FLASH_BEGIN));
        assert!(!session.channel.operations.contains(&FLASH_DATA));
    }
}

async fn confirmation_updates_only_active_metadata(state: u32) {
    let firmware = image(WRITE_BLOCK_SIZE + 37);
    let mut session = RomSession::new(unconfirmed_reader(state, &firmware));
    let plan = retry_plan(&mut session).await;
    let before = session.channel.flash.clone();
    session.channel.flash_begins.clear();

    session.confirm(&plan, &firmware).await.unwrap();

    assert_eq!(session.channel.flash_begins, [0xf000]);
    assert_eq!(&session.channel.flash[..0xf000], &before[..0xf000]);
    assert_eq!(&session.channel.flash[0x1_0000..], &before[0x1_0000..]);
    let confirmed = parse_ota_record(&session.channel.flash[0xf000..0xf020]).unwrap();
    assert_eq!(confirmed.sequence, 2);
    assert_eq!(confirmed.state, OTA_VALID);
}

#[tokio::test]
async fn new_retry_confirms_only_the_active_metadata_record() {
    confirmation_updates_only_active_metadata(OTA_NEW).await;
}

#[tokio::test]
async fn pending_retry_confirms_only_the_active_metadata_record() {
    confirmation_updates_only_active_metadata(OTA_PENDING_VERIFY).await;
}

#[tokio::test]
async fn bad_candidate_digest_preserves_pending_metadata() {
    let firmware = image(512);
    let mut session = RomSession::new(unconfirmed_reader(OTA_PENDING_VERIFY, &firmware));
    let plan = retry_plan(&mut session).await;
    let metadata = session.channel.flash[0xe000..0x1_0000].to_vec();
    session.channel.flash_begins.clear();
    session.channel.bad_digest = true;

    assert!(session.confirm(&plan, &firmware).await.is_err());

    assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
    assert!(session.channel.flash_begins.is_empty());
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn stale_confirmation_plan_preserves_changed_ota_state() {
    let firmware = image(512);
    let mut session = RomSession::new(unconfirmed_reader(OTA_NEW, &firmware));
    let plan = retry_plan(&mut session).await;
    session.channel.flash[0xf000..0xf020].copy_from_slice(&ota_record(2, OTA_PENDING_VERIFY));
    let metadata = session.channel.flash[0xe000..0x1_0000].to_vec();
    session.channel.flash_begins.clear();

    let error = session.confirm(&plan, &firmware).await.unwrap_err();

    assert!(error.contains("OTA state changed"), "{error}");
    assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
    assert!(session.channel.flash_begins.is_empty());
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn equal_sequences_invalidate_confirmation_without_writing() {
    let firmware = image(512);
    let mut session = RomSession::new(unconfirmed_reader(OTA_NEW, &firmware));
    let plan = retry_plan(&mut session).await;
    session.channel.flash[0xe000..0xe020].copy_from_slice(&ota_record(2, OTA_VALID));
    let metadata = session.channel.flash[0xe000..0x1_0000].to_vec();
    session.channel.operations.clear();
    session.channel.flash_begins.clear();

    let error = session.confirm(&plan, &firmware).await.unwrap_err();

    assert!(error.contains("OTA state changed"), "{error}");
    assert_eq!(&session.channel.flash[0xe000..0x1_0000], metadata);
    assert!(session.channel.flash_begins.is_empty());
    assert!(!session.channel.operations.contains(&FLASH_BEGIN));
    assert!(!session.channel.operations.contains(&FLASH_DATA));
}

#[tokio::test]
async fn extra_partition_entry_is_rejected_before_writing() {
    let mut reader = MockReader::unlocked();
    reader.flash[partition_entry(PARTITION_COUNT)].fill(0xff);
    reader.partition("extra", 0, 0x12, 0x1000, 0x1000);

    strict_layout_rejected(reader).await;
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

/// Replays the way Chromium's Web Serial hands over an ESP32-C3 boot: many
/// tiny chunks of ROM, bootloader and firmware log arriving back to back, and
/// a debug loop that only starts reading commands once the app is up. Bytes
/// written before then land in a RX FIFO nobody drains and are lost.
struct BootingReader {
    clock: Rc<Cell<f64>>,
    chatter: VecDeque<(f64, Vec<u8>)>,
    app_ready_at: f64,
    answer: VecDeque<(f64, Vec<u8>)>,
    reads: usize,
    writes: usize,
}

impl BootingReader {
    fn new(chatter: Vec<(f64, Vec<u8>)>, app_ready_at: f64) -> (Self, Rc<Cell<f64>>) {
        let clock = Rc::new(Cell::new(0.0));
        let reader = Self {
            clock: Rc::clone(&clock),
            chatter: chatter.into(),
            app_ready_at,
            answer: VecDeque::new(),
            reads: 0,
            writes: 0,
        };
        (reader, clock)
    }

    fn identity_response(&mut self, at: f64) {
        self.answer.push_back((at, status_line().into_bytes()));
        self.answer
            .push_back((at + 1.0, b"[DBG] status complete\n".to_vec()));
    }

    fn next_due(&self) -> Option<f64> {
        match (self.chatter.front(), self.answer.front()) {
            (Some((chatter, _)), Some((answer, _))) => Some(chatter.min(*answer)),
            (Some((chatter, _)), None) => Some(*chatter),
            (None, Some((answer, _))) => Some(*answer),
            (None, None) => None,
        }
    }
}

impl SerialChannel for BootingReader {
    async fn write(&mut self, bytes: &[u8]) -> FlashResult<()> {
        self.writes += 1;
        let now = self.clock.get();
        if bytes == b"status\n" && now >= self.app_ready_at && self.answer.is_empty() {
            self.identity_response(now + 5.0);
        }
        Ok(())
    }

    async fn read(&mut self, timeout_ms: u32) -> FlashResult<Vec<u8>> {
        self.reads += 1;
        let deadline = self.clock.get() + f64::from(timeout_ms);
        let Some(due) = self.next_due().filter(|due| *due <= deadline) else {
            self.clock.set(deadline);
            return Err(READ_TIMEOUT.into());
        };
        self.clock.set(due.max(self.clock.get()));
        let from_chatter = self.chatter.front().is_some_and(|(at, _)| {
            *at <= due && self.answer.front().is_none_or(|(a, _)| *at <= *a)
        });
        let (_, bytes) = if from_chatter {
            self.chatter.pop_front()
        } else {
            self.answer.pop_front()
        }
        .expect("a due chunk exists");
        Ok(bytes)
    }
}

fn status_line() -> String {
    format!(
        "[DBG] status firmware_version=0.1.3 commit={} image_id={} activity=home heap_free=114228\n",
        "ab".repeat(20),
        "cd".repeat(32),
    )
}

/// The captured shape of a real X3 boot as Chromium delivered it: 46 chunks,
/// several of them a single byte, all inside the first 400ms.
fn captured_boot_chatter() -> Vec<(f64, Vec<u8>)> {
    let mut chatter = vec![
        (
            70.0,
            b"I (207) esp_image: segment 1: paddr=006e5a38\r\n".to_vec(),
        ),
        (
            73.2,
            b"I (209) esp_image: segment 2: paddr=006e6fe0\r\n".to_vec(),
        ),
        (
            80.5,
            b"I (212) esp_image: segment 3: paddr=006e82e0".to_vec(),
        ),
        (80.6, b"\r\n".to_vec()),
        (
            87.9,
            b"I (223) esp_image: segment 4: paddr=006f0020\r\n".to_vec(),
        ),
        (
            188.8,
            b"I (326) boot: Loaded app from partition at offset 0x650000\r\n".to_vec(),
        ),
        (
            189.0,
            b"I (326) boot: Disabling RNG early entropy source...\r\n".to_vec(),
        ),
        (212.5, b"\n[BOOT] ferris-reader".to_vec()),
        (212.6, b" v0.1.3 on Xteink ESP32-C3\n".to_vec()),
    ];
    // The remainder of the log arrives as the byte-at-a-time dribble that made
    // an attempt-counted budget expire in under half a second.
    let dribble: [&[u8]; 20] = [
        b"[HW] X",
        b"3 probe: pass1=3",
        b"(bq=true",
        b" rtc=true",
        b" imu=true) pass2=",
        b"3(bq=true",
        b" rtc=true",
        b" imu=true); detected ",
        b"Xteink X3",
        b"\n",
        b"[IMU] QMI8658 ready: accel x=",
        b"1681",
        b" y=1252",
        b" z=-",
        b"16795",
        b" -> FaceUp",
        b"\n",
        b"[BAT] BQ27220: ",
        b"100",
        b"% 4310mV -30mA\n",
    ];
    for (index, bytes) in dribble.iter().enumerate() {
        chatter.push((219.0 + index as f64 * 0.1, bytes.to_vec()));
    }
    chatter.push((377.4, b"[PANEL] UC8253 initialized (792x528)".to_vec()));
    chatter.push((377.5, b"\n".to_vec()));
    chatter.push((387.3, b"[SD] c".to_vec()));
    chatter
}

#[tokio::test]
async fn identity_query_outlasts_a_boot_log_delivered_in_tiny_chunks() {
    let chatter = captured_boot_chatter();
    assert!(chatter.len() > 20, "the capture must dribble, not stream");
    let (mut reader, clock) = BootingReader::new(chatter, 5_400.0);

    let identity = query_identity(&mut reader, || clock.get(), IDENTITY_BUDGET_MS)
        .await
        .unwrap();

    assert_eq!(identity.firmware_version, "0.1.3");
    assert_eq!(identity.commit, "ab".repeat(20));
    assert_eq!(identity.image_id, "cd".repeat(32));
    // The boot log alone burned more reads than the old 40-attempt budget had,
    // and the answer only arrived seconds after the last of it.
    assert!(reader.reads > 40, "reads: {}", reader.reads);
    assert!(clock.get() >= 5_400.0, "gave up at {}ms", clock.get());
}

#[tokio::test]
async fn identity_query_repeats_status_until_the_reader_listens() {
    let (mut reader, clock) = BootingReader::new(captured_boot_chatter(), 5_400.0);

    query_identity(&mut reader, || clock.get(), IDENTITY_BUDGET_MS)
        .await
        .unwrap();

    // The first `status` is written into a RX FIFO the ROM loader never drains,
    // so only a resend after the app came up can have produced the answer.
    assert!(reader.writes > 1, "writes: {}", reader.writes);
}

#[tokio::test]
async fn identity_query_gives_up_on_the_wall_clock_not_the_read_count() {
    let never_ready = f64::INFINITY;
    let (mut reader, clock) = BootingReader::new(captured_boot_chatter(), never_ready);

    let error = query_identity(&mut reader, || clock.get(), IDENTITY_BUDGET_MS)
        .await
        .unwrap_err();

    assert_eq!(
        error,
        "The reader firmware did not report a valid identity before the timeout."
    );
    assert!(
        clock.get() >= IDENTITY_BUDGET_MS,
        "gave up at {}ms",
        clock.get()
    );
}

#[tokio::test]
async fn identity_query_survives_more_boot_log_than_it_retains() {
    let mut chatter: Vec<(f64, Vec<u8>)> = (0..600)
        .map(|index| (f64::from(index) * 4.0, vec![b'x'; 128]))
        .collect();
    chatter.push((2_500.0, b"\n".to_vec()));
    let flooded: usize = chatter.iter().map(|(_, bytes)| bytes.len()).sum();
    assert!(flooded > 32 * 1024, "flood must exceed the retained window");
    let (mut reader, clock) = BootingReader::new(chatter, 0.0);

    let identity = query_identity(&mut reader, || clock.get(), IDENTITY_BUDGET_MS)
        .await
        .unwrap();

    assert_eq!(identity.firmware_version, "0.1.3");
}

/// A reader that has run third-party firmware comes back with this record: the
/// other firmware does not reserve the RTC range the rollback bootloader owns,
/// so it writes its own live data there. These are the words read off a real
/// X3 in that state. The advice to boot normally cannot help - the next normal
/// boot overwrites the record again - so the message has to name cable
/// recovery as well.
#[test]
fn a_clobbered_boot_record_points_at_cable_recovery() {
    let slots = [
        FlashRegion {
            offset: 0x1_0000,
            size: 0x64_0000,
        },
        FlashRegion {
            offset: 0x65_0000,
            size: 0x64_0000,
        },
    ];
    let clobbered = [0, 0x2455_b21f, 1, 0, 0x3be4_bee8];

    let error = bootloader::booted_region(clobbered, slots).unwrap_err();

    assert!(error.contains("retained boot record"), "{error}");
    assert!(error.contains("other firmware"), "{error}");
    assert!(error.contains("cable recovery"), "{error}");
    assert!(!error.contains("before installing"), "{error}");
}

/// A reader still running its application answers nothing a SLIP command can
/// parse, so the reads simply time out. Reporting that raw timeout tells the
/// user the reader stopped responding, when what happened is that it never
/// reached the ROM loader - and the fix for that is to repeat the recovery
/// sequence, not to reconnect the cable.
struct SilentReader;

impl SerialChannel for SilentReader {
    async fn write(&mut self, _bytes: &[u8]) -> FlashResult<()> {
        Ok(())
    }

    async fn read(&mut self, _timeout_ms: u32) -> FlashResult<Vec<u8>> {
        Err(READ_TIMEOUT.into())
    }
}

#[tokio::test]
async fn a_reader_that_never_reaches_the_rom_loader_says_so() {
    RomSession::new(MockReader::unlocked())
        .confirm_recovery()
        .await
        .expect("a reader in the ROM loader answers");

    let error = RomSession::new(SilentReader)
        .confirm_recovery()
        .await
        .unwrap_err();

    assert!(
        error.starts_with("The reader did not enter USB recovery mode"),
        "{error}"
    );
    assert_ne!(error, READ_TIMEOUT);
}

/// The two records read off an X4 after CrossPoint was installed over an
/// earlier ferris install: our own legacy record, and CrossPoint's stock one.
fn crosspoint_over_ferris_records() -> ([u8; 32], [u8; 32]) {
    let mut legacy = [0xff; 32];
    legacy[..4].copy_from_slice(&2_u32.to_le_bytes());
    legacy[OTA_CRC_OFFSET..].copy_from_slice(&ota_crc(2).to_le_bytes());

    let mut stock = [0xff; 32];
    stock[..4].copy_from_slice(&3_u32.to_le_bytes());
    stock[24..28].copy_from_slice(&OTA_NEW.to_le_bytes());
    stock[OTA_CRC_OFFSET..].copy_from_slice(&ota_crc(3).to_le_bytes());
    (legacy, stock)
}

/// Neither record can satisfy the hardened forms, so the rollback parser reads
/// a populated `otadata` as blank. That is correct for the rollback path - it
/// must not trust records it cannot verify - but a reader without the reviewed
/// bootloader has to be read the way its own updater wrote it.
#[test]
fn stock_records_are_invisible_to_the_hardened_parser_but_not_the_stock_one() {
    let (legacy, stock) = crosspoint_over_ferris_records();

    assert_eq!(parse_ota_records(&legacy, &stock), [None, None]);

    let records = parse_stock_ota_records(&legacy, &stock);
    assert_eq!(
        records,
        [
            Some(OtaRecord {
                sequence: 2,
                state: u32::MAX
            }),
            Some(OtaRecord {
                sequence: 3,
                state: OTA_NEW
            }),
        ]
    );
}

/// Reading those records as absent made the installer pick a sequence that
/// loses to the record actually in control: the write succeeded, verified, and
/// the reader still booted its old firmware while the installer reported
/// success. The activating sequence has to beat every sequence present.
#[test]
fn activation_outranks_the_records_already_on_the_reader() {
    let (legacy, stock) = crosspoint_over_ferris_records();
    let reader = MockReader::unlocked();
    let start = PARTITION_TABLE_OFFSET as usize;
    let layout =
        PartitionLayout::parse(&reader.flash[start..start + PARTITION_TABLE_SIZE]).unwrap();
    let booted = FlashRegion {
        offset: 0x1_0000,
        size: 0x64_0000,
    };

    let blind = layout
        .retry_action(
            parse_ota_records(&legacy, &stock),
            3,
            booted,
            false,
            true,
            BootProof::Derived,
        )
        .unwrap();
    let RecoveryAction::Install(blind) = blind else {
        panic!("expected an install plan");
    };
    assert!(blind.next_sequence <= 3, "the bug: {}", blind.next_sequence);

    let seeing = layout
        .retry_action(
            parse_stock_ota_records(&legacy, &stock),
            3,
            booted,
            false,
            true,
            BootProof::Derived,
        )
        .unwrap();
    let RecoveryAction::Install(seeing) = seeing else {
        panic!("expected an install plan");
    };
    assert!(
        seeing.next_sequence > 3,
        "activation must outrank seq 3, got {}",
        seeing.next_sequence
    );
    // CrossPoint booted from app0, so ferris belongs in the other slot.
    assert_eq!(seeing.destination.offset, 0x65_0000);
}

/// The browser rejects the chooser identically whether the reader was cancelled
/// or was never listed, so one message serves both. A reader running stock
/// firmware stops presenting its USB interface once flashed and only returns
/// when woken by hand - the one case where an empty chooser is not just a
/// missing cable. Check the ordinary cause first, then that one.
#[test]
fn an_empty_chooser_explains_the_cable_before_the_wake_step() {
    let ui = include_str!("browser/ui.rs");
    let message = ui
        .split("const EMPTY_CHOOSER: &str = \"")
        .nth(1)
        .expect("the message is a named constant so its wording can be checked")
        .split('"')
        .next()
        .unwrap();

    assert!(message.starts_with("Cancelled safely. Nothing was written."));
    let cable = message.find("USB-C data cable").expect("names the cable");
    let wake = message.find("press Reset").expect("names the wake step");
    assert!(
        cable < wake,
        "check the cable before the wake step: {message}"
    );
    assert!(message.contains("3-5 seconds"), "{message}");
    // A run-together continuation would leave doubled or missing spacing.
    assert!(!message.contains("  "), "{message}");
    assert!(ui.contains("self.message(EMPTY_CHOOSER);"));
}
