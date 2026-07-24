//! The clock indicator: the wall-clock time as `HH:MM` (24-hour) pinned to the
//! top-left corner, mirroring the battery indicator opposite it.

use crate::render::Ink;

use crate::render::{Dimensions, Element};
use crate::typography::{Align, Font, Slant, Weight};

/// The clock indicator: the current time as `HH:MM` small print in the top-left
/// margin band, the left-hand counterpart to [`battery_indicator`](super::battery_indicator)
/// on the right.
///
/// App chrome like [`sheet`](super::sheet): appended by `App` over the laid-out
/// body at an absolute screen position, so it emits [`Element`]s directly rather
/// than flowing through layout. Drawn only on screens that already carry chrome
/// (the boot splash has none).
pub fn clock_indicator<'a>(
    elements: &mut crate::layout::ElementSink<'a>,
    label: &'a str,
    dims: Dimensions,
) {
    // Inset and baseline match the battery indicator so the two read as one
    // margin band. The battery pins the percent label at `TOP + BODY_H/2 + 3`
    // (7 + 6 + 3); the clock shares that baseline.
    const INSET: i32 = 8;
    const BASELINE: i32 = 16;

    // A logical width guard is pointless here (the corner is always clear), but
    // silences the unused `dims` on a purely left-anchored element.
    let _ = dims;

    elements.push(Element::Text {
        text: alloc::borrow::Cow::Borrowed(label),
        font: Font::Small,
        weight: Weight::Regular,
        slant: Slant::Regular,
        align: Align::Left,
        x: INSET,
        y: BASELINE,
        color: Ink::Black,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::widgets::test_util::texts;
    use alloc::vec::Vec;
    use ferris_hal::Clock;

    const DIMS: Dimensions = Dimensions {
        width: 480,
        height: 800,
    };

    #[test]
    fn clock_indicator_renders_zero_padded_24h_time() {
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        let clock = Clock::new(9, 5).unwrap();
        let label = alloc::format!("{:02}:{:02}", clock.hour(), clock.minute());
        clock_indicator(&mut out, &label, DIMS);
        assert_eq!(
            texts(&out).into_iter().map(|(t, _)| t).collect::<Vec<_>>(),
            ["09:05"],
            "single-digit hour and minute are both zero-padded"
        );
    }

    #[test]
    fn clock_indicator_renders_afternoon_as_24h() {
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        let clock = Clock::new(23, 59).unwrap();
        let label = alloc::format!("{:02}:{:02}", clock.hour(), clock.minute());
        clock_indicator(&mut out, &label, DIMS);
        assert_eq!(
            texts(&out).into_iter().map(|(t, _)| t).collect::<Vec<_>>(),
            ["23:59"],
            "the indicator is 24-hour, not 11:59 PM"
        );
    }

    #[test]
    fn clock_indicator_is_left_anchored() {
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        clock_indicator(&mut out, "12:00", DIMS);
        let Element::Text { align, x, .. } = out.first().expect("one text element") else {
            panic!("expected a text element");
        };
        assert_eq!(*align, Align::Left, "clock sits on the left");
        assert!(*x < DIMS.width as i32 / 2, "anchored in the left margin");
    }
}
