//! Compact, indexed 2-bit font asset writer used by the reading renderer.

/// `0` is transparent; `1`, `2`, and `3` are light, dark, and black ink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glyph {
    pub encoding: u32,
    pub width: u8,
    pub height: u8,
    pub x_off: i8,
    pub y_off: i8,
    pub levels: Vec<u8>,
}

const HEADER_LEN: usize = 8;
const INDEX_LEN: usize = 4;

/// Encode `glyphs` as `FAA2 | ascent | descent | count | sorted index | data`.
///
/// Each index entry is `(u16 codepoint, u16 absolute record offset)`. A record
/// is four metric bytes followed by four row-major 2-bit pixels per byte.
pub fn encode(ascent: i8, descent: i8, glyphs: &[Glyph]) -> Result<Vec<u8>, String> {
    let mut glyphs = glyphs.to_vec();
    glyphs.sort_by_key(|glyph| glyph.encoding);

    let count = u16::try_from(glyphs.len()).map_err(|_| "too many AA glyphs")?;
    let data_start = HEADER_LEN + glyphs.len() * INDEX_LEN;
    let mut records = Vec::new();
    let mut index = Vec::with_capacity(glyphs.len());

    for glyph in &glyphs {
        let encoding =
            u16::try_from(glyph.encoding).map_err(|_| "AA glyph encoding exceeds u16")?;
        let expected = usize::from(glyph.width) * usize::from(glyph.height);
        if glyph.levels.len() != expected {
            return Err(format!(
                "U+{:04X}: expected {expected} pixels, got {}",
                glyph.encoding,
                glyph.levels.len()
            ));
        }
        let offset =
            u16::try_from(data_start + records.len()).map_err(|_| "AA font exceeds 64 KiB")?;
        index.push((encoding, offset));
        records.extend_from_slice(&[
            glyph.width,
            glyph.height,
            glyph.x_off as u8,
            glyph.y_off as u8,
        ]);
        for pixels in glyph.levels.chunks(4) {
            let mut byte = 0;
            for (slot, &level) in pixels.iter().enumerate() {
                byte |= level.min(3) << ((3 - slot) * 2);
            }
            records.push(byte);
        }
    }

    let mut out = Vec::with_capacity(data_start + records.len());
    out.extend_from_slice(b"FAA2");
    out.push(ascent as u8);
    out.push(descent as u8);
    out.extend_from_slice(&count.to_be_bytes());
    for (encoding, offset) in index {
        out.extend_from_slice(&encoding.to_be_bytes());
        out.extend_from_slice(&offset.to_be_bytes());
    }
    out.extend_from_slice(&records);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_sorted_index_and_packed_levels() {
        let encoded = encode(
            13,
            -3,
            &[
                Glyph {
                    encoding: b'b'.into(),
                    width: 0,
                    height: 0,
                    x_off: 0,
                    y_off: 0,
                    levels: Vec::new(),
                },
                Glyph {
                    encoding: b'a'.into(),
                    width: 3,
                    height: 1,
                    x_off: -1,
                    y_off: 2,
                    levels: vec![1, 2, 3],
                },
            ],
        )
        .unwrap();
        assert_eq!(&encoded[..8], b"FAA2\r\xfd\0\x02");
        assert_eq!(&encoded[8..12], &[0, b'a', 0, 16]);
        assert_eq!(&encoded[12..16], &[0, b'b', 0, 21]);
        assert_eq!(&encoded[16..21], &[3, 1, 0xff, 2, 0x6c]);
        assert_eq!(&encoded[21..25], &[0, 0, 0, 0]);
    }
}
