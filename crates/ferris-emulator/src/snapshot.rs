//! PNG snapshots of the logical (as-the-user-sees-it) screen. Tests write
//! these to `target/tmp/ui-snapshots/` so a human can eyeball every step of
//! a flow after the fact.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use crate::GrayFrame;

pub fn write_png(frame: &GrayFrame, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(path)?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(std::io::Error::other)?;
    writer
        .write_image_data(&frame.pixels)
        .map_err(std::io::Error::other)?;
    Ok(())
}
