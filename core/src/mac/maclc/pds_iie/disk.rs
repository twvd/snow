//! The card's 5.25" Disk II: two 35-track drives behind the
//! `$C0E0`–`$C0EF` soft switches, with 16-sector DSK and WOZ image
//! support.
//!
//! Read-only for now: the selected drive streams the nibblized track
//! through an IWM-style shift register, and the Q6L/Q6H (`$C0EC`/
//! `$C0ED` — the firmware's `LDA $C08C,X` with X=$60) reads return the
//! data register.  The `$C0EF` write echoes into `$C0EE` for the
//! self-test's IWM round-trip check (the Gemini quirk the old stub
//! had; the real IWM mode/status registers are future work).
//!
//! The disk's floppy data, its quarter-track map and its bit rate are
//! `snow_floppy::Floppy525BitData`: the cell clock follows the bit rate.

use anyhow::{Context, Error, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use snow_floppy::Floppy525BitData;
use snow_floppy::bits525::{QUARTERS, STANDARD_BIT_TIMING};

use super::unidisk::bus_enabled;
use crate::devices::floppy_manager::{AnyFloppyDisk, FloppyDisk, FloppyDiskMut, FloppyForm};
use crate::devices::{
    BusKind, BusOps, DeviceConfig, DeviceModel, DeviceOps, FloppyFunction, FloppyImages,
    FloppyInfo, FloppyStatus, FunctionConfig, FunctionInfo, FunctionMut, MadeDevice, ModelInfo,
};
use crate::mac::swim::device::SwimBusDevice;
use crate::mac::swim::stream::FloppyStream;
use crate::tickable::Ticks;

/// One 5.25" drive: a quarter-track stepper, the 300 RPM spindle and
/// the bit stream of the inserted image (or nothing).  The phase latch
/// is shared by both drives on the IWM (it lives in [`DiskII`]).
#[derive(Serialize, Deserialize)]
pub struct Drive5 {
    /// The inserted image (skipped in save states: the host re-inserts
    /// it from the menu), the head position in quarter-tracks
    /// (0..QUARTERS) and the bit-cell index into the current track.
    pub(super) stream: FloppyStream,
    /// The disk last ejected, until the floppy manager takes it
    #[serde(skip, default)]
    ejected: Option<Box<FloppyDisk<Floppy525BitData>>>,
    /// The place of the drive on the chain of the disk port, from 0
    connector: usize,
}

/// The IWM's clock, in Hz: half the 14.318 MHz of the card's crystal (measured
/// on a real card)
const IWM_HZ: Ticks = 14_318_180 / 2;

/// The IWM clocks of a bit of a standard disk: 4 cycles of the 65C02 at normal
/// speed, so a byte takes 32 cycles as on the Apple II.  The slot 5 SmartPort
/// send depends on it: it writes most packet bytes without polling the
/// handshake, 32 cycles apart.
const STANDARD_BIT_CLOCKS: Ticks = 28;

/// The fractions of a clock that the bit clock counts in, for disks whose bits
/// come at another rate
const BIT_CLOCK_FRACTION: Ticks = STANDARD_BIT_TIMING as Ticks;

/// The motor-off delay (mode bit 2 clear), in IWM clocks: about 1.2 s (MAME
/// `iwm.cpp`).  Loaders rely on it: Lode Runner's switches the motor off and
/// keeps reading the disk.
const MOTOR_OFF_DELAY: Ticks = 1 << 23;

impl Drive5 {
    pub fn new() -> Self {
        Self {
            stream: FloppyStream::new_525(),
            ejected: None,
            connector: 0,
        }
    }

    /// The phase latch write: quarter-track stepping (MAME
    /// `floppy_image_device::seek_phase_w`).
    pub fn set_phase(&mut self, phases: u8) {
        let phase = phases & 0x0F;
        let req: i32 = match phase {
            0x1 => 0,
            0x3 => 1,
            0x2 => 2,
            0x6 => 3,
            0x4 => 4,
            0xC => 5,
            0x8 => 6,
            0x9 => 7,
            // The two-coil detent states don't move the head.
            _ => return,
        };
        let cur = self.stream.track as i32;
        // The opposite polarity of the same position: no move.
        if ((cur ^ req) & 7) == 4 {
            return;
        }
        let mut next = (cur & !7) | req;
        if next < cur - 4 {
            next += 8;
        } else if next > cur + 4 {
            next -= 8;
        }
        let old_len = self.stream.track_len_525();
        self.stream.track = next.clamp(0, QUARTERS as i32 - 1) as usize;
        // The disk keeps turning: the head lands at the same angle on a
        // track of another length (the WOZ reference asks for this)
        let new_len = self.stream.track_len_525();
        if new_len != old_len {
            self.stream.track_position = self.stream.track_position * new_len / old_len;
        }
    }
}

fn create(_config: &DeviceConfig) -> Result<MadeDevice> {
    Ok(MadeDevice::Swim(Box::new(Drive5::new())))
}

pub const INFO: ModelInfo = ModelInfo {
    fixed: true,
    create: Some(create),
    ..ModelInfo::base(
        DeviceModel::Apple525Drive,
        "Apple 5.25 Drive",
        BusKind::IieDisk,
        FunctionInfo::Floppy(FloppyInfo {
            images: FloppyImages::Files {
                label: "Apple II 5.25\" disks",
                extensions: &["dsk", "do", "po", "2mg", "woz"],
            },
            blank_formats: &[],
            guest_ejects: false,
            rpm_control: false,
            // The drive never writes to its image
            writable: false,
            form: FloppyForm::Bits525,
            short_images: &[],
        }),
    )
};

impl DeviceOps for Drive5 {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Floppy
    }

    fn name(&self) -> Option<String> {
        Some(format!("Apple IIe 5.25\" drive {}", self.connector + 1))
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Floppy(self)
    }
}

