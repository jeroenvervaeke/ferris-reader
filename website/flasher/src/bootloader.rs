use sha2::{Digest, Sha256};

use crate::{FlashRegion, FlashResult};

pub(crate) const OFFSET: u32 = 0;
pub(crate) const LENGTH: usize = 21_744;
const SHA256: [u8; 32] = [
    0x7a, 0xa5, 0x0c, 0xc0, 0x97, 0x76, 0x3a, 0x47, 0xd0, 0x0a, 0x77, 0x00, 0xdf, 0x5b, 0x17, 0x2c,
    0x9b, 0x3d, 0xf4, 0xc9, 0x40, 0xfb, 0xf4, 0x98, 0x4a, 0xb7, 0x49, 0x65, 0x60, 0xc9, 0xc5, 0x5e,
];
pub(crate) const RETAINED_BASE: u32 = 0x5000_1fe8;
pub(crate) const RETAINED_WORDS: usize = 5;
pub(crate) const HEALTH_MARKER: u32 = 0x4652_4f4b;

pub(crate) fn validate(bytes: &[u8]) -> FlashResult<()> {
    if bytes.len() == LENGTH && Sha256::digest(bytes).as_slice() == SHA256 {
        Ok(())
    } else {
        Err(
            "This reader needs the supported rollback bootloader; provision it by cable first."
                .into(),
        )
    }
}

pub(crate) fn booted_region(
    words: [u32; RETAINED_WORDS],
    slots: [FlashRegion; 2],
) -> FlashResult<(FlashRegion, bool)> {
    let mut protected = [0; 12];
    for (bytes, word) in protected.chunks_exact_mut(4).zip(words) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    let counter_and_flags = words[2];
    if words[4] == u32::MAX
        || crc32(&protected) != words[4]
        || counter_and_flags & 0xffff == 0
        || counter_and_flags & 0xfffe_0000 != 0
    {
        return Err("The rollback bootloader's retained boot record is invalid. Boot the reader normally and try again. If the reader has run other firmware, that firmware overwrote the record and only cable recovery can restore it.".into());
    }
    let healthy = words[3] == HEALTH_MARKER;
    slots
        .into_iter()
        .find(|slot| slot.offset == words[0] && slot.size == words[1])
        .map(|slot| (slot, healthy))
        .ok_or_else(|| {
            "The rollback bootloader reported an unknown boot partition; use cable recovery.".into()
        })
}

pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}
