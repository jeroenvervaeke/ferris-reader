//! GIF first-frame decode through the shared grayscale writer.
//!
//! LZW expands one output row at a time. Rows are kept in encoded pass order
//! in a bounded scratch file, which also handles interlaced frames without a
//! full-canvas allocation. Animation data after the first frame is ignored.

use alloc::vec::Vec;

use ferris_hal::Storage;

use super::png::{scratch_path, TempRows};
use super::{ByteReader, GrayWriter, ImageError, MAX_SRC_WIDTH};

const MAX_GIF_PIXELS: usize = 8 * 1024 * 1024;
const MAX_CODES: usize = 4096;

pub(super) fn probe(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
) -> Result<(usize, usize), ImageError> {
    let (width, height, _, _) = read_screen(reader, storage)?;
    Ok((width, height))
}

pub(super) fn begin(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
) -> Result<GifBuild, ImageError> {
    let (canvas_width, canvas_height, background_index, global) = read_screen(reader, storage)?;
    let canvas_pixels = canvas_width
        .checked_mul(canvas_height)
        .ok_or(ImageError::TooLarge)?;
    if canvas_pixels > MAX_GIF_PIXELS {
        return Err(ImageError::TooLarge);
    }

    let background = global
        .as_ref()
        .and_then(|palette| palette.get(background_index as usize))
        .copied()
        .map(luma)
        .unwrap_or(255);
    let mut transparent = None;
    let (frame, palette) = loop {
        match reader.byte(storage)? {
            0x21 => {
                let label = reader.byte(storage)?;
                if label == 0xF9 {
                    if reader.byte(storage)? != 4 {
                        return Err(ImageError::Corrupt);
                    }
                    let packed = reader.byte(storage)?;
                    reader.skip(storage, 2)?; // delay
                    let index = reader.byte(storage)?;
                    if reader.byte(storage)? != 0 {
                        return Err(ImageError::Corrupt);
                    }
                    transparent = (packed & 1 != 0).then_some(index);
                } else {
                    skip_sub_blocks(reader, storage)?;
                }
            }
            0x2C => {
                let left = usize::from(le16(reader, storage)?);
                let top = usize::from(le16(reader, storage)?);
                let width = usize::from(le16(reader, storage)?);
                let height = usize::from(le16(reader, storage)?);
                if width == 0
                    || height == 0
                    || left
                        .checked_add(width)
                        .is_none_or(|right| right > canvas_width)
                    || top
                        .checked_add(height)
                        .is_none_or(|bottom| bottom > canvas_height)
                    || width
                        .checked_mul(height)
                        .is_none_or(|pixels| pixels > MAX_GIF_PIXELS)
                {
                    return Err(ImageError::TooLarge);
                }
                let packed = reader.byte(storage)?;
                let palette = if packed & 0x80 != 0 {
                    read_palette(reader, storage, table_len(packed))?
                } else {
                    global.ok_or(ImageError::Corrupt)?
                };
                break (
                    Frame {
                        left,
                        top,
                        width,
                        height,
                        interlaced: packed & 0x40 != 0,
                    },
                    palette,
                );
            }
            0x3B => return Err(ImageError::Corrupt),
            _ => return Err(ImageError::Corrupt),
        }
    };

    let min_code_size = reader.byte(storage)?;
    if !(2..=8).contains(&min_code_size) {
        return Err(ImageError::Corrupt);
    }
    let writer = GrayWriter::new(canvas_width, canvas_height, max_width, path)?;
    let mut row = bytes(frame.width)?;
    row.clear();
    Ok(GifBuild {
        writer,
        frame,
        palette,
        transparent,
        background,
        bits: GifBits::new(),
        lzw: Lzw::new(min_code_size)?,
        row,
        temp: TempRows::new(scratch_path(path, "fig")?)?,
        decoded: 0,
        canvas: bytes(canvas_width)?,
        canvas_height,
        frame_row: bytes(frame.width)?,
        render_y: 0,
        stage: Stage::Decode,
    })
}

pub(super) struct GifBuild {
    writer: GrayWriter,
    frame: Frame,
    palette: Vec<[u8; 3]>,
    transparent: Option<u8>,
    background: u8,
    bits: GifBits,
    lzw: Lzw,
    row: Vec<u8>,
    temp: TempRows,
    decoded: usize,
    canvas: Vec<u8>,
    canvas_height: usize,
    frame_row: Vec<u8>,
    render_y: usize,
    stage: Stage,
}

