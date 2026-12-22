// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Compare files: the text differences between two open documents, a report, and the
//! differences marked as comments in the newer one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use lantern_pdf_cos::ObjRef;
use lantern_pdf_render::{PageInfo, PageRenderer, RenderConfig, RenderRequest, RequestKind};

pub use lantern_pdf_compare::{Change, Comparison, Kind, Side};
// How far Office export reads into form XObjects; `OfficeExport::truncated_pages` lists the pages
// that draw more.
pub use lantern_pdf_edit::{MAX_FORM_DEPTH, MAX_FORM_VISITS};

use crate::{DocId, Edit, EditError, Markup, NewAnnotation, NoteIcon, Session, Shape};

/// Most bytes of encoded pictures one Office export prepares, counting each image object once
/// (the Word and PowerPoint writers keep at most 512 MiB of them as well).
pub const MAX_EXPORT_IMAGE_BYTES: usize = 512 << 20;

/// Regions that differ visually, as (0-based page, user-space box in the newer document).
pub type VisualChanges = Vec<(usize, [f64; 4])>;

/// A comparison snapshot that can be sent to a worker without moving the open documents.
pub struct CompareJob {
    old: CompareInput,
    new: CompareInput,
}

struct CompareInput {
    bytes: Arc<Vec<u8>>,
    config: RenderConfig,
    pages: Vec<PageInfo>,
}

impl CompareInput {
    fn snapshot(doc: &crate::Document) -> Self {
        Self { bytes: doc.bytes.clone(), config: compare_config(doc), pages: doc.info.pages.clone() }
    }

    fn renderer(&self) -> PageRenderer {
        PageRenderer::new(self.bytes.clone(), self.config.clone())
    }
}

impl CompareJob {
    /// Compare text and rasterize only the requested page pairs (empty: all pairs).
    /// Progress reports the number of pairs rendered and the total.
    pub fn run(self, pages: &[usize], progress: impl FnMut(usize, usize)) -> Result<(Comparison, VisualChanges), EditError> {
        let (mut a, mut b) = (self.old.renderer(), self.new.renderer());
        let text = lantern_pdf_compare::compare(&words(&mut a, &self.old.pages), &words(&mut b, &self.new.pages));
        let visual = compare_visual(&mut a, &mut b, self.old.pages.len(), &self.new.pages, 72.0, pages, progress)?;
        Ok((retain_pages(text, pages), visual))
    }
}

fn compare_config(doc: &crate::Document) -> RenderConfig {
    RenderConfig { password: doc.password.as_deref().map(Arc::from), ..Default::default() }
}

fn words(renderer: &mut PageRenderer, pages: &[PageInfo]) -> Vec<lantern_pdf_compare::Word> {
    let mut out = Vec::new();
    for (page, info) in pages.iter().enumerate() {
        let res = renderer.render(RenderRequest { page, kind: RequestKind::Text, scale: 1.0, ..Default::default() });
        if let Some(t) = res.text {
            out.extend(crate::js::page_words(&t, info).into_iter().map(|(text, rect)| lantern_pdf_compare::Word { text, page, rect }));
        }
    }
    out
}

fn retain_pages(mut comparison: Comparison, pages: &[usize]) -> Comparison {
    if !pages.is_empty() {
        comparison.changes.retain(|ch| pages.iter().any(|page| (ch.new.page..=ch.new.last_page).contains(page)));
    }
    comparison
}

