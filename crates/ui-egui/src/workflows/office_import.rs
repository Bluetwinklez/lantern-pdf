// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! One desktop import batch at a time. The worker never borrows the live session, and its
//! continuation runs on the UI thread after conversion, as picker continuations do.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lantern::host::queue::{JobQueue, Priority, QueueOptions, QueueOrder};
use lantern_pdf_engine::{Session, SourceKind, source_kind};

use crate::LanternPdfApp;
use crate::combine_ui::Convert;
use crate::notices::{self, ProgressKey, ProgressNotice};

type Complete = Box<dyn FnOnce(&mut LanternPdfApp, &egui::Context) + Send>;

#[derive(Default)]
pub(crate) struct OfficeImport {
    running: Option<Running>,
}

struct Running {
    queue: JobQueue<(), (Result<Complete, String>, bool)>,
    cancelled: Arc<AtomicBool>,
}

/// Paths can be checked before reading them. The worker still checks the file signature before
/// invoking the converter, so a PDF with an Office extension remains a PDF.
pub(super) fn office_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| lantern_pdf_engine::OFFICE_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

pub(super) fn convert_office(
    convert: Convert,
    failed: &str,
    name: &str,
    bytes: &Arc<Vec<u8>>,
    cancelled: &dyn Fn() -> bool,
    on_unsandboxed: &dyn Fn(),
) -> Result<Arc<Vec<u8>>, String> {
    // The converter's diagnostic may contain untranslated product names. Keep the original file
    // name in the caller's notice and use the interface's translated conversion error.
    lantern_pdf_engine::guard(|| convert(name, bytes, cancelled, on_unsandboxed)).ok().and_then(Result::ok).ok_or_else(|| failed.to_owned())
}

pub(super) fn convert_source(
    session: &Session,
    convert: Convert,
    failed: &str,
    name: &str,
    bytes: &Arc<Vec<u8>>,
    cancelled: &dyn Fn() -> bool,
    on_unsandboxed: &dyn Fn(),
) -> Result<(SourceKind, Arc<Vec<u8>>), String> {
    if source_kind(name, bytes) == Some(SourceKind::Office) {
        return convert_office(convert, failed, name, bytes, cancelled, on_unsandboxed).map(|pdf| (SourceKind::Office, pdf));
    }
    session.convert_to_pdf_inline(name, bytes).map_err(|error| error.to_string())
}

impl LanternPdfApp {
    pub(crate) fn notify_office_sandbox(&mut self, unsandboxed: bool) {
        if unsandboxed {
            self.notify_tr("The document converter ran without a sandbox.");
        }
    }

    /// Keep the lane occupied until cancellation takes effect. A new batch must not start
    /// writing into a folder while the previous batch may still be finishing a write there.
    pub(crate) fn office_import_busy(&mut self) -> bool {
        if self.office_import.running.is_some() {
            self.notify_tr("Wait for the Office documents to finish converting");
            return true;
        }
        false
    }

