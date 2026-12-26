//! Image files: one object for each image file in use
//!
//! An image file holds a floppy disk on the host. [`load()`] reads one: it gives the floppy data,
//! in the form the image stores it, and an [`ImageFile`], the object that stands for the file
//! from then on. The object knows the file's path and format, and saves floppy data back to the
//! file, for the formats Snow can write. A save state holds what [`ImageFile::state()`] gives,
//! and [`ImageFileState::into_file()`] makes the object again.

use std::borrow::Cow;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::bits525::DskOrder;
use crate::loaders::{
    Autodetect, Dc42Header, Diskcopy42, FloppyImageLoader, FloppyImageSaver, ImageType, Moof,
    RawImage, TwoImg, Woz,
};
use crate::{Floppy525BitData, FloppyBitData, FloppySectorData, FloppyType};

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

    /// The data as sectors: bits are decoded. Fails if a sector can't be read, as on a
    /// copy-protected disk.
    pub fn into_sectors(self) -> Result<FloppySectorData> {
        match self {
            Self::Bits(bits) => bits.decode(),
            Self::Sectors(sectors) => Ok(sectors),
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

impl<'a> FloppyDataRef<'a> {
    /// The data as sectors: bits are decoded. Fails if a sector can't be read, as on a
    /// copy-protected disk, which only a MOOF image holds.
    fn to_sectors(self) -> Result<Cow<'a, FloppySectorData>> {
        Ok(match self {
            Self::Bits(bits) => Cow::Owned(
                bits.decode()
                    .context("Only a MOOF image can hold this disk")?,
            ),
            Self::Sectors(sectors) => Cow::Borrowed(sectors),
        })
    }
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

    /// What a save state holds of the object, to make it again
    fn state(&self) -> ImageFileState;
}

/// An image file object in a save state: its type and fields. The file itself isn't read: a
/// save writes it whole, from the floppy data of the disk.
#[derive(Serialize, Deserialize)]
pub enum ImageFileState {
    Moof {
        path: PathBuf,
        savable: bool,
    },
    Dc42 {
        path: PathBuf,
        header: Option<Dc42Header>,
    },
    Raw {
        path: PathBuf,
        short: Option<usize>,
    },
    TwoImg {
        path: PathBuf,
        header: Vec<u8>,
        trailer: Vec<u8>,
    },
    ReadOnly {
        path: PathBuf,
        format: ImageType,
    },
}

impl ImageFileState {
    /// The image file object this state was taken from
    pub fn into_file(self) -> Box<dyn ImageFile> {
        match self {
            Self::Moof { path, savable } => Box::new(MoofFile { path, savable }),
            Self::Dc42 { path, header } => Box::new(Dc42File { path, header }),
            Self::Raw { path, short } => Box::new(RawFile { path, short }),
            Self::TwoImg {
                path,
                header,
                trailer,
            } => Box::new(TwoImgFile {
                path,
                header,
                trailer,
            }),
            Self::ReadOnly { path, format } => Box::new(ReadOnlyFile { path, format }),
        }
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

    fn state(&self) -> ImageFileState {
        ImageFileState::Moof {
            path: self.path.clone(),
            savable: self.savable,
        }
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

/// A DiskCopy 4.2 image: the data and tags of every sector, after a header. A save keeps the
/// disk name of the header, and sets its type bytes from the disk (see `Dc42Header::new()`).
pub struct Dc42File {
    path: PathBuf,
    /// The header of the file, None for a new file
    header: Option<Dc42Header>,
}

impl ImageFile for Dc42File {
    fn path(&self) -> &Path {
        &self.path
    }

    fn state(&self) -> ImageFileState {
        ImageFileState::Dc42 {
            path: self.path.clone(),
            header: self.header.clone(),
        }
    }

    fn format(&self) -> ImageType {
        ImageType::DC42
    }

    fn can_save(&self) -> bool {
        true
    }

    fn save(&mut self, data: FloppyDataRef) -> Result<()> {
        let sectors = data.to_sectors()?;
        let header = Dc42Header::new(&sectors, self.header.as_ref())?;
        write_atomically(&self.path, |f| Diskcopy42::write(&sectors, &header, f))?;
        self.header = Some(header);
        Ok(())
    }
}

/// A raw image: the data of every sector, and nothing else. A save loses the tags.
pub struct RawFile {
    path: PathBuf,
    /// The length of the file, when it is shorter than its disk (see `RawImage::parse_short()`).
    /// A save writes as much, or more to hold the last sector that isn't blank.
    short: Option<usize>,
}

impl ImageFile for RawFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn state(&self) -> ImageFileState {
        ImageFileState::Raw {
            path: self.path.clone(),
            short: self.short,
        }
    }

    fn format(&self) -> ImageType {
        ImageType::Raw
    }

    fn can_save(&self) -> bool {
        true
    }

    fn save(&mut self, data: FloppyDataRef) -> Result<()> {
        let sectors = data.to_sectors()?;
        let Some(length) = self.short else {
            return write_atomically(&self.path, |f| RawImage::write(&sectors, f));
        };
        let mut written = length;
        write_atomically(&self.path, |f| {
            written = RawImage::write_short(&sectors, length, f)?;
            Ok(())
        })?;
        self.short = (written < sectors.data.len()).then_some(written);
        Ok(())
    }
}

/// A 2IMG image: the data of every sector of a 3.5" disk, after a header that can lock it. A
/// save keeps the header and what follows the data, and loses the tags.
pub struct TwoImgFile {
    path: PathBuf,
    /// What the file holds before the data
    header: Vec<u8>,
    /// What the file holds after the data: a comment and the creator's data, if any
    trailer: Vec<u8>,
}

impl TwoImgFile {
    /// The file `path`, whose bytes are `bytes`, and the sectors it holds
    fn parse(path: PathBuf, bytes: &[u8]) -> Result<(FloppySectorData, Self)> {
        let filename = path.file_name().and_then(|s| s.to_str());
        let img = TwoImg::parse(bytes)?;
        let sectors = img.to_sectors(filename)?;
        let file = Self {
            header: img.header.to_vec(),
            trailer: img.trailer.to_vec(),
            path,
        };
        Ok((sectors, file))
    }
}

impl ImageFile for TwoImgFile {
    fn path(&self) -> &Path {
        &self.path
    }

    fn state(&self) -> ImageFileState {
        ImageFileState::TwoImg {
            path: self.path.clone(),
            header: self.header.clone(),
            trailer: self.trailer.clone(),
        }
    }

    fn format(&self) -> ImageType {
        ImageType::TwoImg
    }

    fn can_save(&self) -> bool {
        true
    }

    fn save(&mut self, data: FloppyDataRef) -> Result<()> {
        let sectors = data.to_sectors()?;
        let mut header = self.header.clone();
        TwoImg::update_header(&mut header, sectors.data.len());
        write_atomically(&self.path, |f| {
            TwoImg::write(&sectors, &header, &self.trailer, f)
        })?;
        self.header = header;
        Ok(())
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

    fn state(&self) -> ImageFileState {
        ImageFileState::ReadOnly {
            path: self.path.clone(),
            format: self.format,
        }
    }

    fn format(&self) -> ImageType {
        self.format
    }
}

/// Whether the disk of the image file `path` can be written back to it.
///
/// Snow writes its format, the file system lets Snow write to the file, and the file doesn't
/// write-protect its disk (see [`write_protects()`]).
pub fn can_write_back(path: &Path) -> bool {
    can_save_format(path) && may_write(path) && !write_protects(path)
}

/// The file system lets Snow write to the file `path`. The file is opened for writing and
/// closed at once: it doesn't change.
fn may_write(path: &Path) -> bool {
    std::fs::OpenOptions::new().write(true).open(path).is_ok()
}

/// Whether the header of the image file `path` makes its disk write-protected: the Write
/// Protected byte of a MOOF file, or the locked flag of a 2IMG file. A DiskCopy 4.2 or raw file
/// has no such flag.
pub fn write_protects(path: &Path) -> bool {
    let mut header = [0; 64];
    let read = std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut header));
    if read.is_err() {
        return false;
    }
    Moof::write_protected(&header) || TwoImg::locked(&header)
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
        ImageType::DC42 => {
            let (sectors, header) = Diskcopy42::parse(&bytes, filename)?;
            let header = Some(header);
            (
                FloppyData::Sectors(sectors),
                Box::new(Dc42File { path, header }),
            )
        }
        ImageType::Raw => (
            FloppyData::Sectors(RawImage::parse(&bytes, filename)?),
            Box::new(RawFile { path, short: None }),
        ),
        ImageType::TwoImg => {
            let (sectors, file) = TwoImgFile::parse(path, &bytes)?;
            (FloppyData::Sectors(sectors), Box::new(file))
        }
        format => (
            FloppyData::Bits(Box::new(Autodetect::load(&bytes, filename)?)),
            Box::new(ReadOnlyFile { path, format }),
        ),
    })
}

