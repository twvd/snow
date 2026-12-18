//! Simulation of the Lisa's floppy controller: the 6504 with its ROM, and its drives
//!
//! It is seen through its shared RAM and two lines only, so that a 6504 running the ROM can
//! replace it. The Lisa 1's controller drives two Twiggy drives and keeps some of its state
//! elsewhere in the RAM than the later ones, which drive one Sony.
//!
//! The controller is the `LisaFDC` bus of the device model, and its drives devices on it. The
//! simulation works on whole sectors, so the bus has no slot trait: the controller reads and
//! writes the disks of its drives directly. The drives hold their disks as sectors
//! (`FloppySectorData`), which the floppy manager gives them.

use anyhow::{Context, Error, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use snow_floppy::{FloppySectorData, FloppyType, twiggy};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::pfg::EEPROM_SIZE;
use crate::devices::floppy_manager::{AnyFloppyDisk, FloppyDisk, FloppyDiskMut, FloppyForm};
use crate::devices::{
    BusKind, BusOps, DeviceConfig, DeviceModel, DeviceOps, FloppyFunction, FloppyImages,
    FloppyInfo, FloppyStatus, FunctionConfig, FunctionInfo, FunctionMut, MadeDevice, ModelInfo,
};
use crate::mac::MacModel;
use crate::tickable::Ticks;

const RAM_SIZE: usize = 1024;

/// RAM locations
const GOBYTE: usize = 0x00;
const COMMAND: usize = 0x01;
const ADRH: usize = 0x02;
const DRIVE: usize = 0x02;
const SIDE: usize = 0x03;
const SECTOR: usize = 0x04;
const TRACK: usize = 0x05;
const SPEED: usize = 0x06;
const CONFIRM: usize = 0x07;
const ERRSTAT: usize = 0x08;
const DISKID: usize = 0x09;
const NOSIDES: usize = 0x0A;
const CONSTANTS: usize = 0x10;
const CLAMPED: usize = 0x20;
const MTRON: usize = 0x21;
const CURTRACK: usize = 0x22;
const DRVCONN: usize = 0x24;
const FMTTYPE: usize = 0x25;
const FMTTYPE_SIDE_BIT: u8 = 0x20;
const IMALIVE: usize = 0x28;
const IMSK: usize = 0x2C;
const OKTOGO: usize = 0x2E;
const IST: usize = 0x2F;
const PARAMETER_MEMORY: usize = 0xC0;
pub(super) const PARAMETER_MEMORY_SIZE: usize = 0x40;
const TAG: usize = 0x1F4;
const DATA: usize = 0x200;

/// Where the ROM id is in the constants
const CONSTANT_ROM_ID: usize = 8;
/// ROM id of the 2/5. The ROM of the 2/10 only differs by this.
pub const ROM_ID_2_5: u8 = 0xA8;
pub const ROM_ID_2_10: u8 = 0x88;
/// The Lisa 1's controller, ROM version $40, has $52 there: bit 7 clear says Lisa 1 to the boot ROM
pub const ROM_ID_LISA_1: u8 = 0x52;

/// Default constants of the 2/5's controller. The one at $18 is the ROM id.
const CONSTANTS_2_5: [u8; 13] = [
    0xD5, 0xC0, 0xA7, 0x89, 0x64, 0x1E, 0x04, 0x09, 0xA8, 0x64, 0x02, 0x82, 0x4F,
];

/// What the Lisa 1's controller puts at $10 at a cold start
const CONSTANTS_LISA_1: [u8; 14] = [
    0x00, 0x04, 0x00, 0xA0, 0x50, 0x1E, 0x02, 0x08, 0x52, 0x64, 0x01, 0x09, 0x48, 0x5A,
];
/// Where the Lisa 1's controller keeps what the later ones keep elsewhere
const CLAMPED_LISA_1: [usize; 2] = [0x25, 0x27];
const IMALIVE_LISA_1: usize = 0x2E;
/// IST & IMSK, which raises FDIR while nonzero, instead of OKTOGO
const FDIR_LISA_1: usize = 0x43;
const IMSK_LISA_1: usize = 0x44;
/// The Lisa 1's controller clears the RAM up to here at a cold start
const CLEARED_LISA_1: usize = 0xA1;

/// What the Lisa 1's controller checks before a command: bits for the drive, side,
/// sector, track, mask, format confirmation and write protect, checked in that order
const CHECK_DRIVE: u8 = 0x01;
const CHECK_SIDE: u8 = 0x02;
const CHECK_SECTOR: u8 = 0x04;
const CHECK_TRACK: u8 = 0x08;
const CHECK_MASK: u8 = 0x10;
const CHECK_CONFIRM: u8 = 0x20;
const CHECK_WRITE_PROTECT: u8 = 0x40;
/// For each RWTS command
const CHECKS_LISA_1: [u8; 10] = [0x0F, 0x4F, 0x01, 0x6B, 0x0B, 0x6B, 0x0B, 0x0F, 0x4F, 0x00];
const CHECKS_SEEK_LISA_1: u8 = 0x0B;
const CHECKS_SET_MASK_LISA_1: u8 = 0x10;

const DRIVE_UPPER: u8 = 0x00;
const DRIVE_LOWER: u8 = 0x80;

const GO_NULL: u8 = 0x80;
const GO_RWTS: u8 = 0x81;
const GO_SEEK: u8 = 0x83;
const GO_CALL: u8 = 0x84;
const GO_CLEAR_IST: u8 = 0x85;
const GO_SET_MASK: u8 = 0x86;
const GO_CLEAR_MASK: u8 = 0x87;
const GO_WAIT_IN_ROM: u8 = 0x88;
const GO_AWAY: u8 = 0x89;

const RWTS_READ: u8 = 0;
const RWTS_WRITE: u8 = 1;
const RWTS_UNCLAMP: u8 = 2;
const RWTS_FORMAT: u8 = 3;
const RWTS_VERIFY: u8 = 4;
const RWTS_FORMAT_TRACK: u8 = 5;
const RWTS_VERIFY_TRACK: u8 = 6;
const RWTS_READ_BRUTE: u8 = 7;
const RWTS_WRITE_BRUTE: u8 = 8;
const RWTS_CLAMP: u8 = 9;

const ERR_OK: u8 = 0x00;
const ERR_BAD_GOBYTE: u8 = 0x01;
const ERR_BAD_DRIVE: u8 = 0x02;
const ERR_BAD_SIDE: u8 = 0x03;
const ERR_BAD_SECTOR: u8 = 0x04;
const ERR_BAD_TRACK: u8 = 0x05;
const ERR_BAD_MASK: u8 = 0x06;
const ERR_NO_DISK: u8 = 0x07;
const ERR_NOT_ENABLED: u8 = 0x08;
const ERR_INTERRUPT_PENDING: u8 = 0x09;
const ERR_BAD_FORMAT: u8 = 0x0A;
const ERR_WRITE_PROTECT: u8 = 0x14;
/// A sector can't be read back, after a format or for a verify
const ERR_VERIFY: u8 = 0x15;
const ERR_READ: u8 = 0x17;
const ERR_WRITE: u8 = 0x18;

/// Interrupt status bits of the lower drive, and of the upper one 4 below
const IST_INSERTED: u8 = 0x10;
const IST_BUTTON: u8 = 0x20;
const IST_DONE: u8 = 0x40;
const IST_ANY: u8 = 0x80;
const MASK_LOWER: u8 = 0x80;
const MASK_UPPER: u8 = 0x08;

/// The controller's main loop goes around every 10 us
const COMMAND_TICKS: Ticks = 51;

/// 6504 code MacWorks Plus II runs from RAM, to time the 6504 against the CPU:
/// a loop, then $FF in the gobyte, then waiting for the host to clear it.
const TIMING_LOOP_CODE: [u8; 15] = [
    0xA0, 0x00, 0x88, 0xC8, 0x88, 0xD0, 0xFB, 0x88, 0x84, 0x00, 0xA5, 0x00, 0xD0, 0xFC, 0x60,
];
const TIMING_LOOP_AT: usize = 0x200;
/// Its 2315 cycles at DOTCK/10, with the CPU at DOTCK/4
const TIMING_LOOP_TICKS: Ticks = 5788;
/// 6504 code MacWorks Plus II runs from RAM at the same place after a disk goes in, to tell
/// whether the disk is write-protected: a call to the controller's drive status, then $FF at $08
/// for a protected disk, 0 otherwise, and 0 at $06
const WRITE_PROTECT_SENSE_CODE: [u8; 14] = [
    0x20, 0x02, 0x13, 0xA9, 0x00, 0xAA, 0xB0, 0x01, 0xCA, 0x86, 0x08, 0x85, 0x06, 0x60,
];
/// The 6504's clock, DOTCK/10
pub const FDC_CLOCK: Ticks = 2_037_504;
/// From power on to listening
const START_TICKS: Ticks = 6_367_200;
const OPERATION_TICKS: Ticks = 101_875;
const STEP_TICKS: Ticks = 25_469;

const TRACKS: u8 = 80;
const SECTOR_SIZE: usize = 512;
const TAG_SIZE: usize = 12;

/// A disk in a drive: its sectors, with a 12-byte tag for each
type Disk = FloppyDisk<FloppySectorData>;

/// An operation in progress
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Operation {
    done_at: Ticks,
    /// Drive it interrupts for
    drive: u8,
    error: u8,
}

/// A drive on the controller. It takes and gives back disks by itself, and the controller
/// notices.
#[derive(Default, Serialize, Deserialize)]
pub struct Drive {
    /// A Twiggy drive, else a Sony one
    twiggy: bool,
    /// A Sony drive that takes 800K disks
    double_sided: bool,
    disk: Option<Box<Disk>>,
    /// A disk went in, and the controller hasn't seen it yet
    inserted: bool,
    /// The disk last taken out, until the floppy manager takes it
    #[serde(skip, default)]
    ejected: Option<Box<Disk>>,
    /// Where the head is, for the time a seek takes
    head: u8,
    /// Lisa 1: "inserted" was raised for the disk in the drive
    insert_signalled: bool,
    /// Lisa 1: the eject button was pressed, and the controller hasn't looked yet
    button: bool,
}

#[derive(Serialize, Deserialize)]
pub struct FdcSim {
    rom_id: u8,
    ram: Vec<u8>,
    now: Ticks,
    /// When the controller is listening after a reset
    ready_at: Ticks,
    /// When a command is taken
    command_at: Option<Ticks>,
    operation: Option<Operation>,
    /// Commands $88 and $89: waiting for the bytes that restart the controller
    parked: bool,
    /// When the timing loop is over
    timing_loop_done_at: Option<Ticks>,
    /// The clock a PFG gives the 6504, instead of its own
    clock: Option<Ticks>,
    /// The lower drive, and on a Lisa 1 the upper drive first, once the machine has them
    drives: Vec<Option<Box<Drive>>>,
    /// File the parameter memory is kept in. A save state doesn't bring it back, like
    /// the PRAM file of the Macs.
    #[serde(skip)]
    parameter_memory_path: Option<PathBuf>,
    #[serde(skip)]
    parameter_memory_changed: bool,
}

impl FdcSim {
    pub fn new(rom_id: u8) -> Self {
        let mut fdc = Self {
            rom_id,
            // Parameter memory as with a run down battery. All zeroes would pass its
            // checksum and select the hard disk to boot from.
            ram: vec![0xFF; RAM_SIZE],
            now: 0,
            ready_at: 0,
            command_at: None,
            operation: None,
            parked: false,
            timing_loop_done_at: None,
            clock: None,
            drives: (0..if rom_id == ROM_ID_LISA_1 { 2 } else { 1 })
                .map(|_| None)
                .collect(),
            parameter_memory_path: None,
            parameter_memory_changed: false,
        };
        fdc.reset();
        fdc
    }

    /// Cold start of the controller. Only parameter memory stays.
    pub fn reset(&mut self) {
        if self.lisa_1() {
            self.ram[..=CLEARED_LISA_1].fill(0);
            self.ram[CONSTANTS..CONSTANTS + CONSTANTS_LISA_1.len()]
                .copy_from_slice(&CONSTANTS_LISA_1);
            // It clamps the disks in place again once it runs
            for drive in self.drives.iter_mut().flatten() {
                drive.insert_signalled = false;
            }
            self.restart();
            return;
        }
        let range = PARAMETER_MEMORY..PARAMETER_MEMORY + PARAMETER_MEMORY_SIZE;
        let parameter_memory = self.ram[range.clone()].to_vec();
        self.ram.fill(0);
        self.ram[range].copy_from_slice(&parameter_memory);
        self.ram[CONSTANTS..CONSTANTS + CONSTANTS_2_5.len()].copy_from_slice(&CONSTANTS_2_5);
        self.ram[CONSTANTS + CONSTANT_ROM_ID] = self.rom_id;
        self.set_drive_type();
        self.ram[DRVCONN] = 0xFF;
        self.ram[DISKID] = 0x02;
        self.ram[CLAMPED] = if self.disk(0).is_some() { 0xFF } else { 0 };
        self.restart();
    }

    /// What the Lisa 2's controller says of its drive: one side or two
    fn set_drive_type(&mut self) {
        if self.lisa_1() {
            return;
        }
        let double_sided = self.double_sided();
        self.ram[NOSIDES] = if double_sided { 2 } else { 1 };
        self.ram[FMTTYPE] = if double_sided {
            FMTTYPE_SIDE_BIT | 0x02
        } else {
            0x02
        };
    }

    fn drive(&self, index: usize) -> Option<&Drive> {
        self.drives.get(index)?.as_deref()
    }

    fn drive_mut(&mut self, index: usize) -> Option<&mut Drive> {
        self.drives.get_mut(index)?.as_deref_mut()
    }

    /// The disk in one of `drives`
    fn disk(&self, index: usize) -> Option<&Disk> {
        self.drive(index)?.disk.as_deref()
    }

    fn restart(&mut self) {
        self.ready_at = self.now + START_TICKS;
        self.command_at = None;
        self.operation = None;
        self.parked = false;
    }

    /// The Lisa 1's controller, with two Twiggy drives
    pub fn lisa_1(&self) -> bool {
        self.rom_id == ROM_ID_LISA_1
    }

    fn imsk(&self) -> usize {
        if self.lisa_1() { IMSK_LISA_1 } else { IMSK }
    }

    fn imalive(&self) -> usize {
        if self.lisa_1() {
            IMALIVE_LISA_1
        } else {
            IMALIVE
        }
    }

    /// Which of `drives` a DRIVE byte names
    fn drive_index(&self, drive: u8) -> Option<usize> {
        match (self.lisa_1(), drive) {
            (true, DRIVE_UPPER) => Some(0),
            (true, DRIVE_LOWER) => Some(1),
            (false, DRIVE_LOWER) => Some(0),
            _ => None,
        }
    }

    /// The DRIVE byte of one of `drives`
    fn drive_byte(&self, index: usize) -> u8 {
        if self.lisa_1() && index == 0 {
            DRIVE_UPPER
        } else {
            DRIVE_LOWER
        }
    }

    fn clamped_at(&self, index: usize) -> usize {
        if self.lisa_1() {
            CLAMPED_LISA_1[index]
        } else {
            CLAMPED
        }
    }

    fn enabled(&self, drive: u8) -> bool {
        let mask = if drive == DRIVE_LOWER {
            MASK_LOWER
        } else {
            MASK_UPPER
        };
        self.ram[self.imsk()] & mask != 0
    }

    /// Keeps parameter memory in a file from now on. A file that doesn't exist or is
    /// empty is a run down battery. The EEPROM of a PFG may follow it. A file of another
    /// size is refused and left as it is: it is likely the PRAM file of a Mac.
    pub fn persist_parameter_memory(&mut self, path: &Path) -> Result<()> {
        let saved = match std::fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        match saved.len() {
            0 => self.parameter_memory_changed = true,
            n if n == PARAMETER_MEMORY_SIZE || n == PARAMETER_MEMORY_SIZE + EEPROM_SIZE => {
                self.ram[PARAMETER_MEMORY..PARAMETER_MEMORY + PARAMETER_MEMORY_SIZE]
                    .copy_from_slice(&saved[..PARAMETER_MEMORY_SIZE]);
            }
            n => bail!("{} bytes, not {}", n, PARAMETER_MEMORY_SIZE),
        }
        self.parameter_memory_path = Some(path.to_path_buf());
        Ok(())
    }

    /// Writes parameter memory to its file if the guest changed it
    pub fn save_parameter_memory(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.parameter_memory_changed) {
            return Ok(());
        }
        if let Some(path) = &self.parameter_memory_path {
            // Without truncating: the EEPROM of a PFG may follow
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            file.write_all(&self.ram[PARAMETER_MEMORY..PARAMETER_MEMORY + PARAMETER_MEMORY_SIZE])?;
        }
        Ok(())
    }

    /// RAM at the 68000 side
    pub fn ram_read(&self, n: usize) -> u8 {
        self.ram[n & (RAM_SIZE - 1)]
    }

    pub fn ram_write(&mut self, n: usize, val: u8) {
        let n = n & (RAM_SIZE - 1);
        if (PARAMETER_MEMORY..PARAMETER_MEMORY + PARAMETER_MEMORY_SIZE).contains(&n)
            && self.ram[n] != val
        {
            self.parameter_memory_changed = true;
        }
        self.ram[n] = val;
        if n == GOBYTE {
            if self.parked {
                // Waiting for the bytes that restart it
                if val == 0x96 && self.ram[COMMAND] == 0x69 {
                    self.reset();
                }
            } else if val & 0x80 != 0 {
                self.command_at = Some(self.now + COMMAND_TICKS);
            }
        }
    }

    /// FDIR
    pub fn fdir(&self) -> bool {
        let ist = self.ram[IST];
        let mask = self.ram[self.imsk()];
        (mask & MASK_LOWER != 0 && ist & 0xF0 != 0) || (mask & MASK_UPPER != 0 && ist & 0x0F != 0)
    }

    /// DSKDIAG: listening
    pub fn diag(&self) -> bool {
        self.now >= self.ready_at
    }

    /// The clock of a PFG, or None for the 6504's own
    pub fn set_clock(&mut self, clock: Option<Ticks>) {
        self.clock = clock;
    }

    /// The Lisa 2's drive takes 800K disks
    fn double_sided(&self) -> bool {
        self.drive(0).is_some_and(|drive| drive.double_sided)
    }

    /// The Lisa 2's controller clamps a disk put in its Sony drive at once, and lets go of one
    /// taken out. The Lisa 1's looks at its drives between commands.
    fn notice_drives(&mut self) {
        if self.lisa_1() {
            return;
        }
        let Some(drive) = self.drives[0].as_deref_mut() else {
            return;
        };
        if drive.disk.is_none() {
            drive.inserted = false;
            self.ram[CLAMPED] = 0;
        } else if std::mem::take(&mut drive.inserted) {
            self.ram[CLAMPED] = 0xFF;
            self.signal(DRIVE_LOWER, IST_INSERTED);
        }
    }

    fn take_out(&mut self, index: usize) {
        let clamped = self.clamped_at(index);
        self.ram[clamped] = 0;
        if let Some(drive) = self.drive_mut(index) {
            drive.take_out();
        }
    }

    /// Raises interrupt status bits, given as the lower drive's, for a drive
    fn signal(&mut self, drive: u8, bits: u8) {
        let bits = bits | IST_ANY;
        self.ram[IST] |= if drive == DRIVE_LOWER {
            bits
        } else {
            bits >> 4
        };
        self.update_fdir();
    }

    fn update_fdir(&mut self) {
        if self.lisa_1() {
            self.ram[FDIR_LISA_1] = self.ram[IST] & self.ram[IMSK_LISA_1];
        } else {
            self.ram[OKTOGO] = if self.fdir() { 0xFF } else { 0 };
        }
    }

    /// What the Lisa 1's controller does with each drive between commands: clamps a
    /// disk put in a drive that isn't enabled, or raises "inserted" if it is; on the eject
    /// button, raises "button" if the drive is enabled, or else ejects.
    fn look_at_drives(&mut self) {
        for index in 0..self.drives.len() {
            let drive = self.drive_byte(index);
            let enabled = self.enabled(drive);
            let clamped = self.clamped_at(index);
            let clamped_now = self.ram[clamped] != 0;
            let Some(state) = self.drive_mut(index) else {
                continue;
            };
            // A new disk isn't clamped, though the one it replaced was
            let new_disk = std::mem::take(&mut state.inserted);
            let clamped_now = clamped_now && !new_disk;
            if state.disk.is_none() {
                state.insert_signalled = false;
                state.button = false;
                self.ram[clamped] = 0;
                continue;
            }
            let signal_inserted = !clamped_now && enabled && !state.insert_signalled;
            if signal_inserted {
                state.insert_signalled = true;
            }
            let button = std::mem::take(&mut state.button);
            if !clamped_now {
                self.ram[clamped] = if enabled { 0 } else { 0xFF };
            }
            if signal_inserted {
                self.signal(drive, IST_INSERTED);
            }
            if button {
                if enabled {
                    self.signal(drive, IST_BUTTON);
                } else {
                    self.take_out(index);
                }
            }
        }
    }

    pub fn tick(&mut self, ticks: Ticks) {
        self.notice_drives();
        self.now += ticks;
        if self.now < self.ready_at {
            return;
        }
        if self.timing_loop_done_at.is_some_and(|t| self.now >= t) {
            self.timing_loop_done_at = None;
            self.ram[GOBYTE] = 0xFF;
        }
        if self.command_at.is_some_and(|t| self.now >= t) {
            self.command_at = None;
            let imalive = self.imalive();
            self.ram[imalive] = self.ram[imalive].wrapping_add(1);
            self.command();
        }
        if let Some(op) = self.operation
            && self.now >= op.done_at
        {
            self.operation = None;
            self.ram[ERRSTAT] = op.error;
            log::trace!("Floppy operation done, status {:02X}", op.error);
            self.signal(op.drive, IST_DONE);
        }
        if self.lisa_1() && !self.parked && self.command_at.is_none() && self.operation.is_none() {
            self.look_at_drives();
        }
    }

    fn command(&mut self) {
        let go = self.ram[GOBYTE];
        let mask = self.ram[COMMAND];
        log::trace!(
            "Floppy command {:02X} {:02X} drive {:02X} side {} sector {} track {} at {}",
            go,
            mask,
            self.ram[DRIVE],
            self.ram[SIDE],
            self.ram[SECTOR],
            self.ram[TRACK],
            self.now
        );
        // The Lisa 1's controller checks some of these too
        let checks = match go {
            GO_SEEK => CHECKS_SEEK_LISA_1,
            GO_SET_MASK | GO_CLEAR_MASK => CHECKS_SET_MASK_LISA_1,
            _ => 0,
        };
        if self.lisa_1() && checks != 0 {
            let error = self.validate_lisa_1(checks);
            if error != ERR_OK {
                self.ram[ERRSTAT] = error;
                self.ram[GOBYTE] = 0;
                return;
            }
        }
        // The controllers clear the status as they take a command, except a call and the
        // waits for the bytes that restart them
        if !matches!(go, GO_CALL | GO_WAIT_IN_ROM | GO_AWAY) {
            self.ram[ERRSTAT] = ERR_OK;
        }
        match go {
            GO_NULL => (),
            GO_RWTS => self.rwts(),
            GO_SEEK => {
                let index = self.drive_index(self.ram[DRIVE]).unwrap_or(0);
                let track = self.ram[TRACK];
                if let Some(drive) = self.drive_mut(index) {
                    drive.head = track;
                }
                if !self.lisa_1() {
                    self.ram[CURTRACK] = self.ram[TRACK];
                }
            }
            GO_CALL => {
                let target = u16::from_be_bytes([self.ram[ADRH], self.ram[COMMAND]]);
                if target == 0x1FFB {
                    self.reset();
                    return;
                }
                if usize::from(target) == TIMING_LOOP_AT
                    && self.ram[TIMING_LOOP_AT..TIMING_LOOP_AT + TIMING_LOOP_CODE.len()]
                        == TIMING_LOOP_CODE
                {
                    let ticks = match self.clock {
                        Some(clock) => TIMING_LOOP_TICKS * FDC_CLOCK / clock,
                        None => TIMING_LOOP_TICKS,
                    };
                    self.timing_loop_done_at = Some(self.now + ticks);
                    return;
                }
                if usize::from(target) == TIMING_LOOP_AT
                    && self.ram[TIMING_LOOP_AT..TIMING_LOOP_AT + WRITE_PROTECT_SENSE_CODE.len()]
                        == WRITE_PROTECT_SENSE_CODE
                {
                    let protected = self
                        .drive_index(DRIVE_LOWER)
                        .and_then(|i| self.disk(i))
                        .is_some_and(|d| d.write_protected);
                    self.ram[0x08] = if protected { 0xFF } else { 0 };
                    self.ram[0x06] = 0;
                } else {
                    log::warn!(
                        "Call of 6504 code at {:04X} can't run without a 6504: ignored",
                        target
                    );
                    self.ram[SPEED] = 0;
                }
            }
            GO_CLEAR_IST => {
                self.ram[IST] &= !mask;
                // The OR bits follow the others
                if self.ram[IST] & 0x70 == 0 {
                    self.ram[IST] &= !0x80;
                }
                if self.ram[IST] & 0x07 == 0 {
                    self.ram[IST] &= !0x08;
                }
                self.update_fdir();
            }
            GO_SET_MASK => {
                let imsk = self.imsk();
                self.ram[imsk] |= mask & (MASK_LOWER | MASK_UPPER);
                self.update_fdir();
            }
            GO_CLEAR_MASK => {
                let imsk = self.imsk();
                self.ram[imsk] &= !mask;
                self.update_fdir();
            }
            GO_WAIT_IN_ROM | GO_AWAY => self.parked = true,
            _ => self.ram[ERRSTAT] = ERR_BAD_GOBYTE,
        }
        self.ram[GOBYTE] = 0;
    }

    fn validate(&self, op: u8) -> u8 {
        if self.lisa_1() {
            return match CHECKS_LISA_1.get(usize::from(op)) {
                Some(&checks) => self.validate_lisa_1(checks),
                None => ERR_BAD_GOBYTE,
            };
        }
        let drive = self.ram[DRIVE];
        if drive != DRIVE_LOWER && drive != DRIVE_UPPER {
            return ERR_BAD_DRIVE;
        }
        let mask = if drive == DRIVE_LOWER {
            MASK_LOWER
        } else {
            MASK_UPPER
        };
        if self.ram[IMSK] & mask == 0 {
            return ERR_NOT_ENABLED;
        }
        // One drive, the lower one
        let Some(disk) = self.disk(0).filter(|_| drive == DRIVE_LOWER) else {
            return ERR_NO_DISK;
        };
        let with_sector = matches!(
            op,
            RWTS_READ | RWTS_WRITE | RWTS_READ_BRUTE | RWTS_WRITE_BRUTE
        );
        if with_sector || matches!(op, RWTS_FORMAT_TRACK | RWTS_VERIFY_TRACK) {
            let sides = if self.double_sided() { 2 } else { 1 };
            if self.ram[SIDE] >= sides {
                return ERR_BAD_SIDE;
            }
            if self.ram[TRACK] >= TRACKS {
                return ERR_BAD_TRACK;
            }
            let track = usize::from(self.ram[TRACK]);
            let sectors = disk.data.floppy_type.get_sectors_on_track(track);
            if with_sector && usize::from(self.ram[SECTOR]) >= sectors {
                return ERR_BAD_SECTOR;
            }
        }
        if matches!(
            op,
            RWTS_WRITE | RWTS_WRITE_BRUTE | RWTS_FORMAT | RWTS_FORMAT_TRACK
        ) && disk.write_protected
        {
            return ERR_WRITE_PROTECT;
        }
        if matches!(op, RWTS_FORMAT | RWTS_FORMAT_TRACK) && self.ram[CONFIRM] != 0xFF {
            return ERR_BAD_FORMAT;
        }
        ERR_OK
    }

    /// The checks of the Lisa 1's controller, in its order. A disk not clamped is no
    /// disk, and the sector is checked against the track's zone before the track itself.
    fn validate_lisa_1(&self, checks: u8) -> u8 {
        let drive = self.ram[DRIVE];
        let index = self.drive_index(drive);
        if checks & CHECK_DRIVE != 0 {
            let Some(index) = index else {
                return ERR_BAD_DRIVE;
            };
            if self.ram[self.clamped_at(index)] == 0 {
                return ERR_NO_DISK;
            }
            if !self.enabled(drive) {
                return ERR_NOT_ENABLED;
            }
        }
        let track = self.ram[TRACK];
        if checks & CHECK_SIDE != 0 && self.ram[SIDE] > 1 {
            return ERR_BAD_SIDE;
        }
        if checks & CHECK_SECTOR != 0
            && usize::from(self.ram[SECTOR]) >= twiggy::sectors_on_track(usize::from(track))
        {
            return ERR_BAD_SECTOR;
        }
        if checks & CHECK_TRACK != 0 && usize::from(track) >= twiggy::TRACKS {
            return ERR_BAD_TRACK;
        }
        if checks & CHECK_MASK != 0 && self.ram[COMMAND] & !(MASK_LOWER | MASK_UPPER) != 0 {
            return ERR_BAD_MASK;
        }
        if checks & CHECK_CONFIRM != 0 && self.ram[CONFIRM] != 0xFF {
            return ERR_BAD_FORMAT;
        }
        let protected = index
            .and_then(|i| self.disk(i))
            .is_some_and(|d| d.write_protected);
        if checks & CHECK_WRITE_PROTECT != 0 && protected {
            return ERR_WRITE_PROTECT;
        }
        ERR_OK
    }

    fn rwts(&mut self) {
        let op = self.ram[COMMAND];
        let drive = self.ram[DRIVE];
        let mut seek = 0;
        let error = if self.fdir() {
            ERR_INTERRUPT_PENDING
        } else {
            let mut error = self.validate(op);
            if error == ERR_OK {
                let index = self.drive_index(drive).unwrap_or(self.drives.len() - 1);
                let track = self.ram[TRACK];
                let head = self.drive(index).map_or(0, |drive| drive.head);
                seek = u64::from(head.abs_diff(track)) * STEP_TICKS;
                error = self.perform(op);
            }
            error
        };
        self.operation = Some(Operation {
            done_at: self.now + OPERATION_TICKS + seek,
            drive,
            error,
        });
    }

    /// Performs a valid command. Returns the error status: a sector of a track that isn't
    /// formatted can't be found, and there may be no disk to clamp.
    fn perform(&mut self, op: u8) -> u8 {
        // The Lisa 1's controller takes any DRIVE byte other than the upper drive's as the lower
        // drive for clamp, which it doesn't check
        let drive = self
            .drive_index(self.ram[DRIVE])
            .unwrap_or(self.drives.len() - 1);
        let lisa_1 = self.lisa_1();
        if !lisa_1 {
            self.ram[MTRON] = 0xFF;
        }
        match op {
            RWTS_UNCLAMP => {
                self.take_out(drive);
                return ERR_OK;
            }
            RWTS_CLAMP if lisa_1 => {
                let clamped = self.clamped_at(drive);
                if self.ram[clamped] == 0 {
                    if self.disk(drive).is_none() {
                        return ERR_NO_DISK;
                    }
                    self.ram[clamped] = 0xFF;
                }
                return ERR_OK;
            }
            _ => (),
        }
        let side = usize::from(self.ram[SIDE]);
        let track = usize::from(self.ram[TRACK]);
        // The software can set one side for a drive of two
        let two_sided_format = self.double_sided() && self.ram[NOSIDES] == 2;
        let Some(state) = self.drives[drive].as_deref_mut() else {
            return ERR_OK;
        };
        let Some(disk) = state.disk.as_deref_mut() else {
            return ERR_OK;
        };
        state.head = self.ram[TRACK].min(disk.data.floppy_type.get_track_count() as u8 - 1);
        if !lisa_1
            && matches!(
                op,
                RWTS_READ | RWTS_READ_BRUTE | RWTS_WRITE | RWTS_WRITE_BRUTE
            )
        {
            self.ram[CURTRACK] = self.ram[TRACK];
            if disk.data.is_track_formatted(side, track) {
                // The controller copies the format byte of every sector header it reads to
                // DISKID, for writes too. An image doesn't hold it: this is the one the
                // controller writes when formatting, with the sides of the disk.
                self.ram[DISKID] = if disk.data.floppy_type == FloppyType::Mac800K {
                    FMTTYPE_SIDE_BIT | 0x02
                } else {
                    0x02
                };
            }
        }
        let sectors = &mut disk.data;
        let first = sectors.track_sectors(side, track).map_or(0, |s| s.start);
        let index = first + usize::from(self.ram[SECTOR]);
        let formatted = sectors.is_track_formatted(side, track);
        match op {
            RWTS_READ | RWTS_READ_BRUTE if !formatted => return ERR_READ,
            RWTS_WRITE | RWTS_WRITE_BRUTE if !formatted => return ERR_WRITE,
            RWTS_VERIFY_TRACK if !formatted => return ERR_VERIFY,
            RWTS_VERIFY if sectors.check_formatted().is_err() => return ERR_VERIFY,
            RWTS_READ | RWTS_READ_BRUTE => {
                self.ram[DATA..DATA + SECTOR_SIZE]
                    .copy_from_slice(&sectors.data[index * SECTOR_SIZE..(index + 1) * SECTOR_SIZE]);
                self.ram[TAG..TAG + TAG_SIZE]
                    .copy_from_slice(&sectors.tags[index * TAG_SIZE..(index + 1) * TAG_SIZE]);
            }
            RWTS_WRITE | RWTS_WRITE_BRUTE => {
                sectors.data[index * SECTOR_SIZE..(index + 1) * SECTOR_SIZE]
                    .copy_from_slice(&self.ram[DATA..DATA + SECTOR_SIZE]);
                sectors.tags[index * TAG_SIZE..(index + 1) * TAG_SIZE]
                    .copy_from_slice(&self.ram[TAG..TAG + TAG_SIZE]);
                disk.dirty = true;
                disk.written = true;
            }
            RWTS_FORMAT => {
                sectors.format(if sectors.floppy_type == FloppyType::Twiggy {
                    FloppyType::Twiggy
                } else if two_sided_format {
                    FloppyType::Mac800K
                } else {
                    FloppyType::Mac400K
                });
                disk.dirty = true;
                disk.written = true;
            }
            RWTS_FORMAT_TRACK => {
                sectors.format_track(side, track);
                disk.dirty = true;
                disk.written = true;
            }
            RWTS_VERIFY | RWTS_VERIFY_TRACK | RWTS_CLAMP => (),
            _ => log::warn!("Unknown floppy controller RWTS command {:02X}", op),
        }
        ERR_OK
    }
}

