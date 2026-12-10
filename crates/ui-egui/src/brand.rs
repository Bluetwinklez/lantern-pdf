// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! The Lantern mark, drawn from `assets/brand/lantern-mark.svg`.

use lantern::ui::contract::Show as _;
use lantern::ui::display::{Picture, PictureSize};

const MARK: &[u8] = include_bytes!("../../../assets/brand/lantern-mark.svg");

/// The square Lantern mark at `size`.
#[allow(dead_code)]
pub(crate) fn mark(ui: &mut egui::Ui, size: PictureSize) {
    let _ = Picture::svg("Lantern".to_string(), MARK).extent(size).show(ui);
}
