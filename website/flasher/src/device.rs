use crate::{FlashRegion, FlashResult};

pub(crate) const ESP32_C3: u32 = 5;

pub(crate) fn check_security(data: &[u8]) -> FlashResult<u16> {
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

pub(crate) fn validate_image(
    image: &[u8],
    destination: FlashRegion,
    chip_revision: u16,
) -> FlashResult<()> {
    if image.len() < 24 || image[0] != 0xe9 || image[1] == 0 || image[1] > 16 {
        return Err("The released firmware image is invalid.".into());
    }
    if u16::from_le_bytes([image[12], image[13]]) != ESP32_C3 as u16 {
        return Err("The released firmware targets a different chip.".into());
    }
    if image.len() as u64 > u64::from(destination.size) {
        return Err("The released firmware does not fit this reader's recovery slot.".into());
    }
    let minimum = u16::from_le_bytes([image[15], image[16]]);
    let maximum = u16::from_le_bytes([image[17], image[18]]);
    if chip_revision < minimum || (maximum != 0 && maximum != u16::MAX && chip_revision > maximum) {
        return Err("The released firmware does not support this chip revision.".into());
    }
    Ok(())
}
