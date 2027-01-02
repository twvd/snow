use anyhow::{Error, Result, anyhow, bail};
use log::*;
use num::clamp;
use num_derive::FromPrimitive;
use num_traits::FromPrimitive;
use serde::{Deserialize, Serialize};
use snow_floppy::{Floppy, FloppyBitData, FloppyType};
use strum::Display;

use super::device::SwimBusDevice;
use super::stream::{FLUX_TICK_RATE, FloppyStream};
use crate::debuggable::DebuggableProperties;
use crate::devices::floppy_manager::{
    AnyFloppyDisk, FloppyActivity, FloppyDisk, FloppyDiskMut, FloppyForm,
};
use crate::devices::{
    BusKind, DeviceConfig, DeviceModel, DeviceOps, FloppyFunction, FloppyImages, FloppyInfo,
    FloppyStatus, FunctionConfig, FunctionInfo, FunctionMut, MadeDevice, ModelInfo,
};
use crate::mac::MacModel;
use crate::tickable::Ticks;
use crate::{dbgprop_bool, dbgprop_enum, dbgprop_sdec, dbgprop_udec};

/// Floppy drive types
///
/// Identification:
/// PRESENT, !READY, MFM, RDDATA1
///    0000 - 400K GCR drive
///    0001 - 4MB Typhoon drive
///    x011 - Superdrive (x depends on the HD hole of the inserted disk, if any)
///    1010 - 800K GCR drive
///    1110 - HD-20 drive
///    1111 - No drive (pull-up on the sense line)
#[derive(
    Serialize, Deserialize, PartialEq, Eq, Clone, Copy, Debug, Display, strum::IntoStaticStr,
)]
pub enum DriveType {
    GCR400K,
    GCR800K,
    /// PWM-controlled 800K drive for use in the 128K/512K
    GCR800KPWM,
    SuperDrive,
}

impl DriveType {
    pub const fn io_superdrive(self) -> bool {
        match self {
            Self::GCR400K | Self::GCR800K | Self::GCR800KPWM => false,
            Self::SuperDrive => true,
        }
    }

    pub const fn io_present(self) -> bool {
        match self {
            Self::GCR400K => false,
            Self::GCR800K | Self::GCR800KPWM => true,
            Self::SuperDrive => unreachable!(),
        }
    }

    pub const fn io_mfm(self) -> bool {
        match self {
            Self::GCR400K | Self::GCR800K | Self::GCR800KPWM => false,
            Self::SuperDrive => true,
        }
    }

    pub const fn io_rddata1(self) -> bool {
        match self {
            Self::GCR400K | Self::GCR800K | Self::GCR800KPWM => false,
            Self::SuperDrive => true,
        }
    }

    pub const fn io_ready(self) -> bool {
        match self {
            Self::GCR400K | Self::GCR800K | Self::GCR800KPWM | Self::SuperDrive => false,
        }
    }

    pub const fn is_doublesided(self) -> bool {
        match self {
            Self::GCR400K => false,
            Self::GCR800K | Self::GCR800KPWM | Self::SuperDrive => true,
        }
    }

    pub const fn has_pwm_control(self) -> bool {
        match self {
            Self::GCR400K => true,
            Self::GCR800KPWM => true,
            Self::GCR800K | Self::SuperDrive => false,
        }
    }

    /// The device model of a drive of this type
    pub const fn device_model(self) -> DeviceModel {
        match self {
            Self::GCR400K => DeviceModel::Mac400KDrive,
            Self::GCR800K => DeviceModel::Mac800KDrive,
            Self::GCR800KPWM => DeviceModel::Mac800KPwmDrive,
            Self::SuperDrive => DeviceModel::MacSuperDrive,
        }
    }

    /// The type of drive of a device model, if it is one of a Mac floppy drive
    pub const fn of_model(model: DeviceModel) -> Option<Self> {
        match model {
            DeviceModel::Mac400KDrive => Some(Self::GCR400K),
            DeviceModel::Mac800KDrive => Some(Self::GCR800K),
            DeviceModel::Mac800KPwmDrive => Some(Self::GCR800KPWM),
            DeviceModel::MacSuperDrive => Some(Self::SuperDrive),
            _ => None,
        }
    }

    pub const fn compatible_floppies(self) -> &'static [FloppyType] {
        match self {
            Self::GCR400K => &[FloppyType::Mac400K],
            Self::GCR800K => &[FloppyType::Mac400K, FloppyType::Mac800K],
            Self::GCR800KPWM => &[FloppyType::Mac400K, FloppyType::Mac800K],
            Self::SuperDrive => &[
                FloppyType::Mac400K,
                FloppyType::Mac800K,
                FloppyType::Mfm720K,
                FloppyType::Mfm144M,
            ],
        }
    }
}

/// Direction the drive head is set to step to
#[derive(
    PartialEq, Eq, Clone, Copy, Debug, Display, strum::IntoStaticStr, Serialize, Deserialize,
)]
enum HeadStepDirection {
    Up,
    Down,
}

/// Drive registers
/// Value bits: CA2 CA1 CA0 SEL
#[allow(clippy::upper_case_acronyms)]
#[derive(FromPrimitive, Debug, PartialEq, Eq)]
enum DriveReg {
    /// Head step direction
    /// 0 = track++, 1 = track--
    DIRTN = 0b0000,
    /// Disk in place
    /// 0 = disk in drive, 1 = no disk
    CISTN = 0b0001,
    /// Disk head stepping
    /// 0 = head stepping, 1 = head not stepping
    STEP = 0b0010,
    /// Disk write protect
    /// 0 = disk write protected, 1 = not write protected
    WRTPRT = 0b0011,
    /// Disk switched (?)
    /// 0 = not switched, 1 = switched
    SWITCHED = 0b0110,
    /// Disk motor running
    /// 0 = running, 1 = off
    MOTORON = 0b0100,
    /// Head at track 0
    /// 0 = track 0, 1 = other track
    TKO = 0b0101,
    /// Tachometer
    /// 60 pulses/revolution
    TACH = 0b0111,
    /// Read data, low head (GCR)
    /// Index pulse (MFM), active low
    RDDATA0 = 0b1000,
    /// Read data, upper head (GCR)
    /// Index pulse (MFM), active low
    RDDATA1 = 0b1001,
    /// SuperDrive
    SUPERDRIVE = 0b1010,
    /// MFM mode
    MFM = 0b1011,
    /// Single/double sided drive
    /// 0 = single, 1 = double
    SIDES = 0b1100,
    /// Disk ready (?)
    /// 0 = ready, 1 = not ready
    READY = 0b1101,

    /// Drive installed
    /// 0 = installed, 1 = not installed
    INSTALLED = 0b1110,

    /// REVISED/PRESENT/!HD
    PRESENTHD = 0b1111,

    /// For unknown values
    UNKNOWN,
}

/// Whether the drive register `lines` (CA2, CA1, CA0, SEL) puts the read data on RD. RD is the
/// drive's only output; the other registers put a status level on it (800K drive ERS 669-0452-A,
/// 3.1.1 and 3.2.4).
pub(super) fn selects_read_data(lines: u8) -> bool {
    matches!(
        DriveReg::from_u8(lines),
        Some(DriveReg::RDDATA0 | DriveReg::RDDATA1)
    )
}

/// Drive write registers
/// Value bits: CA2 CA1 CA0 SEL
#[allow(clippy::upper_case_acronyms)]
#[derive(FromPrimitive, Debug)]
enum DriveWriteReg {
    /// Step to higher track (track++)
    TRACKUP = 0b0000,

    /// Step to lower track (track--)
    TRACKDN = 0b1000,

    /// Step in current direction
    TRACKSTEP = 0b0010,

    /// Switch to MFM mode
    MFMMODE = 0b0011,

    /// Drive motor on
    MOTORON = 0b0100,

    /// Clear SWITCHED
    CLRSWITCHED = 0b1001,

    /// Switch to GCR mode
    GCRMODE = 0b1011,

    /// Drive motor off
    MOTOROFF = 0b1100,

    /// Eject disk
    EJECT = 0b1110,

    /// For unknown values
    UNKNOWN,
}

/// What the Mac's floppy drives accept and can do
const MAC_FLOPPY: FloppyInfo = FloppyInfo {
    images: FloppyImages::Mac,
    blank_formats: &[FloppyType::Mac800K],
    guest_ejects: true,
    rpm_control: false,
    writable: true,
    form: FloppyForm::Bits,
    short_images: &[],
};

/// The drive the Mac model has on its first connector
fn first_drive(mac: MacModel) -> Option<DeviceModel> {
    mac.floppy_drives().first().map(|(_, model)| *model)
}

fn fits_400k(mac: MacModel) -> bool {
    first_drive(mac) == Some(DeviceModel::Mac400KDrive)
}

fn fits_800k(mac: MacModel) -> bool {
    first_drive(mac) == Some(DeviceModel::Mac800KDrive)
}

/// The 800K drive with its speed set by PWM, which the 128K and 512K can be upgraded with
fn fits_800k_pwm(mac: MacModel) -> bool {
    fits_400k(mac)
}

fn fits_superdrive(mac: MacModel) -> bool {
    first_drive(mac) == Some(DeviceModel::MacSuperDrive)
}

fn create_400k(_config: &DeviceConfig) -> Result<MadeDevice> {
    Ok(MadeDevice::Swim(Box::new(FloppyDrive::new(
        DriveType::GCR400K,
    ))))
}

fn create_800k(_config: &DeviceConfig) -> Result<MadeDevice> {
    Ok(MadeDevice::Swim(Box::new(FloppyDrive::new(
        DriveType::GCR800K,
    ))))
}

fn create_800k_pwm(_config: &DeviceConfig) -> Result<MadeDevice> {
    Ok(MadeDevice::Swim(Box::new(FloppyDrive::new(
        DriveType::GCR800KPWM,
    ))))
}

fn create_superdrive(_config: &DeviceConfig) -> Result<MadeDevice> {
    Ok(MadeDevice::Swim(Box::new(FloppyDrive::new(
        DriveType::SuperDrive,
    ))))
}

pub const INFO_400K: ModelInfo = ModelInfo {
    fits: fits_400k,
    fixed: true,
    create: Some(create_400k),
    ..ModelInfo::base(
        DeviceModel::Mac400KDrive,
        "400K drive",
        BusKind::Swim,
        FunctionInfo::Floppy(FloppyInfo {
            rpm_control: true,
            ..MAC_FLOPPY
        }),
    )
};

pub const INFO_800K: ModelInfo = ModelInfo {
    fits: fits_800k,
    fixed: true,
    create: Some(create_800k),
    ..ModelInfo::base(
        DeviceModel::Mac800KDrive,
        "800K drive",
        BusKind::Swim,
        FunctionInfo::Floppy(MAC_FLOPPY),
    )
};

pub const INFO_800K_PWM: ModelInfo = ModelInfo {
    fits: fits_800k_pwm,
    fixed: true,
    create: Some(create_800k_pwm),
    ..ModelInfo::base(
        DeviceModel::Mac800KPwmDrive,
        "800K drive (PWM)",
        BusKind::Swim,
        FunctionInfo::Floppy(FloppyInfo {
            rpm_control: true,
            ..MAC_FLOPPY
        }),
    )
};

