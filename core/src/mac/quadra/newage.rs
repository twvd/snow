//! Apple New Age floppy controller of the Quadra 840AV
//!
//! An 82077-style controller: a command goes in through the FIFO, byte by
//! byte, and its result comes out the same way, while the main status register
//! tells which way the FIFO goes. Apple added commands for the control lines of
//! the Sony drive and for GCR disks, whose sectors it moves already decoded.
//! The data goes through the PSC's DMA.
//!
//! The registers are every $40, on byte lane 1. The Mac OS driver uses only two:
//! the main status register at +$101 (the data rate when written) and the FIFO
//! at +$141.
//!
//! The same block holds, at +$90, the flags the ROM's LocalTalk driver waits
//! on after it sends a frame through the SCC; see `SCC_SENT`.
//!
//! The drive is the internal SuperDrive. Its disk is kept as sectors, in the
//! order of the blocks the Mac OS numbers: a 400K or 800K GCR disk, or a 720K
//! or 1.44 MB MFM one, from a raw image or a DiskCopy 4.2 file.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use snow_floppy::{Floppy, FloppyImage, FloppyType};

use crate::bus::Address;
use crate::debuggable::Debuggable;
use crate::devices::{
    BusKind, DeviceModel, DeviceOps, FloppyFunction, FloppyImages, FloppyInfo, FloppyStatus,
    FunctionConfig, FunctionInfo, FunctionMut, ModelInfo,
};
use crate::mac::MacModel;
use crate::tickable::Ticks;

/// Registers, by their number: one every $40
const REG_MSR: Address = 4;
const REG_FIFO: Address = 5;

/// Not the controller's: the SCC's frame-sent flags, bit 31 of the long word
/// for channel A and bit 30 for channel B. The ROM's LocalTalk driver waits on
/// them without a timeout; the emulated SCC has sent the frame at once.
const SCC_SENT: Address = 0x90;
const SCC_SENT_BOTH: u8 = 0xC0;

/// Main status: the FIFO is ready, holds a result, and a command is under way
const MSR_RQM: u8 = 0x80;
const MSR_DIO: u8 = 0x40;
const MSR_CB: u8 = 0x10;

/// Data rate select: software reset
const DSR_SWRESET: u8 = 0x80;

/// ST0
const ST0_IC_ABNORMAL: u8 = 0x40;
const ST0_IC_INVALID: u8 = 0x80;
const ST0_IC_CHANGE: u8 = 0xC0;
const ST0_SE: u8 = 0x20;
const ST0_NR: u8 = 0x08;
/// With IC 3: the disk was removed
const ST0_REMOVED: u8 = 0x02;

/// ST1: no address mark, write protected, no data, overrun
const ST1_MA: u8 = 0x01;
const ST1_NW: u8 = 0x02;
const ST1_ND: u8 = 0x04;
const ST1_OR: u8 = 0x10;

/// Sense drive status: a SuperDrive, its disk's density, and the disk can be written
const SDS_FDHD: u8 = 0x0C;
const SDS_HD_MEDIA: u8 = 0x02;
const SDS_WRITABLE: u8 = 0x40;
const SDS_DD_MEDIA: u8 = 0x80;
const SDS_NO_DRIVE: u8 = 0xFF;

/// Commands. Bit 6 of a data command selects MFM.
const CMD_READ_DATA: u8 = 0x06;
const CMD_WRITE_DATA: u8 = 0x05;
const CMD_FORMAT: u8 = 0x0D;
const CMD_FORMAT_DATA: u8 = 0x01;
const CMD_READ_ID: u8 = 0x0A;
const CMD_RAW_READ: u8 = 0x1E;
const CMD_MFM: u8 = 0x40;
const CMD_SPECIFY: u8 = 0x03;
const CMD_CONFIGURE: u8 = 0x13;
const CMD_PERPENDICULAR: u8 = 0x12;
const CMD_DRIVE_LINES: u8 = 0x32;
const CMD_RECALIBRATE: u8 = 0x07;
const CMD_SEEK: u8 = 0x0F;
const CMD_SENSE_DRIVE: u8 = 0x04;
const CMD_SENSE_INT: u8 = 0x08;
const CMD_DRIVE_ENABLE: u8 = 0x9B;
const CMD_DRIVE_DISABLE: u8 = 0x1B;
const CMD_MOTOR_ON: u8 = 0x9A;
const CMD_MOTOR_OFF: u8 = 0x1A;
const CMD_MODE_MFM: u8 = 0x5C;
const CMD_MODE_GCR: u8 = 0x1C;
const CMD_EJECT: u8 = 0x52;

/// Most interrupt statuses waiting for a sense interrupt
const SENSE_MAX: usize = 4;

/// Most sectors a format command takes the ID fields of
const FORMAT_MAX: usize = 32;

/// Bytes of a sector
const SECTOR: usize = 512;

/// The time the controller must be quiet before it tells the driver that a
/// disk went in or out, and the time an eject takes, in ms
const CHANGE_QUIET_MS: Ticks = 300;
const EJECT_MS: Ticks = 500;

/// The time a disk must go unwritten before its writes go back to its file, in ms
const WRITEBACK_QUIET_MS: Ticks = 1000;

/// Size of the header of a DiskCopy 4.2 file
const DC42_HEADER: usize = 0x54;

/// The layout of a disk
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, strum::Display)]
enum Format {
    Gcr400K,
    Gcr800K,
    Mfm720K,
    Mfm1440K,
}

