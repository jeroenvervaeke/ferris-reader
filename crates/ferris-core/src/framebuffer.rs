//! The single 1bpp framebuffer, with orientation-aware logical coordinates.
//!
//! Mirrors the hardware reality of the X3/X4: one packed 1bpp buffer
//! (single-buffer mode, no double buffering) in native landscape orientation
//! — 792x528 on the X3 (UC8253), 800x480 on the X4 (SSD1677). All drawing
//! happens in *logical* coordinates that depend on the current [`Rotation`],
//! like the C++ `GfxRenderer` orientation handling — never hardcode panel
//! dimensions in activity code.

use alloc::vec;
use alloc::vec::Vec;
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::Rectangle;
use ferris_hal::{PackedFrame, PanelGeometry};

/// Logical screen rotation. The panel is natively landscape; portrait is the
/// default reading orientation.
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

/// Packed 1bpp framebuffer. Bit set = black ink, bit clear = white paper.
/// Row-major in native orientation, MSB-first within each byte.
pub struct FrameBuffer {
    bits: Vec<u8>,
    geometry: PanelGeometry,
    rotation: Rotation,
}

impl FrameBuffer {
    /// Allocates the single frame buffer for the given panel. This is the
    /// one large allocation the core makes; it lives for the whole
    /// application lifetime.
    pub fn new(geometry: PanelGeometry, rotation: Rotation) -> Self {
        Self {
            bits: vec![0u8; geometry.frame_bytes()],
            geometry,
            rotation,
        }
    }

    /// Wrap already-packed native-orientation bits — e.g. a framebuffer
    /// captured off a device over the serial debug channel — so their logical
    /// pixels can be read back through [`Self::pixel`] under the given
    /// rotation. Returns `None` unless `bits` is exactly
    /// [`PanelGeometry::frame_bytes`] long.
    #[must_use]
    pub fn from_packed(geometry: PanelGeometry, rotation: Rotation, bits: Vec<u8>) -> Option<Self> {
        (bits.len() == geometry.frame_bytes()).then_some(Self {
            bits,
            geometry,
            rotation,
        })
    }

    pub fn geometry(&self) -> PanelGeometry {
        self.geometry
    }

    pub fn rotation(&self) -> Rotation {
        self.rotation
    }

    pub fn set_rotation(&mut self, rotation: Rotation) {
        self.rotation = rotation;
    }

    /// Logical width/height for the current rotation.
    pub fn size(&self) -> (u32, u32) {
        match self.rotation {
            Rotation::Portrait | Rotation::PortraitInverted => {
                (self.geometry.height(), self.geometry.width())
            }
            Rotation::LandscapeCcw | Rotation::LandscapeCw => {
                (self.geometry.width(), self.geometry.height())
            }
        }
    }

    /// Clear to white paper.
    pub fn clear_white(&mut self) {
        self.bits.fill(0);
    }

