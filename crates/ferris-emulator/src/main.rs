//! Interactive emulator front-end.
//!
//! Serves the emulated device to a browser over plain HTTP (std-only, no
//! framework): the screen as a PNG that the page polls, and the physical
//! buttons as clickable controls / keyboard shortcuts. Run with:
//!
//! ```text
//! cargo run -p ferris-emulator -- --device x4 --port 3456
//! ```
//!
//! Time lives here in the shell, not in the core: the boot splash and
//! inactivity sleep advance from real deadlines, like the firmware timers.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferris_core::Rotation;
use ferris_emulator::{DeviceProfile, DirStorage, Emulator};
use ferris_hal::{BatteryReading, Button, Clock};

const BOOT_SPLASH: Duration = Duration::from_millis(800);

/// How often the emulator refreshes the clock indicator from the host clock.
/// Sub-minute so the displayed minute is never more than this stale (the core
/// only repaints on an actual minute rollover), mirroring the firmware's
/// DS3231 poll.
const CLOCK_POLL: Duration = Duration::from_secs(10);

/// Cadence of the shell heartbeat ([`Emulator::tick`]) — mirrors the
/// firmware's dwell ticker.
const DWELL_TICK: Duration = Duration::from_secs(10);

fn main() {
    let mut device = DeviceProfile::x4();
    let mut port = 3456u16;
    let mut sd_root: Option<std::path::PathBuf> = None;
    let mut open_gray = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--gray" => open_gray = true,
            "--device" => {
                let name = args.next().unwrap_or_default();
                device = DeviceProfile::by_name(&name).unwrap_or_else(|| {
                    eprintln!("unknown device '{name}', expected x3 or x4");
                    std::process::exit(2);
                });
            }
            "--port" => {
                port = args.next().and_then(|p| p.parse().ok()).unwrap_or_else(|| {
                    eprintln!("--port expects a number");
                    std::process::exit(2);
                });
            }
            "--sd" => {
                sd_root = Some(args.next().unwrap_or_default().into());
            }
            other => {
                eprintln!("unknown argument '{other}'");
                eprintln!("usage: ferris-emulator [--device x3|x4] [--port N] [--sd DIR] [--gray]");
                std::process::exit(2);
            }
        }
    }

    // The mounted host directory is the SD card: drop books in it to
    // browse them, and settings/state persist inside it across runs, like
    // the card on the device.
    let sd_root = sd_root.unwrap_or_else(|| {
        std::env::temp_dir().join(format!(
            "ferris-emulator-sd-{}",
            if device.model == ferris_hal::DeviceModel::X3 {
                "x3"
            } else {
                "x4"
            }
        ))
    });
    if let Err(e) = std::fs::create_dir_all(&sd_root) {
        eprintln!("cannot create SD root {}: {e}", sd_root.display());
        std::process::exit(2);
    }
    println!("SD card root: {}", sd_root.display());
    let storage = Box::new(DirStorage::new(sd_root));

    let mut emulator = Emulator::with_storage(device, storage);

    // Timer threads never touch the emulator (it is deliberately not `Send`
    // since the async decode work #41): they send pulses the single-threaded
    // serve loop below applies between requests.
    enum Pulse {
        FinishBoot,
        Dwell,
        Clock(Clock),
    }
    let (pulse_tx, pulse_rx) = mpsc::channel::<Pulse>();

    // Seed a plausible battery so the indicator shows in the demo, on models
    // that have a fuel gauge (X3). Static — there is no live control here; the
    // device reads the real BQ27220. ponytail: add a level control if the demo
    // ever needs to show the indicator at other charge levels.
    if device.model.caps().fuel_gauge {
        let _ = emulator.set_battery(BatteryReading {
            percent: 76,
            millivolts: 3900,
            milliamps: -120,
        });
    }

    // The shell owns time: complete the boot splash after a real delay.
    // `--gray` then lands straight on the grayscale test card (the twin of
    // the on-device serial `gray` command).
    {
        let tx = pulse_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(BOOT_SPLASH);
            let _ = tx.send(Pulse::FinishBoot);
        });
    }

    // The dwell heartbeat the firmware's periodic ticker provides on device:
    // lets the reader's background autosave fire interactively too.
    {
        let tx = pulse_tx.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(DWELL_TICK);
            let _ = tx.send(Pulse::Dwell);
        });
    }

    // Drive the clock indicator from the host clock, on models with an RTC (X3),
    // the way the firmware DS3231 task feeds `Event::Clock`. ponytail: this is
    // UTC — deriving local time would need a timezone dependency; add one if the
    // demo needs wall-clock local time rather than a live ticking clock.
    if device.model.caps().rtc {
        let tx = pulse_tx.clone();
        std::thread::spawn(move || loop {
            if let Some(clock) = host_utc_clock() {
                let _ = tx.send(Pulse::Clock(clock));
            }
            std::thread::sleep(CLOCK_POLL);
        });
    }

    let listener = TcpListener::bind(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("cannot bind 127.0.0.1:{port}: {e}"));
    println!(
        "{} emulator listening on http://127.0.0.1:{port}/",
        device.model.name()
    );

    // Single-threaded serve loop: connections handled inline (a local demo
    // tool serves one browser), timer pulses applied between requests.
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let mut last_input = Instant::now();
    loop {
        if !emulator.is_sleeping()
            && emulator
                .settings()
                .inactivity_timeout
                .milliseconds()
                .is_some_and(|timeout| last_input.elapsed().as_millis() >= u128::from(timeout))
        {
            emulator.sleep_for_inactivity();
        }
        while let Ok(pulse) = pulse_rx.try_recv() {
            match pulse {
                Pulse::FinishBoot => {
                    emulator.finish_boot();
                    if open_gray {
                        emulator.open_gray_card();
                    }
                }
                Pulse::Dwell => emulator.tick(),
                Pulse::Clock(clock) => {
                    // Once the user sets the clock in Settings, stop
                    // overwriting it (no writable chip here, so the set value
                    // only lives in-app).
                    if !emulator.clock_overridden() {
                        let _ = emulator.set_clock(clock);
                    }
                }
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if let Err(e) = handle(stream, &mut emulator, &mut last_input) {
                    // Client disconnects land here too; log rather than die so
                    // real bugs (encoding failures) stay visible.
                    eprintln!("connection error: {e}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if !service_idle(&mut emulator) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Err(e) => eprintln!("accept error: {e}"),
        }
    }
}

fn service_idle(emulator: &mut Emulator) -> bool {
    emulator.step_background()
}

fn handle(
    mut stream: TcpStream,
    emulator: &mut Emulator,
    last_input: &mut Instant,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    // Drain headers; we only route on the request line.
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length.min(4096)];
        reader.read_exact(&mut body)?;
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };

    match (method, path) {
        ("GET", "/") => {
            let emu = &mut *emulator;
            let html = index_html(emu);
            respond(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
            )
        }
        ("GET", "/frame.png") => {
            let png = {
                let emu = &mut *emulator;
                emu.gray_frame().to_png()
            };
            respond(&mut stream, "200 OK", "image/png", &png)
        }
        ("GET", "/status") => {
            let json = {
                let emu = &mut *emulator;
                format!(
                    "{{\"device\":\"{}\",\"activity\":\"{}\",\"rotation\":\"{:?}\",\"refreshes\":{},\"busy_ms\":{},\"sleeping\":{}}}",
                    emu.profile().model.name(),
                    emu.activity(),
                    emu.rotation(),
                    emu.frames().len(),
                    emu.display_busy_ms(),
                    emu.is_sleeping()
                )
            };
            respond(&mut stream, "200 OK", "application/json", json.as_bytes())
        }
        ("POST", "/input") => {
            let key = query.strip_prefix("b=").unwrap_or("");
            let ok = {
                let emu = &mut *emulator;
                apply_input(emu, key)
            };
            if ok {
                *last_input = Instant::now();
                respond(&mut stream, "200 OK", "text/plain", b"ok")
            } else {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    b"unknown input",
                )
            }
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found"),
    }
}