impl Format {
    fn from_size(size: usize) -> Option<Self> {
        match size {
            0x6_4000 => Some(Self::Gcr400K),
            0xC_8000 => Some(Self::Gcr800K),
            0xB_4000 => Some(Self::Mfm720K),
            0x16_8000 => Some(Self::Mfm1440K),
            _ => None,
        }
    }

    const fn mfm(self) -> bool {
        matches!(self, Self::Mfm720K | Self::Mfm1440K)
    }

    const fn heads(self) -> u8 {
        match self {
            Self::Gcr400K => 1,
            _ => 2,
        }
    }

    /// Sectors per track: GCR has 5 zones of 16 cylinders, from 12 sectors down to 8
    const fn sectors(self, cyl: u8) -> u8 {
        match self {
            Self::Mfm720K => 9,
            Self::Mfm1440K => 18,
            _ => Self::gcr_sectors(cyl),
        }
    }

    const fn gcr_sectors(cyl: u8) -> u8 {
        let zone = cyl / 16;
        12 - if zone > 4 { 4 } else { zone }
    }

    /// The format byte of a GCR address field, or the size code of an MFM ID
    const fn n(self) -> u8 {
        match self {
            Self::Gcr800K => 0x22,
            _ => 0x02,
        }
    }

    /// The block of sector `r`, from 0, of cylinder `c`, head `h`
    fn block(self, c: u8, h: u8, r: u8) -> usize {
        let (c, h, r) = (usize::from(c), usize::from(h), usize::from(r));
        if self.mfm() {
            return (c * 2 + h) * usize::from(self.sectors(0)) + r;
        }
        let before: usize = (0..c)
            .map(|cyl| usize::from(Self::gcr_sectors(cyl as u8)))
            .sum();
        before * usize::from(self.heads()) + h * usize::from(Self::gcr_sectors(c as u8)) + r
    }

    /// The encoding and format bytes of a DiskCopy 4.2 header
    const fn dc42(self) -> (u8, u8) {
        match self {
            Self::Gcr400K => (0, 0x02),
            Self::Gcr800K => (1, 0x22),
            Self::Mfm720K => (2, 0x22),
            Self::Mfm1440K => (3, 0x22),
        }
    }
}

/// The checksum of the data and the tags of a DiskCopy 4.2 file: the 16-bit words added,
/// rotating right after each
fn dc42_checksum(data: &[u8]) -> u32 {
    data.chunks(2).fold(0u32, |sum, w| {
        let word = u32::from(u16::from_be_bytes([w[0], *w.get(1).unwrap_or(&0)]));
        sum.wrapping_add(word).rotate_right(1)
    })
}

/// The file a disk came from, which it can be written back to
#[derive(Clone, Serialize, Deserialize)]
struct ImageFile {
    path: PathBuf,
    /// A DiskCopy 4.2 file, with its tags; or a raw image
    diskcopy: Option<Vec<u8>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Disk {
    data: Vec<u8>,
    format: Format,
    write_protected: bool,
    title: String,
    file: Option<ImageFile>,
    /// Written since it was loaded or saved, and when last
    dirty: bool,
    last_write: Ticks,
}

impl Disk {
    /// A disk from the bytes of a raw image or of a DiskCopy 4.2 file
    fn from_image(file: &[u8], path: Option<&Path>, read_only: bool) -> Result<Self> {
        let (data, diskcopy) = match Self::parse_dc42(file) {
            Some((data, tags)) => (data.to_vec(), Some(tags.to_vec())),
            None => (file.to_vec(), None),
        };
        let Some(format) = Format::from_size(data.len()) else {
            bail!(
                "Not a 400K, 800K, 720K or 1.44 MB disk image ({} bytes)",
                data.len()
            );
        };
        let title = path
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Self {
            data,
            format,
            write_protected: read_only,
            title,
            file: path.map(|path| ImageFile {
                path: path.to_path_buf(),
                diskcopy,
            }),
            dirty: false,
            last_write: 0,
        })
    }

    /// The data and the tags of a DiskCopy 4.2 file
    fn parse_dc42(file: &[u8]) -> Option<(&[u8], &[u8])> {
        let long = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        if file.len() < DC42_HEADER || file[0x52..0x54] != [1, 0] || file[0] > 63 {
            return None;
        }
        let (data_size, tag_size) = (long(0x40), long(0x44));
        let end = DC42_HEADER.checked_add(data_size)?.checked_add(tag_size)?;
        if end != file.len() || Format::from_size(data_size).is_none() {
            return None;
        }
        Some((
            &file[DC42_HEADER..DC42_HEADER + data_size],
            &file[DC42_HEADER + data_size..end],
        ))
    }

    /// The disk as a DiskCopy 4.2 file, with these tags
    fn dc42(&self, tags: &[u8]) -> Vec<u8> {
        let mut file = vec![0; DC42_HEADER];
        let name = self.title.as_bytes();
        let name = &name[..name.len().min(63)];
        file[0] = name.len() as u8;
        file[1..=name.len()].copy_from_slice(name);
        file[0x40..0x44].copy_from_slice(&(self.data.len() as u32).to_be_bytes());
        file[0x44..0x48].copy_from_slice(&(tags.len() as u32).to_be_bytes());
        file[0x48..0x4C].copy_from_slice(&dc42_checksum(&self.data).to_be_bytes());
        // The first 12 bytes of the tags don't count
        let tag_sum = dc42_checksum(tags.get(12..).unwrap_or(&[]));
        file[0x4C..0x50].copy_from_slice(&tag_sum.to_be_bytes());
        (file[0x50], file[0x51]) = self.format.dc42();
        file[0x52] = 1;
        file.extend_from_slice(&self.data);
        file.extend_from_slice(tags);
        file
    }

