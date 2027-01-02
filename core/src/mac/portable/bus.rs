use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::normandy::Normandy;
use super::pmgr::Pmgr;
use super::via::Via;
use super::video::Video;
use crate::bus::access::{Bus68000, BusAccess, BusResponse, bus_access_byte_lane, bus_access_word};
use crate::bus::native_clock::{DeviceCycle, NativeClock, WaitTicks};
use crate::bus::{
    Address, Bus, BusMember, InspectRun, InspectableBus, IrqSource, inspect_read_bytes,
};
use crate::debuggable::Debuggable;
use crate::devices::{BusOps, DeviceConfig, DeviceModel, DeviceOps, built_in, bus_id};
use crate::emulator::comm::EmulatorSpeed;
use crate::emulator::{EmuContext, MachineConfig, MouseMode};
use crate::keymap::KeyEvent;
use crate::mac::adb::{AdbEvent, AdbKeyboard, AdbMouse};
use crate::mac::rtc::Rtc;
use crate::mac::scc::{RTXC_FREQUENCY, Scc, SccCh};
use crate::mac::scsi::bus::ScsiBus;
use crate::mac::scsi::controller::ScsiController;
use crate::mac::sound::asc::Asc;
use crate::mac::swim::Swim;
use crate::mac::via_common::{LineState, ViaLine};
use crate::mac::{AbsoluteMouse, MacModel, WARM_START_SIGNATURE};
use crate::renderer::{AUDIO_BUFFER_SAMPLES, AUDIO_CHANNELS, AudioProvider, null_audio_sink};
use crate::tickable::{Tickable, Ticks};
use crate::types::{Byte, LatchingEvent, MouseEvent};

use crate::mac::portable::normandy;
use anyhow::Result;
use log::*;
use num_traits::ToBytes;
use serde::{Deserialize, Serialize};

/// Frequency of the bus of the real hardware, without overclocking: C16M,
/// which the CPU runs at
const BUS_FREQUENCY: Ticks = 15_667_200;

/// Frequency of the master clock (C16M) the ASC clock is derived from
const C16M_FREQUENCY: Ticks = 15_667_200;

/// Clocks the SCC needs between accesses (fitted to measured back to back
/// reads)
const SCC_RECOVERY: Ticks = 17;

/// Size of the blocks of the address map
const MAP_BLOCK_SHIFT: u32 = 16;
const MAP_BLOCKS: usize = 1 << (24 - MAP_BLOCK_SHIFT);

/// What answers in a block of the address map
#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    None,
    Ram,
    /// Writes ignored
    Rom,
    /// ROM on reads, RAM on writes
    RomOverRam,
    /// Reads unimplemented, writes ignored
    Ignored,
    /// SLIM ROM, writes ignored
    SlimRom,
    Normandy,
    Swim,
    Via,
    /// Test software region / extension ROM
    ExtRom,
    Scsi,
    Video,
    Asc,
    Scc,
}

/// Address map: the region of each block, with the boot overlay off and on
type AddressMap = [[Region; MAP_BLOCKS]; 2];

#[derive(Serialize, Deserialize)]
pub struct MacPortableBus {
    /// The currently emulated Macintosh model
    model: MacModel,

    rom_mask: usize,
    rom: Vec<u8>,
    extension_rom: Vec<u8>,
    pub(crate) ram: Vec<u8>,

    pub(crate) via: Via,
    /// Counts clock ticks at native frequency for the power manager, which
    /// is ticked on each CPU cycle, regardless of overclocking
    pmgr_clock: NativeClock,
    pub(crate) scc: Scc,
    /// Native time the SCC can be accessed again
    scc_ready: Ticks,
    pub(crate) video: Video,
    pub(crate) asc: Asc,
    asc_clock: Ticks,
    mouse_ready: bool,
    pub(crate) swim: Swim,
    pub(crate) scsi: ScsiController,
    pub(crate) pmgr: Pmgr,
    normandy: Normandy,

    #[serde(skip, default = "empty_map")]
    map: AddressMap,

    /// Emulation speed setting
    pub(crate) speed: EmulatorSpeed,

    /// Counts clock ticks at native frequency, regardless of overclocking
    native_clock: NativeClock,

    /// Last vblank time (for syncing to video)
    /// Not serializing this because it is only used for determining how long to
    /// sleep for in Video speed mode.
    #[serde(skip, default = "Instant::now")]
    vblank_time: Instant,
    vblank_clock: Ticks,

    /// Programmer's key pressed
    progkey_pressed: LatchingEvent,