impl GifBuild {
    #[cfg(test)]
    pub(super) fn dims(&self) -> (u16, u16) {
        self.writer.dims()
    }

    #[inline(never)]
    pub(super) fn step(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        let result = match self.stage {
            Stage::Decode => self.decode_step(reader, storage),
            Stage::Render => self.render_step(storage),
            Stage::Done => Ok(false),
        };
        if result.is_err() {
            self.temp.remove(storage);
        }
        result
    }

    fn decode_step(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        loop {
            if let Some(index) = self.lzw.stack.pop() {
                self.emit(index, storage)?;
                if self.row.is_empty() {
                    return Ok(true); // one complete output row per slice
                }
                continue;
            }
            let code = self
                .bits
                .code(reader, storage, self.lzw.code_size)?
                .ok_or(ImageError::Corrupt)?;
            if code == self.lzw.clear {
                self.lzw.reset();
                continue;
            }
            if code == self.lzw.end {
                let expected = self
                    .frame
                    .width
                    .checked_mul(self.frame.height)
                    .ok_or(ImageError::TooLarge)?;
                if self.decoded != expected || !self.row.is_empty() {
                    return Err(ImageError::Corrupt);
                }
                self.temp.finish(storage)?;
                self.stage = Stage::Render;
                return Ok(true);
            }
            self.lzw.expand(code)?;
        }
    }

    fn emit(&mut self, index: u8, storage: &mut dyn Storage) -> Result<(), ImageError> {
        if self.decoded
            >= self
                .frame
                .width
                .checked_mul(self.frame.height)
                .ok_or(ImageError::TooLarge)?
        {
            return Err(ImageError::Corrupt);
        }
        let luma = if self.transparent == Some(index) {
            self.background
        } else {
            let rgb = self
                .palette
                .get(index as usize)
                .copied()
                .ok_or(ImageError::Corrupt)?;
            luma(rgb)
        };
        self.row.push(luma);
        self.decoded += 1;
        if self.row.len() == self.frame.width {
            self.temp.push(&self.row, storage)?;
            self.row.clear();
        }
        Ok(())
    }

    fn render_step(&mut self, storage: &mut dyn Storage) -> Result<bool, ImageError> {
        if self.render_y >= self.canvas_height {
            return Ok(false);
        }
        let rows = (8192 / self.canvas.len().max(1))
            .max(1)
            .min(self.canvas_height - self.render_y);
        for _ in 0..rows {
            self.canvas.fill(self.background);
            if (self.frame.top..self.frame.top + self.frame.height).contains(&self.render_y) {
                let y = self.render_y - self.frame.top;
                let encoded = encoded_row(y, self.frame.height, self.frame.interlaced)
                    .ok_or(ImageError::Corrupt)?;
                let offset = encoded
                    .checked_mul(self.frame.width)
                    .and_then(|n| u64::try_from(n).ok())
                    .ok_or(ImageError::TooLarge)?;
                if storage
                    .read_at(&self.temp.path, offset, &mut self.frame_row)
                    .map_err(|_| ImageError::Storage)?
                    != self.frame.width
                {
                    return Err(ImageError::Corrupt);
                }
                let end = self.frame.left + self.frame.width;
                self.canvas
                    .get_mut(self.frame.left..end)
                    .ok_or(ImageError::Corrupt)?
                    .copy_from_slice(&self.frame_row);
            }
            self.writer.push_row(&self.canvas, storage)?;
            self.render_y += 1;
        }
        if self.render_y == self.canvas_height {
            self.writer.finish(storage)?;
            self.temp.remove(storage);
            self.stage = Stage::Done;
            return Ok(false);
        }
        Ok(true)
    }
}

#[derive(Clone, Copy)]
struct Frame {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
    interlaced: bool,
}

#[derive(Clone, Copy)]
enum Stage {
    Decode,
    Render,
    Done,
}

struct GifBits {
    bits: u32,
    count: u8,
    block_remaining: u8,
    done: bool,
}

impl GifBits {
    fn new() -> Self {
        Self {
            bits: 0,
            count: 0,
            block_remaining: 0,
            done: false,
        }
    }