#[typetag::serde]
impl SwimBusDevice for Drive5 {
    fn connected(&mut self, connector: usize, _tick_rate: Ticks) {
        self.connector = connector;
    }

    /// The phase lines move the head.
    fn set_lines(&mut self, lines: u8) {
        self.set_phase(lines);
    }

    fn strobe(&mut self, _lines: u8) -> bool {
        false
    }

    /// The sense line: write-protect OR phase 1.  The model is
    /// read-only, so an inserted disk is always write-protected.
    fn sense(&self, lines: u8) -> bool {
        self.stream.disk_525().is_some() || lines & 0x02 != 0
    }

    fn tick(&mut self, _ticks: Ticks) {}

    /// The drive has its stream with no disk too: it reads zeroes.
    fn stream(&mut self) -> Option<&mut FloppyStream> {
        Some(&mut self.stream)
    }

    #[cfg(test)]
    fn as_drive5(&mut self) -> &mut Drive5 {
        self
    }
}

impl FloppyFunction for Drive5 {
    fn status(&self) -> FloppyStatus {
        let disk = self.stream.disk_525();
        FloppyStatus {
            disk: disk.map(|disk| disk.id),
            title: disk.map_or_else(String::new, |disk| disk.title.clone()),
            image: disk.and_then(|disk| disk.image_path()),
            ejected: disk.is_none(),
            dirty: false,
            writeback_supported: false,
            writeback_enabled: false,
            // The drive doesn't write
            write_protect_removable: false,
            last_ejected: None,
        }
    }

    fn eject(&mut self) {
        if let Some(disk) = self.stream.set_disk_525(None) {
            self.ejected = Some(Box::new(disk));
            log::debug!("IIe Card 5.25\" disk ejected");
        }
    }

    /// Takes a 5.25" disk. A disk already in is ejected first.
    fn insert(&mut self, disk: AnyFloppyDisk) -> Result<(), (AnyFloppyDisk, Error)> {
        match disk {
            AnyFloppyDisk::Bits525(disk) => {
                self.eject();
                self.stream.set_disk_525(Some(*disk));
                log::debug!("IIe Card 5.25\" disk inserted");
                Ok(())
            }
            other => Err((other, anyhow!("A 5.25\" drive takes 5.25\" disks"))),
        }
    }

    fn take_ejected(&mut self) -> Option<AnyFloppyDisk> {
        self.ejected.take().map(AnyFloppyDisk::Bits525)
    }

    fn disk_mut(&mut self) -> Option<FloppyDiskMut<'_>> {
        self.stream.disk_525_mut().map(FloppyDiskMut::Bits525)
    }
}

/// The IWM's register side, per MAME's `iwm.cpp`:
///
/// - Q6/Q7 are set or cleared by ANY access to `$C0EC`–`$C0EF` (the
///   even address clears, the odd sets — the soft-switch parity).
/// - The even-address reads return the data, status or handshake
///   register depending on Q6/Q7; the odd reads return `$FF`.
/// - A write with Q6 and Q7 set loads the mode register while the
///   motor is off, and the write-data register while it's on.
/// - The status register's bits 0–4 mirror the mode, bit 5 is the
///   active flag, and bit 7 is the drive's sense line
///   (write-protect OR phase 1 — the 5.25" drive detection).
/// - The handshake register: bit 7 = "ready for the next byte"
///   (set when the async write shifter consumes a byte), bit 6 = the
///   write underrun (set on entering the write mode, cleared on the
///   underrun and when the IWM goes idle).
///
/// The UniDisk 3.5 on the external port is in `unidisk.rs`.
/// The IWM's read/write mode, following MAME's `m_rw`/`m_active`:
/// Q7 picks the write mode (set) or the read mode (clear) while the
/// motor is on; the motor off puts it back to idle.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
enum Rw {
    #[default]
    Idle,
    Read,
    Write,
}

#[derive(Serialize, Deserialize)]
struct Iwm {
    /// Q6: with Q7, selects the register an even access reads or writes.
    q6: bool,
    /// Q7: with Q6, selects the register; set for the write mode.
    q7: bool,
    /// The read/write mode (Q7 + the motor).
    rw: Rw,
    /// The mode register (bit 1 = async, bit 0 = latched).
    mode: u8,
    /// The data register.
    data: u8,
    /// The status register (bits 0–4 = the mode, bit 5 = active).
    status: u8,
    /// The handshake register (bit 7 = ready, bit 6 = underrun).
    handshake: u8,
    /// The bits read since the last complete byte.  The zeros before the
    /// first 1 leave it at 0, so a byte is complete when bit 7 is set.
    shift: u8,
    /// The pending write byte (a Q6+Q7 write with the motor on), for
    /// the async write shifter.
    write_pending: Option<u8>,
    /// The write shifter's cell counter (every 8 cells it consumes
    /// the pending byte or flags the underrun).
    write_cells: u8,
    /// The byte the write shifter is sending.
    write_shift: Option<u8>,
    /// The write mode has just started, and no byte was loaded yet. If there
    /// is none at the first load, that isn't an underrun (measured on a real
    /// card).
    write_first: bool,
}

impl Default for Iwm {
    fn default() -> Self {
        Self {
            q6: false,
            q7: false,
            rw: Rw::Idle,
            mode: 0,
            data: 0,
            status: 0,
            // MAME starts the handshake at $BF (ready + no underrun).
            handshake: 0xBF,
            shift: 0,
            write_pending: None,
            write_cells: 0,
            write_shift: None,
            write_first: false,
        }
    }
}