    /// Mouse mode
    mouse_mode: MouseMode,
}

impl MacPortableBus {
    /// The devices on the logic board, by the id of their slot on the `Built-in` bus
    pub const BUILT_IN: &[(&str, DeviceModel)] = &[(built_in::VIDEO, DeviceModel::PortableVideo)];

    /// Value to return on open bus
    /// Certain applications (e.g. Animation Toolkit) rely on this.
    const OPENBUS: u8 = 0;

    /// The logic board of a machine, with its built-in devices and nothing in its slots.
    /// `devices` is the list of device configs of the machine: it has what was chosen for a
    /// built-in device.
    pub fn new(machine: &MachineConfig, _devices: &[DeviceConfig]) -> Result<Self> {
        let &MachineConfig {
            model,
            rom,
            extension_rom,
            ram_size,
            mouse_mode,
            ..
        } = machine;
        let ram_size = ram_size.unwrap_or_else(|| model.ram_size_default());

        if extension_rom.is_some() {
            info!("Extension ROM present");
        }

        let rom = {
            let mut rom = rom.to_vec();

            // Patch the ROM if using the 15MB RAM mod
            if model == MacModel::Portable15MB {
                rom[0x01..=0x03].copy_from_slice(&[0xC9, 0xE4, 0xB1]);
                rom[0x05..=0x07].copy_from_slice(&[0xF3, 0xFF, 0x70]);
                rom[0x67] = 0xF0;
                rom[0x3EBD] = 0xA0;
                rom[0x29D33] = 0xF8;
                rom[0x29DB3] = 0xF8;
                rom[0x3FF70..=0x3FF7B].copy_from_slice(&[
                    0x4A, 0x39, 0x00, 0x90, 0x00, 0x2A, 0x4E, 0xF9, 0x00, 0xF0, 0x00, 0x2A,
                ]);
            }

            rom
        };

        let mut bus = Self {
            model,

            rom_mask: rom.len() - 1,
            rom,
            extension_rom: extension_rom.map(Vec::from).unwrap_or_default(),
            ram: vec![0; ram_size],
            via: Via::new(),
            pmgr_clock: NativeClock::new(BUS_FREQUENCY),
            video: Video::default(),
            scc: Scc::new(RTXC_FREQUENCY),
            scc_ready: 0,
            swim: Swim::new(model.fdd_hd(), BUS_FREQUENCY),
            scsi: ScsiController::new(),
            asc: Asc::default(),
            asc_clock: 0,
            mouse_ready: false,

            map: build_map(model),
            speed: EmulatorSpeed::Accurate,
            native_clock: NativeClock::new(BUS_FREQUENCY),
            vblank_time: Instant::now(),
            vblank_clock: 0,
            progkey_pressed: LatchingEvent::default(),
            mouse_mode,
            pmgr: Pmgr::new(),
            normandy: Normandy::new(),
        };

        bus.disable_memtest();

        bus.pmgr.adb_add_device(AdbMouse::new());
        bus.pmgr.adb_add_device(AdbKeyboard::new());

        Ok(bus)
    }

    /// Reinstalls things that can't be serialized and does some updates upon deserialization
    pub fn after_deserialize(&mut self) {
        self.map = build_map(self.model);
        self.asc.after_deserialize();
    }

    pub fn model(&self) -> MacModel {
        self.model
    }

    pub fn get_effective_speed(&self) -> f64 {
        self.pmgr.rtc.effective_speed()
    }

    pub fn set_audio_provider(&mut self, provider: &mut dyn AudioProvider) -> Result<()> {
        let sink = provider
            .create_stream(22050, AUDIO_CHANNELS as u8, AUDIO_BUFFER_SAMPLES as u16)
            .unwrap_or_else(|_| null_audio_sink());
        self.asc.set_sink(sink);

        Ok(())
    }

    /// Makes the ROM skip its memory test
    fn disable_memtest(&mut self) {
        let (addr, value) = WARM_START_SIGNATURE;
        info!("Skipping memory test");
        self.write_ram(addr, value);
    }

    #[allow(clippy::needless_pass_by_value)]
    fn write_ram<T: ToBytes>(&mut self, addr: Address, val: T) {
        let addr = addr as usize;
        let bytes = val.to_be_bytes();
        for (i, &b) in bytes.as_ref().iter().enumerate() {
            self.ram[addr + i] = b;
        }
    }

    fn region(&self, addr: Address) -> Region {
        self.map[usize::from(self.normandy.overlay)][(addr >> MAP_BLOCK_SHIFT) as usize]
    }

