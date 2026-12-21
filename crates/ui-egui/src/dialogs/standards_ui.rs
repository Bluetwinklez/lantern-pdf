// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Standards ▸ PDF/A: what the document declares, verifying it against PDF/A-2b or 3b, and
//! fixing what can be fixed (Save as PDF/A).

use lantern::ui::buttons::Button;
use lantern::ui::contract::{Bind, Entry, Show as _, ShowCollection as _, ShowContainer as _, WordSetCx as _};
use lantern::ui::dialog::{DialogId, DialogResult, DialogStack, StackDialog, dialog_id};
use lantern::ui::display::{Shade, Text};
use lantern::ui::form::Field;
use lantern::ui::list::{Finding, Findings, FindingsList, FindingsSummary, FindingsWords, Severity};
use lantern::ui::patterns::form_dialogs::FormDialog;
use lantern::ui::pickers::Select;
use lantern::ui::sections::{DialogRole, FooterButton};
use egui::Ui;
use lantern_pdf_engine::pdfa::pdfx::Inspection;
use lantern_pdf_engine::pdfa::{Issue, Level};

use crate::i18n;
use crate::LanternPdfApp;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PrintProfile {
    X1a,
    #[default]
    X4,
}

struct PdfxDialog {
    id: DialogId,
    profile: PrintProfile,
    inspection: Inspection,
}

impl LanternPdfApp {
    pub(crate) fn open_pdfx(&mut self) {
        let Some(inspection) = self.active_ids().and_then(|(_, id)| self.session.get(id)).and_then(|doc| doc.pdfx_inspect()) else {
            self.notify_tr("The document could not be read for PDF/X checks.");
            return;
        };
        crate::dialogs::host::open(self, PdfxDialog { id: dialog_id("pdfx"), profile: PrintProfile::default(), inspection });
    }
}

impl StackDialog for PdfxDialog {
    type Result = ();

    fn id(&self) -> DialogId {
        self.id
    }

    fn show(&mut self, ui: &mut Ui, _: &DialogStack) -> Option<DialogResult<()>> {
        let Self { profile, inspection, .. } = self;
        let close = FooterButton::new(tl!("Close").to_string(), DialogRole::Cancel);
        let out = FormDialog::new(tl!("PDF/X checks").to_string(), Bind::bound(profile)).shaped(|dialog| dialog.buttons([close])).show(
            ui,
            |ui, _, profile| {
                let choices = [Entry::new(PrintProfile::X1a, tl!("PDF/X-1a").to_string()), Entry::new(PrintProfile::X4, tl!("PDF/X-4").to_string())];
                let label = tl!("PDF/X profile");
                Field::new(label).show(ui, |ui, _| {
                    if let Some(value) = Select::new(label, Bind::given(*profile), &choices).show(ui).value().copied() {
                        *profile = value;
                    }
                });
                Text::new(tl!("Checks cover encryption, output intent and transparency resources. Full conformance requires a PDF/X validator."))
                    .show(ui);
                if inspection.encrypted {
                    Text::new(tl!("The document is encrypted.")).show(ui);
                }
                if !inspection.has_print_intent {
                    Text::new(tl!("The document has no PDF/X output intent.")).show(ui);
                } else if inspection.has_embedded_profile {
                    Text::new(tl!("The PDF/X output intent includes a profile stream.")).show(ui);
                } else {
                    Text::new(tl!("The PDF/X output intent has no embedded profile stream.")).show(ui);
                }
                if *profile == PrintProfile::X1a
                    && let Some(page) = inspection.transparent_page
                {
                    Text::new(crate::i18n::fmt(tl!("Page {n} has resources that can paint transparently."), &[("n", &(page + 1).to_string())]))
                        .show(ui);
                }
                true
            },
        );
        out.closed.map(|_| DialogResult::Cancel)
    }
}

/// The dialog's remembered choice: the level.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfaState {
    pub level: Level,
}

impl Default for PdfaState {
    fn default() -> Self {
        PdfaState { level: Level::A2b }
    }
}

/// The level as the value the form binds, which a form needs a default for.
#[derive(Clone, Debug, PartialEq)]
struct LevelForm {
    level: Level,
}

impl Default for LevelForm {
    fn default() -> Self {
        LevelForm { level: PdfaState::default().level }
    }
}

/// What a footer or body button asked for; `pdfa_pass` runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Verify,
    Convert,
    Remove,
}