fn compare_visual(
    old: &mut PageRenderer,
    new: &mut PageRenderer,
    old_count: usize,
    new_pages: &[PageInfo],
    dpi: f32,
    pages: &[usize],
    mut progress: impl FnMut(usize, usize),
) -> Result<VisualChanges, EditError> {
    let selected: HashSet<_> = pages.iter().copied().collect();
    let pairs: Vec<_> = (0..old_count.min(new_pages.len())).filter(|page| selected.is_empty() || selected.contains(page)).collect();
    let total = pairs.len();
    progress(0, total);
    let scale = dpi.clamp(18.0, 150.0) / 72.0;
    let mut out = Vec::new();
    for (done, page) in pairs.into_iter().enumerate() {
        let info = &new_pages[page];
        let req = RenderRequest { page, scale, ..Default::default() };
        let x = old.render(req);
        if let Some(error) = x.error {
            return Err(EditError::Invalid(format!("Could not render page {} of the older document: {error}", page + 1)));
        }
        let y = new.render(req);
        if let Some(error) = y.error {
            return Err(EditError::Invalid(format!("Could not render page {} of the newer document: {error}", page + 1)));
        }
        let s = y.width as f32 / info.width.max(1e-3);
        for r in lantern_pdf_compare::visual_regions((&y.rgba, y.width, y.height), (&x.rgba, x.width, x.height), 24) {
            let p = info.view_to_user(r[0] as f32 / s, r[1] as f32 / s);
            let q = info.view_to_user(r[2] as f32 / s, r[3] as f32 / s);
            out.push((page, [p[0].min(q[0]) as f64, p[1].min(q[1]) as f64, p[0].max(q[0]) as f64, p[1].max(q[1]) as f64]));
        }
        progress(done + 1, total);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_compare_rasterizes_only_requested_page_pairs() {
        let mut session = Session::new();
        let old = session.create_blank(200.0, 300.0, 4).unwrap();
        let id = session.open("new.pdf", None, old.clone(), None).unwrap();
        let shape = Shape::Rectangle { rect: [20.0, 20.0, 150.0, 120.0] };
        let style = crate::Style::default_for(&shape);
        session.apply(id, Edit::AddAnnotation(NewAnnotation { page: 2, shape, style, contents: String::new(), author: String::new() })).unwrap();
        let new = session.save_bytes(id).unwrap();
        let pages = &session.get(id).unwrap().info.pages;
        let (mut a, mut b) = (PageRenderer::new(old, RenderConfig::default()), PageRenderer::new(new, RenderConfig::default()));
        let mut counts = Vec::new();
        let visual = compare_visual(&mut a, &mut b, 4, pages, 72.0, &[2], |done, total| counts.push((done, total))).unwrap();
        assert!(!visual.is_empty() && visual.iter().all(|(page, _)| *page == 2));
        assert_eq!((a.stats().rasterizations, b.stats().rasterizations), (1, 1));
        assert_eq!(counts, [(0, 1), (1, 1)]);
    }

    #[test]
    fn visual_render_error_reaches_the_compare_job_result() {
        let mut session = Session::new();
        let bytes = session.create_blank(200.0, 300.0, 3).unwrap();
        let old = session.open("old.pdf", None, bytes.clone(), None).unwrap();
        let new = session.open("new.pdf", None, bytes, None).unwrap();
        let mut job = session.compare_job(old, new).unwrap();
        job.new.bytes = Arc::new(Vec::new());
        let result = job.run(&[1], |_, _| {});
        assert!(matches!(
            result,
            Err(EditError::Invalid(message)) if message == "Could not render page 2 of the newer document: the document could not be parsed"
        ));
    }
}

/// Acrobat's compare colours: replaced blue, inserted green, deleted red.
pub fn colour(kind: Kind) -> crate::Rgb {
    match kind {
        Kind::Replaced => [0.2, 0.45, 0.95],
        Kind::Inserted => [0.2, 0.75, 0.3],
        Kind::Deleted => [0.9, 0.25, 0.25],
    }
}

impl crate::Document {
    /// Standards ▸ Verify PDF/A: the rules the document breaks for `level`.
    pub fn pdfa_verify(&self, level: lantern_pdf_preflight::Level) -> Vec<lantern_pdf_preflight::Issue> {
        self.editor.as_ref().map(|e| lantern_pdf_preflight::verify(&e.cos, level)).unwrap_or_default()
    }

    /// A read-only PDF/X screening result, when the document's objects could be opened.
    pub fn pdfx_inspect(&self) -> Option<lantern_pdf_preflight::pdfx::Inspection> {
        self.editor.as_ref().map(|editor| lantern_pdf_preflight::pdfx::inspect(&editor.cos))
    }

    /// The standards the document declares (Standards panel).
    pub fn standards(&self) -> lantern_pdf_preflight::Declared {
        self.editor.as_ref().map(|e| lantern_pdf_preflight::declared(&e.cos)).unwrap_or_default()
    }

    /// Every word of the document in reading order, with page and box.
    pub fn words(&self) -> Vec<lantern_pdf_compare::Word> {
        words(&mut PageRenderer::new(self.bytes.clone(), compare_config(self)), &self.info.pages)
    }
}

impl Session {
    /// Compare files: the text differences from document `old` to document `new`. The result
    /// carries both documents' text, so both must allow copying it.
    pub fn compare(&self, old: DocId, new: DocId) -> Result<Comparison, EditError> {
        let a = self.get(old).ok_or(EditError::NoDocument)?;
        let b = self.get(new).ok_or(EditError::NoDocument)?;
        a.check_copying()?;
        b.check_copying()?;
        Ok(lantern_pdf_compare::compare(&a.words(), &b.words()))
    }

    /// [`Session::compare`], keeping the changes on `pages` of `new` (0-based; empty: every page).
    pub fn compare_pages(&self, old: DocId, new: DocId, pages: &[usize]) -> Result<Comparison, EditError> {
        self.compare(old, new).map(|c| retain_pages(c, pages))
    }

    /// Capture both documents for a background comparison, after checking copying permissions.
    pub fn compare_job(&self, old: DocId, new: DocId) -> Result<CompareJob, EditError> {
        let a = self.get(old).ok_or(EditError::NoDocument)?;
        let b = self.get(new).ok_or(EditError::NoDocument)?;
        a.check_copying()?;
        b.check_copying()?;
        Ok(CompareJob { old: CompareInput::snapshot(a), new: CompareInput::snapshot(b) })
    }

    /// Visual compare: regions where page n of `new` looks different from page n of `old`
    /// (rendered at `dpi`), as (page, user-space box in `new`).
    pub fn compare_visual(&self, old: DocId, new: DocId, dpi: f32) -> Result<VisualChanges, EditError> {
        let a = self.get(old).ok_or(EditError::NoDocument)?;
        let b = self.get(new).ok_or(EditError::NoDocument)?;
        let mut ra = PageRenderer::new(a.bytes.clone(), compare_config(a));
        let mut rb = PageRenderer::new(b.bytes.clone(), compare_config(b));
        compare_visual(&mut ra, &mut rb, a.info.pages.len(), &b.info.pages, dpi, &[], |_, _| {})
    }

    /// The compare report as a new PDF (not opened).
    pub fn compare_report(&self, old: DocId, new: DocId) -> Result<Arc<Vec<u8>>, EditError> {
        self.compare_report_of(old, new, &[])
    }

    /// [`Session::compare_report`] of the changes on `pages` ([`Session::compare_pages`]).
    pub fn compare_report_of(&self, old: DocId, new: DocId, pages: &[usize]) -> Result<Arc<Vec<u8>>, EditError> {
        let c = self.compare_pages(old, new, pages)?;
        let name = |id| self.get(id).map(|d| d.name.clone()).unwrap_or_default();
        self.create_report("Compare Report", &lantern_pdf_compare::report(&c, &name(old), &name(new)))
    }

    /// Mark the differences in `new` as comments: highlights over replaced and inserted text
    /// (blue, green) and a note where text was deleted (red), authored "Compare". One undoable
    /// step; returns how many comments were added.
    pub fn mark_differences(&mut self, old: DocId, new: DocId) -> Result<usize, EditError> {
        self.mark_differences_of(old, new, &[])
    }

    /// [`Session::mark_differences`] of the changes on `pages` ([`Session::compare_pages`]).
    pub fn mark_differences_of(&mut self, old: DocId, new: DocId, pages: &[usize]) -> Result<usize, EditError> {
        let c = self.compare_pages(old, new, pages)?;
        let mut edits = Vec::new();
        for ch in &c.changes {
            let color = colour(ch.kind);
            let contents = match ch.kind {
                Kind::Replaced => format!("Replaced: \"{}\" with \"{}\"", ch.old.text, ch.new.text),
                Kind::Inserted => format!("Inserted: \"{}\"", ch.new.text),
                Kind::Deleted => format!("Deleted: \"{}\"", ch.old.text),
            };
            let shape = if ch.new.rects.is_empty() {
                let Some(r) = ch.new.near else { continue };
                Shape::Note { at: [r[0], r[3]], icon: NoteIcon::Note }
            } else {
                Shape::TextMarkup {
                    kind: Markup::Highlight,
                    quads: ch.new.rects.iter().map(|r| [r[0], r[3], r[2], r[3], r[0], r[1], r[2], r[1]]).collect(),
                }
            };
            let mut style = crate::Style::default_for(&shape);
            style.color = color;
            edits.push(Edit::AddAnnotation(NewAnnotation { page: ch.new.page, shape, style, contents, author: "Compare".into() }));
        }
        let n = edits.len();
        if n > 0 {
            self.apply(new, Edit::Batch { label: "Mark differences".into(), edits })?;
        }
        Ok(n)
    }
}

/// Output format for document and table exports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfficeFormat {
    Docx,
    Pptx,
    Html,
    /// CSS-free HTML that preserves text and inline images but drops colours and layout styling.
    HtmlSimple,
    Rtf,
    Markdown,
    Xlsx,
    XlsxPerPage,
}

