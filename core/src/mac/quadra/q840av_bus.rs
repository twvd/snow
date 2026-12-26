//! Macintosh Quadra 840AV: the Cyclone chip set
//!
//! YMCA is the memory controller: eight banks of 16 MB at most, the ROM, and
//! the ID pins which tell the 840AV from the 660AV. The PSC holds VIA 1, a
//! pseudo-VIA 2 for the slots, interrupt levels 3 to 6, the DMA for the SCSI,
//! the Ethernet, the floppy and the SCC, and the sound. Civic is the video,
//! with the Sebastian CLUT/DAC. A Cuda has ADB, the clock and PRAM, as on the
//! LC 475. The NuBus slots are $C to $E.
//!
//! The New Age floppy controller is on the `Built-in` bus with its drive, as
//! the drive isn't on the IWM lines of the `SWIM` bus.
//!
//! The MACE Ethernet is on PSC level 3, its frames moved by the PSC's DMA. The
//! DSP3210 runs in slices of 100 µs, and up to each sound frame before its
//! pulse.
//!
//! Not there yet: the sound input.
//!
//! No timing of this machine has been measured: the wait states are those of
//! the Quadra 800, a 68040 machine of the same time.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::bus::access::{Bus68040, BusAccess, BusResponse, bus_access_long};
use crate::bus::native_clock::{DeviceCycle, NativeClock};
use crate::bus::{
    Address, Bus, BusMember, InspectRun, InspectableBus, IrqSource, inspect_read_bytes,
};
use crate::debuggable::Debuggable;
use crate::devices::{
    BusOps, DeviceConfig, DeviceModel, DeviceOps, built_in, built_in_display, bus_id,
};
use crate::emulator::comm::EmulatorSpeed;
use crate::emulator::{EmuContext, MachineConfig, MouseMode};
use crate::keymap::KeyEvent;
use crate::mac::adb::{AdbEvent, AdbKeyboard, AdbMouse};
use crate::mac::cuda::Cuda;
use crate::mac::dma::{self, DmaOps, DmaOutcome, DmaRam, NubusDma};
#[cfg(feature = "ethernet")]
use crate::mac::ethernet::mace::{BuiltInMace, MaceDma};
use crate::mac::maclc::via::Via;
use crate::mac::nubus::Nubus;
use crate::mac::quadra::civic::Civic;
use crate::mac::quadra::dsp_port::{self, DspPort};
use crate::mac::quadra::dsp3210::{CHIP_BASE, DspHost, Step, VEC_EXT1};
use crate::mac::quadra::newage::{FloppyDma, NewAge};
use crate::mac::quadra::psc::{OUT_RATE, Psc, SLOT_VIDEO};
use crate::mac::quadra::sound_in::IN_RATE;
use crate::mac::quadra::video_in::{VideoInput, VideoSource};
use crate::mac::rtc::Rtc;
use crate::mac::scc::{Scc, SccCh};
use crate::mac::scsi::esp::Esp;
use crate::mac::via_common::{LineState, ViaLine};
use crate::mac::{AbsoluteMouse, MacModel};
use crate::renderer::{AUDIO_BUFFER_SAMPLES, AUDIO_CHANNELS, AudioProvider, null_audio_sink};
use crate::tickable::{Tickable, Ticks};
use crate::types::{Byte, LatchingEvent, MouseEvent};

use anyhow::Result;
use log::*;
use serde::{Deserialize, Serialize};

/// Frequency of the bus of the real hardware, without overclocking: the
/// 40 MHz of the 68040 (Developer Note)
const BUS_FREQUENCY: Ticks = 40_000_000;

/// Wait states of a NuBus transaction, as on the Quadra 800
const NUBUS_WAITS: Ticks = 7;

/// Long at the end of the I/O space which identifies a machine of the
/// Cyclone family: the YMCA ID pins tell which one
const CPU_ID: u32 = 0xA55A_2830;
const CPU_ID_ADDR: Address = 0x5FFF_FFFC;

/// YMCA ID pins of the 840AV
const YMCA_ID: u32 = 0xF;

/// Period of the 60.15 Hz interrupt on VIA 1 CA1, in VIA ticks
const TICK60_PERIOD: Ticks = 13024;

/// Wait states, in bus clocks, of an access to a device in the I/O area, on top
/// of the bus cycle itself: those of the Quadra 800
const IO_BUS_WAITS: Ticks = 9;

/// Extra wait states, in bus clocks, of an SCC access, for PCLK
const SCC_PCLK_WAITS: Ticks = 5;

/// C16M ticks from the VIA 1 tick that an access starts on to the CPU's
/// release, as on the Quadra 800
const VIA_RELEASE: Ticks = 13;

/// Clock of the RTxCA and RTxCB pins of the SCC, 3.6864 MHz, which the baud
/// rate generators run from
const SCC_RTXC_FREQUENCY: Ticks = 3_686_400;

/// Bytes of YMCA's register space
const YMCA_SIZE: usize = 0x800;
/// YMCA's ID pins, one per long word, in bit 31
const YMCA_ID_PINS: usize = 0x438;
const YMCA_ID_PINS_END: usize = 0x447;

/// Where the devices are in the I/O space at $5000 0000
mod io {
    use crate::bus::Address;

