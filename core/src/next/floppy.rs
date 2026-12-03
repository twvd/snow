//! Floppy of the 68040 NeXT: an Intel 82077AA, the NeXT control register, a 2.88 MB drive
//!
//! The 82077 is in PS/2 mode at 0x02014100, the NeXT floppy control register at 0x02014108,
//! and the drive a Sony MPX-111N.
//!
//! The 82077 shares DMA channel 0x010 with the ESP: the bus gives it the channel when bit 6 of
//! the control register is set. Its TC pin isn't wired, so a READ or WRITE DATA runs to the
//! end-of-track sector of the command and ends with "abnormal termination, end of cylinder",
//! which the drivers take as success. The interrupt is system interrupt bit 7.
//!
//! The drive holds its disk as sectors (`FloppySectorData`), which the floppy manager gives it:
//! a 720K, 1.44MB or 2.88MB disk of 512-byte sectors, cylinder by cylinder, head 0 then head 1.

use std::collections::VecDeque;

use anyhow::{Error, Result, anyhow, bail};
use log::*;
use serde::{Deserialize, Serialize};
use snow_floppy::{FloppySectorData, FloppyType};

use crate::devices::floppy_manager::{AnyFloppyDisk, FloppyDisk, FloppyDiskMut, FloppyForm};
use crate::devices::{
    BusKind, BusOps, DeviceConfig, DeviceModel, DeviceOps, FloppyFunction, FloppyImages,
    FloppyInfo, FloppyStatus, FunctionConfig, FunctionInfo, FunctionMut, MadeDevice, ModelInfo,
};
use crate::mac::MacModel;
use crate::tickable::Ticks;

/// Bus ticks per millisecond, at 25 MHz
const TICKS_PER_MS: Ticks = 25_000;
/// A command that seeks or finds no sector reports after this long
const SEEK_TICKS: Ticks = 2 * TICKS_PER_MS;
/// After a reset the 82077 raises its polling interrupt this long after the reset ends,
/// unless a CONFIGURE turns polling off first. Based on observed behaviour.
const RESET_POLL_TICKS: Ticks = 250 * TICKS_PER_MS;

/// The bytes the FIFO of the 82077 holds
const FIFO: Ticks = 16;

const SECTOR: usize = 512;
const CYLINDERS: usize = 80;
const HEADS: usize = 2;

// Main status register
const MSR_RQM: u8 = 0x80;
const MSR_DIO: u8 = 0x40;
const MSR_CB: u8 = 0x10;

// ST0
const ST0_ABNORMAL: u8 = 0x40;
const ST0_INVALID: u8 = 0x80;
const ST0_SEEK_END: u8 = 0x20;
const ST0_POLL: u8 = 0xC0;
// ST1
const ST1_END_OF_CYLINDER: u8 = 0x80;
const ST1_NO_DATA: u8 = 0x04;
const ST1_NOT_WRITABLE: u8 = 0x02;
const ST1_MISSING_AM: u8 = 0x01;

// DOR
const DOR_NOT_RESET: u8 = 0x04;

// NeXT floppy control register
const CTL_EJECT: u8 = 0x80;
pub const CTL_DMA_FLOPPY: u8 = 0x40;

/// A disk format: its type, sectors per track, 82077 data rate code, NeXT media ID
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Format {
    floppy_type: FloppyType,
    sectors: usize,
    rate: u8,
    media_id: u8,
}

const FORMATS: [Format; 3] = [
    // 720 KB, 250 kbit/s
    Format {
        floppy_type: FloppyType::Mfm720K,
        sectors: 9,
        rate: 2,
        media_id: 3,
    },
    // 1.44 MB, 500 kbit/s
    Format {
        floppy_type: FloppyType::Mfm144M,
        sectors: 18,
        rate: 0,
        media_id: 2,
    },
    // 2.88 MB, 1 Mbit/s
    Format {
        floppy_type: FloppyType::Mfm288M,
        sectors: 36,
        rate: 3,
        media_id: 1,
    },
];

/// The types of disk the drive takes
const DISK_TYPES: [FloppyType; 3] = [
    FloppyType::Mfm720K,
    FloppyType::Mfm144M,
    FloppyType::Mfm288M,
];

impl Format {
    /// The format of a disk of `floppy_type`, None for a disk the drive doesn't take
    fn of(floppy_type: FloppyType) -> Option<Self> {
        FORMATS.into_iter().find(|f| f.floppy_type == floppy_type)
    }
}

