//! Home menu: entry point after boot. Mirrors the role of the C++
//! `HomeActivity`.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::{Button, InputEvent, TiltDirection};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::render::{Align, Element, Font, RenderCtx};
use crate::ui::METRICS;
use crate::FIRMWARE_NAME;

/// The home menu's entries: a closed set, so labels, navigation targets,
/// and ordering can never drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuItem {
    Library,
    RecentBooks,
    Settings,
    About,
}

impl MenuItem {
    const ALL: [MenuItem; 4] = [
        MenuItem::Library,
        MenuItem::RecentBooks,
        MenuItem::Settings,
        MenuItem::About,
    ];

    fn label(self) -> &'static str {
        match self {
            MenuItem::Library => "Library",
            MenuItem::RecentBooks => "Recent Books",
            MenuItem::Settings => "Settings",
            MenuItem::About => "About",
        }
    }

    /// Where Confirm navigates.
    fn target(self) -> ActivityKind {
        match self {
            MenuItem::Library => ActivityKind::Library,
            MenuItem::RecentBooks => ActivityKind::RecentBooks,
            MenuItem::Settings => ActivityKind::Settings,
            MenuItem::About => ActivityKind::About,
        }
    }

    /// Wrapping successor. Exhaustive on purpose: a new menu entry must be
    /// routed into the cycle explicitly or the build fails.
    fn next(self) -> Self {
        match self {
            MenuItem::Library => MenuItem::RecentBooks,
            MenuItem::RecentBooks => MenuItem::Settings,
            MenuItem::Settings => MenuItem::About,
            MenuItem::About => MenuItem::Library,
        }
    }

    /// Wrapping predecessor.
    fn prev(self) -> Self {
        match self {
            MenuItem::Library => MenuItem::About,
            MenuItem::RecentBooks => MenuItem::Library,
            MenuItem::Settings => MenuItem::RecentBooks,
            MenuItem::About => MenuItem::Settings,
        }
    }
}

/// The selection is a `MenuItem`, not an index — an out-of-range selection
/// is unrepresentable and there is no array indexing to defend.
pub struct HomeActivity {
    selected: MenuItem,
}

impl Default for HomeActivity {
    fn default() -> Self {
        Self {
            selected: MenuItem::Library,
        }
    }
}

impl HomeActivity {
    fn select(&mut self, item: MenuItem) -> Outcome {
        self.selected = item;
        Outcome::Stay(RenderRequest::Fast)
    }

    fn confirm(&self) -> Outcome {
        Outcome::Push(self.selected.target())
    }
}

impl Activity for HomeActivity {
    fn name(&self) -> &'static str {
        "home"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Input(InputEvent::Press(Button::Down | Button::Right)) => {
                self.select(self.selected.next())
            }
            Event::Input(InputEvent::Press(Button::Up | Button::Left)) => {
                self.select(self.selected.prev())
            }
            // Tilt is only producible on IMU-equipped devices: the emulator
            // rejects it on an X4 profile and the firmware only spawns an
            // IMU task when the model has one, so no per-event guard here.
            Event::Input(InputEvent::Tilt(TiltDirection::Forward)) => {
                self.select(self.selected.next())
            }
            Event::Input(InputEvent::Tilt(TiltDirection::Backward)) => {
                self.select(self.selected.prev())
            }
            Event::Input(InputEvent::Press(Button::Confirm)) => self.confirm(),
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    /// Menu rows deliberately keep the compact 10x20 mono font (the larger
    /// u8g2 sizes are for reading surfaces like About) — verified comfortable
    /// on the device.
    fn scene(&self, ctx: RenderCtx) -> Vec<Element<'_>> {
        const ROW_HEIGHT: i32 = 48;
        const TOP: i32 = 130;
        let w = ctx.dimensions.width;
        let h = ctx.dimensions.height;
        let center_x = (w / 2) as i32;

        let mut elements = alloc::vec![Element::Text {
            text: Cow::Borrowed(FIRMWARE_NAME),
            font: Font::Title,
            align: Align::Center,
            x: center_x,
            y: 50,
            color: BinaryColor::On,
        },];

        for (i, item) in MenuItem::ALL.iter().enumerate() {
            let y = TOP + i as i32 * ROW_HEIGHT;
            let selected = *item == self.selected;
            if selected {
                // Highlight bar; the label below draws inverted over it.
                elements.push(Element::Fill {
                    x: 20,
                    y: y - 30,
                    w: w - 40,
                    h: ROW_HEIGHT as u32 - 6,
                });
            }
            elements.push(Element::Text {
                text: Cow::Borrowed(item.label()),
                font: Font::Mono,
                align: Align::Center,
                x: center_x,
                y,
                color: if selected {
                    BinaryColor::Off
                } else {
                    BinaryColor::On
                },
            });
        }

        // Device line sits above the button-sheet strip.
        elements.push(Element::Text {
            text: Cow::Borrowed(ctx.model.name()),
            font: Font::Small,
            align: Align::Center,
            x: center_x,
            y: h as i32 - METRICS.sheet_height as i32 - 16,
            color: BinaryColor::On,
        });

        elements
    }

    fn button_labels(&self) -> ButtonLabels {
        // CrossPoint home: Back position stays a stub, the rest guide
        // navigation.
        ButtonLabels {
            back: None,
            confirm: Some("Select"),
            left: Some("Up"),
            right: Some("Down"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Dimensions;
    use ferris_hal::DeviceModel;

    fn ctx() -> RenderCtx {
        RenderCtx {
            model: DeviceModel::X4,
            dimensions: Dimensions {
                width: 480,
                height: 800,
            },
        }
    }

    /// Labels drawn in inverted ink — i.e. on top of a highlight bar.
    fn inverted_labels<'a>(elements: &'a [Element<'a>]) -> Vec<&'a str> {
        elements
            .iter()
            .filter_map(|c| match c {
                Element::Text {
                    text,
                    color: BinaryColor::Off,
                    ..
                } => Some(text.as_ref()),
                _ => None,
            })
            .collect()
    }

    fn fill_y(elements: &[Element]) -> Option<i32> {
        elements.iter().find_map(|c| match c {
            Element::Fill { y, .. } => Some(*y),
            _ => None,
        })
    }

    #[test]
    fn scene_opens_with_the_title() {
        let home = HomeActivity {
            selected: MenuItem::Library,
        };
        let elements = home.scene(ctx());
        assert!(
            matches!(
                elements.first(),
                Some(Element::Text { text, font: Font::Title, .. }) if text.as_ref() == FIRMWARE_NAME
            ),
            "first element is the firmware-name title"
        );
    }

    #[test]
    fn exactly_the_selected_row_is_highlighted_and_inverted() {
        for selected in MenuItem::ALL {
            let home = HomeActivity { selected };
            let elements = home.scene(ctx());
            assert_eq!(
                inverted_labels(&elements),
                [selected.label()],
                "only the selected row draws inverted"
            );
            let fills = elements
                .iter()
                .filter(|c| matches!(c, Element::Fill { .. }))
                .count();
            assert_eq!(fills, 1, "exactly one highlight bar");
        }
    }

    #[test]
    fn highlight_drops_one_row_for_the_next_item() {
        let first = HomeActivity {
            selected: MenuItem::Library,
        };
        let second = HomeActivity {
            selected: MenuItem::Library.next(),
        };
        let here = fill_y(&first.scene(ctx())).expect("a highlight");
        let next = fill_y(&second.scene(ctx())).expect("a highlight");
        assert_eq!(next - here, 48, "next item's highlight is one row lower");
    }
}
