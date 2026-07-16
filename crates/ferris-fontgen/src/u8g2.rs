//! The u8g2 binary font format: a decoder and an encoder.
//!
//! The format (mirrored from the `u8g2-fonts` crate's reader, which is the
//! renderer the firmware uses):
//!
//! - **Header** — 23 bytes: glyph count, bbx mode, the RLE run-bit widths
//!   (`m0`/`m1`), the per-glyph field bit widths (w/h/x/y/advance), the font
//!   bounding box, ascent/descent pairs, and three u16 BE offsets (to `'A'`,
//!   to `'a'`, and to the unicode section), all relative to byte 23.
//! - **ASCII glyphs** (encoding ≤ 255) — records of `[encoding: u8]
//!   [record_len: u8] [bit-packed payload]`, terminated by two zero bytes.
//! - **Unicode section** — a jump table of `[jump_distance: u16 BE]
//!   [encoding_upper_limit: u16 BE]` entries (the last has limit `0xFFFF`),
//!   then records of `[encoding: u16 BE] [record_len: u8] [payload]`,
//!   terminated by a zero encoding.
//! - **Glyph payload** — LSB-first bit-packed: width, height, x offset,
//!   y offset, advance (the signed fields stored excess-`2^(bits-1)`), then
//!   the bitmap as run-length pairs (`m0` bits of zero-run, `m1` bits of
//!   one-run), each pair followed by a repeat bit per extra emission.

use std::fmt;

/// One glyph: metrics in u8g2's baseline-relative convention plus a row-major
/// 1-bit bitmap. `y_off` is the distance from the glyph's bottom row to the
/// baseline, negative when the glyph descends below it (the reader computes
/// `top = baseline - (height + y_off)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glyph {
    pub encoding: u32,
    pub width: u8,
    pub height: u8,
    pub x_off: i8,
    pub y_off: i8,
    pub advance: i8,
    /// `width * height` pixels, row-major, top-down.
    pub bitmap: Vec<bool>,
}

/// A decoded font: the header fields the encoder must reproduce plus every
/// glyph. Bounding box and bit widths are recomputed on encode; the vertical
/// metrics are carried verbatim (the renderer's `VerticalPosition` math reads
/// them, so a supplement face copies its Luxi partner's values to share the
/// baseline).
#[derive(Debug, Clone)]
pub struct FontData {
    pub bbx_mode: u8,
    pub m0: u8,
    pub m1: u8,
    pub ascent: i8,
    pub descent: i8,
    pub ascent_para: i8,
    pub descent_para: i8,
    /// Sorted by encoding.
    pub glyphs: Vec<Glyph>,
}

#[derive(Debug)]
pub enum FormatError {
    Truncated(&'static str),
    FieldOverflow(&'static str, i64),
    BadStructure(&'static str),
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FormatError::Truncated(what) => write!(f, "font data truncated at {what}"),
            FormatError::FieldOverflow(what, v) => {
                write!(f, "{what} value {v} does not fit its bit field")
            }
            FormatError::BadStructure(what) => write!(f, "malformed font structure: {what}"),
        }
    }
}

impl std::error::Error for FormatError {}

const HEADER_LEN: usize = 23;

pub fn decode(data: &[u8]) -> Result<FontData, FormatError> {
    if data.len() < HEADER_LEN {
        return Err(FormatError::Truncated("header"));
    }
    let m0 = data[2];
    let m1 = data[3];
    let bits = FieldBits {
        w: data[4],
        h: data[5],
        x: data[6],
        y: data[7],
        d: data[8],
    };
    let unicode_offset = u16::from_be_bytes([data[21], data[22]]) as usize;

    let mut glyphs = Vec::new();
    let body = &data[HEADER_LEN..];

    // ASCII records.
    let mut pos = 0;
    loop {
        let &encoding = body
            .get(pos)
            .ok_or(FormatError::Truncated("ascii record"))?;
        let &len = body
            .get(pos + 1)
            .ok_or(FormatError::Truncated("ascii record length"))?;
        if len == 0 {
            break;
        }
        let payload = body
            .get(pos + 2..pos + len as usize)
            .ok_or(FormatError::Truncated("ascii glyph payload"))?;
        glyphs.push(decode_glyph(u32::from(encoding), payload, m0, m1, &bits));
        pos += len as usize;
    }

    // Unicode section: skip the jump table via its first entry, then walk records.
    if unicode_offset != 0 && unicode_offset < body.len() {
        let section = &body[unicode_offset..];
        // The first jump-table entry's distance skips the whole table, so it
        // doubles as the table length.
        let table_len = section
            .get(0..2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]) as usize)
            .ok_or(FormatError::Truncated("unicode jump table"))?;
        let mut pos = table_len;
        loop {
            let enc_bytes = section
                .get(pos..pos + 2)
                .ok_or(FormatError::Truncated("unicode record"))?;
            let encoding = u16::from_be_bytes([enc_bytes[0], enc_bytes[1]]);
            if encoding == 0 {
                break;
            }
            let &len = section
                .get(pos + 2)
                .ok_or(FormatError::Truncated("unicode record length"))?;
            if len == 0 {
                return Err(FormatError::BadStructure("zero-length unicode record"));
            }
            let payload = section
                .get(pos + 3..pos + len as usize)
                .ok_or(FormatError::Truncated("unicode glyph payload"))?;
            glyphs.push(decode_glyph(u32::from(encoding), payload, m0, m1, &bits));
            pos += len as usize;
        }
    }

    Ok(FontData {
        bbx_mode: data[1],
        m0,
        m1,
        ascent: data[13] as i8,
        descent: data[14] as i8,
        ascent_para: data[15] as i8,
        descent_para: data[16] as i8,
        glyphs,
    })
}

