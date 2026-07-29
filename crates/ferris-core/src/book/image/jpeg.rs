//! Streaming sequential/progressive JPEG → luminance rows, feeding the shared
//! [`GrayWriter`].
//!
//! Purpose-built for the e-ink pipeline, which only ever needs *luminance*:
//! every component is entropy-decoded (the bitstream demands it), but only the
//! first — Y — is dequantised, inverse-transformed and kept; chroma blocks are
//! discarded undecoded past the Huffman stage. That, plus emitting rows one
//! MCU-row at a time, bounds scratch to one MCU-row of luma (≤ 32 KB at the
//! [`MAX_SRC_WIDTH`] cap) regardless of image size — no third-party decoder
//! offers that on a 256 KB heap.
//!
//! Supported: baseline/extended-sequential/progressive Huffman
//! (SOF0/SOF1/SOF2), 8-bit,
//! 1 or 3 components, sampling factors 1–2 with Y at the maximum (covers
//! 4:4:4, 4:2:2, 4:2:0 and grayscale — every JPEG in the corpus), restart
//! intervals. Progressive coefficients spill to bounded disk scratch rather
//! than occupying the device heap. Arithmetic coding, hierarchical JPEG and
//! CMYK are [`ImageError::Unsupported`].

mod progressive;

use alloc::boxed::Box;
use alloc::vec::Vec;

use ferris_hal::Storage;

use super::{ByteReader, GrayWriter, ImageError, MAX_SRC_WIDTH};

/// Decode the JPEG in `reader` (positioned at its first byte, the SOI marker),
/// streaming the dithered result to the `.fim` file at `path`; returns the
/// stored size.
pub(super) fn begin(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
) -> Result<JpegBuild, ImageError> {
    if (reader.byte(storage)?, reader.byte(storage)?) != (0xFF, 0xD8) {
        return Err(ImageError::Corrupt);
    }
    let mut decoder = Decoder::default();
    let mut progressive = false;
    loop {
        let marker = next_marker(reader, storage)?;
        match marker {
            // SOF0 (baseline) / SOF1 (extended sequential, same entropy coding).
            0xC0 | 0xC1 => decoder.read_frame(reader, storage)?,
            0xC2 => {
                decoder.read_frame(reader, storage)?;
                progressive = true;
            }
            // Every other SOF: lossless, arithmetic, hierarchical.
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return Err(ImageError::Unsupported),
            0xC4 => decoder.read_huffman(reader, storage)?,
            0xDB => decoder.read_quant(reader, storage)?,
            0xDD => decoder.read_restart_interval(reader, storage)?,
            0xDA => {
                let kind = if progressive {
                    Kind::Progressive(progressive::begin(
                        decoder, reader, storage, max_width, path,
                    )?)
                } else {
                    Kind::Sequential(decoder.into_build(reader, storage, max_width, path)?)
                };
                return Ok(JpegBuild { kind });
            }
            0xD9 => return Err(ImageError::Corrupt), // EOI before any scan
            // APPn / COM / anything else with a length: skip.
            _ => {
                let len = reader.be16(storage)?;
                if len < 2 {
                    return Err(ImageError::Corrupt);
                }
                reader.skip(storage, u64::from(len) - 2)?;
            }
        }
    }
}

/// The source dimensions from the JPEG headers alone (validating frame type
/// and sampling exactly as the full decode would, but building no tables) —
/// the light probe behind [`super::probe_dims`].
pub(super) fn probe(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
) -> Result<(usize, usize), ImageError> {
    if (reader.byte(storage)?, reader.byte(storage)?) != (0xFF, 0xD8) {
        return Err(ImageError::Corrupt);
    }
    let mut decoder = Decoder::default();
    loop {
        let marker = next_marker(reader, storage)?;
        match marker {
            0xC0..=0xC2 => {
                decoder.read_frame(reader, storage)?;
                return Ok((decoder.width, decoder.height));
            }
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return Err(ImageError::Unsupported),
            0xD9 => return Err(ImageError::Corrupt), // EOI before any frame
            // Tables and APPn/COM alike: skip by length (no tables built).
            _ => {
                let len = reader.be16(storage)?;
                if len < 2 {
                    return Err(ImageError::Corrupt);
                }
                reader.skip(storage, u64::from(len) - 2)?;
            }
        }
    }
}

/// A JPEG decode in progress — headers and scan setup parsed, the entropy
/// decode resumable one MCU row at a time (see [`super::ImageBuild`]).
///
/// `pub(crate)` (not `pub(super)`) only so the [`InflatePool`] can hold a
/// warmed spare box of one: the Huffman/quant tables ride inline (~4.4 KB),
/// so this box is the decode trough's largest per-image allocation, and
/// pooling it keeps every job start off the fragmented heap.
///
/// [`InflatePool`]: crate::book::inflate::InflatePool
pub(crate) struct JpegBuild {
    kind: Kind,
}

