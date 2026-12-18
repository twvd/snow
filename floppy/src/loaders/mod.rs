mod a2r2;
mod a2r3;
mod auto;
mod bitfile;
mod dart;
mod diskcopy42;

#[cfg(feature = "fluxfox")]
pub(crate) mod fluxfox;

mod moof;
mod pfi;
mod pri;
mod raw;
mod twoimg;
mod woz;

use std::path::Path;

pub use a2r2::A2Rv2;
pub use a2r3::A2Rv3;
pub use auto::Autodetect;
pub use auto::ImageType;
pub use bitfile::Bitfile;
pub use dart::Dart;
pub use diskcopy42::Diskcopy42;
pub use moof::Moof;
pub use pfi::PFI;
pub use pri::PRI;
pub use raw::RawImage;
pub use twoimg::{TwoImg, TwoImgData};
pub use woz::{Woz, WozData, WozTrack};

use crate::FloppyBitData;

use anyhow::Result;
use strum::IntoEnumIterator;

/// True if a FloppyImageSaver is implemented for an `ImageType`
pub fn format_has_saver(fmt: ImageType) -> bool {
    matches!(fmt, ImageType::MOOF)
}

/// True if `ext` matches an extension associated with at least one format
/// that has a FloppyImageSaver.
pub fn extension_has_saver(ext: &std::ffi::OsStr) -> bool {
    ImageType::iter()
        .filter(|t| format_has_saver(*t))
        .flat_map(|t| t.extensions().iter().copied())
        .any(|e| ext.eq_ignore_ascii_case(e))
}

/// A loader to read a specific format and transform it into a usable FloppyBitData
pub trait FloppyImageLoader {
    fn load(data: &[u8], filename: Option<&str>) -> Result<FloppyBitData>;

    fn load_file(filename: &str) -> Result<FloppyBitData> {
        Self::load(
            &std::fs::read(filename)?,
            Path::new(filename).file_name().and_then(|s| s.to_str()),
        )
    }
}

/// A saver to write a specific format from a FloppyBitData
/// Not every loader needs to implement a saver
pub trait FloppyImageSaver {
    fn write(img: &FloppyBitData, w: &mut impl std::io::Write) -> Result<()>;

    fn save_vec(img: &FloppyBitData) -> Result<Vec<u8>> {
        let mut v = vec![];
        Self::write(img, &mut v)?;
        Ok(v)
    }

    fn save_file(img: &FloppyBitData, filename: &str) -> Result<()> {
        let mut f = std::fs::File::create(filename)?;
        Self::write(img, &mut f)?;
        Ok(())
    }
}

/// Writes `img` to `w` in its original format. Returns an error if the
/// image has no recorded source format, or if no FloppyImageSaver is
/// implemented for that format (see format_has_saver).
pub fn save_image(img: &FloppyBitData, w: &mut impl std::io::Write) -> Result<()> {
    let fmt = img
        .source_format()
        .ok_or_else(|| anyhow::anyhow!("Image has no recorded source format"))?;
    match fmt {
        ImageType::MOOF => Moof::write(img, w),
        other => anyhow::bail!("No saver available for format {}", other),
    }
}
