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

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferris_core::{FrameBuffer, Rotation};
use ferris_emulator::GrayFrame;
use ferris_hal::PanelGeometry;

/// Default port for the Xteink X3's USB-Serial-JTAG (VID 303a:1001). The other
/// enumerated ACM device on a dev box is usually something else entirely.
const DEFAULT_PORT: &str = "/dev/ttyACM1";

/// Response line prefixes the firmware uses; everything else on the wire is a
/// plain `esp-println` log line and is passed through untouched.
const PREFIXES: [&str; 10] = [
    "[DBG]", "[SCENE]", "[TREE]", "[SHOT]", "[TRACE]", "[TTFR]", "[PROF]", "[LS]", "[GET]",
    "[STAT]",
];

fn main() {
    let mut port = DEFAULT_PORT.to_string();
    let mut out: Option<String> = None;
    let mut raw = false;
    let mut expected_cache: Option<String> = None;
    let mut book: Option<String> = None;
    let mut record: Option<String> = None;
    let mut profile_record: Option<String> = None;
    let mut command_words: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = args.next().unwrap_or_else(|| fail("--port needs a value")),
            "--out" => out = Some(args.next().unwrap_or_else(|| fail("--out needs a value"))),
            "--raw" => raw = true,
            "--expect-cache" => {
                let mode = args
                    .next()
                    .unwrap_or_else(|| fail("--expect-cache needs disabled or enabled"));
                if !matches!(mode.as_str(), "disabled" | "enabled") {
                    fail("--expect-cache needs disabled or enabled");
                }
                expected_cache = Some(mode);
            }
            "--book" => {
                book = Some(args.next().unwrap_or_else(|| fail("--book needs a path")));
            }
            "--record" => {
                record = Some(args.next().unwrap_or_else(|| fail("--record needs a path")));
            }
            "--profile-record" => {
                profile_record = Some(
                    args.next()
                        .unwrap_or_else(|| fail("--profile-record needs a path")),
                );
            }
            "-h" | "--help" => {
                eprintln!(
                    "usage: ferris-debug [--port DEV] [--out FILE] [--raw] [--expect-cache MODE] [--book PATH] [--record FILE] [--profile-record FILE] [command...]\n\
                     commands: press|long <btn>, rotate portrait|inverted|cw|ccw, time HH:MM, gray, scene, tree, shot, trace on|off,\n\
                     \x20         ttfr [runs]   (five or more TTFR runs; --book PATH makes them self-contained),\n\
                     \x20         ls <device-path>, rm <device-path>, mkdir <device-path>, stat <device-path>,\n\
                     \x20         put <local-file> <device-path>   (upload a file to the SD card),\n\
                     \x20         get <device-path> --out <local-file>   (download a file from the SD card)"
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

    // `get <device-path> --out <local>`: the framed download flow. Like `put`
    // it needs its own reader (collect the base64 body, decode to a file)
    // rather than the pass-through `run`.
    if command_words.first().map(String::as_str) == Some("get") {
        if command_words.len() < 2 {
            fail("get needs <device-path> (and --out <local-file>)");
        }
        // Join the tail so an unquoted device path with spaces ("Author,
        // Name/Book") still arrives as one path token.
        let remote = command_words[1..].join(" ");
        let Some(local) = out.as_deref() else {
            fail("get needs --out <local-file>");
        };
        get_file(&mut serial, &remote, local);
        return;
    }

    // `ttfr [runs]`: a multi-command workflow. Each device-side `ttfr`
    // injects Confirm from the Library and reports only after pixels are on
    // glass; the host returns with Back and summarizes at least five runs.
    if command_words.first().map(String::as_str) == Some("ttfr") {
        let runs = match command_words.as_slice() {
            [_] => 5,
            [_, runs] => runs
                .parse::<usize>()
                .unwrap_or_else(|_| fail("ttfr runs must be a number")),
            _ => fail("ttfr takes at most one run count"),
        };
        if runs < 5 {
            fail("ttfr requires at least five runs");
        }
        if book.is_some() && expected_cache.is_none() {
            fail("--book TTFR runs also need --expect-cache disabled or enabled");
        }
        if record.is_some() && profile_record.is_some() {
            fail("use either --record or --profile-record, not both");
        }
        run_ttfr(
            &mut serial,
            runs,
            raw,
            expected_cache.as_deref(),
            book.as_deref(),
            record.as_deref(),
            profile_record.as_deref(),
        );
        return;
    }
    if expected_cache.is_some() {
        fail("--expect-cache is only valid with ttfr");
    }
    if book.is_some() {
        fail("--book is only valid with ttfr");
    }
    if record.is_some() {
        fail("--record is only valid with ttfr");
    }
    if profile_record.is_some() {
        fail("--profile-record is only valid with ttfr");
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TtfrMetric {
    elapsed_ms: u64,
    read_ms: u64,
    read_bytes: u64,
    write_ms: u64,
    write_bytes: u64,
    metadata_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TtfrResult {
    readable: TtfrMetric,
    complete: TtfrMetric,
    phases: TtfrPhases,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TtfrPhases {
    open_ms: u64,
    target_ms: u64,
    images_ms: u64,
    present_ms: u64,
    refresh_fast: u64,
    refresh_half: u64,
    refresh_full: u64,
    cache_ready_at_start: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProfileHeader {
    version: u64,
    ram_bytes: u64,
    capacity: u64,
    depth: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileStage {
    name: String,
    calls: u64,
    inclusive_us: u64,
    self_us: u64,
    min_us: u64,
    max_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProfileEnd {
    stages: u64,
    callsite_overflow: u64,
    depth_overflow: u64,
    mismatched_exits: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileRun {
    header: ProfileHeader,
    stages: Vec<ProfileStage>,
    end: ProfileEnd,
}

fn run_ttfr(
    serial: &mut File,
    runs: usize,
    raw: bool,
    expected_cache: Option<&str>,
    book: Option<&str>,
    record_path: Option<&str>,
    profile_record_path: Option<&str>,
) {
    let mut results = Vec::with_capacity(runs);
    let mut profiles = Vec::with_capacity(runs);
    let mut cache_mode: Option<&'static str> = None;
    for run_index in 0..runs {
        if let (Some(book), Some(cache)) = (book, expected_cache) {
            send_line(serial, &format!("benchmark {cache} {book}"));
        } else {
            send_line(serial, "ttfr");
        }
        let (result, mode, profile) = await_ttfr(serial, Duration::from_secs(600), raw);
        if let Some(previous) = cache_mode {
            if previous != mode {
                fail("device cache mode changed during TTFR run");
            }
        } else {
            cache_mode = Some(mode);
            if mode == "enabled" && expected_cache.is_none() {
                eprintln!(
                    "ttfr: cache is enabled; use Settings -> Disable cache for repeatable cold runs"
                );
            }
        }
        if raw {
            println!(
                "[TTFR] run={} readable={}ms complete={}ms",
                run_index + 1,
                result.readable.elapsed_ms,
                result.complete.elapsed_ms
            );
        }
        results.push(result);
        profiles.push(profile);

        // Leave the reader after the completion present. For a direct serial
        // benchmark this returns to Home; for legacy `ttfr` it returns to the
        // same selected Library entry. Either repaint consumes grayscale
        // residue outside the next measured interval.
        send_line(serial, "press back");
        if await_dbg_line(serial, "injected", Duration::from_secs(15)).is_none() {
            fail("timed out returning to the Library after TTFR run");
        }
        if expected_cache.is_some_and(|expected| expected != mode) {
            fail(&format!(
                "TTFR cache mode is {mode}, expected {}",
                expected_cache.unwrap_or("unknown")
            ));
        }
        if result.phases.refresh_half != 0 || result.phases.refresh_full != 0 {
            fail(&format!(
                "TTFR run {} used a slow panel refresh (half={}, full={}); benchmark requires Fast-only base refreshes",
                run_index + 1,
                result.phases.refresh_half,
                result.phases.refresh_full,
            ));
        }
        if book.is_some() && mode == "enabled" && !result.phases.cache_ready_at_start {
            fail("cache-enabled TTFR run started from an incomplete cache; warm until status reports build=no");
        }
    }

    if book.is_some() {
        send_line(serial, "benchmark restore");
        if await_dbg_line(serial, "benchmark", Duration::from_secs(15)).is_none() {
            fail("timed out restoring device settings after TTFR benchmark");
        }
    }

    let cache_mode = cache_mode.unwrap_or("unknown");
    if raw {
        println!("[TTFR] summary runs={runs} cache={cache_mode}");
        write_ttfr_summary("readable", results.iter().map(|r| r.readable));
        write_ttfr_summary("complete", results.iter().map(|r| r.complete));
        write_phase_summary(results.iter().map(|r| r.phases));
    } else {
        print!("{}", format_ttfr_report(&results, cache_mode));
    }
    let profile_runs: Option<Vec<&ProfileRun>> = profiles.iter().map(Option::as_ref).collect();
    if profiles.iter().any(Option::is_some) && profile_runs.is_none() {
        fail("profiling appeared in only some TTFR runs");
    }
    if let Some(profile_runs) = &profile_runs {
        validate_profile_runs(profile_runs);
        print!("{}", format_profile_report(profile_runs));
    }
    if let Some(path) = record_path {
        if profile_runs.is_some() {
            fail("instrumented firmware cannot write a standard TTFR record; use --profile-record");
        }
        write_ttfr_record(path, &results, cache_mode, book.unwrap_or("unknown"));
        eprintln!("benchmark record: {path}");
    }
    if let Some(path) = profile_record_path {
        let profile_runs = profile_runs
            .as_deref()
            .unwrap_or_else(|| fail("device firmware was built without --features bench-profile"));
        write_profile_record(
            path,
            &results,
            profile_runs,
            cache_mode,
            book.unwrap_or("unknown"),
        );
        eprintln!("profile benchmark record: {path}");
    }
}

fn send_line(serial: &mut File, line: &str) {
    if let Err(e) = writeln!(serial, "{line}").and_then(|()| serial.flush()) {
        fail(&format!("write failed: {e}"));
    }
}

fn await_ttfr(
    serial: &mut File,
    hard_limit: Duration,
    raw: bool,
) -> (TtfrResult, &'static str, Option<ProfileRun>) {
    let deadline = Instant::now() + hard_limit;
    let mut pending = String::new();
    let mut buf = [0u8; 1024];
    let mut readable = None;
    let mut phases = None;
    let mut cache_mode = None;
    let mut profile_header = None;
    let mut profile_stages = Vec::new();
    let mut profile = None;
    while Instant::now() < deadline {
        let n = match serial.read(&mut buf) {
            Ok(n) => n,
            Err(e) => fail(&format!("read failed: {e}")),
        };
        if n == 0 {
            continue;
        }
        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(nl) = pending.find('\n') {
            let line: String = pending.drain(..=nl).collect();
            let line = line.trim_end();
            if raw && (line.starts_with("[TTFR]") || line.starts_with("[PROF]")) {
                println!("{line}");
            }
            if let Some(mode) = line.strip_prefix("[TTFR] start cache=") {
                cache_mode = match mode.split_whitespace().next() {
                    Some("disabled") => Some("disabled"),
                    Some("enabled") => Some("enabled"),
                    _ => None,
                };
            } else if line.starts_with("[PROF] begin ") {
                profile_header = Some(
                    parse_profile_header(line)
                        .unwrap_or_else(|| fail("garbled profile header response")),
                );
                profile_stages.clear();
                profile = None;
            } else if line.starts_with("[PROF] stage ") {
                profile_stages.push(
                    parse_profile_stage(line)
                        .unwrap_or_else(|| fail("garbled profile stage response")),
                );
            } else if line.starts_with("[PROF] end ") {
                let header = profile_header
                    .take()
                    .unwrap_or_else(|| fail("profile end arrived before profile header"));
                let end =
                    parse_profile_end(line).unwrap_or_else(|| fail("garbled profile end response"));
                if end.stages != profile_stages.len() as u64 {
                    fail("profile stage count does not match its end record");
                }
                profile = Some(ProfileRun {
                    header,
                    stages: std::mem::take(&mut profile_stages),
                    end,
                });
            } else if line.starts_with("[TTFR] readable ") {
                readable = parse_ttfr_metric(line);
            } else if line.starts_with("[TTFR] phases ") {
                phases = parse_ttfr_phases(line);
            } else if line.starts_with("[TTFR] complete ") {
                let complete = parse_ttfr_metric(line)
                    .unwrap_or_else(|| fail("garbled TTFR-complete response"));
                let readable =
                    readable.unwrap_or_else(|| fail("TTFR-complete arrived before TTFR-readable"));
                let phases = phases.unwrap_or_else(|| fail("TTFR response omitted phase totals"));
                let mode = cache_mode.unwrap_or_else(|| fail("TTFR response omitted cache mode"));
                return (
                    TtfrResult {
                        readable,
                        complete,
                        phases,
                    },
                    mode,
                    profile,
                );
            } else if line.starts_with("[TTFR] error:") {
                fail(line);
            }
        }
    }
    fail("TTFR run exceeded the 10-minute hard limit")
}

fn parse_ttfr_phases(line: &str) -> Option<TtfrPhases> {
    let value = |name: &str| {
        line.split_whitespace()
            .find_map(|token| token.strip_prefix(name))?
            .strip_suffix("ms")?
            .parse::<u64>()
            .ok()
    };
    Some(TtfrPhases {
        open_ms: value("open=")?,
        target_ms: value("target=")?,
        images_ms: value("images=")?,
        present_ms: value("present=")?,
        refresh_fast: value_count(line, "refresh_fast=")?,
        refresh_half: value_count(line, "refresh_half=")?,
        refresh_full: value_count(line, "refresh_full=")?,
        cache_ready_at_start: match value_text(line, "cache_ready=")? {
            "true" => true,
            "false" => false,
            _ => return None,
        },
    })
}

fn value_count(line: &str, name: &str) -> Option<u64> {
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(name))?
        .parse()
        .ok()
}

fn value_text<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(name))
}

fn parse_profile_header(line: &str) -> Option<ProfileHeader> {
    Some(ProfileHeader {
        version: value_count(line, "version=")?,
        ram_bytes: value_count(line, "ram_bytes=")?,
        capacity: value_count(line, "capacity=")?,
        depth: value_count(line, "depth=")?,
    })
}

fn parse_profile_stage(line: &str) -> Option<ProfileStage> {
    Some(ProfileStage {
        name: value_text(line, "name=")?.to_string(),
        calls: value_count(line, "calls=")?,
        inclusive_us: value_count(line, "inclusive_us=")?,
        self_us: value_count(line, "self_us=")?,
        min_us: value_count(line, "min_us=")?,
        max_us: value_count(line, "max_us=")?,
    })
}

fn parse_profile_end(line: &str) -> Option<ProfileEnd> {
    Some(ProfileEnd {
        stages: value_count(line, "stages=")?,
        callsite_overflow: value_count(line, "callsite_overflow=")?,
        depth_overflow: value_count(line, "depth_overflow=")?,
        mismatched_exits: value_count(line, "mismatched_exits=")?,
    })
}

fn parse_ttfr_metric(line: &str) -> Option<TtfrMetric> {
    let value = |name: &str| {
        line.split_whitespace()
            .find_map(|token| token.strip_prefix(name))
            .and_then(|value| value.parse::<u64>().ok())
    };
    let transfer = |name: &str| {
        let value = line
            .split_whitespace()
            .find_map(|token| token.strip_prefix(name))?;
        let (time, bytes) = value.split_once('/')?;
        Some((
            time.strip_suffix("ms")?.parse::<u64>().ok()?,
            bytes.strip_suffix('B')?.parse::<u64>().ok()?,
        ))
    };
    let (read_ms, read_bytes) = transfer("sd_r=")?;
    let (write_ms, write_bytes) = transfer("sd_w=")?;
    Some(TtfrMetric {
        elapsed_ms: value("ms=")?,
        read_ms,
        read_bytes,
        write_ms,
        write_bytes,
        metadata_ms: line
            .split_whitespace()
            .find_map(|token| token.strip_prefix("sd_m="))?
            .strip_suffix("ms")?
            .parse()
            .ok()?,
    })
}

fn write_ttfr_summary(label: &str, metrics: impl Iterator<Item = TtfrMetric>) {
    let metrics: Vec<_> = metrics.collect();
    let field = |select: fn(&TtfrMetric) -> u64| summary(metrics.iter().map(select));
    let (ms_med, ms_min, ms_max) = field(|m| m.elapsed_ms);
    let (r_ms_med, r_ms_min, r_ms_max) = field(|m| m.read_ms);
    let (r_b_med, r_b_min, r_b_max) = field(|m| m.read_bytes);
    let (w_ms_med, w_ms_min, w_ms_max) = field(|m| m.write_ms);
    let (w_b_med, w_b_min, w_b_max) = field(|m| m.write_bytes);
    let (m_ms_med, m_ms_min, m_ms_max) = field(|m| m.metadata_ms);
    println!(
        "[TTFR] {label} median={ms_med}ms range={ms_min}..{ms_max}ms \
         sd_r={r_ms_med}ms({r_ms_min}..{r_ms_max})/{r_b_med}B({r_b_min}..{r_b_max}) \
         sd_w={w_ms_med}ms({w_ms_min}..{w_ms_max})/{w_b_med}B({w_b_min}..{w_b_max}) \
         sd_m={m_ms_med}ms({m_ms_min}..{m_ms_max})"
    );
}

fn write_phase_summary(phases: impl Iterator<Item = TtfrPhases>) {
    let phases: Vec<_> = phases.collect();
    let field = |select: fn(&TtfrPhases) -> u64| summary(phases.iter().map(select));
    let (open_med, open_min, open_max) = field(|p| p.open_ms);
    let (target_med, target_min, target_max) = field(|p| p.target_ms);
    let (images_med, images_min, images_max) = field(|p| p.images_ms);
    let (present_med, present_min, present_max) = field(|p| p.present_ms);
    let (fast_med, fast_min, fast_max) = field(|p| p.refresh_fast);
    let (half_med, half_min, half_max) = field(|p| p.refresh_half);
    let (full_med, full_min, full_max) = field(|p| p.refresh_full);
    println!(
        "[TTFR] phases open={open_med}ms({open_min}..{open_max}) \
         target={target_med}ms({target_min}..{target_max}) \
         images={images_med}ms({images_min}..{images_max}) \
         present={present_med}ms({present_min}..{present_max}) \
         refresh_fast={fast_med}({fast_min}..{fast_max}) \
         refresh_half={half_med}({half_min}..{half_max}) \
         refresh_full={full_med}({full_min}..{full_max})"
    );
}

fn format_ttfr_report(results: &[TtfrResult], cache_mode: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# TTFR benchmark\n");
    let _ = writeln!(out, "- Runs: {}", results.len());
    let _ = writeln!(out, "- Cache: {cache_mode}\n");
    let cache_state =
        if cache_mode == "enabled" && results.iter().all(|r| r.phases.cache_ready_at_start) {
            "complete"
        } else if cache_mode == "disabled" {
            "forced rebuild"
        } else {
            "incomplete"
        };
    let _ = writeln!(out, "- Cache state at start: {cache_state}\n");
    let _ = writeln!(
        out,
        "- Panel policy: Fast-only base refreshes; Half/Full invalidates the run\n"
    );
    let _ = writeln!(out, "## Per run\n");
    let _ = writeln!(out, "| Run | Readable | Complete |");
    let _ = writeln!(out, "| ---: | ---: | ---: |");
    for (index, result) in results.iter().enumerate() {
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            index + 1,
            duration(result.readable.elapsed_ms),
            duration(result.complete.elapsed_ms)
        );
    }

    let _ = writeln!(out, "\n## Milestones\n");
    let _ = writeln!(
        out,
        "| Milestone | Median | Range | SD read | SD write | SD metadata |"
    );
    let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: |");
    push_metric_report_row(&mut out, "Readable", results.iter().map(|r| r.readable));
    push_metric_report_row(&mut out, "Complete", results.iter().map(|r| r.complete));

    let _ = writeln!(out, "\n## Phases\n");
    let _ = writeln!(out, "| Phase | Median | Range |");
    let _ = writeln!(out, "| --- | ---: | ---: |");
    push_phase_report_row(&mut out, "Open", results.iter().map(|r| r.phases.open_ms));
    push_phase_report_row(
        &mut out,
        "Target",
        results.iter().map(|r| r.phases.target_ms),
    );
    push_phase_report_row(
        &mut out,
        "Images",
        results.iter().map(|r| r.phases.images_ms),
    );
    push_phase_report_row(
        &mut out,
        "Present (cumulative)",
        results.iter().map(|r| r.phases.present_ms),
    );

    let _ = writeln!(out, "\n## Panel refreshes\n");
    let _ = writeln!(out, "| Run | Fast | Half | Full |");
    let _ = writeln!(out, "| ---: | ---: | ---: | ---: |");
    for (index, result) in results.iter().enumerate() {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            index + 1,
            result.phases.refresh_fast,
            result.phases.refresh_half,
            result.phases.refresh_full
        );
    }
    out
}

fn validate_profile_runs(profiles: &[&ProfileRun]) {
    let Some(first) = profiles.first() else {
        fail("profile benchmark has no runs");
    };
    if first.header.version != 1 {
        fail("unsupported device profile protocol version");
    }
    for profile in profiles {
        if profile.header != first.header {
            fail("profile collector configuration changed between runs");
        }
        if profile.end.callsite_overflow != 0
            || profile.end.depth_overflow != 0
            || profile.end.mismatched_exits != 0
        {
            fail("profile collector overflowed or observed mismatched spans");
        }
        let mut names = std::collections::BTreeSet::new();
        for stage in &profile.stages {
            if stage.calls == 0
                || stage.self_us > stage.inclusive_us
                || stage.min_us > stage.max_us
                || !names.insert(stage.name.as_str())
            {
                fail("profile contains invalid or duplicate stage statistics");
            }
        }
    }
}

fn profile_stage_names(profiles: &[&ProfileRun]) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for profile in profiles {
        for stage in &profile.stages {
            names.insert(stage.name.clone());
        }
    }
    names.into_iter().collect()
}

fn profile_value(profile: &ProfileRun, name: &str, select: impl Fn(&ProfileStage) -> u64) -> u64 {
    profile
        .stages
        .iter()
        .find(|stage| stage.name == name)
        .map_or(0, select)
}

fn format_profile_report(profiles: &[&ProfileRun]) -> String {
    let mut rows: Vec<_> = profile_stage_names(profiles)
        .into_iter()
        .map(|name| {
            let calls = summary(
                profiles
                    .iter()
                    .map(|profile| profile_value(profile, &name, |stage| stage.calls)),
            );
            let inclusive = summary(
                profiles
                    .iter()
                    .map(|profile| profile_value(profile, &name, |stage| stage.inclusive_us)),
            );
            let self_time = summary(
                profiles
                    .iter()
                    .map(|profile| profile_value(profile, &name, |stage| stage.self_us)),
            );
            let maximum = summary(
                profiles
                    .iter()
                    .map(|profile| profile_value(profile, &name, |stage| stage.max_us)),
            );
            (name, calls, inclusive, self_time, maximum)
        })
        .collect();
    rows.sort_by(|left, right| {
        right
            .3
             .0
            .cmp(&left.3 .0)
            .then_with(|| right.2 .0.cmp(&left.2 .0))
            .then_with(|| left.0.cmp(&right.0))
    });

    let header = profiles[0].header;
    let mut out = String::new();
    let _ = writeln!(out, "\n# Fixed-memory profile\n");
    let _ = writeln!(
        out,
        "- Instrumentation: enabled (`bench-profile`); compare only with other profile records"
    );
    let _ = writeln!(
        out,
        "- Collector RAM: {} B aggregate table; 0 B event buffer",
        header.ram_bytes
    );
    let _ = writeln!(
        out,
        "- Capacity: {} stages; maximum nesting depth: {}\n",
        header.capacity, header.depth
    );
    let _ = writeln!(
        out,
        "| Stage (sorted by self time) | Calls median | Inclusive median (range) | Self median (range) | Longest call median |"
    );
    let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: |");
    for (name, calls, inclusive, self_time, maximum) in rows {
        let _ = writeln!(
            out,
            "| `{name}` | {} | {} ({}) | {} ({}) | {} |",
            calls.0,
            duration_us(inclusive.0),
            duration_us_range(inclusive.1, inclusive.2),
            duration_us(self_time.0),
            duration_us_range(self_time.1, self_time.2),
            duration_us(maximum.0),
        );
    }
    let _ = writeln!(
        out,
        "\nInclusive totals contain nested stages and must not be added together. Awaited SD stages are wall time; CPU stages are measured while synchronously executing."
    );
    out
}

fn duration_us(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.3} s", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.3} ms", value as f64 / 1_000.0)
    } else {
        format!("{value} µs")
    }
}

fn duration_us_range(min: u64, max: u64) -> String {
    format!("{}–{}", duration_us(min), duration_us(max))
}

fn write_ttfr_record(path: &str, results: &[TtfrResult], cache_mode: &str, book: &str) {
    let recorded_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    let git_commit = command_stdout("git", &["rev-parse", "HEAD"]);
    let working_tree_dirty =
        command_stdout("git", &["status", "--porcelain"]).is_some_and(|status| !status.is_empty());
    let record = format_ttfr_record(
        results,
        cache_mode,
        book,
        recorded_unix_ms,
        git_commit.as_deref(),
        working_tree_dirty,
    );
    let record_path = Path::new(path);
    if let Some(parent) = record_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .unwrap_or_else(|e| fail(&format!("cannot create {}: {e}", parent.display())));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(record_path)
        .unwrap_or_else(|e| fail(&format!("cannot create benchmark record {path}: {e}")));
    file.write_all(record.as_bytes())
        .unwrap_or_else(|e| fail(&format!("cannot write benchmark record {path}: {e}")));
}

fn write_profile_record(
    path: &str,
    results: &[TtfrResult],
    profiles: &[&ProfileRun],
    cache_mode: &str,
    book: &str,
) {
    let recorded_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    let git_commit = command_stdout("git", &["rev-parse", "HEAD"]);
    let working_tree_dirty =
        command_stdout("git", &["status", "--porcelain"]).is_some_and(|status| !status.is_empty());
    let record = format_profile_record(
        results,
        profiles,
        cache_mode,
        book,
        recorded_unix_ms,
        git_commit.as_deref(),
        working_tree_dirty,
    );
    let record_path = Path::new(path);
    if let Some(parent) = record_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .unwrap_or_else(|e| fail(&format!("cannot create {}: {e}", parent.display())));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(record_path)
        .unwrap_or_else(|e| fail(&format!("cannot create profile record {path}: {e}")));
    file.write_all(record.as_bytes())
        .unwrap_or_else(|e| fail(&format!("cannot write profile record {path}: {e}")));
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn format_ttfr_record(
    results: &[TtfrResult],
    cache_mode: &str,
    book: &str,
    recorded_unix_ms: u128,
    git_commit: Option<&str>,
    working_tree_dirty: bool,
) -> String {
    const STANDARD_BOOK: &str = "/pg30155-images.epub";
    const REPO_BOOK: &str = "testdata/books/pg30155-images.epub";
    let standard_fixture = book == STANDARD_BOOK;
    let size = standard_fixture
        .then(|| std::fs::metadata(REPO_BOOK).ok().map(|meta| meta.len()))
        .flatten();
    let cache_ready = results.iter().all(|run| run.phases.cache_ready_at_start);
    let mut out = String::new();
    let _ = writeln!(out, "{{");
    let _ = writeln!(out, "  \"schema\": \"ferris-reader.ttfr.v1\",");
    let _ = writeln!(out, "  \"recorded_unix_ms\": {recorded_unix_ms},");
    let _ = writeln!(out, "  \"source\": {{");
    let _ = writeln!(
        out,
        "    \"git_commit\": {},",
        git_commit.map_or_else(|| "null".to_string(), json_string)
    );
    let _ = writeln!(out, "    \"working_tree_dirty\": {working_tree_dirty}");
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"device\": {{");
    let _ = writeln!(out, "    \"model\": \"xteink-x3\",");
    let _ = writeln!(out, "    \"panel\": \"uc8253\"");
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"fixture\": {{");
    let _ = writeln!(out, "    \"device_path\": {},", json_string(book));
    let repository_path = if standard_fixture {
        json_string(REPO_BOOK)
    } else {
        "null".to_string()
    };
    let _ = writeln!(out, "    \"repository_path\": {},", repository_path);
    let _ = writeln!(
        out,
        "    \"size_bytes\": {},",
        size.map_or_else(|| "null".to_string(), |size| size.to_string())
    );
    if standard_fixture {
        let _ = writeln!(out, "    \"resume\": {{");
        let _ = writeln!(
            out,
            "      \"encoded_position\": \"9223372127049092105.0\","
        );
        let _ = writeln!(out, "      \"page\": 180,");
        let _ = writeln!(out, "      \"page_count\": 397,");
        let _ = writeln!(out, "      \"spine_section\": 21,");
        let _ = writeln!(out, "      \"local_offset\": 3081");
        let _ = writeln!(out, "    }}");
    } else {
        let _ = writeln!(out, "    \"resume\": null");
    }
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"configuration\": {{");
    let _ = writeln!(out, "    \"cache\": {},", json_string(cache_mode));
    let _ = writeln!(out, "    \"cache_ready_at_start\": {cache_ready},");
    let _ = writeln!(out, "    \"base_refresh_policy\": \"fast-only\",");
    let _ = writeln!(out, "    \"slow_refreshes_allowed\": false");
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"runs\": [");
    for (index, result) in results.iter().enumerate() {
        let comma = if index + 1 == results.len() { "" } else { "," };
        let _ = writeln!(out, "    {{");
        let _ = writeln!(out, "      \"run\": {},", index + 1);
        push_metric_json(&mut out, "readable", result.readable, true);
        push_metric_json(&mut out, "complete", result.complete, true);
        let _ = writeln!(out, "      \"phases_ms\": {{");
        let _ = writeln!(out, "        \"open\": {},", result.phases.open_ms);
        let _ = writeln!(out, "        \"target\": {},", result.phases.target_ms);
        let _ = writeln!(out, "        \"images\": {},", result.phases.images_ms);
        let _ = writeln!(out, "        \"present\": {}", result.phases.present_ms);
        let _ = writeln!(out, "      }},");
        let _ = writeln!(out, "      \"base_refreshes\": {{");
        let _ = writeln!(out, "        \"fast\": {},", result.phases.refresh_fast);
        let _ = writeln!(out, "        \"half\": {},", result.phases.refresh_half);
        let _ = writeln!(out, "        \"full\": {}", result.phases.refresh_full);
        let _ = writeln!(out, "      }},");
        let _ = writeln!(
            out,
            "      \"cache_ready_at_start\": {}",
            result.phases.cache_ready_at_start
        );
        let _ = writeln!(out, "    }}{comma}");
    }
    let _ = writeln!(out, "  ],");
    let _ = writeln!(out, "  \"summary\": {{");
    push_metric_summary_json(
        &mut out,
        "readable",
        results.iter().map(|r| r.readable),
        true,
    );
    push_metric_summary_json(
        &mut out,
        "complete",
        results.iter().map(|r| r.complete),
        true,
    );
    let _ = writeln!(out, "    \"phases_ms\": {{");
    push_range_json(
        &mut out,
        "open",
        results.iter().map(|r| r.phases.open_ms),
        6,
        true,
    );
    push_range_json(
        &mut out,
        "target",
        results.iter().map(|r| r.phases.target_ms),
        6,
        true,
    );
    push_range_json(
        &mut out,
        "images",
        results.iter().map(|r| r.phases.images_ms),
        6,
        true,
    );
    push_range_json(
        &mut out,
        "present",
        results.iter().map(|r| r.phases.present_ms),
        6,
        false,
    );
    let _ = writeln!(out, "    }},");
    let _ = writeln!(out, "    \"base_refreshes\": {{");
    push_range_json(
        &mut out,
        "fast",
        results.iter().map(|r| r.phases.refresh_fast),
        6,
        true,
    );
    push_range_json(
        &mut out,
        "half",
        results.iter().map(|r| r.phases.refresh_half),
        6,
        true,
    );
    push_range_json(
        &mut out,
        "full",
        results.iter().map(|r| r.phases.refresh_full),
        6,
        false,
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "  }}");
    let _ = writeln!(out, "}}");
    out
}