impl Drive {
    /// The drive takes a disk of its kind, and gives back any other: a Twiggy drive a Twiggy
    /// disk, a 400K drive a 400K disk, an 800K drive a 400K or 800K disk. A disk without tags,
    /// from a raw image, gets tags of zeroes, which the Lisa reads and writes.
    fn check(&self, disk: &mut Disk) -> Result<()> {
        match disk.data.floppy_type {
            FloppyType::Twiggy if self.twiggy => (),
            FloppyType::Mac400K if !self.twiggy => (),
            FloppyType::Mac800K if self.double_sided => (),
            FloppyType::Mac800K if !self.twiggy => {
                bail!("'{}' is an 800K disk and this drive is 400K", disk.title)
            }
            _ => bail!("'{}' is not a disk for this machine's drives", disk.title),
        }
        let tags = disk.data.floppy_type.get_sector_count() * TAG_SIZE;
        disk.data.tags.resize(tags, 0);
        Ok(())
    }

    /// Puts a disk in the drive. A Sony drive clamps it, which the controller sees.
    fn insert(&mut self, disk: Box<Disk>) {
        self.take_out();
        self.disk = Some(disk);
        self.inserted = true;
        // The button was pressed for the disk before
        self.button = false;
    }

    /// As the user does: on a Twiggy drive by pressing its button
    fn eject(&mut self) {
        if self.twiggy {
            self.button = true;
        } else {
            self.take_out();
        }
    }

