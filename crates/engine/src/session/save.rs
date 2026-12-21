// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
use super::{
    Arc, DocId, Document, EditError, Keys, OpenError, RecoverySnapshot, RenderPool, SaveOptions, Session, SignOptions, StatusCaptions, TrustStore,
    display_bytes, display_config, editor_signatures, guard, render_threads, writable, write_full, write_incremental, xfa_sync_datasets,
};

use lantern_pdf_cos::Document as CosDocument;

/// Owned inputs to serialization and validation. The COS clone shares its backing data.
pub struct SaveSnapshot {
    stamp: (DocId, u64),
    path: Option<String>,
    editor: Option<(CosDocument, Arc<Vec<u8>>, Option<String>, Keys)>,
    bytes: Arc<Vec<u8>>,
    signed: bool,
    read_only_reason: Option<String>,
    password: Option<String>,
    pages: usize,
    mod_date: Option<String>,
}

/// The validated file and the editing base opened from it.
pub struct PreparedSave {
    stamp: (DocId, u64),
    path: Option<String>,
    bytes: Arc<Vec<u8>>,
    reopened: Option<CosDocument>,
    keys: Option<Keys>,
    preserves_objects: bool,
}

impl SaveSnapshot {
    /// Sign and reopen this snapshot on a worker, ready for the session to adopt after writing.
    pub fn prepare_signature(self, id: &lantern_pdf_sign::DigitalId, opts: SignOptions) -> Result<PreparedSave, EditError> {
        let (cos, saved, _, keys) = self.editor.ok_or_else(|| EditError::ReadOnly(self.read_only_reason.unwrap_or_default()))?;
        let bytes = sign_bytes(&cos, id, &opts)?;
        let reopened = reopen_save(&bytes, &keys)?;
        let preserves_objects = bytes.starts_with(saved.as_slice()) || bytes.starts_with(cos.bytes().as_slice());
        Ok(PreparedSave { stamp: self.stamp, path: self.path, bytes, reopened: Some(reopened), keys: Some(keys), preserves_objects })
    }

    pub fn prepare(self, full: bool) -> Result<PreparedSave, EditError> {
        if full && self.signed {
            return Err(EditError::Signed);
        }
        let Some((cos, saved, saved_password, keys)) = self.editor else {
            if full {
                return Err(EditError::ReadOnly(self.read_only_reason.unwrap_or_default()));
            }
            return Ok(PreparedSave {
                stamp: self.stamp,
                path: self.path,
                bytes: self.bytes,
                reopened: None,
                keys: None,
                preserves_objects: true,
            });
        };
        let bytes = if full {
            full_bytes(&cos, self.mod_date)?
        } else {
            incremental_bytes(&cos, &saved, saved_password.as_deref(), self.signed, self.mod_date)?
        };
        let reopened = reopen_save(&bytes, &keys)?;
        check_saved_pages(&bytes, self.password.as_deref(), self.pages)?;
        let preserves_objects = bytes.starts_with(saved.as_slice()) || bytes.starts_with(cos.bytes().as_slice());
        Ok(PreparedSave { stamp: self.stamp, path: self.path, bytes, reopened: Some(reopened), keys: Some(keys), preserves_objects })
    }
}