    fn read_byte(&mut self, region: Region, addr: Address) -> Option<Byte> {
        match region {
            Region::Ram => self.normal_ram_read(addr),
            Region::Rom | Region::RomOverRam => {
                Some(*self.rom.get(addr as usize & self.rom_mask).unwrap_or(&0xFF))
            }
            Region::SlimRom => self.normandy.read(addr),
            Region::ExtRom => Some(
                *self
                    .extension_rom
                    .get((addr - 0xF8_0000) as usize)
                    .unwrap_or(&0xFF),
            ),
            Region::Video => Some(self.video.framebuffer[(addr & 0x7FFF) as usize]),
            _ => None,
        }
    }

    fn write_byte(&mut self, region: Region, addr: Address, val: Byte) -> Option<()> {
        match region {
            Region::Ram | Region::RomOverRam => self.normal_ram_write(addr, val),
            Region::Rom | Region::Ignored | Region::SlimRom => Some(()),
            Region::Video => Some(self.video.framebuffer[(addr & 0x7FFF) as usize] = val),
            _ => None,
        }
    }

    fn swim_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        self.swim.read(addr).map(u32::from)
    }

    fn swim_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        self.swim.write(addr, val as Byte)
    }

    fn via_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        self.via.read(addr).map(u32::from)
    }

    fn via_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        self.via.write(addr, val as Byte)?;
        // The SWIM SEL line is the VIA's PB5 pin
        self.swim.sel = self.via.pb().headsel();
        Some(())
    }

    /// A9 is the controller's DACK: a pseudo-DMA data register read
    fn scsi_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        if addr & 0x200 != 0 {
            return Some(self.scsi.read_dma().into());
        }
        self.scsi.read(addr).map(u32::from)
    }

    /// A9 is the controller's DACK: a pseudo-DMA data register write
    fn scsi_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        if addr & 0x200 != 0 {
            self.scsi.write_dma(val as Byte);
            return Some(());
        }
        self.scsi.write(addr, val as Byte)
    }

    fn scc_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        self.scc.read(addr >> 1).map(u32::from)
    }

    fn scc_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        self.scc.write(addr >> 1, val as Byte)
    }

    fn normandy_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        self.normandy.read(addr).map(u32::from)
    }

    fn normandy_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        self.normandy.write(addr, val as Byte)
    }

    /// The SCC is on the upper byte lane, A/B on A1 and D/C on A2. The GLU
    /// holds off an access until it has had the time it needs since the
    /// previous one.
    ///
    /// The GLU makes its /RD and /WR from A15 too: reads are documented at
    /// $FD0000 and writes at $FD8000. What an access to the other half does
    /// isn't, so the SCC is read on reads and written on writes anywhere.
    fn scc_cycle(&mut self, acc: BusAccess<Bus68000>, w: WaitTicks) -> BusResponse {
        // When overclocking, acc.pending is 0 after device_sync(), and native
        // ticks are CPU ticks otherwise
        let now = self.native_clock.native_ticks() + acc.pending;
        let hold = self.scc_ready.saturating_sub(now);
        // The access itself takes 8 clocks
        self.scc_ready = now + hold + 8 + SCC_RECOVERY;
        let w = self.native_clock.scale_dev_waits(w, hold);
        bus_access_byte_lane::<2, 0, _, _>(acc, w, self, Self::scc_read, Self::scc_write)
    }

    /// The VIA is on the upper byte lane, at even addresses. Normandy clocks it
    /// at C16M / 20 and makes its chip select and /DTACK; the CPU's own E clock
    /// isn't used. An access waits for a tick of the VIA clock, when the
    /// register is accessed, and ends VIA_END clocks after it: 13 to 32 clocks
    /// in all, as measured for reads.
    fn via_cycle(&mut self, acc: BusAccess<Bus68000>) -> BusResponse {
        match self.native_clock.via_sync(&acc, normandy::VIA_END) {
            DeviceCycle::Stall(n) => BusResponse::Stall(n),
            DeviceCycle::Access(w) => {
                bus_access_byte_lane::<2, 0, _, _>(acc, w, self, Self::via_read, Self::via_write)
            }
        }
    }

    /// An access to a device takes native time: the VIA is synchronous with
    /// the VIA clock, the other devices start on a native tick and take
    /// `waits` wait states, from Normandy.
    fn io_access(&mut self, acc: BusAccess<Bus68000>, region: Region, waits: Ticks) -> BusResponse {
        if matches!(region, Region::Via) {
            return self.via_cycle(acc);
        }
        let w = match self.native_clock.device_sync(&acc) {
            DeviceCycle::Stall(n) => return BusResponse::Stall(n),
            DeviceCycle::Access(w) => self.native_clock.scale_dev_waits(w, waits),
        };
        match region {
            // On the lower byte lane, at odd addresses
            Region::Swim => {
                let hold = self.swim.hold(&self.native_clock);
                let w = self.native_clock.scale_dev_waits(w, hold);
                bus_access_byte_lane::<2, 1, _, _>(acc, w, self, Self::swim_read, Self::swim_write)
            }
            // On the upper byte lane, its /IOR and /IOW decoded by the GLU
            Region::Scsi => {
                bus_access_byte_lane::<2, 0, _, _>(acc, w, self, Self::scsi_read, Self::scsi_write)
            }
            Region::Scc => self.scc_cycle(acc, w),
            // The CPU GLU only has D0-D3: on the lower byte lane
            Region::Normandy => bus_access_byte_lane::<2, 1, _, _>(
                acc,
                w,
                self,
                Self::normandy_read,
                Self::normandy_write,
            ),
            Region::Asc => bus_access_word(acc, w, self, Self::asc_read, Self::asc_write),
            Region::Video | Region::None => bus_access_word(
                acc,
                w,
                self,
                |bus, addr, len| Some(bus.read_bytes(region, addr, len)),
                |bus, addr, len, val| {
                    bus.write_bytes(region, addr, len, val);
                    Some(())
                },
            ),
            _ => unreachable!(),
        }
    }

    /// The ASC is on the upper byte lane with /UDS as its A0, and a buffer
    /// copies its lane to the lower one on reads with /LDS. A byte access
    /// reaches the register at its address, a word access the register at
    /// the even address, the byte on both halves on reads.
    fn asc_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let val = u32::from(self.asc.read(addr & 0xFFF)?);
        Some(if len == 2 { val * 0x0101 } else { val })
    }

    fn asc_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        // The upper byte on a word write
        let val = (val >> (8 * (len - 1))) as Byte;
        self.asc.write(addr & 0xFFF, val)
    }

    /// Reads the bytes of a cycle one at a time, as the byte interface did
    fn read_bytes(&mut self, region: Region, addr: Address, len: u32) -> u32 {
        (addr..addr + len).fold(0, |v, a| {
            let val = self.read_byte(region, a).unwrap_or_else(|| {
                warn!("Read from unimplemented address: {:08X}", a);
                Self::OPENBUS
            });
            (v << 8) | u32::from(val)
        })
    }

    /// Writes the bytes of a cycle one at a time, as the byte interface did
    fn write_bytes(&mut self, region: Region, addr: Address, len: u32, val: u32) {
        for a in addr..addr + len {
            let val = (val >> (8 * (addr + len - 1 - a))) as Byte;
            if self.write_byte(region, a, val).is_none() {
                warn!("Write to unimplemented address: {:08X} {:02X}", a, val);
            }
        }
    }

    // RAM and ROM a word at a time: a word is at an even address, so its
    // bytes are both in or both out of the RAM, and in the same page

    fn ram_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let idx = addr as usize;
        Some(match self.ram.get(idx..idx + len as usize) {
            Some(&[hi, lo]) => u32::from(u16::from_be_bytes([hi, lo])),
            Some(&[b]) => u32::from(b),
            _ => 0,
        })
    }

    fn ram_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let idx = addr as usize;
        let bytes = &(val as u16).to_be_bytes()[2 - len as usize..];
        if let Some(ram) = self.ram.get_mut(idx..idx + bytes.len()) {
            ram.copy_from_slice(bytes);
        }
        Some(())
    }

    fn rom_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let idx = addr as usize & self.rom_mask;
        Some(match self.rom.get(idx..idx + len as usize) {
            Some(&[hi, lo]) => u32::from(u16::from_be_bytes([hi, lo])),
            Some(&[b]) => u32::from(b),
            _ => self.read_bytes(Region::Rom, addr, len),
        })
    }

    fn normal_ram_write(&mut self, addr: Address, val: Byte) -> Option<()> {
        if addr < self.ram.len() as u32 {
            let idx = addr as usize;
            Some(self.ram[idx] = val)
        } else {
            Some(())
        }
    }

    fn normal_ram_read(&self, addr: Address) -> Option<Byte> {
        if addr < self.ram.len() as u32 {
            Some(self.ram[addr as usize])
        } else {
            Some(0x00)
        }
    }

    /// Updates the mouse position (relative coordinates) and button state
    pub fn mouse_update_rel(&mut self, relx: i16, rely: i16, button: Option<bool>) {
        if self.mouse_mode == MouseMode::Disabled {
            return;
        }

        if button.is_some() {
            self.pmgr.adb_event(&AdbEvent::Mouse(MouseEvent {
                button,
                rel_movement: None,
            }));
        }

        if relx == 0 && rely == 0 {
            return;
        }

        match self.mouse_mode {
            MouseMode::Absolute => {
                // Handled through mouse_update_abs()
            }
            MouseMode::RelativeHw => {
                self.pmgr.adb_event(&AdbEvent::Mouse(MouseEvent {
                    button: None,
                    rel_movement: Some((relx.into(), rely.into())),
                }));
            }
            MouseMode::Disabled => unreachable!(),
        }
    }

    /// Offset in the RAM of the byte at physical address `addr`, if it is in RAM
    fn inspect_ram_offset(&self, addr: Address) -> Option<usize> {
        if addr >= 0x00F0_0000 {
            return None;
        }
        (self.region(addr) == Region::Ram && (addr as usize) < self.ram.len())
            .then_some(addr as usize)
    }

    /// Updates the mouse position in absolute mode, given the current value
    /// of RawMouse. Returns what the low memory globals of the OS should hold
    /// for it, if they should change.
    pub fn mouse_update_abs(
        &mut self,
        x: u16,
        y: u16,
        rawmouse: (u16, u16),
    ) -> Option<AbsoluteMouse> {
        if self.mouse_mode == MouseMode::Disabled {
            return None;
        }

        if !self.mouse_ready && rawmouse != (15, 15) {
            // Wait until the boot process has initialized the mouse position so we don't
            // interfere with the memory test.
            return None;
        }
        self.mouse_ready = true;

        // Trigger ADB update to disable idle
        if self.normandy.idle_speed {
            self.pmgr.adb_event(&AdbEvent::Mouse(MouseEvent {
                button: None,
                rel_movement: None,
            }));
        }

        // Report updated mouse coordinates to OS
        Some(AbsoluteMouse {
            mtemp: (x, y),
            // SE+ needs to see even a small difference between the current (RawMouse)
            // and new (MTemp) position, otherwise the change is ignored.
            rawmouse: (x.wrapping_add_signed(-1), y.wrapping_add_signed(1)),
        })
    }

    /// Configures emulator speed
    pub fn set_speed(&mut self, speed: EmulatorSpeed) {
        info!("Emulation speed: {:?}", speed);
        self.speed = speed;
    }

    /// Frequency of the bus of the real hardware, without overclocking
    #[inline(always)]
    pub const fn bus_frequency(&self) -> Ticks {
        BUS_FREQUENCY
    }

    /// Sets the frequency of the bus, or goes back to the one of the real
    /// hardware
    pub fn set_overclock(&mut self, bus_frequency: Option<u64>) {
        let freq = bus_frequency.unwrap_or_else(|| self.bus_frequency());
        self.native_clock.set_cpu_frequency(freq);
        self.pmgr_clock.set_cpu_frequency(freq);
    }

    pub fn set_mouse_mode(&mut self, mode: MouseMode) {
        self.mouse_mode = mode;
    }

    pub fn mouse_mode(&self) -> MouseMode {
        self.mouse_mode
    }

    /// The display that the guest's Slot Manager knows by the slot number and the id of the
    /// slot resource of its driver's AuxDCE. None: this machine has one display.
    #[allow(non_snake_case)]
    pub fn display_from_Mac_AuxDCE(
        &self,
        _dctl_slot: u8,
        _dctl_slot_id: u8,
    ) -> Option<(String, String, usize)> {
        None
    }

    /// Wait states of a bus cycle
    fn wait_states(&mut self, region: Region, acc: &BusAccess<Bus68000>) -> Option<Ticks> {
        let now = self.native_clock.native_ticks() + acc.pending;
        let waits = self.normandy.wait_states(acc.addr, now);
        // 15MB mod card has zero wait states, normandy bypassed
        if self.model == MacModel::Portable15MB
            && matches!(region, Region::Ram | Region::Rom | Region::RomOverRam)
        {
            return Some(0);
        }
        waits
    }

    fn undecoded_cycle(&mut self, acc: &BusAccess<Bus68000>) -> BusResponse {
        if let DeviceCycle::Stall(n) = self.native_clock.device_sync(acc) {
            return BusResponse::Stall(n);
        }
        let now = self.native_clock.native_ticks() + acc.pending;
        if let Some(left) = self.normandy.berr_wait(now) {
            return BusResponse::Stall(self.native_clock.scale_dev_waits(0, left));
        }
        let rw = if acc.write { "write" } else { "read" };
        warn!("Bus error ({}) at undecoded address: {:06X}", rw, acc.addr);
        BusResponse::BusError
    }

    /// SCSI access with DACK waits for DRQ, or ends in a bus error
    fn scsi_drq_wait(&mut self, acc: &BusAccess<Bus68000>) -> Option<BusResponse> {
        if self.scsi.get_drq() {
            self.normandy.berr_cancel();
            return None;
        }
        Some(match self.undecoded_cycle(acc) {
            // In short steps, as DRQ can still come
            BusResponse::Stall(n) => BusResponse::Stall(n.min(16)),
            resp => resp,
        })
    }

    /// Programmer's key pressed
    pub fn progkey(&mut self) {
        self.progkey_pressed.set();
    }

    /// The SCSI bus
    pub(crate) fn scsi_mut(&mut self) -> Option<&mut ScsiBus> {
        Some(self.scsi.bus_mut())
    }

    /// Finishes the SCSI command in flight, if any
    pub(crate) fn scsi_settle(&mut self) {
        self.scsi.settle();
    }

    /// The bus with this id, for the emulator's device code
    pub(crate) fn bus_ops(&mut self, bus: &str) -> Option<&mut dyn BusOps> {
        match bus {
            bus_id::SCSI => Some(self.scsi.bus_mut()),
            bus_id::SWIM => Some(&mut self.swim),
            bus_id::HD20 => Some(self.swim.chain()),
            bus_id::BUILT_IN => Some(self),
            _ => None,
        }
    }

    pub fn keyboard_event(&mut self, ke: KeyEvent) {
        self.pmgr.adb_event(&AdbEvent::Key(ke));
    }

    pub fn input_release_all(&mut self) {
        self.pmgr.adb_event(&AdbEvent::ReleaseAll);
    }

    pub fn rtc_mut(&mut self) -> &mut Rtc {
        &mut self.pmgr.rtc
    }

    /// Sets the file the PRAM is kept in. It is loaded if it exists and created otherwise, then
    /// kept up to date.
    pub fn persist_pram(&mut self, path: &Path) {
        self.rtc_mut().load_pram(path);
    }

    /// Sets the date and time of the clock
    pub fn set_datetime(&mut self, dt: chrono::NaiveDateTime) {
        self.rtc_mut().set_datetime(dt);
    }
}

