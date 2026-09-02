//! Serial debug protocol: the transport-agnostic half of the on-device debug
//! channel. Parses a command line into a [`DebugCommand`] and serializes the
//! dumpable views of the device — the lowered scene, the pre-layout widget tree,
//! and the framebuffer — as prefixed text lines.
//!
//! Everything here is pure and host-tested; the firmware shell owns the actual
//! serial I/O (see firmware `runner.rs`), so it hands each writer a
//! [`core::fmt::Write`] sink and streams straight to the wire without
//! buffering a whole 52KB frame in RAM.
//!
//! Line framing: every response line carries a `[SCENE]` / `[TREE]` / `[SHOT]` /
//! `[DBG]` prefix. The channel is muxed with `esp-println` log lines on the same
//! USB-Serial-JTAG FIFO, so a host tool demuxes a dump by keeping only the
//! lines with the matching prefix — a stray log line interleaved mid-dump
//! can't corrupt it.

use core::fmt::{self, Write};

use ferris_hal::{Button, Clock, InputEvent};

use crate::doc::Position;
use crate::framebuffer::Rotation;
use crate::layout::Widget;
use crate::render::Element;

/// One command parsed from the serial line. The vocabulary mirrors the
/// interactive emulator's button names (`back/confirm/left/right/up/down/
/// power`) so one host tool speaks to both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugCommand {
    /// Inject an input event, exactly as the ADC-ladder task would
    /// (`press`/`long <button>`). Delivered as a *physical* press, so the
    /// app's front-button remap applies just like real input.
    Inject(InputEvent),
    /// Dispatch logical Back without applying the user's physical-button map.
    /// Benchmark cleanup uses this so it always follows the Reader's normal
    /// persistence and teardown path.
    Back,
    /// Dump the current on-screen scene as structured text (the lowered,
    /// positioned draw primitives).
    Scene,
    /// Dump the active screen's widget tree *before* layout (nesting, spacing,
    /// per-node measured height) — for debugging layout structure, not just the
    /// final positions [`Scene`](Self::Scene) shows.
    Tree,
    /// Dump the current framebuffer as base64.
    Shot,
    /// Enable/disable per-render trace lines.
    Trace(bool),
    /// Set the logical screen rotation — the serial stand-in for turning the
    /// device (`rotate portrait|inverted|cw|ccw`). A future IMU auto-rotate
    /// would drive the same [`App::set_rotation`](crate::App::set_rotation).
    Rotate(Rotation),
    /// Inject a wall-clock reading (`time HH:MM`), exactly as the DS3231 sensor
    /// poll would deliver `Event::Clock` — the stand-in for the real RTC, so the
    /// clock indicator and its minute-rollover repaint can be driven without
    /// waiting on (or being able to set) the on-board chip.
    Clock(Clock),
    /// Open the grayscale test card
    /// ([`App::open_gray_card`](crate::App::open_gray_card)) — four labelled
    /// tone bands exercising the 4-level grayscale pipeline on glass. `press
    /// back` leaves it.
    Gray,
    /// Dump the active screen's internal state as one line
    /// ([`App::debug_status`](crate::App::debug_status)) — for the reader:
    /// decode progress, retry backoff, pending restore, image cache, autosave
    /// counters, and the last decode error. The introspection that three
    /// silent decode deaths had to be diagnosed without.
    Status,
    /// Start a time-to-first-restored-page run by injecting Confirm on the
    /// currently selected library book. The firmware reports TTFR-readable
    /// and TTFR-complete only after their respective panel presents return.
    Ttfr,
    /// Start a self-contained TTFR run from any activity (`benchmark
    /// disabled|enabled <block.within> <book-path>`). The firmware opens the
    /// path directly with fixed display settings and validates Fast-only
    /// measured refreshes, so no UI navigation is part of benchmark setup.
    Benchmark {
        disable_cache: bool,
        position: Position,
        path: SdPath,
    },
    /// Benchmark opening Contents while a forced-cold EPUB decode is active
    /// (`tocbench <block.within> <book-path>`).
    TocBenchmark { position: Position, path: SdPath },
    /// Begin a file upload to the SD card (`put <path> <bytes>`): truncate/
    /// create the file, then expect exactly `<bytes>` bytes via
    /// [`PutChunk`](Self::PutChunk) lines. Lets a host push fixture books onto
    /// the card without touching it — the debug channel's whole point is
    /// driving the device hands-off.
    PutBegin { path: SdPath, len: u32 },
    /// One hex-encoded chunk of the upload in progress (`putc <hex>`),
    /// appended to the file. The firmware acks each chunk, and the host waits
    /// for the ack before sending the next — the flow control the raw
    /// USB-Serial-JTAG RX FIFO doesn't have.
    PutChunk(PutChunk),
    /// End the upload (`putd`): the firmware confirms the byte count matches
    /// the `put` header, or reports the mismatch.
    PutEnd,
    /// List the directory at `path` (`ls <path>`): one framed `[LS]` line per
    /// entry (dir/file flag, size, name), streamed so a big directory never
    /// buffers whole. Lets a hardware test assert what is on the card (e.g.
    /// "exactly one `.src` file exists") without pulling it.
    Ls(SdPath),
    /// Stream the file at `path` back to the host (`get <path>`) as base64
    /// `[GET]` lines — the download counterpart to `put`, for cache
    /// inspection, `.fim`/`.src` verification, and diffing a device build
    /// against the emulator's.
    Get(SdPath),
    /// Delete the file at `path` (`rm <path>`). Refuses directories. Cleans up
    /// fixture books and `d<n>.src` spills over the same hands-off channel.
    Rm(SdPath),
    /// Create the directory at `path` (`mkdir <path>`); succeeds if it exists.
    Mkdir(SdPath),
    /// Probe the file at `path` (`stat <path>`): its size, or that it is
    /// missing — verifies an upload landed without a full `get`.
    Stat(SdPath),
}