impl PreparedSave {
    pub fn bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// Owned inputs to a document timestamp operation, suitable for a background worker.
pub struct TimestampJob {
    cos: CosDocument,
    date: String,
    password: Option<String>,
    pages: usize,
    keys: Keys,
}

impl TimestampJob {
    pub fn run(self, tsa: &dyn lantern_pdf_sign::TimestampAuthority) -> Result<Arc<Vec<u8>>, EditError> {
        let cos = writable(&self.cos)?;
        let bytes = Arc::new(lantern_pdf_sign::timestamp_document(&cos, tsa, &self.date)?);
        reopen_save(&bytes, &self.keys)?;
        check_saved_pages(&bytes, self.password.as_deref(), self.pages)?;
        Ok(bytes)
    }
}

/// Owned inputs for producing a recovery copy, which must omit typed password fields.
pub struct RecoverySource {
    doc: DocId,
    name: String,
    path: Option<String>,
    bytes: Arc<Vec<u8>>,
    cos: Option<CosDocument>,
    encrypted: bool,
}

impl RecoverySource {
    pub fn prepare(self) -> Option<RecoverySnapshot> {
        let bytes = match self.cos.as_ref() {
            Some(cos) => match writable(cos).ok()? {
                std::borrow::Cow::Owned(clean) => Arc::new(write_incremental(&clean, &SaveOptions::default()).ok()?),
                std::borrow::Cow::Borrowed(_) => self.bytes,
            },
            None => self.bytes,
        };
        Some(RecoverySnapshot { doc: self.doc, name: self.name, path: self.path, bytes, encrypted: self.encrypted })
    }
}

impl Session {
    pub fn save_snapshot(&self, id: DocId) -> Result<SaveSnapshot, EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        Ok(SaveSnapshot {
            stamp: (id, doc.generation),
            path: doc.path.clone(),
            editor: doc.editor.as_ref().map(|e| (e.cos.clone(), e.saved.clone(), e.saved_keys.reopen.clone(), e.keys.clone())),
            bytes: doc.bytes.clone(),
            signed: doc.is_signed(),
            read_only_reason: doc.read_only_reason.clone(),
            password: doc.password.clone(),
            pages: doc.info.pages.len(),
            mod_date: self.now().map(lantern_pdf_cos::pdf_date),
        })
    }