#[allow(clippy::large_enum_variant)] // Sequential stays inline in the warmed box: no trough allocation.
enum Kind {
    Empty,
    Sequential(SequentialBuild),
    Progressive(Box<progressive::ProgressiveBuild>),
}

struct SequentialBuild {
    dec: Decoder,
    bits: BitReader,
    writer: GrayWriter,
    /// One MCU-row of luma, at the MCU-padded width.
    luma: Vec<u8>,
    mcu_w: usize,
    mcu_h: usize,
    mcus_x: usize,
    mcus_y: usize,
    padded_w: usize,
    /// The next MCU row to decode.
    my: usize,
    /// MCUs decoded since the last restart marker.
    mcu_count: u32,
    single: bool,
    done: bool,
}

impl JpegBuild {
    /// A build holding no image — the placeholder inside a warmed, pooled box
    /// (see the type docs). Allocates nothing beyond the box itself; a real
    /// [`begin`] overwrites it in place, reusing the box storage. Never
    /// stepped: `done` is set so a stray step is a no-op.
    pub(crate) fn empty() -> Self {
        Self { kind: Kind::Empty }
    }

    /// The stored (scaled) dimensions the pass will produce.
    #[cfg(test)]
    pub(super) fn dims(&self) -> (u16, u16) {
        match &self.kind {
            Kind::Sequential(build) => build.writer.dims(),
            Kind::Progressive(build) => build.dims(),
            Kind::Empty => (0, 0),
        }
    }

    /// Decode one MCU row (entropy decode every component, inverse-transform
    /// the luma blocks, emit the rows). `Ok(false)` when the image is complete
    /// and its `.fim` finished.
    pub(super) fn step(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        match &mut self.kind {
            Kind::Sequential(build) => build.step(reader, storage),
            Kind::Progressive(build) => {
                let result = match build.prepare_io(storage) {
                    Ok(true) => Ok(true),
                    Ok(false) => build.step(reader, storage),
                    Err(error) => Err(error),
                };
                if result.is_err() {
                    build.cleanup(storage);
                }
                result
            }
            Kind::Empty => Ok(false),
        }
    }
}

impl SequentialBuild {
    #[inline(never)]
    fn step(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        if self.done {
            return Ok(false);
        }
        let mut block = [0i32; 64];
        for mx in 0..self.mcus_x {
            if self.dec.restart_interval > 0 && self.mcu_count == self.dec.restart_interval {
                self.bits.restart(reader, storage)?;
                for c in &mut self.dec.components {
                    c.dc_pred = 0;
                }
                self.mcu_count = 0;
            }
            self.mcu_count += 1;
            for ci in 0..self.dec.components.len() {
                let comp = self
                    .dec
                    .components
                    .get(ci)
                    .copied()
                    .ok_or(ImageError::Corrupt)?;
                let (bh, bv) = if self.single {
                    (1, 1)
                } else {
                    (comp.h, comp.v)
                };
                let mut pred = comp.dc_pred;
                for by in 0..bv {
                    for bx in 0..bh {
                        let dc = self
                            .dec
                            .dc_tables
                            .get(comp.dc_tab)
                            .and_then(|t| t.as_ref())
                            .ok_or(ImageError::Corrupt)?;
                        let ac = self
                            .dec
                            .ac_tables
                            .get(comp.ac_tab)
                            .and_then(|t| t.as_ref())
                            .ok_or(ImageError::Corrupt)?;
                        let quant = self.dec.quant.get(comp.tq).ok_or(ImageError::Corrupt)?;
                        decode_block(
                            reader,
                            storage,
                            &mut self.bits,
                            dc,
                            ac,
                            quant,
                            &mut pred,
                            &mut block,
                            ci == 0,
                        )?;
                        if ci == 0 {
                            idct_into(
                                &block,
                                &mut self.luma,
                                self.padded_w,
                                mx * self.mcu_w + bx * 8,
                                by * 8,
                            );
                        }
                    }
                }
                if let Some(slot) = self.dec.components.get_mut(ci) {
                    slot.dc_pred = pred;
                }
            }
        }
        // Emit this MCU-row's real rows (the writer clips past `height`).
        for row in 0..self.mcu_h {
            let start = row * self.padded_w;
            let slice = self
                .luma
                .get(start..start + self.dec.width)
                .ok_or(ImageError::Corrupt)?;
            self.writer.push_row(slice, storage)?;
        }
        self.my += 1;
        if self.my >= self.mcus_y || self.writer.complete() {
            self.writer.finish(storage)?;
            self.done = true;
            return Ok(false);
        }
        Ok(true)
    }
}

