//! USB serial framing for the firmware debug channel.
//!
//! Command execution stays in `runner`: this module owns only the byte stream,
//! bounded line assembly, and the framed replies for scene/frame/file transfer.

use core::fmt::{self, Write};

use embassy_time::{Duration, Instant, Timer};
use esp_hal::usb_serial_jtag::{UsbSerialJtagRx, UsbSerialJtagTx};
use esp_hal::Blocking;
use ferris_core::debug::{self, DebugCommand};
use ferris_core::render::Dimensions;
use ferris_core::{App, FrameBuffer};
use ferris_hal::{Storage, StorageError};

/// How often command input checks the USB RX FIFO.
const SERIAL_POLL: Duration = Duration::from_millis(20);

/// Longest command line accepted, including a maximum-size `putc`.
const CMD_MAX: usize = {
    let putc = 5 + 2 * ferris_core::debug::PUT_CHUNK_MAX;
    let path_cmd = 4 + ferris_core::debug::SD_PATH_MAX + 1 + 10;
    if putc > path_cmd {
        putc
    } else {
        path_cmd
    }
};

/// Bytes read per `get` iteration. A multiple of 57 keeps all non-final
/// base64 lines at exactly 76 padding-free characters.
const GET_CHUNK: usize = 570;

/// Longest a full TX FIFO may stall before a departed host is assumed.
const TX_STALL_LIMIT: Duration = Duration::from_millis(50);

pub(crate) type CommandBuffer = heapless::Vec<u8, CMD_MAX>;

/// State for a paced `put` transfer across command lines.
pub(crate) struct Upload {
    path: heapless::String<{ ferris_core::debug::SD_PATH_MAX }>,
    expected: u32,
    written: u32,
}

/// Streaming `fmt::Write` adapter over USB-Serial-JTAG.
pub(crate) struct DebugTx<'d> {
    tx: UsbSerialJtagTx<'d, Blocking>,
    give_up: bool,
}

impl<'d> DebugTx<'d> {
    pub(crate) fn new(tx: UsbSerialJtagTx<'d, Blocking>) -> Self {
        Self { tx, give_up: false }
    }

    /// Re-arm output after an earlier response found no host.
    pub(crate) fn begin(&mut self) {
        self.give_up = false;
    }

    /// Push a trailing partial USB packet without waiting on a missing host.
    pub(crate) fn flush(&mut self) {
        let _ = self.tx.flush_tx_nb();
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

/// Await one complete command line. `line` outlives this future so losing an
/// input-vs-command select preserves a half-received command.
pub(crate) async fn next_command(
    rx: &mut UsbSerialJtagRx<'_, Blocking>,
    line: &mut CommandBuffer,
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
                Ok(byte) => {
                    let _ = line.push(byte);
                }
                Err(_) => break,
            }
        }
        Timer::after(SERIAL_POLL).await;
    }
}

pub(crate) fn write_scene(app: &App, fb: &FrameBuffer, tx: &mut DebugTx<'_>) {
    let (width, height) = fb.size();
    let elements = app.scene(Dimensions { width, height });
    let _ = debug::write_scene(tx, &elements, fb.content_hash());
}

pub(crate) fn write_tree(app: &App, fb: &FrameBuffer, tx: &mut DebugTx<'_>) {
    let (width, height) = fb.size();
    let tree = app.widget_tree(Dimensions { width, height });
    let _ = debug::write_tree(tx, &tree, width);
}

pub(crate) fn write_shot(fb: &FrameBuffer, tx: &mut DebugTx<'_>) {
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

pub(crate) fn put_begin(
    upload: &mut Option<Upload>,
    storage: &mut dyn Storage,
    path: &str,
    len: u32,
    tx: &mut DebugTx<'_>,
) {
    *upload = None;
    let mut owned: heapless::String<{ ferris_core::debug::SD_PATH_MAX }> = heapless::String::new();
    if owned.push_str(path).is_err() {
        let _ = writeln!(tx, "[DBG] error: put path too long");
        return;
    }
    // Truncate/create now so restarting a failed upload cannot append stale
    // bytes.
    match storage.write_file(&owned, &[]) {
        Ok(()) => {
            let _ = writeln!(tx, "[DBG] put ready {owned} {len}");
            *upload = Some(Upload {
                path: owned,
                expected: len,
                written: 0,
            });
        }
        Err(error) => {
            let _ = writeln!(tx, "[DBG] error: put create failed: {error:?}");
        }
    }
}

pub(crate) fn put_chunk(
    upload: &mut Option<Upload>,
    storage: &mut dyn Storage,
    bytes: &[u8],
    tx: &mut DebugTx<'_>,
) {
    match upload {
        Some(up) => match storage.append_file(&up.path, bytes) {
            Ok(()) => {
                up.written += bytes.len() as u32;
                let _ = writeln!(tx, "[DBG] putc {}", up.written);
            }
            Err(error) => {
                *upload = None;
                let _ = writeln!(tx, "[DBG] error: put append failed: {error:?}");
            }
        },
        None => {
            let _ = writeln!(tx, "[DBG] error: no upload in progress");
        }
    }
}

pub(crate) fn put_end(upload: &mut Option<Upload>, tx: &mut DebugTx<'_>) {
    match upload.take() {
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
    }
}

pub(crate) fn write_ls(storage: &mut dyn Storage, path: &str, tx: &mut DebugTx<'_>) {
    let _ = writeln!(tx, "[LS] begin {path}");
    let result = storage.read_dir(path, &mut |entry| {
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
        Err(error) => {
            let _ = writeln!(tx, "[DBG] error: ls {path}: {error:?}");
        }
    }
}

pub(crate) fn write_get(storage: &mut dyn Storage, path: &str, tx: &mut DebugTx<'_>) {
    match storage.len(path) {
        Ok(len) => {
            let _ = writeln!(tx, "[GET] begin bytes={len}");
            let mut buf = [0u8; GET_CHUNK];
            let mut offset = 0u64;
            loop {
                match storage.read_at(path, offset, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for slice in buf.get(..n).unwrap_or(&[]).chunks(57) {
                            let _ = tx.write_str("[GET] ");
                            let _ = debug::write_base64(tx, slice);
                            let _ = tx.write_str("\n");
                        }
                        offset += n as u64;
                        if n < buf.len() || tx.give_up {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = writeln!(tx, "[DBG] error: get {path}: {error:?}");
                        return;
                    }
                }
            }
            let _ = writeln!(tx, "[GET] end");
        }
        Err(error) => {
            let _ = writeln!(tx, "[DBG] error: get {path}: {error:?}");
        }
    }
}

pub(crate) fn write_stat(storage: &mut dyn Storage, path: &str, tx: &mut DebugTx<'_>) {
    match storage.len(path) {
        Ok(size) => {
            let _ = writeln!(tx, "[STAT] {path} size={size}");
        }
        Err(StorageError::NotFound) => {
            let _ = writeln!(tx, "[STAT] {path} missing");
        }
        Err(error) => {
            let _ = writeln!(tx, "[DBG] error: stat {path}: {error:?}");
        }
    }
}
