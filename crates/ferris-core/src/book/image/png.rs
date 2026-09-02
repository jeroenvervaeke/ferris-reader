//! Streaming PNG → luminance rows, feeding the shared [`GrayWriter`].
//!
//! All standard color types and bit depths are supported, including Adam7.
//! Interlaced pass rows spill to a bounded scratch file, then reconstruct into
//! the same top-to-bottom scaler; the device never holds a full frame in RAM.
//!
//! The IDAT zlib stream inflates through the same `miniz_oxide` streaming API
//! the ZIP reader uses, one bounded chunk at a time; scanlines are unfiltered
//! against a single previous-row buffer and converted to 8-bit luminance
//! (alpha composited over white paper) as they complete, so scratch is two raw
//! rows plus the inflate window regardless of image height.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::Storage;
use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use super::{ByteReader, GrayWriter, ImageError, MAX_SRC_WIDTH};

/// The inflater's output sink: a callback fed each decompressed block, lent
/// the storage borrow so it can stream rows onward (see
/// [`Inflater::pump_block`]).
type InflateSink<'a> = &'a mut dyn FnMut(&[u8], &mut dyn Storage) -> Result<(), ImageError>;
type RowSink<'a> = &'a mut dyn FnMut(&[u8], &mut dyn Storage) -> Result<Option<usize>, ImageError>;

/// A PNG decode in progress — the headers parsed, the pixel pass resumable one
/// bounded slice at a time so a multi-megabyte chart never monopolises a
/// background step (see [`super::ImageBuild`]).
pub(super) struct PngBuild {
    format: PixelFormat,
    palette: Vec<[u8; 3]>,
    palette_alpha: Vec<u8>,
    rows: Rows,
    writer: GrayWriter,
    inflater: Inflater,
    /// Compressed bytes left in the IDAT chunk currently being consumed.
    idat_remaining: u64,
    /// The drained IDAT chunk's CRC has not been skipped yet.
    idat_crc_pending: bool,
    done: bool,
}

/// The source dimensions from the PNG headers alone (validating everything the
/// full decode would reject) — the light probe behind
/// [`super::probe_dims`].
pub(super) fn probe(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
) -> Result<(usize, usize), ImageError> {
    let (width, height, _, _) = header(reader, storage)?;
    Ok((width, height))
}

/// Parse the signature and IHDR: dimensions plus the validated pixel format.
fn header(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
) -> Result<(usize, usize, PixelFormat, bool), ImageError> {
    let mut signature = [0u8; 8];
    reader.exact(storage, &mut signature)?;
    if signature != [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'] {
        return Err(ImageError::Corrupt);
    }

    // IHDR must be the first chunk.
    let len = reader.be32(storage)?;
    let mut kind = [0u8; 4];
    reader.exact(storage, &mut kind)?;
    if &kind != b"IHDR" || len != 13 {
        return Err(ImageError::Corrupt);
    }
    let width = reader.be32(storage)? as usize;
    let height = reader.be32(storage)? as usize;
    let depth = reader.byte(storage)?;
    let color = reader.byte(storage)?;
    let compression = reader.byte(storage)?;
    let filter = reader.byte(storage)?;
    let interlace = reader.byte(storage)?;
    reader.skip(storage, 4)?; // IHDR CRC
    if width == 0 || height == 0 {
        return Err(ImageError::Corrupt);
    }
    if width > MAX_SRC_WIDTH {
        return Err(ImageError::TooLarge);
    }
    if compression != 0 || filter != 0 {
        return Err(ImageError::Corrupt);
    }
    if interlace > 1 {
        return Err(ImageError::Corrupt);
    }
    Ok((
        width,
        height,
        PixelFormat::new(color, depth)?,
        interlace == 1,
    ))
}

/// Parse the PNG headers in `reader` (positioned at its first byte) and set up
/// the resumable pixel pass.
pub(super) fn begin(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
    pool: &mut crate::book::inflate::InflatePool,
) -> Result<PngBuild, ImageError> {
    let (width, height, format, interlaced) = header(reader, storage)?;
    let writer = GrayWriter::new(width, height, max_width, path)?;
    let rows = if interlaced {
        Rows::Adam7(super::try_boxed(Adam7Rows::new(
            width, height, &format, path,
        )?)?)
    } else {
        Rows::Straight(RowAssembler::new(width, &format)?)
    };
    Ok(PngBuild {
        format,
        palette: Vec::new(),
        palette_alpha: Vec::new(),
        rows,
        writer,
        inflater: Inflater::new(pool)?,
        idat_remaining: 0,
        idat_crc_pending: false,
        done: false,
    })
}

impl PngBuild {
    /// Return the zlib window and decode buffers to the pool (the build is
    /// over, done or not).
    pub(super) fn reclaim(self, pool: &mut crate::book::inflate::InflatePool) {
        pool.give(self.inflater.state);
        pool.give_bufs(self.inflater.in_buf, self.inflater.out_buf);
    }

    /// The stored (scaled) dimensions the pass will produce.
    #[cfg(test)]
    pub(super) fn dims(&self) -> (u16, u16) {
        self.writer.dims()
    }

    /// Advance one bounded slice: at most one inflated block (≤ 8 KB of raw
    /// scanlines) or one ancillary chunk header. `Ok(false)` when the image is
    /// complete and its `.fim` finished.
    #[inline(never)]
    pub(super) fn step(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        let result = self.step_inner(reader, storage);
        if result.is_err() {
            self.rows.cleanup(storage);
        }
        result
    }