impl OfficeFormat {
    pub fn extension(self) -> &'static str {
        match self {
            OfficeFormat::Docx => "docx",
            OfficeFormat::Pptx => "pptx",
            OfficeFormat::Html => "html",
            OfficeFormat::HtmlSimple => "html",
            OfficeFormat::Rtf => "rtf",
            OfficeFormat::Markdown => "md",
            OfficeFormat::Xlsx | OfficeFormat::XlsxPerPage => "xlsx",
        }
    }

    pub fn from_extension(ext: &str) -> Option<OfficeFormat> {
        match ext.to_ascii_lowercase().as_str() {
            "docx" => Some(OfficeFormat::Docx),
            "pptx" => Some(OfficeFormat::Pptx),
            "html" | "htm" => Some(OfficeFormat::Html),
            "rtf" => Some(OfficeFormat::Rtf),
            "md" | "markdown" => Some(OfficeFormat::Markdown),
            "xlsx" => Some(OfficeFormat::Xlsx),
            _ => None,
        }
    }
}

/// A document or table export ([`crate::Document::export_office_checked`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OfficeExport {
    /// The exported file.
    pub bytes: Vec<u8>,
    /// Pages (0-based) that draw forms nested deeper than [`MAX_FORM_DEPTH`] or more of them
    /// than [`MAX_FORM_VISITS`], or pictures past [`MAX_EXPORT_IMAGE_BYTES`] or past what one export
    /// may decode: export stops reading there to stay bounded on hostile files, so the text and images of those forms, or
    /// those pictures, are missing from `bytes`. RTF also lists the pages that lost a picture to
    /// its own limits (it repeats a picture's data at every placement) or one whose rotation it
    /// couldn't bake in; their other content is kept. A picture no format can encode (a JPX image,
    /// say) is left out of every format without being listed.
    pub truncated_pages: Vec<usize>,
    /// Spreadsheet export only: cells whose text was cut at the 32,767-unit cell limit.
    pub cells_cut: usize,
    /// Spreadsheet export only: non-empty cells left out for sitting past column XFD.
    pub cells_dropped: usize,
}