/// A disk in the drive
type Disk = FloppyDisk<FloppySectorData>;

/// The Sony MPX-111N and its disk
#[derive(Serialize, Deserialize, Default)]
pub struct NextFloppyDrive {
    disk: Option<Box<Disk>>,
    /// The disk last ejected, until the floppy manager takes it
    #[serde(skip, default)]
    ejected: Option<Box<Disk>>,
    /// The disk changed since the last seek (DIR bit 7)
    changed: bool,
    /// The disk changed since the transfer under way began
    swapped: bool,
}

impl NextFloppyDrive {
    fn inserted(&self) -> bool {
        self.disk.is_some()
    }

    fn format(&self) -> Option<Format> {
        Format::of(self.disk.as_ref()?.data.floppy_type)
    }

    fn write_protected(&self) -> bool {
        self.disk.as_ref().is_some_and(|disk| disk.write_protected)
    }

    fn lba(&self, c: u8, h: u8, r: u8) -> Option<usize> {
        let f = self.format()?;
        let (c, h, r) = (usize::from(c), usize::from(h), usize::from(r));
        if c >= CYLINDERS || h >= HEADS || r == 0 || r > f.sectors {
            return None;
        }
        Some((c * HEADS + h) * f.sectors + r - 1)
    }

    /// The data of sector `lba` of the disk, None with no disk
    fn sector(&self, lba: usize) -> Option<&[u8]> {
        self.disk
            .as_ref()?
            .data
            .data
            .get(lba * SECTOR..(lba + 1) * SECTOR)
    }

    /// Formats a side of a track: the disk has writes
    fn format_track(&mut self, side: usize, track: usize) {
        if let Some(disk) = self.disk.as_deref_mut() {
            disk.dirty = true;
            disk.written = true;
            disk.data.format_track(side, track);
        }
    }

    /// The data of sector `lba` of the disk, to write to: the disk has writes
    fn sector_mut(&mut self, lba: usize) -> Option<&mut [u8]> {
        let disk = self.disk.as_deref_mut()?;
        disk.dirty = true;
        disk.written = true;
        disk.data.data.get_mut(lba * SECTOR..(lba + 1) * SECTOR)
    }
}

/// The drive as the frontend sees it
pub const INFO: ModelInfo = ModelInfo {
    fits,
    fixed: true,
    create: Some(create),
    ..ModelInfo::base(
        DeviceModel::NextFloppyDrive,
        "2.88 MB floppy drive",
        BusKind::Swim,
        FunctionInfo::Floppy(FloppyInfo {
            images: FloppyImages::Mac,
            blank_formats: &DISK_TYPES,
            guest_ejects: true,
            rpm_control: false,
            writable: true,
            form: FloppyForm::Sectors,
            // NeXT's own boot floppy images can be shorter than a disk
            short_images: &DISK_TYPES,
        }),
    )
};

fn create(_config: &DeviceConfig) -> Result<MadeDevice> {
    Ok(MadeDevice::NextFloppy(Box::default()))
}

fn fits(mac: MacModel) -> bool {
    mac.floppy_drives()
        .iter()
        .any(|(_, m)| *m == DeviceModel::NextFloppyDrive)
}

impl DeviceOps for NextFloppyDrive {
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
        vec![]
    }
}

impl FloppyFunction for NextFloppyDrive {
    fn status(&self) -> FloppyStatus {
        let disk = self.disk.as_deref();
        FloppyStatus {
            disk: disk.map(|d| d.id),
            title: disk.map(|d| d.title.clone()).unwrap_or_default(),
            image: disk.and_then(|d| d.image_path()),
            ejected: disk.is_none(),
            dirty: disk.is_some_and(|d| d.dirty),
            writeback_supported: disk.is_some_and(|d| d.can_write_back()),
            writeback_enabled: disk.is_some_and(|d| d.writeback),
            last_ejected: None,
        }
    }

    /// Takes the disk out, for the floppy manager to take
    fn eject(&mut self) {
        if let Some(disk) = self.disk.take() {
            info!("NeXT floppy: disk ejected");
            self.ejected = Some(disk);
            self.changed = true;
            self.swapped = true;
        }
    }