pub const INFO_SUPERDRIVE: ModelInfo = ModelInfo {
    fits: fits_superdrive,
    fixed: true,
    create: Some(create_superdrive),
    ..ModelInfo::base(
        DeviceModel::MacSuperDrive,
        "SuperDrive",
        BusKind::Swim,
        FunctionInfo::Floppy(FloppyInfo {
            blank_formats: &[FloppyType::Mac800K, FloppyType::Mfm144M],
            ..MAC_FLOPPY
        }),
    )
};

/// A single disk drive, attached to the drive controller
#[derive(Serialize, Deserialize)]
pub(crate) struct FloppyDrive {
    /// The connector the drive is on, from 0
    idx: usize,
    /// The ticks of the controller in one second
    base_frequency: Ticks,
    drive_type: DriveType,
    cycles: Ticks,

    stepdir: HeadStepDirection,
    motor: bool,

    /// The disk in the drive, the track under the heads and the position on it
    pub(super) stream: FloppyStream,

    /// The disk last ejected, until the floppy manager takes it
    #[serde(skip)]
    floppy_ejected: Option<Box<FloppyDisk<FloppyBitData>>>,

    /// True if disk was switched without eject
    switched: bool,

    /// In MFM mode (in GCR mode when false)
    mfm: bool,

    // While > cycles, the drive head is moving
    stepping: Ticks,
    // While > cycles, the drive is not ready
    // (e.g. stepping, spindle motor changing speed)
    pub(super) not_ready: Ticks,

    pwm_avg_sum: i64,
    pwm_avg_count: usize,
    pwm_dutycycle: Ticks,

    /// RPM adjustment for PWM-controlled drives
    rpm_adjustment: i32,

    /// The motor stopped since the floppy manager last asked
    #[serde(skip)]
    motor_stopped: bool,
}

impl FloppyDrive {
    /// Amount of tracks per disk side
    const DISK_TRACKS: usize = 80;

    /// Tacho pulses/disk revolution
    const TACHO_SPEED: Ticks = 60;

    /// A drive that isn't on a connector yet: `connected()` gives it its place and the
    /// frequency of its ticks
    pub fn new(drive_type: DriveType) -> Self {
        Self {
            idx: 0,
            base_frequency: 0,
            drive_type,
            cycles: 0,
            floppy_ejected: None,
            stepdir: HeadStepDirection::Up,
            stream: FloppyStream::new(drive_type.is_doublesided()),
            motor: false,
            mfm: drive_type.io_mfm(),
            switched: false,

            stepping: 0,
            not_ready: 0,

            pwm_avg_sum: 0,
            pwm_avg_count: 0,
            pwm_dutycycle: 0,
            rpm_adjustment: 0,

            motor_stopped: false,
        }
    }

    /// Returns true if drive's spindle motor is running. It runs only with a disk in: "the disk
    /// motor is turned on if a disk is in the drive" (400K drive spec 699-0285-A, 3.2.7). The
    /// specs of the 800K drive and of the SuperDrive don't say: every drive follows the 400K.
    pub(super) fn is_running(&self) -> bool {
        self.has_disk() && self.motor
    }

    /// A disk is in the drive
    pub(super) fn has_disk(&self) -> bool {
        self.stream.floppy().is_some()
    }

    /// Returns true if disk is at index (MFM only)
    #[inline(always)]
    pub(super) fn at_index(&self) -> bool {
        debug_assert!(self.mfm);

        // MFM cells are 1 us at either speed: an index pulse of ~2ms is ~2000 cells
        self.is_running() && (0..2000).contains(&self.stream.track_position)
    }

    /// Reads from the currently selected drive register
    // Silence clippy so we can write easier to understand expressions for the
    // inverse signals.
    #[allow(clippy::nonminimal_bool)]
    pub(super) fn read_sense(&self, regraw: u8) -> bool {
        let reg = DriveReg::from_u8(regraw).unwrap_or(DriveReg::UNKNOWN);

        let result = match reg {
            DriveReg::CISTN => !self.has_disk(),
            DriveReg::DIRTN => self.stepdir == HeadStepDirection::Down,
            DriveReg::SIDES => self.drive_type.is_doublesided(),
            DriveReg::MOTORON => !(self.motor && self.has_disk()),
            DriveReg::PRESENTHD => {
                if self.drive_type == DriveType::SuperDrive {
                    !self.high_density()
                } else {
                    self.drive_type.io_present()
                }
            }
            DriveReg::INSTALLED => false,
            DriveReg::READY if !self.motor => self.drive_type.io_ready(),
            // Ready needs "a diskette is in the drive" (800K drive ERS 669-0452-A, 3.2.4.12)
            DriveReg::READY if !self.has_disk() => true,
            DriveReg::READY => !(self.not_ready < self.cycles),
            DriveReg::TKO => self.stream.track != 0,
            DriveReg::STEP => !self.motor || self.stepping < self.cycles,
            DriveReg::TACH => self.get_tacho(),
            DriveReg::RDDATA0 | DriveReg::RDDATA1 if self.mfm && self.motor => !self.at_index(),
            DriveReg::RDDATA0 => self.get_head_bit(0),
            DriveReg::RDDATA1 if self.motor => self.get_head_bit(1),
            DriveReg::RDDATA1 => self.drive_type.io_rddata1(),
            DriveReg::MFM => self.mfm,
            DriveReg::SUPERDRIVE => self.drive_type.io_superdrive(),
            // Low "when a write-protected disk is in the drive, or when no disk is in the
            // drive" (400K drive spec 699-0285-A, 3.2.2; 800K drive ERS 669-0452-A, 3.2.4.9)
            DriveReg::WRTPRT => self.stream.disk().is_some_and(|disk| !disk.write_protected),
            DriveReg::SWITCHED => self.switched,
            _ => {
                warn!(
                    "Drive {}: unimplemented register read {:?} {:0b}",
                    self.idx, reg, regraw
                );
                true
            }
        };

        if reg != DriveReg::CISTN {
            //debug!("Drive {} reg read {:?} = {}", self.idx, reg, result);
        }

        result
    }

    /// Moves the drive head one step in the selected position
    fn step_head(&mut self) {
        let previous_rpm = self.get_track_rpm();

        if self.stepping > self.cycles {
            log::warn!("Head stepping before /STEP released");
        }

        match self.stepdir {
            HeadStepDirection::Up => {
                if (self.stream.track + 1) >= Self::DISK_TRACKS {
                    error!("Drive {}: head moving further than track 79!", self.idx);
                } else {
                    self.stream.step_to(self.stream.track + 1);
                }
            }
            HeadStepDirection::Down => {
                if self.stream.track == 0 {
                    // The Sony driver recalibrates some drives with 80 steps,
                    // without looking at the track 0 signal
                    trace!("Drive {}: head moving lower than track 0", self.idx);
                } else {
                    self.stream.step_to(self.stream.track - 1);
                }
            }
        }

        // /STEP stays low for 72 us at most on the 800K drives (800K drive ERS
        // 669-0452-A, 3.4.3.1). No SuperDrive specification is known; it is
        // taken to do the same, as observed: the SWIM3 steps it every 80 us and
        // watches /STEP in between (SWIM3 ERS, July 1996), and the floppy
        // driver of the Quadra 800 gives up on a step after about 0.5 ms.
        //
        // On the 400K drive:
        // * The Mac ROM runs a 434 cycle wait loop with a limit of 80,
        //   meaning we have 34720 cycles, around 4.34ms (on Mac Plus).
        // * The timing diagram in the 400K drive datasheet 3.4.4 shows /STEP
        //   stays low for 12 us to 12 ms max.
        // * The author of Applesauce shared stepping takes roughly 3ms in
        //   practice, but /READY remains low until drive speed has settled.
        //
        // 400K drive datasheet 2.3.3 also mentions 'Track-to-track step settling
        // time' of max 30ms. Assuming that's the max time for the drive to release
        // /READY.
        //
        // Mac II has issues if this is too long. 0.5ms should do..
        let step_us = match self.drive_type {
            DriveType::GCR400K => 500,
            DriveType::GCR800K | DriveType::GCR800KPWM | DriveType::SuperDrive => 72,
        };
        self.stepping = self.cycles + self.base_frequency * step_us / 1_000_000;

        if self.get_track_rpm() != previous_rpm {
            // Changed speed group
            // 400K drive datasheet 2.3.3 'Speed group to speed group motor settling
            // time' is 150ms.
            // In practice, it can be a bit more.
            self.not_ready = std::cmp::max(
                self.not_ready,
                self.cycles + (self.base_frequency / 1000 * 200),
            );
        } else {
            // Same speed group
            // Wait for 'Track-to-track step settling time'.
            self.not_ready = std::cmp::max(
                self.not_ready,
                self.cycles + (self.base_frequency / 1000 * 30),
            );
        }
    }

    /// Stops the motor
    fn stop_motor(&mut self) {
        self.motor = false;
        self.motor_stopped = true;
    }

    /// Writes to the currently selected drive register
    pub(super) fn write_drive_reg(&mut self, regraw: u8) {
        let reg = DriveWriteReg::from_u8(regraw).unwrap_or(DriveWriteReg::UNKNOWN);

        match reg {
            DriveWriteReg::MOTORON => {
                self.stream.rewind();
                self.motor = true;

                // 400K drive datasheet 2.3.3 'Motor start time' is 400ms.
                self.not_ready = self.cycles + (self.base_frequency / 1000 * 400);
            }
            DriveWriteReg::MOTOROFF => self.stop_motor(),
            DriveWriteReg::EJECT => {
                // "At the rising edge of the LSTRB, EJECT is set to high and
                // the ejection operation starts", and "The eject operation
                // will continue to completion even if /ENBL goes high" (800K
                // drive ERS 669-0452-A, 3.2.4.4 and 2.17.5). The 400K drive
                // instead needs LSTRB held for 750 ms and drops the eject
                // when disabled (400K drive spec 699-0285-A, 3.2.8): not
                // modelled, the Mac 128K and 512K hold it for 0.75 s anyway.
                if self.has_disk() {
                    self.eject();
                }
            }
            DriveWriteReg::TRACKUP => {
                self.stepdir = HeadStepDirection::Up;
            }
            DriveWriteReg::TRACKDN => {
                self.stepdir = HeadStepDirection::Down;
            }
            DriveWriteReg::TRACKSTEP => self.step_head(),
            DriveWriteReg::MFMMODE if self.drive_type == DriveType::SuperDrive => {
                self.mfm = true;
            }
            DriveWriteReg::GCRMODE if self.drive_type == DriveType::SuperDrive => {
                self.mfm = false;
            }
            DriveWriteReg::CLRSWITCHED => {
                self.switched = false;
            }
            _ => {
                warn!("Unimplemented register write {:?} {:0b}", reg, regraw);
            }
        }

        self.update_ticks_per_bit();
    }

