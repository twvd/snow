//! Image files: one object for each image file in use
//!
//! An image file holds a floppy disk on the host. [`load()`] reads one: it gives the floppy data,
//! in the form the image stores it, and an [`ImageFile`], the object that stands for the file
//! from then on. The object knows the file's path and format, and saves floppy data back to the
//! file, for the formats Snow can write.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::loaders::{
    Autodetect, Diskcopy42, FloppyImageLoader, FloppyImageSaver, ImageType, Moof, RawImage, TwoImg,
};
use crate::{FloppyBitData, FloppySectorData};

/// Floppy data in either form, as an image file gives it. The bits are boxed: they are the
/// larger, and moving the box moves a pointer.
pub enum FloppyData {
    /// The bits of the tracks
    Bits(Box<FloppyBitData>),
    /// The data of the sectors
    Sectors(FloppySectorData),
}

impl FloppyData {
    /// The data as the bits of tracks: sectors are encoded
    pub fn into_bits(self) -> Result<FloppyBitData> {
        match self {
            Self::Bits(bits) => Ok(*bits),
            Self::Sectors(sectors) => sectors.encode(),
        }
    }
}

/// Floppy data in either form, lent to an [`ImageFile`] to be saved
#[derive(Clone, Copy)]
pub enum FloppyDataRef<'a> {
    /// The bits of the tracks
    Bits(&'a FloppyBitData),
    /// The data of the sectors
    Sectors(&'a FloppySectorData),
}

/// An image file in use: the object that stands for one file on the host
///
/// There is one type for each format, or group of formats, which implements the methods its
/// format allows.
pub trait ImageFile: Send {
    /// The path of the file
    fn path(&self) -> &Path;

    /// The format of the file
    fn format(&self) -> ImageType;

    /// Snow can save floppy data to the file. False by default.
    fn can_save(&self) -> bool {
        false
    }

    /// Saves `data` to the file, replacing what it held. A crash in the middle leaves the old
    /// file whole. Refused by default.
    fn save(&mut self, _data: FloppyDataRef) -> Result<()> {
        bail!("Snow can't write {} images", self.format())
    }
}

/// A MOOF image: the bits of every track. Snow saves it, unless a track holds flux
/// transitions.
pub struct MoofFile {
    path: PathBuf,
    /// No track of the disk holds flux transitions
    savable: bool,
}

impl ImageFile for MoofFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn format(&self) -> ImageType {
        ImageType::MOOF
    }

    fn can_save(&self) -> bool {
        self.savable
    }

    fn save(&mut self, data: FloppyDataRef) -> Result<()> {
        if !self.savable {
            bail!("Snow can't save the flux tracks of this disk");
        }
        let encoded;
        let bits = match data {
            FloppyDataRef::Bits(bits) => bits,
            FloppyDataRef::Sectors(sectors) => {
                encoded = sectors.encode()?;
                &encoded
            }
        };
        write_atomically(&self.path, |f| Moof::write(bits, f))
    }
}

/// A DiskCopy 4.2 image: the data and tags of every sector, after a header
pub struct Dc42File {
    path: PathBuf,
}

impl ImageFile for Dc42File {
    fn path(&self) -> &Path {
        &self.path
    }

    fn format(&self) -> ImageType {
        ImageType::DC42
    }
}

/// A raw image: the data of every sector, and nothing else
pub struct RawFile {
    path: PathBuf,
}

impl ImageFile for RawFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn format(&self) -> ImageType {
        ImageType::Raw
    }
}

/// A 2IMG image: the data of every sector of a 3.5" disk, after a header that can lock it
pub struct TwoImgFile {
    path: PathBuf,
}

impl ImageFile for TwoImgFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn format(&self) -> ImageType {
        ImageType::TwoImg
    }
}

/// An image of a format Snow only reads: WOZ, A2R, PFI, PRI, Bitfile, DART, and the formats
/// fluxfox reads
pub struct ReadOnlyFile {
    path: PathBuf,
    format: ImageType,
}

impl ImageFile for ReadOnlyFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn format(&self) -> ImageType {
        self.format
    }
}

