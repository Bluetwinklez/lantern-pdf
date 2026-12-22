//! The page view paints pages as textures. While its keyboard stop ("Page content", reached with F6) has focus,
//! describe what is on the visible pages as AccessKit nodes under it: each page, its text lines, links, form fields
//! and comments, so a screen reader can read them. The nodes add no hit targets and take no input; the canvas keeps
//! its own keys (arrows move between links and comments, Tab enters the form), and the annotation the arrows picked is
//! the stop's active descendant.
//!
//! Only the stop's own focus brings the nodes in, so nothing is added to the tree while the reader works elsewhere,
//! and the work is capped per pass: at most [`MAX_PAGES`] pages, each with at most [`MAX_LINES`] lines of text and
//! [`MAX_ITEMS`] links, fields and comments.

use std::ops::Range;

use egui::accesskit::{Node, Role, Toggled};
use egui::{Context, Id, Rect, Response};
use lantern_pdf_engine::{Document, FormField, FormFieldKind, field_flags};
use lantern_pdf_render::{DocInfo, LinkTarget, PageText};

use super::{DocView, PageXform};

/// Pages described per pass: the visible ones, as many as fit on a screen.
const MAX_PAGES: usize = 4;
/// Lines of text described per page.
const MAX_LINES: usize = 400;
/// Links, fields and comments described per page, each.
const MAX_ITEMS: usize = 200;

pub(super) fn report(canvas: &Response, view: &DocView, doc: &Document, visible: Range<usize>) {
    if !canvas.has_focus() {
        return;
    }
    let ctx = &canvas.ctx;
    // `None`: AccessKit is off, so nobody reads the tree.
    if ctx.accesskit_node_builder(canvas.id, |_| ()).is_none() {
        return;
    }
    let mut tree = PageTree { ctx, view, doc, active: super::keyboard::target(view, doc), active_node: None };
    for page in visible.take(MAX_PAGES) {
        tree.page(canvas.id, page);
    }
    if let Some(id) = tree.active_node {
        ctx.accesskit_node_builder(canvas.id, |node| node.set_active_descendant(id.accesskit_id()));
    }
}

struct PageTree<'a> {
    ctx: &'a Context,
    view: &'a DocView,
    doc: &'a Document,
    /// The annotation the arrow keys picked: (page, `/Annots` position).
    active: Option<(usize, usize)>,
    active_node: Option<Id>,
}