impl Iwm {
    /// The length of a bit in clocks: mode bit 4 is for an IWM clocked at
    /// 8 MHz, and bit 3 selects bits of half the length (measured on a real
    /// card).
    fn bit_clocks(&self) -> Ticks {
        let clocks = if self.mode & 0x10 != 0 { 32 } else { 28 };
        if self.mode & 0x08 != 0 {
            clocks / 2
        } else {
            clocks
        }
    }

    /// The clocks from the start of the write mode to the load of the first
    /// byte: 7 of the IWM's CLK, which is half the clock unless mode bit 3 is
    /// set (IWM Specification, rev. 19).
    fn write_start_clocks(&self) -> Ticks {
        if self.mode & 0x08 != 0 { 7 } else { 14 }
    }

    /// One bit cell: `bit` is the read data line.  Returns the byte
    /// the write shifter finished sending in this cell, if any.
    fn cell(&mut self, bit: bool) -> Option<u8> {
        self.shift = (self.shift << 1) | bit as u8;
        if self.shift & 0x80 != 0 {
            self.data = self.shift;
            self.shift = 0;
        } else if self.mode & 0x02 == 0 && (self.shift >= 2 || self.data & 0x80 == 0) {
            // In the sync mode the register shows the bits as they come in.
            // A complete byte stays until two bits of the next one are
            // there (measured on a real card): long enough for the boot
            // ROM's 7-cycle poll, and gone before its 12-cycle re-read.
            self.data = self.shift;
        }

        // The async write shifter (MAME `sync()` MODE_WRITE): it runs
        // only in the write mode and only until the underrun stops it
        // (bit 6 clear — MAME's loop breaks on `!(m_whd & 0x40)`).
        // Every byte time the byte it was sending is out, and it
        // takes the pending write byte and raises the ready flag;
        // with no new byte (the latched mode) it flags the underrun
        // instead, like MAME's `SW_WINDOW_LOAD`, but not at the first
        // load of the write mode.  The non-latched
        // mode underruns straight away, also like MAME (`data_w`
        // never clears bit 7 there).
        let mut sent = None;
        if self.rw == Rw::Write && self.mode & 0x02 != 0 && self.handshake & 0x40 != 0 {
            self.write_cells += 1;
            if self.write_cells >= 8 {
                self.write_cells = 0;
                sent = self.write_shift.take();
                if self.mode & 0x01 != 0 && (self.write_pending.is_some() || self.write_first) {
                    self.write_shift = self.write_pending.take();
                    self.handshake |= 0x80;
                } else {
                    self.handshake &= !0x40;
                }
                self.write_first = false;
            }
        }
        sent
    }

    /// The access side effects for `$C0EC`–`$C0EF` (MAME `control()`):
    /// the Q6/Q7 parity toggle, the read/write mode transitions (Q7
    /// picks the write or read mode with the motor on; the underrun
    /// bit is set only on the transition into the write mode, and the
    /// data register clears on the transition into the read mode), and
    /// the mode/data load on a Q6+Q7 write.
    fn access(&mut self, addr: u16, write: bool, val: u8, motor: bool) {
        let set = addr & 1 != 0;
        match addr & 0x0E {
            0x0C => self.q6 = set,
            0x0E => self.q7 = set,
            _ => {}
        }
        if motor {
            self.status |= 0x20;
            if !self.q7 {
                // Q7 clear: the read mode.  Entering it clears the
                // data register (MAME `m_data = 0x00`), so the last
                // packet byte is not the first thing the next disk
                // read returns.
                if self.rw != Rw::Read {
                    self.rw = Rw::Read;
                    self.data = 0;
                }
            } else if self.rw != Rw::Write {
                // The transition into the write mode sets the
                // underrun bit (MAME `m_whd |= 0x40`); it is NOT
                // re-set on every access, so the probe's underrun
                // wait (`LDA $C0EC / AND #$40 / BNE`) can see it
                // clear.
                self.rw = Rw::Write;
                self.handshake |= 0x40;
                // The first byte loads at the end of the first cell, then
                // one byte per byte time.
                self.write_cells = 7;
                self.write_first = true;
                self.write_shift = None;
            }
        } else if self.rw != Rw::Idle {
            // The motor off idles the IWM and clears the underrun.
            // (The 1-second motor-off delay is still unmodelled.)
            self.rw = Rw::Idle;
            self.status &= !0x20;
            self.handshake &= !0x40;
        }
        if write && self.q6 && self.q7 {
            if motor {
                // The write-data register: queue the byte for the
                // write shifter; the latched mode then clears the
                // ready flag.
                self.data = val;
                self.write_pending = Some(val);
                if self.mode & 0x01 != 0 {
                    self.handshake &= 0x7F;
                }
            } else {
                // The mode register; the status mirrors its low bits.
                self.mode = val;
                self.status = (self.status & 0xE0) | (val & 0x1F);
            }
        }
    }

    /// An even-address read, selected by Q6/Q7.  `sense` is the
    /// drive's sense line (write-protect OR phase 1).
    fn read(&mut self, motor: bool, sense: bool) -> u8 {
        match (self.q6, self.q7) {
            (false, false) => {
                let v = if motor { self.data } else { 0xFF };
                // The async mode holds the byte until read, then
                // clears it.
                if self.mode & 0x02 != 0 {
                    self.data = 0;
                }
                v
            }
            (true, false) => (self.status & 0x7F) | ((sense as u8) << 7),
            (false, true) => self.handshake,
            (true, true) => 0xFF,
        }
    }
}