    /// Writes the disk to its file, as it came
    fn write_back(&mut self) -> Result<()> {
        let Some(file) = &self.file else {
            bail!("The disk didn't come from a file");
        };
        let bytes = match &file.diskcopy {
            Some(tags) => self.dc42(tags),
            None => self.data.clone(),
        };
        std::fs::write(&file.path, bytes)?;
        self.dirty = false;
        Ok(())
    }
}

/// The disk side of the controller's DMA: the PSC's floppy channel. Moves `buf` to memory, or
/// fills it from memory, and returns the bytes moved.
pub trait FloppyDma {
    fn transfer(&mut self, buf: &mut [u8], to_mem: bool) -> usize;
}

#[derive(Serialize, Deserialize)]
pub struct NewAge {
    /// Ticks of the bus a second, and the ticks run
    frequency: Ticks,
    cycles: Ticks,
    /// The command being received, and its length with the opcode
    cmd: Vec<u8>,
    cmd_len: usize,
    /// The result being read out
    result: Vec<u8>,
    result_pos: usize,
    /// The result is the end of a command that interrupts
    result_irq: bool,
    /// ST0 and present cylinder of the interrupts waiting for a sense
    /// interrupt
    sense: Vec<(u8, u8)>,
    /// When the driver last touched the controller
    last_access: Ticks,

    /// Cylinder the head is on, and the next sector a read ID finds
    cyl: u8,
    next_sector: u8,
    disk: Option<Disk>,
    /// A disk change the driver isn't told of yet: true, one went in
    change: Option<bool>,
    /// When the eject the driver asked for is done
    eject_at: Option<Ticks>,
    /// The writes of the disk go to its file
    writeback: bool,
    /// A disk the guest ejected, with writes for its file
    ejected: Option<Disk>,
}

impl NewAge {
    pub fn new(frequency: Ticks) -> Self {
        let mut fdc = Self {
            frequency,
            cycles: 0,
            cmd: vec![],
            cmd_len: 0,
            result: vec![],
            result_pos: 0,
            result_irq: false,
            sense: vec![],
            last_access: 0,
            cyl: 0,
            next_sector: 0,
            disk: None,
            change: None,
            eject_at: None,
            writeback: false,
            ejected: None,
        };
        fdc.reset();
        fdc
    }

    /// The controller is reset; the disk stays in the drive
    pub fn reset(&mut self) {
        self.cyl = 0;
        self.next_sector = 0;
        self.eject_at = None;
        self.soft_reset();
    }

    /// As the 82077's, a reset ends with an interrupt
    fn soft_reset(&mut self) {
        self.cmd.clear();
        self.result.clear();
        self.result_pos = 0;
        self.result_irq = false;
        self.sense.clear();
        self.push_sense(ST0_IC_CHANGE | ST0_REMOVED, 0);
    }

    const fn ms(&self, ms: Ticks) -> Ticks {
        self.frequency / 1000 * ms
    }

    pub fn tick(&mut self, ticks: Ticks) {
        self.cycles += ticks;
        if let Some(at) = self.eject_at
            && self.cycles >= at
        {
            self.eject_at = None;
            if let Some(disk) = self.disk.take()
                && disk.dirty
                && self.writeback
            {
                self.ejected = Some(disk);
            }
            self.change = None;
            self.push_sense(0, 0);
        }
        // A disk change is told when the driver has been quiet for a while, with nothing
        // waiting for it
        if let Some(inserted) = self.change
            && self.cycles - self.last_access >= self.ms(CHANGE_QUIET_MS)
            && self.cmd.is_empty()
            && self.result.is_empty()
            && self.sense.is_empty()
        {
            self.change = None;
            let removed = if inserted { 0 } else { ST0_REMOVED };
            self.push_sense(ST0_IC_CHANGE | removed, 0);
        }
    }

    /// The interrupt, to the PSC
    pub fn get_irq(&self) -> bool {
        self.result_irq || !self.sense.is_empty()
    }

    fn push_sense(&mut self, st0: u8, pcn: u8) {
        if self.sense.len() < SENSE_MAX {
            self.sense.push((st0, pcn));
        }
    }

    fn set_result(&mut self, result: &[u8], irq: bool) {
        self.result = result.to_vec();
        self.result_pos = 0;
        self.result_irq = irq;
    }

    /// The end of a data command: ST0 to ST2, then C, H, R and N
    fn data_result(&mut self, st0: u8, st1: u8, chrn: [u8; 4]) {
        let [c, h, r, n] = chrn;
        self.set_result(&[st0, st1, 0, c, h, r, n], true);
    }

    /// The disk, if the drive selected has one: the internal drive is drive 0
    fn ready(&self, sel: u8) -> Option<Format> {
        if sel & 3 != 0 {
            return None;
        }
        self.disk.as_ref().map(|d| d.format)
    }

    fn drive_status(&self, sel: u8) -> u8 {
        if sel & 3 != 0 {
            return SDS_NO_DRIVE;
        }
        match &self.disk {
            None => SDS_FDHD | SDS_DD_MEDIA,
            Some(disk) => {
                let media = if disk.format == Format::Mfm1440K {
                    SDS_HD_MEDIA
                } else {
                    SDS_DD_MEDIA
                };
                let writable = if disk.write_protected {
                    0
                } else {
                    SDS_WRITABLE
                };
                SDS_FDHD | media | writable
            }
        }
    }