impl PageTree<'_> {
    fn page(&mut self, parent: Id, page: usize) {
        let doc = self.doc;
        let info = &doc.info;
        let (Some(page_info), Some(xf)) = (info.pages.get(page), self.view.page_xform(page)) else { return };
        let id = parent.with(("pdf-page-content", page));
        let label = crate::i18n::fmt(tl!("Page {label}"), &[("label", &page_info.label)]);
        child(self.ctx, parent, id, |node| {
            node.set_role(Role::Group);
            node.set_label(label);
            set_bounds(node, xf.rect);
        });
        // (1) text runs, (2) links and fields, (3) comments.
        self.text(id, page, &xf);
        self.links(id, page, &xf);
        self.fields(id, page, &xf);
        if !doc.comments_hidden() {
            let rotation = (page_info.rotation + self.view.view.rotation) % 360;
            self.comments(id, page, &xf, rotation);
        }
    }

    /// A node per line, in reading order.
    fn text(&self, parent: Id, page: usize, xf: &PageXform) {
        let Some(text) = self.view.session.texts.get(&page) else { return };
        for (n, range) in lines(text).take(MAX_LINES).enumerate() {
            let value = text.text_of(range.clone());
            if value.trim().is_empty() {
                continue;
            }
            let bounds = range.filter_map(|i| text.glyphs.get(i)).map(|g| xf.view_rect(g.rect)).reduce(|a, b| a.union(b));
            child(self.ctx, parent, parent.with(("line", n)), |node| {
                node.set_role(Role::Label);
                node.set_value(value);
                if let Some(bounds) = bounds {
                    set_bounds(node, bounds);
                }
            });
        }
    }

    fn links(&mut self, parent: Id, page: usize, xf: &PageXform) {
        let doc = self.doc;
        let info = &doc.info;
        for link in info.links.iter().filter(|link| link.page == page).take(MAX_ITEMS) {
            let label = link_label(info, &link.target);
            let id = parent.with(("annot", link.index));
            let bounds = xf.user_rect(info, page, link.rect);
            child(self.ctx, parent, id, |node| {
                node.set_role(Role::Link);
                node.set_label(label);
                set_bounds(node, bounds);
            });
            if self.active == Some((page, link.index)) {
                self.active_node = Some(id);
            }
        }
    }

    fn fields(&self, parent: Id, page: usize, xf: &PageXform) {
        let doc = self.doc;
        let widgets =
            doc.form.iter().enumerate().flat_map(|(f, field)| field.widgets.iter().enumerate().map(move |(w, widget)| (f, field, w, widget)));
        let shown = widgets.filter(|(_, field, _, widget)| widget.page == Some(page) && doc.shown_by_scripts(&field.name).unwrap_or(!widget.hidden));
        for (f, field, w, widget) in shown.take(MAX_ITEMS) {
            let label = [field.tooltip.as_deref(), widget.caption.as_deref()]
                .into_iter()
                .flatten()
                .find(|label| !label.trim().is_empty())
                .unwrap_or(field.name.as_str())
                .to_string();
            let value = field_value(field);
            let toggled = matches!(field.kind, FormFieldKind::CheckBox | FormFieldKind::Radio).then(|| field.widget_on(w));
            let bounds = xf.user_rect_f64(&doc.info, page, widget.rect);
            child(self.ctx, parent, parent.with(("field", f, w)), |node| {
                node.set_role(field_role(field));
                node.set_label(label);
                if let Some(value) = value {
                    node.set_value(value);
                }
                if let Some(on) = toggled {
                    node.set_toggled(if on { Toggled::True } else { Toggled::False });
                }
                set_bounds(node, bounds);
            });
        }
    }

    /// The comments the arrow keys visit, named by type and author, with their text as the description.
    fn comments(&mut self, parent: Id, page: usize, xf: &PageXform, rotation: u16) {
        let doc = self.doc;
        let info = &doc.info;
        for a in info.annotations.iter().filter(|a| a.page == page && a.is_comment() && a.subtype != "Popup").take(MAX_ITEMS) {
            let kind = tl!(crate::comments_panel::kind_label(a)).to_string();
            let label = match a.author.as_deref().map(str::trim).filter(|author| !author.is_empty()) {
                Some(author) => crate::i18n::fmt(tl!("{kind} by {author}"), &[("kind", &kind), ("author", &author.to_string())]),
                None => kind,
            };
            let contents = a.contents.as_deref().map(str::trim).filter(|contents| !contents.is_empty()).map(str::to_string);
            let id = parent.with(("annot", a.index));
            let bounds = xf.user_rect(info, page, a.shown_rect(rotation));
            child(self.ctx, parent, id, |node| {
                node.set_role(Role::Group);
                node.set_label(label);
                if let Some(contents) = contents {
                    node.set_description(contents);
                }
                set_bounds(node, bounds);
            });
            if self.active == Some((page, a.index)) {
                self.active_node = Some(id);
            }
        }
    }
}

fn link_label(info: &DocInfo, target: &LinkTarget) -> String {
    match target {
        LinkTarget::Page(page, _) => {
            let name = info.pages.get(*page).map_or_else(|| (page + 1).to_string(), |p| p.label.clone());
            crate::i18n::fmt(tl!("Link to page {page}"), &[("page", &name)])
        }
        LinkTarget::Uri(address) => crate::i18n::fmt(tl!("Link to {address}"), &[("address", address)]),
        _ => tl!("Link").to_string(),
    }
}

fn child(ctx: &Context, parent: Id, id: Id, fill: impl FnOnce(&mut Node)) {
    ctx.register_accesskit_parent(id, parent);
    ctx.accesskit_node_builder(id, fill);
}

/// The glyph ranges of the page's lines, as [`PageText::text_of`] breaks them.
fn lines(text: &PageText) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= text.glyphs.len() {
            return None;
        }
        let line = text.line_of.get(start).copied();
        let mut end = start + 1;
        while end < text.glyphs.len() && text.line_of.get(end).copied() == line {
            end += 1;
        }
        let range = start..end;
        start = end;
        Some(range)
    })
}

fn field_role(field: &FormField) -> Role {
    match field.kind {
        FormFieldKind::Text if field.has(field_flags::PASSWORD) => Role::PasswordInput,
        FormFieldKind::Text if field.has(field_flags::MULTILINE) => Role::MultilineTextInput,
        FormFieldKind::Text => Role::TextInput,
        FormFieldKind::CheckBox => Role::CheckBox,
        FormFieldKind::Radio => Role::RadioButton,
        FormFieldKind::PushButton | FormFieldKind::Signature => Role::Button,
        FormFieldKind::Combo => Role::ComboBox,
        FormFieldKind::List => Role::ListBox,
    }
}

/// What a text field or combo box shows. A password is never read out.
fn field_value(field: &FormField) -> Option<String> {
    match field.kind {
        FormFieldKind::Text if field.has(field_flags::PASSWORD) => None,
        FormFieldKind::Text | FormFieldKind::Combo => Some(crate::forms_ui::draft_text(field)),
        _ => None,
    }
}

fn set_bounds(node: &mut Node, rect: Rect) {
    if rect.is_finite() && rect.is_positive() {
        node.set_bounds(egui::accesskit::Rect { x0: rect.left().into(), y0: rect.top().into(), x1: rect.right().into(), y1: rect.bottom().into() });
    }
}

