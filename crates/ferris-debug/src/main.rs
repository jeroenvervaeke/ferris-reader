//! Host end of the ferris-reader serial debug channel.
//!
//! The firmware exposes a line protocol over USB-Serial-JTAG (see
//! `firmware/src/runner.rs`): inject button presses, dump the current scene as
//! structured text, capture the framebuffer, and toggle a per-render trace.
//! This CLI is the other end of that wire, so an agent or developer can drive
//! the device without touching the buttons.
//!
//! Serial I/O is deliberately dependency-free: the USB-Serial-JTAG port is a
//! plain CDC-ACM tty, so `stty` puts it in raw mode and we read/write it as a
//! file. A `shot` reply is base64 between `[SHOT] begin`/`end`; because the
//! captured frame is native (landscape) 1bpp, it is fed back through the real
//! `ferris_core::FrameBuffer` rotation and encoded as a portrait PNG — the same
//! image the emulator produces.
//!
//! ```text
//! ferris-debug --port /dev/ttyACM1 press confirm
//! ferris-debug --port /dev/ttyACM1 scene      # positioned draw primitives
//! ferris-debug --port /dev/ttyACM1 tree       # widget tree before layout
//! ferris-debug --port /dev/ttyACM1 --out screen.png shot
//! ferris-debug --port /dev/ttyACM1            # interactive; Ctrl-D to quit
//! ```

use std::fs::{File, OpenOptions};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use ferris_core::{FrameBuffer, Rotation};
use ferris_emulator::GrayFrame;
use ferris_hal::PanelGeometry;

/// Default port for the Xteink X3's USB-Serial-JTAG (VID 303a:1001). The other
/// enumerated ACM device on a dev box is usually something else entirely.
const DEFAULT_PORT: &str = "/dev/ttyACM1";

/// Response line prefixes the firmware uses; everything else on the wire is a
/// plain `esp-println` log line and is passed through untouched.
const PREFIXES: [&str; 5] = ["[DBG]", "[SCENE]", "[TREE]", "[SHOT]", "[TRACE]"];

fn main() {
    let mut port = DEFAULT_PORT.to_string();
    let mut out: Option<String> = None;
    let mut command_words: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = args.next().unwrap_or_else(|| fail("--port needs a value")),
            "--out" => out = Some(args.next().unwrap_or_else(|| fail("--out needs a value"))),
            "-h" | "--help" => {
                eprintln!(
                    "usage: ferris-debug [--port DEV] [--out FILE] [command...]\n\
                     commands: press|long <btn>, rotate portrait|inverted|cw|ccw, time HH:MM, gray, scene, tree, shot, trace on|off,\n\
                     \x20         put <local-file> <device-path>   (upload a file to the SD card)"
                );
                return;
            }
            _ => command_words.push(arg),
        }
    }

    if let Err(e) = configure_tty(&port) {
        fail(&format!("cannot configure {port}: {e}"));
    }
    let mut serial = match OpenOptions::new().read(true).write(true).open(&port) {
        Ok(f) => f,
        Err(e) => fail(&format!("cannot open {port}: {e}")),
    };

    // `put <local> <device-path>`: the chunked, acked upload flow — not a
    // single fire-and-read command line like everything else.
    if command_words.first().map(String::as_str) == Some("put") {
        let [_, local, remote] = command_words.as_slice() else {
            fail("put needs <local-file> <device-path>");
        };
        put_file(&mut serial, local, remote);
        return;
    }

    if command_words.is_empty() {
        eprintln!("interactive on {port}; type a command, Ctrl-D to quit");
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let line = line.unwrap_or_default();
            if !line.trim().is_empty() {
                run(&mut serial, line.trim(), out.as_deref());
            }
        }
    } else {
        run(&mut serial, &command_words.join(" "), out.as_deref());
    }
}

/// Put the CDC-ACM tty in raw mode with a 0.3s inter-read timeout (VMIN=0,
/// VTIME=3), so reads return promptly when the device goes quiet.
fn configure_tty(port: &str) -> std::io::Result<()> {
    let status = Command::new("stty")
        .args(["-F", port, "raw", "-echo", "min", "0", "time", "3"])
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other("stty exited non-zero"));
    }
    Ok(())
}

