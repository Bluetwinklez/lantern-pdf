// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
use lantern::quit::{CloseAnswer, CloseGuard, CloseScope, GuardStep};
use lantern::ui::dialog::UnsavedChangesDialog;
use lantern::ui::runtime::windows::{WindowAction, WindowHost};
use lantern::ui::shell::embed::CloseDecision;
use lantern_pdf_engine::DocId;

use super::LanternPdfApp;
use super::SaveTarget;

/// Closes the root window once the app allows it; the close reaches [`LanternPdfApp::close_requested`].
fn close_root_window(ctx: &egui::Context) {
    let _ = WindowHost::of(ctx).act(egui::ViewportId::ROOT, WindowAction::Close);
    ctx.request_repaint();
}

impl LanternPdfApp {
    /// Close a tab, asking first if it has unsaved changes. A document under OCR review stays
    /// open until the review is accepted or rejected.
    pub fn request_close_tab(&mut self, ctx: &egui::Context, index: usize) {
        if self.hold_close_for_ocr_review(index) {
            return;
        }
        // Text typed into a field counts as an unsaved change. Another tab of the document (split
        // view) keeps the document's changes open, so closing this one asks only about its own.
        if self.asks_before_closing(index)
            && let Some(id) = self.views.get(index).map(|v| v.id)
        {
            if self.has_twin(index) {
                // The question is about this tab of the document (`asking_tab`).
                self.active = Some(index);
            }
            self.begin_close(ctx, CloseScope::Close, vec![id]);
        } else if !self.hold_close_for_whole_edit(index) {
            self.close_tab(index);
        }
    }

    /// File ▸ Close all: clean documents close at once; each one with unsaved changes asks.
    /// While a document is under OCR review, nothing closes: the review comes forward first.
    pub fn close_all(&mut self, ctx: &egui::Context) {
        if self.hold_for_any_ocr_review() {
            return;
        }
        for i in (0..self.views.len()).rev() {
            if !self.has_unsaved_work(i) && !self.hold_close_for_whole_edit(i) {
                self.close_tab(i);
            }
        }
        let dirty = self.dirty_documents();
        self.begin_close(ctx, CloseScope::Close, dirty);
    }

    /// File ▸ Revert on the active document: asks, and reverts it unless the user cancels.
    // PLAN: the `file.revert` command (commands.rs, owner pdf-hub) calls this in place of the `Dialog::Revert` confirmation.
    pub fn request_revert(&mut self, ctx: &egui::Context) {
        let Some((_, id)) = self.active_ids() else { return };
        self.begin_close(ctx, CloseScope::Revert, vec![id]);
    }

    /// A document whose OCR review is still open (a run, or a reading not yet accepted or
    /// rejected) does not close under it: closing would leave the review with nothing to apply
    /// to (#6485). The document comes to the front with its review, and a notice says what to
    /// do. Whether the close was held.
    pub(crate) fn hold_close_for_ocr_review(&mut self, index: usize) -> bool {
        let Some(id) = self.views.get(index).map(|v| v.id) else { return false };
        if !self.ocr_verify.holds_reading_of(id) {
            return false;
        }
        self.active = Some(index);
        self.ocr_verify.open = true;
        self.notify_tr("Accept or reject the OCR review before closing this document");
        true
    }

    /// A document whose Apply redactions, Sanitize or Flatten is still being made looks unchanged, so
    /// closing it would drop the edit without asking: the tab stays until the edit is in. Another tab
    /// of the document keeps it open, so that tab may go. Whether the close was held.
    fn hold_close_for_whole_edit(&mut self, index: usize) -> bool {
        let pending = self.views.get(index).is_some_and(|v| self.whole_edit_pending(v.id)) && !self.has_twin(index);
        if pending {
            self.notify_tr("Working");
        }
        pending
    }

    /// Close all and Quit close every document, so a document under OCR review holds them too
    /// ([`Self::hold_close_for_ocr_review`]), even when it has no unsaved changes. Whether they
    /// were held.
    fn hold_for_any_ocr_review(&mut self) -> bool {
        self.ocr_review_index().is_some_and(|i| self.hold_close_for_ocr_review(i))
    }

    /// The tab of the document whose OCR review is still open, if any.
    fn ocr_review_index(&self) -> Option<usize> {
        self.views.iter().position(|v| self.ocr_verify.holds_reading_of(v.id))
    }