/// The place on the chain of a slot
fn slot_number(slot: &str) -> Option<usize> {
    DiskII::SLOT_IDS.iter().position(|&id| id == slot)
}

impl BusOps for DiskII {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        let device = self.devices[slot_number(slot)?].as_mut()?;
        // A device on the disk port is a DeviceOps too
        Some(&mut **device)
    }

    fn attach(&mut self, slot: &str, device: MadeDevice) -> Result<()> {
        let place = slot_number(slot).context("No such place on the disk port")?;
        let MadeDevice::Swim(device) = device else {
            bail!("Not a device for the disk port");
        };
        if self.devices[place].is_some() {
            bail!("This place on the disk port already has a device");
        }
        self.put(place, device);
        Ok(())
    }

    fn detach(&mut self, slot: &str) -> Result<()> {
        let place = slot_number(slot).context("No such place on the disk port")?;
        if self.devices[place].take().is_none() {
            bail!("This place on the disk port has no device");
        }
        self.chain_changed();
        Ok(())
    }
}

/// The Disk II controller: the devices on its port, the drive select,
/// the phase latch and the IWM registers.
#[derive(Default, Serialize, Deserialize)]
pub struct DiskII {
    /// The devices on the port, in daisy-chain order.
    devices: [Option<Box<dyn SwimBusDevice>>; 2],
    /// The place on the chain of the device that exchanges bytes on
    /// the SmartPort bus, a UniDisk 3.5, if there is one.  It is first
    /// on the external port: the 5.25" drives are behind it, and it
    /// holds their drive enable off while the SmartPort bus is
    /// enabled.
    smart: Option<usize>,
    /// The places on the chain of the 5.25" drives, drive 1 then drive
    /// 2; `None` is no drive connected (not an empty drive).
    drives: [Option<usize>; 2],
    /// The selected drive (false = drive 1, true = drive 2).
    pub selected: bool,
    /// The phase latch (4 bits), shared by both drives.
    phase: u8,
    /// IWM clocks for which the drive keeps spinning after the motor switch
    /// is off.
    spin_down: Ticks,
    /// The time since the last bit cell, in `BIT_CLOCK_FRACTION`ths of a clock
    acc: Ticks,
    /// The IWM controller.
    iwm: Iwm,
    /// The byte the SmartPort device is sending, and how many of its
    /// bits the IWM is still to get, the high bit first.
    rx_byte: u8,
    rx_bits: u8,
}

impl DiskII {
    /// The ids of the slots of the bus: the places on the chain, counted
    /// from 1
    pub const SLOT_IDS: [&str; 2] = ["1", "2"];

    /// Puts a device at a place on the chain.
    fn put(&mut self, place: usize, mut device: Box<dyn SwimBusDevice>) {
        device.connected(place, IWM_HZ);
        self.devices[place] = Some(device);
        self.chain_changed();
    }

    /// Finds again the SmartPort device and the 5.25" drives on the
    /// chain.  A device with a stream is a 5.25" drive; one with none
    /// exchanges bytes on the SmartPort bus.
    fn chain_changed(&mut self) {
        self.smart = None;
        self.drives = [None; 2];
        for (place, device) in self.devices.iter_mut().enumerate() {
            let Some(device) = device else {
                continue;
            };
            if device.stream().is_none() {
                self.smart.get_or_insert(place);
            } else if let Some(drive) = self.drives.iter_mut().find(|drive| drive.is_none()) {
                *drive = Some(place);
            }
        }
    }

    /// The device at a place on the chain.
    fn drive_at(&mut self, place: Option<usize>) -> Option<&mut dyn SwimBusDevice> {
        let device = self.devices[place?].as_mut()?;
        Some(&mut **device)
    }

    /// Resets the controller. The drives keep their disks, and the
    /// place of their head: rebooting the 65C02 doesn't reach them.
    /// The UniDisk has its own processor and only restarts on a bus
    /// reset; it just sees the phase lines go off.
    pub fn reset(&mut self) {
        self.selected = false;
        self.phase = 0;
        self.spin_down = 0;
        self.acc = 0;
        self.iwm = Iwm::default();
        self.rx_byte = 0;
        self.rx_bits = 0;
        if let Some(unidisk) = self.drive_at(self.smart) {
            unidisk.set_lines(0);
        }
    }

    /// Gives the controller `clocks` clocks of the IWM: runs its bit cells
    /// while it is enabled.
    /// The selected drive's spindle turns with them.  The cells run
    /// with no drive too: the SmartPort send waits on the write
    /// shifter's ready and underrun flags with no time limit, even
    /// when nothing is connected (docs/misc/apple-iie-card.md, section 11.2).
    pub fn tick(&mut self, clocks: Ticks, motor: bool) {
        if motor {
            // Mode bit 2 set: the motor stops immediately.
            self.spin_down = if self.iwm.mode & 0x04 == 0 {
                MOTOR_OFF_DELAY
            } else {
                0
            };
        } else {
            self.spin_down = self.spin_down.saturating_sub(clocks);
        }
        if !self.active(motor) {
            return;
        }
        self.acc += clocks * BIT_CLOCK_FRACTION;
        loop {
            let cell = self.cell_length();
            if self.acc < cell {
                break;
            }
            self.acc -= cell;
            self.cell();
        }
    }

    /// Whether the SmartPort bus is enabled, with a device on it.
    fn smart_bus(&self) -> bool {
        self.smart.is_some() && bus_enabled(self.phase)
    }