/// What the dialog shows of the document, which only the app can read.
#[derive(Clone, Debug, Default)]
struct Shown {
    declared: String,
    /// The label of the button that removes the PDF/A identification, when one is declared.
    remove: Option<String>,
    intents: Vec<String>,
    /// The last verification; `None` until Verify runs and after the level changes.
    issues: Option<Vec<Issue>>,
}

/// Standards ▸ PDF/A, owned by the dialog host. Save as PDF/A and Verify keep it open.
pub(crate) struct PdfaDialog {
    id: DialogId,
    form: LevelForm,
    shown: Shown,
    action: Option<Action>,
}

fn removal() -> lantern_pdf_engine::Edit {
    lantern_pdf_engine::Edit::RemoveStandardId { standard: lantern_pdf_engine::Standard::PdfA }
}

impl LanternPdfApp {
    /// What the active document declares: the text, the removal button's label and the output intents.
    fn pdfa_declared(&self) -> Shown {
        let declared = self.active_ids().and_then(|(_, id)| self.session.get(id)).map(|d| d.standards()).unwrap_or_default();
        let mut standards: Vec<String> = declared.pdfa.iter().map(|(p, c)| format!("PDF/A-{p}{}", c.to_lowercase())).collect();
        standards.extend(declared.pdfua.map(|p| format!("PDF/UA-{p}")));
        let text = if standards.is_empty() { tl!("none").to_string() } else { standards.join(", ") };
        // Worded as Edit ▸ Undo will name it.
        let remove = declared.pdfa.is_some().then(|| crate::i18n::edit_label(&removal().label()));
        Shown { declared: text, remove, intents: declared.output_intents.clone(), issues: None }
    }

    /// Opens the PDF/A dialog on the remembered level, with nothing verified yet.
    pub(crate) fn open_pdfa(&mut self) {
        let dialog = PdfaDialog { id: dialog_id("pdfa"), form: LevelForm { level: self.pdfa.level }, shown: self.pdfa_declared(), action: None };
        // PLAN: assumed `fn open<D: StackDialog>(app: &mut LanternPdfApp, dialog: D)` (pdf-hub-w2)
        crate::dialogs::host::open(self, dialog);
    }

    /// What Lantern PDF's checks find in the active document at the chosen level.
    fn pdfa_verify(&self) -> Option<Vec<Issue>> {
        let (_, id) = self.active_ids()?;
        let level = self.pdfa.level;
        self.session.get(id).map(|d| d.pdfa_verify(level))
    }

    /// Converts, then what is left to fix; `None` when the conversion did not apply.
    fn pdfa_convert(&mut self, ctx: &egui::Context) -> Option<Vec<Issue>> {
        let level = self.pdfa.level;
        if !self.apply_edit(ctx, lantern_pdf_engine::Edit::ConvertPdfA { level }) {
            return None;
        }
        let issues = self.pdfa_verify().unwrap_or_default();
        let left = issues.len();
        self.notify(if left == 0 {
            crate::i18n::fmt(
                tl!("Lantern PDF's checks now find no problems for {level}. This is not a validator result. Save to keep the changes."),
                &[("level", level.label())],
            )
        } else {
            i18n::trn(
                i18n::current(),
                left as u64,
                "Fixed what could be fixed; {n} problem remains",
                "Fixed what could be fixed; {n} problems remain",
            )
        });
        Some(issues)
    }

    /// Runs what the open PDF/A dialog asked for and refreshes what it shows of the document.
    pub(crate) fn pdfa_pass(&mut self, ctx: &egui::Context) {
        // PLAN: assumed `self.dialogs: DialogHost` with `fn get_mut<D: StackDialog>(&mut self) -> Option<&mut D>` (pdf-hub-w1 field, pdf-hub-w2 host)
        let Some((level, action)) = self.dialogs.get_mut::<PdfaDialog>().map(|d| (d.form.level, d.action.take())) else { return };
        self.pdfa.level = level;
        // `Some(x)` replaces the shown issues with `x`.
        let issues = match action {
            Some(Action::Verify) => Some(self.pdfa_verify()),
            Some(Action::Convert) => self.pdfa_convert(ctx).map(Some),
            Some(Action::Remove) => self.apply_edit(ctx, removal()).then_some(None),
            None => None,
        };
        let current = self.pdfa_declared();
        if let Some(d) = self.dialogs.get_mut::<PdfaDialog>() {
            let kept = d.shown.issues.take();
            d.shown = Shown { issues: issues.unwrap_or(kept), ..current };
        }
    }
}

