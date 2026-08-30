use super::PartitionLayout;
use crate::{BootProof, ConfirmationPlan, FlashRegion, FlashResult, InstallPlan, RecoveryAction};

pub(crate) const OTA_NEW: u32 = 0;
pub(crate) const OTA_PENDING_VERIFY: u32 = 1;
pub(crate) const OTA_VALID: u32 = 2;
const OTA_UNDEFINED: u32 = u32::MAX;
const OTA_INVALID: u32 = 3;
const OTA_ABORTED: u32 = 4;
pub(crate) const OTA_CRC_OFFSET: usize = 28;

#[cfg(any(test, target_arch = "wasm32"))]
impl RecoveryAction {
    pub(crate) fn rollback_install_for(&self, candidate: FlashRegion) -> Option<&InstallPlan> {
        match self {
            Self::Install(plan) if plan.destination == candidate && plan.booted != candidate => {
                Some(plan)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OtaRecord {
    pub(crate) sequence: u32,
    pub(crate) state: u32,
}

impl PartitionLayout {
    pub(crate) fn retry_action(
        &self,
        records: [Option<OtaRecord>; 2],
        chip_revision: u16,
        booted: FlashRegion,
        healthy: bool,
        legacy: bool,
        boot_proof: BootProof,
    ) -> FlashResult<RecoveryAction> {
        let active = active_record(records)?;
        if legacy {
            return Ok(RecoveryAction::Install(self.install_plan(
                active,
                chip_revision,
                booted,
                true,
                boot_proof,
            )?));
        }
        if let Some((sector, record)) = active {
            if record.sequence == 0 {
                return Err("The reader OTA sequence is invalid; use cable recovery.".into());
            }
            match record.state {
                OTA_NEW | OTA_PENDING_VERIFY => {
                    let slot = ((record.sequence - 1) % 2) as usize;
                    return Ok(RecoveryAction::Confirm(ConfirmationPlan {
                        destination: self.slots[slot],
                        booted,
                        healthy,
                        metadata_offset: self.metadata.offset,
                        metadata_sector: sector as u8,
                        sequence: record.sequence,
                        state: record.state,
                        chip_revision,
                    }));
                }
                OTA_VALID | OTA_UNDEFINED => {}
                _ => return Err("The reader OTA state is unsupported; use cable recovery.".into()),
            }
        }
        Ok(RecoveryAction::Install(self.install_plan(
            active,
            chip_revision,
            booted,
            false,
            boot_proof,
        )?))
    }

    fn install_plan(
        &self,
        active: Option<(usize, OtaRecord)>,
        chip_revision: u16,
        booted: FlashRegion,
        legacy: bool,
        boot_proof: BootProof,
    ) -> FlashResult<InstallPlan> {
        let active_slot = active
            .map(|(_, record)| ((record.sequence - 1) % 2) as usize)
            .unwrap_or(0);
        let target_slot = 1 - active_slot;
        let metadata_sector = active.map(|(index, _)| 1 - index).unwrap_or(0) as u8;
        let mut next_sequence = active.map(|(_, record)| record.sequence).unwrap_or(0);
        loop {
            next_sequence = next_sequence
                .checked_add(1)
                .ok_or("The reader OTA sequence is exhausted.")?;
            if next_sequence == u32::MAX {
                return Err("The reader OTA sequence is exhausted.".into());
            }
            if ota_crc(next_sequence) != u32::MAX && (next_sequence - 1) % 2 == target_slot as u32 {
                break;
            }
        }
        Ok(InstallPlan {
            destination: self.slots[target_slot],
            booted: if legacy {
                booted
            } else {
                self.slots[active_slot]
            },
            boot_proof,
            legacy,
            metadata_offset: self.metadata.offset,
            metadata_sector,
            next_sequence,
            chip_revision,
        })
    }

    pub(crate) fn booted_region(
        &self,
        records: [Option<OtaRecord>; 2],
    ) -> FlashResult<FlashRegion> {
        let active = active_record(records)?;
        let slot = active
            .map(|(_, record)| ((record.sequence - 1) % 2) as usize)
            .unwrap_or(0);
        Ok(self.slots[slot])
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn confirmation_is_current(
    records: [Option<OtaRecord>; 2],
    plan: &ConfirmationPlan,
) -> bool {
    active_record(records)
        .ok()
        .flatten()
        .is_some_and(|(sector, record)| {
            sector == usize::from(plan.metadata_sector)
                && record.sequence == plan.sequence
                && record.state == plan.state
                && matches!(record.state, OTA_NEW | OTA_PENDING_VERIFY)
        })
}

fn active_record(records: [Option<OtaRecord>; 2]) -> FlashResult<Option<(usize, OtaRecord)>> {
    match records {
        [Some(left), Some(right)] if right.sequence == left.sequence => {
            Err("The reader OTA records have the same sequence; use cable recovery.".into())
        }
        [Some(left), Some(right)] if right.sequence > left.sequence => Ok(Some((1, right))),
        [Some(left), Some(_)] => Ok(Some((0, left))),
        [Some(left), None] => Ok(Some((0, left))),
        [None, Some(right)] => Ok(Some((1, right))),
        [None, None] => Ok(None),
    }
}

pub(crate) fn parse_ota_record(bytes: &[u8]) -> Option<OtaRecord> {
    if bytes.len() < 32 {
        return None;
    }
    let sequence = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let sequence_inverse = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let state_inverse = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let state = u32::from_le_bytes(bytes[24..28].try_into().ok()?);
    let stored_crc = u32::from_le_bytes(bytes[OTA_CRC_OFFSET..32].try_into().ok()?);
    (sequence != 0
        && sequence != u32::MAX
        && state != OTA_INVALID
        && state != OTA_ABORTED
        && sequence_inverse == !sequence
        && state_inverse == !state
        && bytes[12..24].iter().all(|byte| *byte == u8::MAX)
        && stored_crc != u32::MAX
        && stored_crc == ota_crc(sequence))
    .then_some(OtaRecord { sequence, state })
}

pub(crate) fn parse_ota_records(left: &[u8], right: &[u8]) -> [Option<OtaRecord>; 2] {
    let bytes = [left, right];
    let mut records = [parse_ota_record(left), parse_ota_record(right)];
    for index in 0..2 {
        records[index] = records[index].or_else(|| parse_pending_valid_bridge(bytes[index]));
    }
    for index in 0..2 {
        records[index] =
            records[index].or_else(|| parse_standard_new(bytes[index], records[1 - index]));
    }
    records
}

fn parse_pending_valid_bridge(bytes: &[u8]) -> Option<OtaRecord> {
    let record = parse_standard_fields(bytes)?;
    let inverse_sequence = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let inverse_state = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    (record.state == OTA_VALID
        && inverse_sequence == !record.sequence
        && inverse_state == !OTA_PENDING_VERIFY
        && bytes[12..24].iter().all(|byte| *byte == u8::MAX))
    .then_some(record)
}

fn parse_standard_new(bytes: &[u8], other: Option<OtaRecord>) -> Option<OtaRecord> {
    let record = parse_standard_fields(bytes)?;
    let inverse_sequence = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let other = other.filter(|record| record.state == OTA_VALID)?;
    let next = other.sequence.checked_add(1)?;
    if next == u32::MAX || record.sequence != next || record.state != OTA_NEW {
        return None;
    }
    (record.sequence & inverse_sequence != 0).then_some(record)
}

fn parse_standard_fields(bytes: &[u8]) -> Option<OtaRecord> {
    if bytes.len() < 32 {
        return None;
    }
    let sequence = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let state = u32::from_le_bytes(bytes[24..28].try_into().ok()?);
    let crc = u32::from_le_bytes(bytes[OTA_CRC_OFFSET..32].try_into().ok()?);
    (sequence != 0 && sequence != u32::MAX && crc != u32::MAX && crc == ota_crc(sequence))
        .then_some(OtaRecord { sequence, state })
}

pub(crate) fn ota_record(sequence: u32, state: u32) -> [u8; 32] {
    let mut bytes = [0xff; 32];
    bytes[..4].copy_from_slice(&sequence.to_le_bytes());
    bytes[4..8].copy_from_slice(&(!sequence).to_le_bytes());
    bytes[8..12].copy_from_slice(&(!state).to_le_bytes());
    bytes[24..28].copy_from_slice(&state.to_le_bytes());
    bytes[OTA_CRC_OFFSET..].copy_from_slice(&ota_crc(sequence).to_le_bytes());
    bytes
}

pub(crate) fn legacy_ota_record(sequence: u32) -> [u8; 32] {
    let mut bytes = [0xff; 32];
    bytes[..4].copy_from_slice(&sequence.to_le_bytes());
    bytes[OTA_CRC_OFFSET..].copy_from_slice(&ota_crc(sequence).to_le_bytes());
    bytes
}

pub(crate) fn ota_crc(sequence: u32) -> u32 {
    crate::bootloader::crc32(&sequence.to_le_bytes())
}
