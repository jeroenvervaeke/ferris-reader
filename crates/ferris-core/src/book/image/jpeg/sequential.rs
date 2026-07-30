//! Sequential JPEG scan setup and MCU-row decoding (SOF0/SOF1).

use alloc::vec::Vec;

use ferris_hal::Storage;

use super::{
    extend, idct_into, BitReader, ByteReader, Decoder, GrayWriter, HuffTable, ImageError, ZIGZAG,
};

pub(super) fn begin(
    mut dec: Decoder,
    reader: &mut ByteReader,
    storage: &mut dyn Storage,
    max_width: u32,
    path: &str,
) -> Result<SequentialBuild, ImageError> {
    if dec.width == 0 || dec.components.is_empty() {
        return Err(ImageError::Corrupt); // SOS before SOF
    }
    let _len = reader.be16(storage)?;
    let ns = reader.byte(storage)? as usize;
    // Baseline books use one interleaved scan covering every component; a
    // sequential multi-scan file would need all scans buffered.
    if ns != dec.components.len() {
        return Err(ImageError::Unsupported);
    }
    // The n-th scan component is the n-th frame component in every real
    // baseline file (and ns == component count is enforced above), so the
    // selectors map positionally.
    for i in 0..ns {
        let cs = reader.byte(storage)?;
        let tabs = reader.byte(storage)?;
        let slot = dec.components.get_mut(i).ok_or(ImageError::Corrupt)?;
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

    let y = dec.components.first().copied().ok_or(ImageError::Corrupt)?;
    // A single-component scan is non-interleaved: the MCU is one block.
    let single = dec.components.len() == 1;
    let (mcu_w, mcu_h) = if single { (8, 8) } else { (8 * y.h, 8 * y.v) };
    let mcus_x = dec.width.div_ceil(mcu_w);
    let mcus_y = dec.height.div_ceil(mcu_h);

    let writer = GrayWriter::new(dec.width, dec.height, max_width, path)?;
    // One MCU-row of luma, at the MCU-padded width.
    let padded_w = mcus_x * mcu_w;
    let mut luma = Vec::new();
    crate::book::inflate::mark(10);
    luma.try_reserve_exact(padded_w * mcu_h)
        .map_err(|_| ImageError::OutOfMemory)?;
    luma.resize(padded_w * mcu_h, 0);

    Ok(SequentialBuild {
        dec,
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

pub(super) struct SequentialBuild {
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

impl SequentialBuild {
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
