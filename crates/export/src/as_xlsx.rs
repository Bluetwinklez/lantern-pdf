//! SpreadsheetML export of tables and text lines from PDF page layout.

use std::borrow::Cow;
use std::fmt::Write as _;

use lantern_xml::Writer;
use lantern_zip::{Compression, Writer as ZipWriter};

use crate::{Page, layout::paragraphs, reading_order, tables};

const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const OFFICE_RELS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PACKAGE_RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT_TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const WORKBOOK_TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml";
const SHEET_TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml";
const MAX_ROWS: usize = 1_048_576;
/// A worksheet has columns A to XFD.
const MAX_COLUMNS: usize = 16_384;
/// The most UTF-16 units one cell can hold.
const MAX_CELL_UNITS: usize = 32_767;

/// Write one workbook of extracted tables. A worksheet without tables uses one row per text line.
/// Per-page mode uses the source page numbers as sheet names. In combined mode, a blank row
/// separates adjacent tables. An empty result signals a worksheet limit or ZIP failure.
pub fn xlsx(pages: &[Page], per_page: bool) -> Vec<u8> {
    xlsx_package(pages, per_page).unwrap_or_default()
}

fn xlsx_package(pages: &[Page], per_page: bool) -> Option<Vec<u8>> {
    let mut zip = ZipWriter::default();
    let compression = Compression::Deflated;
    let mut types = Writer::document();
    types.tag("Types").attr("xmlns", CONTENT_TYPES).open();
    types.tag("Default").attr("Extension", "rels").attr("ContentType", "application/vnd.openxmlformats-package.relationships+xml").empty();
    types.tag("Override").attr("PartName", "/xl/workbook.xml").attr("ContentType", WORKBOOK_TYPE).empty();

    let mut root = Writer::document();
    root.tag("Relationships").attr("xmlns", PACKAGE_RELS).open();
    relationship(&mut root, "rId1", "officeDocument", "xl/workbook.xml");
    zip.add("_rels/.rels", root.finish().as_bytes(), compression).ok()?;

    let mut workbook = Writer::document();
    workbook.tag("workbook").attr("xmlns", MAIN).attr("xmlns:r", OFFICE_RELS).open();
    workbook.tag("sheets").open();
    let mut rels = Writer::document();
    rels.tag("Relationships").attr("xmlns", PACKAGE_RELS).open();

    let count = if per_page { pages.len().max(1) } else { 1 };
    for index in 0..count {
        let n = index + 1;
        let id = format!("rId{n}");
        let path = format!("worksheets/sheet{n}.xml");
        let entry = format!("xl/{path}");
        let pages = if per_page { pages.get(index).map(std::slice::from_ref).unwrap_or_default() } else { pages };
        let xml = worksheet(pages)?;
        zip.add(&entry, xml.as_bytes(), compression).ok()?;
        workbook.tag("sheet").attr("name", n).attr("sheetId", n).attr("r:id", &id).empty();
        relationship(&mut rels, &id, "worksheet", &path);
        types.tag("Override").attr("PartName", format_args!("/{entry}")).attr("ContentType", SHEET_TYPE).empty();
    }
    zip.add("[Content_Types].xml", types.finish().as_bytes(), compression).ok()?;
    zip.add("xl/workbook.xml", workbook.finish().as_bytes(), compression).ok()?;
    zip.add("xl/_rels/workbook.xml.rels", rels.finish().as_bytes(), compression).ok()?;
    zip.finish().ok()
}

fn relationship(xml: &mut Writer, id: &str, kind: &str, target: &str) {
    xml.tag("Relationship").attr("Id", id).attr("Type", format_args!("{OFFICE_RELS}/{kind}")).attr("Target", target).empty();
}

fn worksheet(pages: &[Page]) -> Option<String> {
    let mut xml = Writer::document();
    xml.tag("worksheet").attr("xmlns", MAIN).open();
    xml.tag("sheetData").open();
    let mut merges = Vec::new();
    let mut row = 0;
    for page in pages {
        for table in tables(&page.blocks, &page.rules).0 {
            if row > 0 {
                row += 1;
            }
            for cells in table.rows {
                row += 1;
                if row > MAX_ROWS {
                    return None;
                }
                xml.tag("row").attr("r", row).open();
                let mut column = 0;
                for cell in cells {
                    let span = cell.span;
                    // Cells past column XFD are dropped, as Excel could not open them.
                    if !cell.text.is_empty() && column < MAX_COLUMNS {
                        let pos = address(column, row);
                        if let Some(value) = number(&cell.text) {
                            xml.tag("c").attr("r", &pos).open();
                            xml.tag("v").text(value);
                            xml.close();
                        } else {
                            inline_string(&mut xml, &pos, &cell.text);
                        }
                        if span > 1 && column + span <= MAX_COLUMNS {
                            merges.push(format!("{pos}:{}", address(column + span - 1, row)));
                        }
                    }
                    column += span;
                }
                xml.close();
            }
        }
    }
    if row == 0 {
        for page in pages {
            for text in text_in_reading_order(page) {
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    row += 1;
                    if row > MAX_ROWS {
                        return None;
                    }
                    xml.tag("row").attr("r", row).open();
                    inline_string(&mut xml, &address(0, row), line);
                    xml.close();
                }
            }
        }
    }
    xml.close();
    if !merges.is_empty() {
        xml.tag("mergeCells").attr("count", merges.len()).open();
        for range in merges {
            xml.tag("mergeCell").attr("ref", range).empty();
        }
        xml.close();
    }
    Some(xml.finish())
}

