//! Progressive JPEG entropy passes backed by a bounded coefficient scratch
//! file. Only luma coefficients are retained; chroma-only scans are skipped.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::Storage;

use super::{
    extend, idct_into, next_marker, BitReader, ByteReader, Decoder, GrayWriter, HuffTable,
    ImageError, ZIGZAG,
};

const COEFF_BYTES: usize = 2;
const BLOCK_COEFFS: usize = 64;
const BLOCK_BYTES: usize = BLOCK_COEFFS * COEFF_BYTES;
const MAX_CACHE_BYTES: usize = 16 * 1024;
const MAX_COEFF_BYTES: usize = 8 * 1024 * 1024;
const SKIP_SLICE: usize = 4096;

pub(super) fn begin(
    dec: Decoder,
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
) -> Result<Box<ProgressiveBuild>, ImageError> {
    if dec.width == 0 || dec.components.is_empty() {
        return Err(ImageError::Corrupt);
    }
    let y = dec.components.first().copied().ok_or(ImageError::Corrupt)?;
    let single = dec.components.len() == 1;
    let (mcu_w, mcu_h) = if single { (8, 8) } else { (8 * y.h, 8 * y.v) };
    let mcus_x = dec.width.div_ceil(mcu_w);
    let mcus_y = dec.height.div_ceil(mcu_h);
    let blocks_per_mcu = if single { 1 } else { y.h * y.v };
    let blocks = mcus_x
        .checked_mul(mcus_y)
        .and_then(|n| n.checked_mul(blocks_per_mcu))
        .ok_or(ImageError::TooLarge)?;
    let coeff_bytes = blocks
        .checked_mul(BLOCK_BYTES)
        .ok_or(ImageError::TooLarge)?;
    if coeff_bytes > MAX_COEFF_BYTES {
        return Err(ImageError::TooLarge);
    }

    let scratch = super::super::png::scratch_path(path, "fij")?;
    let writer = GrayWriter::new(dec.width, dec.height, max_width, path)?;
    let padded_w = mcus_x.checked_mul(mcu_w).ok_or(ImageError::TooLarge)?;
    let mut luma = bytes(padded_w.checked_mul(mcu_h).ok_or(ImageError::TooLarge)?)?;
    luma.fill(0);

    let mut build = super::super::try_boxed(ProgressiveBuild {
        dec,
        bits: BitReader::new(),
        writer,
        cache: CoeffCache::new(scratch, blocks, coeff_bytes)?,
        scan: Scan::default(),
        stage: Stage::Scan,
        mcus_x,
        mcus_y,
        mcu_w,
        mcu_h,
        padded_w,
        luma,
        render_y: 0,
        render_x: 0,
        emit_y: 0,
        saw_luma_dc: false,
    })?;
    if let Err(error) = build.read_scan(reader, storage) {
        build.cache.remove(storage);
        return Err(error);
    }
    Ok(build)
}

pub(super) struct ProgressiveBuild {
    dec: Decoder,
    bits: BitReader,
    writer: GrayWriter,
    cache: CoeffCache,
    scan: Scan,
    stage: Stage,
    mcus_x: usize,
    mcus_y: usize,
    mcu_w: usize,
    mcu_h: usize,
    padded_w: usize,
    luma: Vec<u8>,
    render_y: usize,
    render_x: usize,
    emit_y: usize,
    saw_luma_dc: bool,
}

impl ProgressiveBuild {
    #[cfg(test)]
    pub(super) fn dims(&self) -> (u16, u16) {
        self.writer.dims()
    }

    pub(super) fn cleanup(&mut self, storage: &mut dyn Storage) {
        self.cache.remove(storage);
    }

    #[inline(never)]
    pub(super) fn step(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        match self.stage {
            Stage::Scan => self.decode_slice(reader, storage),
            Stage::Skip => self.skip_slice(reader, storage),
            Stage::Headers(marker) => self.read_headers(marker, reader, storage),
            Stage::Render => self.render_slice(),
            Stage::Emit => self.emit_slice(storage),
            Stage::Cleanup => Ok(true),
            Stage::Finalize => {
                self.writer.finish(storage)?;
                self.stage = Stage::Done;
                Ok(false)
            }
            Stage::Done => Ok(false),
        }
    }

