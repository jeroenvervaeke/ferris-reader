//! Serial debug-channel framing and byte transfers.
//!
//! The command grammar and scene/framebuffer serializers remain the pure,
//! host-tested [`ferris_core::debug`] half. This module owns only the bounded
//! USB wire state and storage-transfer replies; app actions and presentation
//! stay in [`crate::runner`].

use core::fmt::{self, Write};

use embassy_time::{Duration, Instant, Timer};
use esp_hal::usb_serial_jtag::{UsbSerialJtagRx, UsbSerialJtagTx};
use esp_hal::Blocking;
use ferris_core::debug::{self, DebugCommand};
use ferris_core::FrameBuffer;
use ferris_hal::{Storage, StorageError};

/// How often the loop drains the serial RX FIFO while waiting. Debug commands
/// are typed by a human or a script, never latency-critical, so a lazy poll
/// keeps the loop mostly parked on the input channel.
const SERIAL_POLL: Duration = Duration::from_millis(20);

/// Longest command line accepted — the larger of a full `putc` upload chunk
/// (`"putc " + 2 * PUT_CHUNK_MAX` hex chars) and the longest path command
/// (`"put " + SD_PATH_MAX + " " + <u32>`). A longer line is truncated and
/// simply fails to parse.
const CMD_MAX: usize = {
    let putc = 5 + 2 * ferris_core::debug::PUT_CHUNK_MAX;
    let path_cmd = 4 + ferris_core::debug::SD_PATH_MAX + 1 + 10;
    if putc > path_cmd {
        putc
    } else {
        path_cmd
    }
};

/// The bounded command bytes kept across interrupted receive futures.
pub(crate) type CommandLine = heapless::Vec<u8, CMD_MAX>;

/// Bytes read from the card per `get` iteration before base64-encoding: ten
/// full base64 lines, so every emitted `[GET]` line but the file's last is
/// padding-free (see [`debug::BASE64_LINE_BYTES`]).
const GET_CHUNK: usize = 10 * debug::BASE64_LINE_BYTES;

/// A `put` upload in progress: where the bytes go and how many have landed.
/// Lives across loop iterations (one `putc` per command line), cleared by
/// `putd` or a failed append.
pub(crate) struct Upload {
    path: heapless::String<{ ferris_core::debug::SD_PATH_MAX }>,
    expected: u32,
    written: u32,
}

/// Longest we block on a full TX FIFO before concluding no host is draining it.
/// The FIFO auto-flushes every 64 bytes and a connected host clears it within
/// a USB frame (~1ms), so a present host never trips this; an absent one trips
/// it once and the rest of the response is dropped cheaply (see `give_up`).
const TX_STALL_LIMIT: Duration = Duration::from_millis(50);

/// A blocking `fmt::Write` sink over the USB-Serial-JTAG TX half, for the debug
/// channel's responses. Streaming (no buffering of the whole 52KB frame): each
/// byte waits for FIFO space, so a `shot` (~78KB) flows out over ~1s while a
/// host drains it. If the FIFO stalls past [`TX_STALL_LIMIT`] the host has gone
/// away mid-response, so `give_up` short-circuits the remaining writes instead
/// of freezing the app loop per byte. [`begin`](Self::begin) re-arms it before
/// each response. esp-println shares this TX FIFO (it pokes the registers
/// directly); the two interleave at line granularity and the `[...]` prefixes
/// let a host tool demux.
pub(crate) struct DebugTx<'d> {
    tx: UsbSerialJtagTx<'d, Blocking>,
    give_up: bool,
}

impl<'d> DebugTx<'d> {
    pub(crate) fn new(tx: UsbSerialJtagTx<'d, Blocking>) -> Self {
        Self { tx, give_up: false }
    }

    /// Re-arm before a response so a previous host-gone-away doesn't suppress
    /// this one.
    pub(crate) fn begin(&mut self) {
        self.give_up = false;
    }

    /// True once a write hit [`TX_STALL_LIMIT`] with no host draining the FIFO.
    /// A long streaming response (`get`) polls this to stop early instead of
    /// grinding the whole file to a sink no one is reading.
    pub(crate) fn gave_up(&self) -> bool {
        self.give_up
    }