/// A bounded, `Copy` absolute SD path — the shared argument of every file
/// command ([`PutBegin`](DebugCommand::PutBegin), [`Ls`](DebugCommand::Ls),
/// [`Get`](DebugCommand::Get), [`Rm`](DebugCommand::Rm),
/// [`Mkdir`](DebugCommand::Mkdir), [`Stat`](DebugCommand::Stat)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdPath {
    bytes: [u8; SD_PATH_MAX],
    len: u8,
}

impl SdPath {
    /// The path as text. The bytes came in as one `str` token, so this is
    /// always valid UTF-8; the fallback keeps it panic-free.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..self.len as usize)
            .and_then(|b| core::str::from_utf8(b).ok())
            .unwrap_or("")
    }

    fn parse(text: &str) -> Result<Self, &'static str> {
        if !text.starts_with('/') {
            return Err("path must be absolute");
        }
        if text.len() > SD_PATH_MAX {
            return Err("path too long");
        }
        let mut bytes = [0u8; SD_PATH_MAX];
        if let Some(slot) = bytes.get_mut(..text.len()) {
            slot.copy_from_slice(text.as_bytes());
        }
        Ok(Self {
            bytes,
            len: text.len() as u8,
        })
    }
}

/// The bounded, `Copy` decoded payload of a [`DebugCommand::PutChunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PutChunk {
    bytes: [u8; PUT_CHUNK_MAX],
    len: u8,
}

impl PutChunk {
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.len as usize).unwrap_or(&[])
    }

    fn parse(hex: &str) -> Result<Self, &'static str> {
        let text = hex.as_bytes();
        if !text.len().is_multiple_of(2) {
            return Err("hex chunk must have even length");
        }
        if text.len() / 2 > PUT_CHUNK_MAX {
            return Err("chunk too long");
        }
        let mut bytes = [0u8; PUT_CHUNK_MAX];
        for (i, pair) in text.chunks_exact(2).enumerate() {
            let (Some(&hi), Some(&lo)) = (pair.first(), pair.get(1)) else {
                return Err("hex chunk must have even length");
            };
            let value = (hex_nibble(hi)? << 4) | hex_nibble(lo)?;
            if let Some(slot) = bytes.get_mut(i) {
                *slot = value;
            }
        }
        Ok(Self {
            bytes,
            len: (text.len() / 2) as u8,
        })
    }
}

/// Longest SD path any file command accepts. Generous enough for real book
/// paths (`/Author, Name/Book Title/N.fbk`), which nest an author and a title
/// directory; kept well under [`crate::debug`]'s command-line buffer so a
/// full-length `get`/`ls`/`stat`/`rm` line never truncates.
pub const SD_PATH_MAX: usize = 192;

/// Most decoded bytes per `putc` line (192 hex chars on the wire — sized so a
/// whole chunk line fits the firmware's command-line buffer).
pub const PUT_CHUNK_MAX: usize = 96;

// `SdPath`/`PutChunk` store their length in a `u8`; growing either cap past
// 255 would silently truncate at the `as u8` casts in their parsers.
const _: () = assert!(SD_PATH_MAX <= u8::MAX as usize);
const _: () = assert!(PUT_CHUNK_MAX <= u8::MAX as usize);

/// Raw bytes per emitted base64 line (`[SHOT]`/`[GET]`): a multiple of 3, so
/// every line but a stream's last encodes without padding — the host
/// concatenates the base64 across lines before decoding, and mid-stream `=`
/// padding would break that. 57 bytes → 76 base64 chars. The one wire
/// constant shared by [`write_shot`], the firmware's `get` streamer, and the
/// host decoder's assumptions.
pub const BASE64_LINE_BYTES: usize = 57;
const _: () = assert!(BASE64_LINE_BYTES.is_multiple_of(3));

fn hex_nibble(c: u8) -> Result<u8, &'static str> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err("invalid hex digit"),
    }
}

// Keep this flat in firmware. Calling Position::from_str across the crate
// boundary measurably regresses X3 TTFR.
fn parse_position(text: &str) -> Result<Position, &'static str> {
    let (block, within) = text
        .split_once('.')
        .ok_or("position must be block.within")?;
    Ok(Position {
        block: block.parse().map_err(|_| "block must be a number")?,
        within: within.parse().map_err(|_| "within must be a number")?,
    })
}