    /// The bytes to write for Save: an incremental update of the file as opened/last saved,
    /// with `/ModDate` stamped. Call `mark_saved` after writing them successfully.
    ///
    /// A file whose cross-reference data had to be rebuilt is written in full even when nothing
    /// was edited: its bytes as opened are the damaged file, and this save is how the repair the
    /// user was told about reaches the disk (#1937). Not a signed one: a full rewrite would
    /// break its signatures, so with no edits it keeps its bytes, damage and all.
    pub fn save_bytes(&self, id: DocId) -> Result<Arc<Vec<u8>>, EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        let Some(editor) = doc.editor.as_ref() else { return Ok(doc.bytes.clone()) };
        incremental_bytes(&editor.cos, &editor.saved, editor.saved_keys.reopen.as_deref(), doc.is_signed(), self.now().map(lantern_pdf_cos::pdf_date))
    }

    /// A compact, garbage-collected rewrite (Save As ▸ "Optimized" / Reduce File Size groundwork).
    pub fn save_full_bytes(&self, id: DocId) -> Result<Arc<Vec<u8>>, EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        if doc.is_signed() {
            return Err(EditError::Signed);
        }
        let editor = doc.editor.as_ref().ok_or_else(|| EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_default()))?;
        full_bytes(&editor.cos, self.now().map(lantern_pdf_cos::pdf_date))
    }

    /// Check that `bytes`, from [`Self::save_bytes`] or [`Self::save_full_bytes`], reopen as this
    /// document before they are written (#1698): [`Self::mark_saved`] only finds out after the
    /// file has been replaced. Same error as `mark_saved`.
    pub fn check_save(&self, id: DocId, bytes: &Arc<Vec<u8>>) -> Result<(), EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        let Some(editor) = doc.editor.as_ref() else { return Ok(()) };
        reopen_save(bytes, &editor.keys)?;
        check_saved_pages(bytes, doc.password.as_deref(), doc.info.pages.len())
    }

    /// Record a successful save of `bytes` (to `path`, if any): rebase editing on the saved file
    /// so the next save appends only newer edits. Undo history is kept.
    pub fn mark_saved(&mut self, id: DocId, bytes: Arc<Vec<u8>>, path: Option<String>) -> Result<(), EditError> {
        let doc = self.doc_mut(id)?;
        let stamp = (id, doc.generation);
        let original_path = doc.path.clone();
        let prepared = match &doc.editor {
            Some(editor) => {
                let preserves_objects = bytes.starts_with(editor.saved.as_slice()) || bytes.starts_with(editor.cos.bytes().as_slice());
                let reopened = reopen_save(&bytes, &editor.keys)?;
                PreparedSave { stamp, path: original_path, bytes, reopened: Some(reopened), keys: Some(editor.keys.clone()), preserves_objects }
            }
            None => PreparedSave { stamp, path: original_path, bytes, reopened: None, keys: None, preserves_objects: true },
        };
        Self::adopt_save(doc, prepared, path)
    }

    /// Whether the document's revision and permissions still match the validated save.
    pub fn prepared_save_is_current(&self, id: DocId, prepared: &PreparedSave) -> bool {
        self.get(id).is_some_and(|doc| {
            prepared.stamp == (id, doc.generation)
                && prepared.path == doc.path
                && doc.editor.as_ref().map(|e| &e.keys) == prepared.keys.as_ref()
        })
    }

    pub fn mark_prepared_saved(&mut self, id: DocId, prepared: PreparedSave, path: Option<String>) -> Result<(), EditError> {
        if !self.prepared_save_is_current(id, &prepared) {
            return Err(EditError::Invalid("the document changed while it was being saved".into()));
        }
        Self::adopt_save(self.doc_mut(id)?, prepared, path)
    }

    /// Record the snapshot written by a background save that finished after another edit.
    /// The live graph and its undo history stay in place while Revert takes the new saved base.
    pub fn rebase_saved_snapshot(&mut self, prepared: PreparedSave, path: String) {
        let Ok(doc) = self.doc_mut(prepared.stamp.0) else { return };
        if let (Some(editor), Some(keys)) = (doc.editor.as_mut(), prepared.keys) {
            editor.saved = prepared.bytes;
            editor.saved_keys = keys;
            editor.unsaved_file = false;
            editor.as_opened = None;
        }
        Self::adopt_save_path(doc, path);
        Self::sync_dirty(doc);
        doc.generation += 1;
    }

    fn adopt_save_path(doc: &mut Document, path: String) {
        doc.name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.clone());
        doc.path = Some(path);
    }

    fn adopt_save(doc: &mut Document, prepared: PreparedSave, path: Option<String>) -> Result<(), EditError> {
        let PreparedSave { bytes, reopened, keys, preserves_objects, .. } = prepared;
        let mut renumbered = false;
        if let (Some(editor), Some(reopened), Some(keys)) = (doc.editor.as_mut(), reopened, keys) {
            // The saved file carries no Password-field values (#3943, #3944); the open document keeps them.
            let typed = lantern_pdf_forms::password_values(&editor.cos);
            // An incremental save keeps the old byte prefix and its object identities. A
            // rewrite can reuse the same numbers for unrelated fields and icons.
            if !preserves_objects {
                renumbered = true;
                crate::js::replace_runtime(&mut doc.js_runtime);
            }
            editor.cos = reopened;
            lantern_pdf_forms::restore_password_values(&mut editor.cos, &typed).map_err(|e| EditError::Reopen(e.to_string()))?;
            if !typed.is_empty() && doc.info.xfa.is_some() {
                let mut datasets = None;
                let _ = xfa_sync_datasets(&mut editor.cos, doc.xfa_template.as_deref(), &mut datasets);
            }
            editor.saved = bytes;
            editor.saved_keys = keys;
            editor.unsaved_file = false;
            // The saved file holds what opening appended: from now on it is the file.
            editor.as_opened = None;
        }
        if let Some(p) = path {
            Self::adopt_save_path(doc, p);
        }
        doc.dirty = false;
        doc.generation += 1;
        let refreshed = if renumbered { Self::refresh_renumbered(doc) } else { Self::refresh(doc) };
        refreshed.inspect_err(|_| Self::show_released(doc))
    }

    /// Enter the permissions (owner) password of a document opened with its user password,
    /// lifting its restrictions for this session (Acrobat asks for it before changing security).
    /// Not an edit: nothing is marked unsaved and there is no undo step. Undo and redo states
    /// are unlocked as well, and saving keeps the rights. Unencrypted documents and documents
    /// opened by the owner need nothing.
    pub fn unlock(&mut self, id: DocId, password: &str) -> Result<(), EditError> {
        let doc = self.doc_mut(id)?;
        let editor = doc.editor.as_mut().ok_or_else(|| EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_default()))?;
        if editor.cos.permissions().is_none_or(|p| p.owner) {
            return Ok(());
        }
        editor.cos.unlock(password).map_err(|e| match e {
            lantern_pdf_cos::CosError::WrongPassword => EditError::WrongPassword,
            other => EditError::Protection(other.to_string()),
        })?;
        // Saving a state that keeps the security it was opened with reopens it with the same
        // passwords, so it reopens as owner.
        let reopen_as_owner = |cos: &lantern_pdf_cos::Document, keys: &mut Keys| {
            if !cos.encryption_changed() {
                keys.reopen = Some(password.to_owned());
            }
        };
        reopen_as_owner(&editor.cos, &mut editor.keys);
        // Other states with the same restricted access are unlocked too; states opened with
        // other passwords (protection changed and saved since) stay as they are.
        for (_, cos, keys, _) in editor.undo.iter_mut().chain(editor.redo.iter_mut()) {
            if cos.permissions().is_some_and(|p| !p.owner) && cos.unlock(password).is_ok() {
                reopen_as_owner(cos, keys);
            }
        }
        Ok(())
    }

    /// File ▸ Revert: back to the last saved version (or the file as opened). Undo history is
    /// cleared, as in Acrobat, and the document's opening scripts run again.
    pub fn revert(&mut self, id: DocId) -> Result<(), EditError> {
        self.invalidate_javascript(id);
        let doc = self.doc_mut(id)?;
        let editor = doc.editor.as_mut().ok_or_else(|| EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_default()))?;
        let base = editor.saved.clone();
        // The saved file opens with the passwords it was saved with. The current snapshot may
        // be an older revision (undo past that save), so its own base is not the saved file.
        let mut candidates = vec![editor.saved_keys.clone(), editor.keys.clone()];
        candidates.extend(editor.undo.iter().rev().map(|s| s.2.clone()));
        candidates.push(Keys::default());
        let (cos, keys) = candidates
            .into_iter()
            .find_map(|k| lantern_pdf_cos::Document::open_with_password(base.clone(), k.reopen.as_deref()).ok().map(|c| (c, k)))
            .ok_or_else(|| EditError::Reopen("the saved file can't be opened".into()))?;
        editor.cos = cos;
        editor.keys = keys;
        editor.undo.clear();
        editor.redo.clear();
        Self::adopt_keys(doc);
        Self::sync_dirty(doc);
        // The changes whose exits ran are gone with the rest: skip no exit.
        doc.xfa_exited.clear();
        doc.generation += 1;
        Self::refresh(doc).inspect_err(|_| Self::show_released(doc))?;
        // Reverting reopens the saved file, in a fresh realm: its opening scripts run again,
        // as they do on opening it (#269).
        self.run_open_scripts(id);
        Ok(())
    }

    /// The document's file changed on disk (a LaTeX or Typst build rewrote it, #431): open
    /// `bytes`, the file as it is now, in its place. Everything opening does runs again (XFA
    /// layout and scripts, signatures, repairs), but the document keeps its id, name and path,
    /// so its tab and view stay with it. Undo history goes, as with Revert. The password it was
    /// opened with is tried; on any failure the document is left as it was.
    pub fn reload(&mut self, id: DocId, bytes: Arc<Vec<u8>>) -> Result<(), OpenError> {
        let password = self.reload_password(id)?;
        let doc = self.get(id).ok_or_else(|| OpenError::Invalid("the document is not open".into()))?;
        let prepared = self.prepare_open(doc.name.clone(), doc.path.clone(), bytes, password.as_deref())?;
        self.commit_reload(id, prepared)
    }

    /// The password that opens the replacement, if the existing document can be replaced.
    pub fn reload_password(&self, id: DocId) -> Result<Option<String>, OpenError> {
        let doc = self.get(id).ok_or_else(|| OpenError::Invalid("the document is not open".into()))?;
        // Opening the replacement can initialize a new worker. Wait for the old
        // invocation to finish before allowing repeated reloads of this document.
        #[cfg(not(target_arch = "wasm32"))]
        if doc.js_runtime.lock().map_err(|_| OpenError::Invalid("script runtime unavailable".into()))?.is_executing() {
            return Err(OpenError::Invalid("a script is still running in this document; retry the reload once it finishes".into()));
        }
        Ok(doc.editor.as_ref().and_then(|e| e.keys.reopen.clone()).or_else(|| doc.password.clone()))
    }

    /// Install a replacement prepared with this session's open context.
    pub fn commit_reload(&mut self, id: DocId, prepared: crate::PreparedDocument) -> Result<(), OpenError> {
        self.reload_password(id)?;
        let old = self.docs.iter().position(|d| d.id == id).ok_or_else(|| OpenError::Invalid("the document is not open".into()))?;
        let generation = self.docs[old].generation;
        let new_id = self.commit_open(prepared);
        let at = self.docs.iter().position(|d| d.id == new_id).ok_or_else(|| OpenError::Invalid("the new version was not kept".into()))?;
        let mut doc = self.docs.remove(at);
        doc.id = id;
        // How the document is shown is the reader's, not the file's: reading colours and hidden
        // comments stay as they were (#3443). `open` built the renderer with the defaults.
        if let Some(old) = self.docs.get(old)
            && (doc.config.reading_colors != old.config.reading_colors || doc.config.hide_comments != old.config.hide_comments)
        {
            doc.config.reading_colors = old.config.reading_colors;
            doc.config.hide_comments = old.config.hide_comments;
            doc.renderer = RenderPool::new(doc.display.clone(), render_threads(), display_config(&doc.config));
        }
        // Caches keyed by the edit generation (edit lines, images, measurements) must see a new one.
        doc.generation = generation + 1;
        // The prepared open appended the replacement, so the old one is still at `old`.
        *self.docs.get_mut(old).ok_or_else(|| OpenError::Invalid("the document is not open".into()))? = doc;
        Ok(())
    }

    /// Every open document with its edit generation and whether it has unsaved changes: what the
    /// autosave timer decides from. The timer, not the session, tracks what was already written.
    pub fn autosave_docs(&self) -> impl Iterator<Item = (DocId, u64, bool)> + '_ {
        self.docs.iter().map(|d| (d.id, d.generation, d.dirty))
    }

    /// The recovery snapshot of document `id`: its current working file, encrypted documents
    /// staying encrypted. `None` for a clean or unknown document. Nothing is marked as written.
    pub fn recovery_snapshot(&self, id: DocId) -> Option<RecoverySnapshot> {
        self.recovery_source(id)?.prepare()
    }

    /// Capture the current dirty revision without scanning its fields or writing its PDF.
    pub fn recovery_source(&self, id: DocId) -> Option<RecoverySource> {
        let d = self.get(id).filter(|d| d.dirty)?;
        Some(RecoverySource {
            doc: d.id,
            name: d.name.clone(),
            path: d.path.clone(),
            bytes: d.bytes.clone(),
            cos: d.editor.as_ref().map(|e| e.cos.clone()),
            encrypted: d.info.encrypted || d.editor.as_ref().is_some_and(|e| e.cos.security().is_some()),
        })
    }

    /// Mark a document opened from a recovery file: it has unsaved changes and belongs at
    /// `path` (where Save writes), as when the session ended.
    pub fn mark_recovered(&mut self, id: DocId, path: Option<String>) {
        if let Some(d) = self.docs.iter_mut().find(|d| d.id == id) {
            d.path = path;
            d.dirty = true;
            if let Some(e) = d.editor.as_mut() {
                e.unsaved_file = true;
            }
            d.generation += 1;
        }
    }

    /// The certificates trusted for signing.
    pub fn trusted_certificates(&self) -> &[lantern_pdf_sign::Certificate] {
        &self.trust.certs
    }

    /// Replace the trusted certificates, revalidate every open document's signatures,
    /// and rebuild its display copy and renderer to match (working file untouched,
    /// generation/dirty unchanged: trust alone is not an edit).
    pub fn set_trusted_certificates(&mut self, certs: Vec<lantern_pdf_sign::Certificate>) {
        self.trust = Arc::new(TrustStore { certs });
        for doc in &mut self.docs {
            Self::revalidate(doc, self.trust.clone());
        }
    }

    /// Validate `doc`'s signatures against `trust`, and rebuild its display copy and renderer
    /// with them: the verdicts choose what the copy draws. An unsigned document has nothing to
    /// validate and keeps both. Viewer caches are invalidated by the UI trust path.
    pub(crate) fn revalidate(doc: &mut Document, trust: Arc<TrustStore>) {
        doc.trust = trust;
        if doc.signatures.is_empty() {
            return;
        }
        let Some(editor) = doc.editor.as_mut() else { return };
        let mut signatures = editor_signatures(editor, &doc.bytes, &doc.trust, &doc.sig_cache);
        doc.display = display_bytes(Some(editor), &doc.bytes, &mut signatures, &doc.captions);
        doc.signatures = Arc::new(signatures);
        doc.renderer = RenderPool::new(doc.display.clone(), render_threads(), display_config(&doc.config));
    }

    /// The words the caption of a named-layer signature appearance is drawn with
    /// ([`lantern_pdf_sign::show_status_layers`]), in the interface language. When they change, every
    /// open document's display copy and renderer are rebuilt; like trust, this is not an edit.
    /// Returns whether they changed.
    pub fn set_signature_captions(&mut self, captions: StatusCaptions) -> bool {
        if *self.captions == captions {
            return false;
        }
        self.captions = Arc::new(captions);
        for doc in &mut self.docs {
            Self::draw_captions(doc, self.captions.clone());
        }
        true
    }

    /// Draw `doc`'s signature status layers with `captions`: the display copy and renderer are
    /// rebuilt when it draws a signature's state (working file, generation and dirty unchanged).
    /// Whether a state is drawn does not depend on the words: a caption that can't be drawn in
    /// them is drawn in English.
    pub(crate) fn draw_captions(doc: &mut Document, captions: Arc<StatusCaptions>) {
        doc.captions = captions;
        if !doc.signatures.iter().any(|s| s.verdict_shown) {
            return;
        }
        let Some(editor) = doc.editor.as_mut() else { return };
        let signatures = Arc::make_mut(&mut doc.signatures);
        doc.display = display_bytes(Some(editor), &doc.bytes, signatures, &doc.captions);
        doc.renderer = RenderPool::new(doc.display.clone(), render_threads(), display_config(&doc.config));
    }

    /// The signing time as a PDF date in local time with its offset (`D:…+02'00'`).
    pub fn signing_date(&self) -> String {
        let offset = self.local_offset();
        let local = lantern_pdf_cos::pdf_date(self.now().unwrap_or(0) + offset);
        let stamp = local.trim_end_matches('Z');
        if offset == 0 {
            return format!("{stamp}Z");
        }
        let (sign, m) = if offset < 0 { ('-', -offset / 60) } else { ('+', offset / 60) };
        format!("{stamp}{sign}{:02}'{:02}'", m / 60, m % 60)
    }

    /// Sign the document's current state with `id` (Use a certificate ▸ Digitally sign). Returns
    /// the signed file; the caller saves it and then calls [`Session::mark_signed`]. An empty
    /// `opts.date` takes the session clock.
    pub fn sign(&self, doc: DocId, id: &lantern_pdf_sign::DigitalId, mut opts: SignOptions) -> Result<Arc<Vec<u8>>, EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        // Encrypted documents are signed under their permissions (the signer checks them).
        let editor = d.editor.as_ref().ok_or_else(|| EditError::ReadOnly(d.read_only_reason.clone().unwrap_or_default()))?;
        if opts.date.is_empty() {
            opts.date = self.signing_date();
        }
        sign_bytes(&editor.cos, id, &opts)
    }

    /// [`Session::sign`], embedding an RFC 3161 signature timestamp (PAdES B-T) produced by
    /// `tsa`. The transport lives with the caller; the engine never opens a socket.
    pub fn sign_with_timestamp(
        &self,
        doc: DocId,
        id: &lantern_pdf_sign::DigitalId,
        mut opts: SignOptions,
        tsa: &dyn lantern_pdf_sign::TimestampAuthority,
    ) -> Result<Arc<Vec<u8>>, EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        let editor = d.editor.as_ref().ok_or_else(|| EditError::ReadOnly(d.read_only_reason.clone().unwrap_or_default()))?;
        if opts.date.is_empty() {
            opts.date = self.signing_date();
        }
        let cos = drawn_for_first_signature(writable(&editor.cos)?);
        let signed = Arc::new(lantern_pdf_sign::sign_with_timestamp(&cos, id, &opts, tsa)?);
        // Checked like a save before anyone writes it (#2166).
        self.check_save(doc, &signed)?;
        Ok(signed)
    }

    /// Append a standalone document timestamp (RFC 3161, `/ETSI.RFC3161`) covering the file's
    /// current state. An empty `date` takes the session clock; the transport is the caller's.
    pub fn timestamp_document(&self, doc: DocId, tsa: &dyn lantern_pdf_sign::TimestampAuthority, date: String) -> Result<Arc<Vec<u8>>, EditError> {
        self.timestamp_job(doc, date)?.run(tsa)
    }

    /// Capture the current document for a deferred document timestamp.
    pub fn timestamp_job(&self, doc: DocId, date: String) -> Result<TimestampJob, EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        let editor = d.editor.as_ref().ok_or_else(|| EditError::ReadOnly(d.read_only_reason.clone().unwrap_or_default()))?;
        let date = if date.is_empty() { self.signing_date() } else { date };
        Ok(TimestampJob { cos: editor.cos.clone(), date, password: d.password.clone(), pages: d.info.pages.len(), keys: editor.keys.clone() })
    }

    /// Embed revocation evidence into the catalog's `/DSS` with `/VRI` entries per signature
    /// (PAdES B-LT): an incremental update that never rewrites signed bytes.
    pub fn embed_ltv(&self, doc: DocId, evidence: &lantern_pdf_sign::dss::Evidence) -> Result<Arc<Vec<u8>>, EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        let editor = d.editor.as_ref().ok_or_else(|| EditError::ReadOnly(d.read_only_reason.clone().unwrap_or_default()))?;
        let cos = writable(&editor.cos)?;
        let embedded = Arc::new(lantern_pdf_sign::dss::embed(&cos, evidence)?);
        self.check_save(doc, &embedded)?;
        Ok(embedded)
    }

    /// Record that the signed file `bytes` was saved (to `path`): like [`Session::mark_saved`],
    /// and the edit history before signing is dropped (signing can't be undone).
    pub fn mark_signed(&mut self, id: DocId, bytes: Arc<Vec<u8>>, path: Option<String>) -> Result<(), EditError> {
        self.mark_saved(id, bytes, path)?;
        self.clear_signature_history(id)
    }

    /// Adopt a signed file prepared by a worker once its write has completed.
    pub fn mark_prepared_signed(&mut self, id: DocId, prepared: PreparedSave, path: String) -> Result<(), EditError> {
        self.mark_prepared_saved(id, prepared, Some(path))?;
        self.clear_signature_history(id)
    }

    fn clear_signature_history(&mut self, id: DocId) -> Result<(), EditError> {
        let doc = self.doc_mut(id)?;
        if let Some(e) = doc.editor.as_mut() {
            e.undo.clear();
            e.redo.clear();
        }
        Ok(())
    }
}

