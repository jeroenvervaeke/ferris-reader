mod bootloader;
#[cfg(target_arch = "wasm32")]
mod browser;
mod device;
#[cfg_attr(not(any(target_arch = "wasm32", test)), allow(dead_code))]
mod identity;
mod layout;
mod rom;
mod session;
mod slip;

pub type FlashResult<T> = Result<T, String>;

/// Returned by [`SerialChannel::read`] when the read window elapsed with no
/// bytes. Callers that poll compare against it to tell "nothing yet" apart
/// from a real transport failure.
pub(crate) const READ_TIMEOUT: &str = "The reader stopped responding over USB.";

#[allow(async_fn_in_trait)]
pub trait SerialChannel {
    async fn write(&mut self, bytes: &[u8]) -> FlashResult<()>;
    async fn read(&mut self, timeout_ms: u32) -> FlashResult<Vec<u8>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Writing { written: usize, total: usize },
    Verifying,
    Activating,
}

/// How the installer established which app partition the reader last started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BootProof {
    /// The rollback bootloader's CRC-protected RTC record named the partition.
    Retained,
    /// No trustworthy record was available, so the partition came from the OTA
    /// records and was confirmed by the app header in that slot. This is how
    /// every reader running the stock bootloader is read, and how a reader is
    /// read once other firmware has overwritten the record - that firmware does
    /// not reserve the RTC range the rollback bootloader owns.
    Derived,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPlan {
    destination: FlashRegion,
    booted: FlashRegion,
    boot_proof: BootProof,
    legacy: bool,
    metadata_offset: u32,
    metadata_sector: u8,
    next_sequence: u32,
    chip_revision: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    Install(InstallPlan),
    Confirm(ConfirmationPlan),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RetryInspection {
    Action(RecoveryAction),
    StableBootMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfirmationPlan {
    destination: FlashRegion,
    booted: FlashRegion,
    healthy: bool,
    metadata_offset: u32,
    metadata_sector: u8,
    sequence: u32,
    state: u32,
    chip_revision: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FlashRegion {
    offset: u32,
    size: u32,
}

pub struct RomSession<C> {
    channel: C,
    incoming: Vec<u8>,
}

#[cfg(any(target_arch = "wasm32", test))]
const DOWNLOAD_MODE_SIGNALS: [(bool, bool, i32); 5] = [
    (false, false, 100),
    (true, false, 100),
    (true, true, 0),
    (false, true, 100),
    (false, false, 0),
];

#[cfg(test)]
mod tests;
