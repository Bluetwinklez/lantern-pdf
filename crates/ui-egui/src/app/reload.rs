// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Reload a document when its file changes on disk (#431): a LaTeX or Typst build rewriting the
//! PDF that is open shows its new version without reopening it.
//!
//! The framework's [`FileWatch`] looks at the files and reads a changed one once it ends like a
//! whole PDF; this module decides what a new version does to its document. A clean document is
//! reloaded in place, keeping its tab, page, zoom and scroll; one with unsaved changes gets a
//! notice instead. Lantern PDF's own saves record the file's version on the watch
//! (`SaveFlow::written`), so they never reload.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lantern::host::queue::Priority;
use lantern::platform::watch::{Changed, FileStamp, FileWatch, ReadPolicy};
use lantern_pdf_engine::{DocId, PreparedDocument};

use crate::LanternPdfApp;
use crate::notices::{self, ProgressKey, ProgressNotice};

/// How much of the end of a changed file is read first to see whether it is a whole PDF: a file
/// still being written then costs one small read.
const TAIL: usize = 1024;

pub(crate) struct PendingReload {
    token: u64,
    revision: u64,
    path: PathBuf,
    password: Option<zeroize::Zeroizing<String>>,
    manual: bool,
}

pub(crate) struct ReloadResult {
    token: u64,
    stamp: Option<FileStamp>,
    kind: ReloadKind,
}

enum ReloadKind {
    Unchanged,
    NeedsConfirmation,
    ReadFailed(String),
    Prepared(Result<PreparedDocument, String>),
}

/// `watch` as the open documents' files are watched: a changed file is read whole once its last
/// KiB holds `%%EOF`. `AppServices::new` applies it to the watch it is given, the system's or a
/// test's, so the read rule lives in one place.
pub(crate) fn document_watch(watch: FileWatch<DocId>) -> FileWatch<DocId> {
    watch.read(ReadPolicy::Whole { tail: TAIL, complete: Arc::new(|end: &[u8]| end.windows(5).any(|w| w == b"%%EOF")) })
}

impl LanternPdfApp {
    /// Each pass: reload what the notice bar's Reload asked for, tell the watch which files are
    /// open (it sends nothing when the list is the one sent last), and act on the new versions
    /// it found. Nothing here reads the frame's input: the reload request and the changes are
    /// taken once from where they wait, so a second pass in a frame finds only what arrived since
    /// the first.
    pub(crate) fn watch_files(&mut self, ctx: &egui::Context) {
        // Every open document with a file, while the preference is on. Turning it off stops the
        // watching; the versions recorded stay, so a save still asks about a file changed on disk.
        let mut files: Vec<(DocId, PathBuf)> = Vec::new();
        if self.reload_changed_files {
            for view in &self.views {
                let Some(path) = self.session.get(view.id).and_then(|d| d.path.as_deref()) else { continue };
                // Two tabs of one document watch its file once.
                if !files.iter().any(|(id, _)| *id == view.id) {
                    files.push((view.id, PathBuf::from(path)));
                }
            }
        }
        self.watch.set(files);
        self.watch.tick();
        // A dialog acts on the active document when its OK is pressed: replacing the document
        // under it would apply the dialog to another version (#3917). The changes wait in the
        // watch until it closes, and are checked then: one found for a file no longer watched, or
        // before a save that came meanwhile, is dropped by `take_changes` (#1802).
        if self.holds_reload() {
            return;
        }
        let mut latest: Vec<Changed<DocId>> = Vec::new();
        for change in self.watch.take_changes() {
            if let Some(slot) = latest.iter_mut().find(|c| c.key == change.key) {
                *slot = change;
            } else {
                latest.push(change);
            }
        }
        for change in latest {
            self.file_changed(change);
        }
        if let Some(id) = self.reload_request.take()
            && let Some(path) = self.session.get(id).and_then(|d| d.path.as_deref()).map(PathBuf::from)
        {
            self.queue_reload(id, path, None, true);
        }
        while !self.holds_reload() && let Some(done) = self.reload_jobs.try_recv() {
            self.apply_reload(ctx, done.key, done.result);
        }
    }

    /// A dialog or prompt is open: new versions wait (#3917). The full-screen prompt is not modal
    /// elsewhere, but it is about the version on screen; the changed-on-disk question of a save
    /// holds until the save has taken its answer, since replacing the document first would save
    /// another version than the one the user was asked about.
    fn holds_reload(&self) -> bool {
        self.modal_open() || self.prompts.full_screen.is_some() || self.pending_save.as_ref().is_some_and(|p| p.asking())
    }