    pub(crate) fn start_office_import<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(Convert, &str, &dyn Fn() -> bool, &dyn Fn()) -> T + Send + 'static,
        complete: impl FnOnce(&mut Self, &egui::Context, T) + Send + 'static,
    ) {
        if self.office_import_busy() {
            return;
        }
        let queue = JobQueue::new(
            self.host.jobs_shared().clone(),
            self.wake.clone(),
            QueueOptions { lanes: 1, name: "lantern-pdf-office-import", order: QueueOrder::OldestFirst },
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let convert = self.combine_office.convert;
        let failed = tl!("the document could not be converted").to_owned();
        queue.submit((), Priority::VISIBLE, move |cancel| {
            let cancelled = || flag.load(Ordering::Relaxed) || cancel.is_cancelled();
            let unsandboxed = Cell::new(false);
            let result = lantern_pdf_engine::guard(|| {
                let result = work(convert, &failed, &cancelled, &|| unsandboxed.set(true));
                Box::new(move |app: &mut Self, ctx: &egui::Context| complete(app, ctx, result)) as Complete
            });
            (result, unsandboxed.get())
        });
        self.office_import.running = Some(Running { queue, cancelled });
        notices::set_progress(
            self,
            ProgressKey::OfficeImport,
            ProgressNotice { label: tl!("Preparing selected files…").to_owned(), fraction: 0.0, cancellable: true },
        );
        self.wake.wake();
    }

    pub(crate) fn cancel_office_import(&mut self) {
        if let Some(run) = &self.office_import.running {
            run.cancelled.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn poll_office_import(&mut self, ctx: &egui::Context) {
        let Some(run) = &self.office_import.running else { return };
        let Some(done) = run.queue.try_recv() else { return };
        let cancelled = run.cancelled.load(Ordering::Relaxed);
        self.office_import.running = None;
        notices::end_progress(self, ProgressKey::OfficeImport);
        let (result, unsandboxed) = done.result;
        self.notify_office_sandbox(unsandboxed);
        if cancelled {
            self.notify_tr("File conversion cancelled");
            return;
        }
        match result {
            Ok(complete) => complete(self, ctx),
            Err(_) => self.notify_tr("the document could not be converted"),
        }
    }

    #[cfg(test)]
    pub(crate) fn finish_office_import(&mut self, ctx: &egui::Context) {
        if let Some(run) = &self.office_import.running {
            assert!(run.queue.finish(std::time::Duration::from_secs(60)), "the import finished");
        }
        self.poll_office_import(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lantern::host::{AppInfo, Host, ManualJobs, Picked, ScriptedFiles};
    use std::path::PathBuf;

    fn app(files: Arc<ScriptedFiles>) -> LanternPdfApp {
        let info = AppInfo { id: "lantern-pdf", name: "Lantern PDF", version: "0" };
        let host = Host::builder(info).files(files).jobs(Arc::new(ManualJobs::new())).build();
        let mut app = LanternPdfApp::for_unit_tests_on(Arc::new(host));
        app.combine_office.convert = |name, _, _, _| {
            let width = match name {
                "report.docx" => 200.0,
                "budget.xlsx" => 300.0,
                _ => return Err("fixture refused".into()),
            };
            Session::new().create_blank(width, 400.0, 1).map_err(|e| e.to_string())
        };
        app
    }

    fn office(name: &str) -> (String, Vec<u8>) {
        (name.into(), b"PK\x03\x04".to_vec())
    }

    #[test]
    fn multiple_command_creates_a_combined_pdf_in_picker_order() {
        let pdf = Session::new().create_blank(400.0, 400.0, 1).unwrap();
        let pick = Picked::Contents(vec![office("report.docx"), ("source.pdf".into(), pdf.to_vec()), office("budget.xlsx")]);
        let mut app = app(Arc::new(ScriptedFiles::answering([pick])));
        let ctx = egui::Context::default();
        assert!(app.execute(&ctx, "create.multiple"));
        app.process_picks(&ctx);
        assert!(app.views.is_empty());
        assert!(app.office_import.running.is_some());
        app.finish_office_import(&ctx);
        let doc = app.session.get(app.views[0].id).unwrap();
        assert!(app.views[0].organize);
        assert!(doc.dirty);
        assert_eq!(doc.info.pages.len(), 3);
        let titles: Vec<_> = doc.info.outline.iter().map(|o| o.title.as_str()).collect();
        assert_eq!(titles, ["report", "source", "budget"]);
    }

    #[test]
    fn separate_command_converts_paths_and_keeps_existing_outputs() {
        let report = PathBuf::from("/in/report.docx");
        let budget = PathBuf::from("/in/budget.xlsx");
        let dir = PathBuf::from("/out");
        let files = Arc::new(
            ScriptedFiles::answering([Picked::Paths(vec![report.clone(), budget.clone()]), Picked::Paths(vec![dir.clone()])])
                .with_file(report, office("report.docx").1)
                .with_file(budget, office("budget.xlsx").1)
                .with_file(dir.join("report.pdf"), b"keep".to_vec()),
        );
        let mut app = app(files.clone());
        let ctx = egui::Context::default();
        assert!(app.execute(&ctx, "create.multiple_separate"));
        app.process_picks(&ctx);
        app.process_picks(&ctx);
        assert!(app.office_import.running.is_some());
        assert!(files.file(&dir.join("budget.pdf")).is_none());
        app.finish_office_import(&ctx);
        assert_eq!(files.file(&dir.join("report.pdf")).as_deref(), Some(b"keep".as_slice()));
        for name in ["report (2).pdf", "budget.pdf"] {
            assert!(files.file(&dir.join(name)).is_some_and(|pdf| pdf.starts_with(b"%PDF-")), "{name}");
        }
        assert!(app.views.is_empty());
    }

    #[test]
    fn insert_keeps_its_gap_and_rejects_an_edited_destination() {
        let pick = || Picked::Contents(vec![office("report.docx"), office("bad.docx"), office("budget.xlsx")]);
        let mut app = app(Arc::new(ScriptedFiles::answering([pick(), pick()])));
        let ctx = egui::Context::default();
        let original = app.session.create_blank(400.0, 400.0, 1).unwrap();
        app.open_new_document("target.pdf", original).unwrap();
        let id = app.views[0].id;
        app.insert_from_file_at(Some(0));
        app.process_picks(&ctx);
        assert_eq!(app.session.get(id).unwrap().info.pages.len(), 1);
        app.finish_office_import(&ctx);
        let widths: Vec<_> = app.session.get(id).unwrap().info.pages.iter().map(|p| p.crop[2] - p.crop[0]).collect();
        assert_eq!(widths, [200.0, 300.0, 400.0]);

        assert!(app.execute(&ctx, "page.insert"));
        app.process_picks(&ctx);
        assert!(app.apply_edit(&ctx, lantern_pdf_engine::Edit::DeletePages { pages: vec![0] }));
        app.finish_office_import(&ctx);
        assert_eq!(app.session.get(id).unwrap().info.pages.len(), 2, "the stale insertion was discarded");
    }

    #[test]
    fn cancelling_a_queued_batch_discards_the_result() {
        let mut app = app(Arc::new(ScriptedFiles::answering([Picked::Contents(vec![office("report.docx")])])));
        let ctx = egui::Context::default();
        assert!(app.execute(&ctx, "create.multiple"));
        app.process_picks(&ctx);
        assert!(app.office_import.running.is_some());
        app.cancel_office_import();
        app.finish_office_import(&ctx);
        assert!(app.views.is_empty());
        assert!(app.office_import.running.is_none());
    }
}