fn format_profile_record(
    results: &[TtfrResult],
    profiles: &[&ProfileRun],
    cache_mode: &str,
    book: &str,
    recorded_unix_ms: u128,
    git_commit: Option<&str>,
    working_tree_dirty: bool,
) -> String {
    const STANDARD_BOOK: &str = "/pg30155-images.epub";
    const REPO_BOOK: &str = "testdata/books/pg30155-images.epub";
    let Some(first_profile) = profiles.first() else {
        return "{}\n".to_string();
    };
    let standard_fixture = book == STANDARD_BOOK;
    let size = standard_fixture
        .then(|| std::fs::metadata(REPO_BOOK).ok().map(|meta| meta.len()))
        .flatten();
    let cache_ready = results.iter().all(|run| run.phases.cache_ready_at_start);
    let header = first_profile.header;
    let mut out = String::new();
    let _ = writeln!(out, "{{");
    let _ = writeln!(out, "  \"schema\": \"ferris-reader.ttfr-profile.v1\",");
    let _ = writeln!(out, "  \"recorded_unix_ms\": {recorded_unix_ms},");
    let _ = writeln!(out, "  \"source\": {{");
    let _ = writeln!(
        out,
        "    \"git_commit\": {},",
        git_commit.map_or_else(|| "null".to_string(), json_string)
    );
    let _ = writeln!(out, "    \"working_tree_dirty\": {working_tree_dirty}");
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"device\": {{");
    let _ = writeln!(out, "    \"model\": \"xteink-x3\",");
    let _ = writeln!(out, "    \"panel\": \"uc8253\"");
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"fixture\": {{");
    let _ = writeln!(out, "    \"device_path\": {},", json_string(book));
    let repository_path = if standard_fixture {
        json_string(REPO_BOOK)
    } else {
        "null".to_string()
    };
    let _ = writeln!(out, "    \"repository_path\": {repository_path},");
    let _ = writeln!(
        out,
        "    \"size_bytes\": {},",
        size.map_or_else(|| "null".to_string(), |size| size.to_string())
    );
    if standard_fixture {
        let _ = writeln!(out, "    \"resume\": {{");
        let _ = writeln!(
            out,
            "      \"encoded_position\": \"9223372127049092105.0\","
        );
        let _ = writeln!(out, "      \"page\": 180,");
        let _ = writeln!(out, "      \"page_count\": 397,");
        let _ = writeln!(out, "      \"spine_section\": 21,");
        let _ = writeln!(out, "      \"local_offset\": 3081");
        let _ = writeln!(out, "    }}");
    } else {
        let _ = writeln!(out, "    \"resume\": null");
    }
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"configuration\": {{");
    let _ = writeln!(out, "    \"cache\": {},", json_string(cache_mode));
    let _ = writeln!(out, "    \"cache_ready_at_start\": {cache_ready},");
    let _ = writeln!(out, "    \"base_refresh_policy\": \"fast-only\",");
    let _ = writeln!(out, "    \"slow_refreshes_allowed\": false");
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"profiler\": {{");
    let _ = writeln!(out, "    \"protocol_version\": {},", header.version);
    let _ = writeln!(out, "    \"collector\": \"fixed-aggregate-raii-spans\",");
    let _ = writeln!(out, "    \"clock\": \"embassy-monotonic-us\",");
    let _ = writeln!(out, "    \"aggregate_ram_bytes\": {},", header.ram_bytes);
    let _ = writeln!(out, "    \"event_buffer_bytes\": 0,");
    let _ = writeln!(out, "    \"stage_capacity\": {},", header.capacity);
    let _ = writeln!(out, "    \"max_depth\": {}", header.depth);
    let _ = writeln!(out, "  }},");
    let _ = writeln!(out, "  \"runs\": [");
    for (index, (result, profile)) in results.iter().zip(profiles.iter()).enumerate() {
        let comma = if index + 1 == results.len() { "" } else { "," };
        let _ = writeln!(out, "    {{");
        let _ = writeln!(out, "      \"run\": {},", index + 1);
        push_metric_json(&mut out, "readable", result.readable, true);
        push_metric_json(&mut out, "complete", result.complete, true);
        let _ = writeln!(out, "      \"phases_ms\": {{");
        let _ = writeln!(out, "        \"open\": {},", result.phases.open_ms);
        let _ = writeln!(out, "        \"target\": {},", result.phases.target_ms);
        let _ = writeln!(out, "        \"images\": {},", result.phases.images_ms);
        let _ = writeln!(out, "        \"present\": {}", result.phases.present_ms);
        let _ = writeln!(out, "      }},");
        let _ = writeln!(out, "      \"base_refreshes\": {{");
        let _ = writeln!(out, "        \"fast\": {},", result.phases.refresh_fast);
        let _ = writeln!(out, "        \"half\": {},", result.phases.refresh_half);
        let _ = writeln!(out, "        \"full\": {}", result.phases.refresh_full);
        let _ = writeln!(out, "      }},");
        let _ = writeln!(
            out,
            "      \"cache_ready_at_start\": {},",
            result.phases.cache_ready_at_start
        );
        let _ = writeln!(out, "      \"profile\": {{");
        let _ = writeln!(out, "        \"stages\": [");
        for (stage_index, stage) in profile.stages.iter().enumerate() {
            let stage_comma = if stage_index + 1 == profile.stages.len() {
                ""
            } else {
                ","
            };
            let _ = writeln!(
                out,
                "          {{ \"name\": {}, \"calls\": {}, \"inclusive_us\": {}, \"self_us\": {}, \"min_us\": {}, \"max_us\": {} }}{stage_comma}",
                json_string(&stage.name),
                stage.calls,
                stage.inclusive_us,
                stage.self_us,
                stage.min_us,
                stage.max_us,
            );
        }
        let _ = writeln!(out, "        ],");
        let _ = writeln!(out, "        \"overflow\": {{");
        let _ = writeln!(
            out,
            "          \"callsite\": {},",
            profile.end.callsite_overflow
        );
        let _ = writeln!(out, "          \"depth\": {},", profile.end.depth_overflow);
        let _ = writeln!(
            out,
            "          \"mismatched_exits\": {}",
            profile.end.mismatched_exits
        );
        let _ = writeln!(out, "        }}");
        let _ = writeln!(out, "      }}");
        let _ = writeln!(out, "    }}{comma}");
    }
    let _ = writeln!(out, "  ],");
    let _ = writeln!(out, "  \"summary\": {{");
    let _ = writeln!(out, "    \"stages\": [");
    let names = profile_stage_names(profiles);
    for (index, name) in names.iter().enumerate() {
        let comma = if index + 1 == names.len() { "" } else { "," };
        let calls = summary(
            profiles
                .iter()
                .map(|profile| profile_value(profile, name, |stage| stage.calls)),
        );
        let inclusive = summary(
            profiles
                .iter()
                .map(|profile| profile_value(profile, name, |stage| stage.inclusive_us)),
        );
        let self_time = summary(
            profiles
                .iter()
                .map(|profile| profile_value(profile, name, |stage| stage.self_us)),
        );
        let minimum = summary(
            profiles
                .iter()
                .map(|profile| profile_value(profile, name, |stage| stage.min_us)),
        );
        let maximum = summary(
            profiles
                .iter()
                .map(|profile| profile_value(profile, name, |stage| stage.max_us)),
        );
        let _ = writeln!(out, "      {{");
        let _ = writeln!(out, "        \"name\": {},", json_string(name));
        push_profile_range_json(&mut out, "calls", calls, true);
        push_profile_range_json(&mut out, "inclusive_us", inclusive, true);
        push_profile_range_json(&mut out, "self_us", self_time, true);
        push_profile_range_json(&mut out, "min_us", minimum, true);
        push_profile_range_json(&mut out, "max_us", maximum, false);
        let _ = writeln!(out, "      }}{comma}");
    }
    let _ = writeln!(out, "    ]");
    let _ = writeln!(out, "  }}");
    let _ = writeln!(out, "}}");
    out
}

