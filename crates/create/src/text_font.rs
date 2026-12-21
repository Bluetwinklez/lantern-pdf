// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Font selection and PDF text operands for documents made from plain text.

pub(crate) mod fallback;

use lantern_pdf_cos::{Dict, Document, ObjRef, Object};
use lantern_pdf_fonts::pdf::Metrics;
use lantern_pdf_fonts::{helvetica_width, literal, win_ansi};

use crate::CreateError;

/// The bundled face, Regular.
pub(crate) fn face() -> Option<&'static lantern_pdf_fonts::EmbeddedFace> {
    lantern_pdf_fonts::document_latin_fonts(false).into_iter().next()
}

/// Line breaks, tabs and form feeds lay the text out; they are not drawn.
pub(crate) fn layout(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\t' | '\u{c}')
}

/// The character the bundled face draws for `c`: a soft hyphen as a hyphen, as Helvetica draws it
/// (Inter has no glyph for it).
pub(crate) fn drawn_as(c: char) -> char {
    if c == '\u{ad}' { '-' } else { c }
}

/// Whether Inter can draw all the characters that the layout will place.
pub(crate) fn inter_covers(text: &str) -> bool {
    let drawn: String = text.chars().filter(|c| !layout(*c)).map(drawn_as).collect();
    !drawn.chars().any(char::is_control) && face().is_some_and(|f| lantern_pdf_fonts::embedding::covers(f.bytes, &drawn))
}

/// The refusal for a character that none of the available document fonts can draw.
pub(crate) fn undrawable_message(line: usize, c: char) -> String {
    format!(
        "no available document font can draw \"{}\" (U+{:04X}) in the text (line {line})",
        c.escape_debug(),
        u32::from(c)
    )
}

/// The font a text document is set in.
pub(crate) struct TextFont {
    font: ObjRef,
    /// The bundled face's metrics; `None` for Helvetica.
    inter: Option<Metrics>,
}

impl TextFont {
    /// Standard Helvetica in WinAnsiEncoding, added to `doc`.
    pub(crate) fn helvetica(doc: &mut Document) -> Self {
        let mut font = Dict::new();
        font.set(b"Type".to_vec(), Object::name("Font"));
        font.set(b"Subtype".to_vec(), Object::name("Type1"));
        font.set(b"BaseFont".to_vec(), Object::name("Helvetica"));
        font.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
        Self { font: doc.add(font), inter: None }
    }

    /// The bundled face, embedded in `doc` once for every page.
    pub(crate) fn inter(doc: &mut Document) -> Result<Self, CreateError> {
        let face = face().ok_or_else(|| CreateError::Invalid("this build has no bundled Latin, Greek and Cyrillic face".into()))?;
        let mut fonts = Dict::new();
        let name = lantern_pdf_fonts::embedding::embed(doc, &mut fonts, face.bytes, face.family).map_err(CreateError::Invalid)?;
        let font = fonts.reference(name.as_bytes()).ok_or_else(|| CreateError::Invalid("the bundled face could not be added".into()))?;
        let dict = doc.dict(&Object::Ref(font)).ok_or_else(|| CreateError::Invalid("the bundled face could not be read".into()))?;
        Ok(Self { font, inter: Some(Metrics::from_dict(doc, &dict)) })
    }

    /// The font object every page names.
    pub(crate) fn font(&self) -> ObjRef {
        self.font
    }

    /// The advance of `s` at `size`; characters the face lacks count as nothing ([`Self::show`]
    /// refuses them).
    pub(crate) fn width(&self, s: &str, size: f64) -> f64 {
        match &self.inter {
            None => helvetica_width(s, size),
            Some(m) => m.encode(s).map_or(0.0, |codes| m.codes(&codes).iter().map(|(code, _)| m.width(*code)).sum::<f64>() * size),
        }
    }

    /// The string operand that shows `line`. Helvetica writes what WinAnsiEncoding can't hold as
    /// `?`, so its callers check first; the bundled face refuses a character it lacks.
    pub(crate) fn show(&self, line: &str) -> Result<Vec<u8>, CreateError> {
        let Some(m) = &self.inter else { return Ok(literal(&win_ansi(line))) };
        let codes = m.encode(line).ok_or_else(|| CreateError::Invalid(format!("the bundled Inter face can't draw \"{}\"", line.escape_debug())))?;
        let mut out = Vec::with_capacity(codes.len().saturating_mul(2).saturating_add(2));
        out.push(b'<');
        for b in codes {
            out.extend_from_slice(format!("{b:02X}").as_bytes());
        }
        out.push(b'>');
        Ok(out)
    }
}