    /// Push the FIFO's trailing partial packet (autoflush only fires at 64-byte
    /// boundaries), waiting only as long as an ordinary byte write.
    pub(crate) fn flush(&mut self) -> bool {
        if self.give_up {
            return false;
        }
        let start = Instant::now();
        while self.tx.flush_tx_nb().is_err() {
            if start.elapsed() > TX_STALL_LIMIT {
                self.give_up = true;
                return false;
            }
        }
        true
    }
}

impl fmt::Write for DebugTx<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.give_up {
            return Ok(());
        }
        for &byte in s.as_bytes() {
            let start = Instant::now();
            while self.tx.write_byte_nb(byte).is_err() {
                if start.elapsed() > TX_STALL_LIMIT {
                    self.give_up = true;
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// Await the next complete command line from the serial RX. Drains whatever is
/// in the FIFO on each poll, appending to `line` until a newline completes it.
/// `line` is owned by the caller so a half-typed command survives this future
/// being dropped when an input event wins the runner's select.
pub(crate) async fn next_command(
    rx: &mut UsbSerialJtagRx<'_, Blocking>,
    line: &mut CommandLine,
) -> Result<DebugCommand, &'static str> {
    loop {
        loop {
            match rx.read_byte() {
                Ok(b'\n') => {
                    let result = core::str::from_utf8(&line[..])
                        .map_err(|_| "invalid utf-8")
                        .and_then(DebugCommand::parse);
                    line.clear();
                    return result;
                }
                Ok(b'\r') => {}
                // A byte past CMD_MAX is dropped; the over-long line then fails
                // to parse, which is the right answer for junk input.
                Ok(byte) => {
                    let _ = line.push(byte);
                }
                // Empty FIFO or a transport hiccup: stop draining and park.
                Err(_) => break,
            }
        }
        Timer::after(SERIAL_POLL).await;
    }
}

/// Stream the packed framebuffer with the existing debug serializer.
pub(crate) fn write_shot(tx: &mut DebugTx<'_>, fb: &FrameBuffer) {
    if let Some(frame) = fb.packed() {
        let geometry = frame.geometry();
        let _ = debug::write_shot(
            tx,
            frame.bits(),
            geometry.width(),
            geometry.height(),
            geometry.stride(),
        );
    }
}

/// Handle the storage-only debug commands delegated by runner's exhaustive
/// command match.
pub(crate) fn handle_transfer(
    command: DebugCommand,
    tx: &mut DebugTx<'_>,
    storage: &mut dyn Storage,
    upload: &mut Option<Upload>,
) {
    match command {
        // File upload (`put`/`putc`/`putd`): push a fixture book onto the SD
        // card over serial — the same hands-off channel everything else here
        // serves. Chunks are acked so the host paces itself against SD write
        // latency; the RX FIFO never has to absorb more than one line.
        DebugCommand::PutBegin { path, len } => {
            *upload = None;
            let mut owned: heapless::String<{ ferris_core::debug::SD_PATH_MAX }> =
                heapless::String::new();
            if owned.push_str(path.as_str()).is_err() {
                let _ = writeln!(tx, "[DBG] error: put path too long");
                return;
            }
            // Truncate/create now, so a re-run of a failed upload never
            // appends onto stale bytes.
            match storage.write_file(&owned, &[]) {
                Ok(()) => {
                    let _ = writeln!(tx, "[DBG] put ready {owned} {len}");
                    *upload = Some(Upload {
                        path: owned,
                        expected: len,
                        written: 0,
                    });
                }
                Err(e) => {
                    let _ = writeln!(tx, "[DBG] error: put create failed: {e:?}");
                }
            }
        }
        DebugCommand::PutChunk(chunk) => match upload {
            Some(up) => match storage.append_file(&up.path, chunk.bytes()) {
                Ok(()) => {
                    up.written += chunk.bytes().len() as u32;
                    let _ = writeln!(tx, "[DBG] putc {}", up.written);
                }
                Err(e) => {
                    *upload = None;
                    let _ = writeln!(tx, "[DBG] error: put append failed: {e:?}");
                }
            },
            None => {
                let _ = writeln!(tx, "[DBG] error: no upload in progress");
            }
        },
        DebugCommand::PutEnd => match upload.take() {
            Some(up) if up.written == up.expected => {
                let _ = writeln!(tx, "[DBG] put done {} {}", up.path, up.written);
            }
            Some(up) => {
                let _ = writeln!(
                    tx,
                    "[DBG] error: put size mismatch: got {} expected {}",
                    up.written, up.expected
                );
            }
            None => {
                let _ = writeln!(tx, "[DBG] error: no upload in progress");
            }
        },
        // List a directory: one framed `[LS]` line per entry (`d`/`f`, size,
        // name), streamed straight from the scan so a big directory never
        // buffers whole.
        DebugCommand::Ls(path) => {
            let p = path.as_str();
            let _ = writeln!(tx, "[LS] begin {p}");
            let result = storage.read_dir(p, &mut |entry| {
                let _ = writeln!(
                    tx,
                    "[LS] {} {} {}",
                    if entry.is_dir { 'd' } else { 'f' },
                    entry.size,
                    entry.name
                );
            });
            match result {
                Ok(()) => {
                    let _ = writeln!(tx, "[LS] end");
                }
                Err(e) => {
                    let _ = writeln!(tx, "[DBG] error: ls {p}: {e:?}");
                }
            }
        }
        // Stream a file back to the host as base64 `[GET]` lines, read from the
        // card a bounded `GET_CHUNK` at a time so nothing sits in RAM whole
        // (the sticky read handle keeps the repeated `read_at`s O(1)).
        DebugCommand::Get(path) => {
            let p = path.as_str();
            match storage.len(p) {
                Ok(len) => {
                    let _ = writeln!(tx, "[GET] begin bytes={len}");
                    let mut buf = [0u8; GET_CHUNK];
                    let mut offset = 0u64;
                    loop {
                        match storage.read_at(p, offset, &mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                for slice in
                                    buf.get(..n).unwrap_or(&[]).chunks(debug::BASE64_LINE_BYTES)
                                {
                                    let _ = tx.write_str("[GET] ");
                                    let _ = debug::write_base64(tx, slice);
                                    let _ = tx.write_str("\n");
                                }
                                offset += n as u64;
                                // `read_at` fills until EOF, so a short read is
                                // the last one.
                                if n < buf.len() {
                                    break;
                                }
                                // Host stopped draining (departed mid-stream):
                                // stop now instead of reading the rest of a
                                // multi-MB file to a give-up'd TX — that grind
                                // parks the loop for the whole file (a 20MB
                                // book looked like a freeze).
                                if tx.gave_up() {
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = writeln!(tx, "[DBG] error: get {p}: {e:?}");
                                return;
                            }
                        }
                    }
                    let _ = writeln!(tx, "[GET] end");
                }
                Err(e) => {
                    let _ = writeln!(tx, "[DBG] error: get {p}: {e:?}");
                }
            }
        }
        // Delete a file (refuses directories — see `Storage::remove_file`).
        DebugCommand::Rm(path) => {
            let p = path.as_str();
            match storage.remove_file(p) {
                Ok(()) => {
                    let _ = writeln!(tx, "[DBG] rm {p}");
                }
                Err(e) => {
                    let _ = writeln!(tx, "[DBG] error: rm {p}: {e:?}");
                }
            }
        }
        DebugCommand::Mkdir(path) => {
            let p = path.as_str();
            match storage.create_dir(p) {
                Ok(()) => {
                    let _ = writeln!(tx, "[DBG] mkdir {p}");
                }
                Err(e) => {
                    let _ = writeln!(tx, "[DBG] error: mkdir {p}: {e:?}");
                }
            }
        }
        // Size/existence probe — verify an upload without a full `get`.
        DebugCommand::Stat(path) => {
            let p = path.as_str();
            match storage.len(p) {
                Ok(size) => {
                    let _ = writeln!(tx, "[STAT] {p} size={size}");
                }
                Err(StorageError::NotFound) => {
                    let _ = writeln!(tx, "[STAT] {p} missing");
                }
                Err(e) => {
                    let _ = writeln!(tx, "[DBG] error: stat {p}: {e:?}");
                }
            }
        }
        DebugCommand::Inject(_)
        | DebugCommand::Back
        | DebugCommand::Scene
        | DebugCommand::Tree
        | DebugCommand::Shot
        | DebugCommand::Trace(_)
        | DebugCommand::Rotate(_)
        | DebugCommand::Clock(_)
        | DebugCommand::Gray
        | DebugCommand::Status
        | DebugCommand::Ttfr
        | DebugCommand::Benchmark { .. }
        | DebugCommand::TocBenchmark { .. } => {
            unreachable!("runner delegates only storage-transfer commands")
        }
    }
}