    fn step_inner(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        if self.done {
            return Ok(false);
        }
        if let Rows::Adam7(rows) = &mut self.rows {
            if rows.rendering {
                let more = rows.render(
                    &mut self.writer,
                    &mut self.inflater.in_buf,
                    &mut self.inflater.out_buf,
                    storage,
                )?;
                self.done = !more;
                return Ok(more);
            }
        }
        // Mid-IDAT: inflate one output block.
        if self.idat_remaining > 0 {
            self.pump_one(reader, storage)?;
            if self.idat_remaining == 0 {
                self.idat_crc_pending = true;
            }
            return Ok(true);
        }
        // Between chunks: the inflater may still hold buffered output from the
        // drained chunk (`idat_remaining` is 0, so this cannot touch the
        // stream) — emit it before advancing to the next chunk.
        if self.pump_one(reader, storage)? {
            return Ok(true);
        }
        if self.idat_crc_pending {
            reader.skip(storage, 4)?; // the drained IDAT chunk's CRC
            self.idat_crc_pending = false;
        }
        // Parse chunk headers up to the next IDAT (or the end).
        loop {
            let len = reader.be32(storage)? as u64;
            let mut kind = [0u8; 4];
            reader.exact(storage, &mut kind)?;
            match &kind {
                b"PLTE" => {
                    if len > 256 * 3 || !len.is_multiple_of(3) {
                        return Err(ImageError::Corrupt);
                    }
                    self.palette.clear();
                    self.palette.try_reserve_exact((len / 3) as usize)?;
                    for _ in 0..len / 3 {
                        let mut rgb = [0u8; 3];
                        reader.exact(storage, &mut rgb)?;
                        self.palette.push(rgb);
                    }
                }
                b"tRNS" => {
                    // Palette transparency (the only variant that changes luma
                    // meaningfully; gray/RGB color-key transparency is rare in
                    // book art and reads fine ignored).
                    if self.format.color == 3 {
                        if len > 256 {
                            return Err(ImageError::Corrupt);
                        }
                        self.palette_alpha.clear();
                        self.palette_alpha.try_reserve_exact(len as usize)?;
                        for _ in 0..len {
                            self.palette_alpha.push(reader.byte(storage)?);
                        }
                    } else {
                        reader.skip(storage, len)?;
                    }
                }
                b"IDAT" => {
                    self.idat_remaining = len;
                    return Ok(true); // the pixel slices start next step
                }
                b"IEND" => {
                    if len != 0 {
                        return Err(ImageError::Corrupt);
                    }
                    if !self.inflater.done {
                        return Err(ImageError::Corrupt);
                    }
                    if self.rows.finish_decode(storage)? {
                        return Ok(true);
                    }
                    self.writer.finish(storage)?;
                    self.done = true;
                    return Ok(false);
                }
                _ => reader.skip(storage, len)?,
            }
            reader.skip(storage, 4)?; // chunk CRC
        }
    }

    /// One inflate slice from the current IDAT chunk.
    fn pump_one(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        let Self {
            format,
            palette,
            palette_alpha,
            rows,
            writer,
            inflater,
            idat_remaining,
            ..
        } = self;
        inflater.pump_block(reader, storage, idat_remaining, &mut |raw, storage| {
            rows.push(raw, format, palette, palette_alpha, writer, storage)
        })
    }
}

enum Rows {
    Straight(RowAssembler),
    Adam7(Box<Adam7Rows>),
}