/// The machine is its `Built-in` bus: a built-in device is one of its fields
impl BusOps for MacPortableBus {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        match slot {
            built_in::VIDEO => Some(&mut self.video),
            _ => None,
        }
    }
}

impl Bus<Address, Byte> for MacPortableBus {
    type Cpu = Bus68000;

    fn get_mask(&self) -> Address {
        0x00FFFFFF
    }

    #[inline(always)]
    fn access(&mut self, acc: BusAccess<Bus68000>) -> Result<BusResponse> {
        let region = self.region(acc.addr);
        let Some(waits) = self.wait_states(region, &acc) else {
            return Ok(self.undecoded_cycle(&acc));
        };
        // Wait for SCSI pseudo-DMA
        if matches!(region, Region::Scsi)
            && acc.addr & 0x200 != 0
            && let Some(resp) = self.scsi_drq_wait(&acc)
        {
            return Ok(resp);
        }
        let resp = match region {
            Region::Swim
            | Region::Via
            | Region::Scsi
            | Region::Scc
            | Region::Normandy
            | Region::Asc
            | Region::Video
            | Region::None => self.io_access(acc, region, waits),
            Region::Ram => bus_access_word(acc, waits, self, Self::ram_read, Self::ram_write),
            Region::Rom => bus_access_word(acc, waits, self, Self::rom_read, |_, _, _, _| Some(())),
            _ => bus_access_word(
                acc,
                waits,
                self,
                |bus, addr, len| Some(bus.read_bytes(region, addr, len)),
                |bus, addr, len, val| {
                    bus.write_bytes(region, addr, len, val);
                    Some(())
                },
            ),
        };
        let (data, waits) = match resp {
            BusResponse::Ack { data, waits, .. } => (data, waits),
            BusResponse::Stall(_) => return Ok(resp),
            BusResponse::BusError if acc.write => {
                warn!(
                    "Write to unimplemented address: {:08X} {:02X}",
                    acc.addr, acc.data
                );
                (0, waits)
            }
            BusResponse::BusError => {
                warn!("Read from unimplemented address: {:08X}", acc.addr);
                (Self::OPENBUS.into(), waits)
            }
        };

        Ok(BusResponse::ack(2, data, waits))
    }

