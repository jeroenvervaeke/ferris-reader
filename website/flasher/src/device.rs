use sha2::{Digest, Sha256};

use crate::{FlashRegion, FlashResult};

pub(crate) const ESP32_C3: u32 = 5;
const HEADER_SIZE: usize = 24;
const SEGMENT_HEADER_SIZE: usize = 8;
const APP_DESCRIPTOR_SIZE: usize = 256;
const APP_DESCRIPTOR_MAGIC: u32 = 0xabcd_5432;
const PROJECT_NAME: &str = "ferris-firmware";
const MMU_PAGE_SIZE: u32 = 0x1_0000;
const MEMORY_RANGES: [(u32, u32); 5] = [
    (0x3c00_0000, 0x3c80_0000), // DROM
    (0x3fc8_0000, 0x3fce_0000), // DRAM
    (0x4037_c000, 0x403e_0000), // IRAM
    (0x4200_0000, 0x4280_0000), // IROM
    (0x5000_0000, 0x5000_2000), // RTC memory
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ImageIdentity {
    pub(crate) version: String,
    pub(crate) elf_sha256: String,
}

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn validate_release_identity(
    version: &str,
    image_id: &str,
    commit: &str,
) -> FlashResult<()> {
    if version.is_empty()
        || version.len() >= 32
        || version.contains('\0')
        || !lowercase_hex(image_id, 64)
        || !lowercase_hex(commit, 40)
    {
        return Err("The release manifest has an invalid firmware identity.".into());
    }
    Ok(())
}

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn bind_release_identity(
    image: &ImageIdentity,
    version: &str,
    image_id: &str,
) -> FlashResult<()> {
    if image.version != version || image.elf_sha256 != image_id {
        return Err("The downloaded firmware identity does not match the release manifest.".into());
    }
    Ok(())
}

pub(crate) fn check_security(data: &[u8]) -> FlashResult<()> {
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
    Ok(())
}

pub(crate) fn validate_header(
    header: &[u8],
    destination: FlashRegion,
    chip_revision: u16,
) -> FlashResult<()> {
    if header.len() < HEADER_SIZE
        || header[0] != 0xe9
        || header[1] == 0
        || header[1] > 16
        || header[23] != 1
    {
        return Err("The released firmware image is invalid.".into());
    }
    if u16::from_le_bytes([header[12], header[13]]) != ESP32_C3 as u16 {
        return Err("The released firmware targets a different chip.".into());
    }
    if header.len() as u64 > u64::from(destination.size) {
        return Err("The released firmware does not fit this reader's recovery slot.".into());
    }
    let minimum = u16::from_le_bytes([header[15], header[16]]);
    let maximum = u16::from_le_bytes([header[17], header[18]]);
    if chip_revision < minimum || (maximum != 0 && maximum != u16::MAX && chip_revision > maximum) {
        return Err("The released firmware does not support this chip revision.".into());
    }
    let entry = word(header, 4).ok_or("The released firmware image is invalid.")?;
    if entry & 1 != 0 || !in_range(entry, 0, &MEMORY_RANGES[2..5]) {
        return Err("The released firmware has an invalid entry address.".into());
    }
    Ok(())
}

pub(crate) fn validate_image(
    image: &[u8],
    destination: FlashRegion,
    chip_revision: u16,
) -> FlashResult<ImageIdentity> {
    validate_header(image, destination, chip_revision)?;
    let invalid = || "The released firmware image is malformed.".to_owned();
    let mut cursor = HEADER_SIZE;
    let mut checksum = 0xef;
    let entry = word(image, 4).ok_or_else(invalid)?;
    let mut contains_entry = false;
    let mut identity = None;

    for segment in 0..image[1] {
        let data_start = cursor
            .checked_add(SEGMENT_HEADER_SIZE)
            .ok_or_else(invalid)?;
        let load = word(image, cursor).ok_or_else(invalid)?;
        let length = word(image, cursor.checked_add(4).ok_or_else(invalid)?).ok_or_else(invalid)?;
        if length & 3 != 0 || length >= 0x0100_0000 {
            return Err(invalid());
        }
        let length = usize::try_from(length).map_err(|_| invalid())?;
        let data_end = data_start.checked_add(length).ok_or_else(invalid)?;
        let data = image.get(data_start..data_end).ok_or_else(invalid)?;
        if segment == 0 {
            identity = Some(parse_identity(data)?);
        }
        if !valid_segment(load, u32::try_from(length).map_err(|_| invalid())?) {
            return Err("The released firmware has an invalid segment address.".into());
        }
        if mapped(load) {
            let physical = destination
                .offset
                .checked_add(u32::try_from(data_start).map_err(|_| invalid())?)
                .ok_or_else(invalid)?;
            if load % MMU_PAGE_SIZE != physical % MMU_PAGE_SIZE {
                return Err("The released firmware has a misaligned mapped segment.".into());
            }
        }
        let end = load
            .checked_add(u32::try_from(length).map_err(|_| invalid())?)
            .ok_or_else(invalid)?;
        contains_entry |= length > 0 && load <= entry && entry < end;
        checksum = data.iter().fold(checksum, |value, byte| value ^ byte);
        cursor = data_end;
    }

    if !contains_entry {
        return Err("The released firmware entry point is outside its segments.".into());
    }
    let checksum_end = cursor
        .checked_add(16)
        .map(|end| end & !15)
        .ok_or_else(invalid)?;
    let checksum_at = checksum_end.checked_sub(1).ok_or_else(invalid)?;
    if image
        .get(cursor..checksum_at)
        .is_none_or(|padding| padding.iter().any(|byte| *byte != 0))
        || image.get(checksum_at).copied() != Some(checksum)
    {
        return Err("The released firmware checksum is invalid.".into());
    }

    let expected_end = checksum_end.checked_add(32).ok_or_else(invalid)?;
    if image.len() != expected_end {
        return Err("The released firmware has truncated or trailing data.".into());
    }
    if Sha256::digest(&image[..checksum_end]).as_slice() != &image[checksum_end..expected_end] {
        return Err("The released firmware SHA-256 is invalid.".into());
    }
    identity.ok_or_else(invalid)
}

fn parse_identity(segment: &[u8]) -> FlashResult<ImageIdentity> {
    let descriptor = segment
        .get(..APP_DESCRIPTOR_SIZE)
        .ok_or("The released firmware has no complete ESP app descriptor.")?;
    if word(descriptor, 0) != Some(APP_DESCRIPTOR_MAGIC) {
        return Err("The released firmware has an invalid ESP app descriptor.".into());
    }
    let version = c_string(&descriptor[16..48])
        .filter(|value| !value.is_empty())
        .ok_or("The released firmware has an invalid version.")?;
    if c_string(&descriptor[48..80]) != Some(PROJECT_NAME) {
        return Err("The released firmware belongs to a different project.".into());
    }
    let elf = &descriptor[144..176];
    if elf.iter().all(|byte| *byte == 0) {
        return Err("The released firmware has no ELF identity.".into());
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut elf_sha256 = String::with_capacity(64);
    for byte in elf {
        elf_sha256.push(HEX[(byte >> 4) as usize] as char);
        elf_sha256.push(HEX[(byte & 15) as usize] as char);
    }
    Ok(ImageIdentity {
        version: version.to_owned(),
        elf_sha256,
    })
}

fn c_string(field: &[u8]) -> Option<&str> {
    let end = field.iter().position(|byte| *byte == 0)?;
    if field[end..].iter().any(|byte| *byte != 0) {
        return None;
    }
    std::str::from_utf8(&field[..end]).ok()
}

#[cfg(any(target_arch = "wasm32", test))]
fn lowercase_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn mapped(address: u32) -> bool {
    in_range(address, 0, &[MEMORY_RANGES[0], MEMORY_RANGES[3]])
}

fn valid_segment(address: u32, length: u32) -> bool {
    matches!(address, 0 | 4) || in_range(address, length, &MEMORY_RANGES)
}

fn in_range(address: u32, length: u32, ranges: &[(u32, u32)]) -> bool {
    address.checked_add(length).is_some_and(|end| {
        ranges
            .iter()
            .any(|&(low, high)| address >= low && address < high && end <= high)
    })
}
