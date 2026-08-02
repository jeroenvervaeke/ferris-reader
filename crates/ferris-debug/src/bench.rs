use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use ferris_core::doc::Position;

use super::{await_dbg_line, fail, send_line};

const STANDARD_BOOK: &str = "/pg30155-images.epub";
const REPO_BOOK: &str = "testdata/books/pg30155-images.epub";
const STANDARD_POSITION: &str = "9223372127049092105.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TtfrPath {
    Direct,
    Production,
}

impl TtfrPath {
    fn name(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Production => "production",
        }
    }

    fn panel_policy(self) -> &'static str {
        match self {
            Self::Direct => "Fast-only base refreshes; Half/Full invalidates the run",
            Self::Production => {
                "normal UI refreshes; at least one ghost-clearing Half/Full is required"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TtfrSettings {
    font_size: &'static str,
    image_tones: &'static str,
    text_antialias: bool,
    rotation: &'static str,
}

const DIRECT_SETTINGS: TtfrSettings = TtfrSettings {
    font_size: "large",
    image_tones: "gray",
    text_antialias: false,
    rotation: "portrait",
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TtfrMetric {
    elapsed_ms: u64,
    images: u64,
    missing_images: u64,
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
struct TocBenchResult {
    load_ms: u64,
    open_ms: u64,
    warm_load_us: u64,
    warm_open_ms: u64,
    resume_ms: u64,
    present_ms: u64,
    warm_present_ms: u64,
    refresh_fast: u64,
    refresh_half: u64,
    refresh_full: u64,
    warm_refresh_fast: u64,
    warm_refresh_half: u64,
    warm_refresh_full: u64,
    decoding_at_open: bool,
    decode_resumed: bool,
    open_sd_read_ms: u64,
    open_sd_read_bytes: u64,
    open_sd_write_ms: u64,
    open_sd_write_bytes: u64,
    open_sd_metadata_ms: u64,
    warm_sd_read_ms: u64,
    warm_sd_read_bytes: u64,
    warm_sd_write_ms: u64,
    warm_sd_write_bytes: u64,
    warm_sd_metadata_ms: u64,
    resume_sd_read_ms: u64,
    resume_sd_read_bytes: u64,
    resume_sd_write_ms: u64,
    resume_sd_write_bytes: u64,
    resume_sd_metadata_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TtfrSource {
    git_commit: String,
    working_tree_dirty: bool,
    tree_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TtfrIdentity {
    device_path: String,
    position: Position,
    target_mode: TtfrTargetMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TtfrTargetMode {
    Canonical,
    FastFragment,
}

impl TtfrTargetMode {
    fn name(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::FastFragment => "fast-fragment",
        }
    }
}

struct TtfrFixture<'a> {
    device_path: &'a str,
    position: Position,
    size_bytes: u64,
    standard: bool,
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

#[allow(clippy::too_many_arguments)]
pub(super) fn run_ttfr(
    serial: &mut File,
    runs: usize,
    raw: bool,
    expected_cache: Option<&str>,
    direct: Option<(&str, &str)>,
    measurement: TtfrPath,
    record_path: Option<&str>,
    profile_record_path: Option<&str>,
) {
    let fixture = match direct {
        Some((book, position)) => {
            let position = position
                .parse::<Position>()
                .unwrap_or_else(|_| fail("--position must be block.within"));
            let size_bytes = device_file_size(serial, book);
            let standard = if book == STANDARD_BOOK
                && position == STANDARD_POSITION.parse().expect("standard position")
            {
                let repository_size = std::fs::metadata(REPO_BOOK)
                    .unwrap_or_else(|e| fail(&format!("cannot inspect {REPO_BOOK}: {e}")))
                    .len();
                if size_bytes != repository_size {
                    fail(&format!(
                        "device fixture is {size_bytes} B, repository fixture is {repository_size} B"
                    ));
                }
                true
            } else {
                false
            };
            Some(TtfrFixture {
                device_path: book,
                position,
                size_bytes,
                standard,
            })
        }
        None => None,
    };
    let mut results = Vec::with_capacity(runs);
    let mut profiles = Vec::with_capacity(runs);
    let mut cache_mode: Option<&'static str> = None;
    let mut source: Option<TtfrSource> = None;
    let mut settings: Option<TtfrSettings> = None;
    for run_index in 0..runs {
        let reopen_deadline = Instant::now() + Duration::from_secs(15);
        let (result, mode, run_source, reported_path, reported_settings, identity, profile) = loop {
            if measurement == TtfrPath::Direct {
                let fixture = fixture
                    .as_ref()
                    .unwrap_or_else(|| fail("direct TTFR needs --book and --position"));
                let cache =
                    expected_cache.unwrap_or_else(|| fail("direct TTFR needs --expect-cache"));
                send_line(
                    serial,
                    &format!(
                        "benchmark {cache} {} {}",
                        fixture.position, fixture.device_path
                    ),
                );
            } else {
                send_line(serial, "ttfr");
            }
            if let Some(result) = await_ttfr(serial, Duration::from_secs(600), raw) {
                break result;
            }
            if Instant::now() >= reopen_deadline {
                fail("benchmark reader cleanup exceeded 15 seconds");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if source.as_ref().is_some_and(|source| source != &run_source) {
            fail("firmware source changed during TTFR series");
        }
        source.get_or_insert(run_source);
        if reported_path.is_some_and(|path| path != measurement) {
            fail("device reported a different TTFR measurement path");
        }
        if measurement == TtfrPath::Production {
            let identity = identity
                .as_ref()
                .unwrap_or_else(|| fail("production TTFR response omitted the opened fixture"));
            if let Some(fixture) = &fixture {
                if !identity_matches_fixture(identity, fixture) {
                    fail(&format!(
                        "production TTFR opened {} at {}, expected {} at {}; select the requested Library book and bookmark before recording",
                        identity.device_path,
                        identity.position,
                        fixture.device_path,
                        fixture.position,
                    ));
                }
            }
            if !production_target_is_standard(identity) {
                fail("production TTFR needs a current-format bookmark; leave the Reader once to restamp progress before recording");
            }
        }
        let run_settings = match measurement {
            TtfrPath::Direct => reported_settings.unwrap_or(DIRECT_SETTINGS),
            TtfrPath::Production => reported_settings
                .unwrap_or_else(|| fail("production TTFR start omitted user settings")),
        };
        if settings.is_some_and(|settings| settings != run_settings) {
            fail("device settings changed during TTFR series");
        }
        settings.get_or_insert(run_settings);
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

        // Direct benchmarks close in firmware without persisting progress.
        // Production runs leave through the normal Back path.
        if measurement == TtfrPath::Production {
            send_line(serial, "back");
            if await_dbg_line(serial, "logical back", Duration::from_secs(15)).is_none() {
                fail("timed out returning to the Library after TTFR run");
            }
        }
        if expected_cache.is_some_and(|expected| expected != mode) {
            fail(&format!(
                "TTFR cache mode is {mode}, expected {}",
                expected_cache.unwrap_or("unknown")
            ));
        }
        if !refreshes_match_path(measurement, result.phases) {
            fail(match measurement {
                TtfrPath::Direct => "direct TTFR used a Half or Full base refresh",
                TtfrPath::Production => {
                    "production TTFR omitted the normal ghost-clearing base refresh"
                }
            });
        }
        if fixture.is_some() && mode == "enabled" && !result.phases.cache_ready_at_start {
            fail("cache-enabled TTFR run started from an incomplete cache; warm until status reports build=no");
        }
        if result.complete.missing_images != 0 {
            fail("TTFR-complete reported missing image pixels");
        }
        if fixture.as_ref().is_some_and(|fixture| fixture.standard)
            && !standard_fixture_images_valid(result)
        {
            fail("standard fixture did not report consistent visible-image completion");
        }
    }

    let cache_mode = cache_mode.unwrap_or("unknown");
    let settings = settings.unwrap_or(DIRECT_SETTINGS);
    if raw {
        println!(
            "[TTFR] summary runs={runs} cache={cache_mode} measurement={} target={}",
            measurement.name(),
            TtfrTargetMode::FastFragment.name(),
        );
        write_ttfr_summary("readable", results.iter().map(|r| r.readable));
        write_ttfr_summary("complete", results.iter().map(|r| r.complete));
        write_phase_summary(results.iter().map(|r| r.phases));
    } else {
        print!(
            "{}",
            format_ttfr_report(&results, cache_mode, measurement, settings)
        );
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
        let fixture = fixture
            .as_ref()
            .unwrap_or_else(|| fail("benchmark records require --book and --position"));
        write_record(
            path,
            &format_ttfr_record(
                &results,
                cache_mode,
                source.as_ref().expect("TTFR source"),
                fixture,
                measurement,
                settings,
                recorded_unix_ms(),
            ),
        );
        eprintln!("benchmark record: {path}");
    }
    if let Some(path) = profile_record_path {
        let profile_runs = profile_runs
            .as_deref()
            .unwrap_or_else(|| fail("device firmware was built without --features bench-profile"));
        write_record(
            path,
            &format_profile_record(
                &results,
                profile_runs,
                cache_mode,
                source.as_ref().expect("TTFR source"),
                fixture
                    .as_ref()
                    .unwrap_or_else(|| fail("profile records require --book and --position")),
                recorded_unix_ms(),
            ),
        );
        eprintln!("profile benchmark record: {path}");
    }
}

fn refreshes_match_path(path: TtfrPath, phases: TtfrPhases) -> bool {
    match path {
        TtfrPath::Direct => phases.refresh_half == 0 && phases.refresh_full == 0,
        TtfrPath::Production => phases.refresh_half > 0 || phases.refresh_full > 0,
    }
}

fn standard_fixture_images_valid(result: TtfrResult) -> bool {
    result.readable.images > 0
        && result.readable.missing_images <= result.readable.images
        && result.complete.images == result.readable.images
}

pub(super) fn run_tocbench(serial: &mut File, runs: usize, raw: bool, book: &str, position: &str) {
    let size = device_file_size(serial, book);
    let mut results = Vec::with_capacity(runs);
    for run in 1..=runs {
        send_line(serial, &format!("tocbench {position} {book}"));
        let result = await_tocbench(serial, Duration::from_secs(600), raw);
        if !result.decoding_at_open || !result.decode_resumed {
            fail("Contents benchmark did not pause and resume an active decoder");
        }
        if result.refresh_half != 0
            || result.refresh_full != 0
            || result.warm_refresh_half != 0
            || result.warm_refresh_full != 0
        {
            fail("Contents benchmark used a slow panel refresh");
        }
        if raw {
            println!(
                "[TOCBENCH] run={run} load={}ms open={}ms warm={}us/{}ms resume={}ms",
                result.load_ms,
                result.open_ms,
                result.warm_load_us,
                result.warm_open_ms,
                result.resume_ms
            );
        }
        results.push(result);
    }

    println!("# Contents benchmark");
    println!("runs={runs} book={book} bytes={size} position={position} cache=disabled");
    write_tocbench_phase("TOC load", results.iter().map(|result| result.load_ms));
    write_tocbench_phase(
        "Contents on glass",
        results.iter().map(|result| result.open_ms),
    );
    write_tocbench_micros(
        "Warm TOC work",
        results.iter().map(|result| result.warm_load_us),
    );
    write_tocbench_phase(
        "Warm Contents on glass",
        results.iter().map(|result| result.warm_open_ms),
    );
    write_tocbench_phase(
        "Decoder resume",
        results.iter().map(|result| result.resume_ms),
    );
    write_tocbench_phase("Panel time", results.iter().map(|result| result.present_ms));
    write_tocbench_phase(
        "Warm panel time",
        results.iter().map(|result| result.warm_present_ms),
    );
    write_tocbench_io(
        "Open SD read",
        results
            .iter()
            .map(|result| (result.open_sd_read_ms, result.open_sd_read_bytes)),
    );
    write_tocbench_io(
        "Warm SD read",
        results
            .iter()
            .map(|result| (result.warm_sd_read_ms, result.warm_sd_read_bytes)),
    );
    write_tocbench_io(
        "Resume SD read",
        results
            .iter()
            .map(|result| (result.resume_sd_read_ms, result.resume_sd_read_bytes)),
    );
}

fn await_tocbench(serial: &mut File, hard_limit: Duration, raw: bool) -> TocBenchResult {
    let deadline = Instant::now() + hard_limit;
    let mut pending = String::new();
    let mut buf = [0u8; 1024];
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
            if raw && line.starts_with("[TOCBENCH]") {
                println!("{line}");
            }
            if line.starts_with("[TOCBENCH] result ") {
                return parse_tocbench_result(line)
                    .unwrap_or_else(|| fail("garbled Contents benchmark response"));
            }
            if line.starts_with("[TOCBENCH] error:") {
                fail(line);
            }
        }
    }
    fail("Contents benchmark exceeded the 10-minute hard limit")
}

fn parse_tocbench_result(line: &str) -> Option<TocBenchResult> {
    Some(TocBenchResult {
        load_ms: value_count(line, "load_ms=")?,
        open_ms: value_count(line, "open_ms=")?,
        warm_load_us: value_count(line, "warm_load_us=")?,
        warm_open_ms: value_count(line, "warm_open_ms=")?,
        resume_ms: value_count(line, "resume_ms=")?,
        present_ms: value_count(line, "present_ms=")?,
        warm_present_ms: value_count(line, "warm_present_ms=")?,
        refresh_fast: value_count(line, "refresh_fast=")?,
        refresh_half: value_count(line, "refresh_half=")?,
        refresh_full: value_count(line, "refresh_full=")?,
        warm_refresh_fast: value_count(line, "warm_refresh_fast=")?,
        warm_refresh_half: value_count(line, "warm_refresh_half=")?,
        warm_refresh_full: value_count(line, "warm_refresh_full=")?,
        decoding_at_open: value_text(line, "decoding_at_open=")?.parse().ok()?,
        decode_resumed: value_text(line, "decode_resumed=")?.parse().ok()?,
        open_sd_read_ms: value_count(line, "open_sd_r_ms=")?,
        open_sd_read_bytes: value_count(line, "open_sd_r_bytes=")?,
        open_sd_write_ms: value_count(line, "open_sd_w_ms=")?,
        open_sd_write_bytes: value_count(line, "open_sd_w_bytes=")?,
        open_sd_metadata_ms: value_count(line, "open_sd_m_ms=")?,
        warm_sd_read_ms: value_count(line, "warm_sd_r_ms=")?,
        warm_sd_read_bytes: value_count(line, "warm_sd_r_bytes=")?,
        warm_sd_write_ms: value_count(line, "warm_sd_w_ms=")?,
        warm_sd_write_bytes: value_count(line, "warm_sd_w_bytes=")?,
        warm_sd_metadata_ms: value_count(line, "warm_sd_m_ms=")?,
        resume_sd_read_ms: value_count(line, "resume_sd_r_ms=")?,
        resume_sd_read_bytes: value_count(line, "resume_sd_r_bytes=")?,
        resume_sd_write_ms: value_count(line, "resume_sd_w_ms=")?,
        resume_sd_write_bytes: value_count(line, "resume_sd_w_bytes=")?,
        resume_sd_metadata_ms: value_count(line, "resume_sd_m_ms=")?,
    })
}

fn write_tocbench_phase(label: &str, values: impl Iterator<Item = u64>) {
    let (median, min, max) = summary(values);
    println!("{label}: median={}ms range={min}..{max}ms", median);
}

fn write_tocbench_micros(label: &str, values: impl Iterator<Item = u64>) {
    let (median, min, max) = summary(values);
    println!("{label}: median={median}us range={min}..{max}us");
}

fn write_tocbench_io(label: &str, values: impl Iterator<Item = (u64, u64)>) {
    let values: Vec<_> = values.collect();
    let (ms, ms_min, ms_max) = summary(values.iter().map(|value| value.0));
    let (bytes, bytes_min, bytes_max) = summary(values.iter().map(|value| value.1));
    println!(
        "{label}: median={ms}ms/{bytes}B range={ms_min}..{ms_max}ms/{bytes_min}..{bytes_max}B"
    );
}

type TtfrReply = (
    TtfrResult,
    &'static str,
    TtfrSource,
    Option<TtfrPath>,
    Option<TtfrSettings>,
    Option<TtfrIdentity>,
    Option<ProfileRun>,
);

fn await_ttfr(serial: &mut File, hard_limit: Duration, raw: bool) -> Option<TtfrReply> {
    let deadline = Instant::now() + hard_limit;
    let mut pending = String::new();
    let mut buf = [0u8; 1024];
    let mut readable = None;
    let mut phases = None;
    let mut cache_mode = None;
    let mut source = None;
    let mut measurement = None;
    let mut settings = None;
    let mut identity = None;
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
                source = parse_ttfr_source(line);
                measurement = parse_ttfr_path(line);
                settings = parse_ttfr_settings(line);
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
            } else if line.starts_with("[TTFR] fixture ") {
                identity = Some(
                    parse_ttfr_identity(line)
                        .unwrap_or_else(|| fail("garbled TTFR fixture response")),
                );
            } else if line.starts_with("[TTFR] complete ") {
                let complete = parse_ttfr_metric(line)
                    .unwrap_or_else(|| fail("garbled TTFR-complete response"));
                let readable =
                    readable.unwrap_or_else(|| fail("TTFR-complete arrived before TTFR-readable"));
                let phases = phases.unwrap_or_else(|| fail("TTFR response omitted phase totals"));
                let mode = cache_mode.unwrap_or_else(|| fail("TTFR response omitted cache mode"));
                let source =
                    source.unwrap_or_else(|| fail("TTFR response omitted firmware source"));
                return Some((
                    TtfrResult {
                        readable,
                        complete,
                        phases,
                    },
                    mode,
                    source,
                    measurement,
                    settings,
                    identity,
                    profile,
                ));
            } else if retryable_ttfr_error(line) {
                return None;
            } else if line.starts_with("[TTFR] error:") {
                fail(line);
            }
        }
    }
    fail("TTFR run exceeded the 10-minute hard limit")
}

fn parse_ttfr_identity(line: &str) -> Option<TtfrIdentity> {
    let fields = line.strip_prefix("[TTFR] fixture position=")?;
    let (position, fields) = fields.split_once(" target=")?;
    let (target_mode, device_path) = fields.split_once(" book=")?;
    let position = position.parse().ok()?;
    let target_mode = match target_mode {
        "canonical" => TtfrTargetMode::Canonical,
        "fast-fragment" => TtfrTargetMode::FastFragment,
        _ => return None,
    };
    (!device_path.is_empty()).then(|| TtfrIdentity {
        device_path: device_path.to_string(),
        position,
        target_mode,
    })
}

fn identity_matches_fixture(identity: &TtfrIdentity, fixture: &TtfrFixture<'_>) -> bool {
    identity.device_path == fixture.device_path && identity.position == fixture.position
}

fn production_target_is_standard(identity: &TtfrIdentity) -> bool {
    identity.target_mode == TtfrTargetMode::FastFragment
}

fn retryable_ttfr_error(line: &str) -> bool {
    matches!(
        line,
        "[TTFR] error: benchmark open failed" | "[TTFR] error: reader cleanup pending"
    )
}

fn parse_ttfr_path(line: &str) -> Option<TtfrPath> {
    match value_text(line, "measurement=")? {
        "direct" => Some(TtfrPath::Direct),
        "production" => Some(TtfrPath::Production),
        _ => None,
    }
}

fn parse_ttfr_settings(line: &str) -> Option<TtfrSettings> {
    let font_size = match value_text(line, "font_size=")? {
        "0" => "small",
        "1" => "medium",
        "2" => "large",
        "3" => "extra-large",
        _ => return None,
    };
    let image_tones = match value_text(line, "image_tones=")? {
        "0" => "gray",
        "1" => "bw-small",
        "2" => "bw-all",
        _ => return None,
    };
    let rotation = match value_text(line, "rotation=")? {
        "Portrait" => "portrait",
        "PortraitInverted" => "portrait-inverted",
        "LandscapeCcw" => "landscape-ccw",
        "LandscapeCw" => "landscape-cw",
        _ => return None,
    };
    Some(TtfrSettings {
        font_size,
        image_tones,
        text_antialias: value_text(line, "text_antialias=")?.parse().ok()?,
        rotation,
    })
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
        cache_ready_at_start: value_text(line, "cache_ready=")?.parse().ok()?,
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
        images: value("images=")?,
        missing_images: value("missing=")?,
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

fn parse_ttfr_source(line: &str) -> Option<TtfrSource> {
    let git_commit = value_text(line, "commit=")?;
    let tree_fingerprint = value_text(line, "fingerprint=")?;
    if !lower_hex(git_commit, 40) || !lower_hex(tree_fingerprint, 16) {
        return None;
    }
    Some(TtfrSource {
        git_commit: git_commit.to_string(),
        working_tree_dirty: value_text(line, "dirty=")?.parse().ok()?,
        tree_fingerprint: tree_fingerprint.to_string(),
    })
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn device_file_size(serial: &mut File, book: &str) -> u64 {
    send_line(serial, &format!("stat {book}"));
    let line = await_dbg_line(serial, "[STAT]", Duration::from_secs(15))
        .unwrap_or_else(|| fail("timed out verifying benchmark fixture"));
    value_count(&line, "size=").unwrap_or_else(|| {
        fail(&format!(
            "benchmark fixture is missing or unreadable: {line}"
        ))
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

fn format_ttfr_report(
    results: &[TtfrResult],
    cache_mode: &str,
    measurement: TtfrPath,
    settings: TtfrSettings,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# TTFR benchmark\n");
    let _ = writeln!(out, "- Runs: {}", results.len());
    let _ = writeln!(out, "- Measurement path: {}", measurement.name());
    let _ = writeln!(
        out,
        "- Restore target: {} (current-format bookmark)",
        TtfrTargetMode::FastFragment.name()
    );
    let _ = writeln!(out, "- Cache: {cache_mode}");
    let cache_state =
        if cache_mode == "enabled" && results.iter().all(|r| r.phases.cache_ready_at_start) {
            "complete"
        } else if cache_mode == "disabled" {
            "forced rebuild"
        } else {
            "incomplete"
        };
    let _ = writeln!(out, "- Cache state at start: {cache_state}");
    let _ = writeln!(
        out,
        "- Settings: font={}, images={}, text_antialias={}, rotation={} ({})",
        settings.font_size,
        settings.image_tones,
        settings.text_antialias,
        settings.rotation,
        if measurement == TtfrPath::Direct {
            "fixed benchmark settings"
        } else {
            "device user settings"
        }
    );
    let _ = writeln!(out, "- Panel policy: {}\n", measurement.panel_policy());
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

fn write_record(path: &str, record: &str) {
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

fn recorded_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn format_ttfr_record(
    results: &[TtfrResult],
    cache_mode: &str,
    source: &TtfrSource,
    fixture: &TtfrFixture<'_>,
    measurement: TtfrPath,
    settings: TtfrSettings,
    recorded_unix_ms: u64,
) -> String {
    pretty(json!({
        "schema": "ferris-reader.ttfr.v1",
        "recorded_unix_ms": recorded_unix_ms,
        "source": source_value(source),
        "device": { "model": "xteink-x3", "panel": "uc8253" },
        "fixture": fixture_value(fixture, standard_page_geometry(settings)),
        "configuration": configuration_value(results, cache_mode, measurement, settings),
        "runs": results
            .iter()
            .enumerate()
            .map(|(index, result)| run_value(index, result))
            .collect::<Vec<_>>(),
        "summary": ttfr_summary_value(results),
    }))
}

fn format_profile_record(
    results: &[TtfrResult],
    profiles: &[&ProfileRun],
    cache_mode: &str,
    source: &TtfrSource,
    fixture: &TtfrFixture<'_>,
    recorded_unix_ms: u64,
) -> String {
    let header = profiles
        .first()
        .unwrap_or_else(|| fail("profile benchmark has no runs"))
        .header;
    let runs = results
        .iter()
        .zip(profiles)
        .enumerate()
        .map(|(index, (result, profile))| {
            let mut run = run_value(index, result);
            run.as_object_mut().expect("run object").insert(
                "profile".to_string(),
                json!({
                    "stages": profile.stages.iter().map(stage_value).collect::<Vec<_>>(),
                    "overflow": {
                        "callsite": profile.end.callsite_overflow,
                        "depth": profile.end.depth_overflow,
                        "mismatched_exits": profile.end.mismatched_exits,
                    },
                }),
            );
            run
        })
        .collect::<Vec<_>>();
    pretty(json!({
        "schema": "ferris-reader.ttfr-profile.v1",
        "recorded_unix_ms": recorded_unix_ms,
        "source": source_value(source),
        "device": { "model": "xteink-x3", "panel": "uc8253" },
        "fixture": fixture_value(fixture, standard_page_geometry(DIRECT_SETTINGS)),
        "configuration": profile_configuration_value(results, cache_mode),
        "profiler": {
            "protocol_version": header.version,
            "collector": "fixed-aggregate-raii-spans",
            "clock": "embassy-monotonic-us",
            "aggregate_ram_bytes": header.ram_bytes,
            "event_buffer_bytes": 0,
            "stage_capacity": header.capacity,
            "max_depth": header.depth,
        },
        "runs": runs,
        "summary": { "stages": profile_summary_value(profiles) },
    }))
}

fn pretty(value: Value) -> String {
    serde_json::to_string_pretty(&value).expect("record is serializable") + "\n"
}

fn source_value(source: &TtfrSource) -> Value {
    json!({
        "git_commit": source.git_commit,
        "working_tree_dirty": source.working_tree_dirty,
        "tree_fingerprint": source.tree_fingerprint,
    })
}

fn standard_page_geometry(settings: TtfrSettings) -> bool {
    settings.font_size == DIRECT_SETTINGS.font_size && settings.rotation == DIRECT_SETTINGS.rotation
}

fn fixture_value(fixture: &TtfrFixture<'_>, standard_geometry: bool) -> Value {
    let (page, page_count) = if fixture.standard && standard_geometry {
        (Some(180), Some(397))
    } else {
        (None, None)
    };
    let (spine_section, local_offset) = if fixture.standard {
        (Some(21), Some(3081))
    } else {
        (None, None)
    };
    json!({
        "device_path": fixture.device_path,
        "repository_path": fixture.standard.then_some(REPO_BOOK),
        "size_bytes": fixture.size_bytes,
        "resume": {
            "encoded_position": fixture.position.to_string(),
            "page": page,
            "page_count": page_count,
            "spine_section": spine_section,
            "local_offset": local_offset,
        },
    })
}

fn configuration_value(
    results: &[TtfrResult],
    cache_mode: &str,
    measurement: TtfrPath,
    settings: TtfrSettings,
) -> Value {
    json!({
        "cache": cache_mode,
        "cache_ready_at_start": results.iter().all(|run| run.phases.cache_ready_at_start),
        "measurement_path": measurement.name(),
        "settings_source": if measurement == TtfrPath::Direct { "fixed-benchmark" } else { "device-user-settings" },
        "restore_target_mode": TtfrTargetMode::FastFragment.name(),
        "font_size": settings.font_size,
        "image_tones": settings.image_tones,
        "text_antialias": settings.text_antialias,
        "rotation": settings.rotation,
        "base_refresh_policy": if measurement == TtfrPath::Direct { "fast-only" } else { "normal-ui" },
        "slow_refreshes_allowed": measurement == TtfrPath::Production,
    })
}

fn profile_configuration_value(results: &[TtfrResult], cache_mode: &str) -> Value {
    json!({
        "cache": cache_mode,
        "cache_ready_at_start": results.iter().all(|run| run.phases.cache_ready_at_start),
        "font_size": "large",
        "image_tones": "gray",
        "rotation": "portrait",
        "base_refresh_policy": "fast-only",
        "slow_refreshes_allowed": false,
    })
}

fn run_value(index: usize, result: &TtfrResult) -> Value {
    json!({
        "run": index + 1,
        "readable": metric_value(result.readable),
        "complete": metric_value(result.complete),
        "phases_ms": {
            "open": result.phases.open_ms,
            "target": result.phases.target_ms,
            "images": result.phases.images_ms,
            "present": result.phases.present_ms,
        },
        "base_refreshes": {
            "fast": result.phases.refresh_fast,
            "half": result.phases.refresh_half,
            "full": result.phases.refresh_full,
        },
        "cache_ready_at_start": result.phases.cache_ready_at_start,
    })
}

fn metric_value(metric: TtfrMetric) -> Value {
    json!({
        "elapsed_ms": metric.elapsed_ms,
        "images": metric.images,
        "missing_images": metric.missing_images,
        "sd_read_ms": metric.read_ms,
        "sd_read_bytes": metric.read_bytes,
        "sd_write_ms": metric.write_ms,
        "sd_write_bytes": metric.write_bytes,
        "sd_metadata_ms": metric.metadata_ms,
    })
}

fn ttfr_summary_value(results: &[TtfrResult]) -> Value {
    json!({
        "readable": metric_summary_value(results.iter().map(|result| result.readable)),
        "complete": metric_summary_value(results.iter().map(|result| result.complete)),
        "phases_ms": {
            "open": range_value(results.iter().map(|result| result.phases.open_ms)),
            "target": range_value(results.iter().map(|result| result.phases.target_ms)),
            "images": range_value(results.iter().map(|result| result.phases.images_ms)),
            "present": range_value(results.iter().map(|result| result.phases.present_ms)),
        },
        "base_refreshes": {
            "fast": range_value(results.iter().map(|result| result.phases.refresh_fast)),
            "half": range_value(results.iter().map(|result| result.phases.refresh_half)),
            "full": range_value(results.iter().map(|result| result.phases.refresh_full)),
        },
    })
}

fn metric_summary_value(metrics: impl Iterator<Item = TtfrMetric>) -> Value {
    let metrics = metrics.collect::<Vec<_>>();
    json!({
        "elapsed_ms": range_value(metrics.iter().map(|metric| metric.elapsed_ms)),
        "images": range_value(metrics.iter().map(|metric| metric.images)),
        "missing_images": range_value(metrics.iter().map(|metric| metric.missing_images)),
        "sd_read_ms": range_value(metrics.iter().map(|metric| metric.read_ms)),
        "sd_read_bytes": range_value(metrics.iter().map(|metric| metric.read_bytes)),
        "sd_write_ms": range_value(metrics.iter().map(|metric| metric.write_ms)),
        "sd_write_bytes": range_value(metrics.iter().map(|metric| metric.write_bytes)),
        "sd_metadata_ms": range_value(metrics.iter().map(|metric| metric.metadata_ms)),
    })
}

fn range_value(values: impl Iterator<Item = u64>) -> Value {
    let (median, min, max) = summary(values);
    json!({ "median": median, "min": min, "max": max })
}

fn stage_value(stage: &ProfileStage) -> Value {
    json!({
        "name": stage.name,
        "calls": stage.calls,
        "inclusive_us": stage.inclusive_us,
        "self_us": stage.self_us,
        "min_us": stage.min_us,
        "max_us": stage.max_us,
    })
}

fn profile_summary_value(profiles: &[&ProfileRun]) -> Vec<Value> {
    profile_stage_names(profiles)
        .iter()
        .map(|name| {
            let values = |select: fn(&ProfileStage) -> u64| {
                range_value(
                    profiles
                        .iter()
                        .map(|profile| profile_value(profile, name, select)),
                )
            };
            json!({
                "name": name,
                "calls": values(|stage| stage.calls),
                "inclusive_us": values(|stage| stage.inclusive_us),
                "self_us": values(|stage| stage.self_us),
                "min_us": values(|stage| stage.min_us),
                "max_us": values(|stage| stage.max_us),
            })
        })
        .collect()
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
    let Some(&min) = values.first() else {
        return (0, 0, 0);
    };
    let max = *values.last().unwrap_or(&min);
    let middle = values.len() / 2;
    let median = if values.len().is_multiple_of(2) {
        let low = values[middle - 1];
        low + (values[middle] - low) / 2
    } else {
        values[middle]
    };
    (median, min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ttfr_metric_with_sd_totals() {
        assert_eq!(
            parse_ttfr_metric(
                "[TTFR] complete ms=4321 images=1 missing=0 \
                 sd_r=123ms/4567B sd_w=89ms/1011B sd_m=234ms"
            ),
            Some(TtfrMetric {
                elapsed_ms: 4_321,
                images: 1,
                missing_images: 0,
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
    fn parses_contents_benchmark_result() {
        let result = parse_tocbench_result(
            "[TOCBENCH] result load_ms=2459 open_ms=2991 warm_load_us=873 \
             warm_open_ms=708 resume_ms=1298 present_ms=415 warm_present_ms=706 \
             refresh_fast=1 refresh_half=0 refresh_full=0 warm_refresh_fast=1 \
             warm_refresh_half=0 warm_refresh_full=0 decoding_at_open=true \
             decode_resumed=true open_sd_r_ms=731 open_sd_r_bytes=239052 \
             open_sd_w_ms=0 open_sd_w_bytes=0 open_sd_m_ms=44 warm_sd_r_ms=0 \
             warm_sd_r_bytes=0 warm_sd_w_ms=0 warm_sd_w_bytes=0 warm_sd_m_ms=0 \
             resume_sd_r_ms=468 resume_sd_r_bytes=57722 resume_sd_w_ms=0 \
             resume_sd_w_bytes=0 resume_sd_m_ms=12",
        )
        .unwrap();
        assert_eq!(result.load_ms, 2_459);
        assert_eq!(result.open_ms, 2_991);
        assert_eq!(result.warm_load_us, 873);
        assert_eq!(result.warm_open_ms, 708);
        assert_eq!(result.resume_ms, 1_298);
        assert_eq!(result.open_sd_read_bytes, 239_052);
        assert!(result.decoding_at_open && result.decode_resumed);
    }

    #[test]
    fn parses_firmware_source_from_ttfr_start() {
        assert_eq!(
            parse_ttfr_source(
                "[TTFR] start cache=disabled commit=0123456789abcdef0123456789abcdef01234567 dirty=true fingerprint=0123456789abcdef"
            ),
            Some(TtfrSource {
                git_commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
                working_tree_dirty: true,
                tree_fingerprint: "0123456789abcdef".to_string(),
            })
        );
    }

    #[test]
    fn parses_production_path_and_user_settings_from_ttfr_start() {
        let line = "[TTFR] start cache=enabled measurement=production refresh=normal-ui \
                    font_size=3 image_tones=1 text_antialias=true rotation=LandscapeCw \
                    commit=0123456789abcdef0123456789abcdef01234567 dirty=false \
                    fingerprint=0123456789abcdef";
        assert_eq!(parse_ttfr_path(line), Some(TtfrPath::Production));
        assert_eq!(
            parse_ttfr_settings(line),
            Some(TtfrSettings {
                font_size: "extra-large",
                image_tones: "bw-small",
                text_antialias: true,
                rotation: "landscape-cw",
            })
        );
    }

    #[test]
    fn production_fixture_identity_is_parsed_and_checked() {
        let identity = parse_ttfr_identity(
            "[TTFR] fixture position=9223372127049092105.0 target=fast-fragment book=/Author, Name/A Book.epub",
        )
        .unwrap();
        let fixture = TtfrFixture {
            device_path: "/Author, Name/A Book.epub",
            position: STANDARD_POSITION.parse().unwrap(),
            size_bytes: 123,
            standard: false,
        };

        assert!(identity_matches_fixture(&identity, &fixture));
        assert!(production_target_is_standard(&identity));
        assert!(!identity_matches_fixture(
            &TtfrIdentity {
                device_path: "/another.epub".to_string(),
                position: identity.position,
                target_mode: identity.target_mode,
            },
            &fixture,
        ));
        assert!(!production_target_is_standard(
            &parse_ttfr_identity(
                "[TTFR] fixture position=9223372127049092105.0 target=canonical book=/Author, Name/A Book.epub"
            )
            .unwrap()
        ));
        assert!(retryable_ttfr_error("[TTFR] error: reader cleanup pending"));
        assert!(retryable_ttfr_error("[TTFR] error: benchmark open failed"));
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
            images: 1,
            missing_images: 1,
            read_ms: 393,
            read_bytes: 18_965,
            write_ms: 208,
            write_bytes: 678,
            metadata_ms: 234,
        };
        let complete = TtfrMetric {
            elapsed_ms: 4_159,
            images: 1,
            missing_images: 0,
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
        let report = format_ttfr_report(&[result], "disabled", TtfrPath::Direct, DIRECT_SETTINGS);
        assert!(report.contains("# TTFR benchmark"));
        assert!(report.contains("| 1 | 2.172 s | 4.159 s |"));
        assert!(report.contains("393 ms (393–393) / 18,965 B"));
        assert!(report.contains("| Present (cumulative) | 1.587 s |"));
        assert!(report.contains("| 1 | 2 | 0 | 0 |"));

        let source = TtfrSource {
            git_commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            working_tree_dirty: true,
            tree_fingerprint: "0123456789abcdef".to_string(),
        };
        let fixture = TtfrFixture {
            device_path: STANDARD_BOOK,
            position: STANDARD_POSITION.parse().unwrap(),
            size_bytes: 123,
            standard: true,
        };
        let record = format_ttfr_record(
            &[result],
            "disabled",
            &source,
            &fixture,
            TtfrPath::Direct,
            DIRECT_SETTINGS,
            1_721_600_000_000,
        );
        assert!(record.contains("\"schema\": \"ferris-reader.ttfr.v1\""));
        assert!(record.contains("\"device_path\": \"/pg30155-images.epub\""));
        assert!(record.contains("\"elapsed_ms\": 2172"));
        assert!(record.contains("\"cache_ready_at_start\": false"));
        let parsed: serde_json::Value = serde_json::from_str(&record).unwrap();
        assert_eq!(parsed["summary"]["readable"]["elapsed_ms"]["median"], 2_172);
        assert_eq!(parsed["configuration"]["measurement_path"], "direct");
        assert_eq!(
            parsed["configuration"]["restore_target_mode"],
            "fast-fragment"
        );
        assert_eq!(parsed["fixture"]["resume"]["page"], 180);
        assert_eq!(parsed["fixture"]["resume"]["page_count"], 397);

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
            &source,
            &fixture,
            1_721_600_000_000,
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
    fn production_records_require_and_report_a_ghost_clearing_refresh() {
        let mut result = sample_result();
        result.phases.refresh_full = 1;
        assert!(refreshes_match_path(TtfrPath::Production, result.phases));
        result.phases.refresh_full = 0;
        assert!(!refreshes_match_path(TtfrPath::Production, result.phases));
        result.phases.refresh_half = 1;
        assert!(refreshes_match_path(TtfrPath::Production, result.phases));
        assert!(!refreshes_match_path(TtfrPath::Direct, result.phases));

        result.phases.refresh_half = 0;
        result.phases.refresh_full = 1;
        let settings = TtfrSettings {
            font_size: "extra-large",
            image_tones: "bw-all",
            text_antialias: true,
            rotation: "portrait-inverted",
        };
        let report = format_ttfr_report(&[result], "enabled", TtfrPath::Production, settings);
        assert!(report.contains("Measurement path: production"));
        assert!(report.contains("Restore target: fast-fragment"));
        assert!(report.contains("normal UI refreshes"));
        let source = TtfrSource {
            git_commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            working_tree_dirty: false,
            tree_fingerprint: "0123456789abcdef".to_string(),
        };
        let fixture = TtfrFixture {
            device_path: STANDARD_BOOK,
            position: STANDARD_POSITION.parse().unwrap(),
            size_bytes: 123,
            standard: true,
        };
        let record = format_ttfr_record(
            &[result; 5],
            "enabled",
            &source,
            &fixture,
            TtfrPath::Production,
            settings,
            1_721_600_000_000,
        );
        let parsed: Value = serde_json::from_str(&record).unwrap();
        assert_eq!(parsed["configuration"]["measurement_path"], "production");
        assert_eq!(
            parsed["configuration"]["restore_target_mode"],
            "fast-fragment"
        );
        assert_eq!(parsed["configuration"]["base_refresh_policy"], "normal-ui");
        assert_eq!(parsed["configuration"]["font_size"], "extra-large");
        assert_eq!(parsed["runs"][0]["base_refreshes"]["full"], 1);
        assert!(parsed["fixture"]["resume"]["page"].is_null());
        assert!(parsed["fixture"]["resume"]["page_count"].is_null());
        assert_eq!(parsed["fixture"]["resume"]["spine_section"], 21);
        assert_eq!(parsed["fixture"]["resume"]["local_offset"], 3_081);
    }

    fn sample_result() -> TtfrResult {
        let metric = TtfrMetric {
            elapsed_ms: 1,
            images: 1,
            missing_images: 0,
            read_ms: 1,
            read_bytes: 1,
            write_ms: 0,
            write_bytes: 0,
            metadata_ms: 0,
        };
        TtfrResult {
            readable: metric,
            complete: metric,
            phases: TtfrPhases {
                open_ms: 1,
                target_ms: 0,
                images_ms: 0,
                present_ms: 1,
                refresh_fast: 0,
                refresh_half: 0,
                refresh_full: 0,
                cache_ready_at_start: true,
            },
        }
    }

    #[test]
    fn standard_fixture_accepts_an_image_ready_at_readable() {
        let ready = sample_result();
        assert!(standard_fixture_images_valid(ready));

        let mut pending = ready;
        pending.readable.missing_images = 1;
        assert!(standard_fixture_images_valid(pending));

        let mut absent = ready;
        absent.readable.images = 0;
        assert!(!standard_fixture_images_valid(absent));

        let mut inconsistent = ready;
        inconsistent.complete.images = 2;
        assert!(!standard_fixture_images_valid(inconsistent));
    }

    #[test]
    fn summary_reports_median_and_range() {
        assert_eq!(summary([9, 1, 5, 7, 3].into_iter()), (5, 1, 9));
        assert_eq!(summary([1, 3, 5, 9].into_iter()), (4, 1, 9));
        assert_eq!(summary([].into_iter()), (0, 0, 0));
    }
}