fn sign_bytes(cos: &CosDocument, id: &lantern_pdf_sign::DigitalId, opts: &SignOptions) -> Result<Arc<Vec<u8>>, EditError> {
    // A typed Password-field value is not signed into the file (#3926), as it isn't saved.
    let cos = drawn_for_first_signature(writable(cos)?);
    Ok(Arc::new(lantern_pdf_sign::sign(&cos, id, opts)?))
}

fn incremental_bytes(
    source: &CosDocument,
    saved: &Arc<Vec<u8>>,
    saved_password: Option<&str>,
    signed: bool,
    mod_date: Option<String>,
) -> Result<Arc<Vec<u8>>, EditError> {
    let on_saved = Arc::ptr_eq(source.bytes(), saved);
    if !source.is_modified() && on_saved && (!source.reconstructed() || signed) {
        return Ok(saved.clone());
    }
    // A restored snapshot can be based on an earlier revision. Append it to the last saved
    // file. A full rewrite (redaction, new encryption, reconstruction) writes its own graph.
    let opts = SaveOptions { mod_date, drop_unlinked: true, ..SaveOptions::default() };
    let rewrite = source.full_save_required() || source.encryption_changed() || source.revisions().is_empty();
    let cos = writable(source)?;
    guard(|| {
        if on_saved || rewrite {
            write_incremental(&cos, &opts)
        } else {
            let mut base = CosDocument::open_with_password(saved.clone(), saved_password)?;
            base.overlay_changes_from(&cos)?;
            write_incremental(&base, &opts)
        }
    })
    .map_err(EditError::Write)?
    .map(Arc::new)
    .map_err(|e| EditError::Write(e.to_string()))
}