    /// Inserts a disk into the disk drive. A disk already there is ejected first, so that its
    /// writes reach its file as at any eject.
    pub(super) fn disk_insert(&mut self, disk: FloppyDisk<FloppyBitData>) {
        if self.has_disk() {
            self.eject();
        }
        info!(
            "Drive {}: disk inserted, {} tracks, title: '{}'",
            self.idx,
            disk.data.get_track_count() * disk.data.get_side_count(),
            disk.title
        );
        // "When /WRTGATE is a zero, when /ENBL is a zero and if the inserted disk is not write
        // protected, data on WRTDATA are recorded on the disk" (800K drive ERS 669-0452-A,
        // 3.2.5). The specs of the 400K drive and of the SuperDrive don't say so. Every drive
        // gets the rule all the same: a write to a write-protected disk would reach its file.
        // The stream records nothing on a disk whose write_protected is set.
        self.stream.set_disk(Some(disk));
        self.switched = true;
        self.stream.rewind();
        // The turn of a track depends on the disk (see `turn_cells()`)
        self.update_ticks_per_bit();
        if self.motor {
            // "the disk motor is turned on if a disk is in the drive" (400K
            // drive spec 699-0285-A, 3.2.7): the new disk spins up
            self.not_ready = self.cycles + (self.base_frequency / 1000 * 400);
        }
    }

    /// The disk in the drive is a high-density one: the SuperDrive senses its HD hole
    fn high_density(&self) -> bool {
        self.stream
            .floppy()
            .is_some_and(|floppy| floppy.get_type() == FloppyType::Mfm144M)
    }

    /// The cells of a turn of the current track in the current mode. In MFM mode, a cell is
    /// 1 us (500 kbit/s): at 300 rpm on a high-density disk, at 600 rpm on a double-density
    /// one (TIL04677).
    fn turn_cells(&self) -> usize {
        let format = match (self.mfm, self.high_density()) {
            (_, true) => FloppyType::Mfm144M,
            (true, false) => FloppyType::Mfm720K,
            (false, false) => FloppyType::Mac800K,
        };
        format.get_approx_track_length(self.stream.track)
    }

    /// Gets the spindle motor speed in rounds/minute for the currently selected track
    pub fn get_track_rpm(&self) -> Ticks {
        if self.mfm {
            // SuperDrive in MFM mode, fixed speed (CAV), by the density of the disk
            // (TIL04677)
            if self.high_density() { 300 } else { 600 }
        } else if self.drive_type.has_pwm_control() {
            // Macintosh CLV
            // PWM-driven spindle motor speed control

            // Apple 3.5" single-sided drive specifications
            // 2.17.1.a: Track 0: 9.4% duty cycle: 305 - 380rpm
            const DUTY_T0: Ticks = 9;
            const SPEED_T0: Ticks = (380 + 305) / 2;
            // 2.17.2.b: Track 79: 91% duty cycle: 625 - 780rpm
            const DUTY_T79: Ticks = 91;
            const SPEED_T79: Ticks = (625 + 780) / 2;

            if self.pwm_dutycycle < DUTY_T0 {
                return 0;
            }
            let base_rpm = ((self.pwm_dutycycle - DUTY_T0) * (SPEED_T79 * 100 + SPEED_T0 * 100)
                / (DUTY_T79 - DUTY_T0))
                / 100
                + SPEED_T0;

            // Apply RPM adjustment only for PWM-controlled drives
            (base_rpm as i32 + self.rpm_adjustment).max(0) as Ticks
        } else {
            // Macintosh CLV
            // Automatic spindle motor speed control
            self.get_zone_rpm()
        }
    }

    /// Gets the speed of the current track's zone, the speed a disk turns at on a drive that
    /// sets it itself (Apple 3.5" single-sided drive specifications, appendix B, speed 1)
    fn get_zone_rpm(&self) -> Ticks {
        match self.stream.track {
            0..=15 => 394,
            16..=31 => 429,
            32..=47 => 472,
            48..=63 => 525,
            64..=79 => 590,
            _ => unreachable!(),
        }
    }

    /// Gets the ticks of a turn of the disk at the current track's speed
    pub fn get_turn_ticks(&self) -> Ticks {
        match self.get_track_rpm() {
            0 => Ticks::MAX,
            rpm => self.base_frequency * 60 / rpm,
        }
    }

    /// Gets the amount of ticks a physical bit is under the drive head
    pub fn get_ticks_per_bit(&self) -> Ticks {
        self.stream.ticks_per_bit()
    }

    pub(super) fn update_ticks_per_bit(&mut self) {
        let turn_cells = self.turn_cells();
        // Only the SuperDrive formats a double-density disk in either mode, GCR or MFM
        self.stream.turn_cells = if self.drive_type == DriveType::SuperDrive && !self.high_density()
        {
            turn_cells
        } else {
            0
        };
        self.stream.minute_ticks = self.base_frequency * 60;
        self.stream.rpm = if self.stream.floppy().is_some() {
            self.get_track_rpm()
        } else {
            0
        };
        // A flux track holds the intervals of a disk that turned at the zone's speed
        self.stream.flux_step =
            FLUX_TICK_RATE * self.get_track_rpm() as i64 / self.get_zone_rpm() as i64;
        self.stream.ticks_per_bit = if self.stream.floppy().is_none() || self.get_track_rpm() == 0 {
            Ticks::MAX
        } else {
            ((self.base_frequency * 60) / self.get_track_rpm() / turn_cells as u64) + 1
        };
    }

    /// Gets the current state of the TACH (spindle motor tachometer) signal
    pub fn get_tacho(&self) -> bool {
        if !self.is_running() || self.get_track_rpm() == 0 {
            return false;
        }

        // 60 pulses a turn (800K drive ERS 669-0452-A, 3.2.4.11): on a bitstream
        // track, from where the disk is in its turn under the head that counts it
        let bits = self.stream.position_bits;
        if bits != 0
            && self
                .stream
                .track_bits(self.stream.selected_head())
                .is_some()
        {
            let position = (self.stream.track_position % bits) as Ticks;
            let edge = position * Self::TACHO_SPEED * 2 / bits as Ticks;
            return !edge.is_multiple_of(2);
        }

        // The disk spins at 390-605rpm
        // Each rotation produces 60 tacho pulses (= 120 edges)
        let pulses_per_min = self.get_track_rpm() * Self::TACHO_SPEED;
        let edges_per_min = pulses_per_min * 2;
        let ticks_per_min = self.base_frequency * 60;
        let ticks_per_edge = ticks_per_min / edges_per_min;
        !(self.cycles / ticks_per_edge).is_multiple_of(2)
    }

    /// Gets the physical disk bit currently under a head
    fn get_head_bit(&self, head: usize) -> bool {
        // No disk, no flux transitions: the line stays at one level
        if !self.has_disk() {
            return true;
        }
        // A disk that doesn't turn gives no transition
        if !self.is_running() {
            return false;
        }
        // Garbage if drive is not yet ready
        if self.not_ready > self.cycles {
            return self.stream.weak_bit();
        }
        self.stream.rd_pulse(head)
    }
}

impl FloppyFunction for FloppyDrive {
    fn status(&self) -> FloppyStatus {
        let disk = self.stream.disk();
        FloppyStatus {
            disk: disk.map(|disk| disk.id),
            title: disk.map_or_else(String::new, |disk| disk.title.clone()),
            image: disk.and_then(|disk| disk.image_path()),
            ejected: disk.is_none(),
            dirty: disk.is_some_and(|disk| disk.dirty),
            writeback_supported: disk.is_some_and(|disk| disk.can_write_back()),
            writeback_enabled: disk.is_some_and(|disk| disk.writeback),
            last_ejected: None,
        }
    }

    fn eject(&mut self) {
        let Some(disk) = self.stream.set_disk(None) else {
            return;
        };
        info!("Drive {}: disk ejected", self.idx);
        self.switched = true;
        self.mfm = self.drive_type.io_mfm();
        // The disk itself, not a copy: the drive holds nothing now
        self.floppy_ejected = Some(Box::new(disk));
    }

    fn insert(&mut self, disk: AnyFloppyDisk) -> Result<(), (AnyFloppyDisk, Error)> {
        match disk {
            AnyFloppyDisk::Bits(disk) if disk.data.get_type() == FloppyType::Twiggy => {
                let e = anyhow!(
                    "'{}' is a Twiggy disk: a Mac drive can't take it",
                    disk.title
                );
                Err((AnyFloppyDisk::Bits(disk), e))
            }
            // Not even a SuperDrive reads one
            AnyFloppyDisk::Bits(disk) if disk.data.get_type() == FloppyType::Mfm288M => {
                let e = anyhow!(
                    "'{}' is a 2.88MB disk: a Mac drive can't read it",
                    disk.title
                );
                Err((AnyFloppyDisk::Bits(disk), e))
            }
            AnyFloppyDisk::Bits(disk) => {
                self.disk_insert(*disk);
                Ok(())
            }
            other => Err((other, anyhow!("A Mac drive takes disks of bits"))),
        }
    }

    fn take_ejected(&mut self) -> Option<AnyFloppyDisk> {
        self.floppy_ejected.take().map(AnyFloppyDisk::Bits)
    }

    fn disk_mut(&mut self) -> Option<FloppyDiskMut<'_>> {
        self.stream.disk_mut().map(FloppyDiskMut::Bits)
    }

    fn take_activity(&mut self) -> FloppyActivity {
        FloppyActivity {
            stopped: std::mem::take(&mut self.motor_stopped),
        }
    }

    fn seed_weak_bits(&mut self, seed: Option<u64>) {
        self.stream
            .seed_weak_bits(seed.map(|s| s.wrapping_add(self.idx as u64 + 1)));
    }

    fn set_rpm_adjustment(&mut self, rpm: i32) -> Result<()> {
        if !self.drive_type.has_pwm_control() {
            bail!("The speed of this drive can't be adjusted");
        }
        self.rpm_adjustment = rpm;
        self.update_ticks_per_bit();
        Ok(())
    }
}

impl DeviceOps for FloppyDrive {
    fn info(&self) -> &'static ModelInfo {
        match self.drive_type {
            DriveType::GCR400K => &INFO_400K,
            DriveType::GCR800K => &INFO_800K,
            DriveType::GCR800KPWM => &INFO_800K_PWM,
            DriveType::SuperDrive => &INFO_SUPERDRIVE,
        }
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Floppy
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Floppy(self)
    }

    fn debug_properties(&self) -> DebuggableProperties {
        use crate::debuggable::*;

        vec![
            dbgprop_enum!("Type", self.drive_type),
            dbgprop_bool!("Disk inserted", self.has_disk()),
            dbgprop_bool!("Disk switched", self.switched),
            dbgprop_bool!("MFM mode", self.mfm),
            dbgprop_bool!("Motor on", self.motor),
            dbgprop_enum!("Head step direction", self.stepdir),
            dbgprop_udec!(
                "Head stepping timer",
                self.stepping.saturating_sub(self.cycles)
            ),
            dbgprop_udec!(
                "Not-ready timer",
                self.not_ready.saturating_sub(self.cycles)
            ),
            dbgprop_udec!("Track", self.stream.track),
            dbgprop_udec!("Track position", self.stream.track_position),
            dbgprop_bool!("Index signal", self.mfm && self.at_index()),
            dbgprop_udec!("Track RPM", self.get_track_rpm()),
            dbgprop_udec!("Ticks per bit", self.get_ticks_per_bit()),
            dbgprop_udec!("Ticks per turn", self.get_turn_ticks()),
            dbgprop_sdec!("Flux transition len", self.stream.flux_ticks.into()),
            dbgprop_sdec!(
                "Flux transition left",
                self.stream.flux_left / self.stream.tick_rate as i64
            ),
            dbgprop_udec!("PWM dutycycle", self.pwm_dutycycle),
        ]
    }
}

