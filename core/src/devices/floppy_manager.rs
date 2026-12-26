//! Floppy disks, and how they go between image files and drives
//!
//! A [`FloppyDisk`] is a disk as the emulator holds it: its floppy data, in the form a drive
//! works on, and what goes with it, such as the image file it came from. A disk has one owner
//! at a time: the drive it is in, or the [`FloppyManager`] while it moves.
//!
//! The [`FloppyManager`] does the file work for the drives: it loads image files into disks,
//! puts disks in drives, and saves their writes to their files. It keeps the disk last ejected
//! from each drive.
//!
//! A disk in a drive is in save states, with its image file (see `image_state`). Its writeback
//! is off after a restore: the file may have changed since the state was saved.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Error, Result, anyhow, bail};
use log::*;
use serde::{Deserialize, Serialize};
use snow_floppy::files::{self, FloppyDataRef, ImageFile, ImageFileState};
use snow_floppy::loaders::{Autodetect, FloppyImageLoader};
use snow_floppy::{Floppy, Floppy525BitData, FloppyBitData, FloppySectorData, FloppyType};

use super::{FloppyFunction, FloppyInfo};

/// A floppy disk: its floppy data `D`, in the form a drive works on, and what goes with it
#[derive(Serialize, Deserialize)]
pub struct FloppyDisk<D> {
    /// The number that names the disk in the requests of the frontend, wherever the disk is
    #[serde(skip, default = "make_disk_id")]
    pub id: u32,
    /// The content of the disk
    pub data: D,
    /// The image file the disk came from, which its writes go back to. None for a disk that has
    /// no file, such as a blank disk.
    #[serde(with = "image_state")]
    pub image: Option<Box<dyn ImageFile>>,
    /// The name of the disk, for the user
    pub title: String,
    /// The drive records nothing on the disk
    pub write_protected: bool,
    /// The disk has writes that aren't saved to a file
    pub dirty: bool,
    /// The writes of the disk go to its image file (see `writeback_due()`)
    #[serde(skip)]
    pub writeback: bool,
    /// The drive wrote to the disk since the floppy manager last looked. A drive sets it with
    /// `dirty`, and reads no clock.
    #[serde(skip)]
    pub written: bool,
    /// When the floppy manager saw the last write that isn't saved yet
    #[serde(skip)]
    pub last_write: Option<Instant>,
}

/// Makes the number of a new disk. A number isn't used twice while Snow runs.
fn make_disk_id() -> u32 {
    static LAST_ID: AtomicU32 = AtomicU32::new(0);
    LAST_ID.fetch_add(1, Ordering::Relaxed) + 1
}

/// The image file of a disk in save states: the state of the object (`ImageFile::state()`),
/// which makes the object again on a restore. serde can't store a path that isn't valid UTF-8: a
/// disk of such a file is saved with no file.
mod image_state {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        image: &Option<Box<dyn ImageFile>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let image = image.as_ref().filter(|image| {
            let valid = image.path().to_str().is_some();
            if !valid {
                warn!(
                    "Floppy: the save state doesn't hold the image file '{}': its path isn't valid \
                     UTF-8",
                    image.path().display()
                );
            }
            valid
        });
        image.map(|image| image.state()).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Box<dyn ImageFile>>, D::Error> {
        let state = Option::<ImageFileState>::deserialize(deserializer)?;
        Ok(state.map(ImageFileState::into_file))
    }
}

/// The title of a blank disk, before its number
const BLANK_TITLE: &str = "Blank disk ";

/// How long after the last write a writeback is due, if the drive doesn't stop first
pub const WRITEBACK_DELAY: Duration = Duration::from_secs(1);

impl<D> FloppyDisk<D> {
    /// A disk with no writes, and writeback off
    pub fn new(
        data: D,
        image: Option<Box<dyn ImageFile>>,
        title: String,
        write_protected: bool,
    ) -> Self {
        Self {
            id: make_disk_id(),
            data,
            image,
            title,
            write_protected,
            dirty: false,
            writeback: false,
            written: false,
            last_write: None,
        }
    }

    /// The writes of the disk are due to go to its image file: its writeback is on, it has
    /// writes, and its drive stopped (`stopped`) or `WRITEBACK_DELAY` passed since the last
    /// write, whichever comes first; or `force` asks for it at once. A due writeback is tried
    /// once: after a failed save, the next is due at the next write or stop. Called by the
    /// floppy manager after each batch of instructions, and while the machine is paused.
    pub fn writeback_due(&mut self, stopped: bool, force: bool) -> bool {
        if std::mem::take(&mut self.written) {
            self.last_write = Some(Instant::now());
        }
        if !self.writeback || !self.dirty {
            return false;
        }
        let waited = self
            .last_write
            .is_some_and(|time| time.elapsed() >= WRITEBACK_DELAY);
        if !(force || stopped || waited) {
            return false;
        }
        self.last_write = None;
        true
    }

    /// The path of the image file of the disk, if it has one
    pub fn image_path(&self) -> Option<PathBuf> {
        self.image.as_ref().map(|image| image.path().to_path_buf())
    }

