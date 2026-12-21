// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Create one combined PDF or write one PDF per source. Office batches use the desktop
//! import worker. Both paths consume the sources in order, one input file at a time.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lantern::docpath::names::{CopyNumbering, safe_file_stem, unique_file_name};
use lantern::host::{Files, WriteIntent};
use lantern_pdf_engine::{EditError, Session, SourceKind};

use super::files::InputFile;
#[cfg(not(target_arch = "wasm32"))]
use super::office_import;
use crate::i18n;
use crate::LanternPdfApp;

type Converted = Result<(SourceKind, Arc<Vec<u8>>), String>;

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

enum Stop {
    Read { name: String, error: String },
    Build(EditError),
}

impl From<EditError> for Stop {
    fn from(e: EditError) -> Self {
        Stop::Build(e)
    }
}

struct Combined {
    bytes: Option<Arc<Vec<u8>>>,
    converted: usize,
    refused: Vec<String>,
}

fn combine(
    session: &Session,
    files: impl IntoIterator<Item = InputFile>,
    convert: impl Fn(&str, &Arc<Vec<u8>>) -> Converted,
) -> Result<Combined, Stop> {
    let (mut refused, mut converted) = (Vec::new(), 0usize);
    let sources = files.into_iter().filter_map(|file| match file {
        Ok((name, bytes)) => match convert(&name, &Arc::new(bytes)) {
            Ok((_, pdf)) => {
                converted += 1;
                Some(Ok((stem(&name).to_string(), pdf, None)))
            }
            Err(_) => {
                refused.push(name);
                None
            }
        },
        Err((name, error)) => Some(Err(Stop::Read { name, error })),
    });
    let bytes = session.combine_each(sources)?;
    Ok(Combined { bytes, converted, refused })
}

#[derive(Default)]
struct Separate {
    made: usize,
    refused: Vec<String>,
}

fn separate(
    files: impl IntoIterator<Item = InputFile>,
    io: &dyn Files,
    dir: Option<&Path>,
    already_pdf: &str,
    convert: impl Fn(&str, &Arc<Vec<u8>>) -> Converted,
    cancelled: impl Fn() -> bool,
) -> Separate {
    let mut used = HashSet::new();
    let mut result = Separate::default();
    let mut files = files.into_iter();
    while !cancelled() {
        let Some(file) = files.next() else { break };
        let (name, bytes) = match file {
            Ok(file) => file,
            Err((name, error)) => {
                result.refused.push(format!("{name} ({error})"));
                continue;
            }
        };
        let pdf = match convert(&name, &Arc::new(bytes)) {
            Ok((SourceKind::Pdf, _)) => {
                result.refused.push(format!("{name} ({already_pdf})"));
                continue;
            }
            Ok((_, pdf)) => pdf,
            Err(error) => {
                result.refused.push(format!("{name} ({error})"));
                continue;
            }
        };
        if cancelled() {
            break;
        }
        let base = safe_file_stem(stem(&name), "pdf");
        let base = if base.is_empty() { "document" } else { &base };
        let filename = unique_file_name(&format!("{base}.pdf"), CopyNumbering::Parenthesized, |candidate| {
            used.contains(&candidate.to_lowercase()) || dir.is_some_and(|d| io.exists(&d.join(candidate)))
        });
        used.insert(filename.to_lowercase());
        // Without a folder (the web) the write is a download.
        let path = dir.map_or_else(|| PathBuf::from(&filename), |d| d.join(&filename));
        match io.write(&path, &pdf, WriteIntent::SaveAs) {
            Ok(_) => result.made += 1,
            Err(error) => result.refused.push(format!("{filename} ({error})")),
        }
    }
    result
}