/// Advance to the next marker code (the byte after `0xFF`, fill bytes
/// skipped).
fn next_marker(reader: &mut ByteReader, storage: &mut dyn Storage) -> Result<u8, ImageError> {
    // Tolerate stray non-FF bytes between segments (some encoders pad).
    let mut guard = 0u32;
    loop {
        let mut byte = reader.byte(storage)?;
        while byte != 0xFF {
            guard += 1;
            if guard > 64 {
                return Err(ImageError::Corrupt);
            }
            byte = reader.byte(storage)?;
        }
        let mut code = reader.byte(storage)?;
        while code == 0xFF {
            code = reader.byte(storage)?; // fill bytes
        }
        if code != 0x00 {
            return Ok(code);
        }
        // FF 00 outside a scan: stuffed data where none belongs — keep looking.
    }
}

/// One frame component (Y, Cb or Cr).
#[derive(Clone, Copy, Default)]
struct Component {
    /// Component selector from the frame header.
    id: u8,
    /// Horizontal / vertical sampling factors (1–2).
    h: usize,
    v: usize,
    /// Quantisation table selector.
    tq: usize,
    /// Entropy table selectors, set by the scan header.
    dc_tab: usize,
    ac_tab: usize,
    /// DC predictor across blocks.
    dc_pred: i32,
}

struct Decoder {
    width: usize,
    height: usize,
    components: Vec<Component>,
    quant: [[u16; 64]; 4],
    dc_tables: [Option<HuffTable>; 4],
    ac_tables: [Option<HuffTable>; 4],
    restart_interval: u32,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            components: Vec::new(),
            quant: [[0; 64]; 4],
            dc_tables: [None, None, None, None],
            ac_tables: [None, None, None, None],
            restart_interval: 0,
        }
    }
}

impl Decoder {
    fn read_frame(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        let _len = reader.be16(storage)?;
        let precision = reader.byte(storage)?;
        if precision != 8 {
            return Err(ImageError::Unsupported);
        }
        self.height = reader.be16(storage)? as usize;
        self.width = reader.be16(storage)? as usize;
        if self.height == 0 {
            // Height deferred to a DNL marker — never produced by real book
            // tooling.
            return Err(ImageError::Unsupported);
        }
        if self.width == 0 {
            return Err(ImageError::Corrupt);
        }
        if self.width > MAX_SRC_WIDTH {
            return Err(ImageError::TooLarge);
        }
        let count = reader.byte(storage)? as usize;
        if !matches!(count, 1 | 3) {
            return Err(ImageError::Unsupported); // CMYK etc.
        }
        self.components.clear();
        self.components
            .try_reserve_exact(count)
            .map_err(|_| ImageError::OutOfMemory)?;
        for _ in 0..count {
            let id = reader.byte(storage)?;
            if self.components.iter().any(|component| component.id == id) {
                return Err(ImageError::Corrupt);
            }
            let hv = reader.byte(storage)?;
            let tq = reader.byte(storage)? as usize;
            let (h, v) = ((hv >> 4) as usize, (hv & 0xF) as usize);
            if !(1..=2).contains(&h) || !(1..=2).contains(&v) || tq > 3 {
                return Err(ImageError::Unsupported);
            }
            self.components.push(Component {
                id,
                h,
                v,
                tq,
                ..Component::default()
            });
        }
        // Luma-only decode places component 0's blocks directly; that only
        // covers the frame if Y carries the maximum sampling factors.
        let hmax = self.components.iter().map(|c| c.h).max().unwrap_or(1);
        let vmax = self.components.iter().map(|c| c.v).max().unwrap_or(1);
        match self.components.first() {
            Some(y) if y.h == hmax && y.v == vmax => Ok(()),
            _ => Err(ImageError::Unsupported),
        }
    }

    fn read_quant(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        let mut left = i64::from(reader.be16(storage)?) - 2;
        while left > 0 {
            let pq_tq = reader.byte(storage)?;
            let (pq, tq) = ((pq_tq >> 4) as usize, (pq_tq & 0xF) as usize);
            if pq > 1 || tq > 3 {
                return Err(ImageError::Corrupt);
            }
            let table = self.quant.get_mut(tq).ok_or(ImageError::Corrupt)?;
            for slot in table.iter_mut() {
                *slot = if pq == 1 {
                    reader.be16(storage)?
                } else {
                    u16::from(reader.byte(storage)?)
                };
            }
            left -= 1 + 64 * (1 + pq as i64);
        }
        Ok(())
    }