    /// The image file of the disk is the file `path`, links followed
    pub fn uses_image(&self, path: &Path) -> bool {
        self.image
            .as_ref()
            .is_some_and(|image| follow_links(image.path()) == follow_links(path))
    }

    /// Writeback can be turned on: the disk has an image file that Snow can save to, and isn't
    /// write-protected. A write-protected disk has no writes, and its file must stay as it is.
    pub fn can_write_back(&self) -> bool {
        !self.write_protected && self.image.as_ref().is_some_and(|image| image.can_save())
    }

    /// The disk with the data `data` in place of its own, and all that goes with it: its number,
    /// image file, title, write-protect, writes and writeback setting
    fn with_data<E>(self, data: E) -> FloppyDisk<E> {
        FloppyDisk {
            id: self.id,
            data,
            image: self.image,
            title: self.title,
            write_protected: self.write_protected,
            dirty: self.dirty,
            writeback: self.writeback,
            written: self.written,
            last_write: self.last_write,
        }
    }
}

impl FloppyDisk<FloppyBitData> {
    /// A disk of the bits `data`. It is write-protected if `write_protected` asks for it, or if
    /// the data says so.
    pub fn bits(
        data: FloppyBitData,
        image: Option<Box<dyn ImageFile>>,
        write_protected: bool,
    ) -> Self {
        let title = data.get_title().to_owned();
        let write_protected = write_protected || data.get_write_protect();
        Self::new(data, image, title, write_protected)
    }

    /// The user can remove the write-protect of the disk: it is write-protected, and has no flux
    /// tracks, which Snow can't write
    pub fn write_protect_removable(&self) -> bool {
        self.write_protected && !self.data.has_flux_tracks()
    }
}

impl FloppyDisk<FloppySectorData> {
    /// A disk of the sectors `data`. It is write-protected if `write_protected` asks for it, or
    /// if the data says so.
    pub fn sectors(
        data: FloppySectorData,
        image: Option<Box<dyn ImageFile>>,
        write_protected: bool,
    ) -> Self {
        let title = data.title.clone();
        let write_protected = write_protected || data.write_protected;
        Self::new(data, image, title, write_protected)
    }

    /// The user can remove the write-protect of the disk: it is write-protected
    pub fn write_protect_removable(&self) -> bool {
        self.write_protected
    }
}

/// Runs `$body` on the disk of `$value`, an `AnyFloppyDisk` or a `FloppyDiskMut`, whatever its
/// form: `$disk` names the disk in `$body`. The body is compiled once for each form.
macro_rules! with_disk {
    ($value:expr, $disk:ident => $body:expr) => {
        match $value {
            Self::Bits($disk) => $body,
            Self::Sectors($disk) => $body,
            Self::Bits525($disk) => $body,
        }
    };
}

/// A floppy disk in any form, as it moves between the manager and a drive. A drive holds a
/// disk of its own form.
pub enum AnyFloppyDisk {
    /// A disk of bits, for a Mac drive
    Bits(Box<FloppyDisk<FloppyBitData>>),
    /// A disk of sectors, for a drive that reads blocks
    Sectors(Box<FloppyDisk<FloppySectorData>>),
    /// A 5.25" disk of bits, for a 5.25" drive
    Bits525(Box<FloppyDisk<Floppy525BitData>>),
}

impl AnyFloppyDisk {
    pub fn id(&self) -> u32 {
        with_disk!(self, disk => disk.id)
    }

    pub fn title(&self) -> &str {
        with_disk!(self, disk => &disk.title)
    }

    pub fn dirty(&self) -> bool {
        with_disk!(self, disk => disk.dirty)
    }

    pub fn can_write_back(&self) -> bool {
        with_disk!(self, disk => disk.can_write_back())
    }

    /// The image file of the disk, if it has one
    pub fn image(&self) -> Option<&dyn ImageFile> {
        with_disk!(self, disk => disk.image.as_deref())
    }

    /// The image file of the disk is the file `path`, links followed
    pub fn uses_image(&self, path: &Path) -> bool {
        with_disk!(self, disk => disk.uses_image(path))
    }

    /// The form of the data of the disk
    pub fn form(&self) -> FloppyForm {
        match self {
            Self::Bits(_) => FloppyForm::Bits,
            Self::Sectors(_) => FloppyForm::Sectors,
            Self::Bits525(_) => FloppyForm::Bits525,
        }
    }

    /// Converts the disk to the form `form` of the drive it goes in: bits are decoded into
    /// sectors, sectors are encoded into bits. All that goes with the data goes with it. A disk
    /// that can't be converted comes back with the error: a disk of bits on which a sector
    /// can't be read, such as a copy-protected disk, or a disk of a size the drive doesn't take.
    pub fn convert_for_drive(self, form: FloppyForm) -> Result<Self, (Self, Error)> {
        match (self, form) {
            (Self::Bits(disk), FloppyForm::Sectors) => match disk.data.decode() {
                Ok(sectors) => Ok(Self::Sectors(Box::new(disk.with_data(sectors)))),
                Err(e) => Err((Self::Bits(disk), e)),
            },
            (Self::Sectors(disk), FloppyForm::Bits) => match disk.data.encode() {
                Ok(bits) => Ok(Self::Bits(Box::new(disk.with_data(bits)))),
                Err(e) => Err((Self::Sectors(disk), e)),
            },
            (disk, form) if disk.form() == form => Ok(disk),
            (disk, form) => {
                let e = anyhow!(
                    "Incompatible disk for the drive: got a {} disk, want a {} disk",
                    disk.form().disk_size(),
                    form.disk_size()
                );
                Err((disk, e))
            }
        }
    }