#[cfg(test)]
mod tests {
    use egui::Key;
    use egui::accesskit::{Role, Toggled};
    use egui_kittest::kittest::{NodeT, Queryable};
    use egui_kittest::{Harness, Node};
    use lantern_pdf_engine::{Edit, LinkAction, LinkStyle, LinkZoom, NewAnnotation, NewField, NoteIcon, Shape};

    use crate::{LanternPdfApp, QuickTool, keyboard_focus::Region};

    /// One 200 × 100 page that shows "Hello" in Helvetica.
    fn hello_pdf() -> Vec<u8> {
        let content = "BT /F1 12 Tf 20 50 Td (Hello) Tj ET";
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 100] >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
        out
    }

    /// One line per node: role, name (a text line's name is its value), value and check state.
    fn describe(node: &Node<'_>, depth: usize, out: &mut Vec<String>) {
        let n = node.accesskit_node();
        let label = if n.role() == Role::Label { None } else { n.label() };
        let toggled = match n.toggled() {
            Some(Toggled::True) => " [on]",
            Some(Toggled::False) => " [off]",
            _ => "",
        };
        out.push(format!("{}{:?} {:?} {:?}{toggled}", "  ".repeat(depth), n.role(), label, n.value()));
        for c in node.children() {
            describe(&c, depth + 1, out);
        }
    }

    fn canvas_focused(h: &Harness<'_, LanternPdfApp>) -> bool {
        let canvas = Region::Canvas(h.state().views[0].view_key()).id();
        h.ctx.memory(|memory| memory.has_focus(canvas))
    }

    fn link_shown(h: &Harness<'_, LanternPdfApp>) -> bool {
        h.query_by(|n| n.role() == Role::Link && n.label().as_deref() == Some("Link to page 1")).is_some()
    }

    #[test]
    fn the_focused_canvas_describes_page_text_links_fields_and_comments() {
        let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(|cc| {
            let ctx = &cc.egui_ctx;
            LanternPdfApp::install_runtime(ctx);
            let mut app = LanternPdfApp::for_unit_tests();
            app.open_bytes(ctx, "a11y.pdf", None, hello_pdf()).unwrap();
            assert!(app.apply_edit(ctx, Edit::AddLink {
                page: 0,
                rect: [20.0, 40.0, 80.0, 70.0],
                action: LinkAction::Page { page: 0, zoom: LinkZoom::FitPage },
                style: LinkStyle::default(),
            }));
            assert!(app.apply_edit(ctx, Edit::AddField {
                page: 0,
                rect: [20.0, 10.0, 120.0, 30.0],
                kind: NewField::Text { multiline: false },
                name: Some("name".into()),
            }));
            assert!(app.apply_edit(ctx, Edit::AddAnnotation(NewAnnotation {
                page: 0,
                shape: Shape::Note { at: [150.0, 80.0], icon: NoteIcon::Comment },
                style: Default::default(),
                contents: "Check this".into(),
                author: "Tester".into(),
            })));
            app.quick_tool = QuickTool::Select;
            app
        });
        h.run_steps(6);
        assert!(!link_shown(&h), "nothing is described while the reader works elsewhere");

        for _ in 0..8 {
            h.key_press(Key::F6);
            h.run_steps(3);
            if canvas_focused(&h) {
                break;
            }
        }
        assert!(canvas_focused(&h));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !h.state().views[0].has_page_text(0) {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for the page's text layer");
            h.step();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        h.run_steps(3);

        // The focused F6 stop is labelled "Page content (F6)"; the page parts' own group is plain "Page content".
        let canvas = h.get_by(|n| n.role() == Role::Group && n.label().is_some_and(|l| l.starts_with("Page content (")));
        let page = canvas.get_by_role_and_label(Role::Group, "Page 1");
        let mut lines = Vec::new();
        describe(&page, 0, &mut lines);
        assert_eq!(lines, [
            "Group Some(\"Page 1\") None",
            "  Label None Some(\"Hello\")",
            "  Link Some(\"Link to page 1\") None",
            "  TextInput Some(\"name\") Some(\"\")",
            "  Group Some(\"Note by Tester\") None",
        ]);

        // The arrow keys still pick the link first, and the description stays.
        h.key_press(Key::ArrowRight);
        h.run_steps(3);
        let app = h.state();
        let doc = app.session.get(app.views[0].id).expect("the document is open");
        assert_eq!(super::super::keyboard::target(&app.views[0], doc), Some((0, 0)), "the link is the first annotation");
        assert!(link_shown(&h));

        // Leaving the canvas takes the description away.
        h.key_press(Key::F6);
        h.run_steps(3);
        assert!(!canvas_focused(&h));
        assert!(!link_shown(&h));
    }
}
