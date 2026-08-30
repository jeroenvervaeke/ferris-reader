use md5::{Digest, Md5};

use crate::{FlashRegion, FlashResult};

mod ota;
mod records;

#[cfg(test)]
pub(crate) use ota::ota_crc;
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) use ota::OTA_PENDING_VERIFY;
pub(crate) use ota::{
    confirmation_is_current, legacy_ota_record, ota_record, OtaRecord, OTA_CRC_OFFSET, OTA_NEW,
    OTA_VALID,
};
#[cfg(test)]
pub(crate) use records::parse_ota_record;
pub(crate) use records::{parse_ota_records, parse_stock_ota_records};

pub(crate) const PARTITION_TABLE_OFFSET: u32 = 0x8000;
pub(crate) const PARTITION_TABLE_SIZE: usize = 0xc00;
pub(crate) const SECTOR_SIZE: usize = 0x1000;
pub(crate) const MAX_FLASH_ADDRESS: u32 = 0x0100_0000;

#[derive(Clone, Copy)]
struct PartitionSpec {
    label: &'static [u8],
    kind: u8,
    subtype: u8,
    offset: u32,
    size: u32,
}

const PARTITIONS: [PartitionSpec; 6] = [
    PartitionSpec {
        label: b"nvs",
        kind: 1,
        subtype: 2,
        offset: 0x9000,
        size: 0x5000,
    },
    PartitionSpec {
        label: b"otadata",
        kind: 1,
        subtype: 0,
        offset: 0xe000,
        size: 0x2000,
    },
    PartitionSpec {
        label: b"app0",
        kind: 0,
        subtype: 0x10,
        offset: 0x1_0000,
        size: 0x64_0000,
    },
    PartitionSpec {
        label: b"app1",
        kind: 0,
        subtype: 0x11,
        offset: 0x65_0000,
        size: 0x64_0000,
    },
    PartitionSpec {
        label: b"spiffs",
        kind: 1,
        subtype: 0x82,
        offset: 0xc9_0000,
        size: 0x36_0000,
    },
    PartitionSpec {
        label: b"coredump",
        kind: 1,
        subtype: 3,
        offset: 0xff_0000,
        size: 0x1_0000,
    },
];

pub(crate) struct PartitionLayout {
    pub(crate) slots: [FlashRegion; 2],
    pub(crate) metadata: FlashRegion,
    regions: Vec<FlashRegion>,
}

impl PartitionLayout {
    pub(crate) fn parse(bytes: &[u8]) -> FlashResult<Self> {
        if bytes.len() != PARTITION_TABLE_SIZE {
            return Err("The reader partition table has an invalid size.".into());
        }
        let mut regions = Vec::new();
        let mut table_hash = Md5::new();
        let mut has_hash = false;
        let mut entries = bytes.chunks_exact(32);

        while let Some(entry) = entries.next() {
            if entry.iter().all(|byte| *byte == 0xff) {
                break;
            }
            match u16::from_le_bytes([entry[0], entry[1]]) {
                0xebeb => {
                    if table_hash.clone().finalize().as_slice() != &entry[16..32] {
                        return Err("The reader partition table checksum is invalid.".into());
                    }
                    if entries.any(|entry| !entry.iter().all(|byte| *byte == 0xff)) {
                        return Err(
                            "The reader partition table contains data after its checksum.".into(),
                        );
                    }
                    has_hash = true;
                    break;
                }
                0x50aa => table_hash.update(entry),
                _ => return Err("The reader partition table is corrupt.".into()),
            }
            let spec = PARTITIONS
                .get(regions.len())
                .ok_or("The reader partition table does not match the supported X3/X4 layout.")?;
            regions.push(parse_partition(entry, *spec)?);
        }
        if !has_hash {
            return Err("The reader partition table has no checksum.".into());
        }
        if regions.len() != PARTITIONS.len() {
            return Err(
                "The reader partition table does not match the supported X3/X4 layout.".into(),
            );
        }

        let layout = Self {
            slots: [regions[2], regions[3]],
            metadata: regions[1],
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
        Ok(())
    }
}

fn parse_partition(entry: &[u8], spec: PartitionSpec) -> FlashResult<FlashRegion> {
    let region = FlashRegion {
        offset: u32::from_le_bytes(entry[4..8].try_into().unwrap()),
        size: u32::from_le_bytes(entry[8..12].try_into().unwrap()),
    };
    let label = &entry[12..28];
    let label_matches =
        label.starts_with(spec.label) && label[spec.label.len()..].iter().all(|byte| *byte == 0);
    let flags = u32::from_le_bytes(entry[28..32].try_into().unwrap());
    if entry[2] != spec.kind
        || entry[3] != spec.subtype
        || region.offset != spec.offset
        || region.size != spec.size
        || !label_matches
        || flags != 0
    {
        return Err("The reader partition table does not match the supported X3/X4 layout.".into());
    }
    Ok(region)
}

fn overlaps(left: FlashRegion, right: FlashRegion) -> bool {
    left.offset < right.offset + right.size && right.offset < left.offset + left.size
}
