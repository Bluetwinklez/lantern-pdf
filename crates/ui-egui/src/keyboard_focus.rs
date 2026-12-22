//! F6 visits the keyboard stops of the regions actually drawn by the shell.

use egui::{Context, Id, Key, Modifiers, Painter, Response, Role, Sense, Stroke, StrokeKind, Ui, WidgetInfo};

use crate::{LanternPdfApp, side_panels::PanelId};

/// The order stays stable when a dock panel is floated or moved to another edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Region {
    Title,
    Modes,
    Dock(PanelId),
    Navigation,
    Body,
    OcrPages,
    OcrSource,
    OcrText,
    OcrWord,
    Canvas(u64),
}

impl Region {
    pub(crate) fn id(self) -> Id {
        Id::unique(("pdf-keyboard-pane", self))
    }
}

#[derive(Default)]
pub(crate) struct PaneFocus {
    visible: Vec<(Region, Response, Painter, Stroke)>,
    last: Option<Region>,
    /// F6 presses taken from the frame's raw input before the runtime's key stage sees them: `true` is forward.
    pending: Vec<bool>,
    /// The canvas stop whose annotation cursor took the arrow keys in the last pass. The runtime does not know this
    /// egui focus as one of its stops, so its key stage would hand the arrows to the page view as nudges and take them
    /// out of egui's input; [`take_pane_keys`] takes them first while the stop still has the focus.
    arrows_for: Option<Id>,
    /// The plain arrow presses and releases taken from this pass's raw input, with the stop they were taken for, given
    /// back to it in its pass ([`Self::take_arrows`]).
    arrows: Option<(Id, Vec<egui::Event>)>,
}

impl PaneFocus {
    pub(crate) fn begin(&mut self) {
        self.visible.clear();
        self.arrows_for = None;
    }

    /// The canvas stop `id` takes the arrow keys in this pass: they are taken for it from the next pass's raw input.
    pub(crate) fn wants_arrows(&mut self, id: Id) {
        self.arrows_for = Some(id);
    }

    /// The arrow keys taken from this pass's raw input for the canvas stop `id`.
    pub(crate) fn take_arrows(&mut self, id: Id) -> Vec<egui::Event> {
        match self.arrows.take() {
            Some((taken_for, events)) if taken_for == id => events,
            other => {
                self.arrows = other;
                Vec::new()
            }
        }
    }

    pub(crate) fn stop(&mut self, ui: &mut Ui, region: Region, label: impl AsRef<str>) -> Response {
        let rect = ui.available_rect_before_wrap().intersect(ui.clip_rect());
        let id = region.id();
        // A region is an F6 destination. Keep ordinary Tab traversal on its existing controls.
        let focused = ui.ctx().memory(|memory| memory.has_focus(id));
        let sense = if focused { Sense::focusable_noninteractive() } else { Sense::hover() };
        let response = ui.interact(rect, id, sense);
        if !ui.is_sizing_pass() && rect.is_positive() && response.enabled() {
            if focused {
                let label = format!("{} ({})", label.as_ref(), crate::i18n::key_name("F6"));
                response.widget_info(|| WidgetInfo::labeled(Role::Group, true, &label));
            }
            let stroke = Stroke::new(2.0, ui.visuals().selection.stroke.color);
            self.visible.push((region, response.clone(), ui.painter().clone(), stroke));
        }
        response
    }

    pub(crate) fn paint(&self) {
        for (_, response, painter, stroke) in &self.visible {
            if response.has_focus() {
                painter.rect_stroke(response.rect.shrink(1.0), 0.0, *stroke, StrokeKind::Inside);
            }
        }
    }
}

fn blocked(app: &LanternPdfApp) -> bool {
    app.modal_open() || app.palette_open || app.close_guard.is_some() || app.prompts.full_screen.is_some()
}

fn is_pane_key(event: &egui::Event) -> Option<bool> {
    if let egui::Event::Key { key: Key::F6, pressed: true, modifiers, .. } = event
        && (*modifiers == Modifiers::NONE || *modifiers == Modifiers::SHIFT)
    {
        return Some(!modifiers.shift);
    }
    None
}

/// Takes F6 and Shift+F6 out of the frame's raw input (`raw_input_hook`, before egui begins the pass). The runtime's
/// key stage binds F6 to its own pane move, which only knows the shell's slots and would consume the press before
/// [`cycle`] could read it; the app's regions (the dock panels, the view rail, each canvas) are the F6 stops here.
/// While a dialog, the palette or a prompt is up the press stays in the input: the runtime keeps focus in the trap.
///
/// The plain arrow keys go the same way while the canvas stop whose annotation cursor took them last pass still has
/// the focus: the runtime, which does not know that egui focus as one of its stops, would give them to the page view
/// as nudges (scrolling or turning the page) and take them out of egui's input. The stop reads them back in its pass.
pub(crate) fn take_pane_keys(app: &mut LanternPdfApp, ctx: &Context, raw: &mut egui::RawInput) {
    app.panes.keyboard.arrows = None;
    if blocked(app) {
        return;
    }
    let keyboard = &mut app.panes.keyboard;
    let arrows_for = keyboard.arrows_for.filter(|&id| ctx.memory(|memory| memory.has_focus(id)));
    let pending = &mut keyboard.pending;
    let mut arrows = Vec::new();
    raw.events.retain(|event| {
        if let Some(forward) = is_pane_key(event) {
            pending.push(forward);
            return false;
        }
        if arrows_for.is_some() && is_plain_arrow(event) {
            arrows.push(event.clone());
            return false;
        }
        true
    });
    if let Some(id) = arrows_for
        && !arrows.is_empty()
    {
        keyboard.arrows = Some((id, arrows));
    }
}

