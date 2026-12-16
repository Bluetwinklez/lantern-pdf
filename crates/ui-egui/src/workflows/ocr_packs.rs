// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Explicit desktop download of the built-in English models pinned in ATTRIBUTION.toml.

use crate::LanternPdfApp;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct OcrDownload {
    progress: std::sync::Arc<crate::JobCount>,
    agent: ureq::Agent,
}

impl LanternPdfApp {
    pub(crate) fn open_ocr_language_packs(&mut self, _ctx: &egui::Context) {
        #[cfg(target_arch = "wasm32")]
        self.notify_tr("The browser uses the built-in English OCR models. Use the desktop app to manage language packs.");
        #[cfg(not(target_arch = "wasm32"))]
        self.show_ocr_language_packs(_ctx);
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod desktop {
    use std::io::Read;
    use std::sync::Arc;
    use std::time::Duration;

    use lantern::ui::dialog::{DialogResult, dialog_id};
    use lantern::ui::patterns::form_dialogs::{DialogFields, HostedParamDialog, Param, ParamDialog};
    use lantern_pdf_engine::ocr::{builtin_models_available, install};
    use lantern_pdf_ocr::{DETECTION_MODEL, Ocr, RECOGNITION_MODEL};

    use super::{LanternPdfApp, OcrDownload};
    use crate::JobCount;
    use crate::notices::{self, ProgressKey, ProgressNotice};

    const KEY: &str = "ocr.language_packs";
    const BASE_URL: &str = "https://ocrs-models.s3-accelerate.amazonaws.com";
    const MAX_MODEL_BYTES: usize = 32 * 1024 * 1024;
    const TOTAL: usize = 2;

    fn read_model(mut reader: impl Read, count: &JobCount) -> Result<Vec<u8>, ()> {
        let mut bytes = Vec::new();
        let mut buf = [0; 16 * 1024];
        while !count.cancelled() {
            let n = reader.read(&mut buf).map_err(|_| ())?;
            if n == 0 {
                return Ok(bytes);
            }
            if bytes.len() + n > MAX_MODEL_BYTES {
                return Err(());
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        Err(())
    }

    fn fetch_model(agent: &ureq::Agent, name: &str, count: &JobCount) -> Result<Vec<u8>, ()> {
        if count.cancelled() {
            return Err(());
        }
        let mut response = agent.get(format!("{BASE_URL}/{name}")).call().map_err(|_| ())?;
        if !response.status().is_success() {
            return Err(());
        }
        read_model(response.body_mut().as_reader(), count)
    }

    impl LanternPdfApp {
        pub(super) fn show_ocr_language_packs(&mut self, ctx: &egui::Context) {
            if self.ocr_model_download.is_some() {
                self.notify_tr("An OCR model download is already in progress.");
                return;
            }
            if builtin_models_available() {
                self.notify_tr("The built-in English OCR models are ready. Additional built-in languages are unavailable.");
                return;
            }
            let dialog = HostedParamDialog::new(ctx, KEY, DialogFields::new(), |_| {
                let params = vec![Param::read_only_text(
                    "download",
                    String::new(),
                    tl!("Download the built-in English models from their publisher for this session. Recognition runs offline once the files are verified."),
                )
                .full_width()];
                ParamDialog::new(KEY, tl!("OCR language packs"), params).ok_label(tl!("Download English models (online)").into())
            });
            crate::dialogs::host::open_over(self, dialog);
        }

        pub(crate) fn ocr_language_packs_pass(&mut self) {
            if !matches!(self.dialogs.take_by_id::<HostedParamDialog>(dialog_id(KEY)), Some(DialogResult::Ok(_))) || self.ocr_model_download.is_some()
            {
                return;
            }
            if builtin_models_available() {
                self.notify_tr("The built-in English OCR models are ready. Additional built-in languages are unavailable.");
                return;
            }
            let progress = Arc::new(JobCount::default());
            progress.set(0, TOTAL);
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .https_only(true)
                .max_redirects(0)
                .timeout_per_read(Some(Duration::from_secs(5)))
                .timeout_global(Some(Duration::from_secs(90)))
                .build()
                .into();
            let worker_agent = agent.clone();
            let (job, wake) = (progress.clone(), self.wake.clone());
            self.ocr_model_downloads.submit((), Default::default(), move |_| {
                lantern_pdf_engine::guard(|| {
                    let detection = fetch_model(&worker_agent, DETECTION_MODEL, &job)?;
                    job.set(1, TOTAL);
                    wake.wake();
                    let recognition = fetch_model(&worker_agent, RECOGNITION_MODEL, &job)?;
                    if job.cancelled() {
                        return Err(());
                    }
                    // from_bytes verifies both SHA-256 pins before parsing their respective models.
                    Ocr::from_bytes(detection, recognition).map_err(|_| ())
                })
                .unwrap_or(Err(()))
            });
            self.ocr_model_download = Some(OcrDownload { progress, agent });
            self.show_ocr_download_progress(0, false);
        }

        fn show_ocr_download_progress(&mut self, done: usize, cancelling: bool) {
            let label = if cancelling { tl!("Cancelling…") } else { tl!("Downloading the text recognition models…") };
            notices::set_progress(
                self,
                ProgressKey::OcrModels,
                ProgressNotice { label: label.to_string(), fraction: done as f32 / TOTAL as f32, cancellable: !cancelling },
            );
        }

        pub(crate) fn cancel_ocr_models(&mut self) {
            if let Some(download) = &self.ocr_model_download {
                download.progress.cancel();
                download.agent.clone().shutdown();
                let (done, _) = download.progress.read();
                self.show_ocr_download_progress(done, true);
            }
        }

        pub(crate) fn poll_ocr_models(&mut self) {
            let Some(download) = &self.ocr_model_download else { return };
            let cancelled = download.progress.cancelled();
            let Some(finished) = self.ocr_model_downloads.try_recv() else {
                if let Some((done, _)) = download.progress.take_change() {
                    self.show_ocr_download_progress(done, cancelled);
                }
                return;
            };
            self.ocr_model_download = None;
            notices::end_progress(self, ProgressKey::OcrModels);
            if cancelled {
                self.notify_tr("OCR model download cancelled.");
                return;
            }
            match finished.result {
                Ok(ocr) => {
                    install(ocr);
                    self.notify_tr("The English OCR models are ready for this session.");
                }
                Err(()) => self.notify_tr("The English OCR models could not be downloaded or verified."),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{JobCount, read_model};

        #[test]
        fn cancelling_stops_before_the_next_read() {
            let count = JobCount::default();
            let reader = CancelAfterChunk(&count);
            assert!(read_model(reader, &count).is_err());
        }

        struct CancelAfterChunk<'a>(&'a JobCount);

        impl std::io::Read for CancelAfterChunk<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.0.cancelled());
                buf[0] = 42;
                self.0.cancel();
                Ok(1)
            }
        }
    }
}
