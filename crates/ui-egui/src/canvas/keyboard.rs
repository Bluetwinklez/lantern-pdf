//! One keyboard stop for the canvas, with an active annotation in PDF page and annotation order.

use egui::{Color32, Event, EventFilter, Key, Modifiers, Rect, Response, Stroke, StrokeKind, Ui};
use lantern_pdf_engine::Document;
use lantern_pdf_render::{Annotation, Link, LinkTarget};

use super::DocView;
use crate::keyboard_focus::PaneFocus;
use crate::{comments, forms_ui};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Target {
    page: usize,
    index: usize,
}

#[derive(Default)]
pub(super) struct AnnotationFocus {
    target: Option<Target>,
    generation: Option<u64>,
}

#[derive(Clone, Copy)]
enum Item<'a> {
    Comment(&'a Annotation),
    Link(&'a Link),
}

impl Item<'_> {
    fn key(self) -> Target {
        let (page, index) = match self {
            Item::Comment(a) => (a.page, a.index),
            Item::Link(l) => (l.page, l.index),
        };
        Target { page, index }
    }

    fn rect(self, rotation: u16) -> [f32; 4] {
        match self {
            Item::Comment(a) => a.shown_rect(rotation),
            Item::Link(l) => l.rect,
        }
    }
}

fn items(doc: &Document, view_rotation: u16) -> impl Iterator<Item = Item<'_>> {
    let comments_hidden = doc.comments_hidden();
    let comments = doc.info.annotations.iter().filter(move |a| !comments_hidden && a.is_comment() && a.subtype != "Popup").map(Item::Comment);
    doc.info.links.iter().map(Item::Link).chain(comments).filter(move |item| {
        let Some(page) = doc.info.pages.get(item.key().page) else { return false };
        let [x0, y0, x1, y1] = item.rect((page.rotation + view_rotation) % 360);
        let [cx0, cy0, cx1, cy1] = page.crop;
        [x0, y0, x1, y1].into_iter().all(f32::is_finite)
            && x0.min(x1) < cx1
            && x0.max(x1) > cx0
            && y0.min(y1) < cy1
            && y0.max(y1) > cy0
    })
}

pub(super) type Follow = (LinkTarget, Option<(usize, usize)>);

enum Action {
    Field { forward: bool },
    Annotation { forward: bool },
    Activate,
    Clear,
}

fn take_action(ui: &Ui, tab: bool, arrows: bool, has_annotation: bool) -> Option<Action> {
    ui.ctx().input_mut(|input| {
        let mut action = None;
        input.events.retain(|event| {
            let Event::Key { key, pressed: true, modifiers, .. } = event else { return true };
            let next = match (*key, *modifiers) {
                (Key::Tab, Modifiers::NONE) if tab => Action::Field { forward: true },
                (Key::Tab, Modifiers::SHIFT) if tab => Action::Field { forward: false },
                (Key::ArrowRight | Key::ArrowDown, Modifiers::NONE) if arrows => Action::Annotation { forward: true },
                (Key::ArrowLeft | Key::ArrowUp, Modifiers::NONE) if arrows => Action::Annotation { forward: false },
                (Key::Enter, Modifiers::NONE) if has_annotation => Action::Activate,
                (Key::Escape, Modifiers::NONE) if has_annotation => Action::Clear,
                _ => return true,
            };
            if action.is_none() {
                action = Some(next);
            }
            false
        });
        action
    })
}

/// Arrow keys move the annotation cursor. Enter activates it and Tab enters the form's own Tab order.
///
/// The arrows the cursor took last pass come from `keys`, which took them from the raw input before the runtime's key
/// stage could give them to the page view (`keyboard_focus::take_pane_keys`); they rejoin this pass's input here.
pub(super) fn input(ui: &Ui, response: &Response, view: &mut DocView, doc: &Document, keys: &mut PaneFocus) -> Option<Follow> {
    if !response.has_focus() || !response.enabled() {
        return None;
    }
    let taken = keys.take_arrows(response.id);
    if !taken.is_empty() {
        ui.ctx().input_mut(|input| input.events.extend(taken));
    }
    let rotation = view.view.rotation;
    let generation = doc.edit_generation();
    let cursor = &mut view.session.keyboard;
    if cursor.generation != Some(generation) {
        cursor.generation = Some(generation);
        cursor.target = None;
    }
    let tab = forms_ui::has_tab_stop(doc);
    let arrows = items(doc, rotation).next().is_some();
    if arrows {
        keys.wants_arrows(response.id);
    }
    ui.ctx().memory_mut(|memory| {
        memory.set_focus_lock_filter(response.id, EventFilter {
            tab,
            horizontal_arrows: arrows,
            vertical_arrows: arrows,
            escape: cursor.target.is_some(),
        });
    });
    match take_action(ui, tab, arrows, cursor.target.is_some())? {
        Action::Field { forward } => {
            forms_ui::start_tab(&mut view.session, doc, forward);
        }
        Action::Annotation { forward } => {
            let pivot = cursor.target;
            let candidates = || items(doc, rotation);
            let next = if forward {
                candidates()
                    .filter(|item| pivot.map_or(item.key().page >= view.view.current, |key| item.key() > key))
                    .min_by_key(|item| item.key())
                    .or_else(|| candidates().min_by_key(|item| item.key()))
            } else {
                candidates()
                    .filter(|item| pivot.map_or(item.key().page <= view.view.current, |key| item.key() < key))
                    .max_by_key(|item| item.key())
                    .or_else(|| candidates().max_by_key(|item| item.key()))
            };
            let item = next?;
            let key = item.key();
            cursor.target = Some(key);
            let page_rotation = (doc.info.pages[key.page].rotation + rotation) % 360;
            view.reveal_rect(key.page, item.rect(page_rotation), &doc.info);
        }
        Action::Activate => {
            let key = cursor.target?;
            match items(doc, rotation).find(|item| item.key() == key)? {
                Item::Link(link) => {
                    let javascript = matches!(link.target, LinkTarget::JavaScript(_)).then_some((link.page, link.index));
                    return Some((link.target.clone(), javascript));
                }
                Item::Comment(a) => {
                    view.session.comments.select(Some((a.page, a.index)));
                    if doc.allows_annotation() && !a.locked
                        && let Some(edit) = comments::open_on_canvas(&mut view.session.comments, &doc.info, a)
                    {
                        view.session.pending_edit = Some(edit);
                    }
                }
            }
        }
        Action::Clear => cursor.target = None,
    }
    ui.ctx().request_repaint();
    None
}