    /// A watched file has a new version: reload its document, or say so when it has unsaved
    /// changes. Stale versions never reach here: [`FileWatch::take_changes`] drops them.
    fn file_changed(&mut self, change: Changed<DocId>) {
        let manual = self.pending_reloads.get(&change.key).is_some_and(|pending| pending.manual);
        let watched = change.bytes.map(|bytes| (change.stamp, bytes));
        self.queue_reload(change.key, change.path, watched, manual);
    }

    /// Manual reads and replacement PDF preparation share the same open context as normal opens.
    fn queue_reload(&mut self, id: DocId, path: PathBuf, watched: Option<(FileStamp, Arc<Vec<u8>>)>, manual: bool) {
        let Some(doc) = self.session.get(id) else { return };
        let has_unsaved = self.views.iter().enumerate().any(|(i, v)| v.id == id && self.has_unsaved_work(i));
        let password = match self.session.reload_password(id) {
            Ok(password) => password.map(zeroize::Zeroizing::new),
            Err(e) if manual => {
                let name = doc.name.clone();
                self.notify_fmt("Couldn't reload {name}: {e}", &[("name", &name), ("e", &e.to_string())]);
                return;
            }
            Err(_) => {
                for view in self.views.iter_mut().filter(|v| v.id == id) {
                    view.disk_changed = true;
                }
                return;
            }
        };
        let token = self.next_open_token.wrapping_add(1);
        self.next_open_token = token;
        let revision = doc.edit_generation();
        let (name, document_path, saved) = (doc.name.clone(), doc.path.clone(), doc.saved_bytes());
        let context = self.session.open_context();
        let read_path = path.clone();
        let open_password = password.clone();
        self.pending_reloads.insert(id, PendingReload { token, revision, path, password, manual });
        self.reload_jobs.submit(id, Priority::VISIBLE, move |_| {
            let (stamp, bytes) = match watched {
                Some((stamp, bytes)) => (Some(stamp), Ok(bytes)),
                None => (FileStamp::at(&read_path), std::fs::read(&read_path).map(Arc::new)),
            };
            let kind = match bytes {
                Err(e) => ReloadKind::ReadFailed(e.to_string()),
                // Finder metadata changes can make the watch deliver identical bytes.
                Ok(bytes) if !manual && bytes.as_slice() == saved.as_slice() => ReloadKind::Unchanged,
                Ok(_) if !manual && has_unsaved => ReloadKind::NeedsConfirmation,
                Ok(bytes) => {
                    let password = open_password.as_deref().map(String::as_str);
                    ReloadKind::Prepared(context.prepare_open(name, document_path, bytes, password).map_err(|e| e.to_string()))
                }
            };
            ReloadResult { token, stamp, kind }
        });
        if manual || !has_unsaved {
            notices::set_progress(self, ProgressKey::Reload(id), ProgressNotice {
                label: tl!("Reading replacement PDF").to_string(),
                fraction: 0.0,
                cancellable: false,
            });
        }
    }