/// Loads the image file `path`: its floppy data, in the form the image stores it, and the
/// object that stands for the file
pub fn load(path: &Path) -> Result<(FloppyData, Box<dyn ImageFile>)> {
    let bytes = std::fs::read(path)?;
    let filename = path.file_name().and_then(|s| s.to_str());
    let path = path.to_path_buf();
    let format = Autodetect::detect(&bytes)?;
    Ok(match format {
        ImageType::MOOF => {
            let bits = Moof::load(&bytes, filename)?;
            let savable = !bits.has_flux_tracks();
            (
                FloppyData::Bits(Box::new(bits)),
                Box::new(MoofFile { path, savable }),
            )
        }
        ImageType::DC42 => (
            FloppyData::Sectors(Diskcopy42::parse(&bytes, filename)?),
            Box::new(Dc42File { path }),
        ),
        ImageType::Raw => (
            FloppyData::Sectors(RawImage::parse(&bytes, filename)?),
            Box::new(RawFile { path }),
        ),
        ImageType::TwoImg => (
            FloppyData::Sectors(TwoImg::parse(&bytes)?.to_sectors(filename)?),
            Box::new(TwoImgFile { path }),
        ),
        format => (
            FloppyData::Bits(Box::new(Autodetect::load(&bytes, filename)?)),
            Box::new(ReadOnlyFile { path, format }),
        ),
    })
}

/// Writes the file `path` through a sibling temporary file, synced and then renamed over it, so
/// that a crash in the middle can't leave a truncated file
fn write_atomically<F>(path: &Path, write: F) -> Result<()>
where
    F: FnOnce(&mut std::fs::File) -> Result<()>,
{
    use rand::Rng;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .context("Destination path has no file name")?;

    let suffix: u64 = rand::rng().random();
    let mut tmp_name = name.to_owned();
    tmp_name.push(format!(".tmp.{:016x}", suffix));
    let tmp_path = parent.join(tmp_name);

    let result = (|| {
        let mut f = std::fs::File::create(&tmp_path)
            .with_context(|| format!("Creating temp file {}", tmp_path.display()))?;
        write(&mut f)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("Renaming {} -> {}", tmp_path.display(), path.display()))
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Floppy, FloppyType};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("snow_files_{}_{}", name, std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_moof_image_gives_bits_and_saves_them() {
        let dir = TestDir::new("moof");
        let path = dir.0.join("disk.moof");
        let mut bits = FloppyBitData::new(FloppyType::Mac800K, "Disk");
        Moof::save_file(&bits, &path.to_string_lossy()).unwrap();

        let (data, mut file) = load(&path).unwrap();
        assert!(matches!(data, FloppyData::Bits(_)));
        assert_eq!(file.format(), ImageType::MOOF);
        assert_eq!(file.path(), path);
        assert!(file.can_save());

        let bit = !bits.get_track_bit(0, 4, 0);
        bits.set_track_bit(0, 4, 0, bit);
        file.save(FloppyDataRef::Bits(&bits)).unwrap();
        let (data, _) = load(&path).unwrap();
        assert_eq!(data.into_bits().unwrap().get_track_bit(0, 4, 0), bit);
    }

    #[test]
    fn a_raw_image_gives_sectors_and_isnt_saved() {
        let dir = TestDir::new("raw");
        let path = dir.0.join("disk.dsk");
        std::fs::write(&path, vec![0x5A; FloppyType::Mac800K.get_logical_size()]).unwrap();

        let (data, mut file) = load(&path).unwrap();
        let FloppyData::Sectors(sectors) = data else {
            panic!("Not sectors");
        };
        assert_eq!(sectors.floppy_type, FloppyType::Mac800K);
        assert_eq!(sectors.title, "disk.dsk");
        assert_eq!(file.format(), ImageType::Raw);
        assert!(!file.can_save());
        assert!(file.save(FloppyDataRef::Sectors(&sectors)).is_err());
    }

    #[test]
    fn a_missing_file_isnt_loaded() {
        let dir = TestDir::new("missing");
        assert!(load(&dir.0.join("none.moof")).is_err());
    }
}
