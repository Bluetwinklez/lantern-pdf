// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Scanner acquisition boundary. The file-backed source works without a device or driver.

/// One encoded scan image, named for the format and source title.
pub struct ScanImage {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// An acquisition session, in feed order. None means a completed acquisition.
/// An error means the acquisition failed and callers must discard any partial result.
pub trait ScanSource {
    fn next_image(&mut self) -> std::io::Result<Option<ScanImage>>;
}

/// Encoded images already chosen through the app's file service.
pub struct ImportedScans(std::vec::IntoIter<(String, Vec<u8>)>);

impl ImportedScans {
    pub fn new(images: Vec<(String, Vec<u8>)>) -> Self {
        Self(images.into_iter())
    }
}

impl ScanSource for ImportedScans {
    fn next_image(&mut self) -> std::io::Result<Option<ScanImage>> {
        Ok(self.0.next().map(|(name, bytes)| ScanImage { name, bytes }))
    }
}