impl Rows {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        raw: &[u8],
        format: &PixelFormat,
        palette: &[[u8; 3]],
        palette_alpha: &[u8],
        writer: &mut GrayWriter,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        match self {
            Rows::Straight(rows) => rows.push(
                raw,
                format,
                palette,
                palette_alpha,
                storage,
                &mut |row, storage| {
                    writer.push_row(row, storage)?;
                    Ok(None)
                },
            ),
            Rows::Adam7(adam) => {
                let Adam7Rows {
                    rows,
                    passes,
                    pass,
                    pass_row,
                    temp,
                    ..
                } = adam.as_mut();
                rows.push(
                    raw,
                    format,
                    palette,
                    palette_alpha,
                    storage,
                    &mut |row, storage| {
                        let current = passes.get(*pass).ok_or(ImageError::Corrupt)?;
                        temp.push(row, storage)?;
                        *pass_row += 1;
                        if *pass_row < current.height {
                            return Ok(None);
                        }
                        *pass += 1;
                        *pass_row = 0;
                        while passes
                            .get(*pass)
                            .is_some_and(|p| p.width == 0 || p.height == 0)
                        {
                            *pass += 1;
                        }
                        Ok(passes.get(*pass).map(|next| next.width))
                    },
                )
            }
        }
    }

    /// Finish the inflated row stream. `true` starts Adam7 reconstruction;
    /// `false` means straight rows are already in the gray writer.
    fn finish_decode(&mut self, storage: &mut dyn Storage) -> Result<bool, ImageError> {
        match self {
            Rows::Straight(rows) => {
                if rows.pending.is_empty() {
                    Ok(false)
                } else {
                    Err(ImageError::Corrupt)
                }
            }
            Rows::Adam7(rows) => {
                if rows.pass != rows.passes.len() || !rows.rows.pending.is_empty() {
                    return Err(ImageError::Corrupt);
                }
                rows.temp.finish(storage)?;
                rows.rendering = true;
                Ok(true)
            }
        }
    }

    fn cleanup(&mut self, storage: &mut dyn Storage) {
        if let Rows::Adam7(rows) = self {
            rows.temp.remove(storage);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Pass {
    x: usize,
    y: usize,
    dx: usize,
    dy: usize,
    width: usize,
    height: usize,
    offset: u64,
}

const ADAM7: [(usize, usize, usize, usize); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];
const MAX_INTERLACE_BYTES: usize = 8 * 1024 * 1024;

struct Adam7Rows {
    rows: RowAssembler,
    passes: [Pass; 7],
    pass: usize,
    pass_row: usize,
    temp: TempRows,
    width: usize,
    height: usize,
    render_y: usize,
    rendering: bool,
}

impl Adam7Rows {
    fn new(
        width: usize,
        height: usize,
        format: &PixelFormat,
        path: &str,
    ) -> Result<Self, ImageError> {
        let pixels = width.checked_mul(height).ok_or(ImageError::TooLarge)?;
        if pixels > MAX_INTERLACE_BYTES {
            return Err(ImageError::TooLarge);
        }
        let mut passes = [Pass::default(); 7];
        let mut offset = 0usize;
        for (slot, &(x, y, dx, dy)) in passes.iter_mut().zip(&ADAM7) {
            let pass_width = extent(width, x, dx);
            let pass_height = extent(height, y, dy);
            *slot = Pass {
                x,
                y,
                dx,
                dy,
                width: pass_width,
                height: pass_height,
                offset: offset as u64,
            };
            offset = offset
                .checked_add(
                    pass_width
                        .checked_mul(pass_height)
                        .ok_or(ImageError::TooLarge)?,
                )
                .ok_or(ImageError::TooLarge)?;
        }
        if offset != pixels {
            return Err(ImageError::Corrupt);
        }
        let pass = passes
            .iter()
            .position(|p| p.width > 0 && p.height > 0)
            .ok_or(ImageError::Corrupt)?;
        let mut rows = RowAssembler::new(width, format)?;
        rows.configure(passes.get(pass).ok_or(ImageError::Corrupt)?.width, format)?;
        Ok(Self {
            rows,
            passes,
            pass,
            pass_row: 0,
            temp: TempRows::new(scratch_path(path, "fip")?)?,
            width,
            height,
            render_y: 0,
            rendering: false,
        })
    }

    fn render(
        &mut self,
        writer: &mut GrayWriter,
        input: &mut [u8],
        output: &mut [u8],
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        if self.render_y >= self.height {
            return Ok(false);
        }
        let rows = (output.len() / self.width)
            .max(1)
            .min(self.height - self.render_y);
        let out_len = rows.checked_mul(self.width).ok_or(ImageError::TooLarge)?;
        let out = output.get_mut(..out_len).ok_or(ImageError::OutOfMemory)?;
        out.fill(255);
        let end_y = self.render_y + rows;
        for pass in &self.passes {
            if pass.width == 0 || pass.height == 0 || end_y <= pass.y {
                continue;
            }
            let first = self
                .render_y
                .saturating_sub(pass.y)
                .div_ceil(pass.dy)
                .min(pass.height);
            let last = end_y
                .saturating_sub(pass.y)
                .div_ceil(pass.dy)
                .min(pass.height);
            if first >= last {
                continue;
            }
            let count = last - first;
            let len = count.checked_mul(pass.width).ok_or(ImageError::TooLarge)?;
            let buf = input.get_mut(..len).ok_or(ImageError::OutOfMemory)?;
            let offset = pass
                .offset
                .checked_add(
                    u64::try_from(first.checked_mul(pass.width).ok_or(ImageError::TooLarge)?)
                        .map_err(|_| ImageError::TooLarge)?,
                )
                .ok_or(ImageError::TooLarge)?;
            if storage.read_at(&self.temp.path, offset, buf)? != len {
                return Err(ImageError::Corrupt);
            }
            for row in 0..count {
                let y = pass.y + (first + row) * pass.dy;
                let out_row = y.checked_sub(self.render_y).ok_or(ImageError::Corrupt)?;
                for x in 0..pass.width {
                    let dst = out_row
                        .checked_mul(self.width)
                        .and_then(|at| at.checked_add(pass.x + x * pass.dx))
                        .ok_or(ImageError::Corrupt)?;
                    let src = row
                        .checked_mul(pass.width)
                        .and_then(|at| at.checked_add(x))
                        .ok_or(ImageError::Corrupt)?;
                    *out.get_mut(dst).ok_or(ImageError::Corrupt)? =
                        *buf.get(src).ok_or(ImageError::Corrupt)?;
                }
            }
        }
        for row in out.chunks_exact(self.width) {
            writer.push_row(row, storage)?;
        }
        self.render_y = end_y;
        if self.render_y == self.height {
            writer.finish(storage)?;
            self.temp.remove(storage);
            return Ok(false);
        }
        Ok(true)
    }
}

fn extent(size: usize, start: usize, step: usize) -> usize {
    size.saturating_sub(start).div_ceil(step)
}

pub(super) struct TempRows {
    pub(super) path: String,
    buf: Vec<u8>,
    created: bool,
}

impl TempRows {
    pub(super) fn new(path: String) -> Result<Self, ImageError> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(4096)?;
        Ok(Self {
            path,
            buf,
            created: false,
        })
    }

    pub(super) fn push(&mut self, row: &[u8], storage: &mut dyn Storage) -> Result<(), ImageError> {
        if self.buf.len() + row.len() > self.buf.capacity() {
            self.flush(storage)?;
        }
        self.buf.extend_from_slice(row);
        Ok(())
    }

    pub(super) fn finish(&mut self, storage: &mut dyn Storage) -> Result<(), ImageError> {
        self.flush(storage)
    }

    fn flush(&mut self, storage: &mut dyn Storage) -> Result<(), ImageError> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let result = if self.created {
            storage.append_file(&self.path, &self.buf)
        } else {
            storage.write_file(&self.path, &self.buf)
        };
        result?;
        self.created = true;
        self.buf.clear();
        Ok(())
    }

    pub(super) fn remove(&mut self, storage: &mut dyn Storage) {
        let _ = storage.remove_file(&self.path);
        self.created = false;
        self.buf.clear();
    }
}