/// Copy-on-write snapshot of the working content for a spreadsheet export job.
pub struct SpreadsheetSource {
    cos: lantern_pdf_cos::Document,
    pages: Vec<lantern_pdf_render::PageInfo>,
}

impl SpreadsheetSource {
    pub fn export(&self, per_page: bool) -> OfficeExport {
        let (pages, truncated_pages) = crate::Document::export_pages_from(
            &self.cos,
            &self.pages,
            false,
            0,
            &mut lantern_pdf_cos::ImageBudget::new(&self.cos),
            LineEnds::Rows,
        );
        let (bytes, notes) = lantern_pdf_export::xlsx_with_notes(&pages, per_page);
        OfficeExport { bytes, truncated_pages, cells_cut: notes.cells_cut, cells_dropped: notes.cells_dropped }
    }
}

/// What an exported paragraph's text has where its lines end on the page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnds {
    /// A space: a line that wrapped runs on.
    Joined,
    /// [`LineEnds::Joined`], and a newline where a line ended before the edge of the page's text.
    Breaks,
    /// [`LineEnds::Joined`], with every row of the page in `Page::line_text`.
    Rows,
}

/// An image object prepared for Office export: its file extension and encoded bytes, or why it is
/// left out (`Err(true)`: past [`MAX_EXPORT_IMAGE_BYTES`], or what the export may decode;
/// `Err(false)`: it can't be encoded).
type PreparedImage = Result<(&'static str, Arc<[u8]>), bool>;

/// Displayed points per user-space unit on `info`'s page (`/UserUnit`), 1 when the page has no
/// usable size.
pub(crate) fn display_unit(info: &lantern_pdf_render::PageInfo) -> f64 {
    let crop_width = f64::from(info.crop[2] - info.crop[0]);
    let display_width = f64::from(if info.rotation.is_multiple_of(180) { info.width } else { info.height });
    if crop_width > 0.0 && crop_width.is_finite() && display_width.is_finite() { display_width / crop_width } else { 1.0 }
}

/// Bold and italic as a font's name says them (`Arial-BoldItalicMT`).
pub(crate) fn weight_and_slant(base_font: &str) -> (bool, bool) {
    let f = base_font.to_ascii_lowercase();
    (f.contains("bold") || f.contains("black") || f.contains("heavy"), f.contains("italic") || f.contains("oblique"))
}

impl crate::Document {
    /// The pages as paragraphs and images (for Word, HTML and RTF export), including what
    /// form XObjects draw.
    pub fn export_pages(&self) -> Vec<lantern_pdf_export::Page> {
        self.export_pages_checked(true, MAX_EXPORT_IMAGE_BYTES).0
    }

    /// [`Self::export_pages`], and the pages whose forms were left partly unread or whose
    /// pictures went past `image_budget` bytes ([`OfficeExport::truncated_pages`]). Without
    /// `images` no picture is prepared.
    pub(crate) fn export_pages_checked(&self, images: bool, image_budget: usize) -> (Vec<lantern_pdf_export::Page>, Vec<usize>) {
        let Some(editor) = self.editor.as_ref() else { return (Vec::new(), Vec::new()) };
        self.export_pages_within(images, image_budget, &mut lantern_pdf_cos::ImageBudget::new(&editor.cos))
    }

    /// [`Self::export_pages_checked`], its pictures decoded within `image_work`, which is shared
    /// by the whole export: a picture past it is left out like one past `image_budget`.
    pub(crate) fn export_pages_within(
        &self,
        images: bool,
        image_budget: usize,
        image_work: &mut lantern_pdf_cos::ImageBudget,
    ) -> (Vec<lantern_pdf_export::Page>, Vec<usize>) {
        let Some(cos) = self.editor.as_ref().map(|e| &e.cos) else { return (Vec::new(), Vec::new()) };
        Self::export_pages_from(cos, &self.info.pages, images, image_budget, image_work, LineEnds::Joined)
    }

    fn export_pages_from(
        cos: &lantern_pdf_cos::Document,
        page_info: &[lantern_pdf_render::PageInfo],
        images: bool,
        image_budget: usize,
        image_work: &mut lantern_pdf_cos::ImageBudget,
        line_ends: LineEnds,
    ) -> (Vec<lantern_pdf_export::Page>, Vec<usize>) {
        let mut truncated = Vec::new();
        // Each image object is encoded once and shared by every place that draws it.
        let mut encoded: HashMap<ObjRef, PreparedImage> = HashMap::new();
        let mut image_bytes = image_budget;
        let pages = page_info
            .iter()
            .enumerate()
            .map(|(i, info)| {
                // Export uses the visible page in points, y up. Raw PDF coordinates include
                // CropBox offsets and precede /Rotate and /UserUnit.
                let visible_rect = |r: [f64; 4]| {
                    let a = info.user_to_view(r[0] as f32, r[1] as f32);
                    let b = info.user_to_view(r[2] as f32, r[3] as f32);
                    [a[0].min(b[0]) as f64, (info.height - a[1].max(b[1])) as f64, a[0].max(b[0]) as f64, (info.height - a[1].min(b[1])) as f64]
                };
                let unit = display_unit(info);
                let placed = if images { lantern_pdf_edit::reading_images(cos, i).unwrap_or_default() } else { Vec::new() };
                let (reading, broken) = if line_ends == LineEnds::Breaks {
                    let beside: Vec<[f64; 4]> = placed.iter().map(|im| im.rect).collect();
                    lantern_pdf_edit::reading_blocks_with_breaks(cos, i, &beside).unwrap_or_default()
                } else {
                    (lantern_pdf_edit::reading_blocks_checked(cos, i).unwrap_or_default(), Vec::new())
                };
                let mut broken = broken.into_iter();
                let forms_unread = reading.truncated;
                let mut line_text = Vec::new();
                let blocks = reading
                    .blocks
                    .into_iter()
                    .map(|b| {
                        // The text with its line breaks, where the format keeps them.
                        let text = broken.next().unwrap_or_else(|| b.text.clone());
                        (b, text)
                    })
                    .filter(|(b, _)| !b.text.trim().is_empty())
                    .map(|(b, text)| {
                        let (bold, italic) = weight_and_slant(&b.base_font);
                        // `text` is trimmed; the editor text keeps the source's own spaces.
                        let space_around = [b.editor_text.starts_with(char::is_whitespace), b.editor_text.ends_with(char::is_whitespace)];
                        if line_ends == LineEnds::Rows {
                            line_text.push(b.editor_text);
                        }
                        lantern_pdf_export::Block {
                            space_around,
                            text,
                            rect: visible_rect(b.rect),
                            size: b.size * unit,
                            bold,
                            italic,
                            color: b.color,
                            rotation: b.rotation - f64::from(info.rotation),
                        }
                    })
                    .collect();
                let mut over_budget = false;
                let images = placed
                    .iter()
                    .filter_map(|im| {
                        let object = im.object?;
                        let prepared = encoded.entry(object).or_insert_with(|| {
                            let refused = image_work.refused();
                            let (ext, bytes) =
                                lantern_pdf_create::image_file_within(cos, object, &mut *image_work).map_err(|_| image_work.refused() > refused)?;
                            image_bytes = image_bytes.checked_sub(bytes.len()).ok_or(true)?;
                            Ok((if ext == "jpg" { "jpg" } else { "png" }, Arc::from(bytes)))
                        });
                        over_budget |= matches!(prepared, Err(true));
                        let (ext, bytes) = prepared.clone().ok()?;
                        Some(lantern_pdf_export::Image {
                            ext,
                            bytes,
                            rect: visible_rect(im.rect),
                            size: [im.matrix[0].hypot(im.matrix[1]) * unit, im.matrix[2].hypot(im.matrix[3]) * unit],
                            rotation: im.matrix[1].atan2(im.matrix[0]).to_degrees() - f64::from(info.rotation),
                        })
                    })
                    .collect();
                if forms_unread || over_budget {
                    truncated.push(i);
                }
                // The page colour (Edit a PDF ▸ Background, a producer's page fill) for formats that keep one.
                let background = lantern_pdf_edit::page_background(cos, i).ok().flatten();
                // The ruled lines tell a drawn table from text that merely lines up (#5149).
                let rules = lantern_pdf_edit::page_rules(cos, i).unwrap_or_default().into_iter().map(visible_rect).collect();
                lantern_pdf_export::Page { width: info.width as f64, height: info.height as f64, blocks, images, background, rules, line_text }
            })
            .collect();
        (pages, truncated)
    }

    pub fn spreadsheet_source(&self) -> Option<SpreadsheetSource> {
        Some(SpreadsheetSource { cos: self.editor.as_ref()?.cos.clone(), pages: self.info.pages.to_vec() })
    }

    /// The document in the requested export format.
    pub fn export_office(&self, format: OfficeFormat) -> Vec<u8> {
        self.export_office_checked(format).bytes
    }

    /// [`Self::export_office`], and the pages whose text it had to leave out
    /// ([`OfficeExport::truncated_pages`]).
    pub fn export_office_checked(&self, format: OfficeFormat) -> OfficeExport {
        let spreadsheet = matches!(format, OfficeFormat::Xlsx | OfficeFormat::XlsxPerPage);
        let images = !spreadsheet && format != OfficeFormat::Markdown;
        let line_ends = match format {
            OfficeFormat::Xlsx | OfficeFormat::XlsxPerPage => LineEnds::Rows,
            OfficeFormat::Docx | OfficeFormat::Rtf | OfficeFormat::Html | OfficeFormat::HtmlSimple => LineEnds::Breaks,
            OfficeFormat::Pptx | OfficeFormat::Markdown => LineEnds::Joined,
        };
        let (pages, mut truncated_pages) = self.editor.as_ref().map_or_else(
            || (Vec::new(), Vec::new()),
            |editor| {
                Self::export_pages_from(
                    &editor.cos,
                    &self.info.pages,
                    images,
                    MAX_EXPORT_IMAGE_BYTES,
                    &mut lantern_pdf_cos::ImageBudget::new(&editor.cos),
                    line_ends,
                )
            },
        );
        let title = self.info.title.clone().unwrap_or_else(|| self.name.trim_end_matches(".pdf").to_string());
        // Word and HTML name the document's language (`/Lang`), so spelling is checked in it.
        let language = self.initial_view().language;
        let mut notes = lantern_pdf_export::XlsxNotes::default();
        let bytes = match format {
            OfficeFormat::Docx => lantern_pdf_export::docx_with_language(&pages, &title, language.as_deref()),
            OfficeFormat::Pptx => lantern_pdf_export::pptx(&pages, &title),
            OfficeFormat::Html => lantern_pdf_export::html_with_language(&pages, &title, language.as_deref()).into_bytes(),
            OfficeFormat::HtmlSimple => lantern_pdf_export::html_simple_with_language(&pages, &title, language.as_deref()).into_bytes(),
            OfficeFormat::Rtf => {
                let (rtf, omitted) = lantern_pdf_export::rtf_with_title_checked(&pages, &title);
                truncated_pages.extend(omitted);
                truncated_pages.sort_unstable();
                truncated_pages.dedup();
                rtf.into_bytes()
            }
            OfficeFormat::Markdown => lantern_pdf_export::markdown(&pages).into_bytes(),
            OfficeFormat::Xlsx | OfficeFormat::XlsxPerPage => {
                let (bytes, xlsx_notes) = lantern_pdf_export::xlsx_with_notes(&pages, format == OfficeFormat::XlsxPerPage);
                notes = xlsx_notes;
                bytes
            }
        };
        OfficeExport { bytes, truncated_pages, cells_cut: notes.cells_cut, cells_dropped: notes.cells_dropped }
    }
}
