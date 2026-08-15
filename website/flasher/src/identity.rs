use crate::FlashResult;

const STATUS_PREFIX: &[u8] = b"[DBG] status firmware_version=";
const STATUS_ACK: &[u8] = b"[DBG] status complete\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FirmwareIdentity {
    pub(crate) firmware_version: String,
    pub(crate) commit: String,
    pub(crate) image_id: String,
}

pub(crate) fn matches_expected(
    actual: &FirmwareIdentity,
    firmware_version: &str,
    commit: &str,
    image_id: &str,
) -> bool {
    actual.firmware_version == firmware_version
        && actual.commit == commit
        && actual.image_id == image_id
}

pub(crate) fn parse_status_identity(data: &[u8]) -> FlashResult<Option<FirmwareIdentity>> {
    let mut identity = None;
    for raw in data.split_inclusive(|byte| *byte == b'\n') {
        if raw.last() != Some(&b'\n') {
            continue;
        }
        if raw == STATUS_ACK {
            if identity.is_some() {
                return Ok(identity);
            }
            continue;
        }
        identity = None;
        let line = raw[..raw.len() - 1]
            .strip_suffix(b"\r")
            .unwrap_or(&raw[..raw.len() - 1]);
        if line.starts_with(STATUS_PREFIX) {
            identity = Some(parse_line(line)?);
        }
    }
    Ok(None)
}

fn parse_line(line: &[u8]) -> FlashResult<FirmwareIdentity> {
    let invalid = || "The restarted firmware returned a malformed identity.".to_owned();
    let fields = line.strip_prefix(STATUS_PREFIX).ok_or_else(invalid)?;
    let version_end = find(fields, b" commit=").ok_or_else(invalid)?;
    let version = std::str::from_utf8(&fields[..version_end]).map_err(|_| invalid())?;
    if version.is_empty()
        || version.len() >= 32
        || !version.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(invalid());
    }

    let commit_start = version_end
        .checked_add(b" commit=".len())
        .ok_or_else(invalid)?;
    let commit_end = commit_start.checked_add(40).ok_or_else(invalid)?;
    let image_start = commit_end
        .checked_add(b" image_id=".len())
        .ok_or_else(invalid)?;
    let image_prefix = fields.get(commit_end..image_start).ok_or_else(invalid)?;
    if image_prefix != b" image_id=" {
        return Err(invalid());
    }
    let image_end = image_start.checked_add(64).ok_or_else(invalid)?;
    let commit = fields.get(commit_start..commit_end).ok_or_else(invalid)?;
    let image_id = fields.get(image_start..image_end).ok_or_else(invalid)?;
    if !lowercase_hex(commit) || !lowercase_hex(image_id) || fields.get(image_end) != Some(&b' ') {
        return Err(invalid());
    }
    Ok(FirmwareIdentity {
        firmware_version: version.to_owned(),
        commit: std::str::from_utf8(commit)
            .map_err(|_| invalid())?
            .to_owned(),
        image_id: std::str::from_utf8(image_id)
            .map_err(|_| invalid())?
            .to_owned(),
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|value| value == needle)
}

fn lowercase_hex(value: &[u8]) -> bool {
    value
        .iter()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}