fn push_profile_range_json(out: &mut String, name: &str, range: (u64, u64, u64), comma: bool) {
    let suffix = if comma { "," } else { "" };
    let _ = writeln!(
        out,
        "        \"{name}\": {{ \"median\": {}, \"min\": {}, \"max\": {} }}{suffix}",
        range.0, range.1, range.2
    );
}

fn push_metric_json(out: &mut String, name: &str, metric: TtfrMetric, comma: bool) {
    let suffix = if comma { "," } else { "" };
    let _ = writeln!(out, "      \"{name}\": {{");
    let _ = writeln!(out, "        \"elapsed_ms\": {},", metric.elapsed_ms);
    let _ = writeln!(out, "        \"sd_read_ms\": {},", metric.read_ms);
    let _ = writeln!(out, "        \"sd_read_bytes\": {},", metric.read_bytes);
    let _ = writeln!(out, "        \"sd_write_ms\": {},", metric.write_ms);
    let _ = writeln!(out, "        \"sd_write_bytes\": {},", metric.write_bytes);
    let _ = writeln!(out, "        \"sd_metadata_ms\": {}", metric.metadata_ms);
    let _ = writeln!(out, "      }}{suffix}");
}

fn push_metric_summary_json(
    out: &mut String,
    name: &str,
    metrics: impl Iterator<Item = TtfrMetric>,
    comma: bool,
) {
    let metrics: Vec<_> = metrics.collect();
    let suffix = if comma { "," } else { "" };
    let _ = writeln!(out, "    \"{name}\": {{");
    push_range_json(
        out,
        "elapsed_ms",
        metrics.iter().map(|m| m.elapsed_ms),
        6,
        true,
    );
    push_range_json(
        out,
        "sd_read_ms",
        metrics.iter().map(|m| m.read_ms),
        6,
        true,
    );
    push_range_json(
        out,
        "sd_read_bytes",
        metrics.iter().map(|m| m.read_bytes),
        6,
        true,
    );
    push_range_json(
        out,
        "sd_write_ms",
        metrics.iter().map(|m| m.write_ms),
        6,
        true,
    );
    push_range_json(
        out,
        "sd_write_bytes",
        metrics.iter().map(|m| m.write_bytes),
        6,
        true,
    );
    push_range_json(
        out,
        "sd_metadata_ms",
        metrics.iter().map(|m| m.metadata_ms),
        6,
        false,
    );
    let _ = writeln!(out, "    }}{suffix}");
}

