// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Native Combine imports. Paths are opened one at a time on the host job queue.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use lantern::host::queue::{Cancel, JobQueue, Priority, QueueOptions, QueueOrder};
use lantern::ui::contract::OsFile;
use lantern_pdf_engine::Session;

use super::MAX_FOLDER_FILES;
use super::files::{CombineFile, Incoming};
use super::office::is_office;
use super::parts::{combinable_in, takes};
use super::session::prepare_combine_file;
use crate::files::{dropped_name, name_of};
use crate::{LanternPdfApp, i18n};

#[derive(Default)]
struct ReadBatch {
    files: Vec<CombineFile>,
    office: Vec<Incoming>,
    notices: Vec<String>,
}

impl ReadBatch {
    fn prepare(&mut self, session: &Session, incoming: Incoming) {
        if is_office(&incoming) {
            self.office.push(incoming);
        } else {
            match prepare_combine_file(session, (incoming, None, None)) {
                Ok(file) => self.files.push(file),
                Err(name) => self.notices.push(i18n::fmt(tl!("Couldn't add {name}: {e}"), &[("name", &name), ("e", "the password is wrong")])),
            }
        }
    }
}

type ReadResult = Result<Vec<ReadBatch>, String>;

#[derive(Default)]
pub(crate) struct CombineReads {
    queue: Option<JobQueue<u64, ReadResult>>,
    next: u64,
    pending: usize,
}

impl CombineReads {
    pub(crate) fn waiting(&self) -> bool {
        self.pending != 0
    }
}

fn unread(name: &str, why: &str) -> String {
    i18n::fmt(tl!("Couldn't read {name}: {e}"), &[("name", name), ("e", why)])
}