    /// Takes the disk out, for the floppy manager to take
    fn take_out(&mut self) {
        self.insert_signalled = false;
        if let Some(disk) = self.disk.take() {
            self.ejected = Some(disk);
        }
    }
}

/// The Floppy function of a drive
impl FloppyFunction for Drive {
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

    /// Takes the disk out, as the user does
    fn eject(&mut self) {
        Self::eject(self);
    }

    /// Takes the disk out without the button of a Twiggy drive, which only asks the guest
    fn take_out(&mut self) {
        Self::take_out(self);
    }

    fn insert(&mut self, disk: AnyFloppyDisk) -> Result<(), (AnyFloppyDisk, Error)> {
        let AnyFloppyDisk::Sectors(mut disk) = disk else {
            return Err((disk, anyhow!("The Lisa's drives take disks of sectors")));
        };
        if let Err(e) = self.check(&mut disk) {
            return Err((AnyFloppyDisk::Sectors(disk), e));
        }
        Self::insert(self, disk);
        Ok(())
    }

    fn take_ejected(&mut self) -> Option<AnyFloppyDisk> {
        self.ejected.take().map(AnyFloppyDisk::Sectors)
    }

    fn disk_mut(&mut self) -> Option<FloppyDiskMut<'_>> {
        self.disk.as_deref_mut().map(FloppyDiskMut::Sectors)
    }
}