impl StackDialog for PdfaDialog {
    type Result = ();

    fn id(&self) -> DialogId {
        self.id
    }

    fn show(&mut self, ui: &mut Ui, _: &DialogStack) -> Option<DialogResult<()>> {
        let PdfaDialog { form, shown, action, .. } = self;
        let before = form.level;
        let out = FormDialog::new("PDF/A", Bind::bound(&mut *form))
            .ok_label(tl!("Save as PDF/A").to_string())
            .accept_stays_open(true)
            .cancel_label(tl!("Close").to_string())
            .alt_resets(false)
            .extra_buttons([FooterButton::new(tl!("Verify").to_string(), DialogRole::Other)])
            .show(ui, |ui, _, f| {
                Text::new(crate::i18n::fmt(tl!("Declared conformance: {shown}"), &[("shown", &shown.declared)])).show(ui);
                if let Some(label) = &shown.remove
                    && Button::new(label.clone()).show(ui).clicks > 0
                {
                    *action = Some(Action::Remove);
                }
                if !shown.intents.is_empty() {
                    let list = shown.intents.join(", ");
                    Text::new(crate::i18n::fmt(tl!("Output intent: {list}"), &[("list", &list)])).shade(Shade::Muted).show(ui);
                }
                let levels = [Level::A2b, Level::A3b].map(|l| Entry::new(l, l.label().to_string()));
                let caption = tl!("Conformance level:").to_string();
                Field::new(caption.clone()).show(ui, |ui, _| {
                    if let Some(l) = Select::new(caption.clone(), Bind::given(f.level), &levels).show(ui).value().copied() {
                        f.level = l;
                    }
                });
                match &shown.issues {
                    None => {
                        Text::new(tl!("Verify to see what the document needs.").to_string()).shade(Shade::Muted).show(ui);
                    }
                    Some(v) if v.is_empty() => {
                        Text::new(crate::i18n::fmt(
                            tl!("Lantern PDF's checks found no problems for {level}. This is not a validator result."),
                            &[("level", f.level.label())],
                        ))
                        .show(ui);
                    }
                    Some(v) => {
                        let findings: Vec<Finding> = v.iter().enumerate().map(|(n, i)| finding(n as u64, i)).collect();
                        FindingsSummary::new(&findings).show(ui);
                        // The dialog's body scrolls: the list takes its full height and owns no scroll of its own.
                        FindingsList::new(tl!("PDF/A problems").to_string()).natural_height(true).show_items(
                            ui,
                            &Findings::new(&findings),
                            &mut |key, icx| findings[*key as usize].row(&icx.words::<FindingsWords>()),
                        );
                    }
                }
                true
            });
        if form.level != before {
            shown.issues = None;
        }
        match out.picked {
            Some(0) => *action = Some(Action::Convert),
            Some(2) => *action = Some(Action::Verify),
            _ => {}
        }
        if out.accepted.is_some() {
            *action = Some(Action::Convert);
            None
        } else {
            out.closed.map(|_| DialogResult::Cancel)
        }
    }
}

/// An issue as a finding. The verifier hands the wording over whole, with the document's own name apart from it, so
/// the problem reads in this language and the name as it is.
fn finding(id: u64, i: &Issue) -> Finding {
    let page = i.page.map(|p| crate::i18n::fmt(tl!(" (page {p})"), &[("p", &(p + 1).to_string())])).unwrap_or_default();
    let fix = if i.fixable { String::new() } else { tl!("  · not fixable here").to_string() };
    Finding::new(id, Severity::Error, format!("{}{page}", i.said(&crate::i18n::words))).detail(format!("ISO 19005 {}{fix}", i.clause))
}

#[cfg(test)]
mod wording_tests {
    /// The Standards panel reports what Lantern PDF's own checks found; only a run of an external
    /// validator can state the stronger thing, and none is recorded here.
    #[test]
    fn no_standards_panel_wording_claims_conformance() {
        let source = include_str!("standards_ui.rs");
        // Built in pieces so that this file does not match itself.
        for phrase in [concat!("conform", "s to"), concat!("now ", "conforms")] {
            assert!(!source.contains(phrase), "a standards message makes a claim only a validator run can make: {phrase}");
        }
    }
}