    /// Perform at most one scratch-file operation outside the entropy/IDCT
    /// call stack. The X3's SD stack has its own deep async frames; nesting
    /// those under the progressive decoder can exhaust the main stack.
    #[inline(never)]
    pub(super) fn prepare_io(&mut self, storage: &mut dyn Storage) -> Result<bool, ImageError> {
        if matches!(self.stage, Stage::Scan | Stage::Render)
            && self.cache.allocate_slice(storage)?
        {
            return Ok(true);
        }
        let needed = match self.stage {
            Stage::Scan => self.scan_luma_block(self.scan.unit)?,
            Stage::Render => self.render_luma_block()?,
            Stage::Cleanup => {
                self.cleanup(storage);
                self.stage = Stage::Finalize;
                return Ok(true);
            }
            Stage::Skip | Stage::Headers(_) | Stage::Emit | Stage::Finalize | Stage::Done => None,
        };
        let Some(index) = needed else {
            return Ok(false);
        };
        if self.cache.contains(index) {
            return Ok(false);
        }
        if self.cache.dirty {
            self.cache.flush(storage)?;
            return Ok(true);
        }
        self.cache.load(index, storage)?;
        Ok(true)
    }

    fn read_scan(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        let len = reader.be16(storage)? as usize;
        let count = reader.byte(storage)? as usize;
        if count == 0
            || count > self.dec.components.len()
            || len != 6usize.saturating_add(2 * count)
        {
            return Err(ImageError::Corrupt);
        }
        let mut components = [0usize; 3];
        for selected in 0..count {
            let id = reader.byte(storage)?;
            let tabs = reader.byte(storage)?;
            let index = self
                .dec
                .components
                .iter()
                .position(|component| component.id == id)
                .ok_or(ImageError::Corrupt)?;
            if components
                .get(..selected)
                .is_some_and(|chosen| chosen.contains(&index))
            {
                return Err(ImageError::Corrupt);
            }
            let component = self
                .dec
                .components
                .get_mut(index)
                .ok_or(ImageError::Corrupt)?;
            component.dc_tab = (tabs >> 4) as usize;
            component.ac_tab = (tabs & 0x0F) as usize;
            if component.dc_tab > 3 || component.ac_tab > 3 {
                return Err(ImageError::Corrupt);
            }
            *components.get_mut(selected).ok_or(ImageError::Corrupt)? = index;
        }
        let ss = reader.byte(storage)?;
        let se = reader.byte(storage)?;
        let approx = reader.byte(storage)?;
        let ah = approx >> 4;
        let al = approx & 0x0F;
        if ss > se
            || se > 63
            || (ss == 0) != (se == 0)
            || (ss > 0 && count != 1)
            || ah > 13
            || al > 13
            || (ah > 0 && ah != al + 1)
        {
            return Err(ImageError::Corrupt);
        }

        let hmax = self.dec.components.iter().map(|c| c.h).max().unwrap_or(1);
        let vmax = self.dec.components.iter().map(|c| c.v).max().unwrap_or(1);
        let (units_x, units_y) = if count > 1 {
            (self.mcus_x, self.mcus_y)
        } else {
            let component = self
                .dec
                .components
                .get(components[0])
                .copied()
                .ok_or(ImageError::Corrupt)?;
            (
                self.dec
                    .width
                    .checked_mul(component.h)
                    .ok_or(ImageError::TooLarge)?
                    .div_ceil(8 * hmax),
                self.dec
                    .height
                    .checked_mul(component.v)
                    .ok_or(ImageError::TooLarge)?
                    .div_ceil(8 * vmax),
            )
        };
        if units_x == 0 || units_y == 0 {
            return Err(ImageError::Corrupt);
        }
        for component in &mut self.dec.components {
            component.dc_pred = 0;
        }
        self.bits = BitReader::new();
        self.scan = Scan {
            components,
            count,
            ss,
            se,
            ah,
            al,
            units_x,
            units_y,
            unit: 0,
            restart_count: 0,
            eob_run: 0,
        };
        self.stage = if components
            .get(..count)
            .is_some_and(|selected| selected.contains(&0))
        {
            Stage::Scan
        } else {
            Stage::Skip
        };
        Ok(())
    }