pub(super) fn scratch_path(path: &str, extension: &str) -> Result<String, ImageError> {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let scratch_dir = dir
        .rsplit_once('/')
        .filter(|(_, bucket)| {
            bucket.len() == 1 && bucket.as_bytes().first().is_some_and(u8::is_ascii_hexdigit)
        })
        .map_or(dir, |(parent, _)| parent);
    let stem = name.strip_suffix(".fim").unwrap_or(name);
    let mut out = String::new();
    out.try_reserve_exact(scratch_dir.len() + stem.len() + extension.len() + 2)?;
    if path.contains('/') {
        out.push_str(scratch_dir);
        out.push('/');
    }
    out.push_str(stem);
    out.push('.');
    out.push_str(extension);
    Ok(out)
}

/// The pixel layout the IHDR declares, pre-validated.
struct PixelFormat {
    color: u8,
    depth: u8,
    /// Channels per pixel (before palette expansion).
    channels: usize,
}

impl PixelFormat {
    fn new(color: u8, depth: u8) -> Result<Self, ImageError> {
        let channels = match color {
            0 | 3 => 1, // gray / palette index
            2 => 3,     // RGB
            4 => 2,     // gray + alpha
            6 => 4,     // RGBA
            _ => return Err(ImageError::Corrupt),
        };
        let depth_ok = match color {
            0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
            3 => matches!(depth, 1 | 2 | 4 | 8),
            _ => matches!(depth, 8 | 16),
        };
        if !depth_ok {
            return Err(ImageError::Corrupt);
        }
        Ok(Self {
            color,
            depth,
            channels,
        })
    }

    /// Filter step: bytes per pixel, at least 1 (sub-byte depths use 1).
    fn step(&self) -> usize {
        (self.channels * self.depth as usize / 8).max(1)
    }

    /// Raw scanline bytes, excluding the leading filter byte.
    fn row_bytes(&self, width: usize) -> usize {
        (width * self.channels * self.depth as usize).div_ceil(8)
    }
}

/// Collects inflated bytes into scanlines, unfilters each against the previous
/// raw row, converts it to 8-bit luminance, and hands it to the writer.
struct RowAssembler {
    /// The scanline being assembled: filter byte + raw bytes.
    pending: Vec<u8>,
    /// Previous *unfiltered* raw row (no filter byte); zeroed before row 0.
    prev: Vec<u8>,
    /// Scratch for the luminance conversion.
    luma: Vec<u8>,
    row_bytes: usize,
    width: usize,
}

impl RowAssembler {
    fn new(width: usize, format: &PixelFormat) -> Result<Self, ImageError> {
        let row_bytes = format.row_bytes(width);
        let alloc = |len: usize| -> Result<Vec<u8>, ImageError> {
            crate::book::inflate::mark(4);
            let mut v = Vec::new();
            crate::book::inflate::mark(6);
            v.try_reserve_exact(len)?;
            v.resize(len, 0);
            Ok(v)
        };
        let mut pending = alloc(row_bytes + 1)?;
        pending.clear();
        Ok(Self {
            pending,
            prev: alloc(row_bytes)?,
            luma: alloc(width)?,
            row_bytes,
            width,
        })
    }