    /// The disk, to look at or change what goes with it
    pub fn as_mut(&mut self) -> FloppyDiskMut<'_> {
        match self {
            Self::Bits(disk) => FloppyDiskMut::Bits(disk),
            Self::Sectors(disk) => FloppyDiskMut::Sectors(disk),
            Self::Bits525(disk) => FloppyDiskMut::Bits525(disk),
        }
    }
}

/// A floppy disk in any form, lent by the drive that holds it
pub enum FloppyDiskMut<'a> {
    /// A disk of bits, in a Mac drive
    Bits(&'a mut FloppyDisk<FloppyBitData>),
    /// A disk of sectors, in a drive that reads blocks
    Sectors(&'a mut FloppyDisk<FloppySectorData>),
    /// A 5.25" disk of bits, in a 5.25" drive
    Bits525(&'a mut FloppyDisk<Floppy525BitData>),
}

impl FloppyDiskMut<'_> {
    pub fn id(&self) -> u32 {
        with_disk!(self, disk => disk.id)
    }

    pub fn title(&self) -> &str {
        with_disk!(self, disk => &disk.title)
    }

    pub fn dirty(&self) -> bool {
        with_disk!(self, disk => disk.dirty)
    }

    pub fn write_protected(&self) -> bool {
        with_disk!(self, disk => disk.write_protected)
    }

    pub fn writeback(&self) -> bool {
        with_disk!(self, disk => disk.writeback)
    }

    pub fn can_write_back(&self) -> bool {
        with_disk!(self, disk => disk.can_write_back())
    }

    /// Turns the writeback of the disk on or off. A disk that is write-protected, or whose image
    /// can't be written back, is left without writeback, and the result says why.
    pub fn set_writeback(&mut self, enabled: bool) -> Result<()> {
        with_disk!(self, disk => disk.writeback = false);
        if !enabled {
            return Ok(());
        }
        if self.write_protected() {
            bail!("Writeback unavailable: the disk is write-protected");
        }
        if !self.can_write_back() {
            bail!("Writeback unavailable: image was not loaded from a writeback-capable file");
        }
        // The writes the disk already has are due too, after `WRITEBACK_DELAY`
        with_disk!(self, disk => {
            disk.writeback = true;
            disk.written = true;
        });
        Ok(())
    }

    /// See `FloppyDisk::write_protect_removable()`. A 5.25" disk keeps its write-protect: the
    /// 5.25" drive doesn't write.
    pub fn write_protect_removable(&self) -> bool {
        match self {
            Self::Bits(disk) => disk.write_protect_removable(),
            Self::Sectors(disk) => disk.write_protect_removable(),
            Self::Bits525(_) => false,
        }
    }

    /// Removes the write-protect of the disk, so the drive records what the guest writes to it,
    /// as when the user slides the tab of a real disk. Its writeback stays off. Refused for a
    /// disk whose write-protect can't be removed.
    pub fn remove_write_protect(&mut self) -> Result<()> {
        if !self.write_protected() {
            return Ok(());
        }
        if !self.write_protect_removable() {
            bail!(
                "'{}' stays write-protected: Snow can't write to it",
                self.title()
            );
        }
        with_disk!(self, disk => disk.write_protected = false);
        Ok(())
    }

    /// See `FloppyDisk::writeback_due()`
    pub fn writeback_due(&mut self, stopped: bool, force: bool) -> bool {
        with_disk!(self, disk => disk.writeback_due(stopped, force))
    }

    /// The image file of the disk, if it has one
    pub fn image(&self) -> Option<&dyn ImageFile> {
        with_disk!(self, disk => disk.image.as_deref())
    }

    /// The image file of the disk is the file `path`, links followed
    pub fn uses_image(&self, path: &Path) -> bool {
        with_disk!(self, disk => disk.uses_image(path))
    }

    /// The parts of the disk a save works on. A 5.25" disk is never saved.
    fn borrow_save_parts(&mut self) -> Result<SaveParts<'_>> {
        Ok(match self {
            Self::Bits(disk) => SaveParts {
                image: &mut disk.image,
                data: FloppyDataRef::Bits(&disk.data),
                dirty: &mut disk.dirty,
            },
            Self::Sectors(disk) => SaveParts {
                image: &mut disk.image,
                data: FloppyDataRef::Sectors(&disk.data),
                dirty: &mut disk.dirty,
            },
            Self::Bits525(_) => bail!("Snow doesn't write 5.25\" images"),
        })
    }

    /// Saves the disk to its image file. Its writes are then saved.
    pub fn save_to_image(&mut self) -> Result<()> {
        let parts = self.borrow_save_parts()?;
        parts
            .image
            .as_mut()
            .context("The disk has no image file")?
            .save(parts.data)?;
        *parts.dirty = false;
        Ok(())
    }

    /// Saves the disk to a new image file `path`, of the format its extension names (see
    /// `files::create()`), which becomes the image file of the disk: its writes are then saved,
    /// and the later ones, and its writebacks, go to the new file. The file it had stays as it
    /// was. A disk with no image file, such as a blank disk, takes the name of the file as its
    /// title, which the file holds too.
    ///
    /// Saved to its own file, the disk is written back to it, which keeps the rest of the file,
    /// such as the name and trailer of a DiskCopy 4.2 file. A write-protected disk is refused: it
    /// has no writes, and its file must stay as it is.
    pub fn save_as(&mut self, path: &Path) -> Result<()> {
        if self.uses_image(path) {
            if self.write_protected() {
                bail!("The disk is write-protected");
            }
            return self.save_to_image();
        }
        let mut file = files::create(path)?;
        let title = self.title().to_owned();
        let had_file = self.image().is_some();
        if !had_file {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.set_title(&name);
        }
        let saved = self.borrow_save_parts().and_then(|parts| {
            file.save(parts.data)?;
            *parts.image = Some(file);
            *parts.dirty = false;
            Ok(())
        });
        // A disk that isn't saved keeps its title
        if saved.is_err() && !had_file {
            self.set_title(&title);
        }
        saved
    }

    /// Saves a copy of the disk to a new image file `path`, of the format its extension names
    /// (see `files::create()`). The disk keeps its own file, and its writes. The file of the
    /// disk itself is refused: a copy there would leave the disk with writes the file holds.
    pub fn save_copy(&mut self, path: &Path) -> Result<()> {
        if self.uses_image(path) {
            bail!("This is the image of the disk");
        }
        let mut file = files::create(path)?;
        file.save(self.borrow_save_parts()?.data)
    }

    /// Takes the image file away from the disk, which then has no file, and no writeback
    fn drop_image(&mut self) {
        with_disk!(self, disk => {
            disk.image = None;
            disk.writeback = false;
        });
    }

    /// Names the disk `title`, and its data, which a saved image holds
    fn set_title(&mut self, title: &str) {
        match self {
            Self::Bits(disk) => disk.data.set_title(title),
            Self::Sectors(disk) => disk.data.title = title.to_owned(),
            Self::Bits525(_) => {}
        }
        with_disk!(self, disk => disk.title = title.to_owned());
    }
}