/// Whether Snow can save the format of the image file `path`: its extension names such a format,
/// or it has no extension and is a MOOF file, as [`create()`] makes one
pub fn can_save_format(path: &Path) -> bool {
    if let Some(ext) = path.extension() {
        return crate::loaders::extension_has_saver(ext);
    }
    let mut signature = [0; 8];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut signature))
        .is_ok_and(|()| signature == *b"MOOF\xFF\n\r\n")
}

/// The formats Snow saves a disk to a new file in, with the extension a user picks each by
pub const SAVE_FORMATS: [(ImageType, &str); 4] = [
    (ImageType::MOOF, "moof"),
    (ImageType::DC42, "dc42"),
    (ImageType::Raw, "img"),
    (ImageType::TwoImg, "2mg"),
];

/// Makes the object of a new image file `path`, of the format its extension names: one of
/// [`SAVE_FORMATS`], by any extension of the format, or MOOF with no extension. Nothing is
/// written until it saves.
///
/// Raw and DiskCopy 4.2 both claim .dsk: it names a raw image, as Mini vMac's and Apple II .dsk
/// images are.
pub fn create(path: &Path) -> Result<Box<dyn ImageFile>> {
    let Some(ext) = path.extension() else {
        return create_as(path, ImageType::MOOF);
    };
    let Some(format) = [
        ImageType::MOOF,
        ImageType::Raw,
        ImageType::DC42,
        ImageType::TwoImg,
    ]
    .into_iter()
    .find(|format| {
        format
            .extensions()
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    }) else {
        bail!("A floppy image is saved as .moof, .dc42, .img or .2mg");
    };
    create_as(path, format)
}