impl DeviceOps for Drive {
    fn info(&self) -> &'static ModelInfo {
        if self.twiggy {
            &INFO_TWIGGY
        } else if self.double_sided {
            &INFO_800K
        } else {
            &INFO_400K
        }
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Floppy
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Floppy(self)
    }
}

/// The ids of the slots of the controller: its drives, the upper drive first on a Lisa 1
pub(crate) const SLOT_IDS: [&str; 2] = ["1", "2"];

/// The drive of a slot id. Slot numbers stay inside the bus: this function is private to this
/// file, and must stay so.
fn slot_number(id: &str) -> Option<usize> {
    SLOT_IDS.iter().position(|slot| *slot == id)
}

/// The controller holds the drives
impl BusOps for FdcSim {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        let drive = self.drive_mut(slot_number(slot)?)?;
        Some(drive)
    }

    fn attach(&mut self, slot: &str, device: MadeDevice) -> Result<()> {
        let place = slot_number(slot)
            .and_then(|index| self.drives.get_mut(index))
            .context("The floppy controller has no such drive")?;
        let MadeDevice::LisaFloppy(drive) = device else {
            bail!("This device isn't a drive for the Lisa's floppy controller");
        };
        if place.is_some() {
            bail!("The floppy controller has a drive there already");
        }
        *place = Some(drive);
        self.set_drive_type();
        Ok(())
    }
}