fn push_range_json(
    out: &mut String,
    name: &str,
    values: impl Iterator<Item = u64>,
    indent: usize,
    comma: bool,
) {
    let (median, min, max) = summary(values);
    let suffix = if comma { "," } else { "" };
    let padding = " ".repeat(indent);
    let _ = writeln!(
        out,
        "{padding}\"{name}\": {{ \"median\": {median}, \"min\": {min}, \"max\": {max} }}{suffix}"
    );
}

fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn push_metric_report_row(
    out: &mut String,
    label: &str,
    metrics: impl Iterator<Item = TtfrMetric>,
) {
    let metrics: Vec<_> = metrics.collect();
    let field = |select: fn(&TtfrMetric) -> u64| summary(metrics.iter().map(select));
    let (ms_med, ms_min, ms_max) = field(|m| m.elapsed_ms);
    let (r_ms_med, r_ms_min, r_ms_max) = field(|m| m.read_ms);
    let (r_b_med, _, _) = field(|m| m.read_bytes);
    let (w_ms_med, w_ms_min, w_ms_max) = field(|m| m.write_ms);
    let (w_b_med, _, _) = field(|m| m.write_bytes);
    let (m_ms_med, m_ms_min, m_ms_max) = field(|m| m.metadata_ms);
    let _ = writeln!(
        out,
        "| {label} | {} | {} | {} ms ({}–{}) / {} B | {} ms ({}–{}) / {} B | {} ms ({}–{}) |",
        duration(ms_med),
        duration_range(ms_min, ms_max),
        r_ms_med,
        r_ms_min,
        r_ms_max,
        grouped(r_b_med),
        w_ms_med,
        w_ms_min,
        w_ms_max,
        grouped(w_b_med),
        m_ms_med,
        m_ms_min,
        m_ms_max,
    );
}