/// The parts of a disk a save works on, borrowed together
struct SaveParts<'a> {
    /// The image file of the disk, if it has one
    image: &'a mut Option<Box<dyn ImageFile>>,
    /// The floppy data of the disk
    data: FloppyDataRef<'a>,
    /// The disk has writes that aren't saved
    dirty: &'a mut bool,
}

/// The form of floppy data a drive works on
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloppyForm {
    /// The bits of the tracks (`FloppyBitData`), for a drive that reads and writes them one by
    /// one, such as a Mac drive
    Bits,
    /// The data of the sectors (`FloppySectorData`), for a drive that reads and writes blocks,
    /// such as the UniDisk 3.5
    Sectors,
    /// The bits of the tracks of a 5.25" disk (`Floppy525BitData`), for a 5.25" drive
    Bits525,
}

impl FloppyForm {
    /// The size of the disks of this form, for messages
    pub const fn disk_size(self) -> &'static str {
        match self {
            Self::Bits | Self::Sectors => "3.5\"",
            Self::Bits525 => "5.25\"",
        }
    }
}

/// What a drive did since it was last asked, which decides when its disk is written back
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FloppyActivity {
    /// The motor of the drive stopped
    pub stopped: bool,
}

/// What a drive may do with the disk of an image file it loads
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FloppyAccessMode {
    /// The drive records nothing on the disk
    WriteProtected,
    /// The drive writes to the disk, and the writes stay in the emulator
    NoWriteback,
    /// The drive writes to the disk, and the writes go back to its image file
    Writeback,
}

impl FloppyAccessMode {
    /// The mode of a load that only says whether the disk is write-protected
    pub fn from_read_only(read_only: bool) -> Self {
        if read_only {
            Self::WriteProtected
        } else {
            Self::NoWriteback
        }
    }
}

/// A disk the floppy manager keeps for its writes, in the kept list or as the last ejected disk
/// of a drive, as the frontend lists it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptFloppy {
    /// The number that names the disk in the requests of the frontend
    pub id: u32,
    /// The title of the disk
    pub title: String,
    /// The image file of the disk, None for a disk with no file, such as a blank disk
    pub path: Option<PathBuf>,
    /// Snow can write the disk to its image file
    pub can_write: bool,
}

/// Where the floppy manager holds a disk with writes that aren't saved, out of its drive
enum KeptAt {
    /// In the kept list, at this index
    List(usize),
    /// As the last ejected disk of the drive in this bus and slot
    LastEjected((String, String)),
}

/// Does the file work for the floppy drives: loads image files into disks, puts disks in
/// drives, and writes their writes back to their files
#[derive(Default)]
pub struct FloppyManager {
    /// The disk last ejected from each drive, by the ids of its bus and of its slot
    last_ejected: HashMap<(String, String), AnyFloppyDisk>,
    /// The disks with writes that aren't saved, out of their drives and pushed out of the last
    /// ejected slot of their drive by a later eject. Loading the file of one inserts it.
    kept: Vec<AnyFloppyDisk>,
    /// The blank disks made so far, which number the next
    blanks: u32,
}