fn create_400k(config: &DeviceConfig) -> Result<MadeDevice> {
    create(config, Drive::default())
}

fn create_800k(config: &DeviceConfig) -> Result<MadeDevice> {
    create(
        config,
        Drive {
            double_sided: true,
            ..Drive::default()
        },
    )
}

fn create_twiggy(config: &DeviceConfig) -> Result<MadeDevice> {
    create(
        config,
        Drive {
            twiggy: true,
            ..Drive::default()
        },
    )
}

fn create(config: &DeviceConfig, drive: Drive) -> Result<MadeDevice> {
    let FunctionConfig::Floppy = &config.function else {
        bail!("A floppy drive needs a floppy drive's config");
    };
    Ok(MadeDevice::LisaFloppy(Box::new(drive)))
}

const LISA_FLOPPY: FloppyInfo = FloppyInfo {
    images: FloppyImages::Mac,
    blank_formats: &[FloppyType::Mac400K],
    guest_ejects: true,
    rpm_control: false,
    writable: true,
    form: FloppyForm::Sectors,
    short_images: &[],
};

/// The Lisa 2's
fn fits_400k(mac: MacModel) -> bool {
    matches!(mac, MacModel::Lisa25 | MacModel::Lisa210)
}

pub const INFO_400K: ModelInfo = ModelInfo {
    fits: fits_400k,
    fixed: true,
    create: Some(create_400k),
    ..ModelInfo::base(
        DeviceModel::Lisa400KDrive,
        "400K drive",
        BusKind::LisaFdc,
        FunctionInfo::Floppy(LISA_FLOPPY),
    )
};

fn fits_twiggy(mac: MacModel) -> bool {
    mac == MacModel::Lisa1
}

pub const INFO_TWIGGY: ModelInfo = ModelInfo {
    fits: fits_twiggy,
    fixed: true,
    create: Some(create_twiggy),
    ..ModelInfo::base(
        DeviceModel::LisaTwiggyDrive,
        "Twiggy drive",
        BusKind::LisaFdc,
        FunctionInfo::Floppy(FloppyInfo {
            blank_formats: &[FloppyType::Twiggy],
            // The Lisa 1's drives have an eject button, which the guest answers
            guest_ejects: false,
            ..LISA_FLOPPY
        }),
    )
};

/// The Lisa 2/10 can have one, for MacWorks Plus
fn fits_800k(mac: MacModel) -> bool {
    mac == MacModel::Lisa210
}