/// Upload `local` to `remote` on the device's SD card via the firmware's
/// `put`/`putc`/`putd` grammar. Each hex chunk waits for its `[DBG] putc` ack
/// before the next is sent — the host-side flow control that keeps the
/// device's small RX FIFO from overrunning while it waits on SD appends.
fn put_file(serial: &mut File, local: &str, remote: &str) {
    let bytes = match std::fs::read(local) {
        Ok(bytes) => bytes,
        Err(e) => fail(&format!("cannot read {local}: {e}")),
    };
    let expect = |serial: &mut File, accept: &str| -> String {
        match await_dbg_line(serial, accept, Duration::from_secs(10)) {
            Some(line) if line.contains(accept) => line,
            Some(line) => fail(&format!("device said: {line}")),
            None => fail(&format!("timed out waiting for \"{accept}\"")),
        }
    };
    let send = |serial: &mut File, line: &str| {
        if let Err(e) = writeln!(serial, "{line}").and_then(|()| serial.flush()) {
            fail(&format!("write failed: {e}"));
        }
    };

    send(serial, &format!("put {remote} {}", bytes.len()));
    expect(serial, "put ready");
    let chunks = bytes.chunks(ferris_core::debug::PUT_CHUNK_MAX);
    let total = chunks.len();
    for (i, chunk) in chunks.enumerate() {
        let mut hex = String::with_capacity(chunk.len() * 2 + 5);
        hex.push_str("putc ");
        for byte in chunk {
            hex.push_str(&format!("{byte:02x}"));
        }
        send(serial, &hex);
        expect(serial, "putc ");
        if (i + 1) % 25 == 0 {
            eprintln!("put: {}/{total} chunks", i + 1);
        }
    }
    send(serial, "putd");
    let done = expect(serial, "put done");
    println!("{done}");
}

/// Read serial lines until one is a `[DBG]` response (the `accept` marker or
/// an error), passing non-matching tagged lines through. `None` on timeout.
fn await_dbg_line(serial: &mut File, accept: &str, budget: Duration) -> Option<String> {
    let deadline = Instant::now() + budget;
    let mut pending = String::new();
    let mut buf = [0u8; 1024];
    while Instant::now() < deadline {
        let n = match serial.read(&mut buf) {
            Ok(n) => n,
            Err(e) => fail(&format!("read failed: {e}")),
        };
        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(nl) = pending.find('\n') {
            let line: String = pending.drain(..=nl).collect();
            let line = line.trim_end();
            if line.contains(accept) || line.contains("[DBG] error") {
                return Some(line.to_string());
            }
        }
    }
    None
}

/// Send one command and print the tagged reply. `shot` is decoded to a PNG at
/// `out_path` (or reported if no `--out` was given).
fn run(serial: &mut File, command: &str, out_path: Option<&str>) {
    if let Err(e) = writeln!(serial, "{command}").and_then(|()| serial.flush()) {
        eprintln!("write failed: {e}");
        return;
    }
    // `shot` streams ~70KB of base64; give it a longer overall budget.
    let budget = if command.trim_start().starts_with("shot") {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    };
    read_reply(serial, budget, out_path);
}

fn read_reply(serial: &mut File, budget: Duration, out_path: Option<&str>) {
    let deadline = Instant::now() + budget;
    let mut pending = String::new(); // partial trailing line
    let mut shot = ShotCollector::default();
    let mut buf = [0u8; 4096];
    let mut idle_after_data = 0u32;
    let mut saw_data = false;

    while Instant::now() < deadline {
        let n = match serial.read(&mut buf) {
            Ok(0) => {
                // VTIME timeout with an empty FIFO. Once a reply has started,
                // two quiet reads (~0.6s) means it is complete.
                if saw_data {
                    idle_after_data += 1;
                    if idle_after_data >= 2 {
                        break;
                    }
                }
                continue;
            }
            Ok(n) => n,
            Err(e) => {
                eprintln!("read failed: {e}");
                break;
            }
        };
        saw_data = true;
        idle_after_data = 0;
        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(nl) = pending.find('\n') {
            let line: String = pending.drain(..=nl).collect();
            handle_line(line.trim_end(), &mut shot, out_path);
        }
    }
}

#[derive(Default)]
struct ShotCollector {
    geometry: Option<PanelGeometry>,
    base64: String,
}