    /// The length of a bit cell in `BIT_CLOCK_FRACTION`ths of an IWM clock: a
    /// 5.25" disk that is read delivers its bits at its own rate (a WOZ image's
    /// optimal bit timing), all others come at the IWM's.
    fn cell_length(&mut self) -> Ticks {
        let iwm = self.iwm.bit_clocks() * BIT_CLOCK_FRACTION;
        if self.smart_bus() || self.iwm.rw == Rw::Write {
            return iwm;
        }
        let drive = self.drives[self.selected as usize];
        self.drive_at(drive)
            .and_then(|drive| drive.stream())
            .and_then(|stream| stream.bit_timing_525())
            .map_or(iwm, |t| STANDARD_BIT_CLOCKS * Ticks::from(t))
    }

    /// One bit cell: the read data line goes to the IWM, and a byte
    /// the IWM finished writing goes to the UniDisk.  While the
    /// SmartPort bus is enabled the UniDisk owns the read data line;
    /// otherwise the selected 5.25" drive does.
    fn cell(&mut self) {
        let bus = self.smart_bus();
        let bit = if bus {
            self.smart_bit()
        } else {
            let drive = self.drives[self.selected as usize];
            self.drive_at(drive)
                .and_then(|drive| drive.stream())
                .is_some_and(|stream| stream.next_bit(0))
        };
        let sent = self.iwm.cell(bit);
        if let (Some(byte), true) = (sent, bus)
            && let Some(unidisk) = self.drive_at(self.smart)
        {
            unidisk.write_byte(byte);
        }
    }

    /// The next bit from the device on the SmartPort bus: its bytes go
    /// to the IWM one bit per cell, the high bit first, and 0 while it
    /// sends nothing.  It is asked for its next byte in the cell that
    /// takes the last bit of a byte, so it knows then when it has
    /// sent its last.
    fn smart_bit(&mut self) -> bool {
        if self.rx_bits == 0 {
            self.smart_byte(self.iwm.bit_clocks());
        }
        if self.rx_bits == 0 {
            return false;
        }
        let bit = self.rx_byte & 0x80 != 0;
        self.rx_byte <<= 1;
        self.rx_bits -= 1;
        if self.rx_bits == 0 {
            self.smart_byte(8 * self.iwm.bit_clocks());
        }
        bit
    }

    /// Asks the device on the SmartPort bus for its next byte, `clocks`
    /// after it was last asked.
    fn smart_byte(&mut self, clocks: Ticks) {
        if let Some(byte) = self
            .drive_at(self.smart)
            .and_then(|unidisk| unidisk.read_byte(clocks))
        {
            self.rx_byte = byte;
            self.rx_bits = 8;
        }
    }

    /// Whether the drive is enabled: the motor switch, or the motor-off
    /// delay still running.
    pub fn active(&self, motor: bool) -> bool {
        motor || self.spin_down > 0
    }

    /// A phase-line access (`$C0E0`–`$C0E7`): set or clear phase bit
    /// `p` (shared by both drives).
    pub fn phase_write(&mut self, p: usize, on: bool) {
        self.phase = self.phase & !(1 << p) | ((on as u8) << p);
        let phase = self.phase;
        let drive = self.drives[self.selected as usize];
        if let Some(drive) = self.drive_at(drive) {
            drive.set_lines(phase);
        }
        if let Some(unidisk) = self.drive_at(self.smart) {
            unidisk.set_lines(phase);
        }
    }

    /// Whether phase bit `p` is set.
    pub fn phase_bits(&self, p: usize) -> bool {
        self.phase & (1 << p) != 0
    }

    /// An IWM register access (`$C0EC`–`$C0EF`).
    pub fn iwm_access(&mut self, addr: u16, write: bool, val: u8, motor: bool) {
        let writing = self.iwm.rw == Rw::Write;
        self.iwm.access(addr, write, val, motor);
        if !writing && self.iwm.rw == Rw::Write {
            // The write clock starts with the write mode
            let first_load = self.iwm.bit_clocks() - self.iwm.write_start_clocks();
            self.acc = first_load * BIT_CLOCK_FRACTION;
        }
    }

    /// An even-address IWM read (`$C0EC`/`$C0EE`), selected by Q6/Q7.
    pub fn iwm_read(&mut self, motor: bool) -> u8 {
        // The sense line of the selected 5.25" drive.  With no drive
        // connected the line reads high, as in MAME's iwm.cpp
        // (`!m_floppy`); whether the card pulls it up is not
        // documented.
        // While the SmartPort bus is enabled the UniDisk drives it as
        // /ACK.
        let phase = self.phase;
        let place = if self.smart_bus() {
            self.smart
        } else {
            self.drives[self.selected as usize]
        };
        let sense = self
            .drive_at(place)
            .is_none_or(|device| device.sense(phase));
        self.iwm.read(motor, sense)
    }
}

#[cfg(test)]
use super::unidisk::UniDisk;

#[cfg(test)]
impl DiskII {
    /// A controller with `count` 5.25" drives connected (0 to 2),
    /// behind a UniDisk 3.5 if `unidisk` is set.
    pub fn new(count: usize, unidisk: bool) -> Self {
        let mut disk = Self::default();
        let unidisk = unidisk.then(|| Box::new(UniDisk::new()) as Box<dyn SwimBusDevice>);
        let drives = (0..count).map(|_| Box::new(Drive5::new()) as Box<dyn SwimBusDevice>);
        for (slot, device) in Self::SLOT_IDS.iter().zip(unidisk.into_iter().chain(drives)) {
            disk.attach(slot, MadeDevice::Swim(device)).unwrap();
        }
        disk
    }

    /// A 5.25" drive (0 or 1), if that drive is connected.
    fn drive_525(&mut self, drive: usize) -> Option<&mut dyn SwimBusDevice> {
        self.drive_at(*self.drives.get(drive)?)
    }

