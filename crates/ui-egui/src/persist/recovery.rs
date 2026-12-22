// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Autosave and crash recovery.
//!
//! While documents have unsaved changes, the framework's `Autosave` decides when each is due
//! (every `AUTOSAVE_SECS`) and its working file is written through the framework's
//! `RecoveryStore` to the recovery folder. Saving, discarding or closing a document removes its
//! entry. At startup the app offers what a crashed run left, one document at a time; entries with
//! missing or damaged metadata recover without an original path, so saving asks for a
//! destination. A recovered document's original path is only a suggestion: anyone who can write
//! the folder can name any file in a sidecar, so the first Save after recovering asks where,
//! starting at that path, and later saves write where the user chose (#3923).
//!
//! Encrypted documents are stored encrypted (the working file is), so recovery never writes
//! plaintext of a protected document to disk. The web build has no recovery store.

use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::time::SystemTime;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Mutex, atomic::{AtomicU8, Ordering}};

#[cfg(not(target_arch = "wasm32"))]
use lantern::platform::autosave::{AutosaveDoc, RecoveryEntry, RecoveryMeta, RecoveryStore, SettingsMode, adopt_legacy_recovery, recovery_dir};
use lantern::ui::dialog::{DialogResult, RecoveredDocument, RecoveryAnswer, RecoveryDialog};

use crate::LanternPdfApp;

/// How often unsaved changes are written to the recovery folder.
pub const AUTOSAVE_SECS: f64 = 60.0;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct RecoveryWrite {
    revision: u64,
    state: AtomicU8,
}

#[cfg(not(target_arch = "wasm32"))]
impl RecoveryWrite {
    const PENDING: u8 = 0;
    const WRITING: u8 = 1;
    const COMPLETE: u8 = 2;
    const DISCARD: u8 = 3;
    const SUPERSEDED: u8 = 4;

    fn new(revision: u64) -> Self {
        Self { revision, state: AtomicU8::new(Self::PENDING) }
    }

