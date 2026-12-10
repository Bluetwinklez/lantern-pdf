// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Viewer parser policy and error mapping; independent from a generic importer's defaults.

use std::sync::Arc;

use lantern_pdfkit::syntax::{DecryptionError, LoadPdfError, Pdf};

use crate::OpenError;

fn open_options() -> lantern_pdfkit::OpenOptions {
    // The existing viewer accepts an already-loaded input without a fixed byte cap.
    // File/link entry points keep their own policies; stream decoding remains bounded.
    lantern_pdfkit::OpenOptions { max_input_bytes: usize::MAX, ..Default::default() }
}

pub(crate) fn open(bytes: Arc<Vec<u8>>, password: Option<&str>) -> Result<Pdf, OpenError> {
    lantern_pdfkit::open_with_options(bytes, password, &open_options()).map_err(|error| match error {
        lantern_pdfkit::OpenError::Load(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => {
            if password.is_some() {
                OpenError::WrongPassword
            } else {
                OpenError::NeedsPassword
            }
        }
        lantern_pdfkit::OpenError::Load(LoadPdfError::Decryption(other)) => OpenError::Unsupported(format!("encryption not supported: {other:?}")),
        lantern_pdfkit::OpenError::Load(LoadPdfError::Invalid) => OpenError::Invalid("no readable page tree or cross-reference data was found".into()),
        lantern_pdfkit::OpenError::BackendPanic => OpenError::Invalid("the parser crashed".into()),
        other => OpenError::Invalid(other.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_policy_does_not_inherit_the_small_importer_input_limit() {
        let size = (1usize << 30) + 1;
        assert!(lantern_pdfkit::check_input_size(size).is_err());
        assert!(lantern_pdfkit::check_input_size_with(size, &open_options()).is_ok());
    }
}