    /// The UniDisk 3.5, if one is connected.
    fn unidisk(&mut self) -> Option<&mut dyn SwimBusDevice> {
        self.drive_at(self.smart)
    }

    /// A 5.25" drive that is connected, for the tests that look inside
    /// a drive.
    pub(super) fn drive(&mut self, drive: usize) -> &mut Drive5 {
        self.drive_525(drive).unwrap().as_drive5()
    }

    /// The UniDisk 3.5 that is connected, for the tests that look
    /// inside it.
    pub(super) fn smart_unidisk(&mut self) -> &mut UniDisk {
        self.unidisk().unwrap().as_unidisk()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use snow_floppy::bits525::{CELLS, DskOrder, TRACKS};
    use snow_floppy::loaders::{Woz, WozData, WozTrack};

    /// A disk of the data `data`, with no file
    fn no_file(data: Floppy525BitData) -> FloppyDisk<Floppy525BitData> {
        FloppyDisk::new(data, None, String::new(), true)
    }

    /// The drive keeps spinning for about a second after the motor is
    /// switched off (mode bit 2 clear), then stops.
    #[test]
    fn the_motor_off_delay() {
        let img = vec![0u8; TRACKS * 4096];
        let mut disk = DiskII::new(1, false);
        disk.drive(0)
            .stream
            .set_disk_525(Floppy525BitData::from_dsk(&img, DskOrder::Dos).map(no_file));
        disk.tick(700, true);
        disk.tick(3_500_000, false);
        assert!(disk.active(false));
        let cell = disk.drive(0).stream.track_position;
        disk.tick(700, false);
        assert_ne!(disk.drive(0).stream.track_position, cell, "still spinning");
        disk.tick(5_600_000, false);
        assert!(!disk.active(false));
        let cell = disk.drive(0).stream.track_position;
        disk.tick(700, false);
        assert_eq!(disk.drive(0).stream.track_position, cell, "stopped");
    }

    /// The head keeps its angle when it moves to a track of another
    /// length.
    #[test]
    fn the_head_keeps_its_angle_across_tracks() {
        // Track 0 under quarter-track 0, a track half as long under 4
        let bits = vec![0; CELLS / 8];
        let mut woz = woz(&bits, 32);
        woz.tmap = [Woz::NO_TRACK; QUARTERS];
        woz.tmap[0] = 0;
        woz.tmap[4] = 1;
        woz.tracks[0].count = CELLS;
        woz.tracks[1].count = CELLS / 2;
        let img = Floppy525BitData::from_woz(&woz).unwrap();
        let mut drive = Drive5::new();
        drive.stream.set_disk_525(Some(no_file(img)));
        drive.stream.track_position = CELLS / 2;
        // Coil 1, then coil 2: the head moves to quarter-track 2 (no
        // track there), then 4 (track 1)
        drive.set_phase(0x2);
        drive.set_phase(0x4);
        assert_eq!(drive.stream.track, 4);
        assert_eq!(drive.stream.track_position, CELLS / 4);
    }

    /// A 5.25" WOZ image with two tracks, under quarter-tracks 0-1 and 5
    fn woz(bits: &[u8], bit_timing: u8) -> WozData<'_> {
        let mut tmap = [Woz::NO_TRACK; QUARTERS];
        tmap[0] = 0;
        tmap[1] = 0;
        tmap[5] = 1;
        WozData {
            disk_type: Woz::DISK_525,
            write_protected: false,
            sides: 1,
            bit_timing,
            tmap,
            flux_map: None,
            tracks: vec![
                WozTrack {
                    data: bits,
                    count: 20,
                },
                WozTrack {
                    data: bits,
                    count: 24,
                },
            ],
            metadata: Default::default(),
        }
    }

    #[test]
    fn woz_tracks_are_read_under_their_map() {
        let bits = [0xD5, 0xAA, 0x96];
        let img = Floppy525BitData::from_woz(&woz(&bits, 32)).unwrap();

        // The turn is the track's length
        let mut drive = Drive5::new();
        drive.stream.set_disk_525(Some(no_file(img)));
        let turn: Vec<bool> = (0..20).map(|_| drive.stream.next_bit(0)).collect();
        assert_eq!(
            &turn[..8],
            &[true, true, false, true, false, true, false, true]
        );
        assert_eq!(drive.stream.track_position, 0);
    }

    #[test]
    fn a_woz_disk_sets_the_bit_rate() {
        let bits = [0xFF; 3];
        let mut disk = DiskII::new(1, false);
        assert_eq!(disk.cell_length(), 28 * 32);
        disk.drive(0).stream.set_disk_525(Some(no_file(
            Floppy525BitData::from_woz(&woz(&bits, 31)).unwrap(),
        )));
        assert_eq!(disk.cell_length(), 28 * 31);
    }

    /// `STA $C08F,X` reads `$C0EF` one cycle before it writes the byte there.
    /// The read starts the write mode, and the byte is still in time.
    #[test]
    fn the_first_byte_may_come_a_cycle_after_the_write_mode() {
        for phase in 0..STANDARD_BIT_CLOCKS {
            let mut disk = DiskII::new(0, false);
            disk.iwm_access(0xC0ED, false, 0, false);
            disk.iwm_access(0xC0EF, true, 0x07, false);
            disk.tick(phase, true);
            disk.iwm_access(0xC0EF, false, 0, true);
            disk.tick(7, true);
            disk.iwm_access(0xC0EF, true, 0xFF, true);
            disk.tick(7 * STANDARD_BIT_CLOCKS, true);
            disk.iwm_access(0xC0EC, false, 0, true);
            assert_eq!(disk.iwm_read(true) & 0xC0, 0xC0, "phase {phase}");
        }
    }

