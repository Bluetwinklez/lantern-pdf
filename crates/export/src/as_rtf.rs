// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Rich Text Format through lantern-rtf's full writer (Bluetwinklez/lantern-libs#793): the pages are
//! mapped onto a `lantern_wordmodel::Document` ([`super::as_word`]), every page flowing.

use super::as_word::{Meta, flow_doc};
use super::layout::Page;

/// The body text's font, as Lantern PDF's RTF has always named it (a reader without Helvetica draws
/// it in its sans-serif, which the font table's `\fswiss` asks for).
const FONT: &str = "Helvetica";

/// The application the RTF names as its writer (`{\*\generator}`).
pub(crate) const GENERATOR: &str = "Lantern PDF";

/// Rich Text Format: paragraphs with their sizes, bold, italic and colours, headings, tables,
/// pictures, and each page in a section of its own size.
pub fn rtf(pages: &[Page]) -> String {
    rtf_with_title(pages, "")
}

/// [`rtf`] with the document's title (`\info\title`).
pub fn rtf_with_title(pages: &[Page], title: &str) -> String {
    rtf_with_title_checked(pages, title).0
}

/// [`rtf_with_title`], and the pages (0-based) that lost a picture: one past the RTF's limits on
/// its pictures, or one it couldn't prepare. Those pages keep their other content.
pub fn rtf_with_title_checked(pages: &[Page], title: &str) -> (String, Vec<usize>) {
    let (doc, omitted) = flow_doc(pages, &Meta { title, language: None, font: FONT });
    (lantern_rtf::doc::export_with_generator(&doc, GENERATOR), omitted)
}