    fn read_huffman(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        let mut left = i64::from(reader.be16(storage)?) - 2;
        while left > 0 {
            let tc_th = reader.byte(storage)?;
            let (tc, th) = ((tc_th >> 4) as usize, (tc_th & 0xF) as usize);
            if tc > 1 || th > 3 {
                return Err(ImageError::Corrupt);
            }
            let mut counts = [0u8; 16];
            reader.exact(storage, &mut counts)?;
            let total: usize = counts.iter().map(|&c| c as usize).sum();
            if total > 256 {
                return Err(ImageError::Corrupt);
            }
            let mut symbols = [0u8; 256];
            let dst = symbols.get_mut(..total).ok_or(ImageError::Corrupt)?;
            reader.exact(storage, dst)?;
            let table = HuffTable::build(&counts, &symbols)?;
            let slot = if tc == 0 {
                self.dc_tables.get_mut(th)
            } else {
                self.ac_tables.get_mut(th)
            };
            *slot.ok_or(ImageError::Corrupt)? = Some(table);
            left -= 1 + 16 + total as i64;
        }
        Ok(())
    }

    fn read_restart_interval(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        let len = reader.be16(storage)?;
        if len != 4 {
            return Err(ImageError::Corrupt);
        }
        self.restart_interval = u32::from(reader.be16(storage)?);
        Ok(())
    }

    /// Parse the (single, baseline) scan header and set up the resumable
    /// entropy-decode pass.
    fn into_build(
        mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
        max_width: u32,
        path: &str,
    ) -> Result<SequentialBuild, ImageError> {
        if self.width == 0 || self.components.is_empty() {
            return Err(ImageError::Corrupt); // SOS before SOF
        }
        let _len = reader.be16(storage)?;
        let ns = reader.byte(storage)? as usize;
        // Baseline books use one interleaved scan covering every component; a
        // sequential multi-scan file would need all scans buffered.
        if ns != self.components.len() {
            return Err(ImageError::Unsupported);
        }
        // The n-th scan component is the n-th frame component in every real
        // baseline file (and ns == component count is enforced above), so the
        // selectors map positionally.
        for i in 0..ns {
            let cs = reader.byte(storage)?;
            let tabs = reader.byte(storage)?;
            let slot = self.components.get_mut(i).ok_or(ImageError::Corrupt)?;
            if slot.id != cs {
                return Err(ImageError::Unsupported);
            }
            slot.dc_tab = (tabs >> 4) as usize;
            slot.ac_tab = (tabs & 0xF) as usize;
            slot.dc_pred = 0;
            if slot.dc_tab > 3 || slot.ac_tab > 3 {
                return Err(ImageError::Corrupt);
            }
        }
        reader.skip(storage, 3)?; // Ss, Se, Ah/Al — fixed in baseline

        let y = self
            .components
            .first()
            .copied()
            .ok_or(ImageError::Corrupt)?;
        // A single-component scan is non-interleaved: the MCU is one block.
        let single = self.components.len() == 1;
        let (mcu_w, mcu_h) = if single { (8, 8) } else { (8 * y.h, 8 * y.v) };
        let mcus_x = self.width.div_ceil(mcu_w);
        let mcus_y = self.height.div_ceil(mcu_h);

        let writer = GrayWriter::new(self.width, self.height, max_width, path)?;
        // One MCU-row of luma, at the MCU-padded width.
        let padded_w = mcus_x * mcu_w;
        let mut luma = Vec::new();
        crate::book::inflate::mark(10);
        luma.try_reserve_exact(padded_w * mcu_h)
            .map_err(|_| ImageError::OutOfMemory)?;
        luma.resize(padded_w * mcu_h, 0);

        Ok(SequentialBuild {
            dec: self,
            bits: BitReader::new(),
            writer,
            luma,
            mcu_w,
            mcu_h,
            mcus_x,
            mcus_y,
            padded_w,
            my: 0,
            mcu_count: 0,
            single,
            done: false,
        })
    }
}

/// Decode one 8×8 block: DC diff + AC run-lengths, dequantised into natural
/// order. For chroma (`keep == false`) coefficients are decoded and dropped
/// without dequant/zigzag work.
#[allow(clippy::too_many_arguments)]
fn decode_block(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    bits: &mut BitReader,
    dc: &HuffTable,
    ac: &HuffTable,
    quant: &[u16; 64],
    pred: &mut i32,
    out: &mut [i32; 64],
    keep: bool,
) -> Result<(), ImageError> {
    if keep {
        out.fill(0);
    }
    let s = dc.decode(reader, storage, bits)?;
    if s > 15 {
        return Err(ImageError::Corrupt);
    }
    let diff = if s == 0 {
        0
    } else {
        extend(bits.receive(reader, storage, s)?, s)
    };
    *pred = pred.wrapping_add(diff);
    if keep {
        let q = i32::from(quant.first().copied().unwrap_or(1));
        if let Some(slot) = out.first_mut() {
            *slot = *pred * q;
        }
    }
    let mut k = 1usize;
    while k < 64 {
        let rs = ac.decode(reader, storage, bits)?;
        let (run, size) = ((rs >> 4) as usize, rs & 0xF);
        if size == 0 {
            if run == 15 {
                k += 16; // ZRL: sixteen zeros
                continue;
            }
            break; // EOB
        }
        k += run;
        if k > 63 {
            return Err(ImageError::Corrupt);
        }
        let value = extend(bits.receive(reader, storage, size)?, size);
        if keep {
            let natural = ZIGZAG.get(k).copied().unwrap_or(0) as usize;
            let q = i32::from(quant.get(k).copied().unwrap_or(1));
            if let Some(slot) = out.get_mut(natural) {
                *slot = value * q;
            }
        }
        k += 1;
    }
    Ok(())
}