pub fn encode(font: &FontData) -> Result<Vec<u8>, FormatError> {
    let mut glyphs = font.glyphs.clone();
    glyphs.sort_by_key(|g| g.encoding);

    let bits = FieldBits::fit(&glyphs)?;

    // Font bounding box over all glyphs, in bdfconv's convention.
    let bbx_w = glyphs.iter().map(|g| g.width).max().unwrap_or(0);
    let bbx_h = glyphs.iter().map(|g| g.height).max().unwrap_or(0);
    let bbx_x = glyphs.iter().map(|g| g.x_off).min().unwrap_or(0);
    let bbx_y = glyphs.iter().map(|g| g.y_off).min().unwrap_or(0);

    let mut ascii = Vec::new();
    let mut offset_upper_a = 0u16;
    let mut offset_lower_a = 0u16;
    let mut unicode = Vec::new();
    let mut unicode_encodings = Vec::new();

    for glyph in &glyphs {
        let payload = encode_glyph(glyph, font.m0, font.m1, &bits)?;
        if glyph.encoding <= 255 {
            let record_len = payload.len() + 2;
            if record_len > 255 {
                return Err(FormatError::FieldOverflow(
                    "record length",
                    record_len as i64,
                ));
            }
            if glyph.encoding == u32::from(b'A') {
                offset_upper_a = ascii.len() as u16;
            }
            if glyph.encoding == u32::from(b'a') {
                offset_lower_a = ascii.len() as u16;
            }
            ascii.push(glyph.encoding as u8);
            ascii.push(record_len as u8);
            ascii.extend_from_slice(&payload);
        } else {
            let record_len = payload.len() + 3;
            if record_len > 255 {
                return Err(FormatError::FieldOverflow(
                    "record length",
                    record_len as i64,
                ));
            }
            let encoding = u16::try_from(glyph.encoding)
                .map_err(|_| FormatError::FieldOverflow("encoding", i64::from(glyph.encoding)))?;
            unicode.extend_from_slice(&encoding.to_be_bytes());
            unicode.push(record_len as u8);
            unicode.extend_from_slice(&payload);
            unicode_encodings.push(encoding);
        }
    }
    // ASCII terminator: a record whose length byte is zero.
    ascii.extend_from_slice(&[0, 0]);

    let unicode_offset = ascii.len();
    let mut body = ascii;
    // Single-group jump table: one entry that skips itself and covers every
    // encoding (the walk from the group start is linear; our supplement fonts
    // hold ~100 glyphs, so a search touches at most that many records).
    body.extend_from_slice(&4u16.to_be_bytes());
    body.extend_from_slice(&0xFFFFu16.to_be_bytes());
    body.extend_from_slice(&unicode);
    // Unicode terminator: a zero encoding.
    body.extend_from_slice(&[0, 0]);

    let unicode_offset = u16::try_from(unicode_offset)
        .map_err(|_| FormatError::FieldOverflow("unicode offset", 0))?;

    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.push(glyphs.len().min(255) as u8);
    out.push(font.bbx_mode);
    out.push(font.m0);
    out.push(font.m1);
    out.push(bits.w);
    out.push(bits.h);
    out.push(bits.x);
    out.push(bits.y);
    out.push(bits.d);
    out.push(bbx_w);
    out.push(bbx_h);
    out.push(bbx_x as u8);
    out.push(bbx_y as u8);
    out.push(font.ascent as u8);
    out.push(font.descent as u8);
    out.push(font.ascent_para as u8);
    out.push(font.descent_para as u8);
    out.extend_from_slice(&offset_upper_a.to_be_bytes());
    out.extend_from_slice(&offset_lower_a.to_be_bytes());
    out.extend_from_slice(&unicode_offset.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Pick the `(m0, m1)` run-bit widths that encode `glyphs` smallest. The pair
/// is a whole-font constant, so this brute-forces the small search space.
pub fn best_run_bits(glyphs: &[Glyph]) -> (u8, u8) {
    let bits = match FieldBits::fit(glyphs) {
        Ok(b) => b,
        Err(_) => return (3, 3),
    };
    let mut best = (3u8, 3u8, usize::MAX);
    for m0 in 1..=7u8 {
        for m1 in 1..=7u8 {
            let total: usize = glyphs
                .iter()
                .filter_map(|g| encode_glyph(g, m0, m1, &bits).ok())
                .map(|p| p.len())
                .sum();
            if total < best.2 {
                best = (m0, m1, total);
            }
        }
    }
    (best.0, best.1)
}

/// Per-glyph field bit widths (header bytes 4..=8).
struct FieldBits {
    w: u8,
    h: u8,
    x: u8,
    y: u8,
    d: u8,
}

impl FieldBits {
    fn fit(glyphs: &[Glyph]) -> Result<Self, FormatError> {
        let unsigned = |max: u8| -> u8 { (8 - max.leading_zeros() as u8).max(1) };
        let signed = |min: i8, max: i8| -> Result<u8, FormatError> {
            for bits in 1..=8u8 {
                let lo = -(1i16 << (bits - 1));
                let hi = (1i16 << (bits - 1)) - 1;
                if i16::from(min) >= lo && i16::from(max) <= hi {
                    return Ok(bits);
                }
            }
            Err(FormatError::FieldOverflow("signed field", i64::from(min)))
        };
        let max_w = glyphs.iter().map(|g| g.width).max().unwrap_or(0);
        let max_h = glyphs.iter().map(|g| g.height).max().unwrap_or(0);
        let (min_x, max_x) = min_max(glyphs.iter().map(|g| g.x_off));
        let (min_y, max_y) = min_max(glyphs.iter().map(|g| g.y_off));
        let (min_d, max_d) = min_max(glyphs.iter().map(|g| g.advance));
        Ok(FieldBits {
            w: unsigned(max_w),
            h: unsigned(max_h),
            x: signed(min_x, max_x)?,
            y: signed(min_y, max_y)?,
            d: signed(min_d, max_d)?,
        })
    }
}

fn min_max(values: impl Iterator<Item = i8>) -> (i8, i8) {
    values.fold((0, 0), |(lo, hi), v| (lo.min(v), hi.max(v)))
}

fn decode_glyph(encoding: u32, payload: &[u8], m0: u8, m1: u8, bits: &FieldBits) -> Glyph {
    let mut reader = BitReader::new(payload);
    let width = reader.read_unsigned(bits.w);
    let height = reader.read_unsigned(bits.h);
    let x_off = reader.read_signed(bits.x);
    let y_off = reader.read_signed(bits.y);
    let advance = reader.read_signed(bits.d);

    let total = usize::from(width) * usize::from(height);
    let mut bitmap = Vec::with_capacity(total);
    // Run-length pairs; a stream may legally end before the box is full (the
    // remaining pixels are background), so exhaustion pads with zeros.
    while bitmap.len() < total && !reader.exhausted() {
        let zeros = reader.read_unsigned(m0);
        let ones = reader.read_unsigned(m1);
        if zeros == 0 && ones == 0 {
            break;
        }
        loop {
            bitmap.extend(std::iter::repeat_n(false, usize::from(zeros)));
            bitmap.extend(std::iter::repeat_n(true, usize::from(ones)));
            if reader.exhausted() || reader.read_unsigned(1) == 0 {
                break;
            }
        }
    }
    bitmap.resize(total, false);
    bitmap.truncate(total);

    Glyph {
        encoding,
        width,
        height,
        x_off,
        y_off,
        advance,
        bitmap,
    }
}

fn encode_glyph(glyph: &Glyph, m0: u8, m1: u8, bits: &FieldBits) -> Result<Vec<u8>, FormatError> {
    debug_assert_eq!(
        glyph.bitmap.len(),
        usize::from(glyph.width) * usize::from(glyph.height)
    );
    let mut writer = BitWriter::new();
    writer.write_unsigned(u32::from(glyph.width), bits.w, "width")?;
    writer.write_unsigned(u32::from(glyph.height), bits.h, "height")?;
    writer.write_signed(glyph.x_off, bits.x, "x offset")?;
    writer.write_signed(glyph.y_off, bits.y, "y offset")?;
    writer.write_signed(glyph.advance, bits.d, "advance")?;

    // Collect (zero-run, one-run) pairs, splitting runs that exceed the field
    // maxima. A (0, 0) pair would wedge the renderer, so it is never emitted.
    let max0 = (1u32 << m0) - 1;
    let max1 = (1u32 << m1) - 1;
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let mut pos = 0;
    let pixels = &glyph.bitmap;
    while pos < pixels.len() {
        let mut zeros = 0u32;
        while pos < pixels.len() && !pixels[pos] {
            zeros += 1;
            pos += 1;
        }
        let mut ones = 0u32;
        while pos < pixels.len() && pixels[pos] {
            ones += 1;
            pos += 1;
        }
        while zeros > max0 {
            pairs.push((max0, 0));
            zeros -= max0;
        }
        while ones > max1 {
            pairs.push((zeros, max1));
            ones -= max1;
            zeros = 0;
        }
        if zeros > 0 || ones > 0 {
            pairs.push((zeros, ones));
        }
    }

    // Emit with repeat compression: k identical consecutive pairs cost the
    // pair bits once plus k repeat bits.
    let mut i = 0;
    while i < pairs.len() {
        let pair = pairs[i];
        let mut count = 1;
        while i + count < pairs.len() && pairs[i + count] == pair {
            count += 1;
        }
        writer.write_unsigned(pair.0, m0, "zero run")?;
        writer.write_unsigned(pair.1, m1, "one run")?;
        for _ in 1..count {
            writer.write_unsigned(1, 1, "repeat bit")?;
        }
        writer.write_unsigned(0, 1, "repeat bit")?;
        i += count;
    }

    Ok(writer.finish())
}

/// LSB-first bit reader, mirroring the `u8g2-fonts` crate's `read_unsigned`.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit: 0,
        }
    }

    fn exhausted(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn read_unsigned(&mut self, bits: u8) -> u8 {
        let mut value = 0u16;
        for i in 0..bits {
            let byte = self.data.get(self.pos).copied().unwrap_or(0);
            let bit = (byte >> self.bit) & 1;
            value |= u16::from(bit) << i;
            self.bit += 1;
            if self.bit == 8 {
                self.bit = 0;
                self.pos += 1;
            }
        }
        value as u8
    }

    fn read_signed(&mut self, bits: u8) -> i8 {
        (self.read_unsigned(bits) as i8).wrapping_sub(1 << (bits - 1))
    }
}

