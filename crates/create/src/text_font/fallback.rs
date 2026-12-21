// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
use std::collections::HashMap;
use std::fmt::Write as _;

use lantern_pdf_cos::{Dict, Document, Object};
use lantern_pdf_fonts::shaped_text::{GLYPHS_PER_FONT, add_face_glyph_font};
use lantern_pdf_fonts::source_shaping::{ShapedRun, shape_directional, visual_runs};
use lantern_pdf_fonts::{EmbeddedFace, LANTERN_FONTS, embedding};

use super::{face, layout, undrawable_message};
use crate::CreateError;

/// Faces and the selected face of each character in this document.
pub(crate) struct Fallback {
    faces: Vec<&'static EmbeddedFace>,
    selected: HashMap<char, usize>,
}

impl Fallback {
    /// Inter remains the first choice for its glyphs. Try bundled CJK faces next, then other
    /// scripts, preferring regular Noto faces where available. Only use exportable outlines.
    pub(crate) fn new(text: &str) -> Result<Self, CreateError> {
        let mut bundled: Vec<_> = LANTERN_FONTS.iter().filter(|f| f.index == 0).collect();
        bundled.sort_by_key(|f| {
            let cjk = f.scripts.iter().any(|s| matches!(s.split('-').next(), Some("Hani" | "Hans" | "Hant" | "Jpan" | "Kore" | "Hang")));
            (!cjk, !f.family.starts_with("Noto "), f.style != "Regular")
        });
        let faces: Vec<_> = face().into_iter().chain(bundled).collect();
        let mut valid = vec![None; faces.len()];
        let mut selected = HashMap::new();
        // Tabs are expanded before line layout, so their spaces also need a face.
        for (line, row) in text.split('\n').enumerate() {
            for c in row.chars().filter_map(|c| if c == '\t' { Some(' ') } else { (!layout(c)).then_some(c) }) {
                if selected.contains_key(&c) {
                    continue;
                }
                let mut buf = [0; 4];
                let ch: &str = c.encode_utf8(&mut buf);
                let found = faces.iter().enumerate().position(|(i, f)| {
                    !c.is_control()
                        && valid[i] != Some(false)
                        && embedding::covers(f.bytes, ch)
                        && *valid[i].get_or_insert_with(|| embedding::validate_outline_source(f.bytes).is_ok())
                });
                let Some(index) = found else {
                    return Err(CreateError::Invalid(undrawable_message(line + 1, c)));
                };
                selected.insert(c, index);
            }
        }
        Ok(Self { faces, selected })
    }

    fn runs(&self, line: &str) -> Result<Vec<(usize, ShapedRun)>, CreateError> {
        let mut runs = Vec::new();
        for (range, rtl) in visual_runs(line) {
            let text = &line[range];
            let mut spans = Vec::new();
            let mut start = 0;
            let mut previous = None;
            for (at, c) in text.char_indices() {
                let selected = self.selected.get(&c).copied().ok_or_else(|| CreateError::Invalid(format!("unmapped character U+{:04X}", u32::from(c))))?;
                if let Some(index) = previous.filter(|&index| index != selected) {
                    spans.push((index, &text[start..at]));
                    start = at;
                }
                previous = Some(selected);
            }
            if let Some(index) = previous {
                spans.push((index, &text[start..]));
            }
            if rtl {
                spans.reverse();
            }
            for (index, span) in spans {
                let run = shape_directional(self.faces[index].bytes, span, rtl).map_err(CreateError::Invalid)?;
                runs.push((index, run));
            }
        }
        Ok(runs)
    }

    pub(crate) fn width(&self, text: &str, size: f64) -> f64 {
        if text == " " && !self.selected.contains_key(&' ') {
            // The wrapper measures a space even for input with no spaces to place.
            return 0.0;
        }
        // A word may exceed the shaper's row budget. Let the wrapper break it down and report any
        // shaping failure that remains when the resulting rows are drawn.
        self.runs(text).map_or(f64::INFINITY, |runs| runs.iter().map(|(_, run)| run.advance).sum::<f64>() * size)
    }

    /// Lay out the pages and embed the used glyphs, with one code per distinct glyph and
    /// Unicode cluster. ActualText restores typing order when the glyphs read back differently.
    pub(crate) fn draw(
        &self,
        doc: &mut Document,
        pages: Vec<Vec<String>>,
        size: f64,
        margin: f64,
        top: f64,
        line_h: f64,
    ) -> Result<(Dict, Vec<Vec<u8>>), CreateError> {
        let mut mappings = vec![Vec::new(); self.faces.len()];
        let mut codes: Vec<HashMap<(String, u32), usize>> = vec![HashMap::new(); self.faces.len()];
        let mut pages_out = Vec::with_capacity(pages.len());
        for lines in pages {
            let mut out = String::from("BT\n");
            let mut current_font = None;
            for (row, line) in lines.iter().enumerate() {
                let y = top - row as f64 * line_h;
                let mut x = margin;
                let runs = self.runs(line)?;
                let needs_actual_text = !runs.iter().flat_map(|(_, run)| run.glyphs.iter().flat_map(|glyph| glyph.text.bytes())).eq(line.bytes());
                if needs_actual_text {
                    out.push_str("/Span <</ActualText <FEFF");
                    for unit in line.encode_utf16() {
                        let _ = write!(out, "{unit:04X}");
                    }
                    out.push_str(">>> BDC\n");
                }
                for (index, run) in runs {
                    for glyph in run.glyphs {
                        let key = (glyph.text.clone(), glyph.id.to_u32());
                        let slot = *codes[index].entry(key).or_insert_with(|| {
                            let slot = mappings[index].len();
                            mappings[index].push((glyph.text, glyph.id.to_u32()));
                            slot
                        });
                        let bank = slot / GLYPHS_PER_FONT;
                        let code = slot % GLYPHS_PER_FONT + 1;
                        if current_font != Some((index, bank)) {
                            let _ = writeln!(out, "/F{index}_{bank} {size} Tf");
                            current_font = Some((index, bank));
                        }
                        let gx = x + glyph.position[0] * size;
                        let gy = y + glyph.position[1] * size;
                        let _ = writeln!(out, "1 0 0 1 {gx:.3} {gy:.3} Tm <{code:02X}> Tj");
                    }
                    x += run.advance * size;
                }
                if needs_actual_text {
                    out.push_str("EMC\n");
                }
            }
            out.push_str("ET\n");
            pages_out.push(out.into_bytes());
        }
        let mut fonts = Dict::new();
        for (index, (face, mappings)) in self.faces.iter().zip(mappings).enumerate() {
            for (bank, glyphs) in mappings.chunks(GLYPHS_PER_FONT).enumerate() {
                let font = add_face_glyph_font(doc, face, glyphs)
                    .map_err(|error| CreateError::Invalid(format!("could not draw the bundled font's glyph outlines ({error:?})")))?;
                fonts.set(format!("F{index}_{bank}").into_bytes(), Object::Ref(font));
            }
        }
        Ok((fonts, pages_out))
    }
}