    /// The length of a command with its opcode: 1 for one it doesn't know
    const fn cmd_len(cmd: u8) -> usize {
        match cmd {
            CMD_SENSE_INT => 1,
            CMD_PERPENDICULAR | CMD_DRIVE_LINES | CMD_RECALIBRATE | CMD_SENSE_DRIVE
            | CMD_DRIVE_ENABLE | CMD_DRIVE_DISABLE | CMD_MOTOR_ON | CMD_MOTOR_OFF
            | CMD_MODE_MFM | CMD_MODE_GCR | CMD_EJECT => 2,
            CMD_SPECIFY | CMD_SEEK => 3,
            CMD_CONFIGURE => 4,
            // The data commands, GCR or MFM
            _ => match cmd & !CMD_MFM {
                CMD_READ_ID => 2,
                CMD_FORMAT_DATA => 5,
                CMD_FORMAT => 6,
                CMD_RAW_READ => 8,
                CMD_READ_DATA | CMD_WRITE_DATA => 9,
                _ => 1,
            },
        }
    }

    fn execute(&mut self, dma: &mut dyn FloppyDma) {
        let cmd = std::mem::take(&mut self.cmd);
        let sel = cmd.get(1).copied().unwrap_or(0);
        match cmd[0] {
            CMD_SPECIFY | CMD_CONFIGURE | CMD_PERPENDICULAR | CMD_DRIVE_LINES
            | CMD_DRIVE_DISABLE | CMD_MOTOR_OFF => (),
            CMD_DRIVE_ENABLE | CMD_MOTOR_ON | CMD_MODE_MFM | CMD_MODE_GCR => {
                self.push_sense(sel & 3, 0);
            }
            CMD_RECALIBRATE | CMD_SEEK if sel & 3 != 0 => {
                self.push_sense(ST0_IC_ABNORMAL | ST0_SE | ST0_NR | (sel & 3), 0);
            }
            CMD_RECALIBRATE | CMD_SEEK => {
                self.cyl = if cmd[0] == CMD_RECALIBRATE {
                    0
                } else {
                    cmd[2].min(79)
                };
                self.push_sense(ST0_SE | (sel & 3), self.cyl);
            }
            CMD_SENSE_DRIVE => self.set_result(&[self.drive_status(sel)], false),
            CMD_SENSE_INT => {
                if self.sense.is_empty() {
                    self.set_result(&[ST0_IC_INVALID], false);
                } else {
                    let (st0, pcn) = self.sense.remove(0);
                    // The cylinder only after a seek: the driver reads no more
                    if st0 & ST0_SE != 0 {
                        self.set_result(&[st0, pcn], false);
                    } else {
                        self.set_result(&[st0], false);
                    }
                }
            }
            CMD_EJECT => self.eject_at = Some(self.cycles + self.ms(EJECT_MS)),
            c if c & !CMD_MFM == CMD_READ_ID => self.read_id(&cmd),
            c if c & !CMD_MFM == CMD_READ_DATA => self.read_write(&cmd, false, dma),
            c if c & !CMD_MFM == CMD_WRITE_DATA => self.read_write(&cmd, true, dma),
            c if c & !CMD_MFM == CMD_FORMAT => self.format(&cmd, false, dma),
            c if c & !CMD_MFM == CMD_FORMAT_DATA => self.format(&cmd, true, dma),
            // The raw read of a track isn't there
            c if c & !CMD_MFM == CMD_RAW_READ => {
                self.data_result(
                    ST0_IC_ABNORMAL | (sel & 7),
                    ST1_MA,
                    [cmd[2], cmd[3], cmd[4], cmd[5]],
                );
            }
            c => {
                log::warn!("New Age: unknown command {:02X}", c);
                self.set_result(&[ST0_IC_INVALID], false);
            }
        }
    }

    /// The format of the disk, if a data command can go on with it: the command's mode
    /// must match the disk, and the head must be on it. Ends the command if not.
    fn check(&mut self, cmd: &[u8], h: u8, chrn: [u8; 4]) -> Option<Format> {
        let hd = cmd[1] & 7;
        let Some(format) = self.ready(cmd[1]) else {
            self.data_result(ST0_IC_ABNORMAL | ST0_NR | hd, 0, chrn);
            return None;
        };
        if (cmd[0] & CMD_MFM != 0) != format.mfm() || h >= format.heads() {
            self.data_result(ST0_IC_ABNORMAL | hd, ST1_MA, chrn);
            return None;
        }
        Some(format)
    }

    /// READ ID: the address field of the next sector under the head
    fn read_id(&mut self, cmd: &[u8]) {
        let (hd, h) = (cmd[1] & 7, (cmd[1] >> 2) & 1);
        let cyl = if self.disk.is_some() { self.cyl } else { 0 };
        let Some(format) = self.check(cmd, h, [cyl, h, 0, 0]) else {
            return;
        };
        let spt = format.sectors(self.cyl);
        let r = self.next_sector % spt;
        self.next_sector = (r + 1) % spt;
        let r = if format.mfm() { r + 1 } else { r };
        self.data_result(hd, 0, [self.cyl, h, r, format.n()]);
    }