fn push_phase_report_row(out: &mut String, label: &str, values: impl Iterator<Item = u64>) {
    let (median, min, max) = summary(values);
    let _ = writeln!(
        out,
        "| {label} | {} | {} |",
        duration(median),
        duration_range(min, max)
    );
}

fn duration(ms: u64) -> String {
    format!("{}.{:03} s", ms / 1_000, ms % 1_000)
}

fn duration_range(min: u64, max: u64) -> String {
    format!("{}–{}", duration(min), duration(max))
}

fn grouped(value: u64) -> String {
    let plain = value.to_string();
    let mut out = String::with_capacity(plain.len() + plain.len() / 3);
    for (index, byte) in plain.bytes().enumerate() {
        if index > 0 && (plain.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(char::from(byte));
    }
    out
}

fn summary(values: impl Iterator<Item = u64>) -> (u64, u64, u64) {
    let mut values: Vec<_> = values.collect();
    values.sort_unstable();
    (
        values[values.len() / 2],
        *values.first().unwrap_or(&0),
        *values.last().unwrap_or(&0),
    )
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

/// Download `remote` from the device to the local file `local` via the
/// firmware's `get` framing: a `[GET] begin bytes=<n>` header, base64 `[GET]`
/// body lines, then `[GET] end`. The base64 is concatenated across lines
/// (padding-free except the final slice) and decoded with the same decoder the
/// `shot` path uses; the decoded length is checked against the header.
fn get_file(serial: &mut File, remote: &str, local: &str) {
    if let Err(e) = writeln!(serial, "get {remote}").and_then(|()| serial.flush()) {
        fail(&format!("write failed: {e}"));
    }
    // Data-driven, not a fixed budget: a multi-MB book streams for minutes, so
    // wait as long as bytes keep flowing (reset on each read) and only give up
    // after a stall. A hard cap bounds a truly hung device.
    let idle_limit = Duration::from_secs(20);
    let hard_cap = Instant::now() + Duration::from_secs(1200);
    let mut last_data = Instant::now();
    let mut pending = String::new();
    let mut buf = [0u8; 4096];
    let mut base64 = String::new();
    let mut expected: Option<usize> = None;
    loop {
        if Instant::now() > hard_cap {
            fail("get exceeded the 20-minute hard cap");
        }
        let n = match serial.read(&mut buf) {
            Ok(n) => n,
            Err(e) => fail(&format!("read failed: {e}")),
        };
        if n == 0 {
            if last_data.elapsed() > idle_limit {
                fail("get went quiet before [GET] end");
            }
            continue;
        }
        last_data = Instant::now();
        pending.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(nl) = pending.find('\n') {
            let line: String = pending.drain(..=nl).collect();
            let line = line.trim_end();
            if let Some(rest) = line.strip_prefix("[GET] begin") {
                expected = parse_bytes(rest);
                base64.clear();
            } else if line == "[GET] end" {
                let bytes =
                    base64_decode(&base64).unwrap_or_else(|| fail("get: base64 decode failed"));
                if let Some(exp) = expected {
                    if bytes.len() != exp {
                        fail(&format!(
                            "get: got {} bytes, header said {exp}",
                            bytes.len()
                        ));
                    }
                }
                if let Err(e) = std::fs::write(local, &bytes) {
                    fail(&format!("get: writing {local} failed: {e}"));
                }
                println!("wrote {local} ({} bytes)", bytes.len());
                return;
            } else if let Some(payload) = line.strip_prefix("[GET] ") {
                base64.push_str(payload);
            } else if line.contains("[DBG] error") {
                fail(&format!("device said: {line}"));
            }
        }
    }
}

/// Pull the `bytes=<n>` field out of a `[GET] begin` header's tail.
fn parse_bytes(rest: &str) -> Option<usize> {
    rest.split_whitespace()
        .find_map(|t| t.strip_prefix("bytes=").and_then(|v| v.parse().ok()))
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
    fn parse_bytes_reads_the_get_header_length() {
        assert_eq!(parse_bytes(" bytes=1234").unwrap(), 1234);
        assert_eq!(parse_bytes(" bytes=0").unwrap(), 0);
        assert!(parse_bytes(" stride=99").is_none());
    }

    #[test]
    fn parse_geometry_reads_native_dims() {
        let g = parse_geometry(" w=792 h=528 stride=99 bytes=52272").unwrap();
        assert_eq!((g.width, g.height), (792, 528));
        assert!(parse_geometry(" stride=99").is_none());
    }

    #[test]
    fn parses_ttfr_metric_with_sd_totals() {
        assert_eq!(
            parse_ttfr_metric(
                "[TTFR] complete ms=4321 images=1 missing=0 \
                 sd_r=123ms/4567B sd_w=89ms/1011B sd_m=234ms"
            ),
            Some(TtfrMetric {
                elapsed_ms: 4_321,
                read_ms: 123,
                read_bytes: 4_567,
                write_ms: 89,
                write_bytes: 1_011,
                metadata_ms: 234,
            })
        );
    }

    #[test]
    fn parses_ttfr_phase_totals() {
        assert_eq!(
            parse_ttfr_phases(
                "[TTFR] phases open=1306ms target=912ms images=1988ms present=1587ms \
                 refresh_fast=2 refresh_half=0 refresh_full=0 cache_ready=false"
            ),
            Some(TtfrPhases {
                open_ms: 1_306,
                target_ms: 912,
                images_ms: 1_988,
                present_ms: 1_587,
                refresh_fast: 2,
                refresh_half: 0,
                refresh_full: 0,
                cache_ready_at_start: false,
            })
        );
    }

    #[test]
    fn parses_fixed_profile_protocol() {
        assert_eq!(
            parse_profile_header("[PROF] begin version=1 ram_bytes=584 capacity=24 depth=8"),
            Some(ProfileHeader {
                version: 1,
                ram_bytes: 584,
                capacity: 24,
                depth: 8,
            })
        );
        assert_eq!(
            parse_profile_stage(
                "[PROF] stage name=pager.resume calls=2 inclusive_us=731201 self_us=91200 min_us=18 max_us=731183"
            ),
            Some(ProfileStage {
                name: "pager.resume".to_string(),
                calls: 2,
                inclusive_us: 731_201,
                self_us: 91_200,
                min_us: 18,
                max_us: 731_183,
            })
        );
        assert_eq!(
            parse_profile_end(
                "[PROF] end stages=19 callsite_overflow=0 depth_overflow=0 mismatched_exits=0"
            ),
            Some(ProfileEnd {
                stages: 19,
                callsite_overflow: 0,
                depth_overflow: 0,
                mismatched_exits: 0,
            })
        );
    }

    #[test]
    fn formatted_ttfr_report_is_copyable_markdown() {
        let readable = TtfrMetric {
            elapsed_ms: 2_172,
            read_ms: 393,
            read_bytes: 18_965,
            write_ms: 208,
            write_bytes: 678,
            metadata_ms: 234,
        };
        let complete = TtfrMetric {
            elapsed_ms: 4_159,
            read_ms: 787,
            read_bytes: 24_371,
            write_ms: 208,
            write_bytes: 678,
            metadata_ms: 278,
        };
        let result = TtfrResult {
            readable,
            complete,
            phases: TtfrPhases {
                open_ms: 1_256,
                target_ms: 912,
                images_ms: 1_987,
                present_ms: 1_587,
                refresh_fast: 2,
                refresh_half: 0,
                refresh_full: 0,
                cache_ready_at_start: false,
            },
        };
        let report = format_ttfr_report(&[result], "disabled");
        assert!(report.contains("# TTFR benchmark"));
        assert!(report.contains("| 1 | 2.172 s | 4.159 s |"));
        assert!(report.contains("393 ms (393–393) / 18,965 B"));
        assert!(report.contains("| Present (cumulative) | 1.587 s |"));
        assert!(report.contains("| 1 | 2 | 0 | 0 |"));

        let record = format_ttfr_record(
            &[result],
            "disabled",
            "/pg30155-images.epub",
            1_721_600_000_000,
            Some("0123456789abcdef"),
            true,
        );
        assert!(record.contains("\"schema\": \"ferris-reader.ttfr.v1\""));
        assert!(record.contains("\"device_path\": \"/pg30155-images.epub\""));
        assert!(record.contains("\"elapsed_ms\": 2172"));
        assert!(record.contains("\"median\": 4159, \"min\": 4159, \"max\": 4159"));
        assert!(record.contains("\"cache_ready_at_start\": false"));
        let parsed: serde_json::Value = serde_json::from_str(&record).unwrap();
        assert_eq!(parsed["summary"]["readable"]["elapsed_ms"]["median"], 2_172);

        let profile = ProfileRun {
            header: ProfileHeader {
                version: 1,
                ram_bytes: 584,
                capacity: 24,
                depth: 8,
            },
            stages: vec![ProfileStage {
                name: "pager.resume".to_string(),
                calls: 1,
                inclusive_us: 731_201,
                self_us: 91_200,
                min_us: 731_201,
                max_us: 731_201,
            }],
            end: ProfileEnd {
                stages: 1,
                callsite_overflow: 0,
                depth_overflow: 0,
                mismatched_exits: 0,
            },
        };
        let profile_record = format_profile_record(
            &[result],
            &[&profile],
            "disabled",
            "/pg30155-images.epub",
            1_721_600_000_000,
            Some("0123456789abcdef"),
            true,
        );
        let parsed: serde_json::Value = serde_json::from_str(&profile_record).unwrap();
        assert_eq!(parsed["schema"], "ferris-reader.ttfr-profile.v1");
        assert_eq!(parsed["profiler"]["event_buffer_bytes"], 0);
        assert_eq!(parsed["summary"]["stages"][0]["self_us"]["median"], 91_200);
        let report = format_profile_report(&[&profile]);
        assert!(report.contains("584 B aggregate table; 0 B event buffer"));
        assert!(report.contains("`pager.resume`"));
    }

    #[test]
    fn summary_reports_median_and_range() {
        assert_eq!(summary([9, 1, 5, 7, 3].into_iter()), (5, 1, 9));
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