#[typetag::serde]
impl SwimBusDevice for FloppyDrive {
    /// "When the drive is disabled (/ENBL high), /MOTORON is set to a one" (400K drive spec
    /// 699-0285-A, 3.2.7; 800K drive ERS 669-0452-A, 3.2.4.3): the motor stops, and stays off
    /// until the next motor-on command
    fn disable(&mut self) {
        if self.motor {
            self.stop_motor();
        }
    }

    fn connected(&mut self, connector: usize, tick_rate: Ticks) {
        self.idx = connector;
        self.base_frequency = tick_rate;
        self.stream.tick_rate = tick_rate;
    }

    fn set_lines(&mut self, _lines: u8) {}

    fn strobe(&mut self, lines: u8) -> bool {
        self.write_drive_reg(lines);
        false
    }

    fn sense(&self, lines: u8) -> bool {
        self.read_sense(lines)
    }

    fn set_pwm(&mut self, pulse: u8) {
        if !self.drive_type.has_pwm_control() {
            return;
        }

        self.pwm_avg_sum += i64::from(pulse);
        self.pwm_avg_count += 1;
        if self.pwm_avg_count >= 100 {
            let idx = clamp(
                self.pwm_avg_sum / (self.pwm_avg_count as i64 / 10) - 11,
                0,
                399,
            );
            self.pwm_dutycycle = ((idx * 100) / 419) as Ticks;
            self.update_ticks_per_bit();
            self.pwm_avg_sum = 0;
            self.pwm_avg_count = 0;
        }
    }

    fn tick(&mut self, ticks: Ticks) {
        self.cycles += ticks;
    }

    #[inline]
    fn stream(&mut self) -> Option<&mut FloppyStream> {
        self.stream.spinning = self.is_running();
        self.stream.not_ready = self.not_ready > self.cycles;
        Some(&mut self.stream)
    }

    #[cfg(test)]
    fn as_floppy_drive(&mut self) -> &mut FloppyDrive {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::floppy_manager::{FloppyAccessMode, FloppyManager};
    use snow_floppy::TrackType;
    use snow_floppy::loaders::{Autodetect, FloppyImageLoader, FloppyImageSaver, Moof};
    use std::path::{Path, PathBuf};

    const BASE_FREQUENCY: Ticks = 8_000_000;

    /// A drive on a connector of a controller
    fn drive(connector: usize, drive_type: DriveType) -> FloppyDrive {
        let mut drv = FloppyDrive::new(drive_type);
        drv.connected(connector, BASE_FREQUENCY);
        drv
    }

    /// The /TACH edges in a turn of the disk on a track
    fn tacho_edges_in_a_turn(track: usize) -> usize {
        let mut drv = drive(0, DriveType::GCR800K);
        drv.stream.set_disk(Some(blank("", false)));
        drv.motor = true;
        drv.stream.track = track;
        let Some(bits) = drv.stream.track_bits(0) else {
            unreachable!()
        };
        drv.stream.position_bits = bits;

        let mut last = drv.get_tacho();
        let mut edges = 0;
        for position in 0..bits {
            drv.stream.track_position = position;
            if drv.get_tacho() != last {
                edges += 1;
                last = drv.get_tacho();
            }
        }
        edges
    }

    #[test]
    fn disk_keeps_its_angle_on_another_track() {
        let mut drv = drive(0, DriveType::GCR800K);
        drv.stream.set_disk(Some(blank("", false)));
        drv.motor = true;
        drv.stream.track = 15;
        let outer = drv.stream.track_bits(0).unwrap();
        drv.stream.position_bits = outer;
        drv.stream.track_position = outer / 2;

        drv.stream.track = 16;
        let inner = drv.stream.track_bits(0).unwrap();
        assert_ne!(inner, outer);
        drv.stream.next_bit(0);
        assert_eq!(drv.stream.track_position, inner / 2 + 1);
    }

    #[test]
    fn disk_double_tacho_outer() {
        assert_eq!(tacho_edges_in_a_turn(0), 119);
    }

    #[test]
    fn disk_double_tacho_inner() {
        assert_eq!(tacho_edges_in_a_turn(79), 119);
    }

    /// A blank 800K disk with no file
    fn blank(title: &str, write_protected: bool) -> FloppyDisk<FloppyBitData> {
        FloppyDisk::bits(
            FloppyBitData::new(FloppyType::Mac800K, title),
            None,
            write_protected,
        )
    }

    /// The disk taken from a drive, as a disk of bits
    fn bits(disk: AnyFloppyDisk) -> FloppyDisk<FloppyBitData> {
        let AnyFloppyDisk::Bits(disk) = disk else {
            panic!("Not a disk of bits");
        };
        *disk
    }

    #[test]
    fn insert_spins_up() {
        let mut drv = drive(0, DriveType::GCR800K);
        drv.disk_insert(blank("", false));
        // MOTORON, then let it spin up
        drv.write_drive_reg(0b0100);
        drv.cycles = BASE_FREQUENCY;
        assert!(drv.not_ready < drv.cycles);

        // The motor stays on across an eject: the next disk spins up
        drv.eject();
        drv.disk_insert(blank("", false));
        assert!(drv.not_ready > drv.cycles);
    }

    /// A folder of its own for a test, removed when the test is done
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("snow_drive_{}_{}", name, std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// A blank 800K disk in a MOOF file, a format that can be written back
        fn moof(&self) -> PathBuf {
            let path = self.0.join("disk.moof");
            Moof::save_file(
                &FloppyBitData::new(FloppyType::Mac800K, "disk"),
                &path.to_string_lossy(),
            )
            .unwrap();
            path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The bit under the head of a drive that was just made, as an image file has it
    fn file_bit(path: &Path) -> bool {
        let image = Autodetect::load_file(&path.to_string_lossy()).unwrap();
        image.get_track_bit(0, 4, 0)
    }

    /// Writes the bit under the head of a drive that was just made, changing its value, and
    /// returns the new value. A blank disk reads as noise.
    fn flip_bit(drv: &mut FloppyDrive) -> bool {
        let bit = !drv.stream.floppy().unwrap().get_track_bit(0, 4, 0);
        drv.stream.write_bit(0, bit);
        bit
    }

    const MOTOROFF: u8 = 0b1100;

    /// A Mac drive and the floppy manager that loads its files
    fn loaded(path: &Path, write_protected: bool) -> (FloppyManager, FloppyDrive) {
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        manager
            .load(
                &MAC_FLOPPY,
                &mut drv,
                path,
                FloppyAccessMode::from_read_only(write_protected),
                &[],
            )
            .unwrap();
        (manager, drv)
    }

    /// The image file of the disk of a drive, as a file in use for the floppy manager
    fn in_use(drv: &mut FloppyDrive) -> Vec<PathBuf> {
        vec![
            drv.disk_mut()
                .unwrap()
                .image()
                .unwrap()
                .path()
                .to_path_buf(),
        ]
    }

    #[test]
    fn an_image_is_in_one_drive_only() {
        let dir = TestDir::new("twice");
        let path = dir.moof();
        let mut manager = FloppyManager::default();
        let mut one = drive(0, DriveType::GCR800K);
        let mut two = drive(1, DriveType::GCR800K);
        for one_wp in [false, true] {
            manager
                .load(
                    &MAC_FLOPPY,
                    &mut one,
                    &path,
                    FloppyAccessMode::from_read_only(one_wp),
                    &[],
                )
                .unwrap();
            for two_wp in [false, true] {
                let e = manager.load(
                    &MAC_FLOPPY,
                    &mut two,
                    &path,
                    FloppyAccessMode::from_read_only(two_wp),
                    &in_use(&mut one),
                );
                let e = e.unwrap_err().to_string();
                assert_eq!(e, "This image is already in a drive");
                assert!(two.status().ejected);
            }
        }
    }

    /// Ejects the disk of a drive, and gives it to the floppy manager, as after a batch
    fn eject(manager: &mut FloppyManager, drv: &mut FloppyDrive) {
        drv.eject();
        let slot = (drv.idx + 1).to_string();
        manager.take_ejected("SWIM", &slot, drv).unwrap().1.unwrap();
    }

    #[test]
    fn a_disk_pushed_out_with_its_writes_is_kept() {
        let dir = TestDir::new("kept");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        let bit = flip_bit(&mut drv);
        eject(&mut manager, &mut drv);
        // Another disk pushes it out of the last ejected slot
        manager
            .insert_blank(&MAC_FLOPPY, &mut drv, FloppyType::Mac800K)
            .unwrap();
        eject(&mut manager, &mut drv);
        assert_eq!(file_bit(&path), !bit);

        // Loading its file again gives it back, with its writes
        manager
            .load(
                &MAC_FLOPPY,
                &mut drv,
                &path,
                FloppyAccessMode::NoWriteback,
                &[],
            )
            .unwrap();
        assert!(drv.status().dirty);
        assert_eq!(drv.stream.floppy().unwrap().get_track_bit(0, 4, 0), bit);
    }

    #[test]
    fn the_kept_disks_are_listed_inserted_written_and_forgotten() {
        let dir = TestDir::new("keptlist");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        let bit = flip_bit(&mut drv);
        eject(&mut manager, &mut drv);
        manager
            .insert_blank(&MAC_FLOPPY, &mut drv, FloppyType::Mac800K)
            .unwrap();
        flip_bit(&mut drv);
        eject(&mut manager, &mut drv);
        // A third disk pushes the blank disk out
        manager
            .insert_blank(&MAC_FLOPPY, &mut drv, FloppyType::Mac800K)
            .unwrap();
        eject(&mut manager, &mut drv);

        let kept = manager.kept();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].path.as_deref(), Some(path.as_path()));
        assert_eq!(kept[1].title, "Blank disk 1");
        assert_eq!(kept[1].path, None);

        // In a drive, and out again
        manager
            .insert_kept_disk(
                &MAC_FLOPPY,
                &mut drv,
                kept[1].id,
                FloppyAccessMode::NoWriteback,
                &[],
            )
            .unwrap();
        assert_eq!(drv.status().title, "Blank disk 1");
        assert_eq!(manager.kept().len(), 1);

        // Its writes to its file: no longer kept
        manager.write_kept(kept[0].id, &[]).unwrap();
        assert_eq!(file_bit(&path), bit);
        assert!(manager.kept().is_empty());

        // A blank disk saved to a file becomes the disk of the file
        eject(&mut manager, &mut drv);
        manager
            .insert_blank(&MAC_FLOPPY, &mut drv, FloppyType::Mac800K)
            .unwrap();
        eject(&mut manager, &mut drv);
        let id = manager.kept()[0].id;
        manager
            .save_kept(id, &dir.0.join("blank.moof"), false, &[])
            .unwrap();
        assert!(manager.kept().is_empty());

        manager.forget_all_kept();
        assert!(manager.write_kept(id, &[]).is_err());
    }

    #[test]
    fn a_last_ejected_disk_with_writes_is_listed_with_the_kept_disks() {
        let dir = TestDir::new("keptlast");
        let path = dir.moof();
        let (mut manager, mut one) = loaded(&path, false);
        let mut two = drive(1, DriveType::GCR800K);
        let bit = flip_bit(&mut one);
        eject(&mut manager, &mut one);
        let kept = manager.kept();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path.as_deref(), Some(path.as_path()));

        // In another drive, and out again
        manager
            .insert_kept_disk(
                &MAC_FLOPPY,
                &mut two,
                kept[0].id,
                FloppyAccessMode::NoWriteback,
                &[],
            )
            .unwrap();
        assert!(two.status().dirty);
        assert!(manager.kept().is_empty());
        assert!(manager.find_last_ejected("SWIM", "1").is_none());
        eject(&mut manager, &mut two);

        // A copy leaves it kept, with its file
        let id = manager.kept()[0].id;
        manager
            .save_kept(id, &dir.0.join("copy.moof"), true, &[])
            .unwrap();
        assert_eq!(manager.kept()[0].path.as_deref(), Some(path.as_path()));

        // Written to its file, it stays the last ejected disk of its drive
        manager.write_kept(id, &[]).unwrap();
        assert_eq!(file_bit(&path), bit);
        assert!(manager.kept().is_empty());
        assert!(manager.find_last_ejected("SWIM", "2").is_some());

        // Forgotten with the others
        manager
            .insert_blank(&MAC_FLOPPY, &mut one, FloppyType::Mac800K)
            .unwrap();
        flip_bit(&mut one);
        eject(&mut manager, &mut one);
        assert_eq!(manager.kept()[0].title, "Blank disk 1");
        assert_eq!(manager.kept()[0].path, None);
        manager.forget_all_kept();
        assert!(manager.kept().is_empty());
        assert!(manager.find_last_ejected("SWIM", "1").is_none());
        assert!(manager.find_last_ejected("SWIM", "2").is_some());
    }