    fn decode_slice(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        let total = self
            .scan
            .units_x
            .checked_mul(self.scan.units_y)
            .ok_or(ImageError::TooLarge)?;
        let end = (self.scan.unit + self.scan.units_x).min(total);
        while self.scan.unit < end {
            if self
                .scan_luma_block(self.scan.unit)?
                .is_some_and(|index| !self.cache.contains(index))
            {
                break;
            }
            if self.dec.restart_interval > 0 && self.scan.restart_count == self.dec.restart_interval
            {
                self.bits.restart(reader, storage)?;
                for component in &mut self.dec.components {
                    component.dc_pred = 0;
                }
                self.scan.restart_count = 0;
                self.scan.eob_run = 0;
            }
            self.decode_unit(reader, storage)?;
            self.scan.unit += 1;
            self.scan.restart_count += 1;
        }
        if self.scan.unit < total {
            return Ok(true);
        }
        if self.scan.ss == 0 {
            self.saw_luma_dc = true;
        }
        self.bits.count = 0;
        let marker = match self.bits.pending_marker.take() {
            Some(marker) => marker,
            None => next_marker(reader, storage)?,
        };
        self.stage = Stage::Headers(marker);
        Ok(true)
    }

    fn scan_luma_block(&self, unit: usize) -> Result<Option<usize>, ImageError> {
        let total = self
            .scan
            .units_x
            .checked_mul(self.scan.units_y)
            .ok_or(ImageError::TooLarge)?;
        if unit >= total
            || !self
                .scan
                .components
                .get(..self.scan.count)
                .is_some_and(|selected| selected.contains(&0))
        {
            return Ok(None);
        }
        if self.scan.count == 1 {
            return self.luma_block_for_single_scan(unit).map(Some);
        }
        let y = self
            .dec
            .components
            .first()
            .copied()
            .ok_or(ImageError::Corrupt)?;
        unit.checked_mul(y.h * y.v)
            .ok_or(ImageError::TooLarge)
            .map(Some)
    }

    fn decode_unit(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        if self.scan.count == 1 {
            let component_index = self.scan.components[0];
            let block_index = (component_index == 0)
                .then(|| self.luma_block_for_single_scan(self.scan.unit))
                .transpose()?;
            return self.decode_block(component_index, block_index, reader, storage);
        }

        let mcu = self.scan.unit;
        for selected in 0..self.scan.count {
            let component_index = *self
                .scan
                .components
                .get(selected)
                .ok_or(ImageError::Corrupt)?;
            let component = self
                .dec
                .components
                .get(component_index)
                .copied()
                .ok_or(ImageError::Corrupt)?;
            for by in 0..component.v {
                for bx in 0..component.h {
                    let block_index = (component_index == 0)
                        .then(|| {
                            mcu.checked_mul(component.h * component.v)
                                .and_then(|at| at.checked_add(by * component.h + bx))
                                .ok_or(ImageError::TooLarge)
                        })
                        .transpose()?;
                    self.decode_block(component_index, block_index, reader, storage)?;
                }
            }
        }
        Ok(())
    }

    fn luma_block_for_single_scan(&self, unit: usize) -> Result<usize, ImageError> {
        let y = self
            .dec
            .components
            .first()
            .copied()
            .ok_or(ImageError::Corrupt)?;
        if self.dec.components.len() == 1 {
            return Ok(unit);
        }
        let x = unit % self.scan.units_x;
        let row = unit / self.scan.units_x;
        let mcu_x = x / y.h;
        let mcu_y = row / y.v;
        mcu_y
            .checked_mul(self.mcus_x)
            .and_then(|at| at.checked_add(mcu_x))
            .and_then(|at| at.checked_mul(y.h * y.v))
            .and_then(|at| at.checked_add((row % y.v) * y.h + x % y.h))
            .ok_or(ImageError::TooLarge)
    }