impl DebugCommand {
    /// Parse one command line (already stripped of its trailing newline).
    /// Case-insensitive; the `Err` is a human-readable reason echoed back to
    /// the operator, not a domain error (this is a REPL boundary).
    pub fn parse(line: &str) -> Result<Self, &'static str> {
        let mut parts = line.split_whitespace();
        let Some(verb) = parts.next() else {
            return Err("empty command");
        };
        // `put` is the one two-argument command; handled before the generic
        // one-argument arity check below.
        if verb.eq_ignore_ascii_case("put") {
            let (Some(path), Some(len)) = (parts.next(), parts.next()) else {
                return Err("put needs <path> <bytes>");
            };
            if parts.next().is_some() {
                return Err("too many arguments");
            }
            let path = SdPath::parse(path)?;
            let len = len.parse().map_err(|_| "byte count must be a number")?;
            return Ok(DebugCommand::PutBegin { path, len });
        }
        // The single-path file commands take the *rest of the line* as their
        // path (not a whitespace token), so real book folders — "Orwell,
        // George/Nineteen Eighty-Four" and the like — list and copy without
        // the arity check below rejecting the embedded spaces. Handled before
        // that check for the same reason `put` is.
        // `trimmed` starts at `verb` (both skip the same leading whitespace),
        // so `verb.len()` is a valid byte boundary; `get` keeps it panic-free.
        let trimmed = line.trim_start();
        let rest = || SdPath::parse(trimmed.get(verb.len()..).unwrap_or("").trim());
        if verb.eq_ignore_ascii_case("ls") {
            return Ok(DebugCommand::Ls(rest()?));
        }
        if verb.eq_ignore_ascii_case("get") {
            return Ok(DebugCommand::Get(rest()?));
        }
        if verb.eq_ignore_ascii_case("rm") {
            return Ok(DebugCommand::Rm(rest()?));
        }
        if verb.eq_ignore_ascii_case("mkdir") {
            return Ok(DebugCommand::Mkdir(rest()?));
        }
        if verb.eq_ignore_ascii_case("stat") {
            return Ok(DebugCommand::Stat(rest()?));
        }
        if verb.eq_ignore_ascii_case("benchmark") {
            let tail = trimmed.get(verb.len()..).unwrap_or("").trim();
            let mut benchmark = tail.splitn(3, char::is_whitespace);
            let mode = benchmark
                .next()
                .ok_or("benchmark needs disabled|enabled <block.within> <book-path>")?;
            let position = benchmark
                .next()
                .ok_or("benchmark needs disabled|enabled <block.within> <book-path>")?;
            let path = benchmark
                .next()
                .ok_or("benchmark needs disabled|enabled <block.within> <book-path>")?
                .trim();
            let disable_cache = if mode.eq_ignore_ascii_case("disabled") {
                true
            } else if mode.eq_ignore_ascii_case("enabled") {
                false
            } else {
                return Err("benchmark cache mode must be disabled or enabled");
            };
            return Ok(DebugCommand::Benchmark {
                disable_cache,
                position: parse_position(position)?,
                path: SdPath::parse(path)?,
            });
        }
        if verb.eq_ignore_ascii_case("tocbench") {
            let tail = trimmed.get(verb.len()..).unwrap_or("").trim();
            let mut benchmark = tail.splitn(2, char::is_whitespace);
            let position = benchmark
                .next()
                .ok_or("tocbench needs <block.within> <book-path>")?;
            let path = benchmark
                .next()
                .ok_or("tocbench needs <block.within> <book-path>")?
                .trim();
            return Ok(DebugCommand::TocBenchmark {
                position: parse_position(position)?,
                path: SdPath::parse(path)?,
            });
        }
        let arg = parts.next();
        if parts.next().is_some() {
            return Err("too many arguments");
        }
        if verb.eq_ignore_ascii_case("putc") {
            return Ok(DebugCommand::PutChunk(PutChunk::parse(
                arg.ok_or("putc needs a hex chunk")?,
            )?));
        }
        if verb.eq_ignore_ascii_case("putd") {
            return no_arg(arg, DebugCommand::PutEnd);
        }

