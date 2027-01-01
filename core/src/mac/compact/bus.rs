use std::ops::Range;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::video::Video;
use crate::bus::access::{Bus68000, BusAccess, BusResponse, bus_access_byte_lane, bus_access_word};
use crate::bus::native_clock::{C8M_PER_VIA, DeviceCycle, NativeClock};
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
use crate::mac::sound::audiopath::{AudioPath, Panning, sample16, volume_gain};
use crate::mac::swim::Swim;
use crate::mac::via::Via;
use crate::mac::via_common::{LineState, ViaLine};
use crate::mac::{AbsoluteMouse, MacModel, WARM_START_SIGNATURE};
use crate::renderer::{AUDIO_BUFFER_SAMPLES, AUDIO_CHANNELS, AudioProvider, null_audio_sink};
use crate::tickable::{Tickable, Ticks};
use crate::types::{Byte, LatchingEvent, MouseEvent};
use crate::util::take_from_accumulator;

use anyhow::Result;
use log::*;
use num_traits::ToBytes;
use serde::{Deserialize, Serialize};

/// Frequency of the bus of the real hardware, without overclocking: the
/// CPU clock, C8M (7.8336 MHz), which a bus cycle is counted in
const BUS_FREQUENCY: Ticks = 7_833_600;

/// Size of the blocks of the address map
const MAP_BLOCK_SHIFT: u32 = 17;
const MAP_BLOCKS: usize = 1 << (24 - MAP_BLOCK_SHIFT);

/// What answers in a block of the address map
#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    None,
    Ram,
    /// RAM while the boot overlay is on
    RamOverlay,
    Rom,
    /// Reads the open bus
    OpenBus,
    Scsi,
    Scc,
    Iwm,
    Via,
    PhaseRead,
    /// Test software region / extension ROM
    ExtRom,
}

/// Address map: the region of each block, with the boot overlay off and on
type AddressMap = [[Region; MAP_BLOCKS]; 2];

#[derive(Serialize, Deserialize)]
pub struct CompactMacBus {
    /// The currently emulated Macintosh model
    model: MacModel,

    rom: Vec<u8>,
    extension_rom: Vec<u8>,
    pub(crate) ram: Vec<u8>,

    pub(crate) via: Via,
    pub(crate) scc: Scc,
    pub(crate) video: Video,

    #[serde(skip)]
    pub(crate) audio: AudioPath,

    mouse_ready: bool,
    pub(crate) swim: Swim,
    /// None on the Macs without SCSI
    pub(crate) scsi: Option<ScsiController>,

    ram_mask: usize,
    rom_mask: usize,

    /// Main video framebuffer address range
    fb_main: Range<Address>,

    /// Alternate video framebuffer address range
    fb_alt: Range<Address>,

    /// Main sound and disk drive PWM address range
    /// Sound is in the upper bytes per 16-bit pair, disk PWM in the lower
    soundbuf_main: Range<usize>,

    /// Alternate sound and disk drive PWM address range
    /// Sound is in the upper bytes per 16-bit pair, disk PWM in the lower
    soundbuf_alt: Range<usize>,

    overlay: bool,

    #[serde(skip, default = "empty_map")]
    map: AddressMap,

    /// Emulation speed setting
    pub(crate) speed: EmulatorSpeed,

    /// Counts clock ticks at native frequency, regardless of overclocking
    native_clock: NativeClock<false>,

    /// Last pushed audio sample
    last_audiosample: u8,

    /// Sound volume, from VIA port A bits 0-2
    sound_volume: u8,

    /// Last vblank time (for syncing to video)
    /// Not serializing this because it is only used for determining how long to
    /// sleep for in Video speed mode.
    #[serde(skip, default = "Instant::now")]
    vblank_time: Instant,

    /// Programmer's key pressed
    progkey_pressed: LatchingEvent,

    /// Mouse mode
    mouse_mode: MouseMode,

    /// Early/Plus mouse motion accumulator for X coordinate
    plusmouse_rel_x: i32,

    /// Early/Plus mouse motion accumulator for Y coordinate
    plusmouse_rel_y: i32,

    /// Tracks the last values of the (16-bit) data bus to produce accurate
    /// echoes for open bus reads.
    openbus: [Byte; 2],

    /// Native tick at which the last SCC access ended
    scc_end: Ticks,
}

impl CompactMacBus {
    /// The devices on the logic board, by the id of their slot on the `Built-in` bus
    pub const BUILT_IN: &[(&str, DeviceModel)] = &[(built_in::VIDEO, DeviceModel::CompactVideo)];

    /// Main sound buffer offset (from end of RAM)
    const SOUND_MAIN_OFFSET: usize = 0x0300;
    /// Alternate sound buffer offset (from end of RAM)
    const SOUND_ALT_OFFSET: usize = 0x5F00;
    /// Size of the sound buffer, in bytes
    const SOUNDBUF_SIZE: usize = 370 * 2;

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

        let fb_alt_start = ram_size as Address - crate::mac::compact::video::FRAMEBUFFER_ALT_OFFSET;
        let fb_main_start =
            ram_size as Address - crate::mac::compact::video::FRAMEBUFFER_MAIN_OFFSET;
        let sound_alt_start = ram_size - Self::SOUND_ALT_OFFSET;
        let sound_main_start = ram_size - Self::SOUND_MAIN_OFFSET;