/// The host wall clock as a [`Clock`], in UTC. Derives hour-of-day and
/// minute-of-hour straight from the Unix timestamp — no calendar, no timezone,
/// no dependency — which is all the `HH:MM` indicator needs. `None` only if the
/// host clock is before the epoch (unreachable in practice).
fn host_utc_clock() -> Option<Clock> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let hour = (secs / 3600 % 24) as u8;
    let minute = (secs / 60 % 60) as u8;
    Clock::new(hour, minute)
}

fn apply_input(emu: &mut Emulator, key: &str) -> bool {
    // "rot_<pose>" rotates the screen — the stand-in for turning the device.
    if let Some(pose) = key.strip_prefix("rot_") {
        let rotation = match pose {
            "portrait" => Rotation::Portrait,
            "portrait_inv" => Rotation::PortraitInverted,
            "landscape_cw" => Rotation::LandscapeCw,
            "landscape_ccw" => Rotation::LandscapeCcw,
            _ => return false,
        };
        emu.set_rotation(rotation);
        return true;
    }
    // "long_<name>" injects a long-press of the same button.
    let (name, long) = match key.strip_prefix("long_") {
        Some(rest) => (rest, true),
        None => (key, false),
    };
    let Ok(button) = name.parse::<Button>() else {
        return false;
    };
    if long {
        emu.long_press(button);
    } else {
        emu.press(button);
    }
    true
}

