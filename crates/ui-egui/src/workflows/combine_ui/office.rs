// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Office documents added to Combine files (desktop only): each is converted to PDF on the
//! host's job queue, one at a time and oldest first, then joins the end of the list like any
//! other file. A conversion runs an external converter for seconds, so the frame thread never
//! waits for it; the page shows how many are still converting, with a Cancel button, and
//! closing the tab cancels them too.

use std::cell::Cell;
use std::sync::Arc;
use std::time::SystemTime;

use lantern::host::queue::{Cancel, JobQueue, Priority, QueueOptions, QueueOrder};
use lantern_pdf_engine::{DocId, SourceKind};

use super::files::Incoming;
use crate::LanternPdfApp;

/// Converts an Office document (its name and bytes) to PDF bytes, or says why it couldn't.
pub(crate) type Convert = fn(&str, &Arc<Vec<u8>>, &dyn Fn() -> bool, &dyn Fn()) -> Result<Arc<Vec<u8>>, String>;

struct Converted {
    result: Result<Arc<Vec<u8>>, String>,
    unsandboxed: bool,
}

/// The converter the app uses: the engine's, which runs the installed office suite as a
/// separate process (without network access where the system has a sandbox for it) and checks
/// the PDF it makes opens.
fn installed_converter(name: &str, bytes: &Arc<Vec<u8>>, cancelled: &dyn Fn() -> bool, on_unsandboxed: &dyn Fn()) -> Result<Arc<Vec<u8>>, String> {
    lantern_pdf_engine::office_to_pdf_reporting(name, bytes, cancelled, on_unsandboxed).map_err(|e| {
        // The engine's message names the file, which the row already shows.
        let e = match e {
            lantern_pdf_engine::EditError::Source(m) => m,
            other => other.to_string(),
        };
        e.strip_prefix(&format!("{name}: ")).map(str::to_string).unwrap_or(e)
    })
}

/// A document waiting for its conversion: what it joins the list with once converted.
struct Waiting {
    key: u64,
    name: String,
    source: Arc<Vec<u8>>,
    modified: Option<SystemTime>,
    note: Option<String>,
    open_doc: Option<DocId>,
}

/// The Office documents Combine files is converting.
pub(crate) struct OfficeImports {
    /// Made with the first conversion; dropped (cancelling what runs) when nothing waits.
    queue: Option<JobQueue<u64, Converted>>,
    waiting: Vec<Waiting>,
    next: u64,
    /// The converter; tests put a stand-in here.
    pub(crate) convert: Convert,
}

impl Default for OfficeImports {
    fn default() -> Self {
        OfficeImports { queue: None, waiting: Vec::new(), next: 0, convert: installed_converter }
    }
}

impl OfficeImports {
    /// How many documents are still converting.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Stop every conversion; nothing they made joins the list.
    pub(crate) fn cancel(&mut self) {
        self.waiting.clear();
        // Dropping the queue drops the waiting jobs and cancels the running one.
        self.queue = None;
    }
}

/// Whether `file` is an Office document Combine converts in the background.
pub(super) fn is_office(file: &Incoming) -> bool {
    lantern_pdf_engine::source_kind(&file.name, &file.bytes) == Some(SourceKind::Office)
}

impl LanternPdfApp {
    /// Queue the Office documents among `files` for conversion and return the rest, in order.
    pub(super) fn combine_convert_office(&mut self, files: Vec<Incoming>) -> Vec<Incoming> {
        let (office, rest): (Vec<Incoming>, Vec<Incoming>) = files.into_iter().partition(is_office);
        if office.is_empty() {
            return rest;
        }
        let convert = self.combine_office.convert;
        let queue = match self.combine_office.queue.take() {
            Some(queue) => queue,
            None => JobQueue::new(
                self.host.jobs_shared().clone(),
                self.wake.clone(),
                QueueOptions { lanes: 1, name: "lantern-pdf-combine-office", order: QueueOrder::OldestFirst },
            ),
        };
        for Incoming { name, bytes, modified, note, open_doc } in office {
            let key = self.combine_office.next;
            self.combine_office.next = self.combine_office.next.wrapping_add(1);
            let (job_name, job_bytes) = (name.clone(), bytes.clone());
            let panicked = tl!("the document could not be converted").to_string();
            queue.submit(key, Priority::VISIBLE, move |cancel: &Cancel| {
                let unsandboxed = Cell::new(false);
                // A converter that panics on a damaged document fails that document only.
                let result = if cancel.is_cancelled() {
                    Err(String::new())
                } else {
                    lantern_pdf_engine::guard(|| convert(&job_name, &job_bytes, &|| cancel.is_cancelled(), &|| unsandboxed.set(true)))
                        .unwrap_or_else(|_| Err(panicked))
                };
                Converted { result, unsandboxed: unsandboxed.get() }
            });
            self.combine_office.waiting.push(Waiting { key, name, source: bytes, modified, note, open_doc });
        }
        self.combine_office.queue = Some(queue);
        rest
    }

    /// Converted documents join the end of the list, each as it finishes; one that couldn't be
    /// converted joins too, with why, as a file that can't be read does.
    pub(crate) fn poll_combine_office(&mut self) {
        let mut finished = Vec::new();
        if let Some(queue) = &self.combine_office.queue {
            while let Some(done) = queue.try_recv() {
                finished.push((done.key, done.result));
            }
        }
        for (key, Converted { result, unsandboxed }) in finished {
            let Some(at) = self.combine_office.waiting.iter().position(|w| w.key == key) else { continue };
            let Waiting { name, source, modified, note, open_doc, .. } = self.combine_office.waiting.remove(at);
            let staged = match result {
                Ok(pdf) => (Incoming { name, bytes: pdf, modified, note, open_doc }, Some(source), None),
                Err(why) => (Incoming { name, bytes: source, modified, note, open_doc }, None, Some(why)),
            };
            // A document finishing in the background doesn't take the user away from the tab
            // they are looking at.
            let (focused, active) = (self.combine_tab.focused, self.active);
            self.stage_combine_files(vec![staged]);
            self.notify_office_sandbox(unsandboxed);
            self.combine_tab.focused = focused;
            self.active = active;
        }
        if self.combine_office.waiting.is_empty() {
            self.combine_office.queue = None;
        }
    }

    /// How many Office documents Combine files is still converting.
    pub(crate) fn combine_office_waiting(&self) -> usize {
        self.combine_office.waiting()
    }

    /// Cancel the Office conversions Combine files is running.
    pub(crate) fn cancel_combine_office(&mut self) {
        self.combine_office.cancel();
    }

    /// Run the waiting conversions to the end and take what they made (tests).
    #[cfg(test)]
    pub(crate) fn finish_combine_office(&mut self) {
        if let Some(queue) = &self.combine_office.queue {
            assert!(queue.finish(std::time::Duration::from_secs(60)), "the conversions finished");
        }
        self.poll_combine_office();
    }
}