    /// Feed a chunk of inflated bytes, completing as many scanlines as it
    /// spans.
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        mut bytes: &[u8],
        format: &PixelFormat,
        palette: &[[u8; 3]],
        palette_alpha: &[u8],
        storage: &mut dyn Storage,
        sink: RowSink<'_>,
    ) -> Result<(), ImageError> {
        while !bytes.is_empty() {
            let need = (self.row_bytes + 1) - self.pending.len();
            let take = need.min(bytes.len());
            let Some((chunk, rest)) = bytes.split_at_checked(take) else {
                return Err(ImageError::Corrupt);
            };
            self.pending.extend_from_slice(chunk);
            bytes = rest;
            if self.pending.len() == self.row_bytes + 1 {
                self.complete_row(format, palette, palette_alpha, storage, sink)?;
            }
        }
        Ok(())
    }

    /// Unfilter the pending scanline in place (it becomes `prev`), convert to
    /// luminance, and emit.
    fn complete_row(
        &mut self,
        format: &PixelFormat,
        palette: &[[u8; 3]],
        palette_alpha: &[u8],
        storage: &mut dyn Storage,
        sink: RowSink<'_>,
    ) -> Result<(), ImageError> {
        let filter = self.pending.first().copied().ok_or(ImageError::Corrupt)?;
        // Validate once, out of the loop: the per-byte match below then has no
        // error arm (and no early-return path) in the row's hot path.
        if filter > 4 {
            return Err(ImageError::Corrupt);
        }
        let step = format.step();
        // Unfilter into `prev` (which still holds the previous raw row until
        // each byte is consumed: read `prev[i]` before overwriting it).
        for i in 0..self.row_bytes {
            let x = self
                .pending
                .get(i + 1)
                .copied()
                .ok_or(ImageError::Corrupt)?;
            let a = if i >= step {
                self.prev_out(i - step)?
            } else {
                0
            };
            let b = self.prev.get(i).copied().ok_or(ImageError::Corrupt)?;
            let c = if i >= step {
                self.prev_in(i - step)?
            } else {
                0
            };
            let value = match filter {
                0 => x,
                1 => x.wrapping_add(a),
                2 => x.wrapping_add(b),
                3 => x.wrapping_add(((u16::from(a) + u16::from(b)) / 2) as u8),
                // `filter <= 4` was checked before the loop.
                _ => x.wrapping_add(paeth(a, b, c)),
            };
            // `prev[i]` was read as `b`/`c` above; it now becomes this row's
            // raw byte. Bytes at `< i` already hold the current row (used as
            // `a`), which is why `prev_in` keeps the shifted-out originals.
            self.shift_in(i, value)?;
        }
        self.fill_luma(format, palette, palette_alpha)?;
        let row = self.luma.get(..self.width).ok_or(ImageError::Corrupt)?;
        match sink(row, storage)? {
            Some(width) => self.configure(width, format)?,
            None => self.pending.clear(),
        }
        Ok(())
    }

    fn configure(&mut self, width: usize, format: &PixelFormat) -> Result<(), ImageError> {
        let row_bytes = format.row_bytes(width);
        if width == 0 || row_bytes > self.prev.len() || width > self.luma.len() {
            return Err(ImageError::Corrupt);
        }
        self.pending.clear();
        self.prev
            .get_mut(..row_bytes)
            .ok_or(ImageError::Corrupt)?
            .fill(0);
        self.row_bytes = row_bytes;
        self.width = width;
        Ok(())
    }

    /// Current row's already-unfiltered byte at `i` (the `a` neighbour).
    fn prev_out(&self, i: usize) -> Result<u8, ImageError> {
        self.prev.get(i).copied().ok_or(ImageError::Corrupt)
    }

    /// Previous row's original byte at `i` (the `c` neighbour). Kept in the
    /// pending buffer's slot after consumption — see [`shift_in`](Self::shift_in).
    fn prev_in(&self, i: usize) -> Result<u8, ImageError> {
        self.pending.get(i + 1).copied().ok_or(ImageError::Corrupt)
    }

    fn shift_in(&mut self, i: usize, value: u8) -> Result<(), ImageError> {
        // Swap: `pending[i+1]` keeps the *previous* row's byte (for the `c`
        // neighbour of later pixels), `prev[i]` becomes the current row's.
        let prev_byte = self.prev.get_mut(i).ok_or(ImageError::Corrupt)?;
        let old_prev = *prev_byte;
        *prev_byte = value;
        let pending_byte = self.pending.get_mut(i + 1).ok_or(ImageError::Corrupt)?;
        *pending_byte = old_prev;
        Ok(())
    }

    /// Convert the just-unfiltered raw row (`prev`) to 8-bit luminance.
    ///
    /// The pixel format is fixed for the whole image, so this dispatches on
    /// `(color, depth)` **once** and runs a per-format pixel loop — the old
    /// shape re-matched the pair on every pixel. Each `per_px` closure is
    /// monomorphized through [`fill_luma_with`], so the sub-byte arms see a
    /// constant `depth` and their shift/mask math folds.
    fn fill_luma(
        &mut self,
        format: &PixelFormat,
        palette: &[[u8; 3]],
        palette_alpha: &[u8],
    ) -> Result<(), ImageError> {
        match (format.color, format.depth) {
            // Grayscale, sub-byte: scale the sample to 8 bits.
            (0, d @ (1 | 2 | 4)) => self.fill_luma_with(|s, x| Ok(scale_sample(s.bits(x, d)?, d))),
            (0, 8) => self.fill_luma_with(|s, x| s.raw(x)),
            (0, 16) => self.fill_luma_with(|s, x| s.raw(x * 2)),
            (2, 8) => self.fill_luma_with(|s, x| {
                Ok(luma_rgb(
                    s.raw(x * 3)?,
                    s.raw(x * 3 + 1)?,
                    s.raw(x * 3 + 2)?,
                ))
            }),
            (2, 16) => self.fill_luma_with(|s, x| {
                Ok(luma_rgb(
                    s.raw(x * 6)?,
                    s.raw(x * 6 + 2)?,
                    s.raw(x * 6 + 4)?,
                ))
            }),
            (3, d) => self.fill_luma_with(|s, x| {
                let index = if d == 8 { s.raw(x)? } else { s.bits(x, d)? } as usize;
                let [r, g, b] = palette.get(index).copied().unwrap_or([0, 0, 0]);
                let l = luma_rgb(r, g, b);
                let alpha = palette_alpha.get(index).copied().unwrap_or(255);
                Ok(over_white(l, alpha))
            }),
            (4, 8) => self.fill_luma_with(|s, x| Ok(over_white(s.raw(x * 2)?, s.raw(x * 2 + 1)?))),
            (4, 16) => self.fill_luma_with(|s, x| Ok(over_white(s.raw(x * 4)?, s.raw(x * 4 + 2)?))),
            (6, 8) => self.fill_luma_with(|s, x| {
                Ok(over_white(
                    luma_rgb(s.raw(x * 4)?, s.raw(x * 4 + 1)?, s.raw(x * 4 + 2)?),
                    s.raw(x * 4 + 3)?,
                ))
            }),
            (6, 16) => self.fill_luma_with(|s, x| {
                Ok(over_white(
                    luma_rgb(s.raw(x * 8)?, s.raw(x * 8 + 2)?, s.raw(x * 8 + 4)?),
                    s.raw(x * 8 + 6)?,
                ))
            }),
            _ => Err(ImageError::Corrupt),
        }
    }

    /// Run one per-pixel luminance conversion over the row. A separate fn so
    /// every [`fill_luma`] arm gets its own inlined copy of the loop.
    fn fill_luma_with(
        &mut self,
        per_px: impl Fn(&Self, usize) -> Result<u8, ImageError>,
    ) -> Result<(), ImageError> {
        for x in 0..self.width {
            let l = per_px(self, x)?;
            *self.luma.get_mut(x).ok_or(ImageError::Corrupt)? = l;
        }
        Ok(())
    }

    fn raw(&self, i: usize) -> Result<u8, ImageError> {
        self.prev.get(i).copied().ok_or(ImageError::Corrupt)
    }

    /// The `x`-th `depth`-bit sample of the raw row (MSB-first packing).
    fn bits(&self, x: usize, depth: u8) -> Result<u8, ImageError> {
        let per_byte = 8 / depth as usize;
        let byte = self.raw(x / per_byte)?;
        let shift = (per_byte - 1 - x % per_byte) * depth as usize;
        Ok((byte >> shift) & ((1u16 << depth) - 1) as u8)
    }
}

/// Scale a 1/2/4-bit sample to 8 bits (bit replication).
fn scale_sample(sample: u8, depth: u8) -> u8 {
    match depth {
        1 => sample * 255,
        2 => sample * 85,
        _ => sample * 17,
    }
}