/// LSB-first bit writer, the inverse of [`BitReader`].
struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    nbits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            acc: 0,
            nbits: 0,
        }
    }

    fn write_unsigned(
        &mut self,
        value: u32,
        bits: u8,
        what: &'static str,
    ) -> Result<(), FormatError> {
        if bits < 8 && value >= (1 << bits) {
            return Err(FormatError::FieldOverflow(what, i64::from(value)));
        }
        self.acc |= value << self.nbits;
        self.nbits += bits;
        while self.nbits >= 8 {
            self.out.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.nbits -= 8;
        }
        Ok(())
    }

    fn write_signed(&mut self, value: i8, bits: u8, what: &'static str) -> Result<(), FormatError> {
        let stored = i16::from(value) + (1 << (bits - 1));
        if stored < 0 || stored >= (1 << bits) {
            return Err(FormatError::FieldOverflow(what, i64::from(value)));
        }
        self.write_unsigned(stored as u32, bits, what)
    }

    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.out.push((self.acc & 0xFF) as u8);
        }
        self.out
    }
}

/// The 23-byte header of an existing font, for cloning a Luxi face's vertical
/// metrics into its supplement.
pub struct HeaderMetrics {
    pub ascent: i8,
    pub descent: i8,
    pub ascent_para: i8,
    pub descent_para: i8,
}