/// The annotation the arrow keys picked, as (page, `/Annots` position), while the document is unchanged since.
pub(super) fn target(view: &DocView, doc: &Document) -> Option<(usize, usize)> {
    let cursor = &view.session.keyboard;
    let target = cursor.target.filter(|_| cursor.generation == Some(doc.edit_generation()))?;
    Some((target.page, target.index))
}

pub(super) fn paint(ui: &Ui, viewport: Rect, response: &Response, view: &DocView, doc: &Document) {
    let cursor = &view.session.keyboard;
    if !response.has_focus() || cursor.generation != Some(doc.edit_generation()) {
        return;
    }
    let Some(key) = cursor.target else { return };
    let Some(xf) = view.page_xform(key.page) else { return };
    let rotation = view.view.rotation;
    let Some(item) = items(doc, rotation).find(|item| item.key() == key) else { return };
    let page_rotation = (doc.info.pages[key.page].rotation + rotation) % 360;
    let rect = xf.user_rect(&doc.info, key.page, item.rect(page_rotation)).expand(2.0);
    let painter = ui.painter_at(viewport);
    painter.rect_stroke(rect, 0.0, Stroke::new(4.0, Color32::BLACK), StrokeKind::Outside);
    painter.rect_stroke(rect, 0.0, Stroke::new(2.0, Color32::WHITE), StrokeKind::Outside);
}

#[cfg(test)]
mod tests {
    use egui_kittest::Harness;
    use lantern_pdf_engine::{Edit, NewAnnotation, NewField, NoteIcon, Shape};

    use super::*;
    use crate::{LanternPdfApp, QuickTool, keyboard_focus::Region};

    #[test]
    fn the_canvas_roves_through_annotations_and_fields_across_pages() {
        let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(|cc| {
            let ctx = &cc.egui_ctx;
            LanternPdfApp::install_runtime(ctx);
            let mut app = LanternPdfApp::for_unit_tests();
            let bytes = app.session.create_blank(300.0, 400.0, 2).unwrap();
            app.open_bytes(ctx, "keyboard.pdf", None, bytes.as_ref().clone()).unwrap();
            for (page, name) in ["first", "second"].into_iter().enumerate() {
                assert!(app.apply_edit(ctx, Edit::AddAnnotation(NewAnnotation {
                    page,
                    shape: Shape::Note { at: [80.0, 100.0], icon: NoteIcon::Comment },
                    style: Default::default(),
                    contents: name.into(),
                    author: "Tester".into(),
                })));
                assert!(app.apply_edit(ctx, Edit::AddField {
                    page,
                    rect: [40.0, 160.0, 180.0, 182.0],
                    kind: NewField::Text { multiline: false },
                    name: Some(name.into()),
                }));
            }
            app.quick_tool = QuickTool::Select;
            app.views[0].view.continuous = false;
            app.views[0].go_to_page(0);
            app
        });
        h.run_steps(6);
        let canvas = Region::Canvas(h.state().views[0].view_key()).id();
        for _ in 0..8 {
            h.key_press(Key::F6);
            h.run_steps(3);
            if h.ctx.memory(|memory| memory.has_focus(canvas)) {
                break;
            }
        }
        assert!(h.ctx.memory(|memory| memory.has_focus(canvas)));
        for (key, page) in [(Key::ArrowRight, 0), (Key::ArrowDown, 1), (Key::ArrowLeft, 0), (Key::ArrowUp, 1)] {
            h.key_press(key);
            h.run_steps(4);
            let view = &h.state().views[0];
            assert_eq!(view.session.keyboard.target.map(|target| target.page), Some(page));
            assert_eq!(view.current(), page);
        }
        let field = |h: &Harness<'_, LanternPdfApp>| h.state().views[0].session.forms.focus.as_ref().map(|field| field.name.clone());
        h.key_press(Key::Tab);
        h.run_steps(5);
        assert_eq!(field(&h).as_deref(), Some("first"));
        assert_eq!(h.state().views[0].current(), 0);
        h.key_press(Key::Tab);
        h.run_steps(5);
        assert_eq!(field(&h).as_deref(), Some("second"));
        assert_eq!(h.state().views[0].current(), 1);
        h.key_press_modifiers(Modifiers::SHIFT, Key::Tab);
        h.run_steps(5);
        assert_eq!(field(&h).as_deref(), Some("first"));

        h.key_press(Key::F6);
        h.run_steps(3);
        assert_eq!(field(&h), None);
        assert!(!h.ctx.memory(|memory| memory.has_focus(canvas)));
    }
}
