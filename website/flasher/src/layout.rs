use md5::{Digest, Md5};

use crate::{FlashRegion, FlashResult, InstallPlan};

pub(crate) const PARTITION_TABLE_OFFSET: u32 = 0x8000;
pub(crate) const PARTITION_TABLE_SIZE: usize = 0xc00;
pub(crate) const SECTOR_SIZE: usize = 0x1000;
pub(crate) const MAX_FLASH_ADDRESS: u32 = 0x0100_0000;

pub(crate) struct PartitionLayout {
    pub(crate) slots: [FlashRegion; 2],
    pub(crate) metadata: FlashRegion,
    regions: Vec<FlashRegion>,
}

impl PartitionLayout {
    pub(crate) fn parse(bytes: &[u8]) -> FlashResult<Self> {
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
                (0, 0x10) => set_region(
                    &mut slots[0],
                    region,
                    "The reader has duplicate recovery slot A entries.",
                )?,
                (0, 0x11) => set_region(
                    &mut slots[1],
                    region,
                    "The reader has duplicate recovery slot B entries.",
                )?,
                (1, 0) => set_region(
                    &mut metadata,
                    region,
                    "The reader has duplicate OTA metadata entries.",
                )?,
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

    pub(crate) fn plan(
        &self,
        records: [Option<u32>; 2],
        chip_revision: u16,
    ) -> FlashResult<InstallPlan> {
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

pub(crate) fn ota_sequence(bytes: &[u8]) -> Option<u32> {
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

pub(crate) fn ota_record(sequence: u32) -> [u8; 32] {
    let mut bytes = [0xff; 32];
    bytes[..4].copy_from_slice(&sequence.to_le_bytes());
    bytes[28..].copy_from_slice(&ota_crc(sequence).to_le_bytes());
    bytes
}

pub(crate) fn ota_crc(sequence: u32) -> u32 {
    let mut crc = 0_u32;
    for byte in sequence.to_le_bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}