    fn code(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
        width: u8,
    ) -> Result<Option<u16>, ImageError> {
        while self.count < width {
            let Some(byte) = self.byte(reader, storage)? else {
                return Ok(None);
            };
            self.bits |= u32::from(byte) << self.count;
            self.count += 8;
        }
        let mask = (1u32 << width) - 1;
        let code = (self.bits & mask) as u16;
        self.bits >>= width;
        self.count -= width;
        Ok(Some(code))
    }

    fn byte(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<Option<u8>, ImageError> {
        if self.done {
            return Ok(None);
        }
        if self.block_remaining == 0 {
            self.block_remaining = reader.byte(storage)?;
            if self.block_remaining == 0 {
                self.done = true;
                return Ok(None);
            }
        }
        let byte = reader.byte(storage)?;
        self.block_remaining -= 1;
        Ok(Some(byte))
    }
}

struct Lzw {
    min_size: u8,
    clear: u16,
    end: u16,
    next: u16,
    code_size: u8,
    old: Option<u16>,
    first: u8,
    prefix: Vec<u16>,
    suffix: Vec<u8>,
    stack: Vec<u8>,
}

impl Lzw {
    fn new(min_size: u8) -> Result<Self, ImageError> {
        let mut prefix = Vec::new();
        prefix
            .try_reserve_exact(MAX_CODES)
            .map_err(|_| ImageError::OutOfMemory)?;
        prefix.resize(MAX_CODES, 0);
        let mut suffix = bytes(MAX_CODES)?;
        suffix.clear();
        suffix.resize(MAX_CODES, 0);
        let mut stack = bytes(MAX_CODES)?;
        stack.clear();
        let clear = 1u16 << min_size;
        let mut lzw = Self {
            min_size,
            clear,
            end: clear + 1,
            next: clear + 2,
            code_size: min_size + 1,
            old: None,
            first: 0,
            prefix,
            suffix,
            stack,
        };
        lzw.reset();
        Ok(lzw)
    }

    fn reset(&mut self) {
        self.next = self.end + 1;
        self.code_size = self.min_size + 1;
        self.old = None;
        self.stack.clear();
    }

    fn expand(&mut self, code: u16) -> Result<(), ImageError> {
        if let Some(old) = self.old {
            if code > self.next || code >= MAX_CODES as u16 {
                return Err(ImageError::Corrupt);
            }
            let incoming = code;
            let mut cursor = code;
            if code == self.next {
                self.push(self.first)?;
                cursor = old;
            }
            let mut guard = 0usize;
            while cursor >= self.clear {
                if cursor >= self.next || guard >= MAX_CODES {
                    return Err(ImageError::Corrupt);
                }
                self.push(
                    *self
                        .suffix
                        .get(cursor as usize)
                        .ok_or(ImageError::Corrupt)?,
                )?;
                cursor = *self
                    .prefix
                    .get(cursor as usize)
                    .ok_or(ImageError::Corrupt)?;
                guard += 1;
            }
            if cursor >= self.clear {
                return Err(ImageError::Corrupt);
            }
            self.first = cursor as u8;
            self.push(self.first)?;
            if self.next < MAX_CODES as u16 {
                *self
                    .prefix
                    .get_mut(self.next as usize)
                    .ok_or(ImageError::Corrupt)? = old;
                *self
                    .suffix
                    .get_mut(self.next as usize)
                    .ok_or(ImageError::Corrupt)? = self.first;
                self.next += 1;
                if self.next == (1u16 << self.code_size) && self.code_size < 12 {
                    self.code_size += 1;
                }
            }
            self.old = Some(incoming);
            Ok(())
        } else {
            if code >= self.clear {
                return Err(ImageError::Corrupt);
            }
            self.first = code as u8;
            self.push(self.first)?;
            self.old = Some(code);
            Ok(())
        }
    }