    fn reset(&mut self, hard: bool) -> Result<bool> {
        if hard {
            // Clear RAM
            self.ram.fill(0);

            self.disable_memtest();
        }

        self.pmgr.reset();

        self.swim.reset();
        self.scc = Scc::new(RTXC_FREQUENCY);
        self.via.reset();
        self.swim.sel = self.via.pb().headsel();
        self.asc.reset();
        self.mouse_ready = false;
        self.normandy.reset();
        Ok(true)
    }

    fn localtalk_poll_needed(&self) -> bool {
        self.scc.localtalk_poll_needed(SccCh::B)
    }

    fn take_reset_request(&mut self) -> bool {
        // Double fault condition, TODO more accurate double fault handling
        self.normandy.outputs_off() && !self.normandy.clock_stopped()
    }

    fn cpu_clock_stopped(&self) -> bool {
        self.normandy.clock_stopped()
    }

    fn cpu_tick(&mut self, ticks: Ticks) -> Result<()> {
        // This is called from the CPU per bus access (fine-grained).
        // The power manager needs accuracy beyond instruction granularity.
        self.pmgr.a_out = self.via.pa().0;
        self.pmgr.a_in = self.via.a_in.0;
        self.pmgr.pmreq = self.via.pb().pmreq();
        let mut pmgr_ticks = 0;
        let mut cpu = ticks;
        while cpu > 0 {
            let step = self.pmgr_clock.advance(cpu, None);
            if step.native == 0 {
                break;
            }
            cpu -= step.cpu_used;
            pmgr_ticks += step.native;
        }
        self.pmgr.tick(pmgr_ticks, ())?;
        self.via.b_in.set_pmack(self.pmgr.pmack);
        self.via.a_in.0 = self.pmgr.a_in;
        if self.pmgr.take_pmint() {
            self.via.set_line(ViaLine::CB1, LineState::Pulse);
        }
        if self.pmgr.take_onesec() {
            self.via.set_line(ViaLine::CA2, LineState::Pulse);
        }

        Ok(())
    }
}

