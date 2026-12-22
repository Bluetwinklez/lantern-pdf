// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! The top slot: the menus, the mode strip, the document buttons and the command search.

use std::borrow::Cow;

use lantern::behavior::{DisplayOrder, IconId, ItemSource, SelectionChange};
use lantern::keymap::CommandRef;
use lantern::ui::bars::{Bar, BarKind};
use lantern::ui::buttons::{CommandSearch, IconButton};
use lantern::ui::contract::{Bind, CollectionEvent, Pad, Props as _, Show as _, ShowCollection as _, ShowContainer as _};
use lantern::ui::layout_components::Row;
use lantern::ui::menu::HelpEntry;
use lantern::ui::patterns::panels::CommandPalette;
use lantern::ui::tabs::{Tab, TabKind, TabStrip};

use lantern_pdf_engine::catalog::{Availability, TOOL_GROUPS};

use crate::{Mode, LanternPdfApp};

/// The modes the strip offers. Read is a View command, not a tab.
const MODES: [(Mode, &str); 4] = [(Mode::AllTools, "All tools"), (Mode::Edit, "Edit"), (Mode::Convert, "Convert"), (Mode::Sign, "E-Sign")];

/// The width of the command search as a field, and the gaps around the mode strip.
const SEARCH_WIDTH: f32 = 240.0;
const STRIP_GAPS: f32 = 24.0;

/// The mode labels, keyed by position.
struct ModeTabs;

impl DisplayOrder<usize> for ModeTabs {
    fn len(&self) -> usize {
        MODES.len()
    }

    fn key(&self, at: usize) -> usize {
        at
    }

    fn index_of(&self, key: &usize) -> Option<usize> {
        (*key < MODES.len()).then_some(*key)
    }

    fn text(&self, at: usize) -> Option<Cow<'_, str>> {
        MODES.get(at).map(|(_, label)| Cow::Borrowed(tl!(*label)))
    }
}

impl ItemSource<usize> for ModeTabs {}

/// Draw the menus, the mode strip and the buttons after it, then the command palette over them.
pub(super) fn show(app: &mut LanternPdfApp, ui: &mut egui::Ui) {
    let hidden = app.hidden_interface();
    let menus = app.native_menu.is_none() && !hidden.menubar;
    Row::new().show(ui, |ui, _| {
        if menus {
            // The mode bar insets its controls by the control pad. Give the menu titles the same inset.
            Row::new().pad(Pad::Control).show(ui, |ui, _| app.menu_bar_ui(ui));
        }
        // The mode strip's natural length, as it was last laid out: it follows the language.
        let strip_width = ui.scope_id().with("mode-strip-width");
        let modes_width = ui.ctx().data(|d| d.get_temp::<f32>(strip_width)).unwrap_or(0.0);
        // Production replaces the search field with its icon when the field cannot keep its minimum width. The
        // field also gives way when it would cut the last mode's name, as longer names do in a window of 1024 points.
        let available = ui.available_width();
        let compact_search = available < 140.0 + 116.0 || modes_width + STRIP_GAPS + SEARCH_WIDTH + 116.0 > available;
        // Below room for the current mode, the search icon and the three document buttons, the buttons give way
        // (their commands stay in the menus and on their shortcuts) so the search never lands on the strip.
        let document_buttons = ui.available_width() >= 200.0;
        // A tab shows its tools panel. With the panel closed, no tab is selected, so the
        // framework can select the same workspace again by pointer, keyboard, or accessibility.
        let shown = MODES.iter().position(|(mode, _)| app.left_open() && *mode == app.mode);
        Bar::new(tl!("Modes"), BarKind::Tool)
            .trailing(|ui, _| {
                if hidden.toolbar {
                    return;
                }
                if compact_search {
                    IconButton::command(IconId::new("search"), "view.palette").label(tl!("Find tools and commands")).show(ui);
                } else {
                    CommandSearch::new("view.palette", tl!("Find tools and commands")).show(ui);
                }
                // Production puts the search first and the document buttons at the right edge.
                if document_buttons {
                    IconButton::command(IconId::new("info"), "file.properties").show(ui);
                    IconButton::command(IconId::new("save"), "file.save").show(ui);
                    IconButton::command(IconId::new("printer"), "print.dialog").show(ui);
                }
            })
            .show(ui, |ui, _| {
                if hidden.toolbar {
                    return;
                }
                // The bar lays its parts out along an unbounded row, so the strip takes its natural length (16.3).
                let strip = TabStrip::new(tl!("Modes")).kind(TabKind::Text).natural_height(true);
                let strip = match shown {
                    Some(at) => strip.shown(at),
                    None => strip,
                };
                let out = strip
                    .show_items(ui, &ModeTabs, &mut |key, _| Tab::new(tl!(MODES[*key % MODES.len()].1)).text_role(lantern::theme::TypeRole::Label));
                let placed = out.tab_rects.iter().map(|(_, rect)| *rect).reduce(|a, b| a.union(b));
                if let Some(width) = placed.filter(|_| out.tab_rects.len() == MODES.len()).map(|rect| rect.width())
                    && (width - modes_width).abs() > 0.5
                {
                    ui.ctx().data_mut(|d| d.insert_temp(strip_width, width));
                    ui.ctx().request_repaint();
                }
                for event in out.response.events {
                    if let CollectionEvent::Selection(SelectionChange::Set(keys)) = event
                        && let Some((mode, _)) = keys.last().and_then(|at| MODES.get(*at))
                    {
                        app.switch_mode(ui.ctx(), *mode, true);
                    }
                }
            });
    });
    if app.palette_open {
        let ctx = ui.ctx().clone();
        let entries = palette_entries(app, &ctx);
        CommandPalette::new(tl!("Find tools and commands"), &entries, Bind::bound(&mut app.palette_open)).show(ui);
    }
}

/// What the palette searches: the menus' commands, each ready tool group, and the catalogue items
/// that are not commands of their own.
fn palette_entries(app: &LanternPdfApp, ctx: &egui::Context) -> Vec<HelpEntry> {
    let mut entries = app.menu_bar(ctx).help_entries(crate::menus::shell_target(ctx), &crate::menus::layout_options());
    for group in TOOL_GROUPS {
        if group.availability == Availability::Ready {
            let select = CommandRef::with_params("tool.group", serde_json::json!({ "group": group.id }));
            entries.push(HelpEntry::new(select, tl!(group.label)).with_path([tl!("Tool")]));
        }
        for section in group.sections {
            for item in section.items {
                if item.availability == Availability::Ready && lantern_pdf_engine::commands::command(item.command).is_none() {
                    entries.push(HelpEntry::new(item.command, tl!(item.label)).with_path([tl!(group.label)]));
                }
            }
        }
    }
    entries
}