        if extension_rom.is_some() {
            log::info!("Extension ROM present");
        }

        let mut bus = Self {
            model,

            rom: Vec::from(rom),
            extension_rom: extension_rom.map(Vec::from).unwrap_or_default(),
            ram: vec![0; ram_size],
            via: Via::new(model),
            video: Video::default(),
            audio: {
                let mut audio = AudioPath::default();
                audio.set_gain(volume_gain(0));
                audio
            },
            scc: Scc::new(RTXC_FREQUENCY),
            swim: Swim::new(model.fdd_hd(), BUS_FREQUENCY * swim_ticks_per_tick(model)),
            scsi: model.has_scsi().then(ScsiController::new),
            mouse_ready: false,

            ram_mask: (ram_size - 1),
            rom_mask: rom.len() - 1,

            fb_main: fb_main_start
                ..(fb_main_start + crate::mac::compact::video::FRAMEBUFFER_SIZE as Address),
            fb_alt: fb_alt_start
                ..(fb_alt_start + crate::mac::compact::video::FRAMEBUFFER_SIZE as Address),

            soundbuf_main: sound_main_start..(sound_main_start + Self::SOUNDBUF_SIZE),
            soundbuf_alt: sound_alt_start..(sound_alt_start + Self::SOUNDBUF_SIZE),

            overlay: true,
            map: build_map(model),
            speed: EmulatorSpeed::Accurate,
            native_clock: NativeClock::new(BUS_FREQUENCY),
            last_audiosample: 0,
            sound_volume: 0,
            vblank_time: Instant::now(),
            progkey_pressed: LatchingEvent::default(),
            mouse_mode,
            plusmouse_rel_x: 0,
            plusmouse_rel_y: 0,
            openbus: Default::default(),
            scc_end: 0,
        };

        bus.disable_memtest();

        // Initialize ADB devices
        if model.has_adb() {
            bus.via.adb.add_device(AdbMouse::new());
            bus.via.adb.add_device(AdbKeyboard::new());
        }