impl Tickable for MacPortableBus {
    fn tick(&mut self, ticks: Ticks, _: ()) -> Result<Ticks> {
        struct BusEmuContext {
            speed: EmulatorSpeed,
            bus_frequency: Ticks,
        }

        impl EmuContext for BusEmuContext {
            fn speed(&self) -> EmulatorSpeed {
                self.speed
            }

            fn bus_frequency(&self) -> Ticks {
                self.bus_frequency
            }
        }

        let ctx = &BusEmuContext {
            speed: self.speed,
            bus_frequency: self.bus_frequency(),
        };

        // The devices run at the native frequency, whatever the CPU is
        // overclocked to. The VIA clock is C16M / 20, once every 20 native
        // ticks.
        let mut native_ticks = 0;
        let mut cpu = ticks;
        while cpu > 0 {
            let step = self.native_clock.advance(cpu, None);
            if step.native == 0 {
                break;
            }
            cpu -= step.cpu_used;
            native_ticks += step.native;
            if step.via_tick {
                self.via.tick(1, ())?;
            }
        }

        self.video.tick(native_ticks, ctx)?;
        self.scsi.tick(native_ticks, ctx)?;

        // Legacy VBlank interrupt
        self.vblank_clock += native_ticks;
        while self.vblank_clock >= ctx.bus_frequency / 60 {
            self.vblank_clock -= ctx.bus_frequency / 60;
            self.via.set_line(ViaLine::CA1, LineState::Pulse);
            self.pmgr.tick_60hz();

            if self.speed == EmulatorSpeed::Video {
                // Sync to 60 fps video
                let frametime = self.vblank_time.elapsed().as_micros() as u64;
                const DESIRED_FRAMETIME: u64 = 1_000_000 / 60;

                self.vblank_time = Instant::now();

                if frametime < DESIRED_FRAMETIME {
                    thread::sleep(Duration::from_micros(DESIRED_FRAMETIME - frametime));
                }
            }
        }

        self.asc_clock += native_ticks * C16M_FREQUENCY;
        while self.asc_clock >= self.asc.sample_period() * ctx.bus_frequency {
            self.asc_clock -= self.asc.sample_period() * ctx.bus_frequency;

            self.asc.tick(self.speed == EmulatorSpeed::Accurate)?;
        }

        self.swim.intdrive = self
            .model
            .selects_second_internal_drive(self.via.pb().drivesel());
        self.swim.tick(native_ticks, ())?;
        self.scc.tick(native_ticks, ctx.bus_frequency);

        Ok(ticks)
    }
}

