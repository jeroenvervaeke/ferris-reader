//! PNG encoding of the logical (as-the-user-sees-it) screen. Tests write
//! snapshots to `target/tmp/ui-snapshots/` so a human can eyeball every
//! step of a flow after the fact; the web front-end serves the same
//! encoding live.

use std::path::Path;

use crate::GrayFrame;

/// Encode a frame as an 8-bit grayscale PNG. The single PNG encoder for
/// both snapshot files and the web front-end.
pub fn encode_png(frame: &GrayFrame) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, frame.width, frame.height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        // The encoder hard-errors if pixels.len() != width*height, backing
        // the GrayFrame invariant its producer upholds.
        writer.write_image_data(&frame.pixels).expect("png data");
    }
    out
}

pub fn write_png(frame: &GrayFrame, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, encode_png(frame))
}