        if verb.eq_ignore_ascii_case("scene") {
            return no_arg(arg, DebugCommand::Scene);
        }
        if verb.eq_ignore_ascii_case("tree") {
            return no_arg(arg, DebugCommand::Tree);
        }
        if verb.eq_ignore_ascii_case("shot") {
            return no_arg(arg, DebugCommand::Shot);
        }
        if verb.eq_ignore_ascii_case("press") {
            return Ok(DebugCommand::Inject(InputEvent::Press(parse_button(arg)?)));
        }
        if verb.eq_ignore_ascii_case("long") {
            return Ok(DebugCommand::Inject(InputEvent::LongPress(parse_button(
                arg,
            )?)));
        }
        if verb.eq_ignore_ascii_case("back") {
            return no_arg(arg, DebugCommand::Back);
        }
        if verb.eq_ignore_ascii_case("trace") {
            return Ok(DebugCommand::Trace(parse_on_off(arg)?));
        }
        if verb.eq_ignore_ascii_case("rotate") {
            return Ok(DebugCommand::Rotate(parse_rotation(arg)?));
        }
        if verb.eq_ignore_ascii_case("time") {
            return Ok(DebugCommand::Clock(parse_time(arg)?));
        }
        if verb.eq_ignore_ascii_case("gray") {
            return no_arg(arg, DebugCommand::Gray);
        }
        if verb.eq_ignore_ascii_case("status") {
            return no_arg(arg, DebugCommand::Status);
        }
        if verb.eq_ignore_ascii_case("ttfr") {
            return no_arg(arg, DebugCommand::Ttfr);
        }
        Err("unknown command")
    }
}