/// Makes the object of a new image file `path`, of the format `format`: one of [`SAVE_FORMATS`]
fn create_as(path: &Path, format: ImageType) -> Result<Box<dyn ImageFile>> {
    let path = path.to_path_buf();
    Ok(match format {
        ImageType::MOOF => Box::new(MoofFile {
            path,
            savable: true,
        }),
        ImageType::DC42 => Box::new(Dc42File { path, header: None }),
        ImageType::Raw => Box::new(RawFile { path, short: None }),
        _ => Box::new(TwoImgFile {
            path,
            header: TwoImg::make_header(),
            trailer: vec![],
        }),
    })
}

/// Loads the raw image file `path`, shorter than a disk
///
/// It is the start of the smallest disk of the types `types` that holds it, the rest blank
/// (`RawImage::parse_short()`). Some boot floppy images, such as NeXT's own, are such files. None
/// if `types` has no such disk, or if the file is an image that [`load()`] knows.
///
/// This is for a drive that asks for it: elsewhere, such a file is more likely a disk of another
/// machine, such as a 140K Apple II disk.
pub fn load_short_image(
    path: &Path,
    types: &[FloppyType],
) -> Option<(FloppyData, Box<dyn ImageFile>)> {
    let bytes = std::fs::read(path).ok()?;
    if Autodetect::detect(&bytes).is_ok() {
        return None;
    }
    let filename = path.file_name().and_then(|s| s.to_str());
    let sectors = RawImage::parse_short(&bytes, filename, types)?;
    let file = RawFile {
        path: path.to_path_buf(),
        short: Some(bytes.len()),
    };
    Some((FloppyData::Sectors(sectors), Box::new(file)))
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
    // rename() would replace a file Snow may not write to: refuse it, as a write to it would be
    if path.exists() && !may_write(&path) {
        bail!("'{}' is read-only", path.display());
    }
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

    /// Floppy data with sectors whose data is their number, encoded into bits
    fn numbered(floppy_type: FloppyType) -> (FloppySectorData, FloppyBitData) {
        let data: Vec<u8> = (0..floppy_type.get_logical_size())
            .map(|i| (i / 512) as u8)
            .collect();
        let sectors = FloppySectorData::new(&data, "Disk").unwrap();
        let bits = sectors.encode().unwrap();
        (sectors, bits)
    }

    #[test]
    fn a_raw_image_gives_sectors_and_saves_them() {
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
        assert!(file.can_save());

        // Saved from the bits of a drive: decoded
        let (numbered, bits) = numbered(FloppyType::Mac800K);
        file.save(FloppyDataRef::Bits(&bits)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), numbered.data);
    }

    #[test]
    fn a_dc42_image_keeps_its_name_when_saved() {
        let dir = TestDir::new("dc42");
        let path = dir.0.join("disk.dc42");
        let (mut sectors, _) = numbered(FloppyType::Mac400K);
        sectors.title = "Its name".to_owned();
        let header = Dc42Header::new(&sectors, None).unwrap();
        let mut bytes = vec![];
        Diskcopy42::write(&sectors, &header, &mut bytes).unwrap();
        std::fs::write(&path, bytes).unwrap();

        let (_, mut file) = load(&path).unwrap();
        assert_eq!(file.format(), ImageType::DC42);
        assert!(file.can_save());
        let (other, bits) = numbered(FloppyType::Mac800K);
        file.save(FloppyDataRef::Bits(&bits)).unwrap();
        let (data, _) = load(&path).unwrap();
        let FloppyData::Sectors(saved) = data else {
            panic!("Not sectors");
        };
        assert_eq!(saved.title, "Its name");
        assert_eq!(saved.floppy_type, FloppyType::Mac800K);
        assert_eq!(saved.data, other.data);
    }

    #[test]
    fn a_2img_image_keeps_its_header_when_saved() {
        let dir = TestDir::new("2img");
        let path = dir.0.join("disk.2mg");
        let len = FloppyType::Mac800K.get_logical_size();
        let mut bytes = vec![0; 64 + len];
        bytes[0..4].copy_from_slice(b"2IMG");
        bytes[4..8].copy_from_slice(b"Test");
        bytes[0x0C] = TwoImg::FORMAT_PRODOS as u8;
        bytes[0x18] = 64;
        bytes[0x1C..0x20].copy_from_slice(&(len as u32).to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let (_, mut file) = load(&path).unwrap();
        assert_eq!(file.format(), ImageType::TwoImg);
        assert!(file.can_save());
        let (sectors, _) = numbered(FloppyType::Mac800K);
        file.save(FloppyDataRef::Sectors(&sectors)).unwrap();
        let saved = std::fs::read(&path).unwrap();
        assert_eq!(&saved[4..8], b"Test");
        assert_eq!(&saved[64..], &sectors.data[..]);
    }

    #[test]
    fn a_disk_with_a_sector_that_cant_be_read_isnt_saved() {
        let dir = TestDir::new("unreadable");
        let path = dir.0.join("disk.img");
        let (sectors, mut bits) = numbered(FloppyType::Mac400K);
        std::fs::write(&path, &sectors.data).unwrap();
        let (_, mut file) = load(&path).unwrap();
        for i in 2000..2008 {
            let bit = bits.get_track_bit(0, 3, i);
            bits.set_track_bit(0, 3, i, !bit);
        }
        assert!(file.save(FloppyDataRef::Bits(&bits)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), sectors.data);
    }

    #[test]
    fn a_raw_image_isnt_taken_for_a_diskcopy_42_image() {
        let dir = TestDir::new("blocks");
        let path = dir.0.join("disk.po");
        let mut data = vec![0; FloppyType::Mac800K.get_logical_size()];
        // The magic number of a DiskCopy 4.2 header, but no sizes that fit the image
        data[0x52] = 1;
        std::fs::write(&path, &data).unwrap();

        let (floppy, file) = load(&path).unwrap();
        assert_eq!(file.format(), ImageType::Raw);
        let sectors = floppy.into_sectors().unwrap();
        assert_eq!(sectors.data, data);
        assert!(!sectors.write_protected);
    }

    #[test]
    fn a_short_raw_image_loads_only_when_asked_and_grows_when_written() {
        let dir = TestDir::new("short");
        let path = dir.0.join("boot.img");
        std::fs::write(&path, vec![1; 300 * 1024]).unwrap();
        assert!(load(&path).is_err());
        assert!(load_short_image(&path, &[]).is_none());

        let types = [FloppyType::Mfm144M, FloppyType::Mfm720K];
        let (data, mut file) = load_short_image(&path, &types).unwrap();
        let mut sectors = data.into_sectors().unwrap();
        assert_eq!(sectors.floppy_type, FloppyType::Mfm720K);
        // The file keeps its length, until a sector past its end is written
        file.save(FloppyDataRef::Sectors(&sectors)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), 300 * 1024);
        sectors.data[350 * 1024] = 2;
        file.save(FloppyDataRef::Sectors(&sectors)).unwrap();
        let mut grown = vec![1; 300 * 1024];
        grown.resize(350 * 1024 + 512, 0);
        grown[350 * 1024] = 2;
        assert!(std::fs::read(&path).unwrap() == grown);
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
    fn the_extension_picks_the_format_of_a_new_file() {
        let dir = TestDir::new("create");
        let (sectors, bits) = numbered(FloppyType::Mac800K);
        for (name, format) in [
            ("disk.moof", ImageType::MOOF),
            ("disk.DC42", ImageType::DC42),
            ("disk.dsk", ImageType::Raw),
            ("disk.img", ImageType::Raw),
            ("disk.po", ImageType::Raw),
            ("disk.2mg", ImageType::TwoImg),
        ] {
            let path = dir.0.join(name);
            let mut file = create(&path).unwrap();
            assert_eq!(file.format(), format);
            assert!(!path.exists());
            file.save(FloppyDataRef::Bits(&bits)).unwrap();
            let (data, file) = load(&path).unwrap();
            assert_eq!(file.format(), format);
            let saved = match data {
                FloppyData::Sectors(saved) => saved.data,
                FloppyData::Bits(bits) => bits.decode().unwrap().data,
            };
            assert_eq!(saved, sectors.data, "{name}");
        }
        assert!(create(&dir.0.join("disk.woz")).is_err());
        assert_eq!(
            create(&dir.0.join("disk")).unwrap().format(),
            ImageType::MOOF
        );
    }

    #[cfg(feature = "fluxfox")]
    #[test]
    fn a_720k_disk_is_saved_but_not_as_moof() {
        let dir = TestDir::new("720k");
        let (sectors, bits) = numbered(FloppyType::Mfm720K);
        assert_eq!(bits.get_type(), FloppyType::Mfm720K);
        for name in ["disk.dc42", "disk.img"] {
            let path = dir.0.join(name);
            create(&path)
                .unwrap()
                .save(FloppyDataRef::Bits(&bits))
                .unwrap();
            let (FloppyData::Sectors(saved), _) = load(&path).unwrap() else {
                panic!("Not sectors");
            };
            assert_eq!(saved.floppy_type, FloppyType::Mfm720K);
            assert_eq!(saved.data, sectors.data, "{name}");
        }
        // The MOOF reference has no 720K disk type
        let path = dir.0.join("disk.moof");
        let e = create(&path).unwrap().save(FloppyDataRef::Bits(&bits));
        assert!(format!("{:#}", e.unwrap_err()).contains("MOOF has no"));
        assert!(!path.exists());
    }

    #[test]
    fn writeback_needs_a_writable_file_that_doesnt_write_protect_its_disk() {
        let dir = TestDir::new("canwrite");
        let moof = dir.0.join("disk.moof");
        Moof::save_file(
            &FloppyBitData::new(FloppyType::Mac800K, "Disk"),
            &moof.to_string_lossy(),
        )
        .unwrap();
        assert!(can_write_back(&moof));
        // The same with no extension
        let no_extension = dir.0.join("disk");
        std::fs::copy(&moof, &no_extension).unwrap();
        assert!(can_write_back(&no_extension));
        // A file of a format Snow doesn't write
        let woz = dir.0.join("disk.woz");
        std::fs::copy(&moof, &woz).unwrap();
        assert!(!can_write_back(&woz));
        // The Write Protected byte of the INFO chunk
        let mut bytes = std::fs::read(&moof).unwrap();
        bytes[22] = 1;
        let locked = dir.0.join("locked.moof");
        std::fs::write(&locked, &bytes).unwrap();
        assert!(write_protects(&locked));
        assert!(!can_write_back(&locked));
        // A locked 2IMG
        let mut image = TwoImg::make_header();
        image.extend(vec![0; 819200]);
        image[0x10..0x14].copy_from_slice(&(1u32 << 31).to_le_bytes());
        let twoimg = dir.0.join("locked.2mg");
        std::fs::write(&twoimg, &image).unwrap();
        assert!(write_protects(&twoimg));
        assert!(!can_write_back(&twoimg));
        // A file the file system doesn't let Snow write to
        let mut permissions = std::fs::metadata(&moof).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&moof, permissions).unwrap();
        assert!(!can_write_back(&moof));
    }

    #[test]
    fn a_save_doesnt_replace_a_file_snow_may_not_write() {
        let dir = TestDir::new("readonly");
        let path = dir.0.join("disk.moof");
        let mut bits = FloppyBitData::new(FloppyType::Mac800K, "Disk");
        Moof::save_file(&bits, &path.to_string_lossy()).unwrap();
        let (_, mut file) = load(&path).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();

        let bit = !bits.get_track_bit(0, 4, 0);
        bits.set_track_bit(0, 4, 0, bit);
        let e = file.save(FloppyDataRef::Bits(&bits)).unwrap_err();
        assert!(e.to_string().ends_with("is read-only"));
        let (data, _) = load(&path).unwrap();
        assert_eq!(data.into_bits().unwrap().get_track_bit(0, 4, 0), !bit);
    }

    #[test]
    fn a_moof_file_with_no_extension_is_a_format_snow_saves() {
        let dir = TestDir::new("noextension");
        let (_, bits) = numbered(FloppyType::Mac800K);
        let path = dir.0.join("My Disk");
        assert!(!can_save_format(&path));
        create(&path)
            .unwrap()
            .save(FloppyDataRef::Bits(&bits))
            .unwrap();
        assert!(can_save_format(&path));

        // Another file with no extension, and one too short for a signature
        std::fs::write(&path, vec![0; 819200]).unwrap();
        assert!(!can_save_format(&path));
        std::fs::write(&path, b"MOOF").unwrap();
        assert!(!can_save_format(&path));
    }

    #[test]
    fn a_missing_file_isnt_loaded() {
        let dir = TestDir::new("missing");
        assert!(load(&dir.0.join("none.moof")).is_err());
    }
}
