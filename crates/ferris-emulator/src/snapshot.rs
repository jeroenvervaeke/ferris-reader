//! PNG snapshots of the logical (as-the-user-sees-it) screen. Tests write
//! these to `target/ui-snapshots/` so a human can eyeball every step of a
//! flow after the fact.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use ferris_core::FrameBuffer;

pub fn write_png(fb: &FrameBuffer, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (w, h) = fb.size();
    let mut data = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            data.push(if fb.pixel(x, y) { 0u8 } else { 255u8 });
        }
    }

    let file = File::create(path)?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), w, h);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(std::io::Error::other)?;
    writer
        .write_image_data(&data)
        .map_err(std::io::Error::other)?;
    Ok(())
}