impl FloppyManager {
    /// Puts the disk of the image file `path` in a drive, with the access `mode`. `in_use` lists
    /// the image files of the disks in the other drives: a disk of one of them is refused (see
    /// `check_in_use()`). A refused load leaves the drive as it was. A disk whose image can't be
    /// written back goes in without writeback, with an error that says so.
    ///
    /// If the manager holds a disk of the file with writes that aren't saved, that disk goes in
    /// the drive with its writes, and the file isn't read (see `insert_kept()`). It goes in
    /// without writeback, so the file isn't changed: with writeback asked for, with an error that
    /// says so. A disk of the file it holds with no such writes is dropped: the file holds all of
    /// it.
    ///
    /// If the disk in the drive is of the file already, its writes go to the file first if its
    /// writeback is on, and the disk read from the file replaces it. With writes that aren't
    /// saved, it stays in the drive, and the file isn't read.
    pub fn load(
        &mut self,
        info: &FloppyInfo,
        drive: &mut dyn FloppyFunction,
        path: &Path,
        mode: FloppyAccessMode,
        in_use: &[PathBuf],
    ) -> Result<()> {
        let reload = Self::write_back_for_reload(drive, path)?;
        if let Some(at) = self.find_kept(path) {
            let writeback = mode == FloppyAccessMode::Writeback;
            let mode = if writeback {
                FloppyAccessMode::NoWriteback
            } else {
                mode
            };
            self.insert_kept(info, drive, at, mode, in_use)?;
            if writeback {
                bail!("Writeback unavailable: the disk went in with writes that aren't saved");
            }
            return Ok(());
        }
        let write_protected = mode == FloppyAccessMode::WriteProtected;
        let cannot_load = |e: Error| anyhow!("Cannot load image '{}': {:?}", path.display(), e);
        let mut disk = match info.form {
            FloppyForm::Bits => {
                let (data, image) = files::load(path).map_err(cannot_load)?;
                let bits = data.into_bits().map_err(cannot_load)?;
                AnyFloppyDisk::Bits(Box::new(FloppyDisk::bits(
                    bits,
                    Some(image),
                    write_protected,
                )))
            }
            FloppyForm::Sectors => {
                let (data, image) = files::load(path)
                    .or_else(|e| files::load_short_image(path, info.short_images).ok_or(e))
                    .map_err(cannot_load)?;
                let sectors = data.into_sectors().map_err(cannot_load)?;
                AnyFloppyDisk::Sectors(Box::new(FloppyDisk::sectors(
                    sectors,
                    Some(image),
                    write_protected,
                )))
            }
            FloppyForm::Bits525 => {
                let (data, image) = files::load_525(path).map_err(cannot_load)?;
                let title = image
                    .path()
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                // The drive never writes
                AnyFloppyDisk::Bits525(Box::new(FloppyDisk::new(data, Some(image), title, true)))
            }
        };
        Self::check_in_use(path, in_use)?;
        // A refused writeback is reported once the disk is in
        let writeback = disk
            .as_mut()
            .set_writeback(mode == FloppyAccessMode::Writeback);
        self.insert(drive, disk)?;
        if reload {
            // The disk it replaced, which the file holds all of
            drive.take_ejected();
        }
        self.release_file(path, None);
        writeback
    }

    /// Writes the disk in a drive back to its image file if that is the file `path`, which a
    /// load is about to read, and its writeback is on. Refuses the load if the disk still has
    /// writes that aren't saved. True if the disk is of the file.
    fn write_back_for_reload(drive: &mut dyn FloppyFunction, path: &Path) -> Result<bool> {
        let Some(mut disk) = drive.disk_mut() else {
            return Ok(false);
        };
        if !disk.uses_image(path) {
            return Ok(false);
        }
        if disk.writeback_due(false, true) {
            Self::write_back_disk(&mut disk)?;
        }
        if disk.dirty() {
            bail!(
                "'{}' is in the drive, with writes that aren't saved",
                disk.title()
            );
        }
        Ok(true)
    }

    /// Refuses the image file `path` if a disk in a drive uses it: `in_use` lists their files. If
    /// it were loaded in another drive, each drive would have its own copy of the disk: the writes
    /// to one would be lost when the other is written back, and the other wouldn't see them. If
    /// another disk were saved to it, the disk in the drive would overwrite the save with its
    /// writes.
    fn check_in_use(path: &Path, in_use: &[PathBuf]) -> Result<()> {
        let path = follow_links(path);
        if in_use.iter().any(|other| follow_links(other) == path) {
            bail!("This image is already in a drive");
        }
        Ok(())
    }

    /// Lets go of the disks the manager holds of the image file `path`, which a save, a
    /// load or a restored save state just gave to another disk, but the disk numbered `except`,
    /// if any: a disk with no writes that aren't saved is dropped, and a disk with writes loses
    /// its file. It keeps its writes, to be saved to another file.
    pub fn release_file(&mut self, path: &Path, except: Option<u32>) {
        let release = |disk: &mut AnyFloppyDisk| {
            if Some(disk.id()) == except || !disk.uses_image(path) {
                return true;
            }
            if !disk.dirty() {
                return false;
            }
            info!("Floppy: '{}' loses its file to another disk", disk.title());
            disk.as_mut().drop_image();
            true
        };
        self.kept.retain_mut(release);
        self.last_ejected.retain(|_, disk| release(disk));
    }