    /// With `STA $C0EF` alone the byte is out 34 cycles later. After a
    /// `BIT $C0EF` the byte comes too late for the first load, so it goes out
    /// at the second one, and the first is no underrun (measured on a real
    /// card).
    #[test]
    fn the_first_load_of_a_write_is_no_underrun() {
        let mut disk = DiskII::new(0, false);
        disk.iwm_access(0xC0ED, false, 0, false);
        disk.iwm_access(0xC0EF, true, 0x07, false);
        let mut handshake = |early_write_mode: bool, cycles: Ticks| {
            disk.iwm_access(0xC0EC, false, 0, true);
            disk.iwm_access(0xC0EE, false, 0, true);
            disk.iwm_access(0xC0ED, false, 0, true);
            if early_write_mode {
                disk.iwm_access(0xC0EF, false, 0, true);
                disk.tick(4 * 7, true);
            }
            disk.iwm_access(0xC0EF, true, 0xFF, true);
            disk.tick(cycles * 7, true);
            disk.iwm_access(0xC0EC, false, 0, true);
            disk.iwm_read(true) & 0xC0
        };
        assert_eq!(handshake(false, 4), 0xC0);
        assert_eq!(handshake(false, 33), 0xC0);
        assert_eq!(handshake(false, 34), 0x80);
        assert_eq!(handshake(true, 29), 0x40);
        assert_eq!(handshake(true, 30), 0xC0);
        assert_eq!(handshake(true, 53), 0xC0);
    }

    /// The bits of a byte written with no drive, for each clock mode
    #[test]
    fn the_mode_sets_the_length_of_a_bit() {
        for (mode, clocks) in [(0x07, 28), (0x0F, 14), (0x17, 32), (0x1F, 16)] {
            let mut disk = DiskII::new(0, false);
            disk.iwm_access(0xC0ED, false, 0, false);
            disk.iwm_access(0xC0EF, true, mode, false);
            assert_eq!(disk.cell_length(), clocks * BIT_CLOCK_FRACTION);
        }
    }

    #[test]
    fn the_iwm_streams_the_track() {
        // A 143 360-byte image whose sector 0 = 0..255; spin the drive
        // and read the stream like the Disk II firmware does (LDA
        // $C0EC polling, dedupe repeated register reads).
        let mut img = vec![0u8; TRACKS * 4096];
        for (i, b) in img.iter_mut().take(256).enumerate() {
            *b = i as u8;
        }
        let mut disk = DiskII::new(1, false);
        disk.drive(0)
            .stream
            .set_disk_525(Floppy525BitData::from_dsk(&img, DskOrder::Dos).map(no_file));
        let mut runs: Vec<(u8, usize)> = Vec::new();
        for _ in 0..(CELLS * 9) / 8 + 16 {
            disk.tick(7, true);
            // The data register is selected with Q6=Q7=0: clear both
            // (the even accesses) before the read.
            disk.iwm_access(0xC0EC, false, 0, true);
            disk.iwm_access(0xC0EE, false, 0, true);
            let v = disk.iwm_read(true);
            if v & 0x80 != 0 {
                match runs.last_mut() {
                    Some((b, n)) if *b == v => *n += 1,
                    _ => runs.push((v, 1)),
                }
            }
        }
        // Incomplete bytes are skipped, so repeated nibbles merge into one
        // run; the sector-0 address field is the run sequence: prologue, the
        // 4-and-4 volume FE, the track and position fields (four AA
        // nibbles — hence a 4x-long run), the checksum and epilogue.
        let values: Vec<u8> = runs.iter().map(|(b, _)| *b).collect();
        let want = [
            0xD5, 0xAA, 0x96, 0xFF, 0xFE, 0xAA, 0xFF, 0xFE, 0xDE, 0xAA, 0xEB,
        ];
        let pos = values
            .windows(want.len())
            .position(|w| w == want.as_slice())
            .expect("the address field run sequence never appeared");
        // The AA run covers the track + position fields: 4 nibbles.
        let (_, n_aa) = runs[pos + 5];
        let (_, n_fe) = runs[pos + 3];
        assert!(
            n_aa >= n_fe * 3 && n_aa <= n_fe * 5,
            "AA run {n_aa} vs FE run {n_fe}"
        );
        // The data prologue follows.
        let want2 = [0xD5, 0xAA, 0xAD];
        assert!(
            values.windows(3).skip(pos).any(|w| w == want2),
            "the data prologue never appeared"
        );
    }

    /// The data register of the sync mode, after each bit
    #[test]
    fn the_data_register_shows_the_bits_as_they_come() {
        let mut iwm = Iwm::default();
        let mut read = |bits: &str| -> Vec<u8> {
            bits.bytes()
                .map(|bit| {
                    iwm.cell(bit == b'1');
                    iwm.data
                })
                .collect()
        };
        assert_eq!(
            read("11010101"),
            [0x01, 0x03, 0x06, 0x0D, 0x1A, 0x35, 0x6A, 0xD5]
        );
        assert_eq!(
            read("10101010"),
            [0xD5, 0x02, 0x05, 0x0A, 0x15, 0x2A, 0x55, 0xAA]
        );
        // The zeros of a self-sync byte before the next byte
        assert_eq!(read("00101")[..4], [0xAA, 0xAA, 0xAA, 0x02]);
    }