    /// Apply only the latest reply for this path and revision, after any modal dialog closes.
    fn apply_reload(&mut self, ctx: &egui::Context, id: DocId, result: ReloadResult) {
        if self.pending_reloads.get(&id).is_none_or(|p| p.token != result.token) {
            return;
        }
        let Some(pending) = self.pending_reloads.remove(&id) else { return };
        notices::end_progress(self, ProgressKey::Reload(id));
        let Some(doc) = self.session.get(id) else { return };
        if doc.path.as_deref().map(Path::new) != Some(pending.path.as_path()) || (!pending.manual && !self.reload_changed_files) {
            return;
        }
        if FileStamp::at(&pending.path) != result.stamp {
            if pending.manual {
                self.notify_tr("The file changed again while it was being read. Reload again to open the latest version.");
            }
            return;
        }
        let name = doc.name.clone();
        if matches!(&result.kind, ReloadKind::Unchanged) {
            if doc.edit_generation() == pending.revision {
                self.watch.known_as(id, &pending.path, result.stamp);
            }
            return;
        }
        let has_work = self.views.iter().enumerate().any(|(i, v)| {
            v.id == id && if pending.manual { self.has_unsaved_typing(i) } else { self.has_unsaved_work(i) }
        });
        let skipped_dirty = matches!(&result.kind, ReloadKind::NeedsConfirmation);
        if has_work || skipped_dirty || doc.edit_generation() != pending.revision {
            for view in self.views.iter_mut().filter(|v| v.id == id) {
                view.disk_changed = true;
            }
            if pending.manual {
                self.notify_tr("The document has newer edits or text being typed. Finish typing before reloading again.");
            }
            return;
        }
        if pending.manual && !matches!(&result.kind, ReloadKind::ReadFailed(_)) {
            self.watch.known_as(id, &pending.path, result.stamp);
        }
        let replacement = match result.kind {
            ReloadKind::Unchanged | ReloadKind::NeedsConfirmation => return,
            ReloadKind::ReadFailed(e) => {
                self.notify_fmt("Couldn't read {name}: {e}", &[("name", &name), ("e", &e)]);
                return;
            }
            ReloadKind::Prepared(result) => result.and_then(|prepared| {
                // Unlocking changes which password may be used without changing the edit generation.
                let password = self.session.reload_password(id).map_err(|e| e.to_string())?;
                if password.as_deref() != pending.password.as_deref().map(String::as_str) {
                    return Err("the document's permissions changed while reloading".into());
                }
                self.session.commit_reload(id, prepared).map_err(|e| e.to_string())
            }),
        };
        match replacement {
            Ok(()) => {
                // Whatever was unsaved is gone, so there is nothing left to recover, and no
                // signature placed since the last save is left to ask about locking (#2149).
                self.forget_recovery(id);
                self.placed_signatures.remove(&id);
                if let Some(doc) = self.session.get(id) {
                    for view in self.views.iter_mut().filter(|v| v.id == id) {
                        view.document_replaced(ctx, &doc.info);
                    }
                }
                // What the form's scripts said while it opened, as on opening.
                let out = self.session.take_js_output(id);
                self.handle_js(ctx, id, out);
            }
            Err(e) => {
                self.notify_fmt("Couldn't reload {name}: {e}", &[("name", &name), ("e", &e)]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use lantern::host::{AppInfo, Host, ManualJobs, NoPickFiles, Wake};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;
    use crate::SaveTarget;

    /// An `n`-page PDF with a proper xref table.
    fn fixture(n: usize) -> Vec<u8> {
        let mut objs: Vec<String> = vec!["<< /Type /Catalog /Pages 2 0 R >>".into()];
        let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 3 + i)).collect();
        objs.push(format!("<< /Type /Pages /Kids [{}] /Count {n} /MediaBox [0 0 200 300] >>", kids.join(" ")));
        for _ in 0..n {
            objs.push("<< /Type /Page /Parent 2 0 R >>".into());
        }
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

    /// A fresh temporary folder with `thesis.pdf` in it, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(test: &str, bytes: &[u8]) -> (Self, String) {
            let dir = std::env::temp_dir().join(format!("lantern-pdf-watch-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("thesis.pdf").to_string_lossy().into_owned();
            std::fs::write(&path, bytes).unwrap();
            (Self(dir), path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Rewrite `path` as a build does, with a later modification time.
    fn rebuild(path: &str, bytes: &[u8], later: u64) {
        std::fs::write(path, bytes).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(60 * later)).unwrap();
    }

    /// The app with `path` open, on a host whose files go to the disk without a picker and whose
    /// jobs run between frames, watching through an inline watch: each pass looks once.
    struct Rig {
        h: Harness<'static, LanternPdfApp>,
        jobs: Arc<ManualJobs>,
    }

    impl Rig {
        fn new(path: &str) -> Self {
            let jobs = Arc::new(ManualJobs::new());
            let info = AppInfo { id: "lantern-pdf", name: "Lantern PDF", version: env!("CARGO_PKG_VERSION") };
            let host = Arc::new(Host::builder(info).jobs(jobs.clone()).files(Arc::new(NoPickFiles::default())).build());
            let (intake, _) = lantern::platform::open::FileIntake::new(Wake::none());
            let clipboard = lantern::platform::clipboard::Clipboard::new(lantern::platform::clipboard::EventClipboard::new(|| 0, |_| Ok(0)));
            // PLAN: assumed `AppServices::new(wake, clipboard, recovery_dir, update_source, intake, watch)` (L-207, pdf-hub-w1)
            let services = crate::AppServices::new(Wake::none(), clipboard, None, None, intake, FileWatch::new(Wake::none()).inline());
            let path = path.to_owned();
            let h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
                crate::LanternPdfApp::install_runtime(&cc.egui_ctx);
                {
                    let mut app = LanternPdfApp::with_host(host, services);
                    app.set_option(&cc.egui_ctx, "language", "en").unwrap();
                    app.open_path(&path);
                    app
                }
            });
            let mut rig = Self { h, jobs };
            rig.steps(4);
            rig
        }

        /// `n` frames, running the jobs the app queued before each one.
        fn steps(&mut self, n: usize) {
            for _ in 0..n {
                self.jobs.run_all();
                self.h.run_steps(1);
            }
        }

        fn app(&mut self) -> &mut LanternPdfApp {
            self.h.state_mut()
        }

        fn doc(&self) -> &lantern_pdf_engine::Document {
            let app = self.h.state();
            app.session.get(app.views[0].id).unwrap()
        }
    }

    /// #2348 review (CodeRabbit): a reload from disk replaces the document, so a signature
    /// placed since the last save is gone and the next save doesn't ask to lock it. A new
    /// version that can't be opened keeps the document, and the mark with it.
    #[test]
    fn reloading_from_disk_forgets_a_signature_just_placed() {
        let (_dir, path) = TempDir::new("lock-reload", &fixture(1));
        let mut r = Rig::new(&path);
        let id = r.app().views[0].id;
        r.app().placed_signatures.insert(id);

        // A build that left a broken file: found, read, and refused by the engine.
        rebuild(&path, b"not a pdf\n%%EOF\n", 1);
        r.steps(4);
        assert_eq!(r.doc().info.pages.len(), 1, "the broken version was not applied");
        assert!(r.app().placed_signatures.contains(&id), "a failed reload keeps the mark");

        rebuild(&path, &fixture(2), 2);
        r.steps(4);
        assert_eq!(r.doc().info.pages.len(), 2, "the new version was reloaded");
        assert!(!r.app().placed_signatures.contains(&id), "the reloaded document has no placed signature");
    }

    /// #1802: the watch found version B of the file, then the user saved version C over it
    /// before B was applied. B is older than the document now: it is not applied, the undo history
    /// stays, and C stays on disk.
    #[test]
    fn a_version_found_before_a_save_is_not_applied_over_it() {
        let (_dir, path) = TempDir::new("stale-save", &fixture(2));
        let mut r = Rig::new(&path);
        // B lands and the watch finds it (one look sees it, the next sees it settled and reads
        // it) before a pass takes it.
        rebuild(&path, &fixture(3), 1);
        r.app().watch.tick();
        r.app().watch.tick();

        let app = r.app();
        app.views[0].select_pages(&[0]);
        app.apply_edit(&egui::Context::default(), lantern_pdf_engine::Edit::RotatePages { pages: vec![0], degrees: 90 });
        // B is on disk, not the A the document came from: Save asks first (#2166), and the
        // user saves C over it.
        assert!(!app.save_active(&egui::Context::default(), SaveTarget::InPlace), "asks before writing over B");
        r.steps(2);
        assert_eq!(r.doc().info.pages.len(), 2, "B waits while the question is open");
        r.h.get_by_label("Save anyway").click();
        r.steps(4);

        let d = r.doc();
        assert!(!d.dirty, "saved version C");
        assert_eq!(d.info.pages.len(), 2, "the stale version was not applied over the saved one");
        assert!(d.can_undo().is_some(), "the saved document and its history stay");
        assert_eq!(std::fs::read(&path).unwrap(), d.saved_bytes().as_slice(), "C is still on disk");
    }

    #[test]
    fn another_edit_invalidates_a_save_before_publication() {
        let original = fixture(2);
        let (_dir, path) = TempDir::new("save-worker-revision", &original);
        let mut r = Rig::new(&path);
        let ctx = r.h.ctx.clone();
        let app = r.app();
        app.background_saves = true;
        let id = app.views[0].id;
        app.session.apply(id, lantern_pdf_engine::Edit::SetInfo { key: "Title".into(), value: "First title".into() }).unwrap();
        app.request_save(&ctx, SaveTarget::InPlace);
        r.jobs.run_all();
        assert_eq!(std::fs::read(&path).unwrap(), original);
        r.app().session.apply(id, lantern_pdf_engine::Edit::SetInfo { key: "Title".into(), value: "Latest title".into() }).unwrap();
        r.steps(4);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(r.doc().dirty);

        r.app().request_save(&ctx, SaveTarget::InPlace);
        r.steps(5);
        assert!(!r.doc().dirty);
        assert_eq!(std::fs::read(&path).unwrap(), r.doc().saved_bytes().as_slice());
    }

    #[test]
    fn a_watched_reload_is_dropped_after_an_edit() {
        let (_dir, path) = TempDir::new("reload-worker-revision", &fixture(2));
        let mut r = Rig::new(&path);
        let ctx = r.h.ctx.clone();
        let id = r.app().views[0].id;
        rebuild(&path, &fixture(3), 1);
        r.app().watch_files(&ctx);
        r.app().watch_files(&ctx);
        assert!(r.app().pending_reloads.contains_key(&id));
        r.jobs.run_all();
        r.app().session.apply(id, lantern_pdf_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }).unwrap();
        r.steps(3);
        assert_eq!(r.doc().info.pages.len(), 2);
        assert!(r.doc().dirty);
        assert!(r.app().views[0].disk_changed);
    }
}