    /// READ DATA and WRITE DATA: sectors R to EOT of a track, through the DMA
    fn read_write(&mut self, cmd: &[u8], write: bool, dma: &mut dyn FloppyDma) {
        let hd = cmd[1] & 7;
        let (c, h, r, n, eot) = (cmd[2], cmd[3], cmd[4], cmd[5], cmd[6]);
        let Some(format) = self.check(cmd, h, [c, h, r, n]) else {
            return;
        };
        let spt = format.sectors(c);
        // MFM numbers its sectors from 1
        let (first, last) = if format.mfm() {
            (r.wrapping_sub(1), eot.wrapping_sub(1))
        } else {
            (r, eot)
        };
        if first > last || last >= spt {
            self.data_result(ST0_IC_ABNORMAL | hd, ST1_ND, [c, h, r, n]);
            return;
        }
        let disk = self.disk.as_mut().unwrap();
        if write && disk.write_protected {
            self.data_result(ST0_IC_ABNORMAL | hd, ST1_NW, [c, h, r, n]);
            return;
        }
        let start = format.block(c, h, first) * SECTOR;
        let len = usize::from(last - first + 1) * SECTOR;
        let mut st1 = 0;
        if write {
            let mut buf = vec![0; len];
            let moved = dma.transfer(&mut buf, false);
            // Only whole sectors are written
            let whole = moved / SECTOR * SECTOR;
            if moved < len {
                st1 = ST1_OR;
            }
            if whole > 0 {
                disk.data[start..start + whole].copy_from_slice(&buf[..whole]);
                disk.dirty = true;
                disk.last_write = self.cycles;
            }
        } else {
            let mut buf = disk.data[start..start + len].to_vec();
            if dma.transfer(&mut buf, true) < len {
                st1 = ST1_OR;
            }
        }
        self.cyl = c;
        self.next_sector = (last + 1) % spt;
        let st0 = if st1 != 0 { ST0_IC_ABNORMAL | hd } else { hd };
        let next = if format.mfm() { last + 2 } else { last + 1 };
        self.data_result(st0, st1, [c, h, next, n]);
    }

    /// FORMAT: the 4-byte ID fields of the sectors come by DMA, and the sectors are filled
    /// with a byte. FORMAT WITH DATA: each ID field is followed by the sector's 512 bytes.
    fn format(&mut self, cmd: &[u8], with_data: bool, dma: &mut dyn FloppyDma) {
        let (hd, h) = (cmd[1] & 7, (cmd[1] >> 2) & 1);
        let (n, count) = (cmd[2], usize::from(cmd[3]));
        let fill = if with_data { 0 } else { cmd[5] };
        let chrn = [self.cyl, h, 0, n];
        let Some(format) = self.ready(cmd[1]) else {
            self.data_result(ST0_IC_ABNORMAL | ST0_NR | hd, 0, chrn);
            return;
        };
        if self.disk.as_ref().unwrap().write_protected {
            self.data_result(ST0_IC_ABNORMAL | hd, ST1_NW, chrn);
            return;
        }
        if self.check(cmd, h, chrn).is_none() {
            return;
        }
        if count > FORMAT_MAX {
            self.data_result(ST0_IC_ABNORMAL | hd, ST1_MA, chrn);
            return;
        }
        let per = if with_data { 4 + SECTOR } else { 4 };
        let mut buf = vec![0; count * per];
        if dma.transfer(&mut buf, false) < buf.len() {
            self.data_result(ST0_IC_ABNORMAL | hd, ST1_OR, chrn);
            return;
        }
        let spt = format.sectors(self.cyl);
        let disk = self.disk.as_mut().unwrap();
        for id in buf.chunks(per) {
            let r = if format.mfm() {
                id[2].wrapping_sub(1)
            } else {
                id[2]
            };
            // GCR's first pass numbers every sector $3F
            if r >= spt {
                continue;
            }
            let start = format.block(self.cyl, h, r) * SECTOR;
            let sector = &mut disk.data[start..start + SECTOR];
            if with_data {
                sector.copy_from_slice(&id[4..]);
            } else {
                sector.fill(fill);
            }
        }
        disk.dirty = true;
        disk.last_write = self.cycles;
        self.data_result(hd, 0, chrn);
    }

    fn msr(&self) -> u8 {
        if self.result_pos < self.result.len() {
            MSR_RQM | MSR_DIO | MSR_CB
        } else if self.cmd.is_empty() {
            MSR_RQM
        } else {
            MSR_RQM | MSR_CB
        }
    }

    /// A byte of the controller, at an offset in its space
    pub fn read(&mut self, offset: Address) -> u8 {
        if offset == SCC_SENT {
            return SCC_SENT_BOTH;
        }
        if offset & 0x3F != 1 {
            return 0;
        }
        self.last_access = self.cycles;
        match offset >> 6 {
            REG_MSR => self.msr(),
            REG_FIFO => {
                let Some(&val) = self.result.get(self.result_pos) else {
                    return 0;
                };
                self.result_pos += 1;
                self.result_irq = false;
                if self.result_pos == self.result.len() {
                    self.result.clear();
                    self.result_pos = 0;
                }
                val
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: Address, val: u8, dma: &mut dyn FloppyDma) {
        if offset & 0x3F != 1 {
            return;
        }
        self.last_access = self.cycles;
        match offset >> 6 {
            REG_MSR => {
                if val & DSR_SWRESET != 0 {
                    self.soft_reset();
                }
            }
            REG_FIFO => {
                // A new command ends a result that wasn't read
                self.result.clear();
                self.result_pos = 0;
                self.result_irq = false;
                if self.cmd.is_empty() {
                    self.cmd_len = Self::cmd_len(val);
                }
                self.cmd.push(val);
                if self.cmd.len() >= self.cmd_len {
                    self.execute(dma);
                }
            }
            _ => (),
        }
    }

    fn insert(&mut self, disk: Disk) {
        self.disk = Some(disk);
        self.next_sector = 0;
        self.eject_at = None;
        self.change = Some(true);
    }
}

impl Debuggable for NewAge {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_bool, dbgprop_byte, dbgprop_string, dbgprop_udec};

        vec![
            dbgprop_byte!("Main status", self.msr()),
            dbgprop_udec!("Cylinder", self.cyl),
            dbgprop_string!(
                "Disk",
                self.disk
                    .as_ref()
                    .map_or_else(|| "None".to_string(), |d| d.format.to_string())
            ),
            dbgprop_udec!("Interrupts to sense", self.sense.len()),
            dbgprop_bool!("Interrupt", self.get_irq()),
        ]
    }
}