/// JPEG `EXTEND`: map an `s`-bit magnitude to its signed value.
fn extend(v: u32, s: u8) -> i32 {
    let vt = 1i32 << (s - 1);
    if (v as i32) < vt {
        v as i32 - (1i32 << s) + 1
    } else {
        v as i32
    }
}

/// Zigzag scan order → natural (row-major) index.
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// 1-D IDCT basis, `T[u][x] = round(2048·C(u)·cos((2x+1)uπ/16))`, `C(0)=1/√2`.
/// Two passes accumulate `2048² · 4 · s(x,y)`, so the final shift is 24 bits
/// (11 after pass one, 13 after pass two).
const IDCT: [[i32; 8]; 8] = [
    [1448, 1448, 1448, 1448, 1448, 1448, 1448, 1448],
    [2009, 1703, 1138, 400, -400, -1138, -1703, -2009],
    [1892, 784, -784, -1892, -1892, -784, 784, 1892],
    [1703, -400, -2009, -1138, 1138, 2009, 400, -1703],
    [1448, -1448, -1448, 1448, 1448, -1448, -1448, 1448],
    [1138, -2009, 400, 1703, -1703, -400, 2009, -1138],
    [784, -1892, 1892, -784, -784, 1892, -1892, 784],
    [400, -1138, 1703, -2009, 2009, -1703, 1138, -400],
];

/// Inverse-transform a dequantised block and write its 8×8 samples (+128,
/// clamped) into the luma buffer at `(x0, y0)`.
fn idct_into(block: &[i32; 64], luma: &mut [u8], stride: usize, x0: usize, y0: usize) {
    // Pass 1: for each column x, transform over u (vertical frequencies).
    let mut tmp = [0i32; 64];
    for x in 0..8 {
        for y in 0..8 {
            let mut sum = 0i64;
            for u in 0..8 {
                let coeff = block.get(u * 8 + x).copied().unwrap_or(0);
                let basis = IDCT.get(u).and_then(|r| r.get(y)).copied().unwrap_or(0);
                sum += i64::from(coeff) * i64::from(basis);
            }
            if let Some(slot) = tmp.get_mut(y * 8 + x) {
                *slot = (sum >> 11) as i32;
            }
        }
    }
    // Pass 2: for each row y, transform over the horizontal frequencies.
    for y in 0..8 {
        for x in 0..8 {
            let mut sum = 0i64;
            for u in 0..8 {
                let coeff = tmp.get(y * 8 + u).copied().unwrap_or(0);
                let basis = IDCT.get(u).and_then(|r| r.get(x)).copied().unwrap_or(0);
                sum += i64::from(coeff) * i64::from(basis);
            }
            let sample = ((sum >> 13) + 128).clamp(0, 255) as u8;
            let index = (y0 + y) * stride + x0 + x;
            if let Some(slot) = luma.get_mut(index) {
                *slot = sample;
            }
        }
    }
}

/// A canonical Huffman table decoded bit-by-bit against per-length max codes
/// (the classic three-array scheme; at most 16 iterations per symbol).
struct HuffTable {
    /// First code value of each length (1–16), −1 where the length is unused.
    min_code: [i32; 17],
    max_code: [i32; 17],
    /// Symbol index of each length's first code.
    val_ptr: [usize; 17],
    symbols: [u8; 256],
}

impl HuffTable {
    fn build(counts: &[u8; 16], symbols: &[u8; 256]) -> Result<Self, ImageError> {
        let mut table = HuffTable {
            min_code: [-1; 17],
            max_code: [-1; 17],
            val_ptr: [0; 17],
            symbols: *symbols,
        };
        let mut code = 0i32;
        let mut index = 0usize;
        for len in 1..=16usize {
            let count = counts.get(len - 1).copied().unwrap_or(0) as i32;
            if count > 0 {
                if let (Some(minc), Some(maxc), Some(ptr)) = (
                    table.min_code.get_mut(len),
                    table.max_code.get_mut(len),
                    table.val_ptr.get_mut(len),
                ) {
                    *minc = code;
                    *maxc = code + count - 1;
                    *ptr = index;
                }
                code += count;
                index += count as usize;
            }
            code <<= 1;
            if code > (1 << (len + 1)) {
                return Err(ImageError::Corrupt); // over-subscribed table
            }
        }
        Ok(table)
    }