    pub const CIVIC: Address = 0x03_6000;
    pub const CIVIC_END: Address = 0x03_66FF;
    pub const VRAM: Address = 0x10_0000;
    pub const VRAM_END: Address = 0x2F_FFFF;
    pub const VIA1: Address = 0xF0_0000;
    pub const VIA1_END: Address = 0xF0_1FFF;
    pub const VIA2: Address = 0xF0_2000;
    pub const VIA2_END: Address = 0xF0_3FFF;
    pub const SCC: Address = 0xF0_4000;
    pub const SCC_END: Address = 0xF0_5FFF;
    pub const ENET_PROM: Address = 0xF0_8000;
    pub const ENET_PROM_END: Address = 0xF0_8FFF;
    pub const SCSI: Address = 0xF1_8000;
    pub const SCSI_END: Address = 0xF1_80FF;
    pub const MACE: Address = 0xF1_C000;
    pub const MACE_END: Address = 0xF1_C3FF;
    pub const FLOPPY: Address = 0xF2_A000;
    pub const FLOPPY_END: Address = 0xF2_BFFF;
    pub const CLOCK: Address = 0xF2_E000;
    pub const CLOCK_END: Address = 0xF2_FFFF;
    pub const YMCA: Address = 0xF3_0000;
    pub const YMCA_END: Address = 0xF3_07FF;
    pub const DAC: Address = 0xF3_0800;
    pub const DAC_END: Address = 0xF3_0FFF;
    pub const PSC: Address = 0xF3_1000;
    pub const PSC_END: Address = 0xF3_2FFF;
}

/// What answers in a 16MB block of the address space
#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    None,
    Ram,
    /// ROM, also in place of the RAM during the boot overlay
    Rom,
    /// I/O devices
    Io,
    /// Machine identification
    CpuId,
    /// NuBus super slots
    SuperSlot,
    /// NuBus standard slots
    Slot,
}

/// The RAM space is 1 GB. Where there is no RAM, it reads 0, as the ROM sizes
/// the banks.
const fn region(overlay: bool, block: usize) -> Region {
    match block {
        0x00..=0x3F if overlay => Region::Rom,
        0x00..=0x3F => Region::Ram,
        0x40..=0x4F => Region::Rom,
        0x50..=0x5E => Region::Io,
        0x5F => Region::CpuId,
        0x60..=0xEF => Region::SuperSlot,
        0xF1..=0xFF => Region::Slot,
        _ => Region::None,
    }
}

/// Region of each 16MB block, with the boot overlay off and on
const MAP: [[Region; 256]; 2] = {
    let mut map = [[Region::None; 256]; 2];
    let mut block = 0;
    while block < 256 {
        map[0][block] = region(false, block);
        map[1][block] = region(true, block);
        block += 1;
    }
    map
};

/// The Ethernet channels of the PSC, for the MACE
#[cfg(feature = "ethernet")]
struct EnetDma<'a, 'b> {
    psc: &'a mut Psc,
    dma: &'a mut Dma<'b>,
}

#[cfg(feature = "ethernet")]
impl MaceDma for EnetDma<'_, '_> {
    fn receive(&mut self, frame: &[u8], status: [u8; 4]) -> bool {
        self.psc.enet_receive(frame, status, self.dma)
    }

    fn transmit(&mut self) -> Option<Vec<u8>> {
        self.psc.enet_transmit(self.dma)
    }
}

/// The floppy channel of the PSC, for the New Age controller
struct FdcDma<'a> {
    psc: &'a mut Psc,
    dma: Dma<'a>,
}

impl FloppyDma for FdcDma<'_> {
    fn transfer(&mut self, buf: &mut [u8], to_mem: bool) -> usize {
        self.psc.fdc_dma(buf, to_mem, &mut self.dma)
    }
}

/// The machine's RAM, as a device that masters the bus reaches it. It borrows only the fields
/// the DMA operations need, so that the bus can lend it while it ticks its cards. The PSC also
/// reads the ROM, where the startup sound is played from.
struct Dma<'a> {
    ram: &'a mut [u8],
    rom: &'a [u8],
    overlay: bool,
    writes: &'a mut u32,
}

impl DmaRam for Dma<'_> {
    fn ram(&mut self) -> &mut [u8] {
        self.ram
    }

    fn ram_offset(&self, addr: Address) -> Option<usize> {
        (!self.overlay && (addr as usize) < self.ram.len()).then_some(addr as usize)
    }

    /// Those of a single cycle, as `Quadra840AvBus::memory_waits()` gives them
    fn ram_timing(&self, write: bool) -> (u32, Ticks) {
        let (waits, _) = Quadra840AvBus::memory_waits(Region::Ram, write).unwrap_or_default();
        (4, waits)
    }
}

impl DmaOps for Dma<'_> {
    fn read(&mut self, addr: Address, data: &mut [u8]) -> DmaOutcome {
        if MAP[0][(addr >> 24) as usize] == Region::Rom {
            let mask = self.rom.len() - 1;
            for (a, byte) in (addr..).zip(data.iter_mut()) {
                *byte = self.rom[a as usize & mask];
            }
            let (_, waits) = Quadra840AvBus::memory_waits(Region::Rom, false).unwrap_or_default();
            return DmaOutcome {
                latency: waits * data.len().div_ceil(4) as Ticks,
                ok: true,
            };
        }
        dma::read_ram(self, addr, data)
    }

    fn write(&mut self, addr: Address, data: &[u8]) -> DmaOutcome {
        // Counted even when it stops short: what was written until then is in the RAM
        *self.writes = self.writes.wrapping_add(1);
        dma::write_ram(self, addr, data)
    }
}

/// The DSP's BIO pin that a GeoPort adapter on the modem port pulls high: the GeoPort software
/// finds the adapter there, or tells that it is not connected
const GEOPORT_BIO: u8 = 1 << 3;