/// Write the scene as one prefixed line per element, bracketed by `begin`/`end`
/// so a host tool can frame the dump. Elements print via their `Debug` form —
/// this is a debug view for a human/agent, not a stable wire format.
pub fn write_scene<W: Write>(w: &mut W, elements: &[Element<'_>], fb_hash: u32) -> fmt::Result {
    // `fb=` is the panel's current content fingerprint
    // ([`FrameBuffer::content_hash`](crate::framebuffer::FrameBuffer::content_hash)).
    // The shell answers `scene` only after presenting any pending frame, so this
    // hash matching the last `[TRACE] rendered fb=` line proves the dump below
    // is what the glass shows — not un-presented app state.
    writeln!(
        w,
        "[SCENE] begin count={} fb=0x{fb_hash:08x}",
        elements.len()
    )?;
    for (i, element) in elements.iter().enumerate() {
        writeln!(w, "[SCENE] {i} {element:?}")?;
    }
    writeln!(w, "[SCENE] end")
}

/// Write the widget `tree` as an indented dump, bracketed by `begin`/`end`, each
/// node annotated with its measured height at the width it lays out into. Shows
/// the layout *structure* (containers, spacing, insets) that [`write_scene`]
/// flattens away — for debugging why a widget ends up where it does. `width` is
/// the content width the tree is laid into (the panel width).
pub fn write_tree<W: Write>(w: &mut W, root: &Widget<'_>, width: u32) -> fmt::Result {
    writeln!(w, "[TREE] begin width={width}")?;
    write_node(w, root, width, 0)?;
    writeln!(w, "[TREE] end")
}

/// One node of the tree dump: `[TREE] ` prefix, then `depth` levels of indent,
/// then the node's kind and its key fields. Recurses into children with the
/// width each receives (padding narrows it), so every `h=` is the height that
/// node actually measures to.
fn write_node<W: Write>(w: &mut W, node: &Widget<'_>, width: u32, depth: usize) -> fmt::Result {
    let h = node.measure(width);
    w.write_str("[TREE] ")?;
    for _ in 0..depth {
        w.write_str("  ")?;
    }
    match node {
        Widget::Text {
            text,
            font,
            weight,
            align,
            color,
        } => writeln!(
            w,
            "Text h={h} {font:?} {weight:?} {align:?} {color:?} {text:?}"
        ),
        Widget::TitleValue { title, value } => {
            writeln!(w, "TitleValue h={h} title={title:?} value={value:?}")
        }
        Widget::BookDetails {
            cover,
            title,
            author,
            progress,
            page,
            ..
        } => writeln!(
            w,
            "BookDetails h={h} cover={} title={title:?} author={author:?} progress={progress:?} page={page:?}",
            cover.is_some()
        ),
        Widget::QuoteLine { text, font, depth } => {
            writeln!(w, "QuoteLine h={h} {font:?} depth={depth} {text:?}")
        }
        Widget::Line {
            font,
            inset,
            marker,
            quote_depth,
            fragments,
        } => {
            write!(
                w,
                "Line h={h} {font:?} inset={inset} marker={marker:?} quote={quote_depth} fragments={}",
                fragments.len()
            )?;
            for frag in fragments {
                match frag {
                    crate::layout::LineFrag::Text(segment) => write!(
                        w,
                        " {:?}/{:?}:{:?}",
                        segment.weight, segment.slant, segment.text
                    )?,
                    crate::layout::LineFrag::Image {
                        id,
                        w: iw,
                        h: ih,
                        data,
                    } => write!(
                        w,
                        " img#{:08x}:{iw}x{ih}{}",
                        id.raw(),
                        match data {
                            crate::render::ImageData::Missing => "(pending)",
                            crate::render::ImageData::Alt(_) => "(alt)",
                            crate::render::ImageData::Static(_) => "(static)",
                            crate::render::ImageData::Resident(_) => "",
                            crate::render::ImageData::Banded(_) => "(banded)",
                        }
                    )?,
                }
            }
            writeln!(w)
        }
        Widget::TableLine {
            font,
            cells,
            top,
            bottom,
            ..
        } => writeln!(
            w,
            "TableLine h={h} {font:?} cells={} top={top} bottom={bottom}",
            cells.len()
        ),
        Widget::Rule { weight } => writeln!(w, "Rule h={h} weight={weight}"),
        Widget::Band { color } => writeln!(w, "Band {color:?}"),
        Widget::Image {
            id,
            w: iw,
            h: ih,
            align,
            data,
        } => writeln!(
            w,
            "Image h={h} id={} src={iw}x{ih} align={align:?} pixels={}",
            id.raw(),
            match data {
                crate::render::ImageData::Missing => "none",
                crate::render::ImageData::Alt(_) => "alt",
                crate::render::ImageData::Static(_) => "static",
                crate::render::ImageData::Resident(_) => "loaded",
                crate::render::ImageData::Banded(_) => "banded",
            }
        ),
        Widget::Spacer { height } => writeln!(w, "Spacer h={height}"),
        Widget::Highlight {
            radius,
            inset_x,
            inset_y,
        } => writeln!(
            w,
            "Highlight radius={radius} inset_x={inset_x} inset_y={inset_y}"
        ),
        Widget::Absolute(elements) => writeln!(w, "Absolute elements={}", elements.len()),
        Widget::Screen { title, body } => {
            writeln!(w, "Screen h={h} title={title:?} children={}", body.len())?;
            for child in body {
                write_node(
                    w,
                    child,
                    width.saturating_sub(2 * crate::ui::METRICS.margin as u32),
                    depth + 1,
                )?;
            }
            Ok(())
        }
        Widget::Column {
            spacing,
            main_align,
            inset,
            children,
        } => {
            writeln!(
                w,
                "Column h={h} spacing={spacing} inset={inset} {main_align:?} children={}",
                children.len()
            )?;
            for child in children {
                write_node(
                    w,
                    child,
                    (width as i32 - 2 * *inset).max(0) as u32,
                    depth + 1,
                )?;
            }
            Ok(())
        }
        Widget::Stack { height, children } => {
            writeln!(w, "Stack h={height} children={}", children.len())?;
            for child in children {
                write_node(w, child, width, depth + 1)?;
            }
            Ok(())
        }
        Widget::ListRow {
            label,
            value,
            selected,
            inset,
        } => writeln!(
            w,
            "ListRow h={h} selected={selected} inset={inset} label={label:?} value={value:?}"
        ),
        Widget::IconListRow {
            label,
            value,
            selected,
            icon,
            ..
        } => writeln!(
            w,
            "IconListRow h={h} selected={selected} icon={icon:?} label={label:?} value={value:?}"
        ),
        Widget::RecentBookRow {
            title,
            author,
            progress,
            percent,
            selected,
            ..
        } => writeln!(
            w,
            "RecentBookRow h={h} selected={selected} title={title:?} author={author:?} progress={progress:?} percent={percent:?}"
        ),
        Widget::MenuRow {
            label, selected, ..
        } => {
            writeln!(w, "MenuRow h={h} selected={selected} label={label:?}")
        }
        Widget::Skip => writeln!(w, "Skip (scene assembly out of memory)"),
    }
}

/// Write a packed 1bpp frame as base64, bracketed by a `begin` header (native
/// geometry) and `end`. Bit set = black ink, MSB-first, row-major — i.e. the
/// raster is already a valid PBM (`P4`) bitmap, which the host tool exploits to
/// rebuild an image with no dependencies.
// Inlining this cold serializer added 27 ms to warm X3 TTFR in #129.
#[inline(never)]
pub fn write_shot<W: Write>(
    w: &mut W,
    bits: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> fmt::Result {
    writeln!(
        w,
        "[SHOT] begin w={width} h={height} stride={stride} bytes={}",
        bits.len()
    )?;
    for chunk in bits.chunks(BASE64_LINE_BYTES) {
        w.write_str("[SHOT] ")?;
        write_base64(w, chunk)?;
        w.write_str("\n")?;
    }
    writeln!(w, "[SHOT] end")
}

fn no_arg(arg: Option<&str>, cmd: DebugCommand) -> Result<DebugCommand, &'static str> {
    if arg.is_some() {
        Err("command takes no argument")
    } else {
        Ok(cmd)
    }
}

fn parse_button(arg: Option<&str>) -> Result<Button, &'static str> {
    let Some(name) = arg else {
        return Err("missing button name");
    };
    name.parse().map_err(|_| "unknown button")
}

fn parse_rotation(arg: Option<&str>) -> Result<Rotation, &'static str> {
    match arg {
        Some(a) if a.eq_ignore_ascii_case("portrait") => Ok(Rotation::Portrait),
        Some(a) if a.eq_ignore_ascii_case("inverted") => Ok(Rotation::PortraitInverted),
        Some(a) if a.eq_ignore_ascii_case("cw") => Ok(Rotation::LandscapeCw),
        Some(a) if a.eq_ignore_ascii_case("ccw") => Ok(Rotation::LandscapeCcw),
        Some(_) => Err("rotation must be portrait, inverted, cw, or ccw"),
        None => Err("missing rotation"),
    }
}

