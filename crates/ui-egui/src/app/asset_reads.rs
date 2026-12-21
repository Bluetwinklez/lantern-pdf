//! Bounded reads for files imported into a document or used to create one from images.

use std::io::{self, Read};
use std::path::Path;

use lantern::host::Picked;

use crate::LanternPdfApp;
use crate::files::PickTarget;
use crate::notices::ProgressKey;

pub(crate) const ASSET_BYTE_LIMIT: usize = 32 << 20;

pub(crate) type Asset = (String, Vec<u8>);
pub(crate) type AssetRead = Result<Asset, (String, ReadError)>;

pub(crate) enum ReadError {
    TooLarge,
    Io(io::Error),
    NoContents,
}

impl ReadError {
    pub(crate) fn message(&self, limit: usize) -> String {
        match self {
            Self::TooLarge => crate::i18n::fmt(tl!("The selection exceeds the {n} MiB size limit"), &[("n", &(limit >> 20).to_string())]),
            Self::Io(e) => e.to_string(),
            Self::NoContents => tl!("the file has no content").to_string(),
        }
    }
}

pub(crate) fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub(crate) fn read_capped(path: &Path, limit: usize) -> Result<Vec<u8>, ReadError> {
    let metadata = path.metadata().map_err(ReadError::Io)?;
    if !metadata.is_file() {
        return Err(ReadError::NoContents);
    }
    if metadata.len() > limit as u64 {
        return Err(ReadError::TooLarge);
    }
    let mut bytes = Vec::new();
    // The file may grow after the metadata check. Read at most one byte beyond the limit.
    std::fs::File::open(path).and_then(|file| file.take(limit as u64 + 1).read_to_end(&mut bytes)).map_err(ReadError::Io)?;
    if bytes.len() > limit {
        return Err(ReadError::TooLarge);
    }
    Ok(bytes)
}

impl LanternPdfApp {
    pub(crate) fn submit_asset_read(
        &mut self,
        target: Option<PickTarget>,
        read: impl FnOnce() -> Vec<AssetRead> + Send + 'static,
        land: impl FnOnce(&mut Self, &egui::Context, Vec<AssetRead>) + Send + 'static,
    ) {
        let key = ProgressKey::AssetRead(self.next_asset_read);
        self.next_asset_read = self.next_asset_read.wrapping_add(1);
        self.submit_document_work(
            key,
            tl!("Reading files…").to_string(),
            move || Ok(read()),
            move |app, ctx, result| {
                if app.still_pick_target(target) {
                    match result {
                        Ok(files) => land(app, ctx, files),
                        Err(error) => app.notify_error(error),
                    }
                }
            },
        );
    }

    pub(crate) fn read_picked_assets(
        &mut self,
        ctx: &egui::Context,
        picked: Picked,
        target: Option<PickTarget>,
        limit: usize,
        then: impl FnOnce(&mut Self, &egui::Context, Vec<Asset>) + Send + 'static,
    ) {
        let finish = move |app: &mut Self, ctx: &egui::Context, files: Vec<AssetRead>| match files.into_iter().collect::<Result<Vec<_>, _>>() {
            Ok(files) => then(app, ctx, files),
            Err((name, error)) => app.notify_fmt("Couldn't read {name}: {e}", &[("name", &name), ("e", &error.message(limit))]),
        };
        match picked {
            Picked::Paths(paths) => self.submit_asset_read(
                target,
                move || {
                    let mut remaining = limit;
                    paths
                        .into_iter()
                        .map(|path| {
                            let bytes = read_capped(&path, remaining).map_err(|e| (path.display().to_string(), e))?;
                            remaining -= bytes.len();
                            Ok((file_name(&path), bytes))
                        })
                        .collect()
                },
                finish,
            ),
            Picked::Contents(files) => {
                let mut remaining = limit;
                let files = files
                    .into_iter()
                    .map(|(name, bytes)| {
                        if bytes.len() > remaining {
                            return Err((name, ReadError::TooLarge));
                        }
                        remaining -= bytes.len();
                        Ok((name, bytes))
                    })
                    .collect();
                finish(self, ctx, files);
            }
            Picked::Cancelled | Picked::Unavailable(_) | Picked::Failed(_) | Picked::Downloaded(_) => {}
        }
    }

    pub(crate) fn read_picked_asset(
        &mut self,
        ctx: &egui::Context,
        mut picked: Picked,
        target: Option<PickTarget>,
        limit: usize,
        then: impl FnOnce(&mut Self, &egui::Context, String, Vec<u8>) + Send + 'static,
    ) {
        match &mut picked {
            Picked::Paths(paths) => paths.truncate(1),
            Picked::Contents(files) => files.truncate(1),
            _ => {}
        }
        self.read_picked_assets(ctx, picked, target, limit, move |app, ctx, files| {
            if let Some((name, bytes)) = files.into_iter().next() {
                then(app, ctx, name, bytes);
            }
        });
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::sync::Arc;

    use lantern::host::{AppInfo, Host, ManualJobs, Picked, ScriptedFiles};
    use lantern::ui::notices::PostedNotice;

    use super::*;

    #[test]
    fn an_over_cap_attachment_is_refused_by_the_worker() {
        let dir = std::env::temp_dir().join(format!("lantern-pdf-test-{}-{}", std::process::id(), "too-big.bin"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("too-big.bin");
        std::fs::File::create(&path).unwrap().set_len(ASSET_BYTE_LIMIT as u64 + 1).unwrap();
        let files = Arc::new(ScriptedFiles::answering([Picked::Paths(vec![path.clone()])]));
        let jobs = Arc::new(ManualJobs::new());
        let host = Host::builder(AppInfo { id: "lantern-pdf", name: "Lantern PDF", version: "0" }).files(files).jobs(jobs.clone()).build();
        let mut app = LanternPdfApp::for_unit_tests_on(Arc::new(host));
        let ctx = egui::Context::default();
        crate::i18n::set_current(crate::i18n::Lang::EN);
        app.create_blank();
        jobs.run_all();
        let (_, id) = app.active_ids().unwrap();
        let generation = app.session.get(id).unwrap().edit_generation();

        app.attach_file_dialog();
        app.process_picks(&ctx);
        assert!(jobs.waiting() > 0);
        assert!(app.posted_notices.is_empty(), "the picker did not try to read the file");
        jobs.run_all();
        app.poll_document_work(&ctx);

        let doc = app.session.get(id).unwrap();
        assert!(doc.info.attachments.is_empty());
        assert_eq!(doc.edit_generation(), generation);
        let notice = format!("Couldn't read {}: The selection exceeds the 32 MiB size limit", path.display());
        assert!(app.posted_notices.contains(&PostedNotice::new(notice)));
    }
}