    #[test]
    fn a_disk_is_written_to_its_file_on_request() {
        let dir = TestDir::new("write");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        let bit = flip_bit(&mut drv);
        assert!(!drv.status().writeback_enabled);
        manager.write(&mut drv).unwrap();
        assert_eq!(file_bit(&path), bit);
        assert!(!drv.status().dirty);
    }

    #[test]
    fn the_last_ejected_disk_of_a_file_goes_in_another_drive() {
        let dir = TestDir::new("moved");
        let path = dir.moof();
        let (mut manager, mut one) = loaded(&path, false);
        let mut two = drive(1, DriveType::GCR800K);
        let bit = flip_bit(&mut one);
        eject(&mut manager, &mut one);

        manager
            .load(
                &MAC_FLOPPY,
                &mut two,
                &path,
                FloppyAccessMode::NoWriteback,
                &[],
            )
            .unwrap();
        assert_eq!(two.stream.floppy().unwrap().get_track_bit(0, 4, 0), bit);
        assert!(manager.find_last_ejected("SWIM", "1").is_none());
    }

    #[test]
    fn a_kept_disk_isnt_loaded_write_protected() {
        let dir = TestDir::new("keptwp");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        flip_bit(&mut drv);
        eject(&mut manager, &mut drv);

        let e = manager.load(
            &MAC_FLOPPY,
            &mut drv,
            &path,
            FloppyAccessMode::WriteProtected,
            &[],
        );
        let e = e.unwrap_err().to_string();
        assert!(e.contains("has writes that aren't saved"), "{e}");
        assert!(drv.status().ejected);
        assert!(manager.find_last_ejected("SWIM", "1").is_some());
    }

    #[test]
    fn a_kept_disk_isnt_loaded_with_writeback() {
        let dir = TestDir::new("keptwb");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        let bit = flip_bit(&mut drv);
        eject(&mut manager, &mut drv);

        let e = manager.load(
            &MAC_FLOPPY,
            &mut drv,
            &path,
            FloppyAccessMode::Writeback,
            &[],
        );
        let e = e.unwrap_err().to_string();
        assert!(e.starts_with("Writeback unavailable"), "{e}");
        // It went in with its writes, and they don't go to the file
        let status = drv.status();
        assert!(status.dirty && !status.writeback_enabled);
        assert_eq!(drv.stream.floppy().unwrap().get_track_bit(0, 4, 0), bit);
        assert_eq!(file_bit(&path), !bit);
    }

    #[test]
    fn a_mac_drive_refuses_a_twiggy_disk() {
        let data = vec![0x5A; FloppyType::Twiggy.get_logical_size()];
        let sectors = snow_floppy::FloppySectorData::new(&data, "Disk").unwrap();
        let bits = sectors.encode().unwrap();

        // A kept disk stays sectors, which can be saved
        let disk = AnyFloppyDisk::Sectors(Box::new(FloppyDisk::sectors(sectors, None, false)));
        let Err((AnyFloppyDisk::Sectors(disk), e)) = disk.convert_for_drive(FloppyForm::Bits)
        else {
            panic!("Converted");
        };
        assert!(e.to_string().contains("Twiggy"));
        assert_eq!(disk.data.data, data);

        // An image is loaded as bits
        let mut drv = FloppyDrive::new(DriveType::GCR800K);
        let disk = AnyFloppyDisk::Bits(Box::new(FloppyDisk::bits(bits, None, false)));
        let (_, e) = FloppyFunction::insert(&mut drv, disk).err().unwrap();
        assert!(e.to_string().contains("Twiggy"));
        assert!(drv.disk_mut().is_none());
    }

    #[test]
    fn a_disk_changes_form_between_drives() {
        // Into sectors, with what goes with it
        let data: Vec<u8> = (0..819200).map(|i| (i / 512) as u8).collect();
        let mut bits = FloppyDisk::bits(
            snow_floppy::FloppySectorData::new(&data, "Disk")
                .unwrap()
                .encode()
                .unwrap(),
            None,
            false,
        );
        // Set as is: a disk with no file can't have writeback otherwise
        bits.writeback = true;
        let disk = AnyFloppyDisk::Bits(Box::new(bits));
        let AnyFloppyDisk::Sectors(sectors) =
            disk.convert_for_drive(FloppyForm::Sectors).ok().unwrap()
        else {
            panic!("Not sectors");
        };
        assert_eq!(sectors.data.data, data);
        assert!(sectors.writeback);

        // A disk on which a sector can't be read stays bits
        let mut damaged = sectors.data.encode().unwrap();
        for i in 2000..2008 {
            let bit = damaged.get_track_bit(0, 3, i);
            damaged.set_track_bit(0, 3, i, !bit);
        }
        let damaged = AnyFloppyDisk::Bits(Box::new(FloppyDisk::bits(damaged, None, false)));
        let Err((AnyFloppyDisk::Bits(_), _)) = damaged.convert_for_drive(FloppyForm::Sectors)
        else {
            panic!("Converted");
        };

        // A blank disk stays blank, there and back
        let blank = AnyFloppyDisk::Bits(Box::new(blank("blank", false)));
        let blank = blank.convert_for_drive(FloppyForm::Sectors).ok().unwrap();
        let AnyFloppyDisk::Sectors(sectors) = &blank else {
            panic!("Not sectors");
        };
        assert!(!sectors.data.is_sector_formatted(0));
        let blank = blank.convert_for_drive(FloppyForm::Bits).ok().unwrap();
        let AnyFloppyDisk::Bits(bits) = &blank else {
            panic!("Not bits");
        };
        assert!(!bits.data.decode().unwrap().is_sector_formatted(0));
    }

    #[test]
    fn a_disk_isnt_saved_as_the_file_of_another_drive() {
        let dir = TestDir::new("saveinuse");
        let path = dir.moof();
        let (mut manager, mut one) = loaded(&path, false);
        let mut two = drive(1, DriveType::GCR800K);
        manager
            .insert_blank(&MAC_FLOPPY, &mut two, FloppyType::Mac800K)
            .unwrap();
        let e = manager.save_as(&mut two, &path, &in_use(&mut one));
        assert_eq!(
            e.unwrap_err().to_string(),
            "This image is already in a drive"
        );
        assert_eq!(two.status().image, None);
    }

    #[test]
    fn a_load_drops_the_last_ejected_disk_of_its_file() {
        let dir = TestDir::new("backagain");
        let path = dir.moof();
        let (mut manager, mut one) = loaded(&path, false);
        let mut two = drive(1, DriveType::GCR800K);
        one.disk_mut().unwrap().set_writeback(true).unwrap();
        flip_bit(&mut one);
        eject(&mut manager, &mut one);
        manager
            .load(
                &MAC_FLOPPY,
                &mut two,
                &path,
                FloppyAccessMode::NoWriteback,
                &[],
            )
            .unwrap();

        // Its writes are in the file: it would bring back an old copy of the disk of two
        assert!(manager.find_last_ejected("SWIM", "1").is_none());
        let e = manager.reinsert(&MAC_FLOPPY, "SWIM", "1", &mut one, &in_use(&mut two));
        assert!(e.is_err());
        assert!(one.status().ejected);
    }

    #[test]
    fn a_reload_writes_the_disk_back_first() {
        let dir = TestDir::new("reload");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        drv.disk_mut().unwrap().set_writeback(true).unwrap();
        let bit = flip_bit(&mut drv);
        manager
            .load(
                &MAC_FLOPPY,
                &mut drv,
                &path,
                FloppyAccessMode::NoWriteback,
                &[],
            )
            .unwrap();
        assert_eq!(file_bit(&path), bit);
        assert_eq!(drv.stream.floppy().unwrap().get_track_bit(0, 4, 0), bit);
        // The disk it replaced isn't kept: the file holds all of it
        assert!(manager.take_ejected("SWIM", "1", &mut drv).is_none());
        assert!(manager.find_last_ejected("SWIM", "1").is_none());

        // With writes that aren't saved, the disk stays as it was: the writeback asked for with
        // the load isn't for it
        flip_bit(&mut drv);
        let e = manager.load(
            &MAC_FLOPPY,
            &mut drv,
            &path,
            FloppyAccessMode::Writeback,
            &[],
        );
        assert_eq!(
            e.unwrap_err().to_string(),
            "'disk' is in the drive, with writes that aren't saved"
        );
        assert!(drv.status().dirty);
        assert!(!drv.status().writeback_enabled);
        assert_eq!(file_bit(&path), bit);
    }