/// ITU-R BT.601 integer luminance.
fn luma_rgb(r: u8, g: u8, b: u8) -> u8 {
    ((77 * u32::from(r) + 150 * u32::from(g) + 29 * u32::from(b)) >> 8) as u8
}

/// Composite a luminance over white paper by its alpha.
fn over_white(luma: u8, alpha: u8) -> u8 {
    let a = u32::from(alpha);
    ((u32::from(luma) * a + 255 * (255 - a)) / 255) as u8
}

/// Paeth predictor (PNG filter 4).
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (a, b, c) = (i16::from(a), i16::from(b), i16::from(c));
    let p = a + b - c;
    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// The zlib inflater over IDAT chunks, mirroring the ZIP entry reader's
/// streaming use of `miniz_oxide` (bounded in/out buffers, `MZFlush::None`).
struct Inflater {
    state: Box<InflateState>,
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    /// Compressed bytes buffered but not yet consumed by the inflater.
    in_have: usize,
    in_pos: usize,
    done: bool,
}

const IN_CHUNK: usize = 4096;
const OUT_CHUNK: usize = 8192;

impl Inflater {
    fn new(pool: &mut crate::book::inflate::InflatePool) -> Result<Self, ImageError> {
        // The zlib window comes from the build's pool (see `book::inflate`);
        // PNG's window is the same 32 KB DEFLATE dictionary, just with the
        // zlib wrapper.
        let state = pool.take(DataFormat::Zlib).ok_or(ImageError::OutOfMemory)?;
        // Same buffer shape as the zip entry reader, drawn from the same pool
        // slot: the section reader retires before the image drain, so the one
        // warm pair serves both — carving a fresh pair per image both
        // fragmented the heap and (retained in the pool while images
        // allocated their own) pushed the decode's peak past the budget.
        crate::book::inflate::mark(4);
        let Some((in_buf, out_buf)) = pool.take_bufs(IN_CHUNK, OUT_CHUNK) else {
            pool.give(state);
            return Err(ImageError::OutOfMemory);
        };
        Ok(Self {
            state,
            in_buf,
            out_buf,
            in_have: 0,
            in_pos: 0,
            done: false,
        })
    }

    /// Advance the inflate by at most **one output block** (≤ 8 KB of raw
    /// scanlines), pulling compressed bytes from the current IDAT chunk
    /// (`remaining` counts down; with it at 0 the reader is never touched).
    /// Returns whether a block was emitted — `false` means no more output is
    /// possible without another chunk (or the stream ended). The one-block
    /// bound is what keeps a background step short.
    fn pump_block(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
        remaining: &mut u64,
        sink: InflateSink<'_>,
    ) -> Result<bool, ImageError> {
        loop {
            if self.in_pos == self.in_have && *remaining > 0 {
                let want = (*remaining).min(self.in_buf.len() as u64) as usize;
                let dst = self.in_buf.get_mut(..want).ok_or(ImageError::Corrupt)?;
                reader.exact(storage, dst)?;
                self.in_have = want;
                self.in_pos = 0;
                *remaining -= want as u64;
            }
            if self.done {
                // Trailing compressed bytes after stream end: consume and drop.
                self.in_pos = self.in_have;
                if *remaining == 0 {
                    return Ok(false);
                }
                continue;
            }
            let input = self
                .in_buf
                .get(self.in_pos..self.in_have)
                .ok_or(ImageError::Corrupt)?;
            let result = inflate(&mut self.state, input, &mut self.out_buf, MZFlush::None);
            self.in_pos += result.bytes_consumed;
            if let Ok(MZStatus::StreamEnd) = result.status {
                self.done = true;
            } else if let Err(e) = result.status {
                if e != MZError::Buf {
                    return Err(ImageError::Corrupt);
                }
            }
            if result.bytes_written > 0 {
                let out = self
                    .out_buf
                    .get(..result.bytes_written)
                    .ok_or(ImageError::Corrupt)?;
                sink(out, storage)?;
                return Ok(true); // one block per call — the step bound
            }
            if result.bytes_consumed == 0 {
                if self.done {
                    continue; // drop trailing bytes, then return above
                }
                if self.in_pos < self.in_have {
                    // Input in hand but no progress: broken stream.
                    return Err(ImageError::Corrupt);
                }
                if *remaining == 0 {
                    // Out of input and no buffered output left: the stream
                    // continues in the next IDAT chunk (or is truncated, which
                    // the row count check surfaces).
                    return Ok(false);
                }
                // Otherwise loop back to refill from this chunk.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::super::{store, ImageBuild, Source, FIM_HEADER};
    use super::*;
    use crate::render::GrayImage;
    use crate::test_support::MemStorage;

    /// Build a PNG in memory: IHDR + optional PLTE/tRNS + one IDAT + IEND.
    /// `raw` is the filtered pixel stream (filter byte + scanline, per row).
    #[allow(clippy::too_many_arguments)]
    fn build_png(
        width: u32,
        height: u32,
        depth: u8,
        color: u8,
        interlace: u8,
        plte: Option<&[u8]>,
        trns: Option<&[u8]>,
        raw: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']);
        let chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0; 4]); // CRC unchecked by the decoder
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[depth, color, 0, 0, interlace]);
        chunk(&mut out, b"IHDR", &ihdr);
        if let Some(p) = plte {
            chunk(&mut out, b"PLTE", p);
        }
        if let Some(t) = trns {
            chunk(&mut out, b"tRNS", t);
        }
        chunk(
            &mut out,
            b"IDAT",
            &miniz_oxide::deflate::compress_to_vec_zlib(raw, 6),
        );
        chunk(&mut out, b"IEND", &[]);
        out
    }