fn respond(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

fn index_html(emu: &Emulator) -> String {
    include_str!("index.html")
        .replace("__DEVICE__", emu.profile().model.name())
        .replace(
            "__DEVICE_CLASS__",
            if emu.profile().model == ferris_hal::DeviceModel::X3 {
                "x3"
            } else {
                "x4"
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferris_emulator::MemoryStorage;

    const EPUB: &[u8] = include_bytes!("../../../testdata/books/test_tables_torture.epub");

    #[test]
    fn x3_front_end_uses_the_device_svg_controls() {
        let html = index_html(&Emulator::new(DeviceProfile::x3()));
        let shell = html
            .split_once("<svg id=\"x3-svg\"")
            .unwrap()
            .1
            .split_once("</svg>")
            .unwrap()
            .0;

        assert!(html.contains("<body class=\"x3\">"));
        assert!(html.contains("aria-label=\"Xteink X3 emulator\""));
        for button in ["power", "up", "down", "back", "confirm", "left", "right"] {
            assert!(shell.contains(&format!("<g data-b=\"{button}\"")));
        }
        assert!(html.contains("s.refreshes !== requestedRefreshes"));
        assert!(html.contains("width:min(710px,95vw)"));
        assert!(html.contains("rotate(180 355 511)"));
        assert!(!html.contains("Date.now()"));
        assert!(!html.contains("__DEVICE"));
    }

    #[test]
    fn x4_front_end_uses_the_device_svg_controls() {
        let html = index_html(&Emulator::new(DeviceProfile::x4()));
        let shell = html
            .split_once("<svg id=\"x4-svg\"")
            .unwrap()
            .1
            .split_once("</svg>")
            .unwrap()
            .0;

        assert!(html.contains("<body class=\"x4\">"));
        assert!(html.contains("aria-label=\"Xteink X4 emulator\""));
        for button in ["power", "up", "down", "back", "confirm", "left", "right"] {
            assert!(shell.contains(&format!("<g data-b=\"{button}\"")));
        }
        assert!(html.contains(".x4 .x4-device { display:block; }"));
        assert!(shell.contains("x=\"610\" y=\"390\" width=\"12\" height=\"132\""));
        assert!(shell.contains("x=\"130\" y=\"987\" width=\"170\" height=\"11\""));
        assert!(html.contains("rotate(180 325 511)"));
        assert!(!html.contains("generic-buttons"));
        assert!(!html.contains("__DEVICE"));
    }

    #[test]
    fn interactive_idle_path_advances_a_cold_epub_to_readable_content() {
        let store = MemoryStorage::new();
        store.seed("/book.epub", EPUB);
        let mut emulator = Emulator::with_storage(DeviceProfile::x4(), Box::new(store));
        emulator.finish_boot();
        emulator.press(Button::Confirm);
        emulator.press(Button::Confirm);

        assert_eq!(emulator.activity(), "reader");
        assert!(emulator.has_background_work());
        let readable = |emu: &Emulator| emu.reader_page_state().is_some_and(|page| page.readable());
        assert!(!readable(&emulator));

        assert!(
            (0..64).any(|_| {
                let frames = emulator.frames().len();
                service_idle(&mut emulator);
                readable(&emulator) && emulator.frames().len() > frames
            }),
            "readable content was not presented"
        );
    }
}
