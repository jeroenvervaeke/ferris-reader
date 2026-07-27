//! Home menu: entry point after boot. Mirrors the role of the C++
//! `HomeActivity`.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;

use ferris_hal::{Button, InputEvent, Storage};

use crate::activity::{Activity, ActivityKind, ButtonLabels, Ctx, Event, Outcome, RenderRequest};
use crate::book;
use crate::book::image::BandImage;
use crate::layout::{MainAlign, Widget};
use crate::recents::RecentBooks;
use crate::render::RenderCtx;
use crate::typography::{Align, Font};
use crate::ui::{widgets, METRICS};
use crate::FIRMWARE_NAME;

use super::recent_books::display_name;

/// Home menu row pitch — the compact 10x20 mono rows read comfortably on glass
/// at this height (verified on the device).
const MENU_ROW_HEIGHT: u32 = 48;

/// The home menu's entries: a closed set, so labels, navigation targets,
/// and ordering can never drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuItem {
    ContinueReading,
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
            MenuItem::ContinueReading => "Continue reading",
            MenuItem::Library => "Library",
            MenuItem::RecentBooks => "Recent Books",
            MenuItem::Settings => "Settings",
            MenuItem::About => "About",
        }
    }

    /// Where Confirm navigates.
    fn target(self) -> ActivityKind {
        match self {
            MenuItem::ContinueReading => unreachable!("Continue reading carries a book path"),
            MenuItem::Library => ActivityKind::Library,
            MenuItem::RecentBooks => ActivityKind::RecentBooks,
            MenuItem::Settings => ActivityKind::Settings,
            MenuItem::About => ActivityKind::About,
        }
    }

    /// Wrapping successor. Exhaustive on purpose: a new menu entry must be
    /// routed into the cycle explicitly or the build fails.
    fn next(self, has_recent: bool) -> Self {
        match self {
            MenuItem::ContinueReading => MenuItem::Library,
            MenuItem::Library => MenuItem::RecentBooks,
            MenuItem::RecentBooks => MenuItem::Settings,
            MenuItem::Settings => MenuItem::About,
            MenuItem::About if has_recent => MenuItem::ContinueReading,
            MenuItem::About => MenuItem::Library,
        }
    }

    /// Wrapping predecessor.
    fn prev(self, has_recent: bool) -> Self {
        match self {
            MenuItem::ContinueReading => MenuItem::About,
            MenuItem::Library if has_recent => MenuItem::ContinueReading,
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
    continue_book: Option<ContinueBook>,
}

struct ContinueBook {
    path: String,
    title: String,
    author: String,
    cover: Option<BandImage>,
}

impl Default for HomeActivity {
    fn default() -> Self {
        Self {
            selected: MenuItem::Library,
            continue_book: None,
        }
    }
}

impl HomeActivity {
    pub fn new(storage: &mut dyn Storage) -> Self {
        let continue_book = load_continue_book(storage);
        Self {
            selected: if continue_book.is_some() {
                MenuItem::ContinueReading
            } else {
                MenuItem::Library
            },
            continue_book,
        }
    }

    pub fn reload(&mut self, storage: &mut dyn Storage) {
        let had_recent = self.continue_book.is_some();
        self.continue_book = load_continue_book(storage);
        if self.continue_book.is_none() && self.selected == MenuItem::ContinueReading {
            self.selected = MenuItem::Library;
        } else if !had_recent && self.continue_book.is_some() {
            self.selected = MenuItem::ContinueReading;
        }
    }

    fn select(&mut self, item: MenuItem) -> Outcome {
        self.selected = item;
        Outcome::Stay(RenderRequest::Fast)
    }

    fn confirm(&self) -> Outcome {
        if self.selected == MenuItem::ContinueReading {
            return self
                .continue_book
                .as_ref()
                .map(|book| {
                    Outcome::Push(ActivityKind::Reader {
                        path: book.path.clone(),
                    })
                })
                .unwrap_or(Outcome::Stay(RenderRequest::None));
        }
        Outcome::Push(self.selected.target())
    }
}

fn load_continue_book(storage: &mut dyn Storage) -> Option<ContinueBook> {
    let recents = RecentBooks::load(storage).ok()?;
    let path = recents.paths().first().cloned();
    let _ = recents.save(storage);
    let path = path?;
    let meta = book::book_meta(&path, storage).unwrap_or_default();
    let title = meta
        .title
        .unwrap_or_else(|| String::from(display_name(&path)));
    let author = meta.author.unwrap_or_default();
    let cover = book::book_cover(&path, storage);
    Some(ContinueBook {
        path,
        title,
        author,
        cover,
    })
}

impl Activity for HomeActivity {
    fn name(&self) -> &'static str {
        "home"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::Action(InputEvent::Press(Button::Down | Button::Right)) => {
                self.select(self.selected.next(self.continue_book.is_some()))
            }
            Event::Action(InputEvent::Press(Button::Up | Button::Left)) => {
                self.select(self.selected.prev(self.continue_book.is_some()))
            }
            Event::Action(InputEvent::Press(Button::Confirm)) => self.confirm(),
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    /// Menu rows deliberately keep the compact 10x20 mono font (the larger
    /// u8g2 sizes are for reading surfaces like About) — verified comfortable
    /// on the device.
    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let mut children = Vec::new();
        if children
            .try_reserve_exact(if self.continue_book.is_some() { 9 } else { 8 })
            .is_err()
        {
            return Widget::Skip;
        }
        children.push(widgets::text(
            Cow::Borrowed(FIRMWARE_NAME),
            Font::Title,
            Align::Center,
        ));
        children.push(Widget::Spacer { height: 40 });

        if let Some(book) = &self.continue_book {
            children.push(widgets::book_preview(
                &book.title,
                &book.author,
                book.cover.as_ref(),
                self.selected == MenuItem::ContinueReading,
                ctx.dimensions.width - 2 * METRICS.margin as u32,
            ));
        }
        for item in MenuItem::FIXED {
            let selected = item == self.selected;
            children.push(Widget::MenuRow {
                label: item.label(),
                selected,
                height: MENU_ROW_HEIGHT,
            });
        }

        // Device line under the menu.
        children.push(Widget::Spacer { height: 40 });
        children.push(widgets::text(
            Cow::Borrowed(ctx.model.name()),
            Font::Small,
            Align::Center,
        ));

        Widget::Column {
            spacing: 0,
            main_align: MainAlign::Start,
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
    fn scene_opens_with_the_title() {
        let home = HomeActivity {
            selected: MenuItem::Library,
            continue_book: None,
        };
        let elements = scene_elements(&home);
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
        for selected in MenuItem::FIXED {
            let home = HomeActivity {
                selected,
                continue_book: None,
            };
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
            continue_book: None,
        };
        let second = HomeActivity {
            selected: MenuItem::Library.next(false),
            continue_book: None,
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
    fn valid_recent_book_is_the_selected_first_row() {
        let mut storage = MemStorage::default();
        storage.seed("/Books/Long Walk.txt", b"book");
        storage.seed(RECENT_PATH, b"/Books/Long Walk.txt\n");

        let home = HomeActivity::new(&mut storage);
        assert_eq!(home.selected, MenuItem::ContinueReading);
        assert_eq!(
            home.confirm(),
            Outcome::Push(ActivityKind::Reader {
                path: String::from("/Books/Long Walk.txt")
            })
        );
        let elements = scene_elements(&home);
        let texts: Vec<&str> = elements
            .iter()
            .filter_map(|element| match element {
                Element::Text { text, .. } => Some(text.as_ref()),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&"Long Walk"));
        assert!(!texts.contains(&"Continue reading"));
        assert!(matches!(
            elements.first(),
            Some(Element::Text { text, font: Font::Title, .. }) if text.as_ref() == FIRMWARE_NAME
        ));
    }

    #[test]
    fn missing_recents_are_pruned_before_home_chooses_the_fallback() {
        let mut storage = MemStorage::default();
        storage.seed("/kept.txt", b"book");
        storage.seed(RECENT_PATH, b"/missing.txt\n/kept.txt\n");

        let home = HomeActivity::new(&mut storage);

        assert_eq!(
            home.continue_book.as_ref().map(|book| book.path.as_str()),
            Some("/kept.txt")
        );
        assert_eq!(
            storage.files.get(RECENT_PATH).map(Vec::as_slice),
            Some(b"/kept.txt\n".as_slice())
        );
    }
}