    /// The reversion itself, once the user confirmed it through the close guard's Revert question.
    pub fn revert_active(&mut self, ctx: &egui::Context) {
        let Some((_, id)) = self.active_ids() else { return };
        match self.session.revert(id) {
            Ok(()) => {
                if let Some(i) = self.active
                    && let Some(d) = self.session.get(id)
                {
                    let view = &mut self.views[i];
                    view.document_changed(ctx, &d.info);
                    // Revert discards this source's uncommitted typing as well as model edits.
                    // Otherwise a later Save could write a rejected draft back into the file.
                    view.session.forms.focus = None;
                    // The focus goes with them, running no exit: a script changing the document
                    // just reverted would only make it unsaved again.
                    view.session.forms.focused = None;
                    view.session.forms.committed = None;
                    view.session.forms.unbaked.clear();
                    view.session.pending_edit = None;
                    // The redactions applied since the last save are discarded too. Those in the
                    // last web download stay, so later downloads keep the `_Redacted` name.
                    view.redactions_applied = view.redactions_downloaded;
                    view.redactions_undone_after_save = 0;
                    view.saved_redactions_cut_off = false;
                }
                // A signature placed since the last save is gone with the rest: the next save
                // doesn't ask to lock it (#2149).
                self.placed_signatures.remove(&id);
                self.notify_tr("Reverted to the last saved version");
            }
            Err(e) => self.notify_error(e),
        }
    }

    /// The first tab with unsaved changes.
    pub fn first_dirty(&self) -> Option<usize> {
        (0..self.views.len()).find(|&i| self.has_unsaved_work(i))
    }

    /// The documents with unsaved changes, in tab order, each once (split view shows one twice).
    fn dirty_documents(&self) -> Vec<DocId> {
        let mut out = Vec::new();
        for (i, view) in self.views.iter().enumerate() {
            if self.has_unsaved_work(i) && !out.contains(&view.id) {
                out.push(view.id);
            }
        }
        out
    }

    /// The tab a close question about document `id` is about: the active one when it shows `id`
    /// (in split view two tabs can), else the document's first.
    pub(crate) fn asking_tab(&self, id: DocId) -> Option<usize> {
        self.active.filter(|&a| self.views.get(a).is_some_and(|v| v.id == id)).or_else(|| self.views.iter().position(|v| v.id == id))
    }

    /// Starts the unsaved-changes question for `docs` under `scope`. A newer operation replaces
    /// one still asking; a quit it replaces is called off.
    pub(crate) fn begin_close(&mut self, ctx: &egui::Context, scope: CloseScope, docs: Vec<DocId>) {
        let Some(first) = docs.first().copied() else { return };
        if self.close_guard.as_ref().is_some_and(|g| g.scope() == CloseScope::Quit) {
            self.session_keeper.quit_cancelled();
        }
        self.close_guard = Some(CloseGuard::new(scope, docs));
        self.run_guard_step(ctx, GuardStep::Ask(first));
    }