    /// The disk of the image file `path` that has writes that aren't saved, out of its drive:
    /// in the kept list, or the last ejected disk of a drive
    fn find_kept(&self, path: &Path) -> Option<KeptAt> {
        let of_path = |disk: &AnyFloppyDisk| disk.dirty() && disk.uses_image(path);
        if let Some(index) = self.kept.iter().position(of_path) {
            return Some(KeptAt::List(index));
        }
        self.last_ejected
            .iter()
            .find(|(_, disk)| of_path(disk))
            .map(|(key, _)| KeptAt::LastEjected(key.clone()))
    }

    /// Takes the disk at `at` out of the manager
    fn take_kept(&mut self, at: &KeptAt) -> AnyFloppyDisk {
        match at {
            KeptAt::List(index) => self.kept.remove(*index),
            KeptAt::LastEjected(key) => self.last_ejected.remove(key).unwrap(),
        }
    }

    /// The disk at `at`
    fn get_kept_disk(&mut self, at: &KeptAt) -> &mut AnyFloppyDisk {
        match at {
            KeptAt::List(index) => &mut self.kept[*index],
            KeptAt::LastEjected(key) => self.last_ejected.get_mut(key).unwrap(),
        }
    }

    /// Puts a disk taken out with `take_kept()` back where it was
    fn put_back(&mut self, at: KeptAt, disk: AnyFloppyDisk) {
        match at {
            KeptAt::List(index) => self.kept.insert(index, disk),
            KeptAt::LastEjected(key) => {
                self.last_ejected.insert(key, disk);
            }
        }
    }

    /// Puts the disk at `at`, which has writes that aren't saved, in a drive, converted to the
    /// form the drive takes, with the access `mode`. It is refused write-protected: a
    /// write-protected disk is never written back to its file, so its writes would be stuck.
    /// A disk refused for that, or because its file is in another drive, stays where it was, as
    /// it was. A disk the drive itself refuses goes back in the form of that drive: it is
    /// converted again when another drive needs it.
    fn insert_kept(
        &mut self,
        info: &FloppyInfo,
        drive: &mut dyn FloppyFunction,
        at: KeptAt,
        mode: FloppyAccessMode,
        in_use: &[PathBuf],
    ) -> Result<()> {
        let disk = self.take_kept(&at);
        let refused = if mode == FloppyAccessMode::WriteProtected {
            Err(anyhow!(
                "'{}' has writes that aren't saved: load it writable to get them back",
                disk.title()
            ))
        } else {
            disk.image()
                .map_or(Ok(()), |image| Self::check_in_use(image.path(), in_use))
        };
        if let Err(e) = refused {
            self.put_back(at, disk);
            return Err(e);
        }
        let result = disk
            .convert_for_drive(info.form)
            .and_then(|disk| drive.insert(disk));
        if let Err((disk, e)) = result {
            self.put_back(at, disk);
            return Err(e);
        }
        // Its writeback once the drive holds it: a refused disk keeps its own
        let mut disk = drive.disk_mut().context("The drive holds no disk")?;
        disk.set_writeback(mode == FloppyAccessMode::Writeback)
    }

    /// Keeps `disk`, pushed out of the last ejected slot of its drive, if it has writes that
    /// aren't saved
    fn keep(&mut self, disk: AnyFloppyDisk) {
        if disk.dirty() {
            info!("Floppy: keeping the writes of '{}'", disk.title());
            self.kept.push(disk);
        }
    }

    /// The disks with writes that aren't saved, out of their drives, for the frontend to list:
    /// the kept list, and the last ejected disks of the drives, in the order they were made
    pub fn kept(&self) -> Vec<KeptFloppy> {
        let last_ejected = self.last_ejected.values().filter(|disk| disk.dirty());
        let mut list: Vec<KeptFloppy> = self
            .kept
            .iter()
            .chain(last_ejected)
            .map(|disk| KeptFloppy {
                id: disk.id(),
                title: disk.title().to_owned(),
                path: disk.image().map(|image| image.path().to_path_buf()),
                can_write: disk.can_write_back(),
            })
            .collect();
        list.sort_by_key(|kept| kept.id);
        list
    }

    /// Where the disk numbered `id` is held: a kept disk, or the last ejected disk of a drive
    fn find_kept_by_id(&self, id: u32) -> Result<KeptAt> {
        if let Some(index) = self.kept.iter().position(|disk| disk.id() == id) {
            return Ok(KeptAt::List(index));
        }
        self.last_ejected
            .iter()
            .find(|(_, disk)| disk.id() == id)
            .map(|(key, _)| KeptAt::LastEjected(key.clone()))
            .context("The disk is gone")
    }