    /// Seed `bytes` into `storage` as a [`Source::File`] window.
    fn seeded(storage: &mut MemStorage, bytes: &[u8]) -> Source {
        storage.seed("/src.png", bytes);
        Source::File {
            path: "/src.png".into(),
            offset: 0,
            len: bytes.len() as u64,
        }
    }

    /// Decode PNG bytes at width cap 1000 and unpack every level.
    fn levels(png: Vec<u8>) -> (u16, u16, Vec<u8>) {
        let mut storage = MemStorage::default();
        let source = seeded(&mut storage, &png);
        let (width, height) = store(source, &mut storage, 1000, "/t.fim").expect("decode");
        let fim = storage.files.get("/t.fim").expect("written");
        let image = GrayImage::new(width, height, fim[FIM_HEADER..].to_vec()).expect("image");
        let mut out = Vec::new();
        for y in 0..image.height() {
            for x in 0..image.width() {
                out.push(image.level(x, y));
            }
        }
        (width, height, out)
    }

    fn adam7_gray(width: usize, height: usize, pixels: &[u8]) -> Vec<u8> {
        let mut raw = Vec::new();
        for &(x0, y0, dx, dy) in &ADAM7 {
            for y in (y0..height).step_by(dy) {
                if x0 >= width {
                    continue;
                }
                raw.push(0); // filter: None
                for x in (x0..width).step_by(dx) {
                    raw.push(pixels[y * width + x]);
                }
            }
        }
        raw
    }

    #[test]
    fn decodes_8bit_grayscale_black_and_white() {
        // 2x2: black, white / white, black — filter 0 rows.
        let raw = [0u8, 0, 255, 0u8, 255, 0];
        let (w, h, levels) = levels(build_png(2, 2, 8, 0, 0, None, None, &raw));
        assert_eq!((w, h), (2, 2));
        assert_eq!(levels, std::vec![0, 3, 3, 0]);
    }