pub fn header_metrics(data: &[u8]) -> Result<HeaderMetrics, FormatError> {
    if data.len() < HEADER_LEN {
        return Err(FormatError::Truncated("header"));
    }
    Ok(HeaderMetrics {
        ascent: data[13] as i8,
        descent: data[14] as i8,
        ascent_para: data[15] as i8,
        descent_para: data[16] as i8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyph(encoding: u32, width: u8, height: u8, pattern: &[u8]) -> Glyph {
        let bitmap: Vec<bool> = pattern.iter().map(|&b| b != 0).collect();
        assert_eq!(bitmap.len(), usize::from(width) * usize::from(height));
        Glyph {
            encoding,
            width,
            height,
            x_off: 1,
            y_off: -2,
            advance: width as i8 + 2,
            bitmap,
        }
    }

    #[test]
    fn encode_decode_round_trips_ascii_and_unicode_glyphs() {
        let font = FontData {
            bbx_mode: 0,
            m0: 3,
            m1: 2,
            ascent: 13,
            descent: -3,
            ascent_para: 13,
            descent_para: -3,
            glyphs: vec![
                glyph(b'A'.into(), 3, 3, &[0, 1, 0, 1, 0, 1, 1, 1, 1]),
                glyph(b'a'.into(), 2, 2, &[1, 1, 1, 0]),
                glyph(0x2014, 4, 1, &[1, 1, 1, 1]),
                glyph(0x03B1, 3, 2, &[1, 0, 1, 0, 1, 0]),
            ],
        };
        let encoded = encode(&font).unwrap();
        let decoded = decode(&encoded).unwrap();
        // The encoder lays glyphs out sorted by encoding.
        let mut expected = font.glyphs.clone();
        expected.sort_by_key(|g| g.encoding);
        assert_eq!(decoded.glyphs, expected);
        assert_eq!(decoded.ascent, font.ascent);
        assert_eq!(decoded.descent, font.descent);
    }

    #[test]
    fn encode_handles_empty_bitmap_spacing_glyphs() {
        let font = FontData {
            bbx_mode: 0,
            m0: 3,
            m1: 3,
            ascent: 13,
            descent: -3,
            ascent_para: 13,
            descent_para: -3,
            glyphs: vec![Glyph {
                encoding: 0x2009, // thin space
                width: 0,
                height: 0,
                x_off: 0,
                y_off: 0,
                advance: 3,
                bitmap: Vec::new(),
            }],
        };
        let decoded = decode(&encode(&font).unwrap()).unwrap();
        assert_eq!(decoded.glyphs, font.glyphs);
    }

    #[test]
    fn encode_splits_runs_longer_than_the_field_maximum() {
        // A 20px-wide solid row overflows a 3-bit one-run field (max 7).
        let font = FontData {
            bbx_mode: 0,
            m0: 3,
            m1: 3,
            ascent: 13,
            descent: -3,
            ascent_para: 13,
            descent_para: -3,
            glyphs: vec![glyph(0x2014, 20, 2, &[1; 40])],
        };
        let decoded = decode(&encode(&font).unwrap()).unwrap();
        assert_eq!(decoded.glyphs, font.glyphs);
    }

    #[test]
    fn best_run_bits_returns_a_valid_small_encoding() {
        let glyphs = vec![
            glyph(0x2014, 12, 1, &[1; 12]),
            glyph(0x03B1, 3, 2, &[1, 0, 1, 0, 1, 0]),
        ];
        let (m0, m1) = best_run_bits(&glyphs);
        assert!((1..=7).contains(&m0));
        assert!((1..=7).contains(&m1));
        let font = FontData {
            bbx_mode: 0,
            m0,
            m1,
            ascent: 13,
            descent: -3,
            ascent_para: 13,
            descent_para: -3,
            glyphs: glyphs.clone(),
        };
        let mut expected = glyphs;
        expected.sort_by_key(|g| g.encoding);
        assert_eq!(decode(&encode(&font).unwrap()).unwrap().glyphs, expected);
    }
}
