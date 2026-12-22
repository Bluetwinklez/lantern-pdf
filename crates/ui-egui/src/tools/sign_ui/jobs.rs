// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Signing workers own their inputs. Only the frame changes the draft or the live document.

use std::path::{Path, PathBuf};

use lantern::host::PickRequest;
use lantern::host::queue::{JobQueue, Priority, QueueOptions};
#[cfg(not(target_arch = "wasm32"))]
use lantern::platform::watch::FileStamp;
use lantern_pdf_engine::sign::{self, DigitalId};
use lantern_pdf_engine::{DocId, PreparedSave, SignOptions};

use super::{DigitalIdEntry, NewIdDraft, SignGraphic, SignStep, appearance_labels, create_id_file, entry_for, id_dir, keychain_id, windows_id};
use crate::files::PickTarget;
use crate::notices::{self, ProgressKey, ProgressNotice};
use crate::{FilePurpose, LanternPdfApp};

#[derive(Default)]
pub(crate) struct SigningJobs {
    queue: Option<JobQueue<(), Result<SignResult, String>>>,
    picking: bool,
    saving: bool,
}

struct SignRequest {
    doc: DocId,
    target: Option<PickTarget>,
    opts: SignOptions,
    choice: SignGraphic,
}

struct SignedCopy {
    doc: DocId,
    path: PathBuf,
    field: Option<String>,
    choice: SignGraphic,
    #[cfg(not(target_arch = "wasm32"))]
    stamp: Option<FileStamp>,
}

enum SignResult {
    Configured(DigitalIdEntry, bool),
    Unlocked(SignRequest, Box<DigitalId>),
    Prepared(SignedCopy, PreparedSave),
    Written(SignedCopy, PreparedSave),
}

fn open_id_file(path: &str, password: &str, lang: crate::i18n::Lang) -> Result<DigitalId, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    sign::pkcs12::open(&bytes, password).map_err(|e| match e {
        sign::SignError::WrongPassword => crate::i18n::tr(lang, "The password is incorrect.").to_owned(),
        e => e.to_string(),
    })
}

impl LanternPdfApp {
    pub(crate) fn signing_busy(&self) -> bool {
        self.signing_jobs.queue.is_some() || self.signing_jobs.picking
    }