fn fits_newage(model: MacModel) -> bool {
    model == MacModel::Quadra840AV
}

pub const INFO: ModelInfo = ModelInfo {
    fits: fits_newage,
    fixed: true,
    ..ModelInfo::base(
        DeviceModel::NewAgeDrive,
        "Internal floppy drive",
        BusKind::BuiltIn,
        FunctionInfo::Floppy(FloppyInfo {
            images: FloppyImages::Files {
                label: "Disk images (raw or DiskCopy 4.2)",
                extensions: &["img", "image", "dsk", "dc42", "diskcopy", "ima"],
            },
            blank_formats: &[FloppyType::Mac800K, FloppyType::Mfm144M],
            guest_ejects: true,
            rpm_control: false,
            writable: true,
        }),
    )
};

impl DeviceOps for NewAge {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Floppy
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Floppy(self)
    }

    fn debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        self.get_debug_properties()
    }
}

impl FloppyFunction for NewAge {
    fn status(&self) -> FloppyStatus {
        FloppyStatus {
            title: self
                .disk
                .as_ref()
                .map(|d| d.title.clone())
                .unwrap_or_default(),
            ejected: self.disk.is_none(),
            dirty: self.disk.as_ref().is_some_and(|d| d.dirty),
            writeback_supported: self.disk.as_ref().is_some_and(|d| d.file.is_some()),
            writeback_enabled: self.writeback,
        }
    }

    fn load(&mut self, path: &Path, read_only: bool) -> Result<()> {
        let file = std::fs::read(path)
            .map_err(|e| anyhow::anyhow!("Cannot read '{}': {}", path.display(), e))?;
        let disk = Disk::from_image(&file, Some(path), read_only)
            .map_err(|e| anyhow::anyhow!("Cannot insert '{}': {}", path.display(), e))?;
        self.writeback = false;
        self.insert(disk);
        Ok(())
    }

    fn eject(&mut self) {
        if self.disk.take().is_some() {
            self.change = Some(false);
        }
        self.eject_at = None;
    }

    /// A disk image: a GCR one with its sectors read back from its bitstream, else a blank
    /// disk, its sectors all zero, for the Mac to initialize
    fn insert_image(&mut self, image: Box<FloppyImage>, read_only: bool) -> Result<()> {
        let size = image.get_type().get_logical_size();
        let decoded = match image.get_type() {
            FloppyType::Mac400K | FloppyType::Mac800K => {
                snow_floppy::MacFormatDecoder::decode(image.as_ref())?
            }
            _ => None,
        };
        let data = decoded.map_or_else(|| vec![0; size], |(data, _)| data);
        let mut disk = Disk::from_image(&data, None, read_only)?;
        disk.title = image.get_title().to_string();
        self.writeback = false;
        self.insert(disk);
        Ok(())
    }