    #[test]
    fn a_save_over_a_kept_disk_takes_its_file() {
        let dir = TestDir::new("saveover");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        flip_bit(&mut drv);
        eject(&mut manager, &mut drv);
        manager
            .insert_blank(&MAC_FLOPPY, &mut drv, FloppyType::Mac800K)
            .unwrap();

        // Not written while its file is in a drive
        let drives = [path.clone()];
        let id = manager.kept()[0].id;
        let e = manager.write_kept(id, &drives).unwrap_err();
        assert_eq!(e.to_string(), "This image is already in a drive");

        // It keeps its writes, with no file
        manager.save_as(&mut drv, &path, &[]).unwrap();
        let kept = manager.kept();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].title, "disk");
        assert_eq!(kept[0].path, None);
    }

    #[test]
    fn a_copy_of_a_disk_isnt_saved_to_its_own_file() {
        let dir = TestDir::new("copyself");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        let bit = flip_bit(&mut drv);
        let e = manager.save_copy(&mut drv, &path, &[]).unwrap_err();
        assert_eq!(e.to_string(), "This is the image of the disk");
        assert_eq!(file_bit(&path), !bit);
    }

    #[test]
    fn a_write_protected_disk_isnt_saved_to_its_own_file() {
        let dir = TestDir::new("savelocked");
        let path = dir.moof();
        let bytes = std::fs::read(&path).unwrap();
        let (mut manager, mut drv) = loaded(&path, true);
        assert!(drv.stream.disk().unwrap().write_protected);

        let e = manager.save_as(&mut drv, &path, &[]).unwrap_err();
        assert_eq!(e.to_string(), "The disk is write-protected");
        assert!(std::fs::read(&path).unwrap() == bytes);

        // Another file is fine
        let other = dir.0.join("other.moof");
        manager.save_as(&mut drv, &other, &[]).unwrap();
        assert!(other.exists());
        assert!(std::fs::read(&path).unwrap() == bytes);
    }

    #[test]
    fn load_puts_the_disk_of_a_file_in_the_drive() {
        let dir = TestDir::new("load");
        let (_, drv) = loaded(&dir.moof(), false);
        let status = drv.status();
        assert!(!status.ejected);
        assert!(!status.dirty);
        assert_eq!(status.title, "disk");
        assert!(status.writeback_supported);
        assert!(!status.writeback_enabled);
        assert!(!drv.stream.disk().unwrap().write_protected);

        // A write-protected disk has no writeback
        let (_, mut drv) = loaded(&dir.moof(), true);
        assert!(drv.stream.disk().unwrap().write_protected);
        assert!(!drv.status().writeback_supported);
        assert!(drv.disk_mut().unwrap().set_writeback(true).is_err());
    }

    #[test]
    fn load_refuses_a_missing_file() {
        let dir = TestDir::new("refuse");
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        let path = dir.0.join("none.moof");
        let e = manager
            .load(
                &MAC_FLOPPY,
                &mut drv,
                &path,
                FloppyAccessMode::NoWriteback,
                &[],
            )
            .unwrap_err();
        assert!(e.to_string().starts_with("Cannot load image"));
        assert!(drv.status().ejected);
    }

    #[test]
    fn load_with_writeback_turns_it_on_for_the_new_disk_only() {
        let dir = TestDir::new("loadwb");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        // A refused load leaves the disk in the drive as it was, writeback included
        let none = dir.0.join("none.moof");
        let e = manager.load(
            &MAC_FLOPPY,
            &mut drv,
            &none,
            FloppyAccessMode::Writeback,
            &[],
        );
        assert!(e.is_err());
        assert_eq!(drv.status().title, "disk");
        assert!(!drv.status().writeback_enabled);

        manager
            .load(
                &MAC_FLOPPY,
                &mut drv,
                &path,
                FloppyAccessMode::Writeback,
                &[],
            )
            .unwrap();
        assert!(drv.status().writeback_enabled);
    }

    #[test]
    fn a_400k_disk_has_two_sides() {
        let mut drv = drive(0, DriveType::GCR800K);
        let disk = FloppyDisk::bits(FloppyBitData::new(FloppyType::Mac400K, ""), None, false);
        drv.disk_insert(disk);
        assert_eq!(drv.stream.head(true), 1);
        let bit = |drv: &FloppyDrive, side| {
            let stream = &drv.stream;
            let floppy = stream.floppy().unwrap();
            floppy.get_track_bit(side, stream.track, stream.track_position)
        };
        let (side0, side1) = (bit(&drv, 0), bit(&drv, 1));
        drv.stream.write_bit(1, !side1);
        assert_eq!(bit(&drv, 0), side0);
        assert_eq!(bit(&drv, 1), !side1);

        // Only the drive lacks the upper head
        let mut drv = drive(1, DriveType::GCR400K);
        let disk = FloppyDisk::bits(FloppyBitData::new(FloppyType::Mac800K, ""), None, false);
        drv.disk_insert(disk);
        assert_eq!(drv.stream.head(true), 0);
    }

    #[test]
    fn the_seed_sets_the_noise_of_an_unwritten_side() {
        let read = |seed| {
            let mut drv = drive(0, DriveType::GCR800K);
            let disk = FloppyDisk::bits(FloppyBitData::new(FloppyType::Mac400K, ""), None, false);
            drv.disk_insert(disk);
            drv.stream.not_ready = false;
            drv.stream.seed_weak_bits(Some(seed));
            (0..1000)
                .map(|_| drv.stream.next_bit(1))
                .collect::<Vec<_>>()
        };
        let noise = read(0);
        assert!(noise.contains(&true) && noise.contains(&false));
        assert_eq!(noise, read(0));
        assert_ne!(noise, read(1));
    }

    #[test]
    fn a_400k_flux_disk_has_noise_on_its_other_side() {
        let mut drv = drive(0, DriveType::GCR800K);
        let data = Moof::load(&flux_400k(), None).unwrap();
        drv.disk_insert(FloppyDisk::bits(data, None, false));
        drv.stream.track = 0;
        assert_eq!(drv.stream.track_type(0), TrackType::Flux);
        assert_eq!(drv.stream.track_type(1), TrackType::Bitstream);

        // The heads take turns: the position is in bits for one, in transitions for the other
        for _ in 0..3 {
            for _ in 0..1000 {
                drv.stream.next_bit(1);
            }
            drv.stream.next_transition(0);
            assert!(drv.stream.track_position < 200);
        }
    }

    /// A 400K MOOF image whose track 0 holds flux transitions, one every 4 µs
    fn flux_400k() -> Vec<u8> {
        let mut file = b"MOOF\xFF\n\r\n\0\0\0\0".to_vec();
        // INFO: version 1, a 400K disk, 4 µs bit cells
        file.extend(b"INFO");
        file.extend(60u32.to_le_bytes());
        let mut info = vec![0; 60];
        info[..5].copy_from_slice(&[1, 1, 0, 0, 16]);
        file.extend(info);
        // FLUX: track 0 side 0 is entry 0, no other track has flux
        file.extend(b"FLUX");
        file.extend(160u32.to_le_bytes());
        let mut flux = vec![255; 160];
        flux[0] = 0;
        file.extend(flux);
        // TRKS: entry 0 is 200 transitions in block 3
        file.extend(b"TRKS");
        file.extend((1280u32 + 512).to_le_bytes());
        let mut trks = vec![0; 1280];
        trks[..8].copy_from_slice(&[3, 0, 1, 0, 200, 0, 0, 0]);
        file.extend(trks);
        assert_eq!(file.len(), 3 * 512);
        file.extend([32; 200]);
        file.resize(4 * 512, 0);

        let mut crc = !0u32;
        for &byte in &file[12..] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        file[8..12].copy_from_slice(&(!crc).to_le_bytes());
        file
    }

    #[test]
    fn a_disk_that_cant_be_written_back_loads_without_writeback() {
        // Snow can't write flux tracks
        let dir = TestDir::new("loadflux");
        let path = dir.0.join("flux.moof");
        std::fs::write(&path, flux_400k()).unwrap();
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        let e = manager
            .load(
                &MAC_FLOPPY,
                &mut drv,
                &path,
                FloppyAccessMode::Writeback,
                &[],
            )
            .unwrap_err();
        assert!(e.to_string().starts_with("Writeback unavailable"));
        assert!(!drv.status().ejected);
        assert!(!drv.status().writeback_enabled);
    }

    #[test]
    fn blank_disks_are_numbered_past_those_of_a_restored_state() {
        let mut manager = FloppyManager::default();
        manager.count_restored_blank("Blank disk 3");
        manager.count_restored_blank("Blank disk 2");
        manager.count_restored_blank("Blank disk x");
        manager.count_restored_blank("disk");
        let mut drv = drive(0, DriveType::GCR800K);
        manager
            .insert_blank(&MAC_FLOPPY, &mut drv, FloppyType::Mac800K)
            .unwrap();
        assert_eq!(drv.status().title, "Blank disk 4");
    }

    #[test]
    fn the_manager_makes_blank_and_built_in_disks() {
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        manager
            .insert_blank(&MAC_FLOPPY, &mut drv, FloppyType::Mac800K)
            .unwrap();
        assert_eq!(drv.status().title, "Blank disk 1");
        assert!(!drv.status().writeback_supported);
        // Only the types the drive's model takes
        let e = manager.insert_blank(&MAC_FLOPPY, &mut drv, FloppyType::Mfm144M);
        assert!(e.is_err());

        let mut bytes = vec![];
        let blank = FloppyBitData::new(FloppyType::Mac400K, "Built in");
        Moof::write(&blank, &mut bytes).unwrap();
        manager
            .load_bytes(&MAC_FLOPPY, &mut drv, &bytes, true)
            .unwrap();
        assert_eq!(drv.status().title, "Built in");
        assert!(drv.stream.disk().unwrap().write_protected);
        assert!(!drv.status().writeback_supported);
    }

    #[test]
    fn eject_hands_over_the_disk_once() {
        let mut drv = drive(0, DriveType::GCR800K);
        drv.insert(AnyFloppyDisk::Bits(Box::new(blank("blank", false))))
            .ok()
            .unwrap();
        assert_eq!(drv.status().title, "blank");
        assert!(drv.take_ejected().is_none());

        drv.eject();
        assert!(drv.status().ejected);
        // The drive keeps nothing of the disk it handed over
        assert!(drv.stream.floppy().is_none());
        assert_eq!(bits(drv.take_ejected().unwrap()).title, "blank");
        assert!(drv.take_ejected().is_none());
    }

    #[test]
    fn a_disk_with_no_file_has_no_writeback() {
        let mut drv = drive(0, DriveType::GCR800K);
        drv.disk_insert(blank("", true));
        assert!(!drv.status().writeback_supported);
        assert!(drv.disk_mut().unwrap().set_writeback(true).is_err());
        assert!(!drv.status().writeback_enabled);
        // Turning it off is never refused
        drv.disk_mut().unwrap().set_writeback(false).unwrap();
    }

    #[test]
    fn an_empty_drive_reads_as_the_real_drives_do() {
        for drive_type in [
            DriveType::GCR400K,
            DriveType::GCR800K,
            DriveType::GCR800KPWM,
            DriveType::SuperDrive,
        ] {
            let mut drv = drive(0, drive_type);
            drv.write_drive_reg(DriveWriteReg::MOTORON as u8);
            assert!(!drv.is_running());
            assert!(drv.read_sense(DriveReg::CISTN as u8));
            // Write-protected
            assert!(!drv.read_sense(DriveReg::WRTPRT as u8));
            let tacho = drv.get_tacho();
            let rddata = drv.read_sense(DriveReg::RDDATA0 as u8);
            for _ in 0..1000 {
                drv.cycles += BASE_FREQUENCY / 1000;
                // Not ready, no tachometer pulses, no data
                assert!(drv.read_sense(DriveReg::READY as u8), "{:?}", drive_type);
                assert_eq!(drv.get_tacho(), tacho, "{:?}", drive_type);
                assert_eq!(drv.read_sense(DriveReg::RDDATA0 as u8), rddata);
            }
        }
    }

    #[test]
    fn a_drive_records_nothing_on_a_write_protected_disk() {
        for drive_type in [
            DriveType::GCR400K,
            DriveType::GCR800K,
            DriveType::GCR800KPWM,
            DriveType::SuperDrive,
        ] {
            for protected in [false, true] {
                let mut drv = drive(0, drive_type);
                drv.disk_insert(FloppyDisk::bits(
                    FloppyBitData::new(FloppyType::Mac400K, ""),
                    None,
                    protected,
                ));
                assert_eq!(drv.read_sense(DriveReg::WRTPRT as u8), !protected);
                let bit = flip_bit(&mut drv);
                let recorded = drv.stream.floppy().unwrap().get_track_bit(0, 4, 0) == bit;
                assert_eq!(recorded, !protected, "{:?}", drive_type);
                assert_eq!(drv.status().dirty, !protected, "{:?}", drive_type);
            }
        }
    }

    #[test]
    fn save_writes_an_image_file() {
        let dir = TestDir::new("save");
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        drv.disk_insert(blank("", false));
        let bit = flip_bit(&mut drv);

        let path = dir.0.join("saved.moof");
        manager.save_as(&mut drv, &path, &[]).unwrap();
        assert_eq!(file_bit(&path), bit);
    }

    #[test]
    fn save_picks_the_format_of_the_extension() {
        let dir = TestDir::new("saveas");
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        let data: Vec<u8> = (0..819200).map(|i| (i / 512) as u8).collect();
        let sectors = snow_floppy::FloppySectorData::new(&data, "Disk").unwrap();
        let bits = sectors.encode().unwrap();
        drv.disk_insert(FloppyDisk::bits(bits, None, false));

        for name in ["saved.dc42", "saved.img", "saved.2mg"] {
            let path = dir.0.join(name);
            manager.save_as(&mut drv, &path, &[]).unwrap();
            let (saved, _) = snow_floppy::files::load(&path).unwrap();
            let snow_floppy::files::FloppyData::Sectors(saved) = saved else {
                panic!("Not sectors");
            };
            assert_eq!(saved.data, data, "{name}");
        }
        let e = manager.save_as(&mut drv, &dir.0.join("saved.woz"), &[]);
        assert!(e.unwrap_err().to_string().contains(".moof, .dc42"));
    }

    #[cfg(feature = "savestates")]
    #[test]
    fn a_restored_disk_has_its_writes_but_no_image_file() {
        let dir = TestDir::new("state");
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        let data = vec![0; 819200];
        let sectors = snow_floppy::FloppySectorData::new(&data, "Disk").unwrap();
        drv.disk_insert(FloppyDisk::bits(sectors.encode().unwrap(), None, false));
        manager
            .save_as(&mut drv, &dir.0.join("state.dc42"), &[])
            .unwrap();
        drv.disk_mut().unwrap().set_writeback(true).unwrap();
        let Some(FloppyDiskMut::Bits(disk)) = drv.disk_mut() else {
            panic!("The drive has a disk of bits");
        };
        disk.dirty = true;

        let bytes = postcard::to_allocvec(&drv).unwrap();
        let mut restored: FloppyDrive = postcard::from_bytes(&bytes).unwrap();
        let status = restored.status();
        assert!(status.dirty);
        assert!(status.image.is_none());
        assert!(!status.writeback_supported);
        assert!(!status.writeback_enabled);

        // Saved to a new file, it is the disk of that file
        let path = dir.0.join("new.dc42");
        manager.save_as(&mut restored, &path, &[]).unwrap();
        assert!(restored.status().writeback_supported);
        let (saved, _) = snow_floppy::files::load(&path).unwrap();
        let snow_floppy::files::FloppyData::Sectors(saved) = saved else {
            panic!("Not sectors");
        };
        assert_eq!(saved.data, data);
    }

    #[test]
    fn save_as_moves_a_disk_to_its_new_file_and_a_copy_doesnt() {
        let dir = TestDir::new("saveascopy");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        let bit = flip_bit(&mut drv);

        // A copy leaves the disk as it was
        let copy = dir.0.join("copy.moof");
        manager.save_copy(&mut drv, &copy, &[]).unwrap();
        assert_eq!(file_bit(&copy), bit);
        let status = drv.status();
        assert!(status.dirty);
        assert_eq!(status.image.as_deref(), Some(path.as_path()));

        // Saved as, the disk tracks its new file, and keeps its title
        let moved = dir.0.join("moved.moof");
        manager.save_as(&mut drv, &moved, &[]).unwrap();
        assert_eq!(file_bit(&moved), bit);
        assert_eq!(file_bit(&path), !bit);
        let status = drv.status();
        assert!(!status.dirty);
        assert_eq!(status.image.as_deref(), Some(moved.as_path()));
        assert_eq!(status.title, "disk");
    }

    #[test]
    fn save_as_to_its_own_file_writes_the_disk_back() {
        // A DiskCopy 4.2 file named "Système" in MacRoman
        let dir = TestDir::new("saveasown");
        let path = dir.0.join("disk.dc42");
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        let data = vec![0; 819200];
        let sectors = snow_floppy::FloppySectorData::new(&data, "Disk").unwrap();
        drv.disk_insert(FloppyDisk::bits(sectors.encode().unwrap(), None, false));
        manager.save_as(&mut drv, &path, &[]).unwrap();
        let name = b"Syst\x8Fme";
        let mut file = std::fs::read(&path).unwrap();
        file[..64].fill(0);
        file[0] = name.len() as u8;
        file[1..=name.len()].copy_from_slice(name);
        std::fs::write(&path, &file).unwrap();

        let (mut manager, mut drv) = loaded(&path, false);
        manager.save_as(&mut drv, &path, &[]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), file);
        assert_eq!(drv.status().image.as_deref(), Some(path.as_path()));
    }

    #[test]
    fn a_saved_blank_disk_becomes_the_disk_of_its_file() {
        let dir = TestDir::new("saveblank");
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        drv.disk_insert(blank("", false));
        flip_bit(&mut drv);

        // An unformatted disk has no sectors to save
        let e = manager
            .save_as(&mut drv, &dir.0.join("blank.img"), &[])
            .unwrap_err();
        assert!(format!("{e:#}").starts_with("Only a MOOF image"), "{e:#}");
        assert!(!dir.0.join("blank.img").exists());
        assert!(!drv.status().writeback_supported);
        assert_eq!(drv.status().title, "");

        // It takes the name of its file, in the file too
        let path = dir.0.join("blank.moof");
        manager.save_as(&mut drv, &path, &[]).unwrap();
        let status = drv.status();
        assert!(!status.dirty);
        assert!(status.writeback_supported);
        assert_eq!(status.title, "blank.moof");
        assert_eq!(status.image.as_deref(), Some(path.as_path()));
        let saved = Autodetect::load_file(&path.to_string_lossy()).unwrap();
        assert_eq!(saved.get_title(), "blank.moof");
        let disk = drv.stream.disk().unwrap();
        assert_eq!(disk.image.as_ref().unwrap().path(), path);
    }

    #[test]
    fn writeback_saves_when_the_motor_stops() {
        let dir = TestDir::new("motor");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        drv.disk_mut().unwrap().set_writeback(true).unwrap();
        assert!(drv.status().writeback_enabled);

        // The disk still turns: nothing is saved yet
        let bit = flip_bit(&mut drv);
        manager.write_back(&mut drv, false).unwrap();
        assert!(drv.status().dirty);
        assert_eq!(file_bit(&path), !bit);

        drv.write_drive_reg(MOTOROFF);
        manager.write_back(&mut drv, false).unwrap();
        assert!(!drv.status().dirty);
        assert_eq!(file_bit(&path), bit);
    }

    #[test]
    fn writeback_saves_a_second_after_the_last_write() {
        use crate::devices::floppy_manager::WRITEBACK_DELAY;
        use std::time::Instant;

        let dir = TestDir::new("delay");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        drv.disk_mut().unwrap().set_writeback(true).unwrap();

        // The disk still turns, and the write is new: nothing is saved yet
        let bit = flip_bit(&mut drv);
        manager.write_back(&mut drv, false).unwrap();
        assert!(drv.status().dirty);
        assert!(drv.stream.disk().unwrap().last_write.is_some());

        // A second later, it is
        let disk = drv.stream.disk_mut().unwrap();
        disk.last_write = Instant::now().checked_sub(WRITEBACK_DELAY);
        manager.write_back(&mut drv, false).unwrap();
        assert!(!drv.status().dirty);
        assert_eq!(file_bit(&path), bit);
        assert!(drv.stream.disk().unwrap().last_write.is_none());
    }

    #[test]
    fn writeback_turned_on_saves_the_writes_the_disk_has() {
        use crate::devices::floppy_manager::WRITEBACK_DELAY;
        use std::time::Instant;

        let dir = TestDir::new("turned_on");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);

        // A disk with writes, but no time of the last one, as after a failed writeback
        let bit = flip_bit(&mut drv);
        let disk = drv.stream.disk_mut().unwrap();
        disk.written = false;
        disk.last_write = None;

        // Turning writeback on starts the delay
        drv.disk_mut().unwrap().set_writeback(true).unwrap();
        manager.write_back(&mut drv, false).unwrap();
        let disk = drv.stream.disk_mut().unwrap();
        assert!(disk.last_write.is_some());
        disk.last_write = Instant::now().checked_sub(WRITEBACK_DELAY);
        manager.write_back(&mut drv, false).unwrap();
        assert!(!drv.status().dirty);
        assert_eq!(file_bit(&path), bit);
    }

    #[test]
    fn writeback_saves_a_turning_disk_when_forced() {
        let dir = TestDir::new("force");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);

        // Without writeback, nothing is saved
        let bit = flip_bit(&mut drv);
        manager.write_back(&mut drv, true).unwrap();
        assert!(drv.status().dirty);
        assert_eq!(file_bit(&path), !bit);

        drv.disk_mut().unwrap().set_writeback(true).unwrap();
        manager.write_back(&mut drv, true).unwrap();
        assert!(!drv.status().dirty);
        assert_eq!(file_bit(&path), bit);
    }

    #[test]
    fn writeback_saves_an_ejected_disk() {
        let dir = TestDir::new("ejected");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        drv.disk_mut().unwrap().set_writeback(true).unwrap();
        let bit = flip_bit(&mut drv);

        drv.eject();
        assert_eq!(file_bit(&path), !bit);
        let (title, saved) = manager.take_ejected("SWIM", "1", &mut drv).unwrap();
        saved.unwrap();
        assert_eq!(title, "disk");
        assert_eq!(file_bit(&path), bit);
        // The ejected disk took its file and its writeback with it
        assert!(!drv.status().writeback_enabled);
        assert!(!drv.status().writeback_supported);
    }

    #[test]
    fn writeback_saves_a_disk_replaced_without_an_eject() {
        let dir = TestDir::new("replaced");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        drv.disk_mut().unwrap().set_writeback(true).unwrap();
        let bit = flip_bit(&mut drv);

        let other = AnyFloppyDisk::Bits(Box::new(blank("other", false)));
        manager.insert(&mut drv, other).unwrap();
        assert_eq!(drv.status().title, "other");
        let (title, saved) = manager.take_ejected("SWIM", "1", &mut drv).unwrap();
        saved.unwrap();
        assert_eq!(file_bit(&path), bit);
        assert_eq!(title, "disk");
    }

    #[test]
    fn the_last_ejected_disk_goes_back_with_its_writes() {
        let dir = TestDir::new("reinsert");
        let mut manager = FloppyManager::default();
        let mut drv = drive(0, DriveType::GCR800K);
        drv.disk_insert(blank("blank", false));
        let bit = flip_bit(&mut drv);
        assert!(manager.find_last_ejected("SWIM", "1").is_none());
        assert!(
            manager
                .reinsert(&MAC_FLOPPY, "SWIM", "1", &mut drv, &[])
                .is_err()
        );

        drv.eject();
        manager
            .take_ejected("SWIM", "1", &mut drv)
            .unwrap()
            .1
            .unwrap();
        assert!(manager.find_last_ejected("SWIM", "1").is_some());
        assert!(manager.find_last_ejected("SWIM", "2").is_none());
        let path = dir.0.join("saved.moof");
        let id = manager.find_last_ejected("SWIM", "1").unwrap();
        manager.save_kept(id, &path, true, &[]).unwrap();
        assert_eq!(file_bit(&path), bit);

        // The disk itself comes back, once, as the disk of the file it was saved to
        manager
            .reinsert(&MAC_FLOPPY, "SWIM", "1", &mut drv, &[])
            .unwrap();
        assert_eq!(drv.status().title, "saved.moof");
        assert!(!drv.status().dirty);
        assert!(drv.status().writeback_supported);
        assert_eq!(drv.stream.floppy().unwrap().get_track_bit(0, 4, 0), bit);
        assert!(manager.find_last_ejected("SWIM", "1").is_none());
    }

    #[test]
    fn writeback_reports_a_failed_save() {
        let dir = TestDir::new("failed");
        let path = dir.moof();
        let (mut manager, mut drv) = loaded(&path, false);
        drv.disk_mut().unwrap().set_writeback(true).unwrap();
        flip_bit(&mut drv);
        drv.write_drive_reg(MOTOROFF);

        // The folder of the file is gone
        std::fs::remove_dir_all(&dir.0).unwrap();
        let e = manager.write_back(&mut drv, false).unwrap_err();
        assert_eq!(e.to_string(), "writeback to 'disk.moof' failed");
        assert!(drv.status().dirty);
        // It is tried again at the next stop of the motor, not before
        manager.write_back(&mut drv, false).unwrap();
    }

    const MFMMODE: u8 = 0b0011;
    const GCRMODE: u8 = 0b1011;

    /// Puts a blank disk of `floppy_type` in a drive, as the menu of its model does
    fn blank_of(drv: &mut FloppyDrive, floppy_type: FloppyType) -> Result<()> {
        let FunctionInfo::Floppy(info) = drv.info().function else {
            unreachable!()
        };
        FloppyManager::default().insert_blank(&info, drv, floppy_type)
    }

    #[test]
    fn a_superdrive_spins_a_double_density_disk_twice_as_fast_in_mfm_mode() {
        let mut drv = drive(0, DriveType::SuperDrive);
        blank_of(&mut drv, FloppyType::Mac800K).unwrap();
        drv.write_drive_reg(MFMMODE);
        assert_eq!(drv.get_track_rpm(), 600);
        let cell = drv.get_ticks_per_bit();

        blank_of(&mut drv, FloppyType::Mfm144M).unwrap();
        drv.write_drive_reg(MFMMODE);
        assert_eq!(drv.get_track_rpm(), 300);
        // A cell is 1 us at either speed
        assert_eq!(drv.get_ticks_per_bit(), cell);
    }

    /// Writes `cells` cells one after the other, as the controller does
    fn write_cells(drv: &mut FloppyDrive, cells: usize) {
        for _ in 0..cells {
            drv.stream.write_bit(0, true);
            drv.stream.next_bit(0);
        }
    }

    /// The length of the track under the head
    fn track_length(drv: &FloppyDrive) -> usize {
        let snow_floppy::TrackLength::Bits(len) = drv
            .stream
            .floppy()
            .unwrap()
            .get_track_length(0, drv.stream.track)
        else {
            unreachable!()
        };
        len
    }

    #[test]
    fn a_whole_turn_written_in_the_other_mode_reformats_a_track() {
        let mut drv = drive(0, DriveType::SuperDrive);
        blank_of(&mut drv, FloppyType::Mac800K).unwrap();

        // Formatted as 720K: the track grows once the write comes back to its start
        drv.write_drive_reg(MFMMODE);
        write_cells(&mut drv, 74640);
        assert_eq!(track_length(&drv), 74640);
        write_cells(&mut drv, 100000 - 74640);
        assert_eq!(track_length(&drv), 100000);
        // Formatted back as GCR: cut to the turn written
        drv.write_drive_reg(GCRMODE);
        write_cells(&mut drv, 74640);
        assert_eq!(track_length(&drv), 100000);
        write_cells(&mut drv, 1);
        assert_eq!(track_length(&drv), 74640);

        // A GCR track a bit longer than a turn keeps its length
        let track = drv.stream.track;
        drv.stream
            .disk_mut()
            .unwrap()
            .data
            .set_actual_track_length(0, track, 76000);
        write_cells(&mut drv, 80000);
        assert_eq!(track_length(&drv), 76000);
    }

    #[test]
    fn rd_shows_the_noise_of_a_blank_track_and_nothing_with_the_motor_off() {
        let mut drv = drive(0, DriveType::GCR800K);
        blank_of(&mut drv, FloppyType::Mac800K).unwrap();
        drv.stream.seed_weak_bits(Some(1));
        drv.motor = true;
        drv.not_ready = 0;
        drv.update_ticks_per_bit();
        drv.stream.cell_phase = drv.stream.minute_ticks / 2;

        // Past the first cells, each pulse on RD is a bit the controller reads
        for _ in 0..8 {
            drv.stream.next_bit(0);
        }
        let mut pulses = 0;
        for _ in 0..1000 {
            let pulse = drv.get_head_bit(0);
            assert_eq!(pulse, drv.stream.next_bit(0));
            pulses += usize::from(pulse);
        }
        assert!((300..700).contains(&pulses));

        drv.motor = false;
        assert!(!drv.get_head_bit(0));
    }

    #[test]
    fn a_reformat_keeps_the_head_on_the_cell_it_writes() {
        let mut drv = drive(0, DriveType::SuperDrive);
        blank_of(&mut drv, FloppyType::Mac800K).unwrap();
        drv.write_drive_reg(MFMMODE);
        for _ in 0..30000 {
            drv.stream.next_bit(0);
        }
        let start = drv.stream.track_position;

        // Back at its start, the write goes on in the cells the track grows by
        write_cells(&mut drv, 74641);
        assert_eq!(track_length(&drv), 100000);
        assert_eq!(drv.stream.track_position, start + 1);
    }

    #[test]
    fn a_track_is_reformatted_only_by_a_whole_turn_on_a_writable_disk() {
        let mut drv = drive(0, DriveType::SuperDrive);
        blank_of(&mut drv, FloppyType::Mac800K).unwrap();
        drv.write_drive_reg(MFMMODE);

        // Writes that stop before a whole turn, as sector writes do
        for _ in 0..3 {
            write_cells(&mut drv, 50000);
            drv.stream.next_bit(0);
        }
        assert_eq!(track_length(&drv), 74640);

        // A write-protected disk
        drv.stream.disk_mut().unwrap().write_protected = true;
        write_cells(&mut drv, 100000);
        assert_eq!(track_length(&drv), 74640);

        // A drive that formats only GCR
        let mut other = drive(1, DriveType::GCR800K);
        blank_of(&mut other, FloppyType::Mac800K).unwrap();
        other.write_drive_reg(MOTOROFF);
        assert_eq!(other.stream.turn_cells, 0);
    }

    #[test]
    fn rpm_adjustment_only_on_a_drive_with_speed_control() {
        let mut drv = drive(0, DriveType::GCR400K);
        drv.pwm_dutycycle = 50;
        let rpm = drv.get_track_rpm();
        drv.set_rpm_adjustment(10).unwrap();
        assert_eq!(drv.get_track_rpm(), rpm + 10);

        let mut drv = drive(0, DriveType::GCR800K);
        assert!(drv.set_rpm_adjustment(10).is_err());
    }

    #[test]
    fn a_2_88mb_disk_is_refused_and_stays_kept() {
        let dir = TestDir::new("ed");
        let path = dir.0.join("ed.img");
        std::fs::write(&path, vec![0x5A; FloppyType::Mfm288M.get_logical_size()]).unwrap();
        let mut manager = FloppyManager::default();
        for info in [&INFO_400K, &INFO_800K, &INFO_SUPERDRIVE] {
            let FunctionInfo::Floppy(info) = &info.function else {
                unreachable!()
            };
            let mut drv = drive(0, DriveType::SuperDrive);
            let e = manager.load(info, &mut drv, &path, FloppyAccessMode::Writeback, &[]);
            assert!(e.unwrap_err().to_string().contains("2.88MB"));
            assert!(drv.status().ejected);
        }

        // A disk another machine wrote to, as sectors
        let data = vec![0xA5; FloppyType::Mfm288M.get_logical_size()];
        let sectors = snow_floppy::FloppySectorData::new(&data, "ED").unwrap();
        let mut disk = FloppyDisk::sectors(sectors, None, false);
        disk.dirty = true;
        let id = disk.id;
        manager.restore_kept_disks(vec![AnyFloppyDisk::Sectors(Box::new(disk))]);
        let mut drv = drive(0, DriveType::SuperDrive);
        let mode = FloppyAccessMode::NoWriteback;
        assert!(
            manager
                .insert_kept_disk(&MAC_FLOPPY, &mut drv, id, mode, &[])
                .is_err()
        );
        assert_eq!(manager.kept().len(), 1);
        // It can still be saved, with all its sectors
        let saved = dir.0.join("saved.img");
        manager.save_kept(id, &saved, false, &[]).unwrap();
        assert!(std::fs::read(&saved).unwrap() == data);
    }
}