pub const INFO_800K: ModelInfo = ModelInfo {
    fits: fits_800k,
    fixed: true,
    create: Some(create_800k),
    ..ModelInfo::base(
        DeviceModel::Lisa800KDrive,
        "800K drive",
        BusKind::LisaFdc,
        FunctionInfo::Floppy(FloppyInfo {
            blank_formats: &[FloppyType::Mac800K],
            ..LISA_FLOPPY
        }),
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    /// A controller with the drives of its machine: two Twiggy drives for the Lisa 1's, else
    /// one Sony drive
    fn controller(rom_id: u8, double_sided: bool) -> FdcSim {
        let mut fdc = FdcSim::new(rom_id);
        for slot in &SLOT_IDS[..fdc.drives.len()] {
            let drive = Drive {
                twiggy: rom_id == ROM_ID_LISA_1,
                double_sided,
                ..Drive::default()
            };
            fdc.attach(slot, MadeDevice::LisaFloppy(Box::new(drive)))
                .unwrap();
        }
        fdc
    }

    impl FdcSim {
        /// Puts a disk in a drive, as the user does, and looks at the drives
        fn insert(&mut self, index: usize, disk: Box<Disk>) {
            self.drive_mut(index).unwrap().insert(disk);
            self.notice_drives();
        }

        /// Takes the disk out, as the user does, and looks at the drives
        fn eject(&mut self, index: usize) {
            self.drive_mut(index).unwrap().eject();
            self.notice_drives();
        }

        fn take_ejected(&mut self) -> Option<Box<Disk>> {
            self.drives
                .iter_mut()
                .flatten()
                .find_map(|d| d.ejected.take())
        }
    }

    /// A disk of `floppy_type`, write-protected or not, as the floppy manager gives it
    fn disk_of(floppy_type: FloppyType, write_protected: bool) -> Box<Disk> {
        let mut sectors = FloppySectorData::new_blank(floppy_type, "test");
        sectors.format(floppy_type);
        sectors.tags = vec![0; floppy_type.get_sector_count() * TAG_SIZE];
        Box::new(FloppyDisk::sectors(sectors, None, write_protected))
    }

    fn disk() -> Box<Disk> {
        let mut disk = disk_of(FloppyType::Mac400K, false);
        // Sector 12: first of track 1
        disk.data.data[12 * SECTOR_SIZE] = 0x5A;
        disk.data.tags[12 * TAG_SIZE] = 0xAA;
        disk
    }

    #[test]
    fn parameter_memory_file() {
        let dir = std::env::temp_dir().join(format!("snow-lisa-pm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lisa.pram");
        let _ = std::fs::remove_file(&path);

        // No file: run down battery, written out as such
        let mut fdc = ready();
        fdc.persist_parameter_memory(&path).unwrap();
        fdc.save_parameter_memory().unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            vec![0xFF; PARAMETER_MEMORY_SIZE]
        );

        // Only parameter memory counts as a change, and survives the next start
        std::fs::remove_file(&path).unwrap();
        fdc.ram_write(COMMAND, 0x12);
        fdc.ram_write(PARAMETER_MEMORY, 0xFF);
        fdc.save_parameter_memory().unwrap();
        assert!(!path.exists());
        fdc.ram_write(PARAMETER_MEMORY + 1, 0x34);
        fdc.save_parameter_memory().unwrap();

        let mut fdc = ready();
        fdc.persist_parameter_memory(&path).unwrap();
        assert_eq!(fdc.ram_read(PARAMETER_MEMORY + 1), 0x34);
        assert_eq!(fdc.ram_read(PARAMETER_MEMORY), 0xFF);

        // A Mac's PRAM file stays as it is
        std::fs::write(&path, vec![0x55; 256]).unwrap();
        let mut fdc = ready();
        assert!(fdc.persist_parameter_memory(&path).is_err());
        fdc.ram_write(PARAMETER_MEMORY, 0);
        fdc.save_parameter_memory().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), vec![0x55; 256]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn ready() -> FdcSim {
        let mut fdc = controller(ROM_ID_2_5, false);
        fdc.tick(START_TICKS);
        fdc
    }

    fn go(fdc: &mut FdcSim, gobyte: u8, command: u8) {
        fdc.ram_write(COMMAND, command);
        fdc.ram_write(GOBYTE, gobyte);
        fdc.tick(COMMAND_TICKS);
        assert_eq!(fdc.ram_read(GOBYTE), 0);
    }

    #[test]
    fn not_listening_at_first() {
        let mut fdc = controller(ROM_ID_2_5, false);
        assert!(!fdc.diag());
        assert_eq!(fdc.ram_read(0x18), 0xA8);
        assert_eq!(controller(ROM_ID_2_10, false).ram_read(0x18), 0x88);
        fdc.tick(START_TICKS);
        assert!(fdc.diag());
    }

    #[test]
    fn next_command_clears_status() {
        let mut fdc = ready();
        go(&mut fdc, GO_SET_MASK, MASK_LOWER);
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        go(&mut fdc, GO_RWTS, RWTS_READ);
        fdc.tick(OPERATION_TICKS);
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_NO_DISK);
        go(&mut fdc, GO_CLEAR_IST, 0xFF);
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_OK);
    }

    #[test]
    fn read_sector() {
        let mut fdc = ready();
        fdc.insert(0, disk());
        go(&mut fdc, GO_SET_MASK, MASK_LOWER);
        // The insertion pends
        assert!(fdc.fdir());
        go(&mut fdc, GO_CLEAR_IST, 0xFF);
        assert!(!fdc.fdir());

        fdc.ram_write(DRIVE, DRIVE_LOWER);
        fdc.ram_write(TRACK, 1);
        fdc.ram_write(SECTOR, 0);
        go(&mut fdc, GO_RWTS, RWTS_READ);
        fdc.tick(OPERATION_TICKS + STEP_TICKS);
        assert!(fdc.fdir());
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_OK);
        assert_eq!(fdc.ram_read(DATA), 0x5A);
        assert_eq!(fdc.ram_read(TAG), 0xAA);
        go(&mut fdc, GO_CLEAR_IST, 0xCC);
        assert!(!fdc.fdir());
    }

    #[test]
    fn pending_interrupt_refuses() {
        let mut fdc = ready();
        fdc.insert(0, disk());
        go(&mut fdc, GO_SET_MASK, MASK_LOWER);
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        go(&mut fdc, GO_RWTS, RWTS_READ);
        fdc.tick(OPERATION_TICKS);
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_INTERRUPT_PENDING);
    }

    #[test]
    fn no_disk_and_not_enabled() {
        let mut fdc = ready();
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        go(&mut fdc, GO_RWTS, RWTS_READ);
        fdc.tick(OPERATION_TICKS);
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_NOT_ENABLED);

        go(&mut fdc, GO_SET_MASK, MASK_LOWER);
        go(&mut fdc, GO_CLEAR_IST, 0xFF);
        go(&mut fdc, GO_RWTS, RWTS_READ);
        fdc.tick(OPERATION_TICKS);
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_NO_DISK);
    }

    #[test]
    fn parameter_memory_survives() {
        let mut fdc = controller(ROM_ID_2_5, false);
        fdc.ram_write(0xC5, 0x12);
        fdc.ram_write(0x30, 0x34);
        fdc.reset();
        assert_eq!(fdc.ram_read(0xC5), 0x12);
        assert_eq!(fdc.ram_read(0x30), 0);
    }

    #[test]
    fn a_400k_drive_takes_400k_disks_only() {
        let mut drive = Drive::default();
        let disk = AnyFloppyDisk::Sectors(disk_of(FloppyType::Mac800K, false));
        assert!(FloppyFunction::insert(&mut drive, disk).is_err());
        let disk = AnyFloppyDisk::Sectors(disk_of(FloppyType::Mac400K, false));
        assert!(FloppyFunction::insert(&mut drive, disk).is_ok());
    }

    #[test]
    fn a_written_disk_is_dirty_and_ejected_for_the_manager() {
        let mut fdc = ready();
        fdc.insert(0, disk());
        go(&mut fdc, GO_SET_MASK, MASK_LOWER);
        go(&mut fdc, GO_CLEAR_IST, 0xFF);
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        fdc.ram_write(DATA, 0x77);
        go(&mut fdc, GO_RWTS, RWTS_WRITE);
        fdc.tick(OPERATION_TICKS);
        let drive = fdc.drive_mut(0).unwrap();
        assert!(drive.status().dirty);
        FloppyFunction::eject(drive);
        let Some(AnyFloppyDisk::Sectors(disk)) = drive.take_ejected() else {
            panic!("no disk ejected");
        };
        assert!(disk.dirty && disk.written);
        assert_eq!(disk.data.data[0], 0x77);
    }

    #[test]
    fn the_controller_notices_a_disk_put_in_its_drive() {
        let mut fdc = ready();
        fdc.drive_mut(0).unwrap().insert(disk());
        assert_eq!(fdc.ram_read(CLAMPED), 0);
        fdc.tick(1);
        assert_eq!(fdc.ram_read(CLAMPED), 0xFF);
        assert!(fdc.fdir() || fdc.ram_read(IST) != 0);
        FloppyFunction::eject(fdc.drive_mut(0).unwrap());
        fdc.tick(1);
        assert_eq!(fdc.ram_read(CLAMPED), 0);
        assert!(fdc.drive_mut(0).unwrap().disk.is_none());
    }

    /// Runs an RWTS command on side and track, and returns its error status
    fn rwts(fdc: &mut FdcSim, op: u8, side: u8, track: u8) -> u8 {
        go(fdc, GO_CLEAR_IST, 0xFF);
        go(fdc, GO_SET_MASK, MASK_LOWER);
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        fdc.ram_write(SIDE, side);
        fdc.ram_write(TRACK, track);
        fdc.ram_write(CONFIRM, 0xFF);
        go(fdc, GO_RWTS, op);
        fdc.tick(OPERATION_TICKS + 80 * STEP_TICKS);
        fdc.ram_read(ERRSTAT)
    }

    #[test]
    fn a_blank_disk_has_no_sectors_until_it_is_formatted() {
        let mut fdc = ready();
        let blank = FloppySectorData::new_blank(FloppyType::Mac400K, "blank");
        let blank = AnyFloppyDisk::Sectors(Box::new(FloppyDisk::sectors(blank, None, false)));
        FloppyFunction::insert(fdc.drive_mut(0).unwrap(), blank)
            .ok()
            .unwrap();
        fdc.notice_drives();
        assert_eq!(rwts(&mut fdc, RWTS_READ, 0, 2), ERR_READ);
        assert_eq!(rwts(&mut fdc, RWTS_WRITE, 0, 2), ERR_WRITE);
        assert_eq!(rwts(&mut fdc, RWTS_VERIFY_TRACK, 0, 2), ERR_VERIFY);
        assert_eq!(rwts(&mut fdc, RWTS_VERIFY, 0, 0), ERR_VERIFY);
        assert!(!fdc.disk(0).unwrap().dirty);

        // One track, then the whole disk
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT_TRACK, 0, 2), ERR_OK);
        assert!(fdc.disk(0).unwrap().dirty);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 0, 2), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_VERIFY_TRACK, 0, 2), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 0, 3), ERR_READ);
        // which ignores the side and track
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT, 7, 200), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 0, 3), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_VERIFY, 0, 0), ERR_OK);
    }

    #[test]
    fn a_format_of_a_track_checks_its_side_and_track() {
        let mut fdc = ready();
        let mut disk = disk_of(FloppyType::Mac400K, false);
        disk.data.data.fill(0x5A);
        fdc.insert(0, disk);
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT_TRACK, 1, 79), ERR_BAD_SIDE);
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT_TRACK, 0, 80), ERR_BAD_TRACK);
        assert_eq!(rwts(&mut fdc, RWTS_VERIFY_TRACK, 0, 80), ERR_BAD_TRACK);
        assert!(fdc.disk(0).unwrap().data.data.iter().all(|&b| b == 0x5A));

        // It ignores the sector, and formats the track alone
        fdc.ram_write(SECTOR, 200);
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT_TRACK, 0, 79), ERR_OK);
        let data = &fdc.disk(0).unwrap().data.data;
        let (rest, last) = data.split_at(792 * SECTOR_SIZE);
        assert!(rest.iter().all(|&b| b == 0x5A));
        assert!(last.iter().all(|&b| b == 0));
    }

    #[test]
    fn a_format_sets_the_size_of_a_disk() {
        let mut fdc = controller(ROM_ID_2_10, true);
        fdc.tick(START_TICKS);
        let floppy_type = |fdc: &FdcSim| fdc.disk(0).unwrap().data.floppy_type;

        // The whole disk, on the sides NOSIDES says
        fdc.insert(0, disk());
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT, 0, 0), ERR_OK);
        assert_eq!(floppy_type(&fdc), FloppyType::Mac800K);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 1, 79), ERR_OK);
        fdc.ram_write(NOSIDES, 1);
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT, 0, 0), ERR_OK);
        assert_eq!(floppy_type(&fdc), FloppyType::Mac400K);

        // Side 1 of a track of a 400K disk
        fdc.ram_write(NOSIDES, 2);
        fdc.insert(0, disk());
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT_TRACK, 1, 0), ERR_OK);
        assert_eq!(floppy_type(&fdc), FloppyType::Mac800K);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 1, 0), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 1, 1), ERR_READ);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 0, 1), ERR_OK);
        assert_eq!(fdc.ram_read(DATA), 0x5A);
        assert_eq!(fdc.ram_read(TAG), 0xAA);
    }

    #[test]
    fn write_protected_disk_refuses_writes() {
        let mut fdc = ready();
        fdc.insert(0, disk_of(FloppyType::Mac400K, true));
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        fdc.ram[IMSK] |= MASK_LOWER;
        assert_eq!(fdc.validate(RWTS_READ), ERR_OK);
        assert_eq!(fdc.validate(RWTS_WRITE), 20);
    }

    #[test]
    fn macworks_reads_the_write_protect() {
        for protect in [false, true] {
            let mut fdc = controller(ROM_ID_2_10, false);
            fdc.tick(START_TICKS);
            fdc.insert(0, disk_of(FloppyType::Mac400K, protect));
            fdc.ram[TIMING_LOOP_AT..TIMING_LOOP_AT + WRITE_PROTECT_SENSE_CODE.len()]
                .copy_from_slice(&WRITE_PROTECT_SENSE_CODE);
            fdc.ram[0x08] = 0x55;
            fdc.ram_write(ADRH, 0x02);
            go(&mut fdc, GO_CALL, 0x00);
            assert_eq!(fdc.ram[0x08], if protect { 0xFF } else { 0 });
            assert_eq!(fdc.ram[0x06], 0);
        }
    }

    fn double_sided_disk() -> Box<Disk> {
        let mut disk = disk_of(FloppyType::Mac800K, false);
        // Track 1 side 0, after the 24 of track 0, then its side 1
        disk.data.data[24 * SECTOR_SIZE] = 0x10;
        disk.data.data[36 * SECTOR_SIZE] = 0x11;
        disk
    }

    #[test]
    fn side_1_of_an_800k_disk() {
        let mut fdc = controller(ROM_ID_2_10, true);
        assert_eq!(fdc.ram_read(NOSIDES), 2);
        assert_eq!(fdc.ram_read(FMTTYPE), 0x22);
        fdc.insert(0, double_sided_disk());
        fdc.ram[IMSK] |= MASK_LOWER;
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        fdc.ram_write(TRACK, 1);
        fdc.ram_write(SECTOR, 0);
        fdc.ram_write(SIDE, 0);
        fdc.perform(RWTS_READ);
        assert_eq!(fdc.ram_read(DATA), 0x10);
        assert_eq!(fdc.ram_read(DISKID), 0x22);
        fdc.ram_write(SIDE, 1);
        assert_eq!(fdc.validate(RWTS_READ), ERR_OK);
        fdc.perform(RWTS_READ);
        assert_eq!(fdc.ram_read(DATA), 0x11);
    }

    #[test]
    fn drive_and_disk_sides() {
        let mut fdc = controller(ROM_ID_2_10, false);
        assert!(
            fdc.drive_mut(0)
                .unwrap()
                .check(&mut double_sided_disk())
                .is_err()
        );
        fdc.insert(0, disk());
        fdc.ram[IMSK] |= MASK_LOWER;
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        fdc.ram_write(SIDE, 1);
        assert_eq!(fdc.validate(RWTS_READ), ERR_BAD_SIDE);

        let mut fdc = controller(ROM_ID_2_10, true);
        assert!(
            fdc.drive_mut(0)
                .unwrap()
                .check(&mut double_sided_disk())
                .is_ok()
        );
        fdc.insert(0, disk());
        fdc.ram[IMSK] |= MASK_LOWER;
        fdc.ram_write(DRIVE, DRIVE_LOWER);
        fdc.ram_write(SIDE, 1);
        assert_eq!(fdc.validate(RWTS_READ), ERR_OK);
        assert_eq!(fdc.perform(RWTS_READ), ERR_READ);
        fdc.ram_write(SIDE, 0);
        fdc.ram[DISKID] = 0;
        fdc.perform(RWTS_WRITE);
        assert_eq!(fdc.ram_read(DISKID), 0x02);
    }

    /// A Twiggy disk, with $41 in the first sector of track 4 side 1
    fn twiggy_disk(write_protected: bool) -> Box<Disk> {
        let mut disk = disk_of(FloppyType::Twiggy, write_protected);
        disk.data.data[(851 + 4 * 22) * SECTOR_SIZE] = 0x41;
        disk
    }

    fn lisa_1() -> FdcSim {
        let mut fdc = controller(ROM_ID_LISA_1, false);
        fdc.tick(START_TICKS);
        fdc
    }

    #[test]
    fn a_twiggy_disk_goes_in_a_twiggy_drive_only() {
        let mut fdc = controller(ROM_ID_2_10, true);
        assert!(
            fdc.drive_mut(0)
                .unwrap()
                .check(&mut twiggy_disk(false))
                .is_err()
        );
        let mut fdc = lisa_1();
        let drive = fdc.drive_mut(0).unwrap();
        assert!(drive.check(&mut twiggy_disk(false)).is_ok());
        let mut sony = disk_of(FloppyType::Mac400K, false);
        assert!(drive.check(&mut sony).is_err());
    }

    #[test]
    fn lisa_1_constants() {
        let fdc = lisa_1();
        assert_eq!(fdc.ram_read(0x18), ROM_ID_LISA_1);
        assert_eq!(fdc.ram_read(0x15), 0x1E);
    }

    #[test]
    fn lisa_1_clamps_a_disk_in_a_drive_not_enabled() {
        let mut fdc = lisa_1();
        fdc.insert(0, twiggy_disk(false));
        fdc.tick(1);
        assert_eq!(fdc.ram_read(CLAMPED_LISA_1[0]), 0xFF);
        assert!(!fdc.fdir());

        go(&mut fdc, GO_SET_MASK, MASK_UPPER);
        assert_eq!(fdc.ram_read(IMSK_LISA_1), MASK_UPPER);
        fdc.ram_write(DRIVE, DRIVE_UPPER);
        fdc.ram_write(SIDE, 1);
        fdc.ram_write(TRACK, 4);
        fdc.ram_write(SECTOR, 0);
        go(&mut fdc, GO_RWTS, RWTS_READ);
        fdc.tick(OPERATION_TICKS + 4 * STEP_TICKS);
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_OK);
        assert_eq!(fdc.ram_read(DATA), 0x41);
        // Done, for drive 1
        assert_eq!(fdc.ram_read(IST), 0x0C);
        assert!(fdc.fdir());
        assert_eq!(fdc.ram_read(FDIR_LISA_1), 0x08);
    }

    #[test]
    fn lisa_1_waits_for_clamp_in_an_enabled_drive() {
        let mut fdc = lisa_1();
        go(&mut fdc, GO_SET_MASK, MASK_LOWER);
        fdc.insert(1, twiggy_disk(false));
        fdc.tick(1);
        assert_eq!(fdc.ram_read(CLAMPED_LISA_1[1]), 0);
        assert_eq!(fdc.ram_read(IST), IST_INSERTED | IST_ANY);
        go(&mut fdc, GO_CLEAR_IST, 0xFF);
        fdc.tick(1);
        // Once only
        assert_eq!(fdc.ram_read(IST), 0);

        fdc.ram_write(DRIVE, DRIVE_LOWER);
        assert_eq!(fdc.validate(RWTS_READ), ERR_NO_DISK);
        go(&mut fdc, GO_RWTS, RWTS_CLAMP);
        fdc.tick(OPERATION_TICKS);
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_OK);
        assert_eq!(fdc.ram_read(CLAMPED_LISA_1[1]), 0xFF);
    }

    #[test]
    fn lisa_1_eject_button() {
        let mut fdc = lisa_1();
        fdc.insert(0, twiggy_disk(false));
        fdc.tick(1);
        go(&mut fdc, GO_SET_MASK, MASK_UPPER);
        fdc.eject(0);
        fdc.tick(1);
        // Enabled: the host decides
        assert_eq!(fdc.ram_read(IST), (IST_BUTTON | IST_ANY) >> 4);
        assert!(fdc.drive_mut(0).unwrap().disk.is_some());
        go(&mut fdc, GO_CLEAR_IST, 0xFF);
        go(&mut fdc, GO_CLEAR_MASK, MASK_UPPER);
        // Not enabled: out it comes
        fdc.eject(0);
        fdc.tick(1);
        assert!(fdc.drive_mut(0).unwrap().disk.is_none());
        assert_eq!(fdc.ram_read(CLAMPED_LISA_1[0]), 0);
        assert!(fdc.take_ejected().is_some());
    }

    #[test]
    fn a_blank_twiggy_disk_has_no_sectors_until_it_is_formatted() {
        let mut fdc = lisa_1();
        let blank = FloppySectorData::new_blank(FloppyType::Twiggy, "blank");
        let blank = AnyFloppyDisk::Sectors(Box::new(FloppyDisk::sectors(blank, None, false)));
        FloppyFunction::insert(fdc.drive_mut(1).unwrap(), blank)
            .ok()
            .unwrap();
        // The drive isn't enabled: the controller clamps the disk
        fdc.tick(1);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 1, 45), ERR_READ);
        assert_eq!(rwts(&mut fdc, RWTS_WRITE, 1, 45), ERR_WRITE);
        assert_eq!(rwts(&mut fdc, RWTS_VERIFY_TRACK, 1, 45), ERR_VERIFY);
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT_TRACK, 1, 45), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 1, 45), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 0, 45), ERR_READ);
        assert_eq!(rwts(&mut fdc, RWTS_FORMAT, 0, 0), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_READ, 0, 45), ERR_OK);
        assert_eq!(rwts(&mut fdc, RWTS_VERIFY, 0, 0), ERR_OK);
        assert_eq!(fdc.disk(1).unwrap().data.floppy_type, FloppyType::Twiggy);
    }

    #[test]
    fn lisa_1_sees_a_disk_replaced() {
        let mut fdc = lisa_1();
        go(&mut fdc, GO_SET_MASK, MASK_UPPER);
        fdc.ram_write(DRIVE, DRIVE_UPPER);
        for _ in 0..2 {
            // The second disk replaces the first, which is clamped
            fdc.insert(0, twiggy_disk(false));
            fdc.tick(1);
            assert_eq!(fdc.ram_read(IST), (IST_INSERTED | IST_ANY) >> 4);
            assert_eq!(fdc.ram_read(CLAMPED_LISA_1[0]), 0);
            assert_eq!(fdc.validate(RWTS_WRITE), ERR_NO_DISK);
            go(&mut fdc, GO_CLEAR_IST, 0xFF);
            go(&mut fdc, GO_RWTS, RWTS_CLAMP);
            fdc.tick(OPERATION_TICKS);
            assert_eq!(fdc.ram_read(CLAMPED_LISA_1[0]), 0xFF);
            go(&mut fdc, GO_CLEAR_IST, 0xFF);
            assert_eq!(fdc.ram_read(IST), 0);
        }
    }

    #[test]
    fn lisa_1_button_is_for_the_disk_in_the_drive() {
        for reset in [false, true] {
            let mut fdc = lisa_1();
            fdc.insert(0, twiggy_disk(false));
            fdc.tick(1);
            // The controller doesn't run: the machine is paused or off
            fdc.eject(0);
            fdc.insert(0, twiggy_disk(false));
            if reset {
                fdc.reset();
                fdc.tick(START_TICKS);
            }
            fdc.tick(1);
            fdc.tick(1);
            assert!(fdc.disk(0).is_some());
            assert_eq!(fdc.ram_read(CLAMPED_LISA_1[0]), 0xFF);
        }
    }

    #[test]
    fn lisa_1_checks_in_its_order() {
        let mut fdc = lisa_1();
        fdc.ram_write(DRIVE, 0x40);
        assert_eq!(fdc.validate(RWTS_READ), ERR_BAD_DRIVE);
        fdc.ram_write(DRIVE, DRIVE_UPPER);
        // No disk before not enabled
        assert_eq!(fdc.validate(RWTS_READ), ERR_NO_DISK);
        fdc.insert(0, twiggy_disk(true));
        fdc.tick(1);
        assert_eq!(fdc.validate(RWTS_READ), ERR_NOT_ENABLED);
        go(&mut fdc, GO_SET_MASK, MASK_UPPER);
        fdc.ram_write(SIDE, 2);
        assert_eq!(fdc.validate(RWTS_READ), ERR_BAD_SIDE);
        fdc.ram_write(SIDE, 1);
        // The sector of the track's zone before the track
        fdc.ram_write(TRACK, 46);
        fdc.ram_write(SECTOR, 15);
        assert_eq!(fdc.validate(RWTS_READ), ERR_BAD_SECTOR);
        fdc.ram_write(SECTOR, 14);
        assert_eq!(fdc.validate(RWTS_READ), ERR_BAD_TRACK);
        fdc.ram_write(TRACK, 0);
        fdc.ram_write(SECTOR, 21);
        assert_eq!(fdc.validate(RWTS_READ), ERR_OK);
        assert_eq!(fdc.validate(RWTS_WRITE), ERR_WRITE_PROTECT);
        // A mask with other bits than the drives'
        go(&mut fdc, GO_SET_MASK, 0x01);
        assert_eq!(fdc.ram_read(ERRSTAT), ERR_BAD_MASK);
    }
}