    /// Saves the disk as a DiskCopy 4.2 file if the name says so, else as a raw image. The
    /// file becomes the disk's.
    fn save(&mut self, path: &Path) -> Result<()> {
        let Some(disk) = self.disk.as_mut() else {
            bail!("No disk in the drive");
        };
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase());
        let diskcopy = matches!(ext.as_deref(), Some("dc42" | "diskcopy" | "image"))
            .then(|| disk.file.as_ref().and_then(|f| f.diskcopy.clone()))
            .map(Option::unwrap_or_default);
        disk.file = Some(ImageFile {
            path: path.to_path_buf(),
            diskcopy,
        });
        disk.write_back()
    }

    fn set_writeback(&mut self, enabled: bool) -> Result<()> {
        if enabled && self.disk.as_ref().is_none_or(|d| d.file.is_none()) {
            bail!("The disk didn't come from a file");
        }
        self.writeback = enabled;
        Ok(())
    }

    fn write_back(&mut self, force: bool) -> Result<()> {
        if let Some(mut disk) = self.ejected.take() {
            disk.write_back()?;
        }
        let quiet = self.ms(WRITEBACK_QUIET_MS);
        if self.writeback
            && let Some(disk) = self.disk.as_mut()
            && disk.dirty
            && (force || self.cycles - disk.last_write >= quiet)
        {
            disk.write_back()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQ: Ticks = 40_000_000;
    const MSR: Address = 0x101;
    const FIFO: Address = 0x141;

    /// A DMA channel with a buffer in memory: reads come from `input`, writes go to `output`
    #[derive(Default)]
    struct Channel {
        input: Vec<u8>,
        output: Vec<u8>,
    }

    impl FloppyDma for Channel {
        fn transfer(&mut self, buf: &mut [u8], to_mem: bool) -> usize {
            if to_mem {
                self.output.extend_from_slice(buf);
                buf.len()
            } else {
                let n = buf.len().min(self.input.len());
                buf[..n].copy_from_slice(&self.input[..n]);
                self.input.drain(..n);
                n
            }
        }
    }

    fn command(fdc: &mut NewAge, bytes: &[u8]) -> Vec<u8> {
        command_dma(fdc, bytes, &mut Channel::default())
    }

    fn command_dma(fdc: &mut NewAge, bytes: &[u8], dma: &mut Channel) -> Vec<u8> {
        for &b in bytes {
            assert_eq!(fdc.read(MSR) & (MSR_RQM | MSR_DIO), MSR_RQM);
            fdc.write(FIFO, b, dma);
        }
        let mut result = vec![];
        while fdc.read(MSR) & MSR_DIO != 0 {
            result.push(fdc.read(FIFO));
        }
        result
    }

    #[test]
    fn reset_interrupts_until_sensed() {
        let mut fdc = NewAge::new(FREQ);
        assert!(fdc.get_irq());
        assert_eq!(
            command(&mut fdc, &[CMD_SENSE_INT]),
            [ST0_IC_CHANGE | ST0_REMOVED]
        );
        assert!(!fdc.get_irq());
        assert_eq!(command(&mut fdc, &[CMD_SENSE_INT]), [ST0_IC_INVALID]);
    }

    #[test]
    fn seek_then_sense() {
        let mut fdc = NewAge::new(FREQ);
        command(&mut fdc, &[CMD_SENSE_INT]);
        assert!(command(&mut fdc, &[CMD_SEEK, 0, 12]).is_empty());
        assert_eq!(command(&mut fdc, &[CMD_SENSE_INT]), [ST0_SE, 12]);
    }

    #[test]
    fn drive_commands_take_the_drive() {
        let mut fdc = NewAge::new(FREQ);
        command(&mut fdc, &[CMD_SENSE_INT]);
        assert!(command(&mut fdc, &[CMD_MOTOR_ON, 1]).is_empty());
        assert_eq!(command(&mut fdc, &[CMD_SENSE_INT]), [1]);
    }

    #[test]
    fn no_disk() {
        let mut fdc = NewAge::new(FREQ);
        assert_eq!(
            command(&mut fdc, &[CMD_SENSE_DRIVE, 0]),
            [SDS_FDHD | SDS_DD_MEDIA]
        );
        let result = command(&mut fdc, &[CMD_READ_ID | CMD_MFM, 0]);
        assert_eq!(result[0], ST0_IC_ABNORMAL | ST0_NR);
    }

    /// A disk whose every sector holds its block number
    fn numbered(format: Format, size: usize) -> Disk {
        let mut data = vec![0; size];
        for (i, sector) in data.chunks_mut(SECTOR).enumerate() {
            sector[..4].copy_from_slice(&(i as u32).to_be_bytes());
        }
        let mut disk = Disk::from_image(&data, None, false).unwrap();
        assert_eq!(disk.format, format);
        disk.title = "test".to_string();
        disk
    }

    /// The new disk interrupts once the driver has been quiet
    fn with_disk(disk: Disk) -> NewAge {
        let mut fdc = NewAge::new(FREQ);
        command(&mut fdc, &[CMD_SENSE_INT]);
        fdc.insert(disk);
        fdc.tick(FREQ);
        assert_eq!(command(&mut fdc, &[CMD_SENSE_INT]), [ST0_IC_CHANGE]);
        fdc
    }

    #[test]
    fn gcr_blocks() {
        let f = Format::Gcr800K;
        assert_eq!(f.block(0, 1, 0), 12);
        assert_eq!(f.block(1, 0, 0), 24);
        assert_eq!(f.block(16, 0, 0), 16 * 24);
        assert_eq!(f.block(79, 1, 7), 1599);
        assert_eq!(Format::Gcr400K.block(79, 0, 7), 799);
        assert_eq!(Format::Mfm1440K.block(79, 1, 17), 2879);
    }

    #[test]
    fn read_gcr_sectors() {
        let mut fdc = with_disk(numbered(Format::Gcr800K, 800 * 1024));
        assert_eq!(
            command(&mut fdc, &[CMD_SENSE_DRIVE, 0]),
            [SDS_FDHD | SDS_DD_MEDIA | SDS_WRITABLE]
        );
        // Cylinder 1, head 1, sectors 2 and 3: blocks 38 and 39
        let mut dma = Channel::default();
        let result = command_dma(
            &mut fdc,
            &[CMD_READ_DATA, 4, 1, 1, 2, 0x22, 3, 0, 0],
            &mut dma,
        );
        assert_eq!(result, [4, 0, 0, 1, 1, 4, 0x22]);
        assert_eq!(dma.output.len(), 2 * SECTOR);
        assert_eq!(dma.output[..4], 38u32.to_be_bytes());
        assert_eq!(dma.output[SECTOR..SECTOR + 4], 39u32.to_be_bytes());

        // An MFM command on a GCR disk finds no address mark
        let result = command(&mut fdc, &[CMD_READ_DATA | CMD_MFM, 0, 0, 0, 1, 2, 1, 0, 0]);
        assert_eq!(result[..2], [ST0_IC_ABNORMAL, ST1_MA]);
    }

    #[test]
    fn write_mfm_sectors() {
        let mut fdc = with_disk(numbered(Format::Mfm1440K, 1440 * 1024));
        assert_eq!(
            command(&mut fdc, &[CMD_SENSE_DRIVE, 0]),
            [SDS_FDHD | SDS_HD_MEDIA | SDS_WRITABLE]
        );
        let mut dma = Channel {
            input: vec![0xA5; SECTOR],
            output: vec![],
        };
        // Cylinder 2, head 0, sector 1: block 72
        let result = command_dma(
            &mut fdc,
            &[CMD_WRITE_DATA | CMD_MFM, 0, 2, 0, 1, 2, 1, 0x1B, 0xFF],
            &mut dma,
        );
        assert_eq!(result, [0, 0, 0, 2, 0, 2, 2]);
        let disk = fdc.disk.as_ref().unwrap();
        assert!(disk.dirty);
        assert!(
            disk.data[72 * SECTOR..73 * SECTOR]
                .iter()
                .all(|&b| b == 0xA5)
        );
        assert_eq!(disk.data[73 * SECTOR..73 * SECTOR + 4], 73u32.to_be_bytes());
    }

    #[test]
    fn read_id_goes_round_the_track() {
        let mut fdc = with_disk(numbered(Format::Gcr800K, 800 * 1024));
        command(&mut fdc, &[CMD_SEEK, 0, 70]);
        command(&mut fdc, &[CMD_SENSE_INT]);
        // 8 sectors in the last zone
        let ids: Vec<u8> = (0..9)
            .map(|_| command(&mut fdc, &[CMD_READ_ID, 0])[5])
            .collect();
        assert_eq!(ids, [0, 1, 2, 3, 4, 5, 6, 7, 0]);
    }

    #[test]
    fn eject_and_change() {
        let mut fdc = with_disk(numbered(Format::Gcr800K, 800 * 1024));
        assert!(command(&mut fdc, &[CMD_EJECT, 0]).is_empty());
        assert!(!fdc.get_irq());
        fdc.tick(FREQ);
        assert_eq!(command(&mut fdc, &[CMD_SENSE_INT]), [0]);
        assert!(fdc.disk.is_none());
        let result = command(&mut fdc, &[CMD_READ_ID, 0]);
        assert_eq!(result[0], ST0_IC_ABNORMAL | ST0_NR);

        // The user's eject is told as a removal
        let mut fdc = with_disk(numbered(Format::Gcr800K, 800 * 1024));
        fdc.eject();
        fdc.tick(FREQ);
        assert_eq!(
            command(&mut fdc, &[CMD_SENSE_INT]),
            [ST0_IC_CHANGE | ST0_REMOVED]
        );
    }

    #[test]
    fn format_with_data() {
        let mut fdc = with_disk(numbered(Format::Gcr400K, 400 * 1024));
        // Two sectors of cylinder 0, with their ID fields
        let mut input = vec![];
        for r in [3u8, 0x3F] {
            input.extend_from_slice(&[0, 0, r, 0x02]);
            input.extend_from_slice(&[r; SECTOR]);
        }
        let mut dma = Channel {
            input,
            output: vec![],
        };
        let result = command_dma(&mut fdc, &[CMD_FORMAT_DATA, 0, 0x02, 2, 0], &mut dma);
        assert_eq!(result[..2], [0, 0]);
        let disk = fdc.disk.as_ref().unwrap();
        assert!(disk.data[3 * SECTOR..4 * SECTOR].iter().all(|&b| b == 3));
        // Sector $3F isn't on the track
        assert_eq!(disk.data[4 * SECTOR..4 * SECTOR + 4], 4u32.to_be_bytes());
    }

    #[test]
    fn write_protected() {
        let mut disk = numbered(Format::Gcr800K, 800 * 1024);
        disk.write_protected = true;
        let mut fdc = with_disk(disk);
        assert_eq!(
            command(&mut fdc, &[CMD_SENSE_DRIVE, 0]),
            [SDS_FDHD | SDS_DD_MEDIA]
        );
        let result = command(&mut fdc, &[CMD_WRITE_DATA, 0, 0, 0, 0, 0x22, 0, 0, 0]);
        assert_eq!(result[..2], [ST0_IC_ABNORMAL, ST1_NW]);
    }

    #[test]
    fn diskcopy_round_trip() {
        let mut disk = numbered(Format::Gcr800K, 800 * 1024);
        let tags = vec![7; 12 * 1600];
        let file = disk.dc42(&tags);
        assert_eq!(file.len(), DC42_HEADER + 800 * 1024 + tags.len());
        let (data, t) = Disk::parse_dc42(&file).unwrap();
        assert_eq!(data, disk.data);
        assert_eq!(t, tags);
        // A raw image isn't taken for one
        assert!(Disk::parse_dc42(&disk.data).is_none());
        disk.data.truncate(1000);
        assert!(Disk::from_image(&disk.data, None, false).is_err());
    }

    #[test]
    fn second_drive_is_absent() {
        let mut fdc = NewAge::new(FREQ);
        assert_eq!(command(&mut fdc, &[CMD_SENSE_DRIVE, 1]), [SDS_NO_DRIVE]);
    }

    #[test]
    fn a_gcr_image_is_read_back_into_sectors() {
        use snow_floppy::loaders::FloppyImageLoader;
        let image = snow_floppy::loaders::Moof::load(
            include_bytes!("../../../../frontend_egui/assets/BlueSCSI Toolbox.moof"),
            None,
        )
        .unwrap();
        let mut fdc = NewAge::new(FREQ);
        fdc.insert_image(Box::new(image), true).unwrap();
        let disk = fdc.disk.as_ref().unwrap();
        assert_eq!(disk.format, Format::Gcr800K);
        // An HFS disk: the master directory block's signature, 'BD', in block 2
        assert_eq!(&disk.data[0x400..0x402], b"BD");

        // A blank one is all zeros, for the Mac to initialize
        let blank = FloppyImage::new(FloppyType::Mac800K, "blank");
        fdc.insert_image(Box::new(blank), false).unwrap();
        assert!(fdc.disk.as_ref().unwrap().data.iter().all(|&b| b == 0));
    }
}