    /// Request a normal application exit, preserving every unsaved document until answered.
    /// Returns false while the save/discard/cancel questions need a decision, or while an OCR
    /// review is still to be accepted or rejected.
    pub(crate) fn request_quit(&mut self, ctx: &egui::Context) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        if self.defer_quit_for_save() {
            return false;
        }
        if self.hold_for_any_ocr_review() {
            ctx.request_repaint();
            return false;
        }
        let dirty = self.dirty_documents();
        if dirty.is_empty() {
            close_root_window(ctx);
            return true;
        }
        // A second quit while the quit is asking leaves the question as it is, as a second close of the window does.
        if !self.close_guard.as_ref().is_some_and(|g| g.scope() == CloseScope::Quit) {
            self.begin_close(ctx, CloseScope::Quit, dirty);
        }
        ctx.request_repaint();
        false
    }

    /// The window's close, the one exit decision: held while an OCR review is open or a document
    /// has unsaved changes (text typed into a field counts), with the question asked; otherwise
    /// the window closes and nothing is left to recover.
    pub(crate) fn close_requested(&mut self, ctx: &egui::Context) -> CloseDecision {
        #[cfg(not(target_arch = "wasm32"))]
        if self.defer_quit_for_save() {
            return CloseDecision::Hold;
        }
        if self.hold_for_any_ocr_review() {
            if self.close_guard.as_ref().is_some_and(|g| g.scope() == CloseScope::Quit) {
                self.close_guard = None;
                self.session_keeper.quit_cancelled();
            }
            return CloseDecision::Hold;
        }
        let dirty = self.dirty_documents();
        if !dirty.is_empty() {
            // A second close of the window while the quit is asking leaves the question as it is.
            if !self.close_guard.as_ref().is_some_and(|g| g.scope() == CloseScope::Quit) {
                self.begin_close(ctx, CloseScope::Quit, dirty);
            }
            return CloseDecision::Hold;
        }
        self.shutdown_recovery();
        CloseDecision::Close
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn defer_quit_for_save(&mut self) -> bool {
        if self.background_writer_busy() {
            self.quit_after_save = true;
            return true;
        }
        false
    }

    /// True while any background writer still owns output: a save, a signed copy, an edit of a whole
    /// document (whose change is still to be asked about), a spreadsheet or image export, a split, a
    /// print on its way to the spooler, a timestamp request whose result is still to be written, or a
    /// recovery copy still being prepared or published.
    #[cfg(not(target_arch = "wasm32"))]
    fn background_writer_busy(&self) -> bool {
        quit_waits_for(
            self.pending_save.as_ref().is_some_and(|save| save.writing()) || self.writing_signed_copy() || self.document_work_holds_quit(),
            self.export_status.is_some() || self.spooling(),
            self.timestamp_pending.is_some(),
            self.recovery_write_pending(),
        )
    }

    /// Continues a quit that waited for a background writer, once none is left.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn resume_deferred_quit(&mut self, ctx: &egui::Context) {
        if self.quit_after_save && !self.background_writer_busy() {
            self.quit_after_save = false;
            self.request_quit(ctx);
        }
    }

    /// Takes the answer of the unsaved-changes dialog and runs what follows. Called once per
    /// frame with the dialogs' other results.
    pub(crate) fn close_guard_pass(&mut self, ctx: &egui::Context) {
        let Some(result) = self.dialogs.take::<UnsavedChangesDialog>() else { return };
        let (answer, all) = result.ok().map_or((CloseAnswer::Cancel, false), |a| (a.answer, a.apply_to_all));
        self.answer_close(ctx, answer, all);
        ctx.request_repaint();
    }

    /// Gives the guard the user's answer for the document it asks about.
    fn answer_close(&mut self, ctx: &egui::Context, answer: CloseAnswer, all: bool) {
        let Some(scope) = self.close_guard.as_ref().map(|g| g.scope()) else { return };
        // Quitting closes the unsaved tabs one by one (and brings each forward to save it):
        // remember what was open, and which tab was active, before the first one goes (#442).
        if scope == CloseScope::Quit && answer != CloseAnswer::Cancel {
            let open = self.open_session();
            self.session_keeper.quit_started(|| open);
        }
        let Some(guard) = self.close_guard.as_mut() else { return };
        let step = if all { guard.answer_all(answer) } else { guard.answer(answer) };
        self.run_guard_step(ctx, step);
    }

    /// Runs the guard's steps until one waits for the user or a save.
    fn run_guard_step(&mut self, ctx: &egui::Context, first: GuardStep<DocId>) {
        let mut step = first;
        loop {
            match step {
                GuardStep::Ask(doc) => {
                    self.ask_close(ctx, doc);
                    return;
                }
                GuardStep::Save(doc) => {
                    self.save_for_guard(ctx, doc);
                    return;
                }
                GuardStep::Discard(doc) => {
                    if self.discard_for_guard(ctx, doc) {
                        self.end_close_guard(ctx, false);
                        return;
                    }
                    let Some(guard) = self.close_guard.as_mut() else { return };
                    step = guard.discarded();
                }
                GuardStep::Cancelled => {
                    self.end_close_guard(ctx, false);
                    return;
                }
                GuardStep::Finished => {
                    self.end_close_guard(ctx, true);
                    return;
                }
            }
        }
    }

    /// Opens the question about `doc`. A document that has no tab left, or was saved by other
    /// means meanwhile, is answered as discarded: there is nothing to ask.
    fn ask_close(&mut self, ctx: &egui::Context, doc: DocId) {
        let Some(scope) = self.close_guard.as_ref().map(|g| g.scope()) else { return };
        let asks = self.asking_tab(doc).is_some_and(|i| scope == CloseScope::Revert || self.has_unsaved_work(i));
        if !asks {
            self.answer_close(ctx, CloseAnswer::DontSave, false);
            return;
        }
        let name = self.session.get(doc).map(|d| d.name.clone()).unwrap_or_default();
        let shown = crate::dialogs::shorten_middle(&name, 80);
        // Production asks about each document in turn, with no Apply to All box (`remaining(1)` leaves it out).
        // The question as production words it, on every platform: the name in the title, the consequence as a note.
        let dialog = UnsavedChangesDialog::new(scope, shown.clone()).remaining(1);
        let dialog = if scope == CloseScope::Revert {
            dialog
        } else {
            let template = match scope {
                CloseScope::Quit => tl!("Save changes to “{name}” before quitting?"),
                _ => tl!("Save changes to “{name}” before closing?"),
            };
            dialog
                .document_wording(true)
                .title(crate::i18n::fmt(template, &[("name", &shown)]))
                .message(tl!("Your changes will be lost if you don't save them."))
                .icon(lantern::behavior::IconId::new("save"))
                .dont_save_label(tl!("Don't save"))
        };
        self.close_guard_dialog = Some(self.dialogs.open(dialog));
    }

    /// Saves `doc`, then lets the guard go on. The save may finish on a later frame (the user
    /// choosing where); a failed or cancelled one ends the whole operation.
    fn save_for_guard(&mut self, ctx: &egui::Context, doc: DocId) {
        let Some(index) = self.asking_tab(doc) else {
            if let Some(step) = self.close_guard.as_mut().map(|g| g.saved()) {
                self.run_guard_step(ctx, step);
            }
            return;
        };
        // Bring the document forward: what's typed in its form is committed and saved with it,
        // and a field that rejects the value is shown where the user can fix it.
        self.active = Some(index);
        // `save_then` returns false both for a save that waits for the user and for one that did
        // not start, so the failure end is its `failed` continuation, never the return value.
        self.save_then(ctx, index, SaveTarget::InPlace, move |app, ctx| app.guard_saved(ctx, doc), move |app, ctx| app.guard_save_failed(ctx, doc));
    }

    /// The save `doc`'s question waited for failed or was cancelled: the guard ends the whole
    /// operation and the document stays open.
    fn guard_save_failed(&mut self, ctx: &egui::Context, doc: DocId) {
        if self.close_guard.as_ref().and_then(|g| g.current()) != Some(&doc) {
            return;
        }
        let Some(step) = self.close_guard.as_mut().map(|g| g.save_failed()) else { return };
        self.run_guard_step(ctx, step);
    }

    /// Whether a quit is waiting on the user's answers.
    pub(crate) fn quitting(&self) -> bool {
        self.close_guard.as_ref().is_some_and(|g| g.scope() == CloseScope::Quit)
    }

    /// The save `doc`'s question waited for was written. Save again if work arrived during the
    /// write, then close the tab and continue. An OCR review started meanwhile holds the close.
    fn guard_saved(&mut self, ctx: &egui::Context, doc: DocId) {
        let current = self.close_guard.as_ref().and_then(|g| g.current()) == Some(&doc);
        if let Some(i) = self.asking_tab(doc) {
            if self.hold_close_for_ocr_review(i) {
                if current {
                    self.end_close_guard(ctx, false);
                }
                return;
            }
            if self.views.iter().enumerate().any(|(i, view)| view.id == doc && self.has_unsaved_work(i)) {
                if current {
                    self.save_for_guard(ctx, doc);
                }
                return;
            }
            self.close_tab(i);
        }
        if !current {
            return;
        }
        let Some(step) = self.close_guard.as_mut().map(|g| g.saved()) else { return };
        self.run_guard_step(ctx, step);
    }

    /// Closes `doc`'s tab without saving (a revert keeps the tab and goes back to the saved file).
    /// Whether an OCR review held it.
    fn discard_for_guard(&mut self, ctx: &egui::Context, doc: DocId) -> bool {
        let Some(index) = self.asking_tab(doc) else { return false };
        if self.close_guard.as_ref().is_some_and(|g| g.scope() == CloseScope::Revert) {
            self.active = Some(index);
            self.revert_active(ctx);
            return false;
        }
        if self.hold_close_for_ocr_review(index) {
            return true;
        }
        self.close_tab(index);
        false
    }

    /// The guard is done. A finished quit closes the window, which asks `close_requested` again
    /// and finds nothing left at risk; a quit that ended cancelled or held is called off.
    fn end_close_guard(&mut self, ctx: &egui::Context, finished: bool) {
        self.close_guard_dialog = None;
        // Keep the completed quit until the window closes: settings still need the session saved
        // before the guard closed its documents.
        if finished && self.close_guard.as_ref().is_some_and(|guard| guard.scope() == CloseScope::Quit) {
            close_root_window(ctx);
            return;
        }
        let Some(guard) = self.close_guard.take() else { return };
        if guard.scope() != CloseScope::Quit {
            return;
        }
        self.session_keeper.quit_cancelled();
    }

    /// Whether leaving would lose work: a document with unsaved changes, or an OCR review not yet
    /// accepted or rejected. The browser's reload warning and the embedding page (`host_dirty`)
    /// both hear this.
    pub(crate) fn work_at_risk(&self) -> bool {
        self.first_dirty().is_some() || self.ocr_review_index().is_some()
    }
}