    /// The packed native-orientation bits as a geometry-carrying frame, ready
    /// for [`ferris_hal::EinkPanel::push_frame`]. `None` only if the buffer were
    /// not exactly `frame_bytes` long — impossible here (`new`/`from_packed`
    /// guarantee it, and the buffer is never resized), but returned as `Option`
    /// so the guarantee is the type's, not a panicking `expect`'s.
    pub fn packed(&self) -> Option<PackedFrame<'_>> {
        PackedFrame::new(&self.bits, self.geometry)
    }

    /// A cheap fingerprint of the frame's pixels (FNV-1a over the packed bits).
    /// Two calls returning the same value mean the panel content is identical —
    /// the debug channel stamps it on render traces and screen dumps so tooling
    /// can *prove* a dump describes the frame that was actually pushed to the
    /// glass, rather than app state that has not presented yet.
    #[must_use]
    pub fn content_hash(&self) -> u32 {
        let mut hash: u32 = 0x811c_9dc5;
        for &byte in &self.bits {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        hash
    }

    /// Map logical coordinates to native panel coordinates.
    fn to_native(&self, x: u32, y: u32) -> (u32, u32) {
        let (w, h) = (self.geometry.width(), self.geometry.height());
        match self.rotation {
            Rotation::LandscapeCcw => (x, y),
            Rotation::LandscapeCw => (w - 1 - x, h - 1 - y),
            Rotation::Portrait => (y, h - 1 - x),
            Rotation::PortraitInverted => (w - 1 - y, x),
        }
    }

    /// The byte index and bit mask for a logical pixel, or `None` when it lies
    /// outside the screen. The single bounds-proven address both accessors go
    /// through, so neither has to index the buffer directly — the `.get`/
    /// `.get_mut` on the returned index is what makes an out-of-bounds write
    /// impossible *by construction*, not by hand-checked reasoning.
    fn bit_address(&self, x: u32, y: u32) -> Option<(usize, u8)> {
        let (w, h) = self.size();
        if x >= w || y >= h {
            return None;
        }
        let (nx, ny) = self.to_native(x, y);
        let idx = ny as usize * self.geometry.stride() + (nx as usize / 8);
        Some((idx, 0x80u8 >> (nx % 8)))
    }

    /// Set a pixel in logical coordinates. Out-of-bounds is silently ignored
    /// (clipping), matching typical embedded renderer behaviour.
    pub fn set_pixel(&mut self, x: u32, y: u32, black: bool) {
        let Some((idx, mask)) = self.bit_address(x, y) else {
            return;
        };
        // `.get_mut` keeps the write in bounds even if the geometry maths were
        // ever wrong: an impossible out-of-range index is a no-op, never a panic.
        let Some(byte) = self.bits.get_mut(idx) else {
            return;
        };
        if black {
            *byte |= mask;
        } else {
            *byte &= !mask;
        }
    }

    /// Read a pixel in logical coordinates (true = black ink).
    pub fn pixel(&self, x: u32, y: u32) -> bool {
        let Some((idx, mask)) = self.bit_address(x, y) else {
            return false;
        };
        self.bits.get(idx).is_some_and(|byte| byte & mask != 0)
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
    use ferris_hal::DeviceModel;

    const ALL_ROTATIONS: [Rotation; 4] = [
        Rotation::Portrait,
        Rotation::PortraitInverted,
        Rotation::LandscapeCcw,
        Rotation::LandscapeCw,
    ];

    #[test]
    fn content_hash_tracks_pixel_changes() {
        let mut fb = FrameBuffer::new(DeviceModel::X3.geometry(), Rotation::Portrait);
        let blank = fb.content_hash();
        assert_eq!(fb.content_hash(), blank, "hashing is pure");
        fb.set_pixel(5, 9, true);
        let inked = fb.content_hash();
        assert_ne!(inked, blank, "a pixel change changes the fingerprint");
        fb.set_pixel(5, 9, false);
        assert_eq!(fb.content_hash(), blank, "reverting restores it");
    }

    #[test]
    fn logical_sizes_per_device_and_rotation() {
        let x4 = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        assert_eq!(x4.size(), (480, 800));
        let x3 = FrameBuffer::new(DeviceModel::X3.geometry(), Rotation::Portrait);
        assert_eq!(x3.size(), (528, 792));
        let x3l = FrameBuffer::new(DeviceModel::X3.geometry(), Rotation::LandscapeCcw);
        assert_eq!(x3l.size(), (792, 528));
    }

    #[test]
    fn frame_sizes_match_the_hardware_buffers() {
        // X4: 800*480/8; X3: 792*528/8 (UC8253, freeink-sdk BoardConfig.h).
        assert_eq!(DeviceModel::X4.geometry().frame_bytes(), 48_000);
        assert_eq!(DeviceModel::X3.geometry().frame_bytes(), 52_272);
    }

    #[test]
    fn set_then_read_roundtrips_in_every_rotation_on_both_devices() {
        for geometry in [DeviceModel::X3.geometry(), DeviceModel::X4.geometry()] {
            for rotation in ALL_ROTATIONS {
                let mut fb = FrameBuffer::new(geometry, rotation);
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
    }

    #[test]
    fn from_packed_rejects_wrong_length_and_roundtrips_logical_pixels() {
        let geometry = DeviceModel::X3.geometry();
        assert!(FrameBuffer::from_packed(geometry, Rotation::Portrait, vec![0; 3]).is_none());

        let mut fb = FrameBuffer::new(geometry, Rotation::Portrait);
        fb.set_pixel(5, 9, true);
        let bits = fb.packed().expect("frame_bytes length").bits().to_vec();
        let restored = FrameBuffer::from_packed(geometry, Rotation::Portrait, bits)
            .expect("exact frame_bytes length");
        assert_eq!(restored.size(), fb.size());
        assert!(restored.pixel(5, 9), "captured ink survives the round-trip");
        assert!(!restored.pixel(6, 9), "neighbour stays white");
    }

    #[test]
    fn rotations_hit_distinct_native_corners() {
        // Logical (0,0) must land on a different native corner per rotation —
        // that's the whole point of orientation support.
        let mut natives = alloc::vec::Vec::new();
        for rotation in ALL_ROTATIONS {
            let fb = FrameBuffer::new(DeviceModel::X4.geometry(), rotation);
            natives.push(fb.to_native(0, 0));
        }
        natives.sort_unstable();
        natives.dedup();
        assert_eq!(natives.len(), 4);
    }

    #[test]
    fn out_of_bounds_writes_are_clipped() {
        let mut fb = FrameBuffer::new(DeviceModel::X4.geometry(), Rotation::Portrait);
        fb.set_pixel(9999, 9999, true); // must not panic
        assert!(!fb.pixel(9999, 9999));
    }
}
