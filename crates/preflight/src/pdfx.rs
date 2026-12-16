// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Read-only PDF/X screening for a small set of checks shared by print workflows.

use lantern_pdf_cos::{Document, Object};

/// Findings common to PDF/X-1a and PDF/X-4, plus a transparency warning for PDF/X-1a.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inspection {
    pub encrypted: bool,
    pub has_print_intent: bool,
    pub has_embedded_profile: bool,
    /// First page with a resource that can paint transparently, zero-based.
    pub transparent_page: Option<usize>,
}

/// Inspect the output-intent dictionaries and reuse the bounded PDF/A transparency walk.
/// The presence of a profile stream does not establish that it contains a usable ICC profile.
pub fn inspect(doc: &Document) -> Inspection {
    let mut result = Inspection { encrypted: doc.trailer().get(b"Encrypt").is_some(), ..Inspection::default() };
    let catalog = super::catalog(doc);
    let intents = catalog.get(b"OutputIntents").map(|value| doc.resolve(value));
    if let Some(intents) = intents.as_deref().and_then(Object::as_array) {
        for intent in intents {
            let resolved = doc.resolve(intent);
            let Some(dict) = resolved.as_dict() else { continue };
            if dict.get(b"S").is_none_or(|value| doc.resolve(value).as_name() != Some(b"GTS_PDFX")) {
                continue;
            }
            result.has_print_intent = true;
            result.has_embedded_profile |= dict.get(b"DestOutputProfile").is_some_and(|value| matches!(&*doc.resolve(value), Object::Stream(_)));
        }
    }
    let mut shared = super::transparency::Shared::default();
    result.transparent_page =
        lantern_pdf_model::pages(doc).iter().position(|page| super::transparency::page_painting(doc, &page.dict, &mut shared).paints_transparently);
    result
}