#[derive(Serialize, Deserialize)]
pub struct Quadra840AvBus {
    /// Interrupt level, until a tick of the bus or an access to the I/O area
    #[serde(skip)]
    irq: Option<Option<u8>>,

    /// The currently emulated Macintosh model
    model: MacModel,

    rom: Vec<u8>,
    pub(crate) ram: Vec<u8>,

    pub(crate) via1: Via,
    pub(crate) cuda: Cuda,
    pub(crate) psc: Psc,
    pub(crate) scc: Scc,
    /// VIA ticks into the 60.15 Hz period
    tick60_clock: Ticks,
    mouse_ready: bool,
    pub(crate) scsi: Esp,
    pub(crate) floppy: NewAge,
    dsp: DspPort,
    #[cfg(feature = "ethernet")]
    ethernet: BuiltInMace,
    /// Registers of YMCA, only stored
    ymca_regs: Vec<u8>,

    rom_mask: usize,

    overlay: bool,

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

    /// Built-in video
    pub(crate) civic: Civic,

    /// The cards in the NuBus slots $C to $E
    nubus: Nubus,
    /// Writes to the RAM by a device that masters the bus, counted for the views of the memory
    dma_writes: u32,

    /// Mouse mode
    mouse_mode: MouseMode,
}

impl Quadra840AvBus {
    /// The devices on the logic board, by the id of their slot on the `Built-in` bus
    pub const BUILT_IN: &[(&str, DeviceModel)] = &[
        (built_in::VIDEO, DeviceModel::CivicVideo),
        (built_in::FLOPPY, DeviceModel::NewAgeDrive),
        #[cfg(feature = "ethernet")]
        (built_in::ETHERNET, DeviceModel::BuiltInMace),
    ];

    /// Value to return on open bus
    const OPENBUS: u8 = 0;

    const IO_MASK: Address = 0x0FFF_FFFF;

    /// The logic board of a machine, with its built-in devices and nothing in its slots.
    /// `devices` is the list of device configs of the machine: it has what was chosen for a
    /// built-in device.
    pub fn new(machine: &MachineConfig, devices: &[DeviceConfig]) -> Result<Self> {
        let &MachineConfig {
            model,
            rom,
            ram_size,
            mouse_mode,
            ..
        } = machine;
        let ram_size = ram_size.unwrap_or_else(|| model.ram_size_default());

        let mut cuda = Cuda::default();
        cuda.adb_add_device(AdbMouse::new());
        cuda.adb_add_device(AdbKeyboard::new());

        Ok(Self {
            irq: None,
            model,

            rom: Vec::from(rom),
            ram: vec![0; ram_size],
            via1: Via::new(model),
            cuda,
            psc: Psc::new(BUS_FREQUENCY),
            scc: Scc::new(SCC_RTXC_FREQUENCY),
            tick60_clock: 0,
            mouse_ready: false,
            // MODE pins strapped for a 16-bit DMA bus, as on the other Quadras
            scsi: Esp::new(true),
            floppy: NewAge::new(BUS_FREQUENCY),
            dsp: DspPort::default(),
            #[cfg(feature = "ethernet")]
            ethernet: BuiltInMace::new(devices)?,
            ymca_regs: vec![0; YMCA_SIZE],

            rom_mask: rom.len() - 1,

            overlay: true,
            speed: EmulatorSpeed::Accurate,
            native_clock: NativeClock::new(BUS_FREQUENCY),
            vblank_time: Instant::now(),
            vblank_clock: 0,
            progkey_pressed: LatchingEvent::default(),

            civic: Civic::with_config(&built_in_display(devices)),
            nubus: Nubus::new(BUS_FREQUENCY, model.nubus_slots()),
            dma_writes: 0,
            mouse_mode,
        })
    }

    /// Reinstalls things that can't be serialized and does some updates upon deserialization
    pub fn after_deserialize(&mut self) {
        self.civic.render().unwrap();
        self.psc.after_deserialize();
        self.psc.set_speed(self.speed);
    }

    pub fn model(&self) -> MacModel {
        self.model
    }

    pub fn get_effective_speed(&self) -> f64 {
        self.cuda.rtc().effective_speed()
    }

    pub fn set_audio_provider(&mut self, provider: &mut dyn AudioProvider) -> Result<()> {
        let sink = provider
            .create_stream(
                OUT_RATE as i32,
                AUDIO_CHANNELS as u8,
                AUDIO_BUFFER_SAMPLES as u16,
            )
            .unwrap_or_else(|_| null_audio_sink());
        self.psc.set_sink(sink);
        // Without the host's input, the Mac records a little noise
        match provider.create_source(IN_RATE as i32, AUDIO_CHANNELS as u8) {
            Ok(source) => self.psc.set_source(source),
            Err(e) => log::info!("No sound input: {:#}", e),
        }
        Ok(())
    }

    /// Plugs a GeoPort Telecom Adapter into the modem port, or unplugs it: see `mac::geoport`
    pub fn set_geoport(&mut self, on: bool) {
        self.scc.set_geoport(on);
        self.dsp.set_pins(if on { GEOPORT_BIO } else { 0 });
    }

    /// Where the video input's picture comes from: see `Civic::set_video_input()`
    pub fn set_video_input(
        &mut self,
        input: VideoInput,
        source: Option<std::sync::Arc<dyn VideoSource>>,
    ) {
        self.civic.set_video_input(input, source);
    }

