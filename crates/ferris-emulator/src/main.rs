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
//! Time lives here in the shell, not in the core: the boot splash advances
//! after a real delay, exactly like firmware would do with an Embassy timer.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferris_emulator::{DeviceProfile, Emulator};
use ferris_hal::{Button, TiltDirection};

const BOOT_SPLASH: Duration = Duration::from_millis(800);

fn main() {
    let mut device = DeviceProfile::x4();
    let mut port = 3456u16;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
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
            other => {
                eprintln!("unknown argument '{other}'");
                eprintln!("usage: ferris-emulator [--device x3|x4] [--port N]");
                std::process::exit(2);
            }
        }
    }

    let emulator = Arc::new(Mutex::new(Emulator::new(device)));

    // The shell owns time: complete the boot splash after a real delay.
    {
        let emulator = Arc::clone(&emulator);
        std::thread::spawn(move || {
            std::thread::sleep(BOOT_SPLASH);
            emulator.lock().unwrap().finish_boot();
        });
    }

    let listener = TcpListener::bind(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("cannot bind 127.0.0.1:{port}: {e}"));
    println!(
        "{} emulator listening on http://127.0.0.1:{port}/",
        device.model.name()
    );

    for stream in listener.incoming().flatten() {
        let emulator = Arc::clone(&emulator);
        std::thread::spawn(move || {
            if let Err(e) = handle(stream, &emulator) {
                // Client disconnects land here too; log rather than die so
                // real bugs (encoding failures) stay visible.
                eprintln!("connection error: {e}");
            }
        });
    }
}

fn handle(mut stream: TcpStream, emulator: &Mutex<Emulator>) -> std::io::Result<()> {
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
            let emu = emulator.lock().unwrap();
            let html = index_html(&emu);
            respond(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
            )
        }
        ("GET", "/frame.png") => {
            let png = {
                let emu = emulator.lock().unwrap();
                encode_frame(&emu)
            };
            respond(&mut stream, "200 OK", "image/png", &png)
        }
        ("GET", "/status") => {
            let json = {
                let emu = emulator.lock().unwrap();
                format!(
                    "{{\"device\":\"{}\",\"activity\":\"{}\",\"refreshes\":{},\"busy_ms\":{}}}",
                    emu.profile().model.name(),
                    emu.activity(),
                    emu.frames().len(),
                    emu.display_busy_ms()
                )
            };
            respond(&mut stream, "200 OK", "application/json", json.as_bytes())
        }
        ("POST", "/input") => {
            let key = query.strip_prefix("b=").unwrap_or("");
            let ok = {
                let mut emu = emulator.lock().unwrap();
                apply_input(&mut emu, key)
            };
            if ok {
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

fn apply_input(emu: &mut Emulator, key: &str) -> bool {
    let button = match key {
        "back" => Some(Button::Back),
        "confirm" => Some(Button::Confirm),
        "left" => Some(Button::Left),
        "right" => Some(Button::Right),
        "up" => Some(Button::Up),
        "down" => Some(Button::Down),
        "power" => Some(Button::Power),
        _ => None,
    };
    if let Some(button) = button {
        emu.press(button);
        return true;
    }
    match key {
        "tilt_forward" => emu.tilt(TiltDirection::Forward).is_ok(),
        "tilt_backward" => emu.tilt(TiltDirection::Backward).is_ok(),
        _ => false,
    }
}

fn encode_frame(emu: &Emulator) -> Vec<u8> {
    let frame = emu.gray_frame();
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, frame.width, frame.height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(&frame.pixels).expect("png data");
    }
    out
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
    let device = emu.profile().model.name();
    let has_imu = emu.profile().caps.imu;
    let tilt_controls = if has_imu {
        r#"<button data-b="tilt_backward" title="Tilt back (T)">&#8630; tilt</button>
           <button data-b="tilt_forward" title="Tilt forward (G)">tilt &#8631;</button>"#
    } else {
        ""
    };
    format!(
        r##"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>{device} — ferris-reader emulator</title>
<style>
  body {{ font-family: system-ui, sans-serif; background:#2b2b2b; color:#ddd;
         display:flex; flex-direction:column; align-items:center; gap:12px; padding:24px; }}
  .device {{ background:#111; padding:26px 20px; border-radius:18px; box-shadow:0 8px 30px #0008; }}
  img {{ width:300px; image-rendering:pixelated; background:#fff; display:block; border-radius:2px; }}
  .row {{ display:flex; gap:8px; flex-wrap:wrap; justify-content:center; }}
  button {{ background:#444; color:#eee; border:1px solid #666; border-radius:8px;
            padding:8px 14px; cursor:pointer; font-size:14px; }}
  button:active {{ background:#777; }}
  #status {{ font-size:12px; color:#999; }}
</style></head>
<body>
  <h3>{device} &mdash; ferris-reader emulator</h3>
  <div class="device"><img id="screen" src="/frame.png" alt="screen"></div>
  <div class="row">
    <button data-b="back" title="Backspace / Esc">Back</button>
    <button data-b="confirm" title="Enter">Confirm</button>
    <button data-b="left" title="ArrowLeft">&larr;</button>
    <button data-b="right" title="ArrowRight">&rarr;</button>
    <button data-b="up" title="ArrowUp">Side &uarr;</button>
    <button data-b="down" title="ArrowDown">Side &darr;</button>
    <button data-b="power" title="P">Power</button>
    {tilt_controls}
  </div>
  <div id="status"></div>
<script>
  const send = b => fetch('/input?b=' + b, {{method:'POST'}}).then(refresh);
  const refresh = () => {{
    document.getElementById('screen').src = '/frame.png?t=' + Date.now();
    fetch('/status').then(r => r.json()).then(s => {{
      document.getElementById('status').textContent =
        s.activity + ' | ' + s.refreshes + ' refreshes | ' + s.busy_ms + 'ms display-busy';
    }});
  }};
  document.querySelectorAll('button').forEach(el =>
    el.addEventListener('click', () => send(el.dataset.b)));
  const keys = {{ArrowLeft:'left', ArrowRight:'right', ArrowUp:'up', ArrowDown:'down',
               Enter:'confirm', Backspace:'back', Escape:'back', p:'power',
               t:'tilt_backward', g:'tilt_forward'}};
  window.addEventListener('keydown', e => {{ if (keys[e.key]) {{ e.preventDefault(); send(keys[e.key]); }} }});
  setInterval(refresh, 400);
</script>
</body></html>"##
    )
}