fn is_plain_arrow(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Key { key: Key::ArrowLeft | Key::ArrowRight | Key::ArrowUp | Key::ArrowDown, modifiers, .. } if *modifiers == Modifiers::NONE
    )
}

pub(crate) fn cycle(app: &mut LanternPdfApp, ctx: &Context) {
    let taken = std::mem::take(&mut app.panes.keyboard.pending);
    if blocked(app) {
        return;
    }
    // Without the raw input hook (a host that skips it) the press is still in this pass's input.
    let mut direction = taken.first().copied();
    if direction.is_none() {
        direction = ctx.input_mut(|input| {
            let mut forward = None;
            input.events.retain(|event| match is_pane_key(event) {
                Some(found) => {
                    forward = Some(found);
                    false
                }
                None => true,
            });
            forward
        });
    }
    let Some(forward) = direction else { return };
    let presenting = app.full_screen_document();
    let keyboard = &mut app.panes.keyboard;
    keyboard.visible.sort_by_key(|(region, ..)| *region);
    keyboard.visible.dedup_by_key(|(region, ..)| *region);
    let len = keyboard.visible.len();
    if len == 0 || len == 1 && presenting {
        return;
    }
    let focused = ctx.memory(|memory| memory.focused());
    let current = keyboard
        .visible
        .iter()
        .position(|(_, response, ..)| Some(response.id) == focused);
    // When a child control owns focus, use the smallest region on its layer containing it.
    let at = current
        .or_else(|| {
            let child = ctx.read_response(focused?)?;
            keyboard
                .visible
                .iter()
                .enumerate()
                .filter(|(_, (_, pane, ..))| pane.layer_id == child.layer_id && pane.rect.contains(child.rect.center()))
                .min_by(|(_, (_, a, ..)), (_, (_, b, ..))| a.rect.area().total_cmp(&b.rect.area()))
                .map(|(index, _)| index)
        })
        .or_else(|| keyboard.visible.iter().position(|(region, ..)| Some(*region) == keyboard.last));
    let next = match (at, forward) {
        (Some(index), true) => (index + 1) % len,
        (Some(index), false) => (index + len - 1) % len,
        (None, true) => 0,
        (None, false) => len - 1,
    };
    let (region, response, ..) = &keyboard.visible[next];
    let region = *region;
    let response = response.clone();

    if !app.leave_form_focus(ctx) || app.modal_open() {
        return;
    }
    if let Region::Canvas(key) = region
        && let Some(index) = app.tab_with_key(key)
        && let Some(place) = app.place_of(index)
        && app.pane_front(place) == Some(index)
    {
        app.activate_place(place);
    }
    response.request_focus();
    app.panes.keyboard.last = Some(region);
    ctx.request_repaint();
}

#[cfg(test)]
mod tests {
    use egui_kittest::Harness;

    use super::*;
    use crate::{RightPanel, panes::Place};

    #[test]
    fn every_visible_pane_is_reachable_by_keyboard() {
        let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(|cc| {
            LanternPdfApp::install_runtime(&cc.egui_ctx);
            let mut app = LanternPdfApp::for_unit_tests();
            let bytes = app.session.create_blank(300.0, 400.0, 1).unwrap();
            app.open_bytes(&cc.egui_ctx, "panes.pdf", None, bytes.as_ref().clone()).unwrap();
            app.choose_right_panel(Some(RightPanel::Bookmarks));
            app.split_tab(&cc.egui_ctx, 0, false);
            app
        });
        h.run_steps(6);
        let main = Region::Canvas(h.state().views[0].view_key());
        let second = Region::Canvas(h.state().views[1].view_key());
        let expected = [
            Region::Title,
            Region::Modes,
            Region::Dock(PanelId::Tools),
            Region::Dock(PanelId::Toolbar),
            Region::Dock(PanelId::Bookmarks),
            Region::Navigation,
            main,
            second,
        ];
        let focused = |h: &Harness<'_, LanternPdfApp>| h.ctx.memory(|memory| memory.focused());
        let mut visited = Vec::new();
        for _ in 0..expected.len() {
            h.key_press(Key::F6);
            h.run_steps(3);
            let id = focused(&h).expect("F6 must move actual egui keyboard focus");
            if id == main.id() {
                assert_eq!(h.state().active.and_then(|i| h.state().place_of(i)), Some(Place::Main));
            } else if id == second.id() {
                assert_eq!(h.state().active.and_then(|i| h.state().place_of(i)), Some(Place::Second));
            }
            visited.push(id);
        }
        assert!(expected.iter().all(|region| visited.contains(&region.id())), "F6 visited {visited:?}");
        for &previous in visited.iter().rev().skip(1).chain(visited.last()) {
            h.key_press_modifiers(Modifiers::SHIFT, Key::F6);
            h.run_steps(3);
            assert_eq!(focused(&h), Some(previous));
        }

        h.state_mut().choose_right_panel(None);
        h.run_steps(3);
        let mut visible = Vec::new();
        for _ in 0..expected.len() - 1 {
            h.key_press(Key::F6);
            h.run_steps(3);
            visible.push(focused(&h).expect("a remaining pane must have focus"));
        }
        assert!(!visible.contains(&Region::Dock(PanelId::Bookmarks).id()));
        assert!(expected.iter().filter(|&&r| r != Region::Dock(PanelId::Bookmarks)).all(|r| visible.contains(&r.id())));
    }
}
