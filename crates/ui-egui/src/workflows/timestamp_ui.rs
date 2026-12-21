// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! The document-timestamp command. The desktop transport is constructed only for this command.

use crate::LanternPdfApp;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct TimestampResult {
    target: crate::files::PickTarget,
    path: std::path::PathBuf,
    bytes: Result<std::sync::Arc<Vec<u8>>, lantern_pdf_engine::EditError>,
}

impl LanternPdfApp {
    pub(crate) fn open_timestamp(&mut self, _ctx: &egui::Context) {
        #[cfg(target_arch = "wasm32")]
        self.open_preferences_at("timestamp");
        #[cfg(not(target_arch = "wasm32"))]
        self.pick_timestamp_destination(_ctx);
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod desktop {
    use std::sync::Arc;
    use std::time::Duration;

    use lantern::host::{PickRequest, WriteIntent};
    use lantern_pdf_engine::{
        EditError,
        sign::{SignError, TimestampAuthority},
    };
    use ureq::http::Uri;

    use super::{LanternPdfApp, TimestampResult};

    use crate::JobCount;

    struct HttpsTimestamp {
        endpoint: Uri,
        consent: Arc<JobCount>,
    }

    fn enabled_endpoint(allowed: bool, endpoint: &str) -> Option<Uri> {
        if !allowed || endpoint.contains('#') {
            return None;
        }
        let uri: Uri = endpoint.trim().parse().ok()?;
        (uri.scheme_str() == Some("https") && uri.authority().is_some_and(|a| !a.as_str().contains('@'))).then_some(uri)
    }

    impl TimestampAuthority for HttpsTimestamp {
        fn timestamp(&self, request: &[u8]) -> Result<Vec<u8>, SignError> {
            if self.consent.cancelled() {
                return Err(SignError::Pdf(tl!("Timestamp settings changed. Run Timestamp document again.").into()));
            }
            let fail = || SignError::Pdf(tl!("The timestamp server did not return an RFC 3161 response.").into());
            let agent: ureq::Agent =
                ureq::Agent::config_builder().https_only(true).max_redirects(0).timeout_global(Some(Duration::from_secs(20))).build().into();
            let mut response = agent
                .post(self.endpoint.clone())
                .header("Content-Type", "application/timestamp-query")
                .header("Accept", "application/timestamp-reply")
                .send(request)
                .map_err(|_| fail())?;
            if !response.status().is_success() || !response.body().mime_type().is_some_and(|t| t.eq_ignore_ascii_case("application/timestamp-reply"))
            {
                return Err(fail());
            }
            response.body_mut().with_config().limit(4 * 1024 * 1024).read_to_vec().map_err(|_| fail())
        }
    }

    impl LanternPdfApp {
        pub(super) fn pick_timestamp_destination(&mut self, ctx: &egui::Context) {
            let Some(endpoint) = enabled_endpoint(self.timestamp_online, &self.timestamp_endpoint) else {
                self.open_preferences_at("timestamp");
                self.notify_tr("Enable online document timestamps and enter a valid HTTPS server URL.");
                return;
            };
            let Some((_, doc)) = self.active_ids() else {
                self.notify_tr("Open a PDF to timestamp it.");
                return;
            };
            if self.timestamp_pending.is_some() {
                self.notify_tr("A document timestamp is already in progress.");
                return;
            }
            if !self.commit_form_typing(ctx) {
                return;
            }
            let Some(target) = self.pick_target(Some(doc)) else { return };
            let Some(document) = self.session.get(doc) else { return };
            let stem = lantern::docpath::names::safe_file_stem(&document.name, "pdf");
            let file_name = crate::i18n::fmt(tl!("{name} (timestamped).pdf"), &[("name", &stem)]);
            let request = PickRequest::save("sign.timestamp")
                .title(tl!("Choose where to save the timestamped PDF"))
                .file_name(file_name)
                .filter(tl!("PDF"), &["pdf"]);
            self.pick_first(request, Some(target), move |app, ctx, path| {
                if app.timestamp_pending.is_some() {
                    app.notify_tr("A document timestamp is already in progress.");
                    return;
                }
                if enabled_endpoint(app.timestamp_online, &app.timestamp_endpoint).as_ref() != Some(&endpoint) {
                    app.notify_tr("Timestamp settings changed. Run Timestamp document again.");
                    return;
                }
                if !app.commit_form_typing(ctx) || !app.still_pick_target(Some(target)) {
                    return;
                }
                let job = match app.session.timestamp_job(doc, String::new()) {
                    Ok(job) => job,
                    Err(e) => {
                        app.notify_fmt("Could not timestamp the PDF: {e}", &[("e", &e.to_string())]);
                        return;
                    }
                };
                let consent = Arc::new(JobCount::default());
                app.timestamp_pending = Some(consent.clone());
                app.timestamps.submit(doc, Default::default(), move |_| {
                    let bytes = lantern_pdf_engine::guard(|| job.run(&HttpsTimestamp { endpoint, consent }))
                        .unwrap_or_else(|message| Err(EditError::Invalid(message)));
                    TimestampResult { target, path, bytes }
                });
                app.notify_tr("Requesting a document timestamp…");
            });
        }

        pub(crate) fn poll_timestamp(&mut self, ctx: &egui::Context) {
            let Some(finished) = self.timestamps.try_recv() else { return };
            let revoked = self.timestamp_pending.take().is_some_and(|consent| consent.cancelled());
            let doc = finished.key;
            let TimestampResult { target, path, bytes } = finished.result;
            if revoked || !self.timestamp_online {
                self.notify_tr("Timestamp settings changed. Run Timestamp document again.");
                return;
            }
            // Another tab may be in front by now: the result still belongs to its document, as
            // long as that document has not been edited since the request.
            if !self.pick_target_unedited(target) {
                self.notify_tr("The document changed while the timestamp was being requested, so nothing was changed.");
                return;
            }
            // The normal save-as path: write, tell the file watch it was our own write, adopt the
            // signed bytes as the document's file, then drop its recovery copy and refresh its views.
            let bytes = match bytes {
                Ok(bytes) => bytes,
                Err(e) => {
                    self.notify_fmt("Could not timestamp the PDF: {e}", &[("e", &e.to_string())]);
                    return;
                }
            };
            if let Err(e) = self.host.files().write(&path, &bytes, WriteIntent::SaveAs) {
                self.notify_fmt("Could not timestamp the PDF: {e}", &[("e", &e.to_string())]);
                return;
            }
            self.save_flow.written(&mut self.watch, doc, &path);
            let adopted = self.session.mark_signed(doc, bytes, Some(path.to_string_lossy().into_owned()));
            // On failure it tells the user itself.
            if self.finish_save_result(ctx, doc, adopted) {
                if let Some(view) = self.views.iter_mut().find(|v| v.id == doc) {
                    view.invalidate_content();
                }
                self.set_right(Some(crate::RightPanel::Signatures));
                self.notify_tr("Saved the timestamped PDF.");
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::enabled_endpoint;

        #[test]
        fn timestamp_transport_requires_consent_and_an_https_endpoint_without_credentials() {
            let url = "https://tsa.example.test/timestamp";
            assert!(enabled_endpoint(false, url).is_none());
            assert!(enabled_endpoint(true, url).is_some());
            for invalid in ["", "/timestamp", "http://tsa.example.test", "https://user@tsa.example.test", "https://tsa.example.test/#x"] {
                assert!(enabled_endpoint(true, invalid).is_none());
            }
        }
    }
}