fn parse_time(arg: Option<&str>) -> Result<Clock, &'static str> {
    let Some(text) = arg else {
        return Err("missing time (HH:MM)");
    };
    let Some((hour, minute)) = text.split_once(':') else {
        return Err("time must be HH:MM");
    };
    let hour = hour.parse().map_err(|_| "hour must be a number")?;
    let minute = minute.parse().map_err(|_| "minute must be a number")?;
    Clock::new(hour, minute).ok_or("time out of range")
}

fn parse_on_off(arg: Option<&str>) -> Result<bool, &'static str> {
    match arg {
        Some(a) if a.eq_ignore_ascii_case("on") => Ok(true),
        Some(a) if a.eq_ignore_ascii_case("off") => Ok(false),
        Some(_) => Err("trace argument must be on or off"),
        None => Err("missing on/off"),
    }
}

/// Write `bytes` as base64 with no trailing newline. Public so the firmware's
/// `get` streamer can emit a `.fbk`/`.fim` file back to the host one bounded
/// slice at a time (mid-stream slices are a multiple of 3 bytes, so only the
/// final slice ever carries `=` padding and the host concatenates cleanly).
pub fn write_base64<W: Write>(w: &mut W, bytes: &[u8]) -> fmt::Result {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    // `six & 0x3f` is always 0..64 and ALPHABET has 64 entries, so it never falls back.
    let symbol = |six: u32| ALPHABET.get((six & 0x3f) as usize).copied().unwrap_or(b'A') as char;

    let mut chunks = bytes.chunks_exact(3);
    for chunk in &mut chunks {
        // `chunks_exact(3)` yields exactly three bytes per chunk.
        let [a, b, c] = chunk else { continue };
        let n = (u32::from(*a) << 16) | (u32::from(*b) << 8) | u32::from(*c);
        w.write_char(symbol(n >> 18))?;
        w.write_char(symbol(n >> 12))?;
        w.write_char(symbol(n >> 6))?;
        w.write_char(symbol(n))?;
    }
    match chunks.remainder() {
        [a] => {
            let n = u32::from(*a) << 16;
            w.write_char(symbol(n >> 18))?;
            w.write_char(symbol(n >> 12))?;
            w.write_str("==")?;
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            w.write_char(symbol(n >> 18))?;
            w.write_char(symbol(n >> 12))?;
            w.write_char(symbol(n >> 6))?;
            w.write_str("=")?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::borrow::Cow;
    use alloc::string::String;

    use crate::render::Ink;

    use crate::typography::{Align, Font, Slant, Weight};

    #[test]
    fn parses_press_for_each_button() {
        assert_eq!(
            DebugCommand::parse("press confirm"),
            Ok(DebugCommand::Inject(InputEvent::Press(Button::Confirm)))
        );
        assert_eq!(
            DebugCommand::parse("press power"),
            Ok(DebugCommand::Inject(InputEvent::Press(Button::Power)))
        );
    }

    #[test]
    fn parses_long_press() {
        assert_eq!(
            DebugCommand::parse("long back"),
            Ok(DebugCommand::Inject(InputEvent::LongPress(Button::Back)))
        );
    }

    #[test]
    fn parses_a_put_upload_sequence() {
        let begin = DebugCommand::parse("put /test/fix.epub 1234").expect("put parses");
        let DebugCommand::PutBegin { path, len } = begin else {
            panic!("expected PutBegin, got {begin:?}");
        };
        assert_eq!(path.as_str(), "/test/fix.epub");
        assert_eq!(len, 1234);

        let chunk = DebugCommand::parse("putc 48656c6C6f").expect("putc parses");
        let DebugCommand::PutChunk(chunk) = chunk else {
            panic!("expected PutChunk, got {chunk:?}");
        };
        assert_eq!(chunk.bytes(), b"Hello");

        assert_eq!(DebugCommand::parse("putd"), Ok(DebugCommand::PutEnd));
    }

    #[test]
    fn put_rejects_malformed_paths_lengths_and_hex() {
        assert!(DebugCommand::parse("put relative.epub 10").is_err());
        assert!(DebugCommand::parse("put /a").is_err()); // missing length
        assert!(DebugCommand::parse("put /a ten").is_err());
        assert!(DebugCommand::parse("put /a 1 extra").is_err());
        assert!(DebugCommand::parse("putc 123").is_err()); // odd length
        assert!(DebugCommand::parse("putc 12zz").is_err()); // bad digit
        assert!(DebugCommand::parse("putd now").is_err());
        // Longest accepted chunk decodes; one byte past the cap errors.
        let full = "ab".repeat(PUT_CHUNK_MAX);
        assert!(DebugCommand::parse(&alloc::format!("putc {full}")).is_ok());
        assert!(DebugCommand::parse(&alloc::format!("putc {full}cd")).is_err());
    }

    #[test]
    fn parses_the_file_commands_with_an_absolute_path() {
        // Each verb parses to its own variant carrying the path verbatim;
        // `RM` also proves the match is case-insensitive.
        assert_eq!(
            DebugCommand::parse("ls /ferris/cache"),
            Ok(DebugCommand::Ls(SdPath::parse("/ferris/cache").unwrap()))
        );
        assert_eq!(
            DebugCommand::parse("get /ferris/progress.txt"),
            Ok(DebugCommand::Get(
                SdPath::parse("/ferris/progress.txt").unwrap()
            ))
        );
        assert_eq!(
            DebugCommand::parse("RM /test/fix.epub"),
            Ok(DebugCommand::Rm(SdPath::parse("/test/fix.epub").unwrap()))
        );
        assert_eq!(
            DebugCommand::parse("mkdir /test"),
            Ok(DebugCommand::Mkdir(SdPath::parse("/test").unwrap()))
        );
        assert_eq!(
            DebugCommand::parse("stat /test/fix.epub"),
            Ok(DebugCommand::Stat(SdPath::parse("/test/fix.epub").unwrap()))
        );
    }

    #[test]
    fn file_commands_take_paths_with_spaces() {
        // Real book folders nest an author and a title directory, both with
        // spaces — the path is the whole rest of the line, not one token.
        assert_eq!(
            DebugCommand::parse("ls /Orwell, George/Nineteen Eighty-Four"),
            Ok(DebugCommand::Ls(
                SdPath::parse("/Orwell, George/Nineteen Eighty-Four").unwrap()
            ))
        );
        // Leading/trailing whitespace around the path is trimmed.
        assert_eq!(
            DebugCommand::parse("get   /a b/c.fbk  "),
            Ok(DebugCommand::Get(SdPath::parse("/a b/c.fbk").unwrap()))
        );
    }

    #[test]
    fn file_commands_reject_missing_and_relative_paths() {
        assert!(DebugCommand::parse("ls").is_err(), "missing path");
        assert!(
            DebugCommand::parse("get relative.txt").is_err(),
            "not absolute"
        );
        assert!(DebugCommand::parse("stat").is_err(), "missing path");
    }

    #[test]
    fn parses_rotate_poses_and_rejects_bad_ones() {
        for (word, rotation) in [
            ("portrait", Rotation::Portrait),
            ("inverted", Rotation::PortraitInverted),
            ("cw", Rotation::LandscapeCw),
            ("ccw", Rotation::LandscapeCcw),
        ] {
            assert_eq!(
                DebugCommand::parse(&alloc::format!("rotate {word}")),
                Ok(DebugCommand::Rotate(rotation))
            );
        }
        assert!(DebugCommand::parse("rotate sideways").is_err());
        assert!(DebugCommand::parse("rotate").is_err());
    }

    #[test]
    fn parses_scene_tree_and_shot_with_no_argument() {
        assert_eq!(DebugCommand::parse("scene"), Ok(DebugCommand::Scene));
        assert_eq!(DebugCommand::parse("tree"), Ok(DebugCommand::Tree));
        assert_eq!(DebugCommand::parse("SHOT"), Ok(DebugCommand::Shot));
    }

    #[test]
    fn parses_trace_toggle() {
        assert_eq!(
            DebugCommand::parse("trace on"),
            Ok(DebugCommand::Trace(true))
        );
        assert_eq!(
            DebugCommand::parse("trace off"),
            Ok(DebugCommand::Trace(false))
        );
    }

    #[test]
    fn parses_time_and_rejects_bad_ones() {
        assert_eq!(
            DebugCommand::parse("time 14:37"),
            Ok(DebugCommand::Clock(Clock::new(14, 37).unwrap()))
        );
        assert_eq!(
            DebugCommand::parse("time 00:00"),
            Ok(DebugCommand::Clock(Clock::new(0, 0).unwrap()))
        );
        assert!(
            DebugCommand::parse("time 24:00").is_err(),
            "hour out of range"
        );
        assert!(
            DebugCommand::parse("time 12:60").is_err(),
            "minute out of range"
        );
        assert!(DebugCommand::parse("time 1230").is_err(), "missing colon");
        assert!(DebugCommand::parse("time ab:cd").is_err(), "non-numeric");
        assert!(DebugCommand::parse("time").is_err(), "missing argument");
    }

    #[test]
    fn parses_gray_with_no_argument() {
        assert_eq!(DebugCommand::parse("back"), Ok(DebugCommand::Back));
        assert_eq!(DebugCommand::parse("gray"), Ok(DebugCommand::Gray));
        assert_eq!(DebugCommand::parse("status"), Ok(DebugCommand::Status));
        assert_eq!(DebugCommand::parse("ttfr"), Ok(DebugCommand::Ttfr));
        assert_eq!(
            DebugCommand::parse("gray on"),
            Err("command takes no argument")
        );
        assert_eq!(
            DebugCommand::parse("back now"),
            Err("command takes no argument")
        );
    }

    #[test]
    fn parses_self_contained_benchmark_commands() {
        let path = SdPath::parse("/Books/Albert Einstein.epub").unwrap();
        assert_eq!(
            DebugCommand::parse("benchmark disabled 42.7 /Books/Albert Einstein.epub"),
            Ok(DebugCommand::Benchmark {
                disable_cache: true,
                position: Position {
                    block: 42,
                    within: 7
                },
                path,
            })
        );
        assert_eq!(
            DebugCommand::parse("benchmark enabled 9.0 /book.epub"),
            Ok(DebugCommand::Benchmark {
                disable_cache: false,
                position: Position {
                    block: 9,
                    within: 0
                },
                path: SdPath::parse("/book.epub").unwrap(),
            })
        );
        assert!(DebugCommand::parse("benchmark warm /book.epub").is_err());
        assert!(DebugCommand::parse("benchmark disabled 0.0 relative.epub").is_err());
        assert_eq!(
            DebugCommand::parse("tocbench 42.7 /Books/Albert Einstein.epub"),
            Ok(DebugCommand::TocBenchmark {
                position: Position {
                    block: 42,
                    within: 7
                },
                path,
            })
        );
        assert!(DebugCommand::parse("tocbench 0.0 relative.epub").is_err());
    }

    #[test]
    fn verb_matching_is_case_insensitive() {
        assert_eq!(
            DebugCommand::parse("PRESS Left"),
            Ok(DebugCommand::Inject(InputEvent::Press(Button::Left)))
        );
    }

    #[test]
    fn rejects_unknown_verb() {
        assert_eq!(DebugCommand::parse("frobnicate"), Err("unknown command"));
    }

    #[test]
    fn rejects_unknown_button() {
        assert_eq!(DebugCommand::parse("press middle"), Err("unknown button"));
    }

    #[test]
    fn rejects_missing_button() {
        assert_eq!(DebugCommand::parse("press"), Err("missing button name"));
    }

    #[test]
    fn rejects_trailing_junk() {
        assert_eq!(
            DebugCommand::parse("scene now"),
            Err("command takes no argument")
        );
        assert_eq!(
            DebugCommand::parse("press left right"),
            Err("too many arguments")
        );
    }

    #[test]
    fn rejects_empty_line() {
        assert_eq!(DebugCommand::parse("   "), Err("empty command"));
    }

    #[test]
    fn write_scene_brackets_each_element() {
        let elements = [
            Element::Fill {
                x: 0,
                y: 1,
                w: 2,
                h: 3,
                color: Ink::Black,
            },
            Element::Text {
                text: Cow::Borrowed("Hi"),
                font: Font::Title,
                weight: Weight::Regular,
                slant: Slant::Regular,
                align: Align::Left,
                x: 4,
                y: 5,
                color: Ink::Black,
            },
        ];
        let mut out = String::new();
        write_scene(&mut out, &elements, 0xdead_beef).unwrap();
        let mut lines = out.lines();
        assert_eq!(lines.next(), Some("[SCENE] begin count=2 fb=0xdeadbeef"));
        assert!(lines.next().unwrap().starts_with("[SCENE] 0 Fill"));
        assert!(lines.next().unwrap().starts_with("[SCENE] 1 Text"));
        assert_eq!(lines.next(), Some("[SCENE] end"));
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn write_tree_indents_children_and_brackets_the_dump() {
        use crate::layout::{MainAlign, Widget};

        let tree = Widget::Column {
            spacing: 4,
            main_align: MainAlign::Start,
            inset: 0,
            children: alloc::vec![
                Widget::Text {
                    text: Cow::Borrowed("Title"),
                    font: Font::Title,
                    weight: Weight::Regular,
                    align: Align::Center,
                    color: Ink::Black,
                },
                Widget::Spacer { height: 10 },
            ],
        };
        let mut out = String::new();
        write_tree(&mut out, &tree, 480).unwrap();
        let lines: alloc::vec::Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "[TREE] begin width=480");
        assert!(
            lines[1].starts_with("[TREE] Column h="),
            "root is the column"
        );
        // Children are indented two spaces past the prefix.
        assert!(
            lines[2].starts_with("[TREE]   Text h="),
            "child text indented"
        );
        assert!(lines[2].contains("\"Title\""), "carries the text");
        assert!(lines[3].starts_with("[TREE]   Spacer h=10"));
        assert_eq!(*lines.last().unwrap(), "[TREE] end");
    }

    #[test]
    fn base64_matches_rfc_vectors() {
        // The classic RFC 4648 examples, covering all three padding cases.
        for (input, expected) in [
            (&b"Man"[..], "TWFu"),
            (&b"Ma"[..], "TWE="),
            (&b"M"[..], "TQ=="),
            (&b""[..], ""),
        ] {
            let mut out = String::new();
            write_base64(&mut out, input).unwrap();
            assert_eq!(out, expected, "base64 of {input:?}");
        }
    }

    #[test]
    fn write_shot_frames_the_payload() {
        let bits = b"Man"; // -> TWFu, no padding
        let mut out = String::new();
        write_shot(&mut out, bits, 8, 3, 1).unwrap();
        let mut lines = out.lines();
        assert_eq!(lines.next(), Some("[SHOT] begin w=8 h=3 stride=1 bytes=3"));
        assert_eq!(lines.next(), Some("[SHOT] TWFu"));
        assert_eq!(lines.next(), Some("[SHOT] end"));
    }
}