    /// Whether a signed copy is being made or written: quitting now would lose it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn writing_signed_copy(&self) -> bool {
        self.signing_jobs.saving
    }

    fn submit_sign_job(&mut self, ctx: &egui::Context, run: impl FnOnce() -> Result<SignResult, String> + Send + 'static) {
        let queue = JobQueue::new(
            self.host.jobs_shared().clone(),
            self.wake.clone(),
            QueueOptions { name: "lantern-pdf-sign", ..QueueOptions::default() },
        );
        queue.submit((), Priority::VISIBLE, move |_| lantern_pdf_engine::guard(run).and_then(|result| result));
        self.signing_jobs.queue = Some(queue);
        ctx.request_repaint();
    }

    pub(super) fn configure_digital_id(&mut self, ctx: &egui::Context) {
        if self.signing_busy() {
            return;
        }
        let Some(draft) = self.sign_draft.as_mut() else { return };
        draft.error = None;
        let draft = draft.new_id.clone();
        let now = self.session.now_secs();
        let lang = crate::i18n::current();
        self.submit_sign_job(ctx, move || {
            let entry = if draft.create {
                let (path, cert) = create_id_file(&draft, id_dir(), now)?;
                entry_for(&path.to_string_lossy(), &cert)
            } else {
                let id = open_id_file(&draft.file, &draft.file_password, lang)?;
                entry_for(&draft.file, &id.certificate)
            };
            Ok(SignResult::Configured(entry, draft.create))
        });
    }

    /// Open the selected identity before offering Save As, so a bad password stays in the dialog.
    pub(super) fn finish_signing(&mut self, ctx: &egui::Context) -> Result<(), String> {
        if self.signing_busy() || !self.commit_form_typing(ctx) {
            return Ok(());
        }
        let Some((_, doc)) = self.active_ids() else { return Err("no document".into()) };
        let draft = self.sign_draft.as_ref().ok_or("nothing to sign")?;
        let entry = draft.selected.and_then(|i| self.digital_ids.get(i)).filter(|e| e.unusable.is_none()).ok_or("Choose a digital ID.")?;
        let path = entry.path.clone();
        let password = zeroize::Zeroizing::new(draft.password.clone());
        let some = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        let graphic = match self.graphic_sig(&draft.graphic) {
            Some(saved) if draft.rect.is_some() || draft.field.is_some() => {
                Some(crate::fill_sign::graphic(&saved).ok_or("The saved signature has nothing to draw.")?)
            }
            _ => None,
        };
        let lang = crate::i18n::current();
        let opts = SignOptions {
            field: draft.field.clone(),
            page: draft.page,
            rect: draft.rect,
            reason: some(&draft.reason),
            location: some(&draft.location),
            certify: draft.certify,
            appearance: draft.appearance.clone(),
            appearance_labels: appearance_labels(lang).0,
            graphic,
            ..SignOptions::default()
        };
        let request = SignRequest { doc, target: self.pick_target(Some(doc)), opts, choice: draft.graphic.clone() };
        self.submit_sign_job(ctx, move || {
            let id = if path.starts_with("keychain:") {
                keychain_id(&path)?
            } else if path.starts_with("windows:") {
                windows_id(&path)?
            } else {
                open_id_file(&path, &password, lang)?
            };
            Ok(SignResult::Unlocked(request, Box::new(id)))
        });
        Ok(())
    }

    fn pick_signed_copy(&mut self, mut sign: SignRequest, id: DigitalId) {
        self.sign_draft = None;
        if !self.still_pick_target(sign.target) {
            return;
        }
        let Some(doc) = self.session.get(sign.doc) else { return };
        let stem = doc.name.trim_end_matches(".pdf").trim_end_matches(".PDF");
        let mut request = PickRequest::save(FilePurpose::SignedCopy.key()).file_name(format!("{stem}_signed.pdf")).filter("PDF", &["pdf"]);
        if let Some(parent) = doc.path.as_deref().and_then(|p| Path::new(p).parent()) {
            request = request.default_directory(parent);
        }
        self.signing_jobs.picking = true;
        // Check the target in the continuation so even a stale choice clears the pending picker.
        self.pick_file(request, None, move |app, ctx, picked| {
            app.signing_jobs.picking = false;
            let Some(path) = picked.first_path() else { return };
            if !app.still_pick_target(sign.target) || !app.commit_typing_in(ctx, sign.doc) {
                return;
            }
            let snapshot = match app.session.save_snapshot(sign.doc) {
                Ok(snapshot) => snapshot,
                Err(e) => return app.notify_error(e),
            };
            sign.opts.date = app.session.signing_date();
            let copy = SignedCopy {
                doc: sign.doc,
                field: sign.opts.field.clone(),
                choice: sign.choice,
                #[cfg(not(target_arch = "wasm32"))]
                stamp: FileStamp::at(&path),
                path,
            };
            app.signing_jobs.saving = true;
            app.sign_progress(tl!("Preparing PDF"), 0.0);
            app.submit_sign_job(ctx, move || {
                let prepared = snapshot.prepare_signature(&id, sign.opts).map_err(|e| e.to_string())?;
                Ok(SignResult::Prepared(copy, prepared))
            });
        });
    }

    fn sign_progress(&mut self, label: &str, fraction: f32) {
        notices::set_progress(self, ProgressKey::Sign, ProgressNotice { label: label.to_owned(), fraction, cancellable: false });
    }

    fn end_sign_progress(&mut self) {
        self.signing_jobs.saving = false;
        notices::end_progress(self, ProgressKey::Sign);
    }

    fn signed_copy_is_current(&self, doc: DocId, prepared: &PreparedSave) -> bool {
        self.session.prepared_save_is_current(doc, prepared)
            && !self.views.iter().enumerate().any(|(i, view)| view.id == doc && self.has_unsaved_typing(i))
    }

    fn write_signed_copy(&mut self, ctx: &egui::Context, copy: SignedCopy, prepared: PreparedSave) {
        if !self.signed_copy_is_current(copy.doc, &prepared) {
            self.end_sign_progress();
            self.notify_tr("The document changed while the PDF was being prepared. Save again to include the latest changes.");
            return;
        }
        self.sign_progress(tl!("Writing PDF"), 0.5);
        self.submit_sign_job(ctx, move || {
            #[cfg(not(target_arch = "wasm32"))]
            if FileStamp::at(&copy.path) != copy.stamp {
                return Err("the destination changed while the PDF was being prepared".into());
            }
            lantern::atomic::atomic_write(&copy.path, prepared.bytes()).map_err(|e| format!("Could not save: {e}"))?;
            #[cfg(not(target_arch = "wasm32"))]
            let copy = SignedCopy { stamp: FileStamp::at(&copy.path), ..copy };
            Ok(SignResult::Written(copy, prepared))
        });
    }

    fn adopt_signed_copy(&mut self, ctx: &egui::Context, copy: SignedCopy, prepared: PreparedSave) {
        self.end_sign_progress();
        let SignedCopy { doc, path, field, choice, .. } = copy;
        // Our own write is not a change on disk to reload (#431).
        #[cfg(not(target_arch = "wasm32"))]
        self.watch.known_as(doc, &path, copy.stamp);
        #[cfg(target_os = "macos")]
        crate::macos_association::repair(&path);
        if !self.signed_copy_is_current(doc, &prepared) {
            self.notify_fmt("Saved an earlier version of {name}. Save again to include the latest changes.", &[("name", &path.display().to_string())]);
            return;
        }
        self.presign = None;
        if let Err(e) = self.session.mark_prepared_signed(doc, prepared, path.to_string_lossy().into_owned()) {
            self.notify_error(e);
            return;
        }
        // PostSign runs on the saved state. Its changes are left to save and its messages follow the save notice.
        let after = field.as_deref().and_then(|f| self.session.run_sign_event(doc, f, lantern_pdf_engine::js::SignEvent::After).err());
        let said = self.session.take_js_output(doc);
        self.sign_graphic = choice;
        if let Some(view) = self.views.iter_mut().find(|v| v.id == doc) {
            view.invalidate_content();
        }
        self.set_right(Some(crate::RightPanel::Signatures));
        self.notify_fmt("Signed and saved to {path}", &[("path", &path.display().to_string())]);
        self.handle_js(ctx, doc, said);
        if let Some(e) = after {
            self.notify_fmt("Signed and saved, but the form's postSign script couldn't finish: {e}", &[("e", &e.to_string())]);
        }
    }

    pub(crate) fn poll_signing_jobs(&mut self, ctx: &egui::Context) {
        let Some(queue) = &self.signing_jobs.queue else { return };
        #[cfg(target_arch = "wasm32")]
        queue.run_inline(1);
        let Some(done) = queue.try_recv() else { return };
        self.signing_jobs.queue = None;
        match done.result {
            Ok(SignResult::Configured(entry, created)) => {
                // Keep a newly saved ID accessible even if its dialog was dismissed during generation.
                if self.sign_draft.is_some() || created {
                    let selected = self.store_digital_id(entry);
                    if let Some(draft) = self.sign_draft.as_mut() {
                        draft.selected = Some(selected);
                        draft.step = SignStep::Choose;
                        draft.error = None;
                        draft.new_id = NewIdDraft::default();
                    }
                }
            }
            Ok(SignResult::Unlocked(request, id)) => {
                if self.sign_draft.is_some() {
                    self.pick_signed_copy(request, *id);
                }
            }
            Ok(SignResult::Prepared(copy, prepared)) => self.write_signed_copy(ctx, copy, prepared),
            Ok(SignResult::Written(copy, prepared)) => self.adopt_signed_copy(ctx, copy, prepared),
            Err(e) if self.signing_jobs.saving => {
                self.end_sign_progress();
                self.notify(e);
            }
            Err(e) => {
                if let Some(draft) = self.sign_draft.as_mut() {
                    draft.error = Some(e);
                }
            }
        }
    }
}