    fn decode_block(
        &mut self,
        component_index: usize,
        block_index: Option<usize>,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<(), ImageError> {
        let component = self
            .dec
            .components
            .get(component_index)
            .copied()
            .ok_or(ImageError::Corrupt)?;
        let mut coefficients = match block_index {
            Some(index) => Some((index, self.cache.block(index)?)),
            None => None,
        };
        let mut pred = component.dc_pred;
        let dc = self
            .dec
            .dc_tables
            .get(component.dc_tab)
            .and_then(Option::as_ref);
        let ac = self
            .dec
            .ac_tables
            .get(component.ac_tab)
            .and_then(Option::as_ref);
        decode_progressive(
            reader,
            storage,
            &mut self.bits,
            dc,
            ac,
            &mut pred,
            self.scan.ss,
            self.scan.se,
            self.scan.ah,
            self.scan.al,
            &mut self.scan.eob_run,
            coefficients.as_mut().map(|(_, block)| block),
        )?;
        if let Some(component) = self.dec.components.get_mut(component_index) {
            component.dc_pred = pred;
        }
        if let Some((index, block)) = coefficients {
            self.cache.store(index, &block)?;
        }
        Ok(())
    }

    fn skip_slice(
        &mut self,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        for _ in 0..SKIP_SLICE {
            if reader.byte(storage)? != 0xFF {
                continue;
            }
            let mut marker = reader.byte(storage)?;
            while marker == 0xFF {
                marker = reader.byte(storage)?;
            }
            if marker == 0 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            self.stage = Stage::Headers(marker);
            return Ok(true);
        }
        Ok(true)
    }

    fn read_headers(
        &mut self,
        mut marker: u8,
        reader: &mut ByteReader,
        storage: &mut dyn Storage,
    ) -> Result<bool, ImageError> {
        loop {
            match marker {
                0xC4 => self.dec.read_huffman(reader, storage)?,
                0xDB => self.dec.read_quant(reader, storage)?,
                0xDD => self.dec.read_restart_interval(reader, storage)?,
                0xDA => {
                    self.read_scan(reader, storage)?;
                    return Ok(true);
                }
                0xD9 => {
                    if !self.saw_luma_dc {
                        return Err(ImageError::Corrupt);
                    }
                    let tq = self.dec.components.first().ok_or(ImageError::Corrupt)?.tq;
                    if self
                        .dec
                        .quant
                        .get(tq)
                        .is_none_or(|table| table.iter().all(|value| *value == 0))
                    {
                        return Err(ImageError::Corrupt);
                    }
                    self.stage = Stage::Render;
                    return Ok(true);
                }
                0x01 | 0xD0..=0xD7 => {}
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCF | 0xD8 => return Err(ImageError::Corrupt),
                _ => {
                    let len = reader.be16(storage)?;
                    if len < 2 {
                        return Err(ImageError::Corrupt);
                    }
                    reader.skip(storage, u64::from(len) - 2)?;
                }
            }
            marker = next_marker(reader, storage)?;
        }
    }

    fn render_slice(&mut self) -> Result<bool, ImageError> {
        if self.render_y >= self.mcus_y {
            self.stage = Stage::Cleanup;
            return Ok(true);
        }
        let y = self
            .dec
            .components
            .first()
            .copied()
            .ok_or(ImageError::Corrupt)?;
        let blocks_per_mcu = if self.dec.components.len() == 1 {
            1
        } else {
            y.h * y.v
        };
        let mut block = [0i32; 64];
        while self.render_x < self.mcus_x {
            let mcu = self
                .render_y
                .checked_mul(self.mcus_x)
                .and_then(|at| at.checked_add(self.render_x))
                .ok_or(ImageError::TooLarge)?;
            let first = mcu
                .checked_mul(blocks_per_mcu)
                .ok_or(ImageError::TooLarge)?;
            if !self.cache.contains(first) {
                return Ok(true);
            }
            for by in 0..if self.dec.components.len() == 1 {
                1
            } else {
                y.v
            } {
                for bx in 0..if self.dec.components.len() == 1 {
                    1
                } else {
                    y.h
                } {
                    let index = mcu
                        .checked_mul(blocks_per_mcu)
                        .and_then(|at| at.checked_add(by * y.h + bx))
                        .ok_or(ImageError::TooLarge)?;
                    let coefficients = self.cache.block(index)?;
                    let quant = self.dec.quant.get(y.tq).ok_or(ImageError::Corrupt)?;
                    for ((&coefficient, &q), &natural) in
                        coefficients.iter().zip(quant).zip(&ZIGZAG)
                    {
                        *block
                            .get_mut(usize::from(natural))
                            .ok_or(ImageError::Corrupt)? = i32::from(coefficient) * i32::from(q);
                    }
                    idct_into(
                        &block,
                        &mut self.luma,
                        self.padded_w,
                        self.render_x * self.mcu_w + bx * 8,
                        by * 8,
                    );
                }
            }
            self.render_x += 1;
        }
        self.emit_y = 0;
        self.stage = Stage::Emit;
        Ok(true)
    }

    fn emit_slice(&mut self, storage: &mut dyn Storage) -> Result<bool, ImageError> {
        let start = self
            .emit_y
            .checked_mul(self.padded_w)
            .ok_or(ImageError::TooLarge)?;
        let pixels = self
            .luma
            .get(start..start + self.dec.width)
            .ok_or(ImageError::Corrupt)?;
        self.writer.push_row(pixels, storage)?;
        self.emit_y += 1;
        if self.emit_y < self.mcu_h && !self.writer.complete() {
            return Ok(true);
        }
        self.render_y += 1;
        self.render_x = 0;
        if self.render_y == self.mcus_y || self.writer.complete() {
            self.stage = Stage::Cleanup;
        } else {
            self.stage = Stage::Render;
        }
        Ok(true)
    }

    fn render_luma_block(&self) -> Result<Option<usize>, ImageError> {
        if self.render_y >= self.mcus_y || self.render_x >= self.mcus_x {
            return Ok(None);
        }
        let y = self
            .dec
            .components
            .first()
            .copied()
            .ok_or(ImageError::Corrupt)?;
        let blocks_per_mcu = if self.dec.components.len() == 1 {
            1
        } else {
            y.h * y.v
        };
        self.render_y
            .checked_mul(self.mcus_x)
            .and_then(|at| at.checked_add(self.render_x))
            .and_then(|mcu| mcu.checked_mul(blocks_per_mcu))
            .ok_or(ImageError::TooLarge)
            .map(Some)
    }
}

#[derive(Clone, Copy)]
enum Stage {
    Scan,
    Skip,
    Headers(u8),
    Render,
    Emit,
    Cleanup,
    Finalize,
    Done,
}

#[derive(Clone, Copy, Default)]
struct Scan {
    components: [usize; 3],
    count: usize,
    ss: u8,
    se: u8,
    ah: u8,
    al: u8,
    units_x: usize,
    units_y: usize,
    unit: usize,
    restart_count: u32,
    eob_run: u32,
}

#[allow(clippy::too_many_arguments)]
fn decode_progressive(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    bits: &mut BitReader,
    dc: Option<&HuffTable>,
    ac: Option<&HuffTable>,
    pred: &mut i32,
    ss: u8,
    se: u8,
    ah: u8,
    al: u8,
    eob_run: &mut u32,
    coefficients: Option<&mut [i16; 64]>,
) -> Result<(), ImageError> {
    if ss == 0 {
        if ah == 0 {
            let table = dc.ok_or(ImageError::Corrupt)?;
            let size = table.decode(reader, storage, bits)?;
            if size > 15 {
                return Err(ImageError::Corrupt);
            }
            let diff = if size == 0 {
                0
            } else {
                extend(bits.receive(reader, storage, size)?, size)
            };
            *pred = pred.checked_add(diff).ok_or(ImageError::Corrupt)?;
            if let Some(block) = coefficients {
                let factor = 1i32.checked_shl(u32::from(al)).ok_or(ImageError::Corrupt)?;
                block[0] = i16::try_from(pred.checked_mul(factor).ok_or(ImageError::Corrupt)?)
                    .map_err(|_| ImageError::Corrupt)?;
            }
        } else {
            let bit = bits.bit(reader, storage)?;
            if bit != 0 {
                if let Some(block) = coefficients {
                    let p1 = 1i16.checked_shl(u32::from(al)).ok_or(ImageError::Corrupt)?;
                    block[0] = block[0]
                        .checked_add(if block[0] >= 0 { p1 } else { -p1 })
                        .ok_or(ImageError::Corrupt)?;
                }
            }
        }
        return Ok(());
    }

    let block = coefficients.ok_or(ImageError::Corrupt)?;
    let table = ac.ok_or(ImageError::Corrupt)?;
    if ah == 0 {
        decode_ac_first(reader, storage, bits, table, ss, se, al, eob_run, block)
    } else {
        decode_ac_refine(reader, storage, bits, table, ss, se, al, eob_run, block)
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_ac_first(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    bits: &mut BitReader,
    table: &HuffTable,
    ss: u8,
    se: u8,
    al: u8,
    eob_run: &mut u32,
    block: &mut [i16; 64],
) -> Result<(), ImageError> {
    if *eob_run > 0 {
        *eob_run -= 1;
        return Ok(());
    }
    let mut k = usize::from(ss);
    let end = usize::from(se);
    while k <= end {
        let rs = table.decode(reader, storage, bits)?;
        let run = usize::from(rs >> 4);
        let size = rs & 0x0F;
        if size == 0 {
            if run == 15 {
                k = k.checked_add(16).ok_or(ImageError::Corrupt)?;
                if k > end + 1 {
                    return Err(ImageError::Corrupt);
                }
                continue;
            }
            let extra = if run == 0 {
                0
            } else {
                bits.receive(reader, storage, run as u8)?
            };
            *eob_run = (1u32 << run)
                .checked_add(extra)
                .and_then(|value| value.checked_sub(1))
                .ok_or(ImageError::Corrupt)?;
            break;
        }
        k = k.checked_add(run).ok_or(ImageError::Corrupt)?;
        if k > end {
            return Err(ImageError::Corrupt);
        }
        let value = extend(bits.receive(reader, storage, size)?, size)
            .checked_shl(u32::from(al))
            .ok_or(ImageError::Corrupt)?;
        *block.get_mut(k).ok_or(ImageError::Corrupt)? =
            i16::try_from(value).map_err(|_| ImageError::Corrupt)?;
        k += 1;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_ac_refine(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    bits: &mut BitReader,
    table: &HuffTable,
    ss: u8,
    se: u8,
    al: u8,
    eob_run: &mut u32,
    block: &mut [i16; 64],
) -> Result<(), ImageError> {
    let p1 = 1i16.checked_shl(u32::from(al)).ok_or(ImageError::Corrupt)?;
    let mut k = usize::from(ss);
    let end = usize::from(se);
    if *eob_run == 0 {
        'symbols: while k <= end {
            let rs = table.decode(reader, storage, bits)?;
            let mut run = i16::from(rs >> 4);
            let size = rs & 0x0F;
            let new_value = if size == 0 {
                if run != 15 {
                    let extra = if run == 0 {
                        0
                    } else {
                        bits.receive(reader, storage, run as u8)?
                    };
                    *eob_run = (1u32 << run)
                        .checked_add(extra)
                        .ok_or(ImageError::Corrupt)?;
                    break 'symbols;
                }
                None
            } else {
                if size != 1 {
                    return Err(ImageError::Corrupt);
                }
                Some(if bits.bit(reader, storage)? != 0 {
                    p1
                } else {
                    -p1
                })
            };

            loop {
                if k > end {
                    if new_value.is_some() {
                        return Err(ImageError::Corrupt);
                    }
                    break 'symbols;
                }
                let coefficient = block.get_mut(k).ok_or(ImageError::Corrupt)?;
                if *coefficient != 0 {
                    refine_existing(reader, storage, bits, coefficient, p1)?;
                } else {
                    if run == 0 {
                        break;
                    }
                    run -= 1;
                }
                k += 1;
            }
            if let Some(value) = new_value {
                *block.get_mut(k).ok_or(ImageError::Corrupt)? = value;
                k += 1;
            } else {
                // ZRL accounts for the zero where its run reaches zero. The
                // loop above leaves `k` on that coefficient so a real new
                // coefficient can occupy it; ZRL has none and advances past it.
                k += 1;
            }
        }
    }
    if *eob_run > 0 {
        while k <= end {
            let coefficient = block.get_mut(k).ok_or(ImageError::Corrupt)?;
            if *coefficient != 0 {
                refine_existing(reader, storage, bits, coefficient, p1)?;
            }
            k += 1;
        }
        *eob_run -= 1;
    }
    Ok(())
}

fn refine_existing(
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    bits: &mut BitReader,
    coefficient: &mut i16,
    p1: i16,
) -> Result<(), ImageError> {
    if bits.bit(reader, storage)? != 0 && (i32::from(*coefficient).abs() & i32::from(p1)) == 0 {
        *coefficient = coefficient
            .checked_add(if *coefficient >= 0 { p1 } else { -p1 })
            .ok_or(ImageError::Corrupt)?;
    }
    Ok(())
}

struct CoeffCache {
    path: String,
    bytes: Vec<u8>,
    blocks: usize,
    total_bytes: usize,
    created: bool,
    allocated: usize,
    start: Option<usize>,
    dirty: bool,
}

impl CoeffCache {
    fn new(path: String, blocks: usize, total_bytes: usize) -> Result<Self, ImageError> {
        Ok(Self {
            path,
            bytes: bytes(MAX_CACHE_BYTES.min(total_bytes))?,
            blocks,
            total_bytes,
            created: false,
            allocated: 0,
            start: None,
            dirty: false,
        })
    }

    fn allocate_slice(&mut self, storage: &mut dyn Storage) -> Result<bool, ImageError> {
        if !self.created {
            storage
                .write_file(&self.path, &[])
                .map_err(|_| ImageError::Storage)?;
            self.created = true;
            return Ok(true);
        }
        if self.allocated >= self.total_bytes {
            return Ok(false);
        }
        let len = self.bytes.len().min(self.total_bytes - self.allocated);
        storage
            .append_file(
                &self.path,
                self.bytes.get(..len).ok_or(ImageError::Corrupt)?,
            )
            .map_err(|_| ImageError::Storage)?;
        self.allocated += len;
        Ok(true)
    }

    fn block(&self, index: usize) -> Result<[i16; 64], ImageError> {
        if !self.contains(index) {
            return Err(ImageError::Corrupt);
        }
        let offset = (index - self.start.ok_or(ImageError::Corrupt)?) * BLOCK_BYTES;
        let mut block = [0i16; 64];
        for (slot, pair) in block.iter_mut().zip(
            self.bytes
                .get(offset..offset + BLOCK_BYTES)
                .ok_or(ImageError::Corrupt)?
                .chunks_exact(2),
        ) {
            let &[lo, hi] = pair else {
                return Err(ImageError::Corrupt);
            };
            *slot = i16::from_le_bytes([lo, hi]);
        }
        Ok(block)
    }

    fn store(&mut self, index: usize, block: &[i16; 64]) -> Result<(), ImageError> {
        if !self.contains(index) {
            return Err(ImageError::Corrupt);
        }
        let offset = (index - self.start.ok_or(ImageError::Corrupt)?) * BLOCK_BYTES;
        let dst = self
            .bytes
            .get_mut(offset..offset + BLOCK_BYTES)
            .ok_or(ImageError::Corrupt)?;
        for (pair, value) in dst.chunks_exact_mut(2).zip(block) {
            pair.copy_from_slice(&value.to_le_bytes());
        }
        self.dirty = true;
        Ok(())
    }

    fn contains(&self, index: usize) -> bool {
        let per_chunk = self.bytes.len() / BLOCK_BYTES;
        self.start == Some(index / per_chunk * per_chunk)
    }

    fn load(&mut self, index: usize, storage: &mut dyn Storage) -> Result<(), ImageError> {
        if index >= self.blocks {
            return Err(ImageError::Corrupt);
        }
        let per_chunk = self.bytes.len() / BLOCK_BYTES;
        let start = index / per_chunk * per_chunk;
        if self.start == Some(start) {
            return Ok(());
        }
        if self.dirty {
            return Err(ImageError::Corrupt);
        }
        self.bytes.fill(0);
        let offset = start
            .checked_mul(BLOCK_BYTES)
            .and_then(|value| u64::try_from(value).ok())
            .ok_or(ImageError::TooLarge)?;
        let want = self.chunk_len(start);
        let dst = self.bytes.get_mut(..want).ok_or(ImageError::Corrupt)?;
        match storage.read_at(&self.path, offset, dst) {
            Ok(read) if read == want => {}
            _ => return Err(ImageError::Storage),
        }
        self.start = Some(start);
        Ok(())
    }

    fn flush(&mut self, storage: &mut dyn Storage) -> Result<(), ImageError> {
        if !self.dirty {
            return Ok(());
        }
        let start = self.start.ok_or(ImageError::Corrupt)?;
        let offset = start
            .checked_mul(BLOCK_BYTES)
            .and_then(|value| u64::try_from(value).ok())
            .ok_or(ImageError::TooLarge)?;
        let len = self.chunk_len(start);
        let bytes = self.bytes.get(..len).ok_or(ImageError::Corrupt)?;
        storage
            .write_at(&self.path, offset, bytes)
            .map_err(|_| ImageError::Storage)?;
        self.dirty = false;
        Ok(())
    }

    fn chunk_len(&self, start: usize) -> usize {
        self.bytes
            .len()
            .min(self.total_bytes.saturating_sub(start * BLOCK_BYTES))
    }

    fn remove(&mut self, storage: &mut dyn Storage) {
        if self.created {
            let _ = storage.remove_file(&self.path);
        }
        self.created = false;
        self.allocated = 0;
        self.start = None;
        self.dirty = false;
    }
}

fn bytes(len: usize) -> Result<Vec<u8>, ImageError> {
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| ImageError::OutOfMemory)?;
    out.resize(len, 0);
    Ok(out)
}
