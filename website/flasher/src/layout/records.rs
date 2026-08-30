use super::ota::{
    ota_crc, OtaRecord, OTA_ABORTED, OTA_CRC_OFFSET, OTA_INVALID, OTA_NEW, OTA_PENDING_VERIFY,
    OTA_VALID,
};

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

/// Records as a stock ESP-IDF updater writes them: a sequence and its CRC, with
/// the label left blank. None of the hardened forms above can match that, and
/// reading such a record as absent makes the installer treat a populated
/// `otadata` as blank. It then picks a sequence that loses to the record
/// actually in control, so the write succeeds, verifies, and still leaves the
/// reader booting its old firmware.
///
/// Only for readers without the reviewed rollback bootloader, where the hardened
/// semantics do not apply; the rollback path keeps parsing exactly as before.
pub(crate) fn parse_stock_ota_records(left: &[u8], right: &[u8]) -> [Option<OtaRecord>; 2] {
    let mut records = parse_ota_records(left, right);
    for (record, bytes) in records.iter_mut().zip([left, right]) {
        if record.is_none() {
            *record = parse_stock_record(bytes);
        }
    }
    records
}

/// ESP-IDF's own validity rule: a sequence in range whose CRC checks out. States
/// the bootloader will never select are still refused.
fn parse_stock_record(bytes: &[u8]) -> Option<OtaRecord> {
    let record = parse_standard_fields(bytes)?;
    (record.state != OTA_INVALID && record.state != OTA_ABORTED).then_some(record)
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