    /// Wraps a device read result in a mapped region: logs a warning and falls
    /// back to open bus when the device did not handle the address. The
    /// enclosing region is considered mapped, so this never triggers a bus
    /// error.
    fn dev_read(addr: Address, val: Option<Byte>) -> Byte {
        val.unwrap_or_else(|| {
            warn!("Read from unimplemented address: {:08X}", addr);
            Self::OPENBUS
        })
    }

    /// Wraps a device write result in a mapped region: logs a warning if the
    /// device did not handle the address. The enclosing region is considered
    /// mapped, so this never triggers a bus error.
    fn dev_write(addr: Address, val: Byte, written: Option<()>) -> Option<()> {
        if written.is_none() {
            warn!("Write to unimplemented address: {:08X} {:02X}", addr, val);
        }
        Some(())
    }

    // RAM and ROM transfers stay within an aligned long word

    fn ram_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let idx = addr as usize;
        // Nothing there: reads 0, as the ROM looks for the end of each bank
        let Some(bytes) = self.ram.get(idx..idx + len as usize) else {
            return Some(0);
        };
        Some(bytes.iter().fold(0, |v, &b| (v << 8) | u32::from(b)))
    }

    fn ram_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let idx = addr as usize;
        if let Some(ram) = self.ram.get_mut(idx..idx + len as usize) {
            ram.copy_from_slice(&val.to_be_bytes()[4 - len as usize..]);
        }
        Some(())
    }

    fn rom_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let idx = addr as usize & self.rom_mask;
        if let Some(bytes) = self.rom.get(idx..idx + len as usize) {
            return Some(bytes.iter().fold(0, |v, &b| (v << 8) | u32::from(b)));
        }
        Some((addr..addr + len).fold(0, |v, a| {
            let idx = a as usize & self.rom_mask;
            (v << 8) | u32::from(self.rom.get(idx).copied().unwrap_or(Self::OPENBUS))
        }))
    }

    fn ignore_write(&mut self, _addr: Address, _len: u32, _val: u32) -> Option<()> {
        Some(())
    }

    fn cpu_id_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let bytes = CPU_ID.to_be_bytes();
        (addr..addr + len).try_fold(0, |v, a| {
            let idx = a.checked_sub(CPU_ID_ADDR)? as usize;
            Some((v << 8) | u32::from(*bytes.get(idx)?))
        })
    }

    /// The I/O devices are reached a byte at a time, but for the PSC's
    /// registers
    fn io_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        (addr..addr + len).try_fold(0, |v, a| Some((v << 8) | u32::from(self.io_read_byte(a)?)))
    }

    fn io_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        for a in addr..addr + len {
            self.io_write_byte(a, (val >> (8 * (addr + len - 1 - a))) as Byte)?;
        }
        Some(())
    }

    fn io_read_byte(&mut self, addr: Address) -> Option<Byte> {
        let offset = addr & Self::IO_MASK;
        Some(match offset {
            io::VIA1..=io::VIA1_END => Self::dev_read(addr, self.via1.read(addr)),
            io::VIA2..=io::VIA2_END => self.psc.via2_read(offset),
            io::SCC..=io::SCC_END => Self::dev_read(addr, self.scc.read(addr >> 1)),
            io::SCSI..=io::SCSI_END => Self::dev_read(addr, self.scsi.read(offset)),
            io::FLOPPY..=io::FLOPPY_END => self.floppy.read(offset - io::FLOPPY),
            io::YMCA..=io::YMCA_END => self.ymca_read(offset - io::YMCA),
            io::CIVIC..=io::CIVIC_END
            | io::VRAM..=io::VRAM_END
            | io::CLOCK..=io::CLOCK_END
            | io::DAC..=io::DAC_END => {
                Self::dev_read(addr, self.civic.read_io(offset, BUS_FREQUENCY))
            }
            #[cfg(feature = "ethernet")]
            io::ENET_PROM..=io::ENET_PROM_END => self.ethernet.prom_byte(offset - io::ENET_PROM),
            #[cfg(feature = "ethernet")]
            io::MACE..=io::MACE_END => self.ethernet.read(offset - io::MACE),
            #[cfg(not(feature = "ethernet"))]
            io::ENET_PROM..=io::ENET_PROM_END | io::MACE..=io::MACE_END => Self::OPENBUS,
            _ => Self::dev_read(addr, None),
        })
    }

    fn io_write_byte(&mut self, addr: Address, val: Byte) -> Option<()> {
        let offset = addr & Self::IO_MASK;
        match offset {
            io::VIA1..=io::VIA1_END => Self::dev_write(addr, val, self.via1.write(addr, val)),
            io::VIA2..=io::VIA2_END => {
                self.psc.via2_write(offset, val);
                Some(())
            }
            io::SCC..=io::SCC_END => {
                Self::dev_write(addr, val, self.scc.write(addr >> 1, val));
                self.scc_dma();
                Some(())
            }
            io::SCSI..=io::SCSI_END => {
                Self::dev_write(addr, val, self.scsi.write(offset, val));
                self.scsi_dma();
                Some(())
            }
            io::FLOPPY..=io::FLOPPY_END => {
                let mut dma = FdcDma {
                    psc: &mut self.psc,
                    dma: Dma {
                        ram: &mut self.ram,
                        rom: &self.rom,
                        overlay: self.overlay,
                        writes: &mut self.dma_writes,
                    },
                };
                self.floppy.write(offset - io::FLOPPY, val, &mut dma);
                Some(())
            }
            io::YMCA..=io::YMCA_END => {
                self.ymca_regs[(offset - io::YMCA) as usize] = val;
                Some(())
            }
            io::CIVIC..=io::CIVIC_END
            | io::VRAM..=io::VRAM_END
            | io::CLOCK..=io::CLOCK_END
            | io::DAC..=io::DAC_END => Self::dev_write(addr, val, self.civic.write_io(offset, val)),
            #[cfg(feature = "ethernet")]
            io::MACE..=io::MACE_END => {
                self.ethernet.write(offset - io::MACE, val);
                Some(())
            }
            #[cfg(feature = "ethernet")]
            io::ENET_PROM..=io::ENET_PROM_END => Some(()),
            #[cfg(not(feature = "ethernet"))]
            io::ENET_PROM..=io::ENET_PROM_END | io::MACE..=io::MACE_END => Some(()),
            _ => Self::dev_write(addr, val, None),
        }
    }

    /// A byte of YMCA's registers: the ID pins, else what was written
    fn ymca_read(&self, offset: Address) -> Byte {
        let offset = offset as usize;
        match offset {
            YMCA_ID_PINS..=YMCA_ID_PINS_END if offset & 3 == 0 => {
                let pin = (offset - YMCA_ID_PINS) / 4;
                if (YMCA_ID >> pin) & 1 != 0 { 0x80 } else { 0 }
            }
            YMCA_ID_PINS..=YMCA_ID_PINS_END => 0,
            _ => self.ymca_regs[offset],
        }
    }

    fn psc_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        Some(self.psc.read((addr & Self::IO_MASK) - io::PSC, len))
    }

    fn psc_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        self.psc.write((addr & Self::IO_MASK) - io::PSC, len, val);
        self.scsi_dma();
        self.scc_dma();
        self.dsp.set_held(self.psc.dsp_held());
        Some(())
    }

    /// Runs the DSP for the time it is owed
    fn dsp_run(&mut self) {
        if !self.dsp.running || self.dsp.dead {
            self.dsp.owed = 0;
            return;
        }
        let Some(mut core) = self.dsp.core.take() else {
            return;
        };
        let mut steps = self.dsp.owed / BUS_FREQUENCY;
        self.dsp.owed %= BUS_FREQUENCY;
        while steps > 0 {
            steps -= 1;
            let st = core.step(self);
            if self.dsp.timer_on() {
                self.dsp.timer_tick(&mut core);
            } else if st == Step::Waiti {
                // Asleep: nothing is owed
                self.dsp.owed = 0;
                break;
            }
            if st == Step::Waiti && core.asleep_steady() {
                // Asleep with the timer running: nothing happens but its count, up to the
                // slot it interrupts in, which runs one at a time again
                let left = self.dsp.timer_slots_left(&core).unwrap_or(steps + 1);
                let skip = steps.min(left - 1);
                self.dsp.timer_skip(skip);
                steps -= skip;
            }
            if matches!(st, Step::Breakpoint | Step::DoubleError) {
                log::warn!("DSP3210 stopped ({:?}) at {:08X}", st, core.cur_insn());
                self.dsp.dead = true;
                break;
            }
        }
        // For the debugger's view of the RAM, which the DSP may have written
        self.dma_writes = self.dma_writes.wrapping_add(1);
        self.dsp.core = Some(core);
    }

    /// A sound frame: IR1 to the DSP, after its time up to the frame. A pulse it hasn't taken
    /// yet is an overrun.
    fn dsp_frame(&mut self) {
        self.dsp_run();
        if !self.dsp.running || self.dsp.dead {
            return;
        }
        let Some(core) = &mut self.dsp.core else {
            return;
        };
        if core.is_pending(VEC_EXT1) {
            self.psc.dsp_frame_overrun();
        } else {
            // A short low pulse: the kernel times a frame by waiting for two pulses in a row
            core.ext_pulse(VEC_EXT1, 4);
        }
    }

    /// Lets the PSC's SCSI channel move what the 53C96 asks for
    fn scsi_dma(&mut self) {
        let mut dma = Dma {
            ram: &mut self.ram,
            rom: &self.rom,
            overlay: self.overlay,
            writes: &mut self.dma_writes,
        };
        self.psc.scsi_dma(&mut self.scsi, &mut dma);
    }

    /// Lets the PSC's SCC channels move what the SCC's request pins ask for
    fn scc_dma(&mut self) {
        let mut dma = Dma {
            ram: &mut self.ram,
            rom: &self.rom,
            overlay: self.overlay,
            writes: &mut self.dma_writes,
        };
        self.psc.scc_dma(&mut self.scc, &mut dma);
    }

    /// An access to the I/O area
    fn io_cycle(&mut self, acc: BusAccess<Bus68040>) -> BusResponse {
        self.irq = None;
        let w = match acc.addr & Self::IO_MASK {
            // VIA 1 is clocked at C16M / 20, 783.36 kHz, and its accesses are synchronous with
            // that clock
            io::VIA1..=io::VIA1_END => {
                return match self.native_clock.via_sync(&acc, VIA_RELEASE) {
                    DeviceCycle::Stall(n) => BusResponse::Stall(n),
                    DeviceCycle::Access(w) => {
                        bus_access_long(acc, w, self, Self::io_read, Self::io_write)
                    }
                };
            }
            io::SCC..=io::SCC_END => SCC_PCLK_WAITS,
            _ => 0,
        };
        let w = match self.native_clock.device_sync(&acc) {
            DeviceCycle::Stall(n) => return BusResponse::Stall(n),
            DeviceCycle::Access(dw) => self.native_clock.scale_dev_waits(dw, IO_BUS_WAITS + w),
        };
        match acc.addr & Self::IO_MASK {
            // The PSC's registers are 16 and 32 bits wide
            io::PSC..=io::PSC_END => bus_access_long(acc, w, self, Self::psc_read, Self::psc_write),
            _ => bus_access_long(acc, w, self, Self::io_read, Self::io_write),
        }
    }

    /// Updates the mouse position (relative coordinates) and button state
    pub fn mouse_update_rel(&mut self, relx: i16, rely: i16, button: Option<bool>) {
        if self.mouse_mode == MouseMode::Disabled {
            return;
        }

        if button.is_some() {
            self.cuda.adb_event(&AdbEvent::Mouse(MouseEvent {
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
                self.cuda.adb_event(&AdbEvent::Mouse(MouseEvent {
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

        // Report updated mouse coordinates to OS. The current (RawMouse) and
        // new (MTemp) positions are the same: as on the LC III, the ROM takes
        // any difference between them for a relative movement.
        Some(AbsoluteMouse {
            mtemp: (x, y),
            rawmouse: (x, y),
        })
    }

    /// Configures emulator speed
    pub fn set_speed(&mut self, speed: EmulatorSpeed) {
        info!("Emulation speed: {:?}", speed);
        self.speed = speed;
        self.psc.set_speed(speed);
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

    /// Programmer's key pressed
    pub fn progkey(&mut self) {
        self.progkey_pressed.set();
    }

    /// The bus with this id, for the emulator's device code
    pub(crate) fn bus_ops(&mut self, bus: &str) -> Option<&mut dyn BusOps> {
        match bus {
            bus_id::SCSI => Some(self.scsi.bus_mut()),
            bus_id::NUBUS => Some(&mut self.nubus),
            bus_id::BUILT_IN => Some(self),
            _ => None,
        }
    }

    pub fn mouse_mode(&self) -> MouseMode {
        self.mouse_mode
    }

    /// The display of the machine that the guest's Slot Manager knows by the slot number and
    /// the id of the slot resource of its driver's AuxDCE (`dCtlSlot` and `dCtlSlotId`): the
    /// ids of its bus and slot, and its index among the displays of that device. The driver
    /// of the built-in video has slot 0; the other videos are NuBus cards.
    #[allow(non_snake_case)]
    pub fn display_from_Mac_AuxDCE(
        &self,
        dctl_slot: u8,
        dctl_slot_id: u8,
    ) -> Option<(String, String, usize)> {
        if dctl_slot == 0 {
            return Some((bus_id::BUILT_IN.into(), built_in::VIDEO.into(), 0));
        }
        self.nubus.display_from_Mac_AuxDCE(dctl_slot, dctl_slot_id)
    }

    /// Dispatches a key event to the keyboard
    pub fn keyboard_event(&mut self, ke: KeyEvent) {
        self.cuda.adb_event(&AdbEvent::Key(ke));
    }

    /// Releases all pressed inputs
    pub fn input_release_all(&mut self) {
        self.cuda.adb_event(&AdbEvent::ReleaseAll);
    }

    pub fn rtc_mut(&mut self) -> &mut Rtc {
        self.cuda.rtc_mut()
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

impl Quadra840AvBus {
    /// Wait states of the memories on the CPU bus: for a single cycle or the
    /// first long word of a burst, and for each further long word of a burst.
    /// None for the other targets, which don't take bursts. Those of the Quadra
    /// 800, until the 840AV's are measured.
    fn memory_waits(region: Region, write: bool) -> Option<(Ticks, Ticks)> {
        match region {
            Region::Ram => Some((if write { 3 } else { 4 }, 2)),
            Region::Rom => Some((4, 5)),
            _ => None,
        }
    }
}

/// The machine is its `Built-in` bus: a built-in device is one of its fields
impl BusOps for Quadra840AvBus {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        match slot {
            built_in::VIDEO => Some(&mut self.civic),
            built_in::FLOPPY => Some(&mut self.floppy),
            #[cfg(feature = "ethernet")]
            built_in::ETHERNET => Some(&mut self.ethernet),
            _ => None,
        }
    }
}

impl Bus<Address, Byte> for Quadra840AvBus {
    type Cpu = Bus68040;

    fn get_mask(&self) -> Address {
        0xFFFFFFFF
    }

    fn access(&mut self, acc: BusAccess<Bus68040>) -> Result<BusResponse> {
        let block = (acc.addr >> 24) as usize;
        if self.overlay && (0x40..=0x4F).contains(&block) {
            debug!("Overlay off");
            self.overlay = false;
        }

        let region = MAP[usize::from(self.overlay)][block];
        let memory = Self::memory_waits(region, acc.write);
        let waits = match memory {
            Some((_, next)) if acc.burst && acc.addr & 0xF != 0 => next,
            Some((first, _)) => first,
            None => 0,
        };

        let mut resp = match region {
            // Everything but RAM and ROM sees the devices up to date, as they are ticked
            Region::CpuId | Region::SuperSlot | Region::Slot if acc.pending > 0 => {
                BusResponse::Stall(0)
            }
            Region::Ram => bus_access_long(acc, waits, self, Self::ram_read, Self::ram_write),
            Region::Rom => bus_access_long(acc, waits, self, Self::rom_read, Self::ignore_write),
            Region::Io => self.io_cycle(acc),
            Region::CpuId => bus_access_long(acc, 0, self, Self::cpu_id_read, Self::ignore_write),
            Region::SuperSlot | Region::Slot => self
                .nubus
                .access(acc, NUBUS_WAITS)
                .unwrap_or(BusResponse::BusError),
            Region::None => BusResponse::BusError,
        };

        if resp == BusResponse::BusError {
            let rw = if acc.write { "write" } else { "read" };
            warn!("Bus error ({}) at unmapped address: {:08X}", rw, acc.addr);
        }
        if acc.burst
            && memory.is_some()
            && let BusResponse::Ack { burst_reject, .. } = &mut resp
        {
            *burst_reject = false;
        }
        Ok(resp)
    }

    fn reset(&mut self, hard: bool) -> Result<bool> {
        self.irq = None;
        if hard {
            // Clear RAM
            self.ram.fill(0);
            // The Cuda also goes through its start
            self.cuda.reset();
        }

        self.via1 = Via::new(self.model);
        self.psc.reset();
        // A GeoPort adapter stays plugged in
        let geoport = self.scc.geoport();
        self.scc = Scc::new(SCC_RTXC_FREQUENCY);
        self.scc.set_geoport(geoport);
        self.civic.reset();
        self.nubus.reset();
        self.scsi.reset();
        self.floppy.reset();
        #[cfg(feature = "ethernet")]
        self.ethernet.reset();
        self.dsp.set_held(true);
        self.ymca_regs.fill(0);

        self.mouse_ready = false;
        self.overlay = true;
        Ok(false)
    }

    fn localtalk_poll_needed(&self) -> bool {
        self.scc.localtalk_poll_needed(SccCh::B)
    }

    fn take_reset_request(&mut self) -> bool {
        self.cuda.take_reset_request()
    }
}

impl Tickable for Quadra840AvBus {
    fn tick(&mut self, ticks: Ticks, _: ()) -> Result<Ticks> {
        self.irq = None;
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
        // overclocked to. The VIA clock is C16M / 20 (783.36 kHz).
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
                self.via1.tick(1)?;

                let pb = self.via1.pb();
                let via = &mut self.via1;
                // TIP is on PB5, TACK on PB4, both active low. The video input's chips are
                // on the IIC bus.
                let iic = &mut self.civic.video_chips;
                self.cuda
                    .tick(1, !pb.sys_ses(), !pb.via_full(), iic, |b| via.shift_sr(b));
                self.via1.b_in.set_xcvr_ses(!self.cuda.treq());

                self.tick60_clock += 1;
                if self.tick60_clock >= TICK60_PERIOD {
                    self.tick60_clock = 0;
                    self.via1.set_line(ViaLine::CA1, LineState::Pulse);
                }
            }
        }

        // Pacing at 60 Hz
        self.vblank_clock += native_ticks;
        while self.vblank_clock >= ctx.bus_frequency / 60 {
            self.vblank_clock -= ctx.bus_frequency / 60;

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

        self.scc.tick(native_ticks, ctx.bus_frequency);
        self.civic.tick(native_ticks, ctx)?;
        self.floppy.tick(native_ticks);

        let mut dma = Dma {
            ram: &mut self.ram,
            rom: &self.rom,
            overlay: self.overlay,
            writes: &mut self.dma_writes,
        };
        let frame = self.psc.tick(native_ticks, &mut dma);
        if frame {
            // The GeoPort adapter's samples run on the Mac's sound clock
            self.scc.geoport_frame();
            self.psc.set_line_open(self.scc.geoport_streaming());
        }
        #[cfg(feature = "ethernet")]
        {
            let mut enet = EnetDma {
                psc: &mut self.psc,
                dma: &mut dma,
            };
            self.ethernet.tick(&mut enet);
            self.psc.set_enet_irq(self.ethernet.irq());
        }
        let mut nubus_dma = NubusDma {
            dma: &mut dma,
            nubus_waits: NUBUS_WAITS,
        };
        self.nubus.tick(native_ticks, ctx, &mut nubus_dma)?;
        self.scsi.tick(native_ticks, ctx)?;
        self.scsi_dma();
        self.scc_dma();

        // The DSP, in slices of 100 µs
        if self.dsp.running {
            self.dsp.owed += native_ticks * dsp_port::STEPS_PER_SECOND;
            if frame {
                self.dsp_frame();
            } else if self.dsp.owed >= BUS_FREQUENCY * dsp_port::STEPS_PER_SECOND / 10_000 {
                self.dsp_run();
            }
        }

        // The interrupts of slots $C to $E are on the PSC's slot lines 3 to 5, the VBL on
        // line 6
        let video = u8::from(self.civic.get_irq()) << SLOT_VIDEO;
        self.psc.set_slot_lines(self.nubus.irqs() | video);
        self.psc.set_scc_irq(self.scc.get_irq());
        self.psc.set_scsi_irq(self.scsi.get_irq());
        self.psc.set_scsi_drq(self.scsi.get_drq());
        self.psc.set_fdc_irq(self.floppy.get_irq());

        Ok(1)
    }
}

impl Quadra840AvBus {
    fn compute_irq(&mut self) -> Option<u8> {
        if self.progkey_pressed.get_clear() {
            return Some(7);
        }
        self.psc
            .irq_level()
            .or_else(|| self.via1.irq().then_some(1))
    }
}

impl IrqSource for Quadra840AvBus {
    #[inline]
    fn get_irq(&mut self) -> Option<u8> {
        if let Some(irq) = self.irq {
            return irq;
        }
        let irq = self.compute_irq();
        self.irq = Some(irq);
        irq
    }
}

impl InspectableBus<Address, Byte> for Quadra840AvBus {
    fn inspect_read(&mut self, addr: Address) -> Option<Byte> {
        // Everything up to 0x4FFFFFFF is safe (RAM/ROM only)
        let val = match MAP[usize::from(self.overlay)][(addr >> 24) as usize] {
            Region::Ram => self.ram_read(addr, 1),
            Region::Rom => self.rom_read(addr, 1),
            _ => None,
        };
        val.map(|v| v as Byte)
    }

    fn inspect_write(&mut self, addr: Address, val: Byte) -> Option<()> {
        // Everything up to 0x4FFFFFFF is safe (RAM/ROM only)
        match MAP[usize::from(self.overlay)][(addr >> 24) as usize] {
            Region::Ram => self.ram_write(addr, 1, val.into()),
            Region::Rom => Some(()),
            _ => None,
        }
    }

    fn inspect_read_bulk(&mut self, addr: Address, out: &mut [Byte]) -> InspectRun {
        const BLOCK: Address = 1 << 24;
        let idx = addr as usize;
        if MAP[usize::from(self.overlay)][(addr >> 24) as usize] == Region::Ram
            && idx < self.ram.len()
        {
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
        (self.dma_writes << 1) | u32::from(self.overlay)
    }
}

/// The DSP's view of the machine: the RAM from 0, its on-chip MMIO words, and the I/O
impl DspHost for Quadra840AvBus {
    fn mem(&mut self) -> &mut [u8] {
        &mut self.ram
    }

    fn io_read(&mut self, addr: u32, size: u32) -> Option<u32> {
        if addr.wrapping_sub(CHIP_BASE) < 0x1_0000 {
            return Some(self.dsp.mmio_read(addr, size));
        }
        let off = addr.wrapping_sub(dsp_port::IO_ALIAS);
        if off >= dsp_port::IO_SIZE {
            log::debug!("DSP3210: bus error reading {:08X}", addr);
            return None;
        }
        let mut val = 0;
        for i in 0..size {
            val = (val << 8) | u32::from(self.io_read_byte(dsp_port::IO_HOST + off + i)?);
        }
        Some(val)
    }

    fn io_write(&mut self, addr: u32, val: u32, size: u32) -> bool {
        if addr.wrapping_sub(CHIP_BASE) < 0x1_0000 {
            if self.dsp.mmio_write(addr, val, size) {
                self.psc.dsp_doorbell();
            }
            return true;
        }
        let off = addr.wrapping_sub(dsp_port::IO_ALIAS);
        if off >= dsp_port::IO_SIZE {
            log::debug!("DSP3210: bus error writing {:08X}", addr);
            return false;
        }
        (0..size).all(|i| {
            let byte = (val >> (8 * (size - 1 - i))) as u8;
            self.io_write_byte(dsp_port::IO_HOST + off + i, byte)
                .is_some()
        })
    }
}

impl Debuggable for Quadra840AvBus {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::dbgprop_nest;
        use crate::debuggable::*;

        vec![
            dbgprop_nest!("Cuda", self.cuda),
            dbgprop_nest!("DSP3210", self.dsp),
            dbgprop_nest!("Floppy controller (New Age)", self.floppy),
            dbgprop_nest!("PSC", self.psc),
            dbgprop_nest!("SCSI controller (NCR 53C96)", self.scsi),
            dbgprop_nest!("VIA 1 (SY6522)", self.via1),
            dbgprop_nest!("Video (Civic)", self.civic),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus(ram_size: usize) -> Quadra840AvBus {
        let rom = vec![0; 2 * 1024 * 1024];
        let machine = MachineConfig {
            ram_size: Some(ram_size),
            mouse_mode: MouseMode::Disabled,
            ..MachineConfig::new(&rom, MacModel::Quadra840AV)
        };
        // The MACE needs the device config that the emulator gives it
        #[cfg(feature = "ethernet")]
        let devices = [crate::mac::ethernet::mace::test_config()];
        #[cfg(not(feature = "ethernet"))]
        let devices = [];
        Quadra840AvBus::new(&machine, &devices).unwrap()
    }

    const MB: usize = 1024 * 1024;

    #[test]
    fn machine_id() {
        let mut bus = bus(8 * MB);
        assert_eq!(bus.cpu_id_read(CPU_ID_ADDR, 4), Some(0xA55A_2830));
        // The four YMCA ID pins, in bit 31 of a long each: the 840AV
        for pin in 0..4 {
            assert_eq!(bus.io_read(0x50F3_0438 + 4 * pin, 4), Some(0x8000_0000));
        }
    }

    #[test]
    fn ram_past_the_end_reads_zero() {
        let mut bus = bus(8 * MB);
        bus.overlay = false;
        bus.ram_write(0x7F_FFFC, 4, 0x1234_5678);
        assert_eq!(bus.ram_read(0x7F_FFFC, 4), Some(0x1234_5678));
        bus.ram_write(0x80_0000, 4, 0x1234_5678);
        assert_eq!(bus.ram_read(0x80_0000, 4), Some(0));
    }

    #[test]
    fn empty_slots_are_a_bus_error() {
        let mut bus = bus(8 * MB);
        for addr in [0x6000_0000, 0xC000_0000, 0xFC00_0000, 0xFE00_0000] {
            let resp = bus.access(BusAccess::<Bus68040>::read(addr, 4, 0)).unwrap();
            assert!(matches!(resp, BusResponse::BusError), "{addr:08X}");
        }
    }
}
