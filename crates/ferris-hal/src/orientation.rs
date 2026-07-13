//! Physical device orientation from the accelerometer.
//!
//! The canonical device frame is right-handed, with the screen facing the
//! reader: **+X toward the top edge, +Y toward the left edge, +Z out of the
//! screen** toward the reader. Each board's firmware maps its IMU's raw axes
//! into this frame — on the Xteink X3 the QMI8658's native axes already match
//! it (verified on hardware).
//!
//! The sample is the accelerometer's static reading, where the axis pointing
//! *down* (along gravity) reads +1g. So the axis most aligned with gravity,
//! and its sign, name the pose — see [`Orientation::from_gravity`].

/// How the device is being held, derived from a gravity sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    /// Upright portrait: top edge up.
    Portrait,
    /// Portrait, top edge down.
    PortraitInverted,
    /// Landscape, top edge to the right (rotated clockwise from portrait).
    LandscapeRight,
    /// Landscape, top edge to the left (rotated counter-clockwise).
    LandscapeLeft,
    /// Lying flat, screen up.
    FaceUp,
    /// Lying flat, screen down.
    FaceDown,
}

impl Orientation {
    /// Classify a gravity sample given in the canonical device frame. Units
    /// are irrelevant (raw LSB counts or milli-g both work) — only the
    /// dominant axis and the signs matter. The axis most aligned with gravity
    /// (pointing down, reading +1g) picks the pose.
    #[must_use]
    pub fn from_gravity(x: i16, y: i16, z: i16) -> Self {
        // Widen before abs so i16::MIN can't overflow.
        let (x, y, z) = (i32::from(x), i32::from(y), i32::from(z));
        let (ax, ay, az) = (x.abs(), y.abs(), z.abs());

        if ax >= ay && ax >= az {
            // +X points to the top edge: +X down means the top is down.
            if x >= 0 {
                Orientation::PortraitInverted
            } else {
                Orientation::Portrait
            }
        } else if ay >= az {
            // +Y points to the left edge: +Y down means the top is to the right.
            if y >= 0 {
                Orientation::LandscapeRight
            } else {
                Orientation::LandscapeLeft
            }
        } else if z >= 0 {
            // +Z points out of the screen: +Z down means the screen faces down.
            Orientation::FaceDown
        } else {
            Orientation::FaceUp
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test vectors are real X3 QMI8658 readings, captured holding the device
    // in each position (raw LSB, ~16384 = 1g).
    #[test]
    fn classifies_each_pose_from_measured_gravity() {
        assert_eq!(
            Orientation::from_gravity(-16300, 1500, 0),
            Orientation::Portrait
        );
        assert_eq!(
            Orientation::from_gravity(16500, 300, -900),
            Orientation::PortraitInverted
        );
        assert_eq!(
            Orientation::from_gravity(150, 17440, 0),
            Orientation::LandscapeRight
        );
        assert_eq!(
            Orientation::from_gravity(300, -15200, -2500),
            Orientation::LandscapeLeft
        );
        assert_eq!(
            Orientation::from_gravity(1700, 1080, -16700),
            Orientation::FaceUp
        );
        assert_eq!(
            Orientation::from_gravity(297, 1066, 16171),
            Orientation::FaceDown
        );
    }
}