        Ok(bus)
    }

    /// Reinstalls things that can't be serialized and does some updates upon deserialization
    pub fn after_deserialize(&mut self) {
        self.map = build_map(self.model);
        // Make sure we have at least the last frame available
        self.video.render().unwrap();
    }

    pub fn model(&self) -> MacModel {
        self.model
    }

    pub fn get_effective_speed(&self) -> f64 {
        self.via.rtc.effective_speed()
    }

    pub fn set_audio_provider(&mut self, provider: &mut dyn AudioProvider) -> Result<()> {
        // Audio sample frequency is tied to monitor's horizontal sync
        // 370 horizontal lines * 60.147 frames/sec = 22.254 KHz
        // Round down to a safe commonly used value (22050), 0.9% off
        let sink = provider
            .create_stream(22050, AUDIO_CHANNELS as u8, AUDIO_BUFFER_SAMPLES as u16)
            .unwrap_or_else(|_| null_audio_sink());
        self.audio.set_sink(sink);

        Ok(())
    }

    /// Pushes a sample of the sound buffer, the same on both sides
    fn push_audio(&mut self, sample: u8) -> Result<()> {
        self.audio.push([sample16(sample), 0], Panning::MONO, 0.0)
    }

    fn soundbuf(&mut self) -> &mut [u8] {
        if self.model >= MacModel::SE || self.via.pa().sndpg2() {
            &mut self.ram[self.soundbuf_main.clone()]
        } else {
            &mut self.ram[self.soundbuf_alt.clone()]
        }
    }

    /// Makes the ROM skip its memory test
    fn disable_memtest(&mut self) {
        let (addr, value) = match self.model {
            MacModel::Early128K | MacModel::Early512K => return,
            MacModel::Early512Ke | MacModel::Plus => (0x0002AE, 0x0040_0000),
            _ => WARM_START_SIGNATURE,
        };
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

    /// Ends the boot overlay on an access to the normal location of the ROM
    /// (Mac SE and later)
    fn end_overlay(&mut self, addr: Address, write: bool) {
        let end = if write { 0x0057_FFFF } else { 0x004F_FFFF };
        if self.overlay && self.model >= MacModel::SE && (0x0040_0000..=end).contains(&addr) {
            self.overlay = false;
        }
    }

    // The 68000 transfers a byte or an even-addressed word, so both bytes of
    // a word are in the same RAM page and framebuffer

    fn ram_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let idx = addr as usize & self.ram_mask;
        Some(if len == 2 {
            u32::from(u16::from_be_bytes([self.ram[idx], self.ram[idx + 1]]))
        } else {
            u32::from(self.ram[idx])
        })
    }

    fn ram_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let idx = addr as usize & self.ram_mask;
        let bytes = &(val as u16).to_be_bytes()[2 - len as usize..];

        // Duplicate framebuffers to video component
        // (writes also go through RAM)
        for (fb, range) in [&self.fb_main, &self.fb_alt].into_iter().enumerate() {
            if range.contains(&(idx as Address)) {
                let offset = idx - range.start as usize;
                self.video.framebuffers[fb][offset..offset + bytes.len()].copy_from_slice(bytes);
            }
        }

        self.ram[idx..idx + bytes.len()].copy_from_slice(bytes);
        Some(())
    }

    fn ram_write_overlay(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        for a in addr..addr + len {
            let idx = ((a as usize) - 0x60_0000) & self.ram_mask;
            self.ram[idx] = (val >> (8 * (addr + len - 1 - a))) as Byte;
        }
        Some(())
    }

    fn rom_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        Some((addr..addr + len).fold(0, |v, a| {
            let open = self.openbus[(a & 1) as usize];
            (v << 8) | u32::from(*self.rom.get(a as usize & self.rom_mask).unwrap_or(&open))
        }))
    }

    fn ext_rom_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        Some((addr..addr + len).fold(0, |v, a| {
            let open = self.openbus[(a & 1) as usize];
            let rom = self.extension_rom.get((a - 0xF8_0000) as usize);
            (v << 8) | u32::from(*rom.unwrap_or(&open))
        }))
    }

    fn openbus_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        Some((addr..addr + len).fold(0, |v, a| {
            (v << 8) | u32::from(self.openbus[(a & 1) as usize])
        }))
    }

    fn zero_read(&mut self, _addr: Address, _len: u32) -> Option<u32> {
        Some(0)
    }

    fn no_write(&mut self, _addr: Address, _len: u32, _val: u32) -> Option<()> {
        None
    }

    /// A9 is the controller's DACK: a pseudo-DMA data register read
    fn scsi_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        let scsi = self.scsi.as_mut()?;
        if addr & 0x200 != 0 {
            return Some(scsi.read_dma().into());
        }
        scsi.read(addr).map(u32::from)
    }

    /// A9 is the controller's DACK: a pseudo-DMA data register write
    fn scsi_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        let scsi = self.scsi.as_mut()?;
        if addr & 0x200 != 0 {
            scsi.write_dma(val as Byte);
            return Some(());
        }
        scsi.write(addr, val as Byte)
    }

    fn scc_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        self.scc.read(addr >> 1).map(u32::from)
    }

    fn scc_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        self.scc.write(addr >> 1, val as Byte)
    }

    /// The SCSI controller is on the upper byte lane. Its /IOR is /UDS and
    /// its /IOW is /LDS, whatever the direction of the access.
    fn scsi_cycle(&mut self, acc: BusAccess<Bus68000>, waits: Ticks) -> BusResponse {
        let ior = acc.addr & 1 == 0;
        let iow = acc.addr & 1 != 0 || acc.size == 2;
        bus_access_byte_lane::<2, 0, _, _>(
            acc,
            waits,
            self,
            |bus, addr, _| {
                let val = if ior { bus.scsi_read(addr, 1)? } else { 0xFF };
                // Latches its lane, which it drives itself on a word read
                if iow {
                    bus.scsi_write(addr, 1, val)?;
                }
                Some(val)
            },
            |bus, addr, _, val| {
                if ior {
                    bus.scsi_read(addr, 1)?;
                }
                if iow {
                    bus.scsi_write(addr, 1, val)?;
                }
                Some(())
            },
        )
    }

    /// The SCC is on the upper byte lane. Its /RD comes from the address
    /// decode (the read range, A21=0, whatever the direction) and its /WR is
    /// /LDS, asserted by accesses to the odd byte.
    fn scc_cycle(&mut self, acc: BusAccess<Bus68000>, waits: Ticks) -> BusResponse {
        let rd = acc.addr & 0x0020_0000 == 0;
        let wr = acc.addr & 1 != 0 || acc.size == 2;
        match (rd, wr) {
            (true, false) => bus_access_byte_lane::<2, 0, _, _>(
                acc,
                waits,
                self,
                Self::scc_read,
                |bus, addr, len, _| bus.scc_read(addr, len).map(|_| ()),
            ),
            // Latches its floating lane on a read
            (false, true) => bus_access_byte_lane::<2, 0, _, _>(
                acc,
                waits,
                self,
                |bus, addr, len| {
                    bus.scc_write(addr, len, 0xFF)?;
                    Some(0xFF)
                },
                Self::scc_write,
            ),
            // Both strobes at once reset the SCC. A word access also adjusts
            // the phase of the video timing, which is not emulated.
            (true, true) => bus_access_byte_lane::<2, 0, _, _>(
                acc,
                waits,
                self,
                |bus, _, _| {
                    bus.scc = Scc::new(RTXC_FREQUENCY);
                    Some(0xFF)
                },
                |bus, _, _, _| {
                    bus.scc = Scc::new(RTXC_FREQUENCY);
                    Some(())
                },
            ),
            (false, false) => bus_access_byte_lane::<2, 0, _, _>(
                acc,
                waits,
                self,
                |_, _, _| Some(0xFF),
                |_, _, _, _| Some(()),
            ),
        }
    }

    fn iwm_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        let (select, data) = if self.native_clock.is_overclocking() {
            (0, 0)
        } else {
            iwm_cycle_points(self.model)
        };
        // An undriven data bus keeps the last value on its lane
        let undriven = self.openbus[1];
        let value = self
            .swim
            .read_in_cycle(addr, select, data)
            .unwrap_or(undriven);
        Some(value.into())
    }

    fn iwm_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        if self.native_clock.is_overclocking() {
            return self.swim.write(addr, val as Byte);
        }
        let (select, data) = iwm_cycle_points(self.model);
        self.swim.write_in_cycle(addr, val as Byte, select, data);
        Some(())
    }

    fn via_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        self.via.read(addr).map(u32::from)
    }

    fn via_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        self.via.write(addr, val as Byte)?;
        self.sync_via_pa();
        Some(())
    }

    /// Syncs the devices driven by the VIA port A pins
    fn sync_via_pa(&mut self) {
        if self.model <= MacModel::Plus {
            self.overlay = self.via.pa().overlay();
        }
        self.swim.sel = self.via.pa().sel();
        self.video.framebuffer_select = self.via.pa().page2();
    }

    /// Updates the mouse position (relative coordinates) and button state
    pub fn mouse_update_rel(&mut self, relx: i16, rely: i16, button: Option<bool>) {
        if self.mouse_mode == MouseMode::Disabled {
            return;
        }

        if let Some(b) = button {
            if !self.model.has_adb() {
                // Mouse button through VIA I/O
                self.via.b_in.set_sw(!b);
            } else {
                self.via.adb.event(&AdbEvent::Mouse(MouseEvent {
                    button,
                    rel_movement: None,
                }));
            }
        }

        if relx == 0 && rely == 0 {
            return;
        }

        match self.mouse_mode {
            MouseMode::Absolute => {
                // Handled through mouse_update_abs()
            }
            MouseMode::RelativeHw if !self.model.has_adb() => {
                self.plusmouse_rel_x = self.plusmouse_rel_x.saturating_add(relx.into());
                self.plusmouse_rel_y = self.plusmouse_rel_y.saturating_add(rely.into());
            }
            MouseMode::RelativeHw => {
                // ADB
                self.via.adb.event(&AdbEvent::Mouse(MouseEvent {
                    button: None,
                    rel_movement: Some((relx.into(), rely.into())),
                }));
            }
            MouseMode::Disabled => unreachable!(),
        }
    }

    /// Sets the mouse emulation mode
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

    /// Updates the mouse position in absolute mode, given the current value
    /// of RawMouse. Returns what the low memory globals of the OS should hold
    /// for it, if they should change.
    pub fn mouse_update_abs(
        &mut self,
        x: u16,
        y: u16,
        rawmouse: (u16, u16),
    ) -> Option<AbsoluteMouse> {
        if self.mouse_mode != MouseMode::Absolute {
            return None;
        }

        if !self.mouse_ready && rawmouse != (15, 15) {
            // Wait until the boot process has initialized the mouse position so we don't
            // interfere with the memory test.
            return None;
        }
        self.mouse_ready = true;

        // Report updated mouse coordinates to OS
        Some(AbsoluteMouse {
            mtemp: (x, y),
            rawmouse: if self.model >= MacModel::SE {
                // SE+ needs to see even a small difference between the current (RawMouse)
                // and new (MTemp) position, otherwise the change is ignored.
                (x.wrapping_add_signed(-1), y.wrapping_add_signed(1))
            } else {
                (x, y)
            },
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
        self.native_clock
            .set_cpu_frequency(bus_frequency.unwrap_or_else(|| self.bus_frequency()));
    }

    /// Wait states of a RAM access on the Macintosh SE and Classic. Their
    /// memory controller, the BBU, runs RAM cycles on a fixed grid, two in
    /// every 8 clocks, and the video and the sound take some of them. An
    /// access gets the first RAM cycle from its start that they don't take,
    /// and ends with it: the BBU asserts /DTACK in its S4 (Designing Cards and
    /// Drivers for the Macintosh II and Macintosh SE, 1987, chapter 13,
    /// "Accessing the Macintosh SE electronics").
    ///
    /// The Macintosh 128K, 512K and Plus have the same RAM access points, and
    /// the video takes every other one during the visible part of a line
    /// (Guide to the Macintosh Family Hardware, 1990, chapter 5, "RAM access
    /// rate in the Macintosh Plus computer"). Their CPU accesses also wait
    /// for an access point in the blanking, as measured on a real Plus.
    ///
    /// When overclocking, the RAM cycles are not modelled.
    fn ram_waits(&self, acc: &BusAccess<Bus68000>) -> Ticks {
        if self.native_clock.is_overclocking() {
            return 0;
        }
        let now = self.native_clock.native_ticks();
        self.native_clock.native_waits(acc, |start| {
            now + if self.model >= MacModel::SE {
                self.video.se_ram_cycle_end(start - now)
            } else {
                self.video.plus_ram_cycle_end(start - now)
            }
        })
    }

    /// Wait states of an SCC access on the Macintosh SE and Classic, and the
    /// time at which it ends. The BBU holds /DTACK off for the SCC, to
    /// separate two successive accesses (Designing Cards and Drivers for the
    /// Macintosh II and Macintosh SE, 1987, table 13-2). An access ends 4 CPU
    /// clocks later than one to the other devices, and starts at least 16
    /// clocks after the previous one ended. These delays were obtained by
    /// measurements on a real SE.
    fn scc_waits(&self, acc: &BusAccess<Bus68000>) -> (Ticks, Ticks) {
        let mut end = 0;
        let waits = self.native_clock.native_waits(acc, |start| {
            end = start.max(self.scc_end + 16) + 8;
            end
        });
        (waits, end)
    }

    /// Wait states of an SCC access on the Macintosh 128K, 512K and Plus. The
    /// timing PAL asserts /DTACK for it at one point of its 8-clock cycle:
    /// the end of the RAM cycle that is the CPU's during the visible part of
    /// a line. The access waits for it, with at least one wait state.
    ///
    /// No public manual gives this. The Guide to the Macintosh Family
    /// Hardware, 1990, says only that a word access to the SCC shifts the
    /// phase of the processor clock on these models. A timing program
    /// measures it on a real Plus, and the equations of the timing PAL, the
    /// same on the 128K, 512K and Plus, give the same.
    fn plus_scc_waits(&self, acc: &BusAccess<Bus68000>) -> Ticks {
        let now = self.native_clock.native_ticks();
        self.native_clock.native_waits(acc, |start| {
            now + self.video.plus_scc_cycle_end(start - now)
        })
    }

    /// A VPA cycle is synchronous with the E clock. Once the CPU has seen
    /// /VPA, it waits for E to be low, and the device transfers while E is
    /// high: the cycle ends with E, when the VIA ticks. In time from that
    /// VIA tick, the cycle takes a full E period, of 10 native ticks
    /// (MC68000 User's Manual, Appendix B).
    fn vpa_cycle(&mut self, acc: BusAccess<Bus68000>, region: Region) -> BusResponse {
        let w = match self.native_clock.via_sync(&acc, C8M_PER_VIA) {
            DeviceCycle::Stall(n) => return BusResponse::Stall(n),
            DeviceCycle::Access(w) => w,
        };
        match region {
            // On the upper byte lane, at even addresses
            Region::Via => {
                bus_access_byte_lane::<2, 0, _, _>(acc, w, self, Self::via_read, Self::via_write)
            }
            Region::PhaseRead => bus_access_word(acc, w, self, Self::zero_read, Self::no_write),
            Region::ExtRom => bus_access_word(acc, w, self, Self::ext_rom_read, Self::no_write),
            _ => BusResponse::BusError,
        }
    }

    /// An access to the other devices takes native time: it starts on a
    /// native tick. The devices are ticked up to its start first, so that
    /// they see it when it happens.
    fn io_access(&mut self, acc: BusAccess<Bus68000>, region: Region) -> BusResponse {
        if acc.pending > 0 {
            return BusResponse::Stall(0);
        }
        let w = match self.native_clock.device_sync(&acc) {
            DeviceCycle::Stall(n) => return BusResponse::Stall(n),
            DeviceCycle::Access(w) => w,
        };
        match region {
            Region::Scsi => self.scsi_cycle(acc, w),
            Region::Scc if self.model >= MacModel::SE => {
                let (w, end) = self.scc_waits(&acc);
                let response = self.scc_cycle(acc, w);
                if !matches!(response, BusResponse::BusError) {
                    self.scc_end = end;
                }
                response
            }
            Region::Scc => {
                let w = self.plus_scc_waits(&acc);
                self.scc_cycle(acc, w)
            }
            // On the lower byte lane, at odd addresses
            Region::Iwm => {
                let hold = self.swim.hold(&self.native_clock);
                if hold > 0 {
                    return BusResponse::Stall(self.native_clock.scale_dev_waits(0, hold));
                }
                self.swim.record_access(&self.native_clock);
                bus_access_byte_lane::<2, 1, _, _>(acc, w, self, Self::iwm_read, Self::iwm_write)
            }
            _ => unreachable!(),
        }
    }

    /// Programmer's key pressed
    pub fn progkey(&mut self) {
        self.progkey_pressed.set();
    }

    /// The SCSI bus, if the machine has one
    pub(crate) fn scsi_mut(&mut self) -> Option<&mut ScsiBus> {
        self.scsi.as_mut().map(|scsi| scsi.bus_mut())
    }

    /// Finishes the SCSI command in flight, if any
    pub(crate) fn scsi_settle(&mut self) {
        if let Some(scsi) = self.scsi.as_mut() {
            scsi.settle();
        }
    }

    /// The bus with this id, for the emulator's device code
    pub(crate) fn bus_ops(&mut self, bus: &str) -> Option<&mut dyn BusOps> {
        match bus {
            bus_id::SCSI => Some(self.scsi.as_mut()?.bus_mut()),
            bus_id::SWIM => Some(&mut self.swim),
            bus_id::HD20 => Some(self.swim.chain()),
            bus_id::BUILT_IN => Some(self),
            _ => None,
        }
    }

    fn plusmouse_tick(&mut self) {
        if self.mouse_mode != MouseMode::RelativeHw
            || (self.plusmouse_rel_x == 0 && self.plusmouse_rel_y == 0)
        {
            return;
        }

        let motion_x = take_from_accumulator(&mut self.plusmouse_rel_x, 1);
        let motion_y = take_from_accumulator(&mut self.plusmouse_rel_y, 1);

        if motion_x != 0 {
            let dcd_a = self.scc.get_dcd(SccCh::A);
            if motion_x > 0 {
                // Moving right
                self.via.b_in.set_mouse_x2(dcd_a);
            } else if motion_x < 0 {
                // Moving left
                self.via.b_in.set_mouse_x2(!dcd_a);
            }
            self.scc.set_dcd(SccCh::A, !dcd_a);
        }

        if motion_y != 0 {
            let dcd_b = self.scc.get_dcd(SccCh::B);
            if motion_y > 0 {
                // Moving up
                self.via.b_in.set_mouse_y2(!dcd_b);
            } else if motion_y < 0 {
                // Moving down
                self.via.b_in.set_mouse_y2(dcd_b);
            }
            self.scc.set_dcd(SccCh::B, !dcd_b);
        }
    }

    /// Dispatches a key event to the keyboard
    pub fn keyboard_event(&mut self, ke: KeyEvent) {
        if !self.model.has_adb() {
            self.via.keyboard.event(ke);
        } else {
            self.via.adb.event(&AdbEvent::Key(ke));
        }
    }

    /// Releases all pressed inputs
    pub fn input_release_all(&mut self) {
        if !self.model.has_adb() {
            self.via.keyboard.release_all();
            self.mouse_update_rel(0, 0, Some(false));
        } else {
            self.via.adb.event(&AdbEvent::ReleaseAll);
        }
    }

    pub fn rtc_mut(&mut self) -> &mut Rtc {
        &mut self.via.rtc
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
impl BusOps for CompactMacBus {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        match slot {
            built_in::VIDEO => Some(&mut self.video),
            _ => None,
        }
    }
}

impl Bus<Address, Byte> for CompactMacBus {
    type Cpu = Bus68000;

    fn get_mask(&self) -> Address {
        0x00FFFFFF
    }

    #[inline(always)]
    fn access(&mut self, acc: BusAccess<Bus68000>) -> Result<BusResponse> {
        self.end_overlay(acc.addr, acc.write);
        let region = self.map[usize::from(self.overlay)][(acc.addr >> MAP_BLOCK_SHIFT) as usize];
        // /VPA is asserted for $E00000-$FFFFFF
        let resp = if acc.addr >= 0x00E0_0000 {
            self.vpa_cycle(acc, region)
        } else {
            match region {
                Region::Ram => {
                    let w = self.ram_waits(&acc);
                    bus_access_word(acc, w, self, Self::ram_read, Self::ram_write)
                }
                Region::RamOverlay => {
                    let w = self.ram_waits(&acc);
                    bus_access_word(acc, w, self, Self::ram_read, Self::ram_write_overlay)
                }
                Region::Rom => bus_access_word(acc, 0, self, Self::rom_read, Self::no_write),
                Region::OpenBus => {
                    bus_access_word(acc, 0, self, Self::openbus_read, Self::no_write)
                }
                Region::Scsi | Region::Scc | Region::Iwm => self.io_access(acc, region),
                _ => BusResponse::BusError,
            }
        };
        let (data, waits) = match resp {
            BusResponse::Ack { data, waits, .. } => (data, waits),
            BusResponse::Stall(_) => return Ok(resp),
            BusResponse::BusError if acc.write => {
                warn!(
                    "Write to unimplemented address: {:08X} {:02X}",
                    acc.addr, acc.data
                );
                (0, 0)
            }
            BusResponse::BusError => {
                warn!("Read from unimplemented address: {:08X}", acc.addr);
                (self.openbus_read(acc.addr, acc.size).unwrap_or_default(), 0)
            }
        };

        // The data bus keeps the last value on each lane
        let val = if acc.write { acc.data } else { data };
        if acc.size == 2 {
            self.openbus = [(val >> 8) as Byte, val as Byte];
        } else {
            self.openbus[(acc.addr & 1) as usize] = val as Byte;
        }

        Ok(BusResponse::ack(2, data, waits))
    }

    fn reset(&mut self, hard: bool) -> Result<bool> {
        if hard {
            // Clear RAM
            self.ram.fill(0);

            self.disable_memtest();
        }

        // Keep the RTC and ADB for PRAM and event channels
        let Via { adb, rtc, .. } = std::mem::replace(&mut self.via, Via::new(self.model));
        self.via.adb = adb;
        self.via.rtc = rtc;
        self.swim.reset();
        self.overlay = true;
        self.sync_via_pa();
        self.scc = Scc::new(RTXC_FREQUENCY);

        // All compact Macs have RESET and HALT tied together
        Ok(true)
    }

    fn localtalk_poll_needed(&self) -> bool {
        self.scc.localtalk_poll_needed(SccCh::B)
    }
}

impl Tickable for CompactMacBus {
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
        // overclocked to. Run up to the next E clock tick or blanking edge at
        // a time, where anything below can change.
        let mut cpu = ticks;
        while cpu > 0 {
            let step = self
                .native_clock
                .advance(cpu, Some(self.video.cycles_to_edge()));
            if step.native == 0 {
                break;
            }
            cpu -= step.cpu_used;
            let ticks = step.native;

            if step.via_tick {
                // The E Clock is 1/10th of the native CPU clock
                self.via.tick(1, ())?;
            }

            // Pixel clock (15.6672 MHz) is roughly 2x CPU speed
            self.video.tick(2 * ticks, ())?;

            // Sync VIA registers
            if self.model <= MacModel::Plus {
                self.via.b_in.set_h4(self.video.in_hblank());
            } else {
                self.swim.intdrive = self
                    .model
                    .selects_second_internal_drive(self.via.pa().drivesel());
            }

            // VBlank interrupt
            if self.video.get_clr_vblank() {
                self.via.set_line(ViaLine::CA1, LineState::Pulse);

                match self.speed {
                    EmulatorSpeed::Video => {
                        // Sync to 60 fps video
                        let frametime = self.vblank_time.elapsed().as_micros() as u64;
                        const DESIRED_FRAMETIME: u64 = 1_000_000 / 60;
                        self.vblank_time = Instant::now();
                        if frametime < DESIRED_FRAMETIME {
                            thread::sleep(Duration::from_micros(DESIRED_FRAMETIME - frametime));
                        }
                    }
                    EmulatorSpeed::FastForward(max_speed) => {
                        // Cap to the requested speedup multiplier
                        let frametime = self.vblank_time.elapsed().as_micros() as u64;
                        let desired_frametime = (1_000_000.0 / (60.0 * max_speed)) as u64;
                        self.vblank_time = Instant::now();
                        if frametime < desired_frametime {
                            thread::sleep(Duration::from_micros(desired_frametime - frametime));
                        }
                    }
                    _ => {}
                }
            }

            // HBlank
            if self.video.get_clr_hblank() {
                // Update floppy drive PWM and send next audio sample
                let scanline = self.video.get_scanline();
                // VIA port A bits 0-2 set the volume of the Sony sound chip, or
                // of the resistor network of the Plus (Guide to the Macintosh
                // Family Hardware, chapter 13)
                let sound_volume = self.via.pa().sound();
                if sound_volume != self.sound_volume {
                    self.sound_volume = sound_volume;
                    self.audio.set_gain(volume_gain(sound_volume));
                }
                let soundon = !self.via.pb().sndenb();
                let soundbuf = self.soundbuf();
                let pwm = soundbuf[scanline * 2 + 1];
                let audiosample = if soundon { soundbuf[scanline * 2] } else { 0 };

                self.swim.push_pwm(pwm)?;

                // Sample the mouse here for Early/Plus
                //
                // Oscilloscope traces of the SCC show a mouse interrupt can be triggered
                // at a smallest interval of 284us with vigorous mousing going on.
                // This translates into ~6.3 scanlines. To be on the safe side, round up to
                // 8. If the interval is too short, the ROM will not keep up and will
                // not be able to service Y axis movements anymore.
                //
                // From a DCD edge to asserting the interrupt line takes the SCC ~1.5us.
                if scanline.is_multiple_of(8) {
                    self.plusmouse_tick();
                }

                // Emulator will block here to sync to audio frequency
                match self.speed {
                    EmulatorSpeed::Accurate => self.push_audio(audiosample)?,
                    EmulatorSpeed::Dynamic => {
                        if !self.audio.is_silent() || audiosample != self.last_audiosample {
                            self.push_audio(audiosample)?;
                        }
                    }
                    EmulatorSpeed::Uncapped => (),
                    EmulatorSpeed::Video => (),
                    EmulatorSpeed::FastForward(_) => (),
                }
                self.last_audiosample = audiosample;
            }

            if let Some(scsi) = self.scsi.as_mut() {
                scsi.tick(ticks, ctx)?;
            }
            self.swim
                .tick(ticks * swim_ticks_per_tick(self.model), ())?;
            self.scc.tick(ticks, ctx.bus_frequency);
        }

        Ok(ticks)
    }
}

impl IrqSource for CompactMacBus {
    #[inline]
    fn get_irq(&mut self) -> Option<u8> {
        // Programmer's key
        if self.progkey_pressed.get_clear() {
            return Some(4);
        }
        // SCC
        if self.scc.get_irq() {
            return Some(2);
        }
        // VIA IRQs
        if self.via.irq() {
            return Some(1);
        }
        // SCSI IRQs
        if let Some(scsi) = &self.scsi
            && self.model >= MacModel::SE
            && scsi.get_irq()
            && !self.via.pb().scsi_int()
        {
            return Some(1);
        }

        None
    }
}

impl InspectableBus<Address, Byte> for CompactMacBus {
    fn inspect_read(&mut self, addr: Address) -> Option<Byte> {
        // Everything up to 0x800000 is safe (RAM/ROM only)
        if addr >= 0x80_0000 {
            return None;
        }
        let val = match self.map[usize::from(self.overlay)][(addr >> MAP_BLOCK_SHIFT) as usize] {
            Region::Ram | Region::RamOverlay => self.ram_read(addr, 1),
            Region::Rom => self.rom_read(addr, 1),
            Region::OpenBus => self.openbus_read(addr, 1),
            _ => None,
        };
        val.map(|v| v as Byte)
    }

    fn inspect_write(&mut self, addr: Address, val: Byte) -> Option<()> {
        // Everything up to 0x800000 is safe (RAM/ROM only)
        if addr >= 0x80_0000 {
            return None;
        }
        let val = val.into();
        match self.map[usize::from(self.overlay)][(addr >> MAP_BLOCK_SHIFT) as usize] {
            Region::Ram => self.ram_write(addr, 1, val),
            Region::RamOverlay => self.ram_write_overlay(addr, 1, val),
            _ => None,
        }
    }

    fn inspect_read_bulk(&mut self, addr: Address, out: &mut [Byte]) -> InspectRun {
        const BLOCK: Address = 1 << MAP_BLOCK_SHIFT;
        if addr < 0x80_0000
            && self.map[usize::from(self.overlay)][(addr >> MAP_BLOCK_SHIFT) as usize]
                == Region::Ram
        {
            let idx = addr as usize & self.ram_mask;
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
        u32::from(self.overlay)
    }
}

/// Region at `addr`
fn region(model: MacModel, overlay: bool, addr: Address) -> Region {
    if model >= MacModel::SE {
        region_se(model, overlay, addr)
    } else {
        region_plus(model, overlay, addr)
    }
}

/// When the IWM or SWIM sees an access, in its ticks into the bus cycle. Its
/// select line falls with /AS, which the 68000 asserts in S2, one clock into
/// the cycle. The CPU takes the read data and negates /AS on the falling edge
/// of the clock entering S7, 3.5 clocks into it: the data is that of the last
/// tick of the controller before then (MC68000 User's Manual, section 5.1.1,
/// "Read Cycle"). The controller latches the address on the falling edge of
/// its /DEV and the write data on the rising edge (IWM specification, rev 19,
/// "Signal and Bus operation Description"). /DEV is the select line of the
/// IWM on the Plus (BMU1 PAL, schematic 050-0159-A) and on the SE (BBU,
/// BOMARC SE schematic), decoded from the address and /AS.
fn iwm_cycle_points(model: MacModel) -> (Ticks, Ticks) {
    let per_clock = swim_ticks_per_tick(model);
    (per_clock, 7 * per_clock / 2)
}

/// IWM or SWIM ticks per C8M tick: its FCLK is C8M on the Plus (schematic
/// 050-0159-A) and C16M from the SE on (BOMARC SE schematic)
fn swim_ticks_per_tick(model: MacModel) -> Ticks {
    if model <= MacModel::Plus { 1 } else { 2 }
}

/// 128K, 512K, 512Ke and Plus: the devices are selected from A23-A19 only
/// (BMU1 PAL) and appear all over their block
fn region_plus(model: MacModel, overlay: bool, addr: Address) -> Region {
    match addr {
        0x0000_0000..=0x003F_FFFF if !overlay => Region::Ram,
        // ROM in place of the RAM during the boot overlay
        0x0000_0000..=0x000F_FFFF | 0x0020_0000..=0x002F_FFFF => Region::Rom,
        0x0040_0000..=0x0043_FFFF => Region::Rom,
        // Plus with SCSI has no repeated ROM images above 0x440000 as
        // indication of SCSI controller present.
        //
        // 512Ke (using Plus ROM) does have repeated ROM images
        0x0044_0000..=0x004F_FFFF if model == MacModel::Plus && !overlay => Region::OpenBus,
        0x0044_0000..=0x004F_FFFF => Region::Rom,
        0x0058_0000..=0x005F_FFFF if model.has_scsi() => Region::Scsi,
        0x0060_0000..=0x006F_FFFF if !overlay => Region::Ram,
        0x0060_0000..=0x007F_FFFF if overlay => Region::RamOverlay,
        // Read at $800000-$9FFFFF, write at $A00000-$BFFFFF
        0x0080_0000..=0x00BF_FFFF => Region::Scc,
        0x00C0_0000..=0x00DF_FFFF => Region::Iwm,
        0x00E8_0000..=0x00EF_FFFF => Region::Via,
        // The VIA (A20=0) and the phase read (A19=0) are both selected at
        // $E00000-$E7FFFF, which Apple says not to use: give it to the
        // phase read
        0x00E0_0000..=0x00E7_FFFF | 0x00F0_0000..=0x00F7_FFFF => Region::PhaseRead,
        0x00F8_0000..=0x00F9_FFFF => Region::ExtRom,
        _ => Region::None,
    }
}

/// SE and Classic, as Apple documented them (Tech Info Library 8295). The
/// BBU decodes more address lines and leaves everything else floating.
fn region_se(model: MacModel, overlay: bool, addr: Address) -> Region {
    match addr {
        0x0000_0000..=0x003F_FFFF if !overlay => Region::Ram,
        // ROM in place of the RAM during the boot overlay
        0x0000_0000..=0x000F_FFFF | 0x0020_0000..=0x002F_FFFF => Region::Rom,
        0x0040_0000..=0x0043_FFFF => Region::Rom,
        // The Classic ROM is 512KB, with a ROM disk in its upper half
        0x0044_0000..=0x0047_FFFF if model == MacModel::Classic => Region::Rom,
        0x0058_0000..=0x005F_FFFF => Region::Scsi,
        0x0060_0000..=0x007F_FFFF if overlay => Region::RamOverlay,
        // Read at $900000-$9FFFFF, write at $B00000-$BFFFFF
        0x0090_0000..=0x009F_FFFF | 0x00B0_0000..=0x00BF_FFFF => Region::Scc,
        // $AA0000-$AFFFFF selects the expansion slot (PDS), which has
        // nothing in it
        0x00D0_0000..=0x00DF_FFFF => Region::Iwm,
        0x00E8_0000..=0x00EF_FFFF => Region::Via,
        // Not in the real map
        0x00F8_0000..=0x00F9_FFFF => Region::ExtRom,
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

impl Debuggable for CompactMacBus {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::dbgprop_nest;
        use crate::debuggable::*;

        let mut result = vec![
            dbgprop_nest!("SWIM", self.swim),
            dbgprop_nest!("VIA (SY6522)", self.via),
        ];

        if let Some(scsi) = &self.scsi {
            result.push(dbgprop_nest!("SCSI controller (NCR 5380)", scsi));
        }

        if self.model.has_adb() {
            result.push(dbgprop_nest!("Apple Desktop Bus", self.via.adb));
        }

        result
    }
}