fn inline_string(xml: &mut Writer, position: &str, text: &str) {
    xml.tag("c").attr("r", position).attr("t", "inlineStr").open();
    xml.tag("is").open();
    xml.tag("t").attr("xml:space", "preserve").text(&cell_text(text));
    xml.close();
    xml.close();
}

fn text_in_reading_order(page: &Page) -> Vec<String> {
    let mut blocks = Cow::Borrowed(page.blocks.as_slice());
    if !page.line_text.is_empty() {
        for (block, text) in blocks.to_mut().iter_mut().zip(&page.line_text) {
            block.text.clone_from(text);
        }
    }
    let parts = paragraphs(&blocks, &[])
        .into_iter()
        .filter_map(|runs| {
            let first = runs.first()?.block;
            let mut rect = first.rect;
            let mut text = String::new();
            for run in runs {
                rect[2] = rect[2].max(run.block.rect[2]);
                text.push_str(&run.text);
            }
            Some((rect, first.size, text))
        })
        .collect();
    reading_order(page, parts)
}

fn address(mut column: usize, row: usize) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from(b'A' + (column % 26) as u8));
        if column < 26 {
            break;
        }
        column = column / 26 - 1;
    }
    let mut address: String = digits.into_iter().rev().collect();
    let _ = write!(address, "{row}");
    address
}

/// Only unambiguous decimal literals that fit spreadsheet precision become numbers. Leading
/// zeroes, long identifiers, locale-dependent punctuation and formula-like text stay strings.
fn number(text: &str) -> Option<&str> {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (integer, fraction) = unsigned.split_once('.').map_or((unsigned, None), |(i, f)| (i, Some(f)));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(integer)
        && (integer.len() == 1 || !integer.starts_with('0'))
        && fraction.is_none_or(digits)
        && integer.len() + fraction.map_or(0, str::len) <= 15)
        .then(|| text.strip_prefix('+').unwrap_or(text))
}

/// Protect literal escape sequences and encode characters that cannot be written literally in
/// a SpreadsheetML string, including carriage returns (XML normalizes them).
/// Text longer than a cell can hold is cut at the limit instead of failing the export.
fn cell_text(text: &str) -> Cow<'_, str> {
    let text = truncate_cell(text);
    let escape = |tail: &str| {
        tail.as_bytes().get(..7).is_some_and(|b| b.starts_with(b"_x") && b[2..6].iter().all(u8::is_ascii_hexdigit) && b[6] == b'_')
    };
    if !text.contains("_x") && text.chars().all(|c| c != '\r' && lantern_xml::is_xml_char(c)) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.char_indices() {
        if c == '_' && escape(&text[i..]) {
            out.push_str("_x005F_");
        } else if c == '\r' || !lantern_xml::is_xml_char(c) {
            let _ = write!(out, "_x{:04X}_", u32::from(c));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// The longest prefix of `text` that fits in one cell (32,767 UTF-16 units).
fn truncate_cell(text: &str) -> &str {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        units += c.len_utf16();
        if units > MAX_CELL_UNITS {
            return &text[..i];
        }
    }
    text
}

#[cfg(test)]
mod limits {
    use super::*;

    #[test]
    fn long_cells_are_cut_at_the_limit_and_columns_end_at_xfd() {
        let long = "a".repeat(40_000);
        assert_eq!(cell_text(&long).encode_utf16().count(), MAX_CELL_UNITS);
        // A pair of UTF-16 units is never split.
        let emoji = format!("{}{}", "a".repeat(MAX_CELL_UNITS - 1), "\u{1F600}");
        assert_eq!(truncate_cell(&emoji).encode_utf16().count(), MAX_CELL_UNITS - 1);
        assert_eq!(truncate_cell("short"), "short");
        assert_eq!(address(MAX_COLUMNS - 1, 1), "XFD1");
    }
}