    /// Takes a 720K, 1.44MB or 2.88MB disk of sectors
    fn insert(&mut self, disk: AnyFloppyDisk) -> Result<(), (AnyFloppyDisk, Error)> {
        let AnyFloppyDisk::Sectors(disk) = disk else {
            return Err((
                disk,
                anyhow!("The NeXT's floppy drive takes disks of sectors"),
            ));
        };
        let Some(format) = Format::of(disk.data.floppy_type) else {
            let e = anyhow!("'{}' is not a 720K, 1.44MB or 2.88MB disk", disk.title);
            return Err((AnyFloppyDisk::Sectors(disk), e));
        };
        FloppyFunction::eject(self);
        info!(
            "NeXT floppy: {} inserted, {} sectors per track",
            disk.title, format.sectors
        );
        self.disk = Some(disk);
        self.changed = true;
        Ok(())
    }

    fn take_ejected(&mut self) -> Option<AnyFloppyDisk> {
        self.ejected.take().map(AnyFloppyDisk::Sectors)
    }

    fn disk_mut(&mut self) -> Option<FloppyDiskMut<'_>> {
        self.disk.as_deref_mut().map(FloppyDiskMut::Sectors)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Command,
    /// A command runs: its result comes after `delay` ticks, or once its data has moved
    Execution,
    Result,
}

/// A READ or WRITE DATA moving its sectors by DMA
#[derive(Serialize, Deserialize)]
struct Transfer {
    write: bool,
    /// The sectors, by LBA, in transfer order
    sectors: Vec<usize>,
    /// Read: the bytes still to go. Write: the bytes received.
    data: VecDeque<u8>,
    /// The result phase, once the data has moved
    result: Vec<u8>,
}

/// A result phase, and what SENSE INTERRUPT STATUS then reports
type Outcome = (Vec<u8>, Vec<(u8, u8)>);

#[derive(Serialize, Deserialize)]
pub struct Fdc82077 {
    dor: u8,
    rate: u8,
    phase: Phase,
    cmd: Vec<u8>,
    result: VecDeque<u8>,
    /// What SENSE INTERRUPT STATUS reports: ST0 and present cylinder, per interrupt
    sense: VecDeque<(u8, u8)>,
    irq: bool,
    cylinder: u8,
    /// Ticks before the running command reports
    delay: Ticks,
    /// The result and interrupt the running command reports after its delay
    pending: Option<Outcome>,
    transfer: Option<Transfer>,
    /// The ticks the transfer has had for bytes it hasn't moved yet
    transfer_ticks: Ticks,
    /// Ticks before the post-reset polling interrupt, if it is to come
    reset_poll: Option<Ticks>,
    /// NeXT floppy control register, as written
    pub ctl: u8,
    pub drive: NextFloppyDrive,
    /// The drive is connected
    #[serde(default)]
    fitted: bool,
}

impl Default for Fdc82077 {
    fn default() -> Self {
        Self {
            dor: 0,
            rate: 0,
            phase: Phase::Command,
            cmd: vec![],
            result: VecDeque::new(),
            sense: VecDeque::new(),
            irq: false,
            cylinder: 0,
            delay: 0,
            pending: None,
            transfer: None,
            transfer_ticks: 0,
            reset_poll: None,
            ctl: 0,
            drive: NextFloppyDrive::default(),
            fitted: false,
        }
    }
}

/// Command bytes, by command code (bits 4-0)
fn command_len(code: u8) -> usize {
    match code & 0x1F {
        0x03 => 3,
        0x04 | 0x07 | 0x0A | 0x12 => 2,
        0x05 | 0x06 | 0x09 | 0x0C | 0x11 | 0x16 | 0x19 | 0x1D => 9,
        0x0D => 6,
        0x0F => 3,
        0x13 => 4,
        _ => 1,
    }
}

impl Fdc82077 {
    /// Hardware reset, or DOR/DSR reset
    fn reset_chip(&mut self) {
        self.phase = Phase::Command;
        self.cmd.clear();
        self.result.clear();
        self.sense.clear();
        self.irq = false;
        self.pending = None;
        self.transfer = None;
        self.delay = 0;
    }

    pub fn reset(&mut self) {
        self.reset_chip();
        self.dor = 0;
        self.ctl = 0;
        self.reset_poll = None;
    }

    pub fn irq(&self) -> bool {
        self.irq
    }

    /// The 82077 owns the shared DMA channel
    pub fn owns_dma(&self) -> bool {
        self.ctl & CTL_DMA_FLOPPY != 0
    }

