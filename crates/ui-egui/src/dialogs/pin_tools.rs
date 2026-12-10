// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Home ▸ Pin a tool…: pick the tool groups shown on the Home page.

use std::cell::Cell;

use lantern::behavior::{DisplayOrder, IconId, ItemSource};
use lantern::ui::buttons::ToggleButton;
use lantern::ui::contract::{Bind, Props as _, SelectMode, Show as _, ShowCollection as _, ShowContainer as _, Sizing};
use lantern::ui::dialog::{Dialog, DialogId, DialogResult, DialogStack, StackDialog, dialog_id};
use lantern::ui::display::Text;
use lantern::ui::layout_components::Stack;
use lantern::ui::list::{HueTarget, List, ListRow};
use lantern::ui::primitives::IconSpec;
use lantern::ui::runtime::env::Label;
use lantern::ui::sections::{DialogRole, FooterButton};
use lantern::ui::style::DataColor;
use lantern::ui::text::TextField;
use egui::{Color32, Ui};

use crate::LanternPdfApp;

/// One tool group as the dialog lists it.
struct Row {
    id: &'static str,
    icon: &'static str,
    hue: [u8; 3],
    label: String,
    /// The first four items of the group's first section.
    detail: String,
}

/// The rows as a collection source: position is the key, the label is the row's text.
struct Listed<'a>(&'a [Row]);

impl DisplayOrder<usize> for Listed<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn key(&self, at: usize) -> usize {
        at
    }

    fn index_of(&self, key: &usize) -> Option<usize> {
        (*key < self.0.len()).then_some(*key)
    }

    fn text(&self, at: usize) -> Option<std::borrow::Cow<'_, str>> {
        self.0.get(at).map(|row| std::borrow::Cow::Borrowed(row.label.as_str()))
    }
}

impl ItemSource<usize> for Listed<'_> {}

/// The Pin tools dialog on the dialog host. It cannot see the app: a press on Pin or Pinned is left in `toggled`
/// for [`LanternPdfApp::pin_tools_pass`], which applies it and writes the app's answer back into `pinned`.
pub(crate) struct PinTools {
    id: DialogId,
    rows: Vec<Row>,
    query: String,
    /// The ids of the pinned tool groups.
    pinned: Vec<String>,
    /// The group whose button was pressed since the last pass.
    toggled: Option<String>,
}

impl PinTools {
    fn new(pinned: Vec<String>) -> Self {
        let rows = lantern_pdf_engine::catalog::TOOL_GROUPS
            .iter()
            .map(|g| Row {
                id: g.id,
                icon: g.icon,
                hue: g.hue,
                label: tl!(g.label).to_string(),
                detail: g.sections.first().map(|s| s.items.iter().take(4).map(|i| tl!(i.label)).collect::<Vec<_>>().join(" • ")).unwrap_or_default(),
            })
            .collect();
        PinTools { id: dialog_id("pin-tool"), rows, query: String::new(), pinned, toggled: None }
    }
}

impl StackDialog for PinTools {
    type Result = ();

    fn id(&self) -> DialogId {
        self.id
    }

    fn key(&self) -> Option<&str> {
        Some("pin-tool")
    }

    fn show(&mut self, ui: &mut Ui, _stack: &DialogStack) -> Option<DialogResult<()>> {
        let pressed = Cell::new(None);
        let Self { rows, query, pinned, .. } = self;
        let shown = Dialog::new(tl!("Pin tools to Home")).buttons([FooterButton::new(tl!("Done"), DialogRole::Accept)]).show(ui, |ui, _| {
            Stack::new().show(ui, |ui, _| {
                Text::new(tl!("Select tools to display on your Home page for quick access.")).show(ui);
                TextField::search(tl!("Search tools…"), Bind::bound(&mut *query)).show(ui);
                let texts = |i: &usize| {
                    rows.get(*i).map(|r| vec![Label::from(r.label.clone()), Label::from(r.detail.clone()), Label::from(r.id)]).unwrap_or_default()
                };
                List::<usize>::new(tl!("Tools"))
                    .select(SelectMode::Single)
                    .sizing(Sizing::Content)
                    .max_rows(8)
                    .filter(query.trim(), texts)
                    .show_items(ui, &Listed(rows), &mut |key, _| {
                        let Some(row) = rows.get(*key) else {
                            return ListRow::new("");
                        };
                        let on = pinned.iter().any(|p| p == row.id);
                        let button = if on { tl!("Pinned") } else { tl!("Pin") };
                        let [r, g, b] = row.hue;
                        let at = *key;
                        let pressed = &pressed;
                        ListRow::new(row.label.clone())
                            .icon(IconSpec::svg(IconId::new(row.icon)))
                            .hue(DataColor::new(Color32::from_rgb(r, g, b)), HueTarget::Icon)
                            .detail(row.detail.clone())
                            .trailing_field(ToggleButton::new(button, Bind::given(on)), move |out| {
                                if out.events.committed().is_some() {
                                    pressed.set(Some(at));
                                }
                            })
                    });
            });
        });
        if let Some(at) = pressed.get() {
            self.toggled = self.rows.get(at).map(|r| r.id.to_owned());
        }
        shown.output.result(|| ())
    }
}

impl LanternPdfApp {
    /// Opens the Pin tools dialog (Home ▸ Pin a tool…).
    pub(crate) fn open_pin_tools(&mut self) {
        let pinned = lantern_pdf_engine::catalog::TOOL_GROUPS.iter().filter(|g| self.is_tool_pinned(g.id)).map(|g| g.id.to_owned()).collect();
        crate::dialogs::host::open(self, PinTools::new(pinned));
    }

    /// Applies the pin the user pressed and shows the app's answer in the dialog.
    pub(crate) fn pin_tools_pass(&mut self, _ctx: &egui::Context) {
        let Some(id) = self.dialogs.get_mut::<PinTools>().and_then(|d| d.toggled.take()) else {
            return;
        };
        if let Some(group) = lantern_pdf_engine::catalog::TOOL_GROUPS.iter().find(|g| g.id == id) {
            self.toggle_pin_tool(group.id);
        }
        let pinned: Vec<String> =
            lantern_pdf_engine::catalog::TOOL_GROUPS.iter().filter(|g| self.is_tool_pinned(g.id)).map(|g| g.id.to_owned()).collect();
        if let Some(dialog) = self.dialogs.get_mut::<PinTools>() {
            dialog.pinned = pinned;
        }
    }
}