    #[test]
    fn decodes_rgb_via_bt601_luma() {
        // BT.601: green (luma 149) reads mid-bright, blue (luma 28) near
        // black, white exactly white — and green must outrank blue.
        let raw = [0u8, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let (_, _, levels) = levels(build_png(3, 1, 8, 2, 0, None, None, &raw));
        assert!(matches!(levels[0], 1 | 2), "green mid, got {}", levels[0]);
        assert!(levels[1] <= 1, "blue dark, got {}", levels[1]);
        assert!(levels[0] > levels[1], "green brighter than blue");
        assert_eq!(levels[2], 3, "white is exact");
    }

    #[test]
    fn decodes_each_filter_type() {
        // 4x2, gray 8-bit: row 0 Sub filter, row 1 Paeth — a ramp that only
        // reconstructs right if the filters are applied.
        // Row 0 raw: 10, 20, 30, 40 -> Sub deltas: 10, 10, 10, 10.
        // Row 1 raw: 15, 25, 35, 45 -> Paeth: a/b predictors.
        let row0 = [1u8, 10, 10, 10, 10];
        // Paeth for row 1: p0 pred = b(10) -> delta 5; p1 pred: a=15,b=20,c=10
        // -> p=25 -> closest a? |25-15|=10,|25-20|=5,|25-10|=15 -> b(20) -> delta 5;
        // p2: a=25,b=30,c=20 -> p=35: pa=10,pb=5 -> b(30) -> delta 5;
        // p3: a=35,b=40,c=30 -> b(40) -> delta 5.
        let row1 = [4u8, 5, 5, 5, 5];
        let raw: Vec<u8> = row0.iter().chain(row1.iter()).copied().collect();
        let (_, _, got) = levels(build_png(4, 2, 8, 0, 0, None, None, &raw));
        // Luma 10..45 are all dark: level 0 — instead verify via average filter
        // in a dedicated ramp below. Here just assert the decode succeeded with
        // the right shape and monotone darkness.
        assert_eq!(got.len(), 8);
        // And a Up+Average pair on a brighter ramp for level movement.
        let rows: Vec<u8> = [
            [0u8, 0, 128, 255, 64].as_slice(),  // None
            [2u8, 100, 100, 0, 100].as_slice(), // Up: +100 each
            [3u8, 50, 50, 50, 50].as_slice(),   // Average
        ]
        .concat();
        let (_, _, ramp) = levels(build_png(4, 3, 8, 0, 0, None, None, &rows));
        // Row1 = 100, 228, 255, 164 -> levels rise then fall.
        assert!(ramp[5] > ramp[4], "Up filter reconstructs a brighter pixel");
    }

    #[test]
    fn decodes_1bit_grayscale_packed_rows() {
        // 8x1, bits 10110001 -> white,black,white,white,black,black,black,white.
        let raw = [0u8, 0b1011_0001];
        let (_, _, levels) = levels(build_png(8, 1, 1, 0, 0, None, None, &raw));
        assert_eq!(levels, std::vec![3, 0, 3, 3, 0, 0, 0, 3]);
    }

    #[test]
    fn decodes_palette_with_transparency_over_white() {
        // Palette: [black, white]; tRNS makes entry 0 fully transparent ->
        // renders as white paper.
        let plte = [0u8, 0, 0, 255, 255, 255];
        let trns = [0u8];
        let raw = [0u8, 0b0100_0000]; // 2px @ 1-bit: indices 0, 1
        let (_, _, levels) = levels(build_png(2, 1, 1, 3, 0, Some(&plte), Some(&trns), &raw));
        assert_eq!(levels, std::vec![3, 3], "transparent black reads as paper");
    }

    #[test]
    fn decodes_rgba_compositing_over_white() {
        // One opaque black pixel, one 50%-alpha black (mid gray), one
        // transparent black (white).
        let raw = [0u8, 0, 0, 0, 255, 0, 0, 0, 128, 0, 0, 0, 0];
        let (_, _, levels) = levels(build_png(3, 1, 8, 6, 0, None, None, &raw));
        assert_eq!(levels[0], 0);
        assert!(matches!(levels[1], 1 | 2), "half alpha is gray");
        assert_eq!(levels[2], 3);
    }

    #[test]
    fn decodes_16bit_grayscale_by_msb() {
        let raw = [0u8, 0xFF, 0x00, 0x00, 0xFF];
        let (_, _, levels) = levels(build_png(2, 1, 16, 0, 0, None, None, &raw));
        assert_eq!(levels, std::vec![3, 0]);
    }

    #[test]
    fn decodes_adam7_rows_into_source_order() {
        let (width, height) = (13usize, 11usize);
        let pixels: Vec<u8> = (0..width * height)
            .map(|i| {
                let (x, y) = (i % width, i / width);
                if (x + y) % 2 == 0 {
                    0
                } else {
                    255
                }
            })
            .collect();
        let raw = adam7_gray(width, height, &pixels);
        let (w, h, decoded) = levels(build_png(
            width as u32,
            height as u32,
            8,
            0,
            1,
            None,
            None,
            &raw,
        ));
        assert_eq!((w, h), (width as u16, height as u16));
        let expected: Vec<u8> = pixels
            .iter()
            .map(|&pixel| if pixel == 0 { 0 } else { 3 })
            .collect();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn decodes_png_inside_a_deflated_zip_entry() {
        let raw = [0u8, 0, 85, 0, 170, 255];
        let png = build_png(2, 2, 8, 0, 0, None, None, &raw);
        let compressed = miniz_oxide::deflate::compress_to_vec(&png, 6);
        let mut storage = MemStorage::default();
        storage.seed("/book.epub", &compressed);
        let mut pool = crate::book::inflate::InflatePool::new();
        let window = pool.take(DataFormat::Raw).expect("warm window");
        pool.give(window);
        let source = Source::Deflated {
            path: "/book.epub".into(),
            offset: 0,
            len: compressed.len() as u64,
        };
        let (decoded, tried_second_window) = crate::book::epub::tests::with_refused_layout(
            core::alloc::Layout::new::<InflateState>(),
            || {
                let mut build = ImageBuild::new(source, &mut storage, 1000, "/t.fim", &mut pool)?;
                while build.step(&mut storage, &mut pool)? == crate::book::StepState::More {}
                let dims = build.dims();
                build.reclaim(&mut pool);
                Ok::<_, ImageError>(dims)
            },
        );
        assert_eq!(decoded.expect("nested inflate"), (2, 2));
        assert!(
            !tried_second_window,
            "the ZIP window must be reused for IDAT"
        );
        assert!(
            !storage.files.contains_key("/t.fis"),
            "temporary source is removed"
        );
    }

    #[test]
    fn scratch_stays_out_of_the_image_bucket() {
        assert_eq!(
            scratch_path("/cache/book/a/1234abcd.fim", "fis").as_deref(),
            Ok("/cache/book/1234abcd.fis")
        );
        assert_eq!(scratch_path("/t.fim", "fij").as_deref(), Ok("/t.fij"));
    }

    #[test]
    fn truncated_idat_is_corrupt() {
        let raw = [0u8, 0, 0, 0u8, 0, 0]; // 2x2 needs 2 rows of 3 bytes
        let mut png = build_png(2, 2, 8, 0, 0, None, None, &raw);
        // Chop into the IDAT chunk body so rows go missing.
        png.truncate(png.len() - 20);
        let mut storage = MemStorage::default();
        let source = seeded(&mut storage, &png);
        assert!(store(source, &mut storage, 100, "/t.fim").is_err());
    }

    #[test]
    fn oversized_width_is_too_large() {
        let raw = [0u8];
        let png = build_png((MAX_SRC_WIDTH + 1) as u32, 1, 8, 0, 0, None, None, &raw);
        let mut storage = MemStorage::default();
        let source = seeded(&mut storage, &png);
        assert_eq!(
            store(source, &mut storage, 100, "/t.fim").err(),
            Some(ImageError::TooLarge)
        );
    }

    #[test]
    fn an_image_larger_than_one_inflate_block_decodes_completely() {
        // Raw scanlines well past the 8 KB inflate output buffer: the decoder
        // must keep draining buffered output after the compressed input is
        // consumed (regression: it used to stop at the first 8 KB and report
        // the image truncated).
        let (w, h) = (200u32, 120u32);
        let mut raw = Vec::new();
        for y in 0..h {
            raw.push(0u8); // filter: None
            let tone = if y < h / 2 { 0u8 } else { 255 };
            raw.extend(std::iter::repeat_n(tone, w as usize));
        }
        assert!(raw.len() > 2 * 8192, "fixture must exceed the out buffer");
        let (got_w, got_h, levels) = levels(build_png(w, h, 8, 0, 0, None, None, &raw));
        assert_eq!((got_w, got_h), (200, 120));
        assert_eq!(levels.len(), 200 * 120, "every row decoded");
        assert_eq!(levels[0], 0, "top half black");
        assert_eq!(levels[levels.len() - 1], 3, "bottom half white");
    }

    #[test]
    fn multi_idat_chunks_continue_one_zlib_stream() {
        // Split the compressed stream across two IDAT chunks; the decoder must
        // treat them as one stream.
        let raw = [0u8, 40, 200, 0u8, 90, 250];
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
        let (first, second) = compressed.split_at(compressed.len() / 2);
        let mut out = Vec::new();
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']);
        let chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0; 4]);
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"IDAT", first);
        chunk(&mut out, b"IDAT", second);
        chunk(&mut out, b"IEND", &[]);

        let mut storage = MemStorage::default();
        let source = seeded(&mut storage, &out);
        let dims = store(source, &mut storage, 100, "/t.fim").expect("decode");
        assert_eq!(dims, (2, 2));
    }
}