    /// The time a byte takes at the selected data rate
    fn byte_ticks(&self) -> Ticks {
        let kbits_per_second = match self.rate {
            0 => 500,
            1 => 300,
            2 => 250,
            _ => 1000,
        };
        8 * TICKS_PER_MS / kbits_per_second
    }

    /// DRQ: a transfer has bytes to give or wants bytes, at the data rate of the disk. The
    /// guest needs that time: the DMA holds two buffers, and the guest gives the third once
    /// the first has ended.
    pub fn drq(&self) -> bool {
        self.transfer_ticks >= self.byte_ticks()
            && self.transfer.as_ref().is_some_and(|t| {
                if t.write {
                    t.data.len() < t.sectors.len() * SECTOR
                } else {
                    !t.data.is_empty()
                }
            })
    }

    pub fn dack_read(&mut self) -> u8 {
        self.transfer_ticks = self.transfer_ticks.saturating_sub(self.byte_ticks());
        let Some(t) = &mut self.transfer else {
            return 0;
        };
        let b = t.data.pop_front().unwrap_or(0);
        if t.data.is_empty() {
            self.end_transfer();
        }
        b
    }

    pub fn dack_write(&mut self, b: u8) {
        self.transfer_ticks = self.transfer_ticks.saturating_sub(self.byte_ticks());
        let Some(t) = &mut self.transfer else {
            return;
        };
        t.data.push_back(b);
        if t.data.len() == t.sectors.len() * SECTOR {
            self.end_transfer();
        }
    }

    fn end_transfer(&mut self) {
        let Some(t) = self.transfer.take() else {
            return;
        };
        // What was written before a disk was swapped isn't for the new one
        if t.write && !self.drive.swapped {
            let data: Vec<u8> = t.data.into_iter().collect();
            for (i, &lba) in t.sectors.iter().enumerate() {
                if let Some(sector) = self.drive.sector_mut(lba) {
                    sector.copy_from_slice(&data[i * SECTOR..(i + 1) * SECTOR]);
                }
            }
        }
        self.finish(t.result, vec![]);
    }

    /// The command ends: its result phase, and its interrupt
    fn finish(&mut self, result: Vec<u8>, sense: Vec<(u8, u8)>) {
        self.result = result.into();
        self.sense.extend(sense);
        self.phase = if self.result.is_empty() {
            Phase::Command
        } else {
            Phase::Result
        };
        self.irq = true;
    }

    /// The command reports after `delay` ticks
    fn finish_later(&mut self, delay: Ticks, result: Vec<u8>, sense: Vec<(u8, u8)>) {
        self.phase = Phase::Execution;
        self.delay = delay;
        self.pending = Some((result, sense));
    }

    pub fn tick(&mut self, ticks: Ticks) {
        if let Some(left) = &mut self.reset_poll {
            *left = left.saturating_sub(ticks);
            if *left == 0 {
                self.reset_poll = None;
                // One interrupt; four SENSE INTERRUPT STATUS clear it, one per drive
                self.sense = (0..4).map(|d| (ST0_POLL | d, 0)).collect();
                self.irq = true;
            }
        }
        if self.transfer.is_some() {
            // The DMA can be late by what the FIFO holds
            self.transfer_ticks = (self.transfer_ticks + ticks).min(FIFO * self.byte_ticks());
        }
        if self.pending.is_some() {
            self.delay = self.delay.saturating_sub(ticks);
            if self.delay == 0
                && let Some((result, sense)) = self.pending.take()
            {
                self.finish(result, sense);
            }
        }
    }

    fn msr(&self) -> u8 {
        match self.phase {
            Phase::Command if self.cmd.is_empty() => MSR_RQM,
            Phase::Command => MSR_RQM | MSR_CB,
            Phase::Execution => MSR_CB | 1,
            Phase::Result => MSR_RQM | MSR_DIO | MSR_CB,
        }
    }