    fn push(&mut self, value: u8) -> Result<(), ImageError> {
        if self.stack.len() >= MAX_CODES {
            return Err(ImageError::Corrupt);
        }
        self.stack.push(value);
        Ok(())
    }
}

#[allow(clippy::type_complexity)] // Kept local; a named header struct adds no useful behavior.
fn read_screen(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
) -> Result<(usize, usize, u8, Option<Vec<[u8; 3]>>), ImageError> {
    let mut signature = [0u8; 6];
    reader.exact(storage, &mut signature)?;
    if signature != *b"GIF87a" && signature != *b"GIF89a" {
        return Err(ImageError::Corrupt);
    }
    let width = usize::from(le16(reader, storage)?);
    let height = usize::from(le16(reader, storage)?);
    if width == 0 || height == 0 {
        return Err(ImageError::Corrupt);
    }
    if width > MAX_SRC_WIDTH {
        return Err(ImageError::TooLarge);
    }
    let packed = reader.byte(storage)?;
    let background = reader.byte(storage)?;
    reader.skip(storage, 1)?; // pixel aspect
    let palette = if packed & 0x80 != 0 {
        Some(read_palette(reader, storage, table_len(packed))?)
    } else {
        None
    };
    Ok((width, height, background, palette))
}

fn luma([r, g, b]: [u8; 3]) -> u8 {
    ((77 * u32::from(r) + 150 * u32::from(g) + 29 * u32::from(b)) >> 8) as u8
}

fn read_palette(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    len: usize,
) -> Result<Vec<[u8; 3]>, ImageError> {
    let mut palette = Vec::new();
    palette
        .try_reserve_exact(len)
        .map_err(|_| ImageError::OutOfMemory)?;
    for _ in 0..len {
        let mut rgb = [0u8; 3];
        reader.exact(storage, &mut rgb)?;
        palette.push(rgb);
    }
    Ok(palette)
}

fn table_len(packed: u8) -> usize {
    2usize << (packed & 7)
}

fn skip_sub_blocks(reader: &mut ByteReader, storage: &mut dyn Storage) -> Result<(), ImageError> {
    loop {
        let len = reader.byte(storage)?;
        if len == 0 {
            return Ok(());
        }
        reader.skip(storage, u64::from(len))?;
    }
}

fn le16(reader: &mut ByteReader, storage: &mut dyn Storage) -> Result<u16, ImageError> {
    Ok(u16::from_le_bytes([
        reader.byte(storage)?,
        reader.byte(storage)?,
    ]))
}

fn bytes(len: usize) -> Result<Vec<u8>, ImageError> {
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| ImageError::OutOfMemory)?;
    out.resize(len, 0);
    Ok(out)
}

fn encoded_row(y: usize, height: usize, interlaced: bool) -> Option<usize> {
    if !interlaced {
        return (y < height).then_some(y);
    }
    let mut before = 0usize;
    for (start, step) in [(0usize, 8usize), (4, 8), (2, 4), (1, 2)] {
        let count = height.saturating_sub(start).div_ceil(step);
        if y >= start && (y - start).is_multiple_of(step) {
            return Some(before + (y - start) / step);
        }
        before += count;
    }
    None
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::path::PathBuf;

    use super::super::{store, Source, FIM_HEADER};
    use crate::render::GrayImage;
    use crate::test_support::MemStorage;

    #[test]
    fn decodes_the_interlaced_first_frame() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/images/four-tone-first-frame-96x64.gif");
        let bytes = std::fs::read(path).expect("fixture");
        let mut storage = MemStorage::default();
        storage.seed("/src.gif", &bytes);
        let dims = store(
            Source::File {
                path: "/src.gif".into(),
                offset: 0,
                len: bytes.len() as u64,
            },
            &mut storage,
            1000,
            "/out.fim",
        )
        .expect("decode");
        assert_eq!(dims, (96, 64));
        let fim = storage.files.get("/out.fim").expect("pixels");
        let image = GrayImage::new(dims.0, dims.1, fim[FIM_HEADER..].to_vec()).expect("valid fim");
        for (y, want) in [(8, 0), (24, 1), (40, 2), (56, 3)] {
            assert_eq!(image.level(48, y), want, "band at y={y}");
        }
    }

    #[test]
    fn truncated_lzw_data_is_corrupt() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/images/four-tone-first-frame-96x64.gif");
        let mut bytes = std::fs::read(path).expect("fixture");
        bytes.truncate(bytes.len() / 2);
        let mut storage = MemStorage::default();
        storage.seed("/src.gif", &bytes);
        assert!(store(
            Source::File {
                path: "/src.gif".into(),
                offset: 0,
                len: bytes.len() as u64,
            },
            &mut storage,
            1000,
            "/out.fim",
        )
        .is_err());
    }
}
