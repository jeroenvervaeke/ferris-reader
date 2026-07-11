//! Home menu: entry point after boot. Mirrors the role of the C++
//! `HomeActivity`.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use embedded_graphics::pixelcolor::BinaryColor;
use ferris_hal::{Button, DeviceModel, InputEvent, TiltDirection};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::framebuffer::FrameBuffer;
use crate::render::{execute, Align, Cmd, Font};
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

    /// Build the screen as a list of draw commands from current state. Pure
    /// (no framebuffer, no storage), so a unit test asserts the highlight
    /// tracks the selection without scraping pixels.
    ///
    /// Menu rows deliberately keep the compact 10x20 mono font (the larger
    /// u8g2 sizes are for reading surfaces like About) — verified comfortable
    /// on the device.
    fn scene(&self, model: DeviceModel, size: (u32, u32)) -> Vec<Cmd<'static>> {
        const ROW_HEIGHT: i32 = 48;
        const TOP: i32 = 130;
        let (w, h) = size;
        let center_x = (w / 2) as i32;

        let mut cmds = alloc::vec![
            Cmd::Clear,
            Cmd::Text {
                text: Cow::Borrowed(FIRMWARE_NAME),
                font: Font::Title,
                align: Align::Center,
                x: center_x,
                y: 50,
                color: BinaryColor::On,
            },
        ];

        for (i, item) in MenuItem::ALL.iter().enumerate() {
            let y = TOP + i as i32 * ROW_HEIGHT;
            let selected = *item == self.selected;
            if selected {
                // Highlight bar; the label below draws inverted over it.
                cmds.push(Cmd::Fill {
                    x: 20,
                    y: y - 30,
                    w: w - 40,
                    h: ROW_HEIGHT as u32 - 6,
                });
            }
            cmds.push(Cmd::Text {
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
        cmds.push(Cmd::Text {
            text: Cow::Borrowed(model.name()),
            font: Font::Small,
            align: Align::Center,
            x: center_x,
            y: h as i32 - METRICS.sheet_height as i32 - 16,
            color: BinaryColor::On,
        });

        cmds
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

    fn render(&self, ctx: Ctx, fb: &mut FrameBuffer) {
        execute(&self.scene(ctx.model, fb.size()), fb);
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

    const SIZE: (u32, u32) = (480, 800);

    fn scene_for(selected: MenuItem) -> Vec<Cmd<'static>> {
        HomeActivity { selected }.scene(DeviceModel::X4, SIZE)
    }

    /// Labels drawn in inverted ink — i.e. on top of a highlight bar.
    fn inverted_labels<'a>(cmds: &'a [Cmd<'a>]) -> Vec<&'a str> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::Text {
                    text,
                    color: BinaryColor::Off,
                    ..
                } => Some(text.as_ref()),
                _ => None,
            })
            .collect()
    }

    fn fill_y(cmds: &[Cmd]) -> Option<i32> {
        cmds.iter().find_map(|c| match c {
            Cmd::Fill { y, .. } => Some(*y),
            _ => None,
        })
    }

    #[test]
    fn scene_starts_by_clearing_then_titling() {
        let cmds = scene_for(MenuItem::Library);
        assert_eq!(cmds.first(), Some(&Cmd::Clear));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::Text { text, font: Font::Title, .. } if text.as_ref() == FIRMWARE_NAME
        )));
    }

    #[test]
    fn exactly_the_selected_row_is_highlighted_and_inverted() {
        for selected in MenuItem::ALL {
            let cmds = scene_for(selected);
            assert_eq!(
                inverted_labels(&cmds),
                [selected.label()],
                "only the selected row draws inverted"
            );
            let fills = cmds
                .iter()
                .filter(|c| matches!(c, Cmd::Fill { .. }))
                .count();
            assert_eq!(fills, 1, "exactly one highlight bar");
        }
    }

    #[test]
    fn highlight_drops_one_row_for_the_next_item() {
        let here = fill_y(&scene_for(MenuItem::Library)).expect("a highlight");
        let next = fill_y(&scene_for(MenuItem::Library.next())).expect("a highlight");
        assert_eq!(next - here, 48, "next item's highlight is one row lower");
    }
}