    /// A register read, offsets 0-8
    pub fn read(&mut self, reg: u32) -> u8 {
        match reg {
            // SRA: interrupt, no second drive, track 0 (low true), writable (bit set)
            0 => {
                let mut v = 0x40;
                if self.irq {
                    v |= 0x80;
                }
                if self.cylinder != 0 {
                    v |= 0x10;
                }
                if !self.drive.write_protected() {
                    v |= 0x02;
                }
                v
            }
            // SRB
            1 => 0xC0 | ((self.dor >> 4) & 0x03),
            2 => self.dor,
            3 => 0x03,
            4 => self.msr(),
            5 => {
                if self.phase != Phase::Result {
                    return 0;
                }
                let b = self.result.pop_front().unwrap_or(0);
                if self.result.is_empty() {
                    self.phase = Phase::Command;
                    self.irq = false;
                }
                b
            }
            6 => 0x41,
            // DIR: disk changed
            7 => {
                if self.drive.changed || !self.drive.inserted() {
                    0x80
                } else {
                    0
                }
            }
            // NeXT control: drive present (low true), media ID
            8 if !self.fitted => 0x04,
            8 => self.drive.format().map_or(0, |f| f.media_id),
            _ => 0,
        }
    }

    pub fn write(&mut self, reg: u32, val: u8) {
        match reg {
            2 => {
                let was_reset = self.dor & DOR_NOT_RESET == 0;
                self.dor = val;
                if val & DOR_NOT_RESET == 0 {
                    self.reset_chip();
                } else if was_reset {
                    self.reset_poll = Some(RESET_POLL_TICKS);
                }
            }
            4 => {
                self.rate = val & 3;
                if val & 0x80 != 0 {
                    self.reset_chip();
                    self.reset_poll = Some(RESET_POLL_TICKS);
                }
            }
            5 => self.command_byte(val),
            7 => self.rate = val & 3,
            8 => {
                if val & CTL_EJECT != 0 && self.ctl & CTL_EJECT == 0 {
                    FloppyFunction::eject(&mut self.drive);
                }
                self.ctl = val;
            }
            _ => (),
        }
    }

    fn command_byte(&mut self, val: u8) {
        if self.phase != Phase::Command {
            debug!("82077: command byte {:02X} while busy", val);
            return;
        }
        self.cmd.push(val);
        if self.cmd.len() < command_len(self.cmd[0]) {
            return;
        }
        let cmd = std::mem::take(&mut self.cmd);
        self.run(&cmd);
    }

    fn st0(&self, head: u8) -> u8 {
        (head << 2) | (self.cmd_drive())
    }

    fn cmd_drive(&self) -> u8 {
        self.dor & 3
    }

