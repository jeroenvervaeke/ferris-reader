//! Ferris logo sized for the Home layout.

use crate::doc::ImageId;
use crate::layout::Widget;
use crate::render::{ImageData, StaticBwImage};
use crate::typography::Align;

const HOME_LOGO: StaticBwImage =
    StaticBwImage::new(176, 134, include_bytes!("../../../assets/logo-home.2bpp"));

#[must_use]
pub fn home_logo() -> Widget<'static> {
    Widget::Image {
        id: ImageId::NONE,
        w: u32::from(HOME_LOGO.width()),
        h: u32::from(HOME_LOGO.height()),
        align: Align::Center,
        data: ImageData::Static(HOME_LOGO),
    }
}