    fn begin(&self) -> bool {
        self.state.compare_exchange(Self::PENDING, Self::WRITING, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// If a write is in progress its worker removes the files after publishing them.
    fn discard_here(&self) -> bool {
        matches!(self.state.swap(Self::DISCARD, Ordering::AcqRel), Self::PENDING | Self::COMPLETE | Self::SUPERSEDED)
    }

    fn discarded_during_write(&self) -> bool {
        self.state.swap(Self::COMPLETE, Ordering::AcqRel) == Self::DISCARD
    }

    fn supersede_if_pending(&self) {
        let _ = self.state.compare_exchange(Self::PENDING, Self::SUPERSEDED, Ordering::AcqRel, Ordering::Acquire);
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct RecoveryDone {
    write: Arc<RecoveryWrite>,
    stage: RecoveryStage,
}

#[cfg(not(target_arch = "wasm32"))]
enum RecoveryStage {
    Prepared(Result<lantern_pdf_engine::RecoverySnapshot, String>),
    Written(Result<(), String>),
}

#[cfg(not(target_arch = "wasm32"))]
fn write_snapshot(
    store: &RecoveryStore,
    snap: lantern_pdf_engine::RecoverySnapshot,
    revision: u64,
) -> Result<(), String> {
    let meta = RecoveryMeta {
        name: snap.name,
        original: snap.path.map(PathBuf::from),
        extension: "pdf".into(),
        revision,
        protected: snap.encrypted,
    };
    store.write(snap.doc.0, &meta, &snap.bytes).map_err(|e| e.to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn discard_copy(store: &RecoveryStore, id: u64) {
    if let Err(e) = store.discard(id) {
        log::warn!("couldn't remove a recovery copy: {e}");
    }
}

/// The folder an earlier Lantern PDF kept its recovery entries in (the portable data folder's
/// `Recovery`, else `~/Library/Application Support/Lantern PDF/Recovery` on macOS,
/// `%LOCALAPPDATA%\Lantern PDF\Recovery` on Windows, `$XDG_DATA_HOME/lantern-pdf/recovery` elsewhere).
/// What a crash left there is adopted into the current folder.
pub fn default_dir() -> Option<PathBuf> {
    if let Some(root) = crate::settings::nightly_profile_root() {
        return Some(root.join("autosave"));
    }
    if let Some(dir) = crate::settings::portable_dir() {
        return Some(dir.join("Recovery"));
    }
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support/Lantern PDF/Recovery"))
    } else if cfg!(windows) {
        env("LOCALAPPDATA").map(|d| d.join("Lantern PDF").join("Recovery"))
    } else {
        env("XDG_DATA_HOME").or_else(|| env("HOME").map(|h| h.join(".local/share"))).map(|d| d.join("lantern-pdf/recovery"))
    }
}

/// The recovery folder of this machine, after moving what the old folder ([`default_dir`]) holds
/// into it. The app's constructor takes it through its services.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prepare_platform_recovery_dir() -> Option<PathBuf> {
    if let Some(root) = crate::settings::nightly_profile_root() {
        return Some(root.join("autosave"));
    }
    let portable = crate::settings::portable_dir();
    let mode = if portable.is_some() { SettingsMode::SelfContained } else { SettingsMode::Platform };
    let dir = recovery_dir("Lantern PDF", "lantern-pdf", portable.as_deref(), mode, |k| std::env::var_os(k))?;
    if let Some(legacy) = default_dir() {
        let _ = adopt_legacy_recovery(&legacy, &dir);
    }
    Some(dir)
}

/// The OCR Verify screen's per-language user dictionary folder, next to the recovery store:
/// the portable data folder's `Dictionary` in portable mode, otherwise
/// `…/Lantern PDF/Dictionary` in the platform's per-user data folder. `None` where files are not
/// kept (the web build).
pub fn default_dictionary_dir() -> Option<PathBuf> {
    if let Some(root) = crate::settings::nightly_profile_root() {
        return Some(root.join("dictionary"));
    }
    if let Some(dir) = crate::settings::portable_dir() {
        return Some(dir.join("Dictionary"));
    }
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support/Lantern PDF/Dictionary"))
    } else if cfg!(windows) {
        env("LOCALAPPDATA").map(|d| d.join("Lantern PDF").join("Dictionary"))
    } else {
        env("XDG_DATA_HOME").or_else(|| env("HOME").map(|h| h.join(".local/share"))).map(|d| d.join("lantern-pdf/dictionary"))
    }
}

/// The longest the UI thread waits for a background recovery write that holds the serial lock.
#[cfg(not(target_arch = "wasm32"))]
const RECOVERY_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Takes `serial` with `try_lock`, retrying for at most `limit`; `None` when a writer still holds it.
/// A poisoned lock (a writer panicked) guards nothing, so it is taken as it is.
#[cfg(not(target_arch = "wasm32"))]
fn lock_within(serial: &Mutex<()>, limit: std::time::Duration) -> Option<std::sync::MutexGuard<'_, ()>> {
    let start = std::time::Instant::now();
    loop {
        match serial.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if start.elapsed() >= limit {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}

impl LanternPdfApp {
    /// True while a recovery copy is being prepared or published; quitting waits for it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn recovery_write_pending(&self) -> bool {
        !self.recovery_writes.is_empty()
    }

    /// Write snapshots of every document with unsaved changes now (a frame panicked, or a
    /// snapshot must replace an older one).
    pub fn autosave_now(&mut self) {
        self.autosave.autosave_now();
        #[cfg(not(target_arch = "wasm32"))]
        {
            // The frame-panic and redaction paths need the copy on disk before returning.
            // A background write may hold the lock (it is writing a copy): wait for it only a
            // moment, never indefinitely on the UI thread. When it does not let go in time the
            // timer keeps the documents due, so the next tick writes the copies instead.
            let serial = self.recovery_serial.clone();
            let Some(_write) = lock_within(&serial, RECOVERY_LOCK_WAIT) else {
                log::warn!("a recovery write is still running; the recovery copies are written at the next autosave");
                return;
            };
            let _cancelled = self.recovery_jobs.reprioritize(|_, _| None);
            for (id, _) in self.recovery_writes.drain() {
                self.autosave.forget(id);
                if !self.session.get(lantern_pdf_engine::DocId(id)).is_some_and(|doc| doc.dirty)
                    && let Some(store) = &self.recovery
                {
                    discard_copy(store, id);
                }
            }
            self.recovery_progress();
            self.autosave_pass(web_time::Instant::now(), true);
        }
    }

    /// Decide what is due at `now` and dispatch it. Whatever the timer stops tracking (a saved,
    /// undone-clean or closed document) loses its copy.
    #[cfg(not(target_arch = "wasm32"))]
    fn autosave_pass(&mut self, now: web_time::Instant, immediate: bool) {
        let Some(store) = self.recovery.clone() else { return };
        let docs: Vec<AutosaveDoc> =
            self.session.autosave_docs().map(|(id, revision, dirty)| AutosaveDoc { id: id.0, revision, dirty }).collect();
        for doc in &docs {
            if doc.dirty && let Some(write) = self.recovery_writes.get(&doc.id) && write.revision != doc.revision {
                write.supersede_if_pending();
            }
        }
        let due = self.autosave.due(now, docs.iter().cloned());
        let before = self.recovery_batch;
        for id in due.discard {
            self.discard_recovery_copy(id);
        }
        for id in due.save {
            let revision = docs.iter().find(|d| d.id == id).map_or(0, |d| d.revision);
            if self.recovery_writes.contains_key(&id) {
                // An undone-clean revision can become dirty again while its obsolete write
                // is still cleaning up. Leave this revision due for the next interval.
                self.autosave.forget(id);
                continue;
            }
            let Some(source) = self.session.recovery_source(lantern_pdf_engine::DocId(id)) else {
                self.finish_autosave(id, revision, Err("the document is no longer available".into()));
                continue;
            };
            if immediate {
                let result = source.prepare().ok_or_else(|| "the document could not be copied without its password fields".to_string())
                    .and_then(|snap| write_snapshot(&store, snap, revision));
                self.finish_autosave(id, revision, result);
                continue;
            }
            let write = Arc::new(RecoveryWrite::new(revision));
            self.recovery_writes.insert(id, write.clone());
            self.recovery_batch += 1;
            self.recovery_jobs.submit(id, lantern::host::queue::Priority::BACKGROUND, move |_| {
                let result = lantern_pdf_engine::guard(|| source.prepare())
                    .and_then(|snap| snap.ok_or_else(|| "the document could not be copied without its password fields".to_string()));
                RecoveryDone { write, stage: RecoveryStage::Prepared(result) }
            });
        }
        if self.recovery_batch != before {
            self.recovery_progress();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn poll_autosaves(&mut self) {
        let Some(store) = self.recovery.clone() else { return };
        let mut changed = false;
        while let Some(done) = self.recovery_jobs.try_recv() {
            let id = done.key;
            let RecoveryDone { write, stage } = done.result;
            if self.recovery_writes.get(&id).is_none_or(|current| !Arc::ptr_eq(current, &write)) {
                continue;
            }
            let revision = write.revision;
            let current = self.session.get(lantern_pdf_engine::DocId(id)).is_some_and(|doc| doc.dirty && doc.edit_generation() == revision)
                && write.state.load(Ordering::Acquire) == RecoveryWrite::PENDING;
            let result = match stage {
                RecoveryStage::Prepared(Ok(snap)) if current => {
                    self.publish_recovery(id, snap, write, store.clone());
                    continue;
                }
                // Record the superseded revision with the timer so its newer revision is due
                // next interval. No bytes from this preparation reached disk.
                RecoveryStage::Prepared(Ok(_)) => Ok(()),
                RecoveryStage::Prepared(Err(e)) | RecoveryStage::Written(Err(e)) => Err(e),
                RecoveryStage::Written(Ok(())) => Ok(()),
            };
            self.recovery_writes.remove(&id);
            self.finish_autosave(id, revision, result);
            changed = true;
        }
        if changed {
            self.recovery_progress();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn publish_recovery(
        &self,
        id: u64,
        snap: lantern_pdf_engine::RecoverySnapshot,
        write: Arc<RecoveryWrite>,
        store: Arc<RecoveryStore>,
    ) {
        let serial: Arc<Mutex<()>> = self.recovery_serial.clone();
        self.recovery_jobs.submit(id, lantern::host::queue::Priority::BACKGROUND, move |cancel| {
            let _guard = serial.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let result = if cancel.is_cancelled() || !write.begin() {
                Ok(())
            } else {
                let result = lantern_pdf_engine::guard(|| write_snapshot(&store, snap, write.revision)).and_then(|r| r);
                if write.discarded_during_write() {
                    discard_copy(&store, id);
                }
                result
            };
            RecoveryDone { write, stage: RecoveryStage::Written(result) }
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn recovery_progress(&mut self) {
        use crate::notices::{ProgressKey, ProgressNotice, end_progress, set_progress};
        if self.recovery_batch == 0 {
            return;
        }
        let remaining = self.recovery_writes.len();
        if remaining == 0 {
            self.recovery_batch = 0;
            end_progress(self, ProgressKey::Autosave);
        } else {
            let done = self.recovery_batch.saturating_sub(remaining);
            let fraction = done as f32 / self.recovery_batch as f32;
            set_progress(self, ProgressKey::Autosave, ProgressNotice {
                label: tl!("Writing recovery copies").to_string(),
                fraction,
                cancellable: false,
            });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_autosave(&mut self, id: u64, revision: u64, result: Result<(), String>) {
        if let Some(message) = self.autosave.finished(id, revision, result) {
            log::warn!("{message}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn discard_recovery_copy(&mut self, id: u64) {
        if let Some(store) = &self.recovery {
            match self.recovery_writes.get(&id) {
                Some(write) if !write.discard_here() => {}
                _ => {
                    discard_copy(store, id);
                }
            }
        }
    }

    /// Drop a document's recovery entry (it was saved, discarded or closed).
    pub(crate) fn forget_recovery(&mut self, doc: lantern_pdf_engine::DocId) {
        // Saved (to a destination the user chose), closed or reloaded from its file: the path is
        // no longer only what the sidecar said.
        self.recovered_paths.remove(&doc);
        self.autosave.forget(doc.0);
        #[cfg(not(target_arch = "wasm32"))]
        self.discard_recovery_copy(doc.0);
    }

    /// Replace a document's recovery snapshot with its current state now. After an edit that takes
    /// content out (Apply Redactions, Sanitize, Remove Hidden Information), the last snapshot still
    /// holds what went, until the next autosave, and for good if the app is killed before then.
    pub(crate) fn renew_recovery(&mut self, doc: lantern_pdf_engine::DocId) {
        self.forget_recovery(doc);
        self.autosave_now();
    }

    /// Autosave when the interval has passed (called by `logic`, which also runs while hidden).
    ///
    /// The deadline is monotonic (`web_time::Instant`): egui's input clock does not advance
    /// during a hidden `run_logic`, so using it would stall autosave or restart its interval.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn autosave_tick(&mut self, ctx: &egui::Context, now: web_time::Instant) {
        if self.recovery.is_none() {
            return;
        }
        self.poll_autosaves();
        self.autosave_pass(now, false);
        // An idle native window has no input-driven frames: wake it at the timer's deadline,
        // which exists only while a changed document waits for its write.
        if let Some(deadline) = self.autosave.deadline() {
            ctx.request_repaint_after(deadline.saturating_duration_since(now));
        }
    }

    /// The web keeps no recovery folder: nothing is autosaved.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn autosave_tick(&mut self, _ctx: &egui::Context, _now: web_time::Instant) {}

    /// Opens the offer for the first entry a previous run left, once nothing else (a password
    /// prompt of an entry just recovered) is in front, and acts on the answer. Called once per
    /// frame with the dialogs' other results.
    pub(crate) fn recovery_pass(&mut self, _ctx: &egui::Context) {
        if let Some(result) = self.dialogs.take::<RecoveryDialog>() {
            #[cfg(not(target_arch = "wasm32"))]
            match result {
                DialogResult::Ok(choice) => {
                    let keys: Vec<String> = if choice.apply_to_all {
                        self.recovered.iter().map(|e| e.key.clone()).collect()
                    } else {
                        self.recovered.first().map(|e| e.key.clone()).into_iter().collect()
                    };
                    match choice.answer {
                        RecoveryAnswer::Recover => self.recover(&keys),
                        RecoveryAnswer::Discard => self.discard_recovered(&keys),
                        // An answer this app doesn't know keeps the copy, like Escape.
                        _ => self.skip_offer(),
                    }
                }
                // Escape keeps the copy for the next launch and stops offering it in this run.
                _ => self.skip_offer(),
            }
            #[cfg(target_arch = "wasm32")]
            let _ = result;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.password_prompt.is_none()
            && !self.dialogs.is_open::<RecoveryDialog>()
            && let Some(entry) = self.recovered.first()
        {
            let age = SystemTime::now().duration_since(entry.saved).unwrap_or_default();
            let mut document = RecoveredDocument::new(entry.key.clone(), entry.meta.name.clone(), age);
            if entry.meta.protected {
                document = document.protected();
            }
            let dialog = RecoveryDialog::new(document).remaining(self.recovered.len());
            let _ = self.dialogs.open(dialog);
        }
    }

    /// Stops offering the first entry in this run; its copy stays for the next launch.
    #[cfg(not(target_arch = "wasm32"))]
    fn skip_offer(&mut self) {
        if !self.recovered.is_empty() {
            self.recovered.remove(0);
        }
    }

    /// Reopen recovered documents (`keys`), as unsaved changes at their original paths.
    pub fn recover(&mut self, keys: &[String]) {
        #[cfg(not(target_arch = "wasm32"))]
        for key in keys {
            let Some(at) = self.recovered.iter().position(|e| &e.key == key) else { continue };
            let entry = self.recovered.remove(at);
            self.startup_superseded = true;
            self.schedule_open(crate::OpenRequest {
                name: entry.meta.name.clone(),
                path: None,
                stamp: None,
                input: crate::open_worker::Input::Recovery(entry.path.clone()),
                password: None,
                activate: true,
                after_open: None,
                recovered: Some(entry.clone()),
                then: None,
                priority: lantern::host::queue::Priority::VISIBLE,
                target_group: None,
            });
        }
        #[cfg(target_arch = "wasm32")]
        let _ = keys;
    }

    /// The most recently opened tab came from `entry`: keep its recovery entry and path. The
    /// store replaces the old copy with this document's autosaves, and a sidecar that was
    /// missing or damaged is written again now, over the same bytes.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn finish_recovery(&mut self, entry: &RecoveryEntry) {
        let Some(id) = self.views.last().map(|v| v.id) else { return };
        let path = entry.meta.original.as_ref().map(|p| p.to_string_lossy().into_owned());
        self.session.mark_recovered(id, path.clone());
        if path.is_some() {
            self.recovered_paths.insert(id);
        }
        let revision = self.session.autosave_docs().find(|d| d.0 == id).map_or(0, |d| d.1);
        // The copy is already on disk: the timer waits for the next edit.
        self.autosave.mark_autosaved(id.0, revision);
        let Some(store) = self.recovery.clone() else { return };
        store.adopt(id.0, entry);
        let mut meta = entry.meta.clone();
        meta.revision = revision;
        meta.protected |= self.session.get(id).is_some_and(|d| d.info.encrypted);
        match std::fs::read(&entry.path) {
            Ok(bytes) => {
                if let Err(e) = store.write(id.0, &meta, &bytes) {
                    log::warn!("couldn't replace recovery metadata of {}: {e}", entry.path.display());
                }
            }
            Err(e) => log::warn!("couldn't read recovery copy {}: {e}", entry.path.display()),
        }
    }

    /// Delete recovery entries the user chose not to recover.
    pub fn discard_recovered(&mut self, keys: &[String]) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(store) = &self.recovery {
                for entry in self.recovered.iter().filter(|e| keys.contains(&e.key)) {
                    if let Err(e) = store.remove(entry) {
                        log::warn!("couldn't remove recovery entry {}: {e}", entry.key);
                    }
                }
            }
            self.recovered.retain(|e| !keys.contains(&e.key));
        }
        #[cfg(target_arch = "wasm32")]
        let _ = keys;
    }

    /// Clean shutdown: documents were saved or discarded, so nothing needs recovering.
    pub fn shutdown_recovery(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.first_dirty().is_none() && self.recovery.is_some() {
            let ids: Vec<_> = self.views.iter().map(|view| view.id.0).chain(self.recovery_writes.keys().copied()).collect();
            for id in ids {
                self.discard_recovery_copy(id);
            }
            // Only during shutdown, let a write already committing its files finish cleanup.
            let _write = self.recovery_serial.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod idle_tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use lantern::host::{AppInfo, Host, ManualJobs, ScriptedFiles};

    pub(super) struct TestDir(PathBuf);

    impl TestDir {
        /// A new folder of this test's own. The tests run on parallel threads of one process, and
        /// two can read the same clock time (it moves in microseconds on macOS), so a counter
        /// tells their folders apart; the time keeps runs of the process apart.
        pub(super) fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("lantern-pdf-idle-recovery-{}-{nonce}-{n}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        /// The folder.
        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        /// Remove the folder and what the test left in it.
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An app whose services name `recovery` as the recovery folder (none: recovery is off), and
    /// the host's scripted files and manual jobs.
    pub(super) fn app_in(recovery: Option<&Path>) -> (LanternPdfApp, Arc<ScriptedFiles>, Arc<ManualJobs>) {
        let files = Arc::new(ScriptedFiles::new());
        let jobs = Arc::new(ManualJobs::new());
        let info = AppInfo { id: "lantern-pdf", name: "Lantern PDF", version: env!("CARGO_PKG_VERSION") };
        let host = Host::builder(info).jobs(jobs.clone()).files(files.clone()).build();
        let wake = lantern::host::Wake::none();
        let clipboard = lantern::platform::clipboard::Clipboard::new(lantern::platform::clipboard::SystemClipboard::new());
        let (intake, _) = lantern::platform::open::FileIntake::new(wake.clone());
        let watch = lantern::platform::watch::FileWatch::new(wake.clone());
        let services = crate::AppServices::new(wake, clipboard, recovery.map(Path::to_path_buf), None, intake, watch);
        (LanternPdfApp::with_host(Arc::new(host), services), files, jobs)
    }

    /// The copies in `dir`.
    fn copies(dir: &Path) -> Vec<PathBuf> {
        let read = std::fs::read_dir(dir).unwrap();
        read.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "pdf")).collect()
    }

    fn frame(app: &mut LanternPdfApp, ctx: &egui::Context, now: web_time::Instant) -> Duration {
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.autosave_tick(ui.ctx(), now);
        });
        // Headless timer test: acknowledge texture uploads without a GPU backend.
        out.textures_delta.clear();
        out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    }

    /// #3923 (review on #4327): a copy that is not a regular file is refused before it is
    /// opened. The store lists a FIFO in the recovery folder as an entry, and reading it would
    /// hold the recovery until something wrote to it.
    #[cfg(unix)]
    #[test]
    fn a_snapshot_that_is_not_a_regular_file_is_refused_at_once() {
        use lantern::platform::autosave::RecoveryStore;

        let dir = TestDir::new();
        let folder = dir.path().join("recovery");
        let meta = |name: &str| lantern::platform::autosave::RecoveryMeta {
            name: name.into(),
            original: None,
            extension: "pdf".into(),
            revision: 1,
            protected: false,
        };
        let first = RecoveryStore::open(&folder).unwrap();
        first.write(1, &meta("fifo.pdf"), b"%PDF-1.7\n").unwrap();
        first.write(2, &meta("folder.pdf"), b"%PDF-1.7\n").unwrap();
        let fifo = folder.join(format!("{}.pdf", first.key(1)));
        let planted = folder.join(format!("{}.pdf", first.key(2)));
        std::fs::remove_file(&fifo).unwrap();
        match std::process::Command::new("mkfifo").arg(&fifo).status() {
            Ok(s) if s.success() => {}
            _ => return, // No mkfifo here: nothing to plant.
        }
        std::fs::remove_file(&planted).unwrap();
        std::fs::create_dir(&planted).unwrap();
        drop(first);
        let entries = RecoveryStore::open(&folder).unwrap().leftovers();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            let (tx, rx) = std::sync::mpsc::channel();
            let path = entry.path.clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::open_worker::read_recovery_copy(&path).map(|b| b.len()));
            });
            let read = rx.recv_timeout(Duration::from_secs(5)).expect("the read returned instead of waiting on the FIFO");
            assert_eq!(read.map_err(|e| e.kind()), Err(std::io::ErrorKind::InvalidInput), "{}", entry.path.display());
        }
    }

    /// P44: a run that was killed leaves its instance lock file behind (nothing runs the store's
    /// drop), but the OS let go of the lock itself when the process died. The next start opens the
    /// same folder anyway, still lists what the killed run saved, the saved copy reads back whole,
    /// and the stale lock file is cleared.
    #[test]
    fn a_killed_runs_leftover_lock_does_not_stop_the_next_start_from_recovering() {
        use lantern::platform::autosave::{RecoveryMeta, RecoveryStore};

        let dir = TestDir::new();
        let folder = dir.path().join("recovery");
        let meta = RecoveryMeta { name: "killed.pdf".into(), original: None, extension: "pdf".into(), revision: 1, protected: false };
        let killed = RecoveryStore::open(&folder).unwrap();
        killed.write(1, &meta, b"%PDF-1.7\n").unwrap();
        let lock_files = || -> Vec<String> {
            std::fs::read_dir(&folder)
                .unwrap()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("instance-") && n.ends_with(".lock"))
                .collect()
        };
        let lock = lock_files();
        assert_eq!(lock.len(), 1, "the run marks itself alive with one instance lock");
        // A killed process: the OS releases its file lock, but the lock file stays. Dropping the store
        // releases the lock (and removes the file, which a kill would not), so put the file back
        // unlocked. Forgetting the store instead would keep this process's handle, and so the lock, alive.
        drop(killed);
        std::fs::write(folder.join(&lock[0]), b"").unwrap();
        let next = RecoveryStore::open(&folder).expect("a leftover lock must not stop the folder from opening");
        let entries = next.leftovers();
        assert_eq!(entries.len(), 1, "the killed run's copy is offered");
        assert_eq!(crate::open_worker::read_recovery_copy(&entries[0].path).unwrap().as_slice(), b"%PDF-1.7\n");
        assert!(!lock_files().contains(&lock[0]), "the killed run's stale lock file is cleared");
    }

    /// Check that an edit after autosave is not written before its deadline, is written at it
    /// into the same entry, and lets the window sleep after.
    #[test]
    fn second_edit_after_autosave_schedules_next_deadline_and_updates_snapshot() {
        let dir = TestDir::new();
        let (mut app, _, jobs) = app_in(Some(&dir.path().join("recovery")));
        let folder = dir.path().join("recovery");
        let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
        let id = app.session.open_new("Untitled.pdf", bytes).unwrap();
        let ctx = egui::Context::default();
        let base = web_time::Instant::now();
        frame(&mut app, &ctx, base);
        frame(&mut app, &ctx, base + Duration::from_secs(60));
        assert!(copies(&folder).is_empty(), "the frame only queues the write");
        jobs.run_all();
        frame(&mut app, &ctx, base + Duration::from_secs(60));
        jobs.run_all();
        let entries = copies(&folder);
        assert_eq!(entries.len(), 1);
        let copy = entries[0].clone();
        let first = std::fs::read(&copy).unwrap();
        let mut delay = Duration::ZERO;
        for _ in 0..4 {
            delay = frame(&mut app, &ctx, base + Duration::from_secs(61));
        }
        assert_eq!(delay, Duration::MAX);

        app.session.apply(id, lantern_pdf_engine::Edit::SetInfo { key: "Title".into(), value: "Second edit".into() }).unwrap();
        for _ in 0..4 {
            delay = frame(&mut app, &ctx, base + Duration::from_secs(75));
        }
        assert!(delay > Duration::ZERO && delay <= Duration::from_secs(45), "second edit wakes by 120 seconds: {delay:?}");
        assert_eq!(std::fs::read(&copy).unwrap(), first, "editing does not overwrite the snapshot before its deadline");
        frame(&mut app, &ctx, base + Duration::from_secs(119));
        assert_eq!(std::fs::read(&copy).unwrap(), first);
        frame(&mut app, &ctx, base + Duration::from_secs(120));
        jobs.run_all();
        frame(&mut app, &ctx, base + Duration::from_secs(120));
        jobs.run_all();
        assert_eq!(copies(&folder), std::slice::from_ref(&copy), "the same document replaces its existing snapshot");
        let second = std::fs::read(&copy).unwrap();
        assert_ne!(second, first);
        let mut recovered = lantern_pdf_engine::Session::new();
        let restored = recovered.open("Snapshot.pdf", None, second.into(), None).unwrap();
        assert_eq!(recovered.get(restored).unwrap().info_value("Title"), Some("Second edit".into()));
        assert!(app.session.get(id).unwrap().dirty);
        for _ in 0..4 {
            delay = frame(&mut app, &ctx, base + Duration::from_secs(121));
        }
        assert_eq!(delay, Duration::MAX, "the second snapshot also lets the window sleep");
    }

    #[test]
    fn closing_before_the_worker_starts_drops_the_recovery_write() {
        let dir = TestDir::new();
        let folder = dir.path().join("recovery");
        let (mut app, _, jobs) = app_in(Some(&folder));
        let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
        let id = app.session.open_new("Untitled.pdf", bytes).unwrap();
        let ctx = egui::Context::default();
        let base = web_time::Instant::now();
        frame(&mut app, &ctx, base);
        frame(&mut app, &ctx, base + Duration::from_secs(60));
        app.forget_recovery(id);
        jobs.run_all();
        app.poll_autosaves();
        assert!(copies(&folder).is_empty());
    }

    #[test]
    fn only_the_writer_discards_a_copy_during_publication() {
        let write = RecoveryWrite::new(1);
        assert!(write.begin());
        assert!(!write.discard_here());
        assert!(!write.discard_here());
        assert!(write.discarded_during_write());
    }

    /// B3-PDF-01: a pending recovery write holds the quit until it is done, like an export.
    #[test]
    fn quit_waits_for_a_pending_recovery_write() {
        let dir = TestDir::new();
        let folder = dir.path().join("recovery");
        let (mut app, _, jobs) = app_in(Some(&folder));
        let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
        // The quit asks about documents shown in a tab: open it as Create does, with its tab.
        app.open_new_document("Untitled.pdf", bytes).unwrap();
        let ctx = egui::Context::default();
        let base = web_time::Instant::now();
        frame(&mut app, &ctx, base);
        frame(&mut app, &ctx, base + Duration::from_secs(60));
        assert!(app.recovery_write_pending(), "the frame queued a recovery write");
        assert!(!app.request_quit(&ctx), "the quit waits for the recovery write");
        assert!(app.quit_after_save);
        jobs.run_all();
        frame(&mut app, &ctx, base + Duration::from_secs(60));
        jobs.run_all();
        frame(&mut app, &ctx, base + Duration::from_secs(60));
        assert!(!app.recovery_write_pending(), "the write finished");
        app.quit_after_save = false;
        assert!(!app.request_quit(&ctx), "the unsaved document is asked about now");
        assert!(!app.quit_after_save, "the quit no longer waits for a writer");
    }

    /// B3-PDF-01: the UI thread's wait for the recovery lock is bounded.
    #[test]
    fn the_recovery_lock_wait_is_bounded() {
        let serial = std::sync::Mutex::new(());
        assert!(lock_within(&serial, Duration::from_millis(10)).is_some());
        let held = serial.lock().unwrap();
        assert!(lock_within(&serial, Duration::from_millis(20)).is_none(), "a held lock is given up on, not waited for");
        drop(held);
        assert!(lock_within(&serial, Duration::ZERO).is_some());
    }

    #[test]
    fn a_superseded_recovery_write_cannot_publish() {
        let write = RecoveryWrite::new(1);
        write.supersede_if_pending();
        assert!(!write.begin());
        assert!(write.discard_here(), "discard still removes the previous recovery copy");
    }

    /// Check that a clean document and a document with recovery disabled never schedule an autosave.
    #[test]
    fn clean_documents_and_disabled_recovery_do_not_schedule_autosave() {
        for recovery_enabled in [false, true] {
            let dir = TestDir::new();
            let folder = dir.path().join("recovery");
            let (mut app, ..) = app_in(recovery_enabled.then_some(folder.as_path()));
            let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
            if recovery_enabled {
                app.session.open("Clean.pdf", None, bytes, None).unwrap();
            } else {
                app.session.open_new("Unsaved.pdf", bytes).unwrap();
            }
            let ctx = egui::Context::default();
            let base = web_time::Instant::now();
            let mut delay = Duration::ZERO;
            for _ in 0..4 {
                delay = frame(&mut app, &ctx, base + Duration::from_secs(15));
            }
            assert_eq!(delay, Duration::MAX);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod sidecar_tests {
    use super::idle_tests::{TestDir, app_in};

    use crate::SaveTarget;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::time::Duration;

    /// #3923: a sidecar names a file the user can write (here, one that is not the document's).
    /// After Recover, Save asks where instead of writing that file; the file the user picks is
    /// the document's file from then on.
    #[test]
    fn the_first_save_after_recovering_asks_instead_of_writing_the_sidecars_path() {
        let _ctx = &egui::Context::default();
        let ctx = &egui::Context::default();
        let dir = TestDir::new();
        let folder = dir.path().join("recovery");
        let named = dir.path().join("named.pdf");
        std::fs::write(&named, b"someone else's file").unwrap();
        {
            let (mut crashed, ..) = app_in(Some(&folder));
            let bytes = crashed.session.create_blank(200.0, 300.0, 1).unwrap();
            crashed.open_bytes(ctx, "work.pdf", Some(named.to_string_lossy().into_owned()), bytes.to_vec()).unwrap();
            assert!(crashed.apply_edit(ctx, lantern_pdf_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
            crashed.autosave_now();
        }

        let (mut app, files, jobs) = app_in(Some(&folder));
        app.set_option(&egui::Context::default(), "language", "en").unwrap();
        assert_eq!(app.recovered.len(), 1);
        let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_eframe(move |cc| {
            crate::LanternPdfApp::install_runtime(&cc.egui_ctx);
            app
        });
        h.run_steps(4);
        h.get_by_label("Recover").click();
        for _ in 0..200 {
            jobs.run_all();
            h.step();
            if h.state().views.len() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(h.state().views.len(), 1);
        let chosen = dir.path().join("chosen.pdf");
        files.queue(lantern::host::Picked::Paths(vec![chosen.clone()]));

        assert!(!h.state_mut().save_active(ctx, SaveTarget::InPlace), "Save asks instead of writing the sidecar's path");
        for _ in 0..20 {
            jobs.run_all();
            h.step();
        }
        // Saves go through the host's files, which hold what is written in memory.
        assert!(files.file(&named).is_none(), "the named file is untouched");
        assert!(files.file(&chosen).expect("the save wrote the chosen file").starts_with(b"%PDF"), "the document went where the user chose");

        // The chosen file is the document's file now: the next Save writes it without asking.
        let ctx_h = h.ctx.clone();
        assert!(h.state_mut().apply_edit(&ctx_h, lantern_pdf_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        assert!(h.state_mut().save_active(ctx, SaveTarget::InPlace));
    }
}
