// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Whole-document work runs on the host's job queue and lands on the owning frame.

use lantern::host::queue::{JobQueue, Priority};

use crate::LanternPdfApp;
use crate::notices::{self, ProgressKey, ProgressNotice};

pub(crate) type Completion = Box<dyn FnOnce(&mut LanternPdfApp, &egui::Context) + Send>;
pub(crate) type DocumentJobs = JobQueue<ProgressKey, Completion>;

impl LanternPdfApp {
    pub(crate) fn submit_document_work<T: Send + 'static>(
        &mut self,
        key: ProgressKey,
        label: String,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        land: impl FnOnce(&mut Self, &egui::Context, Result<T, String>) + Send + 'static,
    ) {
        self.document_jobs.submit(key, Priority::BACKGROUND, move |_| -> Completion {
            let result = lantern_pdf_engine::guard(work).and_then(|result| result);
            Box::new(move |app, ctx| land(app, ctx, result))
        });
        notices::set_progress(self, key, ProgressNotice { label, fraction: 0.0, cancellable: false });
        self.wake.wake();
    }

    /// Whether an edit of the whole document `id` (Apply redactions, Sanitize, Flatten) is still being
    /// made: the document has no sign of it yet, and closing it now would drop the edit without a word.
    pub(crate) fn whole_edit_pending(&self, id: crate::DocId) -> bool {
        self.document_jobs.contains(&ProgressKey::WholeEdit(id)) || self.document_jobs.counts().finished > 0
    }

    /// Whether quitting now would lose a whole-document edit or the files of a split. A result not
    /// taken in yet counts: what it does next is not known here, and it is taken in next pass.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn document_work_holds_quit(&self) -> bool {
        self.document_jobs.contains(&ProgressKey::Split)
            || self.document_jobs.counts().finished > 0
            || self.views.iter().any(|v| self.whole_edit_pending(v.id))
    }

    pub(crate) fn poll_document_work(&mut self, ctx: &egui::Context) {
        #[cfg(target_arch = "wasm32")]
        self.document_jobs.run_inline(1);
        while let Some(done) = self.document_jobs.try_recv() {
            notices::end_progress(self, done.key);
            (done.result)(self, ctx);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use lantern::host::{AppInfo, Host, ManualJobs, Picked, ScriptedFiles};
    use lantern_pdf_engine::{Edit, SplitBy, SplitPlan};

    use super::*;
    use crate::notices::ProgressRequest;

    fn app(files: Arc<ScriptedFiles>) -> (LanternPdfApp, Arc<ManualJobs>, egui::Context) {
        let jobs = Arc::new(ManualJobs::new());
        let host = Host::builder(AppInfo { id: "lantern-pdf", name: "Lantern PDF", version: "0" }).files(files).jobs(jobs.clone()).build();
        let mut app = LanternPdfApp::for_unit_tests_on(Arc::new(host));
        let ctx = egui::Context::default();
        app.set_option(&ctx, "language", "en").unwrap();
        app.open_bytes(&ctx, "first.txt", None, b"first".to_vec()).unwrap();
        jobs.run_all();
        (app, jobs, ctx)
    }

    fn assert_working(app: &LanternPdfApp, jobs: &ManualJobs, key: ProgressKey, label: &str) {
        assert!(jobs.waiting() > 0 && app.document_jobs.contains(&key));
        assert!(app.progress_requests.iter().any(|p| matches!(p, ProgressRequest::Set(k, n) if *k == key && n.label == label)));
    }

    #[test]
    fn split_requests_enqueue_and_show_working_for_building_and_writing() {
        for plan in [SplitPlan::By(SplitBy::PageCount(1)), SplitPlan::Size(1), SplitPlan::Bookmarks] {
            let dir = PathBuf::from("/scripted/split");
            let files = Arc::new(ScriptedFiles::answering([Picked::Paths(vec![dir.clone()])]));
            let (mut app, jobs, ctx) = app(files.clone());
            app.split_active(&ctx, &plan);
            assert_working(&app, &jobs, ProgressKey::Split, "Split document");
            assert!(files.requests().is_empty());
            jobs.run_all();
            app.poll_document_work(&ctx);
            app.progress_requests.clear();
            app.process_picks(&ctx);
            assert_working(&app, &jobs, ProgressKey::Split, "Split document");
            assert!(files.written().is_empty());
            jobs.run_all();
            app.poll_document_work(&ctx);
            let written = files.written();
            assert_eq!(written.len(), 1);
            assert_eq!(written[0].parent(), Some(dir.as_path()));
        }
    }

    #[test]
    fn accessibility_requests_enqueue_and_show_checking() {
        for untagged in [false, true] {
            let (mut app, jobs, ctx) = app(Arc::new(ScriptedFiles::held()));
            let (_, id) = app.active_ids().unwrap();
            if untagged {
                app.find_untagged_content();
            } else {
                app.run_accessibility_check();
            }
            assert_working(&app, &jobs, ProgressKey::Accessibility, "Checking…");
            assert_eq!(app.a11y.checking, Some(id));
            assert!(app.a11y.report.is_none());
            jobs.run_all();
            app.poll_document_work(&ctx);
            assert_eq!(app.a11y.checking, None);
            assert_eq!(app.a11y.report.as_ref().map(|(doc, _)| *doc), Some(id));
        }
    }

    #[test]
    fn whole_document_edit_requests_enqueue_and_show_working() {
        for edit in [
            Edit::ApplyRedactions { pages: None },
            Edit::Sanitize,
            Edit::Flatten { comments: true, fields: false },
            Edit::Flatten { comments: false, fields: true },
        ] {
            let (mut app, jobs, ctx) = app(Arc::new(ScriptedFiles::held()));
            let (_, id) = app.active_ids().unwrap();
            if matches!(edit, Edit::ApplyRedactions { .. }) {
                app.redact_pages(&ctx, &[0]);
                assert_eq!(app.session.get(id).unwrap().redaction_marks(), 1);
            }
            let generation = app.session.get(id).unwrap().edit_generation();
            let label = edit.label().to_string();
            assert!(app.apply_edit(&ctx, edit));
            assert_working(&app, &jobs, ProgressKey::WholeEdit(id), &label);
            assert_eq!(app.session.get(id).unwrap().edit_generation(), generation);
            jobs.run_all();
            app.poll_document_work(&ctx);
            let doc = app.session.get(id).unwrap();
            assert_eq!(doc.can_undo(), Some(label.as_str()));
            assert_eq!(doc.edit_generation(), generation + 1);
        }
    }

    /// An edit still being made is not lost to a close or a quit: the tab stays, and the quit asks
    /// about the change once it is in.
    #[test]
    fn closing_and_quitting_wait_for_a_whole_document_edit() {
        let (mut app, jobs, ctx) = app(Arc::new(ScriptedFiles::held()));
        app.close_tab(0);
        let blank = app.session.create_blank(200.0, 300.0, 1).unwrap();
        app.open_bytes(&ctx, "clean.pdf", None, blank.to_vec()).unwrap();
        assert!(app.first_dirty().is_none());
        assert!(app.apply_edit(&ctx, Edit::Sanitize));
        app.request_close_tab(&ctx, 0);
        app.close_all(&ctx);
        assert_eq!(app.views.len(), 1, "the tab stays until the edit is in");
        assert!(!app.request_quit(&ctx));
        assert!(app.quit_after_save && app.close_guard.is_none(), "the quit waits, with nothing to ask yet");
        jobs.run_all();
        app.poll_document_work(&ctx);
        app.resume_deferred_quit(&ctx);
        assert!(!app.quit_after_save);
        assert_eq!(app.first_dirty(), Some(0));
        assert!(app.close_guard.is_some(), "and then asks about the change");
    }

    #[test]
    fn whole_document_edit_leaves_newer_changes_intact() {
        let (mut app, jobs, ctx) = app(Arc::new(ScriptedFiles::held()));
        let (_, id) = app.active_ids().unwrap();
        assert!(app.apply_edit(&ctx, Edit::Sanitize));
        assert!(app.apply_edit(&ctx, Edit::SetInfo { key: "Title".into(), value: "New title".into() }));
        let current = app.session.get(id).unwrap().bytes.clone();
        jobs.run_all();
        app.poll_document_work(&ctx);
        assert_eq!(app.session.get(id).unwrap().bytes, current);
        assert!(app.last_edit_refusal.as_deref().is_some_and(|message| message.contains("the document changed")));
    }
}