/// The one quit guard's rule: quitting waits while any of these writers is still running.
#[cfg(not(target_arch = "wasm32"))]
fn quit_waits_for(saving: bool, exporting: bool, timestamping: bool, recovering: bool) -> bool {
    saving || exporting || timestamping || recovering
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lantern::host::{AppInfo, Host, ManualJobs, ScriptedFiles};
    use lantern::ui::dialog::UnsavedChangesDialog;
    use lantern::ui::shell::embed::CloseDecision;

    use crate::LanternPdfApp;

    const APP_INFO: AppInfo = AppInfo { id: "lantern-pdf", name: "Lantern PDF", version: env!("CARGO_PKG_VERSION") };

    fn app(host: Host) -> LanternPdfApp {
        let wake = lantern::host::Wake::none();
        let clipboard = lantern::platform::clipboard::Clipboard::new(lantern::platform::clipboard::SystemClipboard::new());
        let (intake, _) = lantern::platform::open::FileIntake::new(wake.clone());
        let watch = lantern::platform::watch::FileWatch::new(wake.clone());
        LanternPdfApp::with_host(Arc::new(host), crate::AppServices::new(wake, clipboard, None, None, intake, watch))
    }

    /// The window's close is held, and the quit question asked, while a document has unsaved
    /// changes; a clean one closes.
    #[test]
    fn the_window_close_holds_while_work_is_at_risk_and_closes_when_clean() {
        let host = Host::builder(APP_INFO).jobs(Arc::new(ManualJobs::new())).files(Arc::new(ScriptedFiles::new())).build();
        let mut app = app(host);
        let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
        app.open_bytes(&egui::Context::default(), "a.pdf", None, bytes.to_vec()).unwrap();
        assert_eq!(app.close_requested(&egui::Context::default()), CloseDecision::Close, "nothing to lose");
        assert!(!app.dialogs.is_open::<UnsavedChangesDialog>());
        assert!(app.apply_edit(&egui::Context::default(), lantern_pdf_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        assert_eq!(app.close_requested(&egui::Context::default()), CloseDecision::Hold, "unsaved changes hold the close");
        assert!(app.dialogs.is_open::<UnsavedChangesDialog>(), "and the question is asked");
        assert_eq!(app.views.len(), 1);
    }

    #[test]
    fn cancelling_lock_signatures_during_quit_clears_quitting() {
        use lantern::quit::CloseAnswer;
        use lantern_pdf_engine::{Edit, NewAnnotation, Shape, Style};

        let host = Host::builder(APP_INFO).jobs(Arc::new(ManualJobs::new())).files(Arc::new(ScriptedFiles::new())).build();
        let mut app = app(host);
        let ctx = egui::Context::default();
        let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
        app.open_bytes(&ctx, "a.pdf", None, bytes.to_vec()).unwrap();
        let id = app.views[0].id;
        let shape = Shape::Signature { strokes: vec![vec![[10.0, 40.0], [40.0, 70.0], [70.0, 40.0]]] };
        let style = Style::default_for(&shape);
        let signature = NewAnnotation { page: 0, shape, style, contents: String::new(), author: "Ada".into() };
        assert!(app.apply_edit(&ctx, Edit::AddAnnotation(signature)));
        app.placed_signatures.insert(id);

        assert!(!app.request_quit(&ctx));
        app.answer_close(&ctx, CloseAnswer::Save, false);
        let dialog = app.prompts.lock_signatures.expect("saving during quit asks about the signature");
        assert!(app.quitting());
        assert!(app.pending_lock.is_some());

        assert!(app.dialogs.cancel_by_id(&ctx, dialog));
        app.prompts_pass(&ctx);

        assert!(!app.quitting());
        assert!(app.pending_lock.is_none());
        assert_eq!(app.views.len(), 1);
        assert!(app.session.get(id).unwrap().dirty);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn edit_during_background_save_rebases_revert_and_keeps_pending_close() {
        use lantern::host::NoPickFiles;
        use lantern_pdf_engine::Edit;

        use super::{CloseAnswer, SaveTarget};

        let jobs = Arc::new(ManualJobs::new());
        let host = Host::builder(APP_INFO).jobs(jobs.clone()).files(Arc::new(NoPickFiles::default())).build();
        let mut app = app(host);
        app.background_saves = true;
        let ctx = egui::Context::default();
        let original = app.session.create_blank(200.0, 300.0, 1).unwrap();
        let path = std::env::temp_dir().join(format!("lantern-pdf-save-during-close-{}.PDF", std::process::id()));
        std::fs::write(&path, original.as_slice()).unwrap();
        app.open_path(&path.to_string_lossy());
        jobs.run_all();
        app.poll_pending_opens(&ctx);
        let id = app.views[0].id;
        let title = |value: &str| Edit::SetInfo { key: "Title".into(), value: value.into() };

        app.session.apply(id, title("Written title")).unwrap();
        app.request_save(&ctx, SaveTarget::InPlace);
        jobs.run_all();
        app.poll_save_work(&ctx); // Prepared; the write has been queued.
        assert_eq!(std::fs::read(&path).unwrap().as_slice(), original.as_slice());
        app.session.apply(id, title("Later title")).unwrap();
        jobs.run_all();
        app.poll_save_work(&ctx);

        let written = std::fs::read(&path).unwrap();
        let doc = app.session.get(id).unwrap();
        assert_ne!(written.as_slice(), original.as_slice());
        assert_eq!(doc.saved_bytes().as_slice(), written.as_slice());
        assert_eq!(doc.info.title.as_deref(), Some("Later title"));
        assert!(doc.dirty && doc.can_undo().is_some());
        app.revert_active(&ctx);
        let doc = app.session.get(id).unwrap();
        assert_eq!(doc.info.title.as_deref(), Some("Written title"));
        assert_eq!(doc.bytes.as_slice(), written.as_slice());
        assert!(!doc.dirty);

        app.session.apply(id, title("Close title")).unwrap();
        app.request_close_tab(&ctx, 0);
        app.answer_close(&ctx, CloseAnswer::Save, false);
        jobs.run_all();
        app.poll_save_work(&ctx); // Queue the close's first write.
        app.session.apply(id, title("Latest title")).unwrap();
        jobs.run_all();
        app.poll_save_work(&ctx);
        assert!(app.close_guard.is_some(), "the write succeeded and close is still pending");
        assert_eq!(app.views.len(), 1, "the later edit still needs to be saved");

        for _ in 0..2 {
            jobs.run_all();
            app.poll_save_work(&ctx);
        }
        assert!(app.views.is_empty(), "the close continues once all edits are saved");
        assert!(app.close_guard.is_none());
        let saved = lantern_pdf_render::inspect(Arc::new(std::fs::read(&path).unwrap()), None).unwrap();
        assert_eq!(saved.title.as_deref(), Some("Latest title"));
        std::fs::remove_file(path).unwrap();
    }

    /// Quitting waits for a pending export (and timestamp), then continues on its own.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn quit_waits_for_a_pending_export() {
        assert!(super::quit_waits_for(false, true, false, false));
        assert!(super::quit_waits_for(false, false, true, false));
        assert!(super::quit_waits_for(true, false, false, false));
        assert!(super::quit_waits_for(false, false, false, true));
        assert!(!super::quit_waits_for(false, false, false, false));

        let host = Host::builder(APP_INFO).jobs(Arc::new(ManualJobs::new())).files(Arc::new(ScriptedFiles::new())).build();
        let mut app = app(host);
        let ctx = egui::Context::default();
        app.export_status = Some(Arc::new(crate::JobCount::default()));
        assert!(!app.request_quit(&ctx), "the quit waits for the export");
        assert!(app.quit_after_save);
        assert_eq!(app.close_requested(&ctx), CloseDecision::Hold);

        app.export_status = None;
        app.resume_deferred_quit(&ctx);
        assert!(!app.quit_after_save, "the waiting quit continues once the export is done");
    }
}