fn handle_line(line: &str, shot: &mut ShotCollector, out_path: Option<&str>) {
    if !PREFIXES.iter().any(|p| line.starts_with(p)) {
        return; // a plain esp-println log line; ignore
    }
    if let Some(rest) = line.strip_prefix("[SHOT] begin") {
        shot.geometry = parse_geometry(rest);
        shot.base64.clear();
        println!("{line}");
        return;
    }
    if line == "[SHOT] end" {
        finish_shot(shot, out_path);
        println!("{line}");
        return;
    }
    if let Some(payload) = line.strip_prefix("[SHOT] ") {
        shot.base64.push_str(payload);
        return;
    }
    println!("{line}");
}

/// Parse `" w=792 h=528 stride=99 bytes=52272"` into the native geometry.
fn parse_geometry(rest: &str) -> Option<PanelGeometry> {
    let mut width = None;
    let mut height = None;
    for token in rest.split_whitespace() {
        match token.split_once('=') {
            Some(("w", v)) => width = v.parse().ok(),
            Some(("h", v)) => height = v.parse().ok(),
            _ => {}
        }
    }
    Some(PanelGeometry {
        width: width?,
        height: height?,
    })
}

fn finish_shot(shot: &mut ShotCollector, out_path: Option<&str>) {
    let Some(geometry) = shot.geometry else {
        eprintln!("shot: missing/garbled header, skipping");
        return;
    };
    let Some(bits) = base64_decode(&shot.base64) else {
        eprintln!("shot: base64 decode failed");
        return;
    };
    // The device sends native (landscape) bits; read them back through the
    // same rotation the screen runs so the PNG comes out portrait-correct.
    let Some(fb) = FrameBuffer::from_packed(geometry, Rotation::Portrait, bits) else {
        eprintln!(
            "shot: got {} bytes, expected {}",
            shot.base64.len(),
            geometry.frame_bytes()
        );
        return;
    };
    let Some(path) = out_path else {
        println!("(shot received; pass --out FILE.png to save it)");
        return;
    };
    // Reuse the emulator's screenshot encoder so a captured device frame
    // renders identically to an emulated one.
    match GrayFrame::from_framebuffer(&fb).save_png(Path::new(path)) {
        Ok(()) => println!("wrote {path}"),
        Err(e) => eprintln!("shot: writing {path} failed: {e}"),
    }
}

/// Minimal base64 decoder: skips `=` padding and whitespace, decodes the rest.
/// The firmware never emits mid-stream padding (57-byte, multiple-of-3 chunks),
/// so a full frame decodes cleanly; the tail cases cover partial captures.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn sextet(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut quad = [0u8; 4];
    let mut n = 0;
    for &c in s.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        quad[n] = sextet(c)?;
        n += 1;
        if n == 4 {
            out.push((quad[0] << 2) | (quad[1] >> 4));
            out.push((quad[1] << 4) | (quad[2] >> 2));
            out.push((quad[2] << 6) | quad[3]);
            n = 0;
        }
    }
    match n {
        0 => {}
        2 => out.push((quad[0] << 2) | (quad[1] >> 4)),
        3 => {
            out.push((quad[0] << 2) | (quad[1] >> 4));
            out.push((quad[1] << 4) | (quad[2] >> 2));
        }
        _ => return None, // a lone sextet can't exist in valid base64
    }
    Some(out)
}

fn fail(message: &str) -> ! {
    eprintln!("ferris-debug: {message}");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decode_matches_rfc_vectors() {
        assert_eq!(base64_decode("TWFu").unwrap(), b"Man");
        assert_eq!(base64_decode("TWE=").unwrap(), b"Ma");
        assert_eq!(base64_decode("TQ==").unwrap(), b"M");
        // Concatenated across "lines" with whitespace, as the wire delivers it.
        assert_eq!(base64_decode("TW\nFu\n").unwrap(), b"Man");
    }

    #[test]
    fn parse_geometry_reads_native_dims() {
        let g = parse_geometry(" w=792 h=528 stride=99 bytes=52272").unwrap();
        assert_eq!((g.width, g.height), (792, 528));
        assert!(parse_geometry(" stride=99").is_none());
    }

    #[test]
    fn handle_line_reassembles_a_shot_across_a_spliced_log_line() {
        // A stray log line mid-dump must not corrupt the base64.
        let mut shot = ShotCollector::default();
        handle_line("[SHOT] begin w=8 h=3 stride=1 bytes=3", &mut shot, None);
        handle_line("[SHOT] TW", &mut shot, None);
        handle_line("[INPUT] Press(Confirm)", &mut shot, None); // ignored
        handle_line("[SHOT] Fu", &mut shot, None);
        assert_eq!(base64_decode(&shot.base64).unwrap(), b"Man");
    }
}