impl LanternPdfApp {
    pub(crate) fn stage_create_separate<I>(&mut self, files: I, dir: Option<PathBuf>, has_office: bool)
    where
        I: IntoIterator<Item = InputFile> + Send + 'static,
    {
        let already_pdf = tl!("already a PDF");
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.office_import_busy() {
                return;
            }
            if has_office {
                let host = self.host.clone();
                let already_pdf = already_pdf.to_owned();
                self.start_office_import(
                    move |convert, failed, cancelled, on_unsandboxed| {
                        let session = Session::new();
                        let result = separate(
                            files,
                            host.files(),
                            dir.as_deref(),
                            &already_pdf,
                            |name, bytes| office_import::convert_source(&session, convert, failed, name, bytes, cancelled, on_unsandboxed),
                            cancelled,
                        );
                        (result, dir)
                    },
                    |app, _, (result, dir)| app.show_separate(result, dir.as_deref()),
                );
                return;
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = has_office;
        let result = separate(
            files,
            self.host.files(),
            dir.as_deref(),
            already_pdf,
            |name, bytes| self.session.convert_to_pdf_inline(name, bytes).map_err(|err| err.to_string()),
            || false,
        );
        self.show_separate(result, dir.as_deref());
    }

    fn show_separate(&mut self, result: Separate, dir: Option<&Path>) {
        #[cfg(target_arch = "wasm32")]
        let _ = dir;
        if result.made > 0 {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(dir) = dir {
                self.notify(crate::files::wrote_files_message(result.made, &dir.display().to_string()));
            }
            #[cfg(target_arch = "wasm32")]
            self.notify(crate::i18n::trn(crate::i18n::current(), result.made as u64, "Downloaded {n} PDF", "Downloaded {n} PDFs"));
        }
        if !result.refused.is_empty() {
            self.notify_fmt("Left out: {names}", &[("names", &result.refused.join(", "))]);
        }
    }

    pub(crate) fn stage_create_multiple<I>(&mut self, files: I, has_office: bool)
    where
        I: IntoIterator<Item = InputFile> + Send + 'static,
    {
        #[cfg(not(target_arch = "wasm32"))]
        if has_office {
            self.start_office_import(
                move |convert, failed, cancelled, on_unsandboxed| {
                    let session = Session::new();
                    let mut files = files.into_iter();
                    let sources = std::iter::from_fn(|| if cancelled() { None } else { files.next() });
                    combine(&session, sources, |name, bytes| {
                        office_import::convert_source(&session, convert, failed, name, bytes, cancelled, on_unsandboxed)
                    })
                },
                |app, _, result| app.show_combined(result, true),
            );
            return;
        }
        let result = combine(&self.session, files, |name, bytes| self.session.convert_to_pdf_inline(name, bytes).map_err(|err| err.to_string()));
        self.show_combined(result, has_office);
    }

    fn show_combined(&mut self, result: Result<Combined, Stop>, has_office: bool) {
        let Combined { bytes, converted, refused } = match result {
            Ok(combined) => combined,
            Err(Stop::Read { name, error }) => {
                self.notify_fmt("Couldn't read {name}: {e}", &[("name", &name), ("e", &error)]);
                return;
            }
            Err(Stop::Build(e)) => {
                self.notify_fmt("Couldn't create a PDF: {e}", &[("e", &e.to_string())]);
                return;
            }
        };
        let Some(bytes) = bytes else {
            if has_office {
                self.notify_fmt("None of these files could be converted: {names}", &[("names", &refused.join(", "))]);
            } else {
                self.notify_tr("None of those files can be made into a PDF; use PDFs, images or .txt files");
            }
            return;
        };
        let message = if !refused.is_empty() {
            i18n::fmt(
                &i18n::trn(
                    i18n::current(),
                    converted as u64,
                    "Created a PDF from {n} file; left out: {names}",
                    "Created a PDF from {n} files; left out: {names}",
                ),
                &[("names", &refused.join(", "))],
            )
        } else {
            i18n::trn(i18n::current(), converted as u64, "Created a PDF from {n} file", "Created a PDF from {n} files")
        };
        let before = self.views.len();
        self.open_created(&format!("{}.pdf", tl!("Combined")), bytes, &message);
        if self.views.len() > before
            && let Some(view) = self.active.and_then(|i| self.views.get_mut(i))
        {
            view.open_organize();
        }
    }
}
