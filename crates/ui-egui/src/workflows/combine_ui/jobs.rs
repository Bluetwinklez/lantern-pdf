// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use lantern::host::queue::{JobQueue, Priority, QueueOptions};
use lantern_pdf_engine::{CombineSource, PreparedDocument, Session};

use super::files::CombineFile;
use super::parts::title_of;
use crate::i18n;
use crate::LanternPdfApp;

type Conflicts = Vec<Vec<(String, String)>>;
// Authorization changes stamp auth, including the initial assessment of the bytes.
// Undo restores that stamp along with the bytes and password. Order matters for renames.
type ConflictKey = Vec<(u64, u64, u64)>;
type ScanResult = Result<Conflicts, String>;
type MergeKey = (ConflictKey, Vec<String>);
type MergeResult = Result<(usize, PreparedDocument), String>;

#[derive(Default)]
pub(crate) struct CombineJobs {
    scan: Option<JobQueue<ConflictKey, ScanResult>>,
    scanning: bool,
    scanned: Option<ConflictKey>,
    merge: Option<JobQueue<MergeKey, MergeResult>>,
}

fn conflict_key(files: &[CombineFile]) -> ConflictKey {
    files.iter().map(|f| (f.id, f.group, f.auth)).collect()
}

/// Keep the first entry of each group, in the order in which the PDF will see it.
pub(super) fn first_occurrences<K: Eq + Hash>(keys: impl Iterator<Item = K>) -> impl Iterator<Item = usize> {
    let mut seen = HashSet::new();
    keys.enumerate().filter_map(move |(index, key)| seen.insert(key).then_some(index))
}

fn scan(files: &[CombineFile]) -> Conflicts {
    let unique: Vec<_> = first_occurrences(files.iter().map(|f| f.group)).map(|i| &files[i]).collect();
    let sources: Vec<CombineSource> = unique.iter().map(|f| (f.name.clone(), f.bytes.clone(), None)).collect();
    let passwords: Vec<_> = unique.iter().map(|f| f.password()).collect();
    let by_group: HashMap<_, _> = unique.iter().map(|f| f.group).zip(Session::new().combine_field_conflicts(&sources, &passwords)).collect();
    files.iter().map(|f| by_group.get(&f.group).cloned().unwrap_or_default()).collect()
}

impl LanternPdfApp {
    /// Called by the page before drawing warnings. A changed list invalidates old row indices.
    pub(super) fn request_combine_scan(&mut self, ctx: &egui::Context) -> bool {
        let key = conflict_key(&self.combine_draft);
        if key.is_empty() || self.combine_jobs.scanned.as_ref() == Some(&key) {
            return false;
        }
        self.combine_jobs.scanned = None;
        self.combine_conflicts.per_file.clear();
        if !self.combine_jobs.scanning {
            let queue = self.combine_jobs.scan.get_or_insert_with(|| {
                JobQueue::new(
                    self.host.jobs_shared().clone(),
                    self.wake.clone(),
                    QueueOptions { name: "lantern-pdf-combine-scan", ..QueueOptions::default() },
                )
            });
            let files = self.combine_draft.clone();
            queue.submit(key, Priority::BACKGROUND, move |_| lantern_pdf_engine::guard(|| scan(&files)));
            self.combine_jobs.scanning = true;
            ctx.request_repaint();
        }
        true
    }

    pub(super) fn combine_merging(&self) -> bool {
        self.combine_jobs.merge.is_some()
    }

    /// Combine into a new, unsaved document. Unreadable files are left out after confirmation.
    pub fn combine_staged(&mut self, ctx: &egui::Context) {
        if self.combine_merging() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.combine_reads.waiting() || self.combine_office_waiting() > 0 {
            return;
        }
        let files = self.combine_draft.clone();
        if files.iter().all(CombineFile::unreadable) {
            return;
        }
        let key = (conflict_key(&files), files.iter().map(|f| f.range.clone()).collect());
        let output_session = self.session.output_session_factory();
        let open = self.session.open_context();
        let output_name = format!("{}.pdf", tl!("Combined"));
        let queue = JobQueue::new(
            self.host.jobs_shared().clone(),
            self.wake.clone(),
            QueueOptions { name: "lantern-pdf-combine-merge", ..QueueOptions::default() },
        );
        queue.submit(key, Priority::VISIBLE, move |_| {
            lantern_pdf_engine::guard(|| {
                let files: Vec<_> = files.iter().filter(|f| !f.unreadable()).collect();
                let groups: Vec<_> = files.iter().map(|f| f.group).collect();
                let count = first_occurrences(groups.iter().copied()).count();
                let sources: Vec<CombineSource> = files
                    .iter()
                    .map(|f| (title_of(&f.name).to_string(), f.bytes.clone(), Some(f.range.clone()).filter(|r| !r.trim().is_empty())))
                    .collect();
                let passwords: Vec<_> = files.iter().map(|f| f.password()).collect();
                let bytes = output_session().combine_grouped(&sources, &groups, &passwords).map_err(|e| e.to_string())?;
                open.prepare_open(output_name, None, bytes, None).map(|prepared| (count, prepared)).map_err(|e| e.to_string())
            })?
        });
        self.combine_jobs.merge = Some(queue);
        ctx.request_repaint();
    }

    pub(crate) fn poll_combine_jobs(&mut self, ctx: &egui::Context) {
        if let Some(queue) = &self.combine_jobs.scan {
            #[cfg(target_arch = "wasm32")]
            queue.run_inline(1);
            if let Some(done) = queue.try_recv() {
                self.combine_jobs.scanning = false;
                if done.key == conflict_key(&self.combine_draft) {
                    self.combine_jobs.scanned = Some(done.key);
                    self.combine_conflicts.per_file = match done.result {
                        Ok(conflicts) => conflicts,
                        Err(e) => {
                            self.notify_fmt("Couldn't check form fields: {e}", &[("e", &e)]);
                            Vec::new()
                        }
                    };
                }
            }
        }
        let Some(queue) = &self.combine_jobs.merge else { return };
        #[cfg(target_arch = "wasm32")]
        queue.run_inline(1);
        let Some(done) = queue.try_recv() else { return };
        self.combine_jobs.merge = None;
        let (key, ranges) = done.key;
        if key != conflict_key(&self.combine_draft) || !self.combine_draft.iter().map(|f| &f.range).eq(&ranges) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.combine_reads.waiting() || self.combine_office_waiting() > 0 {
            return;
        }
        match done.result {
            Ok((count, prepared)) => {
                self.close_combine_tab(ctx);
                let id = self.session.commit_new(prepared);
                match self.show_new_document(id) {
                    Ok(()) => self.notify(i18n::trn(i18n::current(), count as u64, "Combined {n} file", "Combined {n} files")),
                    Err(e) => self.notify_fmt("Couldn't open the result: {e}", &[("e", &e)]),
                }
            }
            Err(e) => self.notify_fmt("Couldn't combine files: {e}", &[("e", &e)]),
        }
    }
}
