//! Image files: one object for each image file in use
//!
//! An image file holds a floppy disk on the host. [`load()`] reads one: it gives the floppy data,
//! in the form the image stores it, and an [`ImageFile`], the object that stands for the file
//! from then on. The object knows the file's path and format, and saves floppy data back to the
//! file, for the formats Snow can write.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::bits525::DskOrder;
use crate::loaders::{
    Autodetect, Diskcopy42, FloppyImageLoader, FloppyImageSaver, ImageType, Moof, RawImage, TwoImg,
    Woz,
};
use crate::{Floppy525BitData, FloppyBitData, FloppySectorData};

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
/// fluxfox reads. Also the image of a 5.25" disk, which Snow doesn't write.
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
            FloppyData::Sectors(Diskcopy42::parse(&bytes, filename)?.0),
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

/// Loads the image file `path` of a disk of blocks: a 2IMG or DiskCopy 4.2 image, or else a
/// raw one
///
/// This is for a drive that reads blocks, such as the UniDisk 3.5. No other format is looked
/// for: a raw image has no header, and its first block could look like the header of another
/// format. A DiskCopy 4.2 image is one only if the sizes in its header fit the image
/// (`Diskcopy42::detect()`).
pub fn load_block_image(path: &Path) -> Result<(FloppySectorData, Box<dyn ImageFile>)> {
    let bytes = std::fs::read(path)?;
    let filename = path.file_name().and_then(|s| s.to_str());
    let path = path.to_path_buf();
    Ok(if TwoImg::detect(&bytes) {
        (
            TwoImg::parse(&bytes)?.to_sectors(filename)?,
            Box::new(TwoImgFile { path }),
        )
    } else if Diskcopy42::detect(&bytes) {
        (
            Diskcopy42::parse(&bytes, filename)?.0,
            Box::new(Dc42File { path }),
        )
    } else {
        (
            RawImage::parse(&bytes, filename)?,
            Box::new(RawFile { path }),
        )
    })
}

/// Loads the image file `path` of a 5.25" disk: a 16-sector `.dsk` image, or a 5.25" WOZ
/// image, in a 2IMG file or not
///
/// The sectors of a `.dsk` image are in DOS order, or in ProDOS order for a `.po` file. A 2IMG
/// header names the order.
pub fn load_525(path: &Path) -> Result<(Floppy525BitData, Box<dyn ImageFile>)> {
    let file = std::fs::read(path)?;
    let (bytes, order, format) = if TwoImg::detect(&file) {
        let img = TwoImg::parse(&file)?;
        let order = if img.format == TwoImg::FORMAT_PRODOS {
            DskOrder::Prodos
        } else {
            DskOrder::Dos
        };
        (img.data, order, ImageType::TwoImg)
    } else if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("po"))
    {
        (&file[..], DskOrder::Prodos, ImageType::Raw)
    } else {
        (&file[..], DskOrder::Dos, ImageType::Raw)
    };
    let (data, format) = if Woz::detect(bytes) {
        let woz = Woz::parse(bytes)?;
        (Floppy525BitData::from_woz(&woz)?, ImageType::WOZ)
    } else {
        let data = Floppy525BitData::from_dsk(bytes, order)
            .context("not a 143 360-byte 16-sector DSK image")?;
        (data, format)
    };
    let path = path.to_path_buf();
    Ok((data, Box::new(ReadOnlyFile { path, format })))
}

/// Writes the file `path` through a sibling temporary file, synced and then renamed over it, so
/// that a crash in the middle can't leave a truncated file. A symbolic link is followed: the
/// file it points to is replaced, and keeps its permissions.
fn write_atomically<F>(path: &Path, write: F) -> Result<()>
where
    F: FnOnce(&mut std::fs::File) -> Result<()>,
{
    use rand::Rng;

    // rename() replaces a symbolic link, not the file it points to: rename over the file itself.
    // A new file has no path to resolve yet.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let permissions = std::fs::metadata(&path).map(|m| m.permissions()).ok();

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

    // The file starts with the mode of the old image, so others never read the disk through
    // wider permissions. The write goes through `f`, opened already: a read-only mode doesn't
    // stop it. A file of that name made by someone else is refused, and left alone.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(permissions) = &permissions {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(permissions.mode() & 0o777);
    }
    let mut f = options
        .open(&tmp_path)
        .with_context(|| format!("Creating temp file {}", tmp_path.display()))?;

    let result = (|| {
        // The umask may have cleared some bits of the mode: set it in full
        if let Some(permissions) = permissions {
            f.set_permissions(permissions)
                .with_context(|| format!("Setting the permissions of {}", tmp_path.display()))?;
        }
        write(&mut f)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp_path, &path)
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

    #[cfg(unix)]
    #[test]
    fn a_save_through_a_link_keeps_the_link_and_the_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = TestDir::new("link");
        let path = dir.0.join("disk.moof");
        let link = dir.0.join("link.moof");
        let mut bits = FloppyBitData::new(FloppyType::Mac800K, "Disk");
        Moof::save_file(&bits, &path.to_string_lossy()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&path, &link).unwrap();

        let (_, mut file) = load(&link).unwrap();
        let bit = !bits.get_track_bit(0, 4, 0);
        bits.set_track_bit(0, 4, 0, bit);
        file.save(FloppyDataRef::Bits(&bits)).unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        let (data, _) = load(&path).unwrap();
        assert_eq!(data.into_bits().unwrap().get_track_bit(0, 4, 0), bit);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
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
    fn a_block_image_is_a_2img_or_raw_image() {
        let dir = TestDir::new("blocks");
        let path = dir.0.join("disk.po");
        let mut data = vec![0; FloppyType::Mac800K.get_logical_size()];
        // What the DiskCopy 4.2 detection looks for
        data[0x52] = 1;
        std::fs::write(&path, &data).unwrap();

        let (sectors, file) = load_block_image(&path).unwrap();
        assert_eq!(file.format(), ImageType::Raw);
        assert_eq!(sectors.data, data);
        assert!(!sectors.write_protected);
    }

    #[test]
    fn a_525_image_gives_its_tracks_and_isnt_saved() {
        let dir = TestDir::new("525");
        let path = dir.0.join("disk.po");
        std::fs::write(&path, vec![0; 143_360]).unwrap();
        let (_, file) = load_525(&path).unwrap();
        assert_eq!(file.format(), ImageType::Raw);
        assert!(!file.can_save());

        std::fs::write(&path, vec![0; 1000]).unwrap();
        assert!(load_525(&path).is_err());
    }

    #[test]
    fn a_missing_file_isnt_loaded() {
        let dir = TestDir::new("missing");
        assert!(load(&dir.0.join("none.moof")).is_err());
    }
}