    /// Puts the kept disk numbered `id` in a drive, with the access `mode` (see
    /// `insert_kept()`)
    pub fn insert_kept_disk(
        &mut self,
        info: &FloppyInfo,
        drive: &mut dyn FloppyFunction,
        id: u32,
        mode: FloppyAccessMode,
        in_use: &[PathBuf],
    ) -> Result<()> {
        let at = self.find_kept_by_id(id)?;
        self.insert_kept(info, drive, at, mode, in_use)
    }

    /// Writes the kept disk numbered `id` to its image file. Its writes are then saved: the
    /// manager no longer keeps it in the kept list. A last ejected disk stays the last ejected
    /// disk of its drive. `in_use` lists the image files of the disks in the drives: one of
    /// them is refused (see `check_in_use()`).
    pub fn write_kept(&mut self, id: u32, in_use: &[PathBuf]) -> Result<()> {
        let at = self.find_kept_by_id(id)?;
        let disk = self.get_kept_disk(&at);
        if let Some(image) = disk.image() {
            Self::check_in_use(image.path(), in_use)?;
        }
        disk.as_mut().save_to_image()?;
        if let KeptAt::List(index) = at {
            self.kept.remove(index);
        }
        Ok(())
    }

    /// Saves the disk numbered `id`, a kept disk or the last ejected disk of a drive, to a new
    /// image file `path`. With `copy`, a disk that has a file keeps its file and its writes (see
    /// `FloppyDiskMut::save_copy()`). Without it, or for a disk with no file, the disk becomes
    /// that of the new file (see `save_as()`): its writes are then saved, and the manager no
    /// longer keeps it in the kept list. `in_use` lists the image files of the disks in the
    /// drives: one of them is refused (see `check_in_use()`).
    pub fn save_kept(
        &mut self,
        id: u32,
        path: &Path,
        copy: bool,
        in_use: &[PathBuf],
    ) -> Result<()> {
        Self::check_in_use(path, in_use)?;
        let at = self.find_kept_by_id(id)?;
        let disk = self.get_kept_disk(&at);
        if copy && disk.image().is_some() {
            disk.as_mut().save_copy(path)?;
        } else {
            disk.as_mut().save_as(path)?;
        }
        if !disk.dirty()
            && let KeptAt::List(index) = at
        {
            self.kept.remove(index);
        }
        self.release_file(path, Some(id));
        Ok(())
    }

    /// Drops the kept disk numbered `id`, and its writes
    pub fn forget_kept(&mut self, id: u32) {
        self.kept.retain(|disk| disk.id() != id);
        self.last_ejected.retain(|_, disk| disk.id() != id);
    }

    /// Drops every kept disk, and its writes: the last ejected disks with writes too
    pub fn forget_all_kept(&mut self) {
        self.kept.clear();
        self.last_ejected.retain(|_, disk| !disk.dirty());
    }

    /// Puts a disk in a drive. A disk already there is ejected first.
    pub fn insert(&mut self, drive: &mut dyn FloppyFunction, disk: AnyFloppyDisk) -> Result<()> {
        drive.insert(disk).map_err(|(_, e)| e)
    }

    /// Puts a blank disk of the type `floppy_type` in a drive, titled "Blank disk" and its
    /// number, from 1, so that two blank disks are told apart. The disk has no file.
    pub fn insert_blank(
        &mut self,
        info: &FloppyInfo,
        drive: &mut dyn FloppyFunction,
        floppy_type: FloppyType,
    ) -> Result<()> {
        if !info.blank_formats.contains(&floppy_type) {
            bail!("This drive takes no blank {} disk", floppy_type);
        }
        self.blanks += 1;
        let title = format!("{}{}", BLANK_TITLE, self.blanks);
        let disk = if info.form == FloppyForm::Sectors {
            // Sectors can't be unformatted: they read as zeros
            let zeros = vec![0; floppy_type.get_logical_size()];
            let sectors = FloppySectorData::new(&zeros, &title)?;
            AnyFloppyDisk::Sectors(Box::new(FloppyDisk::sectors(sectors, None, false)))
        } else {
            let bits = FloppyBitData::new(floppy_type, &title);
            Self::make_bits_disk(info, bits, None, false)?
        };
        self.insert(drive, disk)
    }

    /// Counts a disk of the title `title`, in a drive of a restored save state: the next blank
    /// disk is numbered past a blank disk it numbered
    pub fn count_restored_blank(&mut self, title: &str) {
        if let Some(number) = title
            .strip_prefix(BLANK_TITLE)
            .and_then(|n| n.parse::<u32>().ok())
        {
            self.blanks = self.blanks.max(number);
        }
    }

    /// Puts the disk of an image that isn't a file in a drive, such as a disk built into the
    /// frontend. The disk has no file.
    pub fn load_bytes(
        &mut self,
        info: &FloppyInfo,
        drive: &mut dyn FloppyFunction,
        bytes: &[u8],
        write_protected: bool,
    ) -> Result<()> {
        let bits = Autodetect::load(bytes, None)?;
        self.insert(
            drive,
            Self::make_bits_disk(info, bits, None, write_protected)?,
        )
    }