impl IrqSource for MacPortableBus {
    #[inline]
    fn get_irq(&mut self) -> Option<u8> {
        if self.progkey_pressed.get_clear() {
            return Some(4);
        }
        if self.scc.get_irq() | self.asc.get_irq() {
            return Some(2);
        }
        if self.via.irq() {
            return Some(1);
        }
        None
    }
}

impl InspectableBus<Address, Byte> for MacPortableBus {
    fn inspect_read(&mut self, addr: Address) -> Option<Byte> {
        if addr >= 0x00F0_0000 {
            return None;
        }
        self.read_byte(self.region(addr), addr)
    }

    fn inspect_write(&mut self, addr: Address, val: Byte) -> Option<()> {
        if addr >= 0x00F0_0000 {
            return None;
        }
        self.write_byte(self.region(addr), addr, val)
    }

    fn inspect_read_bulk(&mut self, addr: Address, out: &mut [Byte]) -> InspectRun {
        const BLOCK: Address = 1 << MAP_BLOCK_SHIFT;
        if let Some(idx) = self.inspect_ram_offset(addr) {
            let max = out
                .len()
                .min((BLOCK - (addr & (BLOCK - 1))) as usize)
                .min(self.ram.len() - idx);
            out[..max].copy_from_slice(&self.ram[idx..idx + max]);
            return InspectRun::Data(max);
        }
        inspect_read_bytes(self, addr, out, BLOCK)
    }