    fn decode(
        &self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
        bits: &mut BitReader,
    ) -> Result<u8, ImageError> {
        let mut code = 0i32;
        for len in 1..=16usize {
            code = (code << 1) | bits.bit(reader, storage)? as i32;
            let max = self.max_code.get(len).copied().unwrap_or(-1);
            if max >= 0 && code <= max {
                let min = self.min_code.get(len).copied().unwrap_or(0);
                let ptr = self.val_ptr.get(len).copied().unwrap_or(0);
                let offset = ptr + (code - min) as usize;
                return self.symbols.get(offset).copied().ok_or(ImageError::Corrupt);
            }
        }
        Err(ImageError::Corrupt)
    }
}

/// The entropy-coded bit stream: bytes with `FF 00` unstuffing, markers
/// surfaced out-of-band (a pending marker reads as zero bits until handled,
/// which turns a truncated stream into a decode error, not a hang).
struct BitReader {
    buf: u32,
    count: u8,
    pending_marker: Option<u8>,
}

impl BitReader {
    fn new() -> Self {
        Self {
            buf: 0,
            count: 0,
            pending_marker: None,
        }
    }

    fn bit(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<u8, ImageError> {
        if self.count == 0 {
            self.fill(reader, storage)?;
        }
        self.count -= 1;
        Ok(((self.buf >> self.count) & 1) as u8)
    }

    /// Read `s` bits MSB-first (the `RECEIVE` procedure).
    fn receive(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
        s: u8,
    ) -> Result<u32, ImageError> {
        let mut value = 0u32;
        for _ in 0..s {
            value = (value << 1) | u32::from(self.bit(reader, storage)?);
        }
        Ok(value)
    }

    fn fill(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        if self.pending_marker.is_some() {
            // Reading past a marker: the scan data ran out mid-block.
            return Err(ImageError::Corrupt);
        }
        let byte = reader.byte(storage)?;
        let byte = if byte == 0xFF {
            let next = reader.byte(storage)?;
            if next == 0x00 {
                0xFF // stuffed data byte
            } else {
                self.pending_marker = Some(next);
                return Err(ImageError::Corrupt);
            }
        } else {
            byte
        };
        self.buf = u32::from(byte);
        self.count = 8;
        Ok(())
    }

    /// Consume an expected restart marker: discard partial bits, then read
    /// `FF Dn` either already pending or directly from the stream.
    fn restart(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        self.count = 0;
        let marker = match self.pending_marker.take() {
            Some(marker) => marker,
            None => {
                let mut byte = reader.byte(storage)?;
                while byte != 0xFF {
                    byte = reader.byte(storage)?; // skip to the marker
                }
                let mut code = reader.byte(storage)?;
                while code == 0xFF {
                    code = reader.byte(storage)?;
                }
                code
            }
        };
        if !(0xD0..=0xD7).contains(&marker) {
            return Err(ImageError::Corrupt);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::path::PathBuf;
    use std::vec::Vec;

    use super::super::{store, Source, FIM_HEADER};
    use super::*;
    use crate::render::GrayImage;
    use crate::test_support::MemStorage;

    fn fixture(name: &str) -> Vec<u8> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/images")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("read fixture {name}: {e}"))
    }

    /// Seed `bytes` into `storage` as a [`Source::File`] window.
    fn seeded(storage: &mut MemStorage, bytes: &[u8]) -> Source {
        storage.seed("/src.jpg", bytes);
        Source::File {
            path: "/src.jpg".into(),
            offset: 0,
            len: bytes.len() as u64,
        }
    }

    /// Decode a fixture to `((w, h), GrayImage)` through the storage-streamed
    /// pipeline.
    fn decode_fixture(name: &str, max_w: u32) -> ((u16, u16), GrayImage) {
        let mut storage = MemStorage::default();
        let source = seeded(&mut storage, &fixture(name));
        let dims = store(source, &mut storage, max_w, "/t.fim")
            .unwrap_or_else(|e| panic!("decode {name}: {e:?}"));
        let fim = storage.files.get("/t.fim").expect("written");
        let image =
            GrayImage::new(dims.0, dims.1, fim[FIM_HEADER..].to_vec()).expect("well-sized fim");
        (dims, image)
    }

    /// Mean level (×1000) over the whole image.
    fn mean_level_x1000(image: &GrayImage) -> u32 {
        let mut sum = 0u64;
        for y in 0..image.height() {
            for x in 0..image.width() {
                sum += u64::from(image.level(x, y));
            }
        }
        (sum * 1000 / (u64::from(image.width()) * u64::from(image.height()))) as u32
    }

    #[test]
    fn decodes_a_flat_white_baseline_jpeg_to_white() {
        let (dims, image) = decode_fixture("flat-white-64x48.jpg", 1000);
        assert_eq!(dims, (64, 48));
        // JPEG rounds flat white to luma ~254, which the ordered dither renders
        // as level 3 with a sparse level-2 speckle — a mean just under 3.
        assert!(
            mean_level_x1000(&image) > 2900,
            "white must decode ~level 3, got {}",
            mean_level_x1000(&image)
        );
    }

    #[test]
    fn decodes_a_flat_dark_baseline_jpeg_to_black() {
        let (_, image) = decode_fixture("flat-black-64x48.jpg", 1000);
        assert!(
            mean_level_x1000(&image) < 50,
            "black must decode ~level 0, got {}",
            mean_level_x1000(&image)
        );
    }

    #[test]
    fn decodes_a_mid_gray_jpeg_to_a_dithered_mid_tone() {
        let (_, image) = decode_fixture("flat-gray-64x48.jpg", 1000);
        assert!(image.has_gray(), "a mid tone must use the gray levels");
        let mean = mean_level_x1000(&image);
        assert!(
            (1300..=1800).contains(&mean),
            "mid gray (~128) must average ~level 1.5, got {mean}"
        );
    }

    #[test]
    fn decodes_a_gradient_monotonically() {
        // Left→right dark→bright: the mean level of each quarter must rise.
        let (_, image) = decode_fixture("gradient-h-128x32.jpg", 1000);
        let quarter_mean = |q: u16| {
            let x0 = q * image.width() / 4;
            let x1 = (q + 1) * image.width() / 4;
            let mut sum = 0u32;
            for y in 0..image.height() {
                for x in x0..x1 {
                    sum += u32::from(image.level(x, y));
                }
            }
            sum
        };
        let quarters: Vec<u32> = (0..4).map(quarter_mean).collect();
        assert!(
            quarters.windows(2).all(|w| w[0] < w[1]),
            "gradient must brighten left to right: {quarters:?}"
        );
    }

    #[test]
    fn decodes_420_and_444_and_grayscale_variants() {
        for name in [
            "gradient-420-96x64.jpg",
            "gradient-444-96x64.jpg",
            "gradient-gray-96x64.jpg",
        ] {
            let (dims, _) = decode_fixture(name, 1000);
            assert_eq!(dims, (96, 64), "{name}");
        }
        // Chroma is discarded: the 4:2:0 and 4:4:4 encodings of the same
        // source must decode to near-identical luma.
        let (_, a) = decode_fixture("gradient-420-96x64.jpg", 1000);
        let (_, b) = decode_fixture("gradient-444-96x64.jpg", 1000);
        let (ma, mb) = (mean_level_x1000(&a), mean_level_x1000(&b));
        assert!(
            ma.abs_diff(mb) < 120,
            "sampling variants differ: {ma} vs {mb}"
        );
    }

    #[test]
    fn decodes_a_restart_interval_stream() {
        let (dims, restarted) = decode_fixture("gradient-restart-96x64.jpg", 1000);
        assert_eq!(dims, (96, 64));
        // Same source as the plain gradient: restart markers must not skew it.
        let (_, plain) = decode_fixture("gradient-444-96x64.jpg", 1000);
        assert!(
            mean_level_x1000(&plain).abs_diff(mean_level_x1000(&restarted)) < 120,
            "restart markers changed the pixels"
        );
    }

    #[test]
    fn scales_down_to_the_target_width() {
        let (dims, _) = decode_fixture("gradient-h-128x32.jpg", 64);
        assert_eq!(dims, (64, 16));
    }

    #[test]
    fn decodes_a_progressive_jpeg() {
        let (dims, progressive) = decode_fixture("gradient-progressive-96x64.jpg", 1000);
        assert_eq!(dims, (96, 64));
        let (_, sequential) = decode_fixture("gradient-444-96x64.jpg", 1000);
        let (a, b) = (
            mean_level_x1000(&progressive),
            mean_level_x1000(&sequential),
        );
        assert!(a.abs_diff(b) < 120, "progressive luma differs: {a} vs {b}");
        for y in 0..progressive.height() {
            for x in 0..progressive.width() {
                assert_eq!(
                    progressive.level(x, y),
                    sequential.level(x, y),
                    "progressive coefficient mismatch at ({x}, {y})"
                );
            }
        }
        let quarter_mean = |q: u16| {
            let x0 = q * progressive.width() / 4;
            let x1 = (q + 1) * progressive.width() / 4;
            let mut sum = 0u32;
            for y in 0..progressive.height() {
                for x in x0..x1 {
                    sum += u32::from(progressive.level(x, y));
                }
            }
            sum
        };
        let quarters: Vec<u32> = (0..4).map(quarter_mean).collect();
        assert!(
            quarters.windows(2).all(|levels| levels[0] < levels[1]),
            "progressive gradient must brighten: {quarters:?}"
        );
    }

    #[test]
    fn progressive_scratch_is_allocated_before_random_writes() {
        let mut storage = MemStorage {
            reject_extending_write_at: true,
            ..MemStorage::default()
        };
        let bytes = fixture("gradient-progressive-96x64.jpg");
        let source = seeded(&mut storage, &bytes);
        assert_eq!(store(source, &mut storage, 1000, "/t.fim"), Ok((96, 64)));
        assert!(
            !storage.files.contains_key("/t.fij"),
            "completed coefficient scratch is removed: {:?}",
            storage.files.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn truncated_scan_data_is_an_error() {
        let mut bytes = fixture("gradient-444-96x64.jpg");
        bytes.truncate(bytes.len() / 2);
        let mut storage = MemStorage::default();
        let source = seeded(&mut storage, &bytes);
        assert!(store(source, &mut storage, 1000, "/t.fim").is_err());
    }

    #[test]
    fn garbage_after_soi_is_an_error() {
        let mut bytes = std::vec![0xFF, 0xD8];
        bytes.extend_from_slice(&[0x12; 200]);
        let mut storage = MemStorage::default();
        let source = seeded(&mut storage, &bytes);
        assert!(store(source, &mut storage, 1000, "/t.fim").is_err());
    }

    #[test]
    fn extend_maps_signed_magnitudes() {
        // s=3: values 0..3 are negative (-7..-4), 4..7 positive.
        assert_eq!(extend(0, 3), -7);
        assert_eq!(extend(3, 3), -4);
        assert_eq!(extend(4, 3), 4);
        assert_eq!(extend(7, 3), 7);
        assert_eq!(extend(1, 1), 1);
        assert_eq!(extend(0, 1), -1);
    }

    #[test]
    fn idct_of_a_pure_dc_block_is_flat() {
        // DC-only block: every output sample equals DC/8 + 128.
        let mut block = [0i32; 64];
        block[0] = 8 * 64; // -> +64 over the 128 bias
        let mut luma = std::vec![0u8; 64];
        idct_into(&block, &mut luma, 8, 0, 0);
        for &sample in &luma {
            assert!(
                (190..=194).contains(&sample),
                "flat DC block sample {sample}"
            );
        }
    }

    #[test]
    fn huffman_rejects_an_oversubscribed_table() {
        let mut counts = [0u8; 16];
        counts[0] = 3; // three 1-bit codes cannot exist
        assert!(HuffTable::build(&counts, &[0u8; 256]).is_err());
    }

    /// Every JPEG in the committed corpus book must decode: the real-world
    /// robustness sweep (61 images: 4:4:4 figures plus a 4:2:0 cover).
    #[test]
    fn corpus_book_jpegs_all_decode() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/books/pg30155-images.epub");
        let bytes = std::fs::read(&path).expect("read corpus epub");
        let mut checked = 0;
        let mut offset = 0usize;
        // Walk the (STORE-only) zip local headers directly — no need for the
        // archive reader here.
        while offset + 30 <= bytes.len() {
            let sig = u32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]);
            if sig != 0x0403_4b50 {
                break;
            }
            let comp_size =
                u32::from_le_bytes(bytes[offset + 18..offset + 22].try_into().unwrap()) as usize;
            let name_len =
                u16::from_le_bytes(bytes[offset + 26..offset + 28].try_into().unwrap()) as usize;
            let extra_len =
                u16::from_le_bytes(bytes[offset + 28..offset + 30].try_into().unwrap()) as usize;
            let name =
                std::str::from_utf8(&bytes[offset + 30..offset + 30 + name_len]).unwrap_or("");
            let data_start = offset + 30 + name_len + extra_len;
            if name.ends_with(".jpg") {
                let data = bytes[data_start..data_start + comp_size].to_vec();
                let mut storage = MemStorage::default();
                let source = seeded(&mut storage, &data);
                let (w, h) = store(source, &mut storage, 480, "/t.fim")
                    .unwrap_or_else(|e| panic!("corpus image {name} failed: {e:?}"));
                assert!(w > 0 && h > 0);
                checked += 1;
            }
            offset = data_start + comp_size;
        }
        assert_eq!(checked, 61, "all corpus images decoded");
    }
}