    /// A disk of bits, for a drive that takes one
    fn make_bits_disk(
        info: &FloppyInfo,
        bits: FloppyBitData,
        image: Option<Box<dyn ImageFile>>,
        write_protected: bool,
    ) -> Result<AnyFloppyDisk> {
        if info.form != FloppyForm::Bits {
            bail!("This drive takes no disk from memory");
        }
        Ok(AnyFloppyDisk::Bits(Box::new(FloppyDisk::bits(
            bits,
            image,
            write_protected,
        ))))
    }

    /// Writes the disk in a drive to its image file, whatever its writeback setting
    pub fn write(&mut self, drive: &mut dyn FloppyFunction) -> Result<()> {
        let mut disk = drive.disk_mut().context("No disk in the drive")?;
        disk.save_to_image()
    }

    /// Saves the disk in a drive to a new image file `path` (see `FloppyDiskMut::save_as()`).
    /// `in_use` lists the image files of the disks in the other drives: one of them is refused (see
    /// `check_in_use()`). The manager lets go of a disk of the file it holds (see
    /// `release_file()`).
    pub fn save_as(
        &mut self,
        drive: &mut dyn FloppyFunction,
        path: &Path,
        in_use: &[PathBuf],
    ) -> Result<()> {
        Self::check_in_use(path, in_use)?;
        let mut disk = drive.disk_mut().context("No disk in the drive")?;
        disk.save_as(path)?;
        self.release_file(path, None);
        Ok(())
    }

    /// Saves a copy of the disk in a drive to a new image file `path` (see
    /// `FloppyDiskMut::save_copy()`), as `save_as()` does
    pub fn save_copy(
        &mut self,
        drive: &mut dyn FloppyFunction,
        path: &Path,
        in_use: &[PathBuf],
    ) -> Result<()> {
        Self::check_in_use(path, in_use)?;
        let mut disk = drive.disk_mut().context("No disk in the drive")?;
        disk.save_copy(path)?;
        self.release_file(path, None);
        Ok(())
    }

    /// Writes the disk in a drive back to its image file, if a writeback is due
    /// (`FloppyDisk::writeback_due()`). Called after each batch of instructions, while the
    /// machine is paused and, with `force`, at quit.
    pub fn write_back(&mut self, drive: &mut dyn FloppyFunction, force: bool) -> Result<()> {
        let stopped = drive.take_activity().stopped;
        let Some(mut disk) = drive.disk_mut() else {
            return Ok(());
        };
        if !disk.writeback_due(stopped, force) {
            return Ok(());
        }
        Self::write_back_disk(&mut disk)
    }

    /// Takes the disk the guest or the user ejected from the drive in a slot since the last
    /// call, and keeps it as the drive's last ejected disk. Its writes go to its image file
    /// first, if its writeback is on. Gives the title of the disk, and the result of the save:
    /// the disk is kept all the same.
    pub fn take_ejected(
        &mut self,
        bus: &str,
        slot: &str,
        drive: &mut dyn FloppyFunction,
    ) -> Option<(String, Result<()>)> {
        let mut disk = drive.take_ejected()?;
        let mut disk_mut = disk.as_mut();
        // A disk that leaves its drive is written back at once
        let saved = if disk_mut.writeback_due(false, true) {
            Self::write_back_disk(&mut disk_mut)
        } else {
            Ok(())
        };
        let title = disk.title().to_owned();
        if let Some(pushed_out) = self
            .last_ejected
            .insert((bus.to_owned(), slot.to_owned()), disk)
        {
            self.keep(pushed_out);
        }
        Some((title, saved))
    }

    /// The number of the disk last ejected from the drive in a slot, if the manager holds it
    pub fn find_last_ejected(&self, bus: &str, slot: &str) -> Option<u32> {
        self.last_ejected
            .get(&(bus.to_owned(), slot.to_owned()))
            .map(AnyFloppyDisk::id)
    }

    /// Puts the disk last ejected from the drive in a slot back in it. Another drive that refused
    /// the disk may have left it converted to its form: it is converted back. `in_use` lists the
    /// image files of the disks in the other drives, as for `load()`.
    pub fn reinsert(
        &mut self,
        info: &FloppyInfo,
        bus: &str,
        slot: &str,
        drive: &mut dyn FloppyFunction,
        in_use: &[PathBuf],
    ) -> Result<()> {
        let key = (bus.to_owned(), slot.to_owned());
        let disk = self
            .last_ejected
            .remove(&key)
            .context("No disk was ejected from this drive")?;
        let checked = disk
            .image()
            .map_or(Ok(()), |image| Self::check_in_use(image.path(), in_use));
        if let Err(e) = checked {
            self.last_ejected.insert(key, disk);
            return Err(e);
        }
        disk.convert_for_drive(info.form)
            .and_then(|disk| drive.insert(disk))
            .map_err(|(disk, e)| {
                self.last_ejected.insert(key, disk);
                e
            })
    }

    fn write_back_disk(disk: &mut FloppyDiskMut) -> Result<()> {
        let name = disk
            .image()
            .and_then(|image| image.path().file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        disk.save_to_image()
            .with_context(|| format!("writeback to '{}' failed", name))?;
        info!("Floppy: writeback saved '{}'", name);
        Ok(())
    }
}

/// The path `path` names, with its links followed, to compare two paths of one file. A path
/// that can't be followed stays as it is.
pub fn follow_links(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