    fn inspect_generation(&self) -> u32 {
        u32::from(self.normandy.overlay)
    }
}

fn region(model: MacModel, overlay: bool, addr: Address) -> Region {
    // The 15MB RAM mod remaps RAM and the ROM
    let ram15 = model == MacModel::Portable15MB;
    match addr {
        // ROM in place of the RAM during the boot overlay
        0x0000_0000..=0x000F_FFFF if overlay => Region::RomOverRam,
        0x0000_0000..=0x008F_FFFF => Region::Ram,
        0x0090_0000..=0x00EF_FFFF if ram15 => Region::Ram,
        0x0090_0000..=0x009F_FFFF => Region::Rom,
        // ROM disks
        0x00A0_0000..=0x00DF_FFFF => Region::Ignored,
        0x00E0_0000..=0x00EF_FFFF => Region::SlimRom,
        0x00F0_0000..=0x00F0_FFFF if ram15 => Region::RomOverRam,
        0x00F0_0000..=0x00F0_FFFF => Region::Normandy,
        0x00F1_0000..=0x00F3_FFFF if ram15 => Region::Rom,
        0x00F1_0000..=0x00F3_FFFF => Region::Ignored,
        0x00F6_0000..=0x00F6_FFFF => Region::Swim,
        0x00F7_0000..=0x00F7_FFFF => Region::Via,
        0x00F8_0000..=0x00F8_FFFF => Region::ExtRom,
        0x00F9_0000..=0x00F9_FFFF => Region::Scsi,
        0x00FA_0000..=0x00FA_FFFF => Region::Video,
        0x00FB_0000..=0x00FB_FFFF => Region::Asc,
        0x00FC_0000..=0x00FC_FFFF | 0x00FE_0000..=0x00FE_FFFF => Region::Normandy,
        0x00FD_0000..=0x00FD_FFFF => Region::Scc,
        _ => Region::None,
    }
}

fn build_map(model: MacModel) -> AddressMap {
    std::array::from_fn(|overlay| {
        std::array::from_fn(|block| {
            region(model, overlay == 1, (block as Address) << MAP_BLOCK_SHIFT)
        })
    })
}

fn empty_map() -> AddressMap {
    [[Region::None; MAP_BLOCKS]; 2]
}

impl Debuggable for MacPortableBus {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::dbgprop_nest;
        use crate::debuggable::*;

        let result = vec![
            dbgprop_nest!("Apple Sound Chip", self.asc),
            dbgprop_nest!("SCSI controller (NCR 5380)", self.scsi),
            dbgprop_nest!("SWIM", self.swim),
            dbgprop_nest!("VIA (SY6522)", self.via),
            dbgprop_nest!("Power Manager", self.pmgr),
            dbgprop_nest!("Normandy", self.normandy),
        ];

        result
    }
}