fn full_bytes(source: &CosDocument, mod_date: Option<String>) -> Result<Arc<Vec<u8>>, EditError> {
    let opts = SaveOptions { mod_date, ..SaveOptions::default() };
    let cos = writable(source)?;
    guard(|| write_full(&cos, &opts)).map_err(EditError::Write)?.map(Arc::new).map_err(|e| EditError::Write(e.to_string()))
}

fn reopen_save(bytes: &Arc<Vec<u8>>, keys: &Keys) -> Result<CosDocument, EditError> {
    CosDocument::open_with_password(bytes.clone(), keys.reopen.as_deref()).map_err(|e| EditError::Reopen(e.to_string()))
}

fn check_saved_pages(bytes: &Arc<Vec<u8>>, password: Option<&str>, pages: usize) -> Result<(), EditError> {
    lantern_pdf_render::check_pages(bytes.clone(), password, pages).map_err(|e| EditError::Reopen(e.to_string()))
}

/// `cos` with its form fields drawn, when the signature about to be made is the document's first
/// and the form sets `/NeedAppearances` (#5939). That signature removes the flag, after which
/// viewers show each field's stored appearance; a filled field whose stored appearance draws no
/// text (an empty placeholder such as `/Tx BMC EMC`, or a stale look) would go blank. So every
/// text and choice field is drawn from its value first, as the document is displayed
/// ([`lantern_pdf_forms::with_field_appearances`]), and the signature covers that look.
///
/// One exception: where Lantern PDF's drawing would show a character as `?` (the field's font can't
/// hold it) and the field's own appearance draws text, the field keeps its own appearance, which
/// the program that filled it drew with a font that has the character. A field whose own
/// appearance draws no text gets Lantern PDF's drawing, `?` and all. Later signatures change
/// nothing here: redrawing would count as a change to the earlier signatures.
fn drawn_for_first_signature(cos: std::borrow::Cow<'_, lantern_pdf_cos::Document>) -> std::borrow::Cow<'_, lantern_pdf_cos::Document> {
    use lantern_pdf_forms::FieldKind;
    if !lantern_pdf_forms::need_appearances(&cos) || lantern_pdf_sign::has_signatures(&cos) {
        return cos;
    }
    let Some(mut drawn) = lantern_pdf_forms::with_field_appearances(&cos) else { return cos };
    for f in lantern_pdf_forms::fields(&cos) {
        if !matches!(f.kind, FieldKind::Text | FieldKind::Combo | FieldKind::List) {
            continue;
        }
        for w in &f.widgets {
            let own = cos.get(w.obj).as_dict().filter(|d| draws_text(&cos, d)).and_then(|d| d.get(b"AP").cloned());
            // `.1`: the first character the drawing showed as `?`.
            if let Some(ap) = own
                && lantern_pdf_forms::appearance::field_appearance_drawn(&cos, &f, w, &f.value, true).1.is_some()
            {
                drawn.update_dict(w.obj, |d| d.set(b"AP".to_vec(), ap)).ok();
            }
        }
    }
    std::borrow::Cow::Owned(drawn)
}

/// Whether the widget's normal appearance stream (`/AP /N`) shows text, itself or through the
/// form XObjects it paints (a background-only one doesn't count).
fn draws_text(cos: &lantern_pdf_cos::Document, widget: &lantern_pdf_cos::Dict) -> bool {
    let ap = widget.get(b"AP").map(|ap| cos.resolve(ap));
    let normal = ap.as_deref().and_then(|ap| ap.as_dict()).and_then(|ap| ap.get(b"N")).map(|n| cos.resolve(n));
    let Some(lantern_pdf_cos::Object::Stream(s)) = normal.as_deref() else { return false };
    stream_draws_text(cos, s, &mut 16)
}

/// Whether the form stream `s` shows text, following `Do` into its form XObjects. `budget` caps
/// the streams opened along the way; running out (deep nesting, a cycle, many XObjects) counts
/// as text, so the field keeps its own appearance as it would without the look inside.
fn stream_draws_text(cos: &lantern_pdf_cos::Document, s: &lantern_pdf_cos::Stream, budget: &mut u8) -> bool {
    let Ok(data) = s.decoded() else { return false };
    let resources = s.dict.get(b"Resources").map(|r| cos.resolve(r));
    let xobjects = resources.as_deref().and_then(|r| r.as_dict()).and_then(|r| r.get(b"XObject")).map(|x| cos.resolve(x));
    for op in lantern_pdf_content::ops(&data) {
        match op.op.as_slice() {
            b"Tj" | b"TJ" | b"'" | b"\"" => return true,
            b"Do" => {
                let name = op.operands.first().and_then(|n| n.as_name());
                let x = name.and_then(|n| xobjects.as_deref().and_then(|x| x.as_dict()).and_then(|x| x.get(n))).map(|x| cos.resolve(x));
                let Some(lantern_pdf_cos::Object::Stream(f)) = x.as_deref() else { continue };
                if f.dict.name(b"Subtype") != Some(b"Form") {
                    continue;
                }
                if *budget == 0 {
                    return true;
                }
                *budget -= 1;
                if stream_draws_text(cos, f, budget) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}
