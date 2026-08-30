use crate::{FlashResult, SerialChannel, READ_TIMEOUT};

/// Wall-clock budget for a restarted reader to answer `status`. It has to be
/// real time rather than a count of reads: the reader works through the ROM
/// loader, the rollback bootloader, panel init and the SD mount before its
/// debug loop reads its first byte, and Chromium hands that boot log over in
/// chunks as small as a single byte. Counting reads spends the entire budget
/// inside the first half second, long before the firmware can answer.
pub(crate) const IDENTITY_BUDGET_MS: f64 = 30_000.0;

/// How long one read waits before the budget is re-checked and `status` is
/// possibly repeated.
const READ_TIMEOUT_MS: u32 = 500;

/// How often `status` is repeated while waiting. A command written while the
/// ROM loader still owns the RX FIFO is dropped, so one send is never enough.
const RESEND_MS: f64 = 500.0;

/// Upper bound on the retained boot log. Only the newest bytes can carry the
/// identity line and its acknowledgement, so older output is dropped instead
/// of failing the install over a chatty boot.
const MAX_STATUS_BYTES: usize = 32 * 1024;

const STATUS_PREFIX: &[u8] = b"[DBG] status firmware_version=";
const STATUS_ACK: &[u8] = b"[DBG] status complete\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FirmwareIdentity {
    pub(crate) firmware_version: String,
    pub(crate) commit: String,
    pub(crate) image_id: String,
}

/// Repeatedly ask a restarted reader who it is until it answers or `budget_ms`
/// of wall-clock time has passed. `now_ms` supplies a monotonic clock so the
/// wait is testable without one.
pub(crate) async fn query_identity<C, N>(
    channel: &mut C,
    mut now_ms: N,
    budget_ms: f64,
) -> FlashResult<FirmwareIdentity>
where
    C: SerialChannel,
    N: FnMut() -> f64,
{
    let started = now_ms();
    let mut output = Vec::new();
    let mut last_sent = f64::NEG_INFINITY;
    loop {
        let elapsed = now_ms() - started;
        if elapsed >= budget_ms {
            break;
        }
        if elapsed - last_sent >= RESEND_MS {
            channel.write(b"status\n").await?;
            last_sent = elapsed;
        }
        match channel.read(READ_TIMEOUT_MS).await {
            Ok(bytes) if bytes.is_empty() => break,
            Ok(bytes) => {
                output.extend(bytes);
                if let Some(excess) = output.len().checked_sub(MAX_STATUS_BYTES) {
                    output.drain(..excess);
                }
                if let Some(identity) = parse_status_identity(&output)? {
                    return Ok(identity);
                }
            }
            Err(error) if error == READ_TIMEOUT => continue,
            Err(error) => return Err(error),
        }
    }
    Err("The reader firmware did not report a valid identity before the timeout.".into())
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