#[cfg(test)]
thread_local! {
    pub(super) static FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn read_path(path: &Path, name: String) -> Result<Incoming, String> {
    #[cfg(test)]
    FILE_READS.with(|reads| reads.set(reads.get() + 1));
    let bytes = std::fs::read(path).map_err(|e| unread(&name, &e.to_string()))?;
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    Ok(Incoming { modified, ..Incoming::new(name, bytes) })
}

fn read_paths(session: &Session, cancel: &Cancel, paths: Vec<PathBuf>) -> ReadBatch {
    let mut batch = ReadBatch::default();
    for path in paths {
        if cancel.is_cancelled() {
            break;
        }
        match read_path(&path, name_of(&path)) {
            Ok(incoming) => batch.prepare(session, incoming),
            Err(message) => return ReadBatch { notices: vec![message], ..ReadBatch::default() },
        }
    }
    batch
}

fn read_folder(session: &Session, cancel: &Cancel, dir: &Path, recursive: bool) -> ReadBatch {
    let (paths, more) = combinable_in(dir, recursive, || cancel.is_cancelled());
    let folder = dir.file_name().unwrap_or(dir.as_os_str()).to_string_lossy();
    if paths.is_empty() {
        let message = i18n::fmt(tl!("No PDFs, images or text files found in {folder}"), &[("folder", &folder)]);
        return ReadBatch { notices: vec![message], ..ReadBatch::default() };
    }
    let mut batch = read_paths(session, cancel, paths);
    if more && (!batch.files.is_empty() || !batch.office.is_empty()) {
        batch.notices.push(i18n::fmt(
            &i18n::trn(
                i18n::current(),
                MAX_FOLDER_FILES as u64,
                "Added the first {n} file in {folder}",
                "Added the first {n} files in {folder}",
            ),
            &[("folder", &folder)],
        ));
    }
    batch
}

fn read_drop(session: &Session, cancel: &Cancel, files: Vec<OsFile>) -> Vec<ReadBatch> {
    let mut batches = Vec::new();
    let mut batch = ReadBatch::default();
    let mut refused = Vec::new();
    for file in files {
        if cancel.is_cancelled() {
            break;
        }
        let name = dropped_name(&file);
        let incoming = if let Some(path) = file.path.as_deref().filter(|p| p.is_absolute()) {
            if path.is_dir() {
                finish_drop_batch(&mut batch, &mut refused);
                batches.push(std::mem::take(&mut batch));
                batches.push(read_folder(session, cancel, path, true));
                continue;
            }
            match read_path(path, name) {
                Ok(incoming) => incoming,
                Err(message) => {
                    batch.notices.push(message);
                    continue;
                }
            }
        } else if let Some(bytes) = &file.bytes {
            Incoming::new(name, bytes.to_vec())
        } else {
            batch.notices.push(unread(&name, tl!("the file has no content")));
            continue;
        };
        if takes(&incoming.name, &incoming.bytes) {
            batch.prepare(session, incoming);
        } else {
            refused.push(incoming.name);
        }
    }
    finish_drop_batch(&mut batch, &mut refused);
    batches.push(batch);
    batches
}

fn finish_drop_batch(batch: &mut ReadBatch, refused: &mut Vec<String>) {
    if !refused.is_empty() {
        let message = tl!("Not added: {names}. Combine takes PDFs, images, text files and Office documents.");
        batch.notices.push(i18n::fmt(message, &[("names", &refused.join(", "))]));
        refused.clear();
    }
}

impl LanternPdfApp {
    pub(crate) fn add_picked_to_combine(&mut self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            self.queue_combine_read(move |session, cancel| vec![read_paths(session, cancel, paths)]);
        }
    }

    pub(super) fn add_folder_to_combine(&mut self, dir: PathBuf, recursive: bool) {
        self.queue_combine_read(move |session, cancel| vec![read_folder(session, cancel, &dir, recursive)]);
    }

    pub(crate) fn drop_into_combine(&mut self, files: Vec<OsFile>) {
        if !files.is_empty() {
            self.queue_combine_read(move |session, cancel| read_drop(session, cancel, files));
        }
    }

    pub(super) fn queue_combine_open_documents(&mut self, incoming: Vec<(Incoming, Option<String>)>) {
        if incoming.is_empty() {
            return;
        }
        self.queue_combine_read(move |session, cancel| {
            let mut batch = ReadBatch::default();
            for (mut file, path) in incoming {
                if cancel.is_cancelled() {
                    break;
                }
                file.modified = path.and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
                batch.prepare(session, file);
            }
            vec![batch]
        });
    }

    fn queue_combine_read(&mut self, read: impl FnOnce(&Session, &Cancel) -> Vec<ReadBatch> + Send + 'static) {
        self.open_combine_tab();
        let host = self.host.clone();
        let output_session = self.session.output_session_factory();
        let lang = i18n::current();
        let imports = &mut self.combine_reads;
        let queue = imports.queue.get_or_insert_with(|| {
            JobQueue::new(
                host.jobs_shared().clone(),
                self.wake.clone(),
                QueueOptions { lanes: 1, name: "lantern-pdf-combine-read", order: QueueOrder::OldestFirst },
            )
        });
        queue.submit(imports.next, Priority::VISIBLE, move |cancel| {
            let previous = i18n::current();
            i18n::set_current(lang);
            let result = lantern_pdf_engine::guard(|| read(&output_session(), cancel));
            i18n::set_current(previous);
            result
        });
        imports.next = imports.next.wrapping_add(1);
        imports.pending += 1;
    }

    pub(crate) fn poll_combine_reads(&mut self) {
        while let Some(done) = self.combine_reads.queue.as_ref().and_then(|q| q.try_recv()) {
            self.combine_reads.pending -= 1;
            match done.result {
                Ok(batches) => {
                    for ReadBatch { mut files, office, notices } in batches {
                        for notice in notices {
                            self.notify(notice);
                        }
                        let _ = self.combine_convert_office(office);
                        // The same document may have been queued again while the first add was pending.
                        if files.iter().any(|f| f.open_doc.is_some()) {
                            let mut known: HashSet<_> = self.combine_draft.iter().filter_map(|f| f.open_doc).collect();
                            files.retain(|f| f.open_doc.is_none_or(|id| known.insert(id)));
                        }
                        self.append_combine_files(files);
                    }
                }
                Err(e) => self.notify_fmt("Couldn't add files: {e}", &[("e", &e)]),
            }
        }
    }
}
