//! Home menu: entry point after boot. Mirrors the role of the C++
//! `HomeActivity`.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use ferris_hal::{Button, InputEvent, Storage};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::layout::{MainAlign, Widget};
use crate::render::RenderCtx;
use crate::typography::{Align, Font};
use crate::ui::{widgets, METRICS};
use crate::FIRMWARE_NAME;

/// Home menu row pitch — the compact 10x20 mono rows read comfortably on glass
/// at this height (verified on the device).
const MENU_ROW_HEIGHT: u32 = 48;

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
    const FIXED: [MenuItem; 4] = [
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
    pub fn new(_storage: &mut dyn Storage) -> Self {
        Self::default()
    }

    pub fn reload(&mut self, _storage: &mut dyn Storage) {}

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
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                self.select(self.selected.next())
            }
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                self.select(self.selected.prev())
            }
            Event::Action(InputEvent::Press(Button::Confirm)) => self.confirm(),
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    /// Menu rows deliberately keep the compact 10x20 mono font (the larger
    /// u8g2 sizes are for reading surfaces like About) — verified comfortable
    /// on the device.
    fn scene(&self, _ctx: RenderCtx) -> Widget<'_> {
        let mut children = Vec::new();
        if children.try_reserve_exact(7).is_err() {
            return Widget::Skip;
        }
        children.push(widgets::home_logo());
        children.push(widgets::text(
            Cow::Borrowed(FIRMWARE_NAME),
            Font::Title,
            Align::Center,
        ));
        children.push(Widget::Spacer { height: 8 });

        for item in MenuItem::FIXED {
            let selected = item == self.selected;
            children.push(Widget::MenuRow {
                label: item.label(),
                selected,
                height: MENU_ROW_HEIGHT,
            });
        }

        Widget::Column {
            spacing: 0,
            main_align: MainAlign::Center,
            inset: METRICS.margin,
            children,
        }
    }

    fn button_labels(&self) -> ButtonLabels {
        // Home menu: Back position stays a stub, the rest guide navigation.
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
    use crate::layout::Rect;
    use crate::render::{Dimensions, Element, Ink};
    use crate::state_paths::RECENT_PATH;
    use crate::test_support::MemStorage;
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

    /// Lay the home scene out into a full-screen rect and collect its elements.
    fn scene_elements(home: &HomeActivity) -> Vec<Element<'_>> {
        let mut out = crate::layout::ElementSink::with_reserve(96).expect("test sink");
        home.scene(ctx())
            .layout(Rect::new(0, 0, 480, 800), &mut out);
        out.into_elements().expect("test layouts never truncate")
    }

    /// Labels drawn in inverted ink — i.e. on top of a highlight bar.
    fn inverted_labels<'a>(elements: &'a [Element<'a>]) -> Vec<&'a str> {
        elements
            .iter()
            .filter_map(|c| match c {
                Element::Text {
                    text,
                    color: Ink::White,
                    ..
                } => Some(text.as_ref()),
                _ => None,
            })
            .collect()
    }

    fn highlight_y(elements: &[Element]) -> Option<i32> {
        elements.iter().find_map(|c| match c {
            Element::FillRounded { y, .. } => Some(*y),
            _ => None,
        })
    }

    #[test]
    fn scene_opens_with_the_logo_and_title() {
        let home = HomeActivity {
            selected: MenuItem::Library,
        };
        let elements = scene_elements(&home);
        assert!(
            matches!(
                elements.as_slice(),
                [
                    Element::Image {
                        x: 152,
                        w: 176,
                        h: 134,
                        data: crate::render::ImageData::Static(_),
                        ..
                    },
                    Element::Text {
                        text,
                        font: Font::Title,
                        ..
                    },
                    ..
                ] if text.as_ref() == FIRMWARE_NAME
            ),
            "the centered logo precedes the firmware-name title"
        );
        assert!(
            !elements.iter().any(
                |element| matches!(element, Element::Text { text, .. } if text.as_ref() == ctx().model.name())
            ),
            "Home omits the device model"
        );
    }

    #[test]
    fn exactly_the_selected_row_is_highlighted_and_inverted() {
        for selected in MenuItem::FIXED {
            let home = HomeActivity { selected };
            let elements = scene_elements(&home);
            assert_eq!(
                inverted_labels(&elements),
                [selected.label()],
                "only the selected row draws inverted"
            );
            let highlights = elements
                .iter()
                .filter(|c| matches!(c, Element::FillRounded { .. }))
                .count();
            assert_eq!(highlights, 1, "exactly one highlight bar");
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
        let here = highlight_y(&scene_elements(&first)).expect("a highlight");
        let next = highlight_y(&scene_elements(&second)).expect("a highlight");
        assert_eq!(
            next - here,
            MENU_ROW_HEIGHT as i32,
            "next item's highlight is one row lower"
        );
    }

    #[test]
    fn recents_do_not_change_or_expand_home() {
        let mut storage = MemStorage::default();
        storage.seed("/Books/Long Walk.txt", b"book");
        storage.seed(RECENT_PATH, b"/Books/Long Walk.txt\n");

        let home = HomeActivity::new(&mut storage);
        assert_eq!(home.selected, MenuItem::Library);
        assert_eq!(home.confirm(), Outcome::Push(ActivityKind::Library));
        let elements = scene_elements(&home);
        let texts: Vec<&str> = elements
            .iter()
            .filter_map(|element| match element {
                Element::Text { text, .. } => Some(text.as_ref()),
                _ => None,
            })
            .collect();
        assert!(!texts.contains(&"Long Walk"));
        assert!(!texts.contains(&"Continue reading"));
        assert_eq!(
            storage.files.get(RECENT_PATH).map(Vec::as_slice),
            Some(b"/Books/Long Walk.txt\n".as_slice()),
            "Home leaves recents to the Recent Books screen"
        );
    }
}
