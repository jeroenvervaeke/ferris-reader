//! The single 1bpp framebuffer, with orientation-aware logical coordinates.
//!
//! Mirrors the hardware reality of the X3/X4: one 48KB buffer (single-buffer
//! mode, no double buffering), packed 1 bit per pixel in native landscape
//! orientation (800x480). All drawing happens in *logical* coordinates that
//! depend on the current [`Rotation`], like the C++ `GfxRenderer` orientation
//! handling — never hardcode 800/480 in activity code.

use alloc::vec;
use alloc::vec::Vec;
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::Rectangle;
use ferris_hal::{FRAME_BYTES, PANEL_HEIGHT, PANEL_WIDTH};

/// Logical screen rotation. The panel is natively landscape (800x480);
/// portrait (480x800) is the default reading orientation, as in the C++
/// firmware (`GfxRenderer.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    Portrait,
    PortraitInverted,
    /// Native panel orientation.
    LandscapeCcw,
    /// Native rotated 180°.
    LandscapeCw,
}

impl Rotation {
    pub const fn logical_size(self) -> (u32, u32) {
        match self {
            Rotation::Portrait | Rotation::PortraitInverted => (PANEL_HEIGHT, PANEL_WIDTH),
            Rotation::LandscapeCcw | Rotation::LandscapeCw => (PANEL_WIDTH, PANEL_HEIGHT),
        }
    }
}

/// Packed 1bpp framebuffer. Bit set = black ink, bit clear = white paper.
/// Row-major in native orientation, MSB-first within each byte.
pub struct FrameBuffer {
    bits: Vec<u8>,
    rotation: Rotation,
}

const STRIDE: usize = (PANEL_WIDTH as usize) / 8;

impl FrameBuffer {
    /// Allocates the single frame buffer. This is the one large allocation
    /// the core makes; it lives for the whole application lifetime.
    pub fn new(rotation: Rotation) -> Self {
        Self {
            bits: vec![0u8; FRAME_BYTES],
            rotation,
        }
    }

    pub fn rotation(&self) -> Rotation {
        self.rotation
    }

    pub fn set_rotation(&mut self, rotation: Rotation) {
        self.rotation = rotation;
    }

    /// Logical width/height for the current rotation.
    pub fn size(&self) -> (u32, u32) {
        self.rotation.logical_size()
    }

    /// Clear to white paper.
    pub fn clear_white(&mut self) {
        self.bits.fill(0);
    }

    /// The packed native-orientation bits, ready for [`ferris_hal::EinkPanel::push_frame`].
    pub fn packed(&self) -> &[u8] {
        &self.bits
    }

    /// Map logical coordinates to native panel coordinates.
    fn to_native(&self, x: u32, y: u32) -> (u32, u32) {
        match self.rotation {
            Rotation::LandscapeCcw => (x, y),
            Rotation::LandscapeCw => (PANEL_WIDTH - 1 - x, PANEL_HEIGHT - 1 - y),
            Rotation::Portrait => (y, PANEL_HEIGHT - 1 - x),
            Rotation::PortraitInverted => (PANEL_WIDTH - 1 - y, x),
        }
    }

    /// Set a pixel in logical coordinates. Out-of-bounds is silently ignored
    /// (clipping), matching typical embedded renderer behaviour.
    pub fn set_pixel(&mut self, x: u32, y: u32, black: bool) {
        let (w, h) = self.size();
        if x >= w || y >= h {
            return;
        }
        let (nx, ny) = self.to_native(x, y);
        let idx = ny as usize * STRIDE + (nx as usize / 8);
        let mask = 0x80u8 >> (nx % 8);
        if black {
            self.bits[idx] |= mask;
        } else {
            self.bits[idx] &= !mask;
        }
    }

    /// Read a pixel in logical coordinates (true = black ink).
    pub fn pixel(&self, x: u32, y: u32) -> bool {
        let (w, h) = self.size();
        if x >= w || y >= h {
            return false;
        }
        let (nx, ny) = self.to_native(x, y);
        let idx = ny as usize * STRIDE + (nx as usize / 8);
        (self.bits[idx] & (0x80u8 >> (nx % 8))) != 0
    }
}

impl Dimensions for FrameBuffer {
    fn bounding_box(&self) -> Rectangle {
        let (w, h) = self.size();
        Rectangle::new(Point::zero(), Size::new(w, h))
    }
}

impl DrawTarget for FrameBuffer {
    type Color = BinaryColor;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(point, color) in pixels {
            if point.x >= 0 && point.y >= 0 {
                self.set_pixel(point.x as u32, point.y as u32, color.is_on());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_sizes_per_rotation() {
        assert_eq!(Rotation::Portrait.logical_size(), (480, 800));
        assert_eq!(Rotation::PortraitInverted.logical_size(), (480, 800));
        assert_eq!(Rotation::LandscapeCcw.logical_size(), (800, 480));
        assert_eq!(Rotation::LandscapeCw.logical_size(), (800, 480));
    }

    #[test]
    fn set_then_read_roundtrips_in_every_rotation() {
        for rotation in [
            Rotation::Portrait,
            Rotation::PortraitInverted,
            Rotation::LandscapeCcw,
            Rotation::LandscapeCw,
        ] {
            let mut fb = FrameBuffer::new(rotation);
            let (w, h) = fb.size();
            for (x, y) in [
                (0, 0),
                (w - 1, 0),
                (0, h - 1),
                (w - 1, h - 1),
                (w / 3, h / 5),
            ] {
                assert!(!fb.pixel(x, y));
                fb.set_pixel(x, y, true);
                assert!(fb.pixel(x, y), "({x},{y}) lost in {rotation:?}");
                fb.set_pixel(x, y, false);
                assert!(!fb.pixel(x, y));
            }
        }
    }

    #[test]
    fn rotations_hit_distinct_native_corners() {
        // Logical (0,0) must land on a different native corner per rotation —
        // that's the whole point of orientation support.
        let mut natives = alloc::vec::Vec::new();
        for rotation in [
            Rotation::Portrait,
            Rotation::PortraitInverted,
            Rotation::LandscapeCcw,
            Rotation::LandscapeCw,
        ] {
            let fb = FrameBuffer::new(rotation);
            natives.push(fb.to_native(0, 0));
        }
        natives.sort_unstable();
        natives.dedup();
        assert_eq!(natives.len(), 4);
    }

    #[test]
    fn out_of_bounds_writes_are_clipped() {
        let mut fb = FrameBuffer::new(Rotation::Portrait);
        fb.set_pixel(9999, 9999, true); // must not panic
        assert!(!fb.pixel(9999, 9999));
    }
}