    /// The write shifter runs with no drive connected: the SmartPort
    /// send's ready and underrun waits have no time limit.
    #[test]
    fn the_iwm_writes_without_a_drive() {
        let mut disk = DiskII::new(0, false);
        // Mode $07 (latched, async, immediate off) with the motor off.
        disk.iwm_access(0xC0ED, false, 0, false);
        disk.iwm_access(0xC0EF, true, 0x07, false);
        // A byte written with the motor on starts the write mode.
        disk.tick(7, true);
        disk.iwm_access(0xC0EF, true, 0xFF, true);
        // Q6 clear, Q7 set: the handshake register.
        disk.iwm_access(0xC0EC, false, 0, true);
        assert_eq!(disk.iwm_read(true) & 0xC0, 0x40, "the byte is pending");
        disk.tick(56, true);
        assert_eq!(disk.iwm_read(true) & 0xC0, 0xC0, "the byte loaded");
        disk.tick(448, true);
        assert_eq!(disk.iwm_read(true) & 0x40, 0, "the shifter underran");
    }

    /// The sense line of an empty drive follows phase 1; with no drive
    /// connected it reads high whatever the phases.
    #[test]
    fn sense_without_drive() {
        let mut disk = DiskII::new(1, false);
        // Q6 set, Q7 clear: the status register
        disk.iwm_access(0xC0ED, false, 0, false);
        assert_eq!(disk.iwm_read(false) & 0x80, 0, "empty drive");
        disk.phase_write(1, true);
        assert_ne!(disk.iwm_read(false) & 0x80, 0, "empty drive, phase 1");
        disk.phase_write(1, false);

        disk.selected = true;
        assert_ne!(disk.iwm_read(false) & 0x80, 0, "no drive");
        assert!(disk.drive_525(1).is_none());
    }

    #[test]
    fn the_devices_of_the_disk_port_are_reached_by_slot() {
        fn model(disk: &mut DiskII, slot: &str) -> Option<DeviceModel> {
            BusOps::device(disk, slot).map(|device| device.info().model)
        }
        fn drive() -> MadeDevice {
            MadeDevice::Swim(Box::new(Drive5::new()))
        }

        // A UniDisk 3.5, and a 5.25" drive behind it
        let mut disk = DiskII::new(1, true);
        assert_eq!(model(&mut disk, "1"), Some(DeviceModel::UniDisk35));
        assert_eq!(model(&mut disk, "2"), Some(DeviceModel::Apple525Drive));
        assert_eq!(model(&mut disk, "3"), None);
        assert_eq!((disk.smart, disk.drives), (Some(0), [Some(1), None]));

        // A place that is taken is refused, and so is one the port doesn't have
        assert!(disk.attach("2", drive()).is_err());
        assert!(disk.attach("3", drive()).is_err());

        // Without the UniDisk 3.5, the drive behind it is still drive 1
        disk.detach("1").unwrap();
        assert!(disk.detach("1").is_err());
        assert_eq!((disk.smart, disk.drives), (None, [Some(1), None]));

        // A drive put in front of it becomes drive 1
        disk.attach("1", drive()).unwrap();
        assert_eq!((disk.smart, disk.drives), (None, [Some(0), Some(1)]));
    }

    /// A file of its own for a test, removed when the test is done
    pub(in super::super) struct TestFile(pub std::path::PathBuf);

    impl TestFile {
        pub(in super::super) fn new(name: &str, bytes: &[u8]) -> Self {
            let path =
                std::env::temp_dir().join(format!("snow_iie_{}_{}", std::process::id(), name));
            std::fs::write(&path, bytes).unwrap();
            Self(path)
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn a_drive_loads_and_ejects_a_dsk_file() {
        use crate::devices::floppy_manager::{FloppyAccessMode, FloppyManager};

        let FunctionInfo::Floppy(info) = INFO.function else {
            unreachable!()
        };
        let mut manager = FloppyManager::default();
        let mut drive = Drive5::new();
        assert!(drive.status().ejected);

        let file = TestFile::new("disk.dsk", &vec![0; TRACKS * 16 * 256]);
        manager
            .load(
                &info,
                &mut drive,
                &file.0,
                FloppyAccessMode::NoWriteback,
                &[],
            )
            .unwrap();
        let status = drive.status();
        assert!(!status.ejected);
        assert!(status.title.ends_with("disk.dsk"));
        assert!(!status.writeback_supported);
        // The drive never writes: its disks are write-protected
        assert!(drive.stream.disk_525().unwrap().write_protected);

        drive.eject();
        assert!(drive.status().ejected);
        assert_eq!(drive.status().title, "");
        assert!(drive.take_ejected().is_some());

        // What only a Mac drive does
        assert!(drive.set_rpm_adjustment(1).is_err());
        let blank = manager.insert_blank(&info, &mut drive, snow_floppy::FloppyType::Mac800K);
        assert!(blank.is_err());
    }

    #[test]
    fn a_drive_refuses_what_is_not_a_disk() {
        use crate::devices::floppy_manager::{FloppyAccessMode, FloppyManager};

        let FunctionInfo::Floppy(info) = INFO.function else {
            unreachable!()
        };
        let mut manager = FloppyManager::default();
        let mut drive = Drive5::new();
        let file = TestFile::new("short.dsk", &[0; 1000]);
        let e = manager.load(
            &info,
            &mut drive,
            &file.0,
            FloppyAccessMode::NoWriteback,
            &[],
        );
        let e = format!("{:#}", e.unwrap_err());
        assert!(e.starts_with("Cannot load image"), "{e}");
        assert!(e.ends_with("not a 143 360-byte 16-sector DSK image"), "{e}");

        let none = std::path::Path::new("/nowhere/none.dsk");
        assert!(
            manager
                .load(&info, &mut drive, none, FloppyAccessMode::NoWriteback, &[])
                .is_err()
        );
        assert!(drive.status().ejected);
    }
}