    fn run(&mut self, cmd: &[u8]) {
        let code = cmd[0] & 0x1F;
        let multitrack = cmd[0] & 0x80 != 0;
        match code {
            // SPECIFY, PERPENDICULAR MODE: nothing to answer
            0x03 | 0x12 => {}
            // CONFIGURE: bit 4 of the second byte turns the drive polling off
            0x13 => {
                if cmd[2] & 0x10 != 0 {
                    self.reset_poll = None;
                }
            }
            // SENSE DRIVE STATUS
            0x04 => {
                let head = (cmd[1] >> 2) & 1;
                let mut st3 = 0x28 | (head << 2) | (cmd[1] & 3);
                if self.drive.write_protected() {
                    st3 |= 0x40;
                }
                if self.cylinder == 0 {
                    st3 |= 0x10;
                }
                self.finish_now(vec![st3]);
            }
            // RECALIBRATE, SEEK
            0x07 | 0x0F => {
                let cyl = if code == 0x07 { 0 } else { cmd[2] };
                self.cylinder = cyl;
                self.drive.changed = !self.drive.inserted();
                let head = (cmd[1] >> 2) & 1;
                self.finish_later(
                    SEEK_TICKS,
                    vec![],
                    vec![(ST0_SEEK_END | (head << 2) | (cmd[1] & 3), cyl)],
                );
            }
            // SENSE INTERRUPT STATUS
            0x08 => {
                let result = match self.sense.pop_front() {
                    Some((st0, pcn)) => vec![st0, pcn],
                    None => vec![ST0_INVALID],
                };
                self.irq = false;
                self.finish_now(result);
            }
            // READ ID
            0x0A => {
                let head = (cmd[1] >> 2) & 1;
                let result = match self.readable(head) {
                    Ok(()) => vec![self.st0(head), 0, 0, self.cylinder, head, 1, 2],
                    Err(st1) => vec![
                        ST0_ABNORMAL | self.st0(head),
                        st1,
                        0,
                        self.cylinder,
                        head,
                        1,
                        2,
                    ],
                };
                self.finish_later(SEEK_TICKS, result, vec![]);
            }
            // READ DATA, READ DELETED, VERIFY, WRITE DATA
            0x06 | 0x0C | 0x16 | 0x05 => self.data_command(cmd, code, multitrack),
            // FORMAT TRACK: the sector IDs come by DMA; the track is filled
            0x0D => self.format_track(cmd),
            // DUMPREG
            0x0E => self.finish_now(vec![self.cylinder, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            // VERSION: 82077AA
            0x10 => self.finish_now(vec![0x90]),
            // LOCK
            0x14 => self.finish_now(vec![(cmd[0] >> 3) & 0x10]),
            _ => {
                debug!("82077: invalid command {:02X}", cmd[0]);
                self.result = vec![ST0_INVALID].into();
                self.phase = Phase::Result;
            }
        }
    }

    /// A command with a result phase and no interrupt
    fn finish_now(&mut self, result: Vec<u8>) {
        self.result = result.into();
        self.phase = if self.result.is_empty() {
            Phase::Command
        } else {
            Phase::Result
        };
    }

    /// Whether the drive has a disk for the selected data rate
    fn right_rate(&self) -> bool {
        self.drive.format().is_some_and(|f| f.rate == self.rate)
    }

    /// Whether the sectors under a head can be found at the selected data rate, else the ST1
    /// error. A track that isn't formatted has no address mark.
    fn readable(&self, head: u8) -> Result<(), u8> {
        let formatted = self.drive.disk.as_ref().is_some_and(|disk| {
            disk.data
                .is_track_formatted(usize::from(head), usize::from(self.cylinder))
        });
        if self.right_rate() && formatted {
            Ok(())
        } else {
            Err(ST1_MISSING_AM)
        }
    }

    fn data_command(&mut self, cmd: &[u8], code: u8, multitrack: bool) {
        let head = (cmd[1] >> 2) & 1;
        let (c, h, r, n, eot) = (cmd[2], cmd[3], cmd[4], cmd[5], cmd[6]);
        // Implied seek
        self.cylinder = c;
        let fail = |this: &mut Self, st1: u8| {
            let result = vec![ST0_ABNORMAL | this.st0(head), st1, 0, c, h, r, n];
            this.finish_later(SEEK_TICKS, result, vec![]);
        };
        let both_heads = multitrack && h == 0;
        let readable = self.readable(h);
        if let Err(st1) = readable.and_then(|()| self.readable(if both_heads { 1 } else { h })) {
            fail(self, st1);
            return;
        }
        if n != 2 {
            fail(self, ST1_NO_DATA);
            return;
        }
        let write = code == 0x05;
        if write && self.drive.write_protected() {
            fail(self, ST1_NOT_WRITABLE);
            return;
        }
        // Sectors R to EOT on this head, then the other head from sector 1 with MT
        let mut sectors = vec![];
        let mut end = (c.wrapping_add(1), h, 1);
        for s in r..=eot {
            match self.drive.lba(c, h, s) {
                Some(lba) => sectors.push(lba),
                None => break,
            }
        }
        if both_heads {
            for s in 1..=eot {
                match self.drive.lba(c, 1, s) {
                    Some(lba) => sectors.push(lba),
                    None => break,
                }
            }
            end = (c.wrapping_add(1), 1, 1);
        }
        if sectors.is_empty() {
            fail(self, ST1_NO_DATA);
            return;
        }
        // No TC: the run ends at EOT, "abnormal termination, end of cylinder"
        let result = vec![
            ST0_ABNORMAL | self.st0(head),
            ST1_END_OF_CYLINDER,
            0,
            end.0,
            end.1,
            end.2,
            n,
        ];
        if code == 0x16 {
            // VERIFY: no data moves
            self.finish_later(SEEK_TICKS, result, vec![]);
            return;
        }
        let data = if write {
            VecDeque::new()
        } else {
            sectors
                .iter()
                .flat_map(|&lba| self.drive.sector(lba).unwrap_or_default().iter().copied())
                .collect()
        };
        self.phase = Phase::Execution;
        self.drive.swapped = false;
        self.transfer_ticks = 0;
        self.transfer = Some(Transfer {
            write,
            sectors,
            data,
            result,
        });
    }

    fn format_track(&mut self, cmd: &[u8]) {
        let head = (cmd[1] >> 2) & 1;
        let (n, sc, fill) = (cmd[2], cmd[3], cmd[5]);
        let result = vec![self.st0(head), 0, 0, self.cylinder, head, 1, n];
        if self.drive.write_protected() || !self.right_rate() {
            let st1 = if self.drive.write_protected() {
                ST1_NOT_WRITABLE
            } else {
                ST1_MISSING_AM
            };
            self.finish_later(
                SEEK_TICKS,
                vec![
                    ST0_ABNORMAL | self.st0(head),
                    st1,
                    0,
                    self.cylinder,
                    head,
                    1,
                    n,
                ],
                vec![],
            );
            return;
        }
        debug!(
            "NeXT floppy: formatting track {} side {}",
            self.cylinder, head
        );
        // The track is filled at once. The 4 ID bytes per sector that the driver offers by DMA
        // aren't taken: the command reports by its interrupt
        self.drive
            .format_track(usize::from(head), usize::from(self.cylinder));
        for s in 1..=sc {
            if let Some(sector) = self
                .drive
                .lba(self.cylinder, head, s)
                .and_then(|lba| self.drive.sector_mut(lba))
            {
                sector.fill(fill);
            }
        }
        self.finish_later(SEEK_TICKS, result, vec![]);
    }
}

/// The floppy bus of the NeXT: its one drive
impl BusOps for Fdc82077 {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        match slot {
            "1" if self.fitted => Some(&mut self.drive),
            _ => None,
        }
    }

    fn attach(&mut self, slot: &str, device: MadeDevice) -> Result<()> {
        let MadeDevice::NextFloppy(drive) = device else {
            bail!("Not a NeXT floppy drive");
        };
        if slot != "1" || self.fitted {
            bail!("No free drive connector");
        }
        self.drive = *drive;
        self.fitted = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(floppy_type: FloppyType) -> AnyFloppyDisk {
        let data = vec![0; floppy_type.get_logical_size()];
        let sectors = FloppySectorData::new(&data, "test").unwrap();
        AnyFloppyDisk::Sectors(Box::new(FloppyDisk::sectors(sectors, None, false)))
    }

    /// A controller at the rate of a 1.44MB disk, with `disk` in its drive
    fn controller(disk: AnyFloppyDisk) -> Fdc82077 {
        let mut fdc = Fdc82077::default();
        fdc.attach("1", MadeDevice::NextFloppy(Box::default()))
            .unwrap();
        assert!(FloppyFunction::insert(&mut fdc.drive, disk).is_ok());
        fdc
    }

    /// Moves the data of the transfer under way: writes are of $55. Returns the ticks it took.
    fn run_transfer(fdc: &mut Fdc82077) -> Ticks {
        let mut ticks = 0;
        while let Some(transfer) = &fdc.transfer {
            let write = transfer.write;
            if !fdc.drq() {
                fdc.tick(100);
                ticks += 100;
            } else if write {
                fdc.dack_write(0x55);
            } else {
                fdc.dack_read();
            }
        }
        ticks
    }

    /// Gives a command to the controller, with its DMA: writes are of $55. Returns ST0 and ST1.
    fn command(fdc: &mut Fdc82077, cmd: &[u8]) -> (u8, u8) {
        for &b in cmd {
            fdc.write(5, b);
        }
        run_transfer(fdc);
        fdc.tick(SEEK_TICKS);
        let result: Vec<u8> = (0..7).map(|_| fdc.read(5)).collect();
        (result[0], result[1])
    }

    /// READ or WRITE DATA of sector 1 of a track, on one head or on both
    fn data(code: u8, cylinder: u8, head: u8) -> [u8; 9] {
        [code, head << 2, cylinder, head, 1, 2, 1, 0x1B, 0xFF]
    }

    #[test]
    fn a_blank_disk_has_no_sectors_until_it_is_formatted() {
        const READ_ID: [u8; 2] = [0x4A, 0];
        const END: (u8, u8) = (ST0_ABNORMAL, ST1_END_OF_CYLINDER);
        const NO_MARK: (u8, u8) = (ST0_ABNORMAL, ST1_MISSING_AM);
        let blank = FloppySectorData::new_blank(FloppyType::Mfm144M, "blank");
        let mut fdc = controller(AnyFloppyDisk::Sectors(Box::new(FloppyDisk::sectors(
            blank, None, false,
        ))));
        assert_eq!(command(&mut fdc, &READ_ID), NO_MARK);
        assert_eq!(command(&mut fdc, &data(0x46, 0, 0)), NO_MARK);
        assert_eq!(command(&mut fdc, &data(0x45, 0, 0)), NO_MARK);
        assert!(!fdc.drive.status().dirty);

        // FORMAT TRACK of cylinder 0, head 0
        assert_eq!(command(&mut fdc, &[0x4D, 0, 2, 18, 0x54, 0xF6]), (0, 0));
        assert!(fdc.drive.status().dirty);
        assert_eq!(fdc.drive.sector(17).unwrap(), [0xF6; SECTOR]);
        assert_eq!(command(&mut fdc, &READ_ID), (0, 0));
        assert_eq!(command(&mut fdc, &data(0x46, 0, 0)), END);
        assert_eq!(command(&mut fdc, &data(0x45, 0, 0)), END);
        assert_eq!(fdc.drive.sector(0).unwrap(), [0x55; SECTOR]);
        // The other head, alone or after the first one, and the next cylinder
        assert_eq!(command(&mut fdc, &data(0x46, 0, 1)), (0x44, ST1_MISSING_AM));
        assert_eq!(command(&mut fdc, &data(0xC6, 0, 0)), NO_MARK);
        assert_eq!(command(&mut fdc, &data(0x46, 1, 0)), NO_MARK);
    }

    #[test]
    fn a_write_does_not_reach_a_disk_put_in_during_its_transfer() {
        let mut fdc = controller(disk(FloppyType::Mfm144M));
        for b in data(0x45, 0, 0) {
            fdc.write(5, b);
        }
        fdc.dack_write(0x55);
        assert!(FloppyFunction::insert(&mut fdc.drive, disk(FloppyType::Mfm144M)).is_ok());
        run_transfer(&mut fdc);
        assert!(!fdc.drive.status().dirty);
        assert_eq!(fdc.drive.sector(0).unwrap(), [0; SECTOR]);
        // The next write is for the new disk
        command(&mut fdc, &[8]);
        while fdc.phase == Phase::Result {
            fdc.read(5);
        }
        command(&mut fdc, &data(0x45, 0, 0));
        assert_eq!(fdc.drive.sector(0).unwrap(), [0x55; SECTOR]);
    }

    #[test]
    fn a_transfer_runs_at_the_data_rate() {
        for (floppy_type, ms) in DISK_TYPES.into_iter().zip([16 * 9, 8 * 18, 4 * 36]) {
            let format = Format::of(floppy_type).unwrap();
            let mut fdc = controller(disk(floppy_type));
            fdc.write(7, format.rate);
            // READ DATA of a whole track
            for b in [0x46, 0, 0, 0, 1, 2, format.sectors as u8, 0x1B, 0xFF] {
                fdc.write(5, b);
            }
            // A sector of 512 bytes takes 16.4, 8.2 or 4.1 ms
            let ticks = run_transfer(&mut fdc);
            assert!(ticks >= ms * TICKS_PER_MS, "{} {}", floppy_type, ticks);
            assert!(ticks < (ms + 5) * TICKS_PER_MS, "{} {}", floppy_type, ticks);
        }
    }

    #[test]
    fn the_drive_takes_mfm_disks_and_gives_the_media_id() {
        let mut fdc = Fdc82077::default();
        fdc.attach("1", MadeDevice::NextFloppy(Box::default()))
            .unwrap();
        let refused = FloppyFunction::insert(&mut fdc.drive, disk(FloppyType::Mac800K));
        assert!(refused.is_err());
        assert_eq!(fdc.read(8), 0);
        for (floppy_type, media_id) in DISK_TYPES.into_iter().zip([3, 2, 1]) {
            assert!(FloppyFunction::insert(&mut fdc.drive, disk(floppy_type)).is_ok());
            assert_eq!(fdc.read(8), media_id, "{}", floppy_type);
        }
    }

    #[test]
    fn a_write_marks_the_disk_and_the_eject_gives_it_to_the_manager() {
        let mut drive = NextFloppyDrive::default();
        assert!(FloppyFunction::insert(&mut drive, disk(FloppyType::Mfm144M)).is_ok());
        let lba = drive.lba(1, 1, 3).unwrap();
        drive.sector_mut(lba).unwrap()[0] = 0x55;
        assert!(drive.status().dirty);
        FloppyFunction::eject(&mut drive);
        let Some(AnyFloppyDisk::Sectors(disk)) = drive.take_ejected() else {
            panic!("no disk ejected");
        };
        assert!(disk.written);
        assert_eq!(disk.data.data[(3 * 18 + 2) * SECTOR], 0x55);
    }
}
