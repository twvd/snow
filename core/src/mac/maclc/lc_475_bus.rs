//! Macintosh LC 475: PrimeTime and MEMCjr
//!
//! PrimeTime holds VIA 1, VIA 2 (a real VIA core without timers or shift
//! register), the SWIM II and the sound, decodes the I/O area and bridges the
//! CPU bus to the I/O bus, where the 53C96 and the SCC are. MEMCjr holds the
//! memory timing and the video, which is DAFB compatible. A Cuda has ADB, the
//! clock and PRAM.
//!
//! IOSB (Quadra 800, Centris 650, 610) looks very close to PrimeTime, and
//! PrimeTime II (LC 630, Quadra 630) is more or less PrimeTime with ATA, so this
//! is where those are expected to start from. Only PrimeTime is here for now.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::bus::access::{Bus68040, BusAccess, BusResponse, CpuBus, bus_access_long};
use crate::bus::native_clock::{C16M_FREQUENCY, DeviceCycle, NativeClock};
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
use crate::mac::dma::{self, DmaOps, DmaOutcome, DmaRam};
use crate::mac::macii::via2::Via2;
use crate::mac::maclc::via::Via;
use crate::mac::pds::Pds;
use crate::mac::quadra::dafb::Dafb;
use crate::mac::rtc::Rtc;
use crate::mac::scc::{Scc, SccCh};
use crate::mac::scsi::bus::ScsiBus;
use crate::mac::scsi::esp::{Esp, esp_check};
use crate::mac::sound::dfac2::Dfac2;
use crate::mac::sound::v8_sonora::{V8Sound, V8Variant};
use crate::mac::swim::Swim;
use crate::mac::via_common::{IRQ_CA2, LineState, ViaLine};
use crate::mac::{AbsoluteMouse, MacModel, WARM_START_SIGNATURE};
use crate::renderer::{AUDIO_BUFFER_SAMPLES, AUDIO_CHANNELS, AudioProvider, null_audio_sink};
use crate::tickable::{Tickable, Ticks};
use crate::types::{Byte, LatchingEvent, MouseEvent};

use anyhow::Result;
use log::*;
use serde::{Deserialize, Serialize};

/// Frequency of the bus of the real hardware, without overclocking: the
/// 25 MHz of the 68LC040
const BUS_FREQUENCY: Ticks = 25_000_000;

/// Long at the end of the I/O space which identifies the machine. The low bits
/// are straps: bits 1-0 for the clock (01 = 25 MHz), bit 2 is J18 (open =
/// Primus, the LC 475; a jumper makes it an Aladdin, the Quadra 605).
const CPU_ID: u32 = 0xA55A_2221;
const CPU_ID_ADDR: Address = 0x5FFF_FFFC;

/// Swing of the Apple IIe Card's speaker in the sound output, full scale = 1:
/// as on the LC, a guess
const IIE_SPEAKER_GAIN: f32 = 0.5;

/// Period of the 60.15 Hz interrupt of PrimeTime on VIA 1 CA1, in VIA ticks
const TICK60_PERIOD: Ticks = 13024;

/// Wait states, in C16M ticks, of an access to a device on the I/O bus, on top
/// of the bus cycle itself: PrimeTime synchronises the cycle with the I/O bus
/// clock and its termination back with the CPU clock. First fit to BusTiming on
/// a 25 MHz Quadra 610 (IOSB, as no stock LC 475 has been measured): VIA 2 and
/// the ISM read in 12 clocks, the 53C96 in 12 and the ASC in 13.
const IO_BUS_WAITS: Ticks = 5;

/// Extra wait states, in C16M ticks, of an SCC access, for PCLK: the Quadra 610
/// reads it in 17 clocks. The recovery time between accesses isn't modelled.
const SCC_PCLK_WAITS: Ticks = 3;

/// C16M ticks from the VIA 1 tick that an access starts on to the CPU's release:
/// BusTiming holds the CPU 0.76 VIA cycle on a Quadra 610, 0.70 on the LC 475 at
/// 33 MHz
const VIA_RELEASE: Ticks = 15;

/// Clock of the RTxCA and RTxCB pins of the SCC, 3.6864 MHz, which the baud
/// rate generators run from
const SCC_RTXC_FREQUENCY: Ticks = 3_686_400;

/// Bytes of the PrimeTime registers kept
const PRIMETIME_REGS_SIZE: usize = 0x80;

/// RAM soldered on the board, which is bank 0. A SIMM is bank 1.
const BOARD_RAM: usize = 4 * 1024 * 1024;

/// Banks of RAM that MEMCjr decodes, and where each starts at power up: one
/// every 64 MB. The ROM sizes each bank there, one size that is a power of two
/// per bank, then writes the base addresses that make the RAM contiguous.
const RAM_BANKS: usize = 5;
const RAM_BANK_RESET: u16 = 64;

/// Registers of MEMCjr, one every 4 bytes, and the one of RAM bank 0
const MEMCJR_REGS: usize = 16;
const MEMCJR_BANK0: usize = 1;
/// Their values at power up
const MEMCJR_RESET: [u16; MEMCJR_REGS] = [
    // Version and features
    0x420,
    // RAM banks
    0,
    RAM_BANK_RESET,
    2 * RAM_BANK_RESET,
    3 * RAM_BANK_RESET,
    4 * RAM_BANK_RESET,
    // RAM banks 5 to 9, which don't exist
    0xFFF,
    0xFFF,
    0xFFF,
    0xFFF,
    0xFFF,
    // Top of the RAM, in MB
    0x3FF,
    // Configuration
    0x0DF,
    // Refresh interval
    129,
    // Test
    0,
    // Current refresh count, not modelled
    0,
];

/// RAM refresh: every 15.6 us, keeping the RAM busy for 6 clocks
const RAM_REFRESH_PERIOD: Ticks = 390;
const RAM_REFRESH_WAITS: Ticks = 6;

/// RAM decode granularity, and number of such blocks in the RAM space
const RAM_BLOCK_SHIFT: u32 = 20;
const RAM_BLOCKS: usize = 1024;

/// Marks a RAM decode block with nothing in it
const RAM_BLOCK_NONE: u32 = u32::MAX;

/// What answers in a 16MB block of the address space
#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    None,
    Ram,
    /// ROM, also in place of the RAM during the boot overlay
    Rom,
    /// I/O devices, repeating every 256KB
    Io,
    /// Machine identification
    CpuId,
    /// Expansion slot, as NuBus super slot $E and slot $E
    Slot,
    /// Built-in video (MEMCjr), slot $9
    Video,
}

const fn region(overlay: bool, block: usize) -> Region {
    match block {
        0x00..=0x3F if overlay => Region::Rom,
        0x00..=0x3F => Region::Ram,
        0x40..=0x4F => Region::Rom,
        0x50..=0x53 => Region::Io,
        0x5F => Region::CpuId,
        0xE0..=0xEF | 0xFE => Region::Slot,
        0xF9 => Region::Video,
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

/// Offset in the RAM of an address in the RAM space, with the decode of that space in `ram_map`
#[inline(always)]
fn ram_index(ram_map: &[u32], addr: Address) -> Option<usize> {
    let offset = ram_map[((addr >> RAM_BLOCK_SHIFT) as usize) & (RAM_BLOCKS - 1)];
    (offset != RAM_BLOCK_NONE)
        .then(|| offset as usize + (addr as usize & ((1 << RAM_BLOCK_SHIFT) - 1)))
}

/// The machine's RAM, as a device that masters the bus reaches it. It borrows only the fields
/// the DMA operations need, so that the bus can lend it while it ticks its card.
struct Dma<'a> {
    ram: &'a mut [u8],
    ram_map: &'a [u32],
    overlay: bool,
    writes: &'a mut u32,
}

impl DmaRam for Dma<'_> {
    fn ram(&mut self) -> &mut [u8] {
        self.ram
    }

    /// Offset in the RAM of the byte at physical address `addr`, if it is in RAM
    fn ram_offset(&self, addr: Address) -> Option<usize> {
        match MAP[usize::from(self.overlay)][(addr >> 24) as usize] {
            Region::Ram => ram_index(self.ram_map, addr).filter(|&idx| idx < self.ram.len()),
            _ => None,
        }
    }

    /// Those of a single cycle, as `Lc475Bus::memory_waits()` gives them, without the refresh
    fn ram_timing(&self, write: bool) -> (u32, Ticks) {
        let (waits, _) = Lc475Bus::memory_waits(Region::Ram, 0, write).unwrap_or_default();
        (4, waits)
    }
}

impl Dma<'_> {
    /// An outcome with its latency, counted in clocks of the CPU's bus, given in ticks of C16M,
    /// at which the card is ticked
    fn in_c16m(outcome: DmaOutcome) -> DmaOutcome {
        DmaOutcome {
            latency: (outcome.latency * C16M_FREQUENCY).div_ceil(BUS_FREQUENCY),
            ..outcome
        }
    }
}

impl DmaOps for Dma<'_> {
    fn read(&mut self, addr: Address, data: &mut [u8]) -> DmaOutcome {
        Self::in_c16m(dma::read_ram(self, addr, data))
    }

    fn write(&mut self, addr: Address, data: &[u8]) -> DmaOutcome {
        // Counted even when it stops short: what was written until then is in the RAM
        *self.writes = self.writes.wrapping_add(1);
        Self::in_c16m(dma::write_ram(self, addr, data))
    }
}

#[derive(Serialize, Deserialize)]
pub struct Lc475Bus {
    /// Interrupt level, until a tick of the bus or an access to the I/O area
    #[serde(skip)]
    irq: Option<Option<u8>>,

    /// The currently emulated Macintosh model
    model: MacModel,

    rom: Vec<u8>,
    pub(crate) ram: Vec<u8>,

    pub(crate) via1: Via,
    pub(crate) via2: Via2,
    pub(crate) cuda: Cuda,
    /// The only device on the IIC bus of the Cuda (schematic)
    pub(crate) dfac2: Dfac2,
    pub(crate) scc: Scc,
    pub(crate) sound: V8Sound,
    /// C16M ticks into the current sound sample
    sound_clock: Ticks,
    /// VIA ticks into the 60.15 Hz period
    tick60_clock: Ticks,
    mouse_ready: bool,
    pub(crate) swim: Swim,
    /// C16M tick the SWIM can be accessed again
    swim_ready: Ticks,
    pub(crate) scsi: Esp,
    /// A pseudo-DMA access is held off, waiting for DREQ
    scsi_dma_stalled: bool,
    /// Halves of a pseudo-DMA long already moved, while the access is held off
    scsi_dma_done: u32,
    /// Data of a pseudo-DMA read
    scsi_dma_result: u32,
    /// Registers of PrimeTime, which are only stored: they set up the timing of
    /// the 53C96 accesses
    primetime_regs: Vec<u8>,
    /// Upper 6 bits of a 12-bit register, which MEMCjr moves 6 bits at a time:
    /// those of its own registers and of the video
    memcjr_holding: u8,
    /// Registers of MEMCjr, only stored apart from the base of the RAM banks,
    /// in MB in bits 9-0. Bit 10 of a bank is its DRAM addressing mode, which
    /// the ROM sets on a bank whose size isn't a power of two. All memory has
    /// a single mode here, and the timing doesn't follow the configuration.
    memcjr_regs: [u16; MEMCJR_REGS],
    /// Native tick of the next RAM refresh
    next_refresh: Ticks,
    /// Row of the VRAM that was accessed last
    vram_row: Address,
    /// Offset in `ram` of each block of the RAM space, as the banks decode it
    ram_map: Vec<u32>,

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

    /// The expansion slot, a processor-direct slot
    pds: Pds,

    /// Counts the writes the card in the slot made to the RAM by itself, which the memory
    /// views can't see otherwise
    #[serde(skip)]
    dma_writes: u32,

    /// Built-in video
    pub(crate) dafb: Dafb,

    /// Mouse mode
    mouse_mode: MouseMode,
}

impl Lc475Bus {
    /// The devices on the logic board, by the id of their slot on the `Built-in` bus
    pub const BUILT_IN: &[(&str, DeviceModel)] = &[(built_in::VIDEO, DeviceModel::MemcJrVideo)];

    /// Value to return on open bus
    /// Certain applications (e.g. Animation Toolkit) rely on this.
    const OPENBUS: u8 = 0;

    const IO_MASK: Address = 0x3_FFFF;

    /// CPU cycles before a pseudo-DMA access waiting for DREQ ends with a bus
    /// error. The length of this timeout is not documented.
    const SCSI_DMA_TIMEOUT: Ticks = 640;

    #[allow(clippy::too_many_arguments)]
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

        let mut bus = Self {
            irq: None,
            model,

            rom: Vec::from(rom),
            ram: vec![0; ram_size],
            via1: Via::new(model),
            via2: Self::new_via2(model),
            cuda,
            dfac2: Dfac2::default(),
            scc: Scc::new(SCC_RTXC_FREQUENCY),
            swim: Swim::new_swim2(C16M_FREQUENCY),
            swim_ready: 0,
            // MODE pins strapped for a 16-bit DMA bus, as on the Quadra 700
            scsi: Esp::new(true),
            scsi_dma_stalled: false,
            scsi_dma_done: 0,
            scsi_dma_result: 0,
            primetime_regs: vec![0; PRIMETIME_REGS_SIZE],
            memcjr_holding: 0,
            memcjr_regs: MEMCJR_RESET,
            next_refresh: 0,
            vram_row: 0,
            ram_map: vec![RAM_BLOCK_NONE; RAM_BLOCKS],
            sound: V8Sound::new(V8Variant::PrimeTime),
            sound_clock: 0,
            tick60_clock: 0,
            mouse_ready: false,

            rom_mask: rom.len() - 1,

            overlay: true,
            speed: EmulatorSpeed::Accurate,
            native_clock: NativeClock::new(BUS_FREQUENCY),
            vblank_time: Instant::now(),
            vblank_clock: 0,
            progkey_pressed: LatchingEvent::default(),
            pds: Pds::new(C16M_FREQUENCY),
            dma_writes: 0,

            dafb: Dafb::with_config(DeviceModel::MemcJrVideo, &built_in_display(devices)),
            mouse_mode,
        };
        bus.ram_map_update();
        bus.disable_memtest();
        Ok(bus)
    }

    /// First MB of a bank in the RAM space
    fn ram_bank_base(&self, bank: usize) -> usize {
        usize::from(self.memcjr_regs[MEMCJR_BANK0 + bank] & 0x3FF)
    }

    /// Makes the ROM skip its memory test
    ///
    /// This ROM does not look for the warm start signature at $CFC but in the
    /// long just below the memory table that it builds at the top of the RAM.
    /// It programs the banks to be contiguous, in the order of `ram`. The
    /// offset was measured by running the ROM with every RAM size.
    fn disable_memtest(&mut self) {
        let index = self.ram.len() - 0x38;
        info!("Skipping memory test");
        self.ram[index..index + 4].copy_from_slice(&WARM_START_SIGNATURE.1.to_be_bytes());
    }

    /// Size and offset in `ram` of a bank
    fn ram_bank(&self, bank: usize) -> (usize, usize) {
        match bank {
            0 => (self.ram.len().min(BOARD_RAM), 0),
            1 => (self.ram.len().saturating_sub(BOARD_RAM), BOARD_RAM),
            _ => (0, 0),
        }
    }

    /// Rebuilds the decode of the RAM space. An address belongs to the last
    /// bank which starts at or below it, and past the size of the bank nothing
    /// answers.
    fn ram_map_update(&mut self) {
        for block in 0..RAM_BLOCKS {
            let bank = (0..RAM_BANKS)
                .rev()
                .find(|&b| self.ram_bank_base(b) <= block);
            self.ram_map[block] = bank.map_or(RAM_BLOCK_NONE, |bank| {
                let (size, offset) = self.ram_bank(bank);
                let inside = (block - self.ram_bank_base(bank)) << RAM_BLOCK_SHIFT;
                if inside < size {
                    (offset + inside) as u32
                } else {
                    RAM_BLOCK_NONE
                }
            });
        }
    }

    /// Offset in `ram` of an address in the RAM space
    #[inline(always)]
    fn ram_index(&self, addr: Address) -> Option<usize> {
        ram_index(&self.ram_map, addr)
    }

    /// Reinstalls things that can't be serialized and does some updates upon deserialization
    pub fn after_deserialize(&mut self) {
        self.dafb.render().unwrap();

        self.sound.after_deserialize();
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
                (C16M_FREQUENCY / self.sound.sample_period()) as i32,
                AUDIO_CHANNELS as u8,
                AUDIO_BUFFER_SAMPLES as u16,
            )
            .unwrap_or_else(|_| null_audio_sink());
        self.sound.set_sink(sink);

        Ok(())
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

    // RAM and ROM transfers stay within an aligned long word, which is in
    // one RAM page and one bank

    fn ram_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let bytes = self
            .ram_index(addr)
            .and_then(|idx| self.ram.get(idx..idx + len as usize));
        // Nothing there: ignored silently, as the ROM looks for the end of RAM
        let Some(bytes) = bytes else {
            return Some(0);
        };
        Some(bytes.iter().fold(0, |v, &b| (v << 8) | u32::from(b)))
    }

    fn ram_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        if let Some(idx) = self.ram_index(addr)
            && let Some(ram) = self.ram.get_mut(idx..idx + len as usize)
        {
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

    /// The registers below the RAMDAC are 12 bits wide and MEMCjr has 6 bits
    /// to them: the upper ones go through a holding register in its own
    /// registers.
    const fn video_held(addr: Address) -> bool {
        (addr & 0xFF_FFFF) >= 0x80_0000 && (addr & 0xFF_FFFF) < 0x80_0200
    }

    /// The holding register also answers among the video registers
    const fn video_holding(addr: Address) -> bool {
        addr & 0xFF_FEFF == 0x80_007C
    }

    fn video_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        if Self::video_holding(addr) && len == 4 {
            return Some(u32::from(self.memcjr_holding));
        }
        let val = (addr..addr + len).try_fold(0, |v, a| {
            Some((v << 8) | u32::from(self.dafb.read(a & 0xFF_FFFF)?))
        })?;
        if Self::video_held(addr) && len == 4 {
            self.memcjr_holding = ((val >> 6) & 0x3F) as u8;
            return Some(val & 0x3F);
        }
        Some(val)
    }

    fn video_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        if Self::video_holding(addr) && len == 4 {
            self.memcjr_holding = (val & 0x3F) as u8;
            return Some(());
        }
        let val = if Self::video_held(addr) && len == 4 {
            (val & 0x3F) | (u32::from(std::mem::take(&mut self.memcjr_holding)) << 6)
        } else {
            val
        };
        for a in addr..addr + len {
            let val = (val >> (8 * (addr + len - 1 - a))) as Byte;
            self.dafb.write(a & 0xFF_FFFF, val)?;
        }
        Some(())
    }

    /// The I/O devices are reached a byte at a time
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
        match addr & Self::IO_MASK {
            // VIA 1
            0x0000_0000..=0x0000_1FFF => Some(Self::dev_read(addr, self.via1.read(addr))),
            // VIA 2
            0x0000_2000..=0x0000_3FFF => Some(Self::dev_read(addr, self.via2.read(addr))),
            // SCC
            0x0000_C000..=0x0000_DFFF => Some(Self::dev_read(addr, self.scc.read(addr >> 1))),
            // MEMCjr: it drives 6 bits, and a read of a register moves the
            // upper bits to the holding register
            0x0000_E07F => Some(self.memcjr_holding),
            reg @ 0x0000_E000..=0x0000_E03F if reg & 3 == 3 => {
                let reg = self.memcjr_regs[Self::memcjr_reg(addr)];
                self.memcjr_holding = ((reg >> 6) & 0x3F) as u8;
                Some((reg & 0x3F) as u8)
            }
            0x0000_E000..=0x0000_FFFF => Some(0),
            // SCSI (NCR 53C96)
            0x0001_0000..=0x0001_00FF => Some(Self::dev_read(addr, self.scsi.read(addr))),
            // Sound
            0x0001_4000..=0x0001_4FFF => Some(Self::dev_read(addr, self.sound.read(addr & 0xFFF))),
            // PrimeTime registers
            0x0001_8000..=0x0001_9FFF => Some(self.primetime_regs[Self::primetime_reg(addr)]),
            // SWIM
            0x0001_E000..=0x0001_FFFF => Some(Self::dev_read(addr, self.swim.read(addr))),
            _ => None,
        }
    }

    fn io_write_byte(&mut self, addr: Address, val: Byte) -> Option<()> {
        match addr & Self::IO_MASK {
            // VIA 1
            0x0000_0000..=0x0000_1FFF => {
                Self::dev_write(addr, val, self.via1.write(addr, val));
                self.sync_via1_pa();
                Some(())
            }
            // VIA 2
            0x0000_2000..=0x0000_3FFF => Self::dev_write(addr, val, self.via2.write(addr, val)),
            // SCC
            0x0000_C000..=0x0000_DFFF => Self::dev_write(addr, val, self.scc.write(addr >> 1, val)),
            // MEMCjr
            0x0000_E07F => {
                self.memcjr_holding = val & 0x3F;
                Some(())
            }
            reg @ 0x0000_E000..=0x0000_E03F if reg & 3 == 3 => {
                self.memcjr_write(Self::memcjr_reg(addr), val);
                Some(())
            }
            0x0000_E000..=0x0000_FFFF => Some(()),
            // SCSI (NCR 53C96)
            0x0001_0000..=0x0001_00FF => Self::dev_write(addr, val, self.scsi.write(addr, val)),
            // Sound
            0x0001_4000..=0x0001_4FFF => {
                Self::dev_write(addr, val, self.sound.write(addr & 0xFFF, val))
            }
            // PrimeTime registers
            0x0001_8000..=0x0001_9FFF => {
                self.primetime_regs[Self::primetime_reg(addr)] = val;
                Some(())
            }
            // SWIM
            0x0001_E000..=0x0001_FFFF => Self::dev_write(addr, val, self.swim.write(addr, val)),
            _ => None,
        }
    }

    /// Number of a MEMCjr register
    fn memcjr_reg(addr: Address) -> usize {
        ((addr & Self::IO_MASK) as usize - 0xE000) / 4
    }

    /// A write of a MEMCjr register, whose upper bits come from the holding
    /// register
    fn memcjr_write(&mut self, reg: usize, val: Byte) {
        let holding = u16::from(std::mem::take(&mut self.memcjr_holding));
        let val = (holding << 6) | u16::from(val & 0x3F);
        match reg {
            // Bank 0 always starts at 0
            MEMCJR_BANK0 => self.memcjr_regs[reg] = val & !0x3FF,
            // The other RAM banks
            2..=5 => {
                self.memcjr_regs[reg] = val;
                self.ram_map_update();
            }
            // Read only
            0 | 6..=10 | 15 => (),
            _ => self.memcjr_regs[reg] = val,
        }
    }

    /// Index of a PrimeTime register byte: the registers are 16 bits wide, one
    /// every $100 bytes
    fn primetime_reg(addr: Address) -> usize {
        ((addr as usize >> 7) & !1 | (addr as usize & 1)) % PRIMETIME_REGS_SIZE
    }

    /// An access to the I/O area. PrimeTime completes all the cycles here, also
    /// to the 53C96 and the SCC, which it bridges to the I/O bus. MEMCjr is on
    /// the CPU bus.
    fn io_cycle(&mut self, acc: BusAccess<Bus68040>) -> BusResponse {
        self.irq = None;
        match acc.addr & Self::IO_MASK {
            // VIA 1. VIA 2 has no timers, and doesn't take the VIA clock either:
            // its reads take the same time at any spacing.
            0x0000_0000..=0x0000_1FFF => self.via_cycle(acc),
            0x0000_2000..=0x0000_3FFF => self.io_bus_cycle(acc, 0, false),
            // SCC
            0x0000_C000..=0x0000_DFFF => self.io_bus_cycle(acc, SCC_PCLK_WAITS, false),
            // 53C96 pseudo-DMA
            0x0001_0100..=0x0001_0103 => self.scsi_dma_cycle(acc),
            // 53C96, sound, PrimeTime registers
            0x0001_0000..=0x0001_00FF | 0x0001_4000..=0x0001_4FFF | 0x0001_8000..=0x0001_9FFF => {
                self.io_bus_cycle(acc, 0, false)
            }
            // SWIM
            0x0001_E000..=0x0001_FFFF => self.io_bus_cycle(acc, 0, true),
            // MEMCjr, and nothing
            _ => match self.native_clock.device_sync(&acc) {
                DeviceCycle::Stall(n) => BusResponse::Stall(n),
                DeviceCycle::Access(w) => {
                    bus_access_long(acc, w, self, Self::io_read, Self::io_write)
                }
            },
        }
    }

    /// The VIAs are clocked at C16M / 20, 783.36 kHz, and their accesses are
    /// synchronous with that clock: one starts on a VIA tick and the CPU is
    /// released part way through the VIA cycle. Real LC 475: one VIA cycle back
    /// to back.
    fn via_cycle(&mut self, acc: BusAccess<Bus68040>) -> BusResponse {
        match self.native_clock.via_sync(&acc, VIA_RELEASE) {
            DeviceCycle::Stall(n) => BusResponse::Stall(n),
            DeviceCycle::Access(w) => bus_access_long(acc, w, self, Self::io_read, Self::io_write),
        }
    }

    /// An access to a device on the I/O bus: it starts on a C16M tick and
    /// lasts a bus cycle in C16M ticks, plus the IO_BUS_WAITS of PrimeTime
    /// and the device's own `waits`, in C16M ticks. The SWIM accesses are held
    /// as far apart as the ISM needs (Swim::ism_recovery()) and, when
    /// overclocking, as Swim::hold16() needs.
    fn io_bus_cycle(&mut self, acc: BusAccess<Bus68040>, waits: Ticks, swim: bool) -> BusResponse {
        let w = match self.native_clock.device16_sync(&acc) {
            DeviceCycle::Stall(n) => return BusResponse::Stall(n),
            DeviceCycle::Access(w) => w,
        };
        let now = self.native_clock.c16m_ticks();
        if swim {
            let hold = self.swim_hold(now);
            if hold > 0 {
                return BusResponse::Stall(self.native_clock.scale_dev16_waits(0, hold));
            }
            self.record_swim_access(now);
        }
        let w = self.native_clock.scale_dev16_waits(w, IO_BUS_WAITS + waits);
        let response = bus_access_long(acc, w, self, Self::io_read, Self::io_write);
        if swim {
            // The ISM's recovery follows the access that switches the SWIM to it too
            self.swim_ready = self.swim_ready.max(now + self.swim.ism_recovery());
        }
        response
    }

    /// C16M ticks a SWIM access presented at `now` has to be held back for,
    /// called after device16_sync(): the ISM's recovery (Swim::ism_recovery(),
    /// with FCLK taken as C16M), or when overclocking what Swim::hold16() needs
    fn swim_hold(&self, now: Ticks) -> Ticks {
        self.swim_ready
            .saturating_sub(now)
            .max(self.swim.hold16(&self.native_clock))
    }

    /// Records a SWIM access that goes ahead at `now`, for swim_hold()
    fn record_swim_access(&mut self, now: Ticks) {
        self.swim_ready = now + self.swim.ism_recovery();
        self.swim.record_access16(&self.native_clock);
    }

    /// An access to the expansion slot, on the I/O bus: the slot isn't
    /// connected to the CPU (Developer Note), and its cards are at most 16 bits
    /// wide unless they say otherwise (16MASTER is for bus masters). PrimeTime
    /// makes up to two cycles of a long word.
    fn slot_cycle(&mut self, acc: BusAccess<Bus68040>) -> BusResponse {
        let w = match self.native_clock.device16_sync(&acc) {
            DeviceCycle::Stall(n) => return BusResponse::Stall(n),
            DeviceCycle::Access(w) => w,
        };
        let waits = self.slot_waits(&acc).max(IO_BUS_WAITS);
        let w = self.native_clock.scale_dev16_waits(w, waits);
        bus_access_long(acc, w, self, Self::slot_read, Self::slot_write)
    }

    /// Wait states, in C16M ticks, that the card in the slot asks for, for the
    /// one or two cycles that PrimeTime makes of an access
    fn slot_waits(&self, acc: &BusAccess<Bus68040>) -> Ticks {
        let end = acc.addr + acc.size.min(4 - (acc.addr & 3));
        let mut ns = 0;
        let mut a = acc.addr;
        while a < end {
            let step = (2 - (a & 1)).min(end - a);
            ns += self.pds.access_time(a, step, self.slot_map32(), acc.write);
            a += step;
        }
        (ns * C16M_FREQUENCY)
            .div_ceil(1_000_000_000)
            .saturating_sub(Bus68040::CYCLE)
    }

    fn slot_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let mut val = 0;
        let mut a = addr;
        while a < addr + len {
            // Up to the next 16-bit boundary or the end of the access
            let step = (2 - (a & 1)).min(addr + len - a);
            val = (val << (8 * step)) | self.slot_port_read(a, step)?;
            a += step;
        }
        Some(val)
    }

    fn slot_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let mut a = addr;
        while a < addr + len {
            let step = (2 - (a & 1)).min(addr + len - a);
            let shift = 8 * (addr + len - a - step);
            let part = (val >> shift) & ((1 << (8 * step)) - 1);
            self.slot_port_write(a, step, part)?;
            a += step;
        }
        Some(())
    }

    /// One cycle of a card, at the address on the CPU's bus: without a card
    /// nothing answers, which is a bus error, as the Slot Manager expects.
    fn slot_port_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        self.pds.read(addr, len, self.slot_map32())
    }

    fn slot_port_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        self.pds.write(addr, len, self.slot_map32(), val)
    }

    /// The level of the slot's /FC3 line, which says the memory map to a
    /// card. It is VIA 2 PB3 (Guide to the Macintosh Family Hardware), which
    /// software sets: the 68040 puts 32-bit addresses on its bus in both maps.
    fn slot_map32(&self) -> bool {
        self.via2.pb().vfc3()
    }

    /// SLOTE_IRQ from a card (schematic: its own pin on PrimeTime)
    ///
    /// The slot interrupts are VIA 2 port A inputs, active low, summed up in
    /// the CA1 flag, which raises level 2. The ROM's handler ($4088BC56) clears
    /// that flag, then scans bits 0-6, and its table ($40806F14) gives the slots:
    /// bits 0-5 are slots $9-$E and bit 6 is slot 0, the built-in video. Only bits
    /// 5 and 6 exist on this board. A machine with NuBus would wire its slots to
    /// the bits below 5 the same way, each also feeding CA1. The Developer Note
    /// confirms bit 5 for /SLOTIRQ. Nothing interrupts through this yet, so
    /// whether CA1 follows the line or latches is untested on the real thing.
    fn slot_irq(&self) -> bool {
        self.pds.irqs() & 1 != 0
    }

    /// A pseudo-DMA access to the 53C96. PrimeTime holds the cycle off until
    /// DREQ, then makes one cycle of the 16-bit DMA bus for a word, on D31-D16,
    /// and two for a long, high half first (MAME; no real hardware data). A
    /// long is one bus transfer for the 68040, so a hold-off between the halves
    /// is PrimeTime's too: when the second half isn't there yet, the first was
    /// already moved and only the second is waited for.
    fn scsi_dma_cycle(&mut self, acc: BusAccess<Bus68040>) -> BusResponse {
        let w = match self.native_clock.device_sync(&acc) {
            DeviceCycle::Stall(n) => return BusResponse::Stall(n),
            DeviceCycle::Access(w) => w,
        };
        let halves = if acc.size == 4 { 2 } else { 1 };
        while self.scsi_dma_done < halves {
            if !self.scsi.get_drq() {
                if !self.scsi_dma_stalled {
                    self.scsi_dma_stalled = true;
                    return BusResponse::Stall(Self::SCSI_DMA_TIMEOUT);
                }
                self.scsi_dma_stalled = false;
                self.scsi_dma_done = 0;
                esp_check!(
                    "pseudo-DMA {} at {:08X} size {} timed out: {}",
                    if acc.write { "write" } else { "read" },
                    acc.addr,
                    acc.size,
                    self.scsi.dbg()
                );
                return BusResponse::BusError;
            }
            self.scsi_dma_stalled = false;
            self.scsi_dma_check(&acc);
            self.scsi_dma_transfer(acc.write, acc.data, acc.size);
            self.scsi_dma_done += 1;
        }
        self.scsi_dma_done = 0;
        bus_access_long(acc, w, self, Self::scsi_dma_read, Self::ignore_write)
    }

    /// Warns of the accesses the model only guesses at: +2 and +3, and bytes, as
    /// a cycle of the DMA bus moves two unless only one is left. MAME doesn't take
    /// byte reads or anything at +2.
    fn scsi_dma_check(&self, acc: &BusAccess<Bus68040>) {
        let left = if acc.write {
            self.scsi.tc() as usize
        } else {
            self.scsi.fifo_len()
        };
        if acc.addr & 2 != 0 || (acc.size == 1 && left >= 2) {
            esp_check!(
                "pseudo-DMA {} at {:08X} size {}: {}",
                if acc.write { "write" } else { "read" },
                acc.addr,
                acc.size,
                self.scsi.dbg()
            );
        }
    }

    /// One cycle of the DMA bus. A word or a read is on the upper half of the
    /// long data bus, the second half of a long on the lower one; a byte write
    /// is on both lanes, as the CPU replicates it.
    fn scsi_dma_transfer(&mut self, write: bool, data: u32, size: u32) {
        let second = self.scsi_dma_done == 1;
        if write {
            let half = if second {
                data
            } else {
                data >> (8 * (size.saturating_sub(2)))
            };
            let bytes = if size == 1 {
                [data as u8; 2]
            } else {
                [(half >> 8) as u8, half as u8]
            };
            self.scsi.dack_write(bytes);
        } else {
            let [b0, b1] = self.scsi.dack_read();
            let half = u32::from(u16::from_be_bytes([b0, b1]));
            self.scsi_dma_result = if second {
                (self.scsi_dma_result & 0xFFFF_0000) | half
            } else {
                // Not in a manual: NetBSD's esp.c, from real machines it doesn't
                // name, has word reads in a loop alternate data and ones: the
                // word at +2 handshakes too and reads $FFFF.
                (half << 16) | 0xFFFF
            };
        }
    }

    fn scsi_dma_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let shift = 8 * (4 - (addr & 3) - len);
        let mask = if len == 4 { !0 } else { (1 << (8 * len)) - 1 };
        Some((self.scsi_dma_result >> shift) & mask)
    }

    /// VIA 2 at power-up. PrimeTime has no VIA ID pins on it, and its timers
    /// don't run: this bus doesn't tick them.
    fn new_via2(model: MacModel) -> Via2 {
        Via2::new(model)
    }

    /// Syncs the devices driven by the VIA1 port A pins
    fn sync_via1_pa(&mut self) {
        self.swim.sel = self.via1.pa().headsel();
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
            bus_id::BUILT_IN => Some(self),
            bus_id::PDS_LC => Some(&mut self.pds),
            _ => None,
        }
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

impl Lc475Bus {
    /// Wait states of the memories on the CPU bus (RAM and ROM, VRAM behind
    /// MEMCjr): for a single cycle or the first long word of a burst, and for
    /// each further long word of a burst. None for the other targets, which
    /// don't take bursts. These are the times for 25 MHz: RAM 5-2-2-2 reading and
    /// 4-2-2-2 writing, ROM 5, the screen in its current row 4-3-3-3 and
    /// 3-2-2-2, which are the same at 33 MHz, as measured. Real writes are
    /// posted, which the bus can't express: only their period is right.
    fn memory_waits(region: Region, addr: Address, write: bool) -> Option<(Ticks, Ticks)> {
        match region {
            Region::Ram => Some((3, 1)),
            Region::Rom => Some((3, 3)),
            Region::Video if (addr & 0xFF_FFFF) < 0x20_0000 => Some((2, if write { 1 } else { 2 })),
            _ => None,
        }
    }
}

impl Lc475Bus {
    /// Catches up with the RAM refreshes, nearly always a single one. Returns
    /// how long an access at this time waits for the last.
    #[cold]
    fn ram_refresh(&mut self, now: Ticks) -> Ticks {
        let late = (now - self.next_refresh) % RAM_REFRESH_PERIOD;
        self.next_refresh = now - late + RAM_REFRESH_PERIOD;
        RAM_REFRESH_WAITS.saturating_sub(late)
    }

    /// Further wait states of an access to the VRAM which opens another row.
    /// A row is 1 KB. Each of the two banks really has its own, and the screen
    /// refresh transfers close them too.
    fn vram_row_waits(&mut self, addr: Address) -> Ticks {
        let row = (addr & 0xFF_FFFF) >> 10;
        if std::mem::replace(&mut self.vram_row, row) == row {
            0
        } else {
            3
        }
    }
}

/// The machine is its `Built-in` bus: a built-in device is one of its fields
impl BusOps for Lc475Bus {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        match slot {
            built_in::VIDEO => Some(&mut self.dafb),
            _ => None,
        }
    }
}

impl Bus<Address, Byte> for Lc475Bus {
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
        let memory = Self::memory_waits(region, acc.addr, acc.write);
        let waits = match memory {
            Some((_, next)) if acc.burst && acc.addr & 0xF != 0 => next,
            Some((first, _)) if matches!(region, Region::Video) => {
                first + self.vram_row_waits(acc.addr)
            }
            Some((first, _)) => first,
            None => 0,
        };

        let mut resp = match region {
            // Everything but RAM and ROM sees the devices up to date, as they are ticked
            Region::CpuId | Region::Video if acc.pending > 0 => BusResponse::Stall(0),
            Region::Ram => {
                let now = self.native_clock.native_ticks() + acc.pending;
                let waits = waits
                    + if now >= self.next_refresh {
                        self.ram_refresh(now)
                    } else {
                        0
                    };
                bus_access_long(acc, waits, self, Self::ram_read, Self::ram_write)
            }
            Region::Rom => bus_access_long(acc, waits, self, Self::rom_read, Self::ignore_write),
            Region::Io => self.io_cycle(acc),
            Region::CpuId => bus_access_long(acc, 0, self, Self::cpu_id_read, Self::ignore_write),
            Region::Slot => self.slot_cycle(acc),
            Region::Video => bus_access_long(acc, waits, self, Self::video_read, Self::video_write),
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
            self.disable_memtest();
            // The Cuda also goes through its start
            self.cuda.reset();
            self.dfac2.reset();
        }
        self.pds.reset(hard);

        self.via1.reset();
        self.via1 = Via::new(self.model);
        self.swim.reset();
        self.scc = Scc::new(SCC_RTXC_FREQUENCY);
        self.via2 = Self::new_via2(self.model);
        self.dafb.reset();
        self.sound.reset();
        self.scsi.reset();
        self.scsi_dma_stalled = false;
        self.scsi_dma_done = 0;
        self.primetime_regs.fill(0);
        self.memcjr_holding = 0;
        self.memcjr_regs = MEMCJR_RESET;
        self.vram_row = 0;
        self.ram_map_update();

        self.mouse_ready = false;
        self.overlay = true;
        self.sync_via1_pa();
        Ok(false)
    }

    fn localtalk_poll_needed(&self) -> bool {
        self.scc.localtalk_poll_needed(SccCh::B)
    }

    fn take_reset_request(&mut self) -> bool {
        self.cuda.take_reset_request()
    }
}

impl Tickable for Lc475Bus {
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
        let c16m_start = self.native_clock.c16m_ticks();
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
                // TIP is on PB5, TACK on PB4, both active low
                self.cuda
                    .tick(1, !pb.sys_ses(), !pb.via_full(), &mut self.dfac2, |b| {
                        via.shift_sr(b)
                    });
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

        // Sound. The interrupt output is active low on VIA 2 CB1.
        self.via2.set_line(ViaLine::CB1, (!self.sound.irq()).into());

        let c16m_ticks = self.native_clock.c16m_ticks() - c16m_start;
        self.sound_clock += c16m_ticks;
        while self.sound_clock >= self.sound.sample_period() {
            self.sound_clock -= self.sound.sample_period();
            // The SNDOUT line of the slot, which has the Apple IIe Card's
            // speaker, is mixed in after the DFAC II
            let speaker = self.pds.sound_pin_value() * IIE_SPEAKER_GAIN;
            self.sound
                .tick(self.speed == EmulatorSpeed::Accurate, speaker)?;
        }

        self.dafb.tick(native_ticks, ctx)?;
        let video_irq = self.dafb.get_irq();
        let slot_irq = self.slot_irq();
        self.via2.a_in.set_v2irqvideo(!video_irq);
        self.via2.a_in.set_v2irq6(!slot_irq);

        self.scsi.tick(native_ticks, ctx)?;

        // The flags of the slots and of the 53C96 latch the falling edge of
        // their active low line, as measured on a real LC 475: an IFR write
        // drops them while the line is still low, and the flag of the 53C96
        // stays set after its interrupt drops (MAME has them follow the line).
        self.via2
            .set_line(ViaLine::CA1, (!(video_irq || slot_irq)).into());
        self.via2
            .set_line(ViaLine::CB2, (!self.scsi.get_irq()).into());

        // The flag of DREQ follows the level of its line: the ROM polls it in
        // the IFR to know when the 53C96 wants a pseudo-DMA access. Not
        // measured.
        if self.scsi.get_drq() {
            self.via2.set_irq(IRQ_CA2);
        } else {
            self.via2.clear_irq(IRQ_CA2);
        }

        // The card in the slot is ticked at C16M. It may master the bus, with
        // the DMA operations.
        let mut dma = Dma {
            ram: &mut self.ram,
            ram_map: &self.ram_map,
            overlay: self.overlay,
            writes: &mut self.dma_writes,
        };
        self.pds.tick(c16m_ticks, ctx, &mut dma)?;

        // The SWIM is on the I/O bus, clocked by C16M
        self.swim.tick(c16m_ticks, ())?;

        Ok(1)
    }
}

impl Lc475Bus {
    fn compute_irq(&mut self) -> Option<u8> {
        if self.progkey_pressed.get_clear() {
            return Some(7);
        }

        if self.scc.get_irq() {
            return Some(4);
        }
        if self.via2.irq() {
            return Some(2);
        }
        if self.via1.irq() {
            return Some(1);
        }

        None
    }
}

impl IrqSource for Lc475Bus {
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

impl InspectableBus<Address, Byte> for Lc475Bus {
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
        const BLOCK: Address = 1 << RAM_BLOCK_SHIFT;
        let offset = match MAP[usize::from(self.overlay)][(addr >> 24) as usize] {
            Region::Ram => self.ram_index(addr).filter(|&idx| idx < self.ram.len()),
            _ => None,
        };
        if let Some(idx) = offset {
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
        self.ram_map.iter().fold(
            (self.dma_writes << 1) | u32::from(self.overlay),
            |h, &block| h.wrapping_mul(31).wrapping_add(block),
        )
    }
}

impl Debuggable for Lc475Bus {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::dbgprop_nest;
        use crate::debuggable::*;

        vec![
            dbgprop_nest!("Cuda", self.cuda),
            dbgprop_nest!("DFAC II", self.dfac2),
            dbgprop_nest!("Sound", self.sound),
            dbgprop_nest!("SCSI controller (NCR 53C96)", self.scsi),
            dbgprop_nest!("SWIM", self.swim),
            dbgprop_nest!("VIA 1 (SY6522)", self.via1),
            dbgprop_nest!("VIA 2 (SY6522)", self.via2),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::MadeDevice;
    use crate::mac::maclc::pds_iie::{DECL_ROM, PdsIIeCard};

    fn bus() -> Lc475Bus {
        let rom = vec![0; 1024 * 1024];
        let machine = MachineConfig {
            ram_size: Some(4 * 1024 * 1024),
            mouse_mode: MouseMode::Disabled,
            ..MachineConfig::new(&rom, MacModel::LC475)
        };
        Lc475Bus::new(&machine, &[]).unwrap()
    }

    /// VIA 2 PB3 drives /FC3, which selects what the Apple IIe Card shows:
    /// its declaration ROM, or its registers where A23-A20 = $E. Measured on
    /// a real LC 475.
    #[test]
    fn iie_card_follows_fc3() {
        let mut bus = bus();
        let card = Box::new(PdsIIeCard::new());
        bus.pds.attach("0", MadeDevice::Pds(card)).unwrap();
        // All of port B is outputs, as the Mac ROM sets it
        bus.io_write_byte(0x5000_2400, 0xFF);

        bus.io_write_byte(0x5000_2000, 1 << 3);
        // The declaration ROM ends at the top of the slot
        assert_eq!(
            bus.slot_read(0xFEFF_FFFF, 1),
            Some(u32::from(DECL_ROM[127]))
        );
        assert_eq!(bus.slot_write(0xFEE0_0000, 2, 0), Some(()));

        bus.io_write_byte(0x5000_2000, 0);
        assert_eq!(bus.slot_read(0xFEE0_0001, 1), Some(0));
        assert_eq!(bus.slot_read(0xFEE0_0014, 1), None);
        assert_eq!(bus.slot_read(0xFEFF_FFFF, 1), None);
    }

    #[test]
    fn empty_slot_is_a_bus_error() {
        let mut bus = bus();
        assert_eq!(bus.slot_read(0xFEFF_FFFC, 4), None);
        assert_eq!(bus.slot_write(0xFEE0_0000, 2, 0), None);
        assert!(matches!(MAP[0][0xFE], Region::Slot));
        assert!(matches!(MAP[0][0xE0], Region::Slot));
        assert!(matches!(MAP[0][0xFD], Region::None));
    }

    /// The ROM sizes one bank that's a power of two at a time, at the power
    /// up bases, then moves them together
    #[test]
    fn ram_banks() {
        let rom = vec![0; 1024 * 1024];
        let machine = MachineConfig {
            ram_size: Some(12 * 1024 * 1024),
            mouse_mode: MouseMode::Disabled,
            ..MachineConfig::new(&rom, MacModel::LC475)
        };
        let mut bus = Lc475Bus::new(&machine, &[]).unwrap();
        assert_eq!(bus.ram_index(0x003F_FFFF), Some(0x3F_FFFF));
        assert_eq!(bus.ram_index(0x0040_0000), None);
        assert_eq!(bus.ram_index(0x0400_0000), Some(0x40_0000));
        assert_eq!(bus.ram_index(0x047F_FFFF), Some(0xBF_FFFF));
        assert_eq!(bus.ram_index(0x0480_0000), None);

        // Bank 1 at 4 MB, through the holding register. The others at the top.
        bus.io_write_byte(0x5000_E07F, 0);
        bus.io_write_byte(0x5000_E00B, 4);
        for reg in [0xE00F, 0xE013, 0xE017] {
            bus.io_write_byte(0x5000_E07F, 0);
            bus.io_write_byte(0x5000_0000 + reg, 12);
        }
        assert_eq!(bus.ram_index(0x0040_0000), Some(0x40_0000));
        assert_eq!(bus.ram_index(0x00BF_FFFF), Some(0xBF_FFFF));
        assert_eq!(bus.ram_index(0x00C0_0000), None);
    }

    #[test]
    fn memcjr_registers() {
        let mut bus = bus();
        // Refresh interval, through the holding register, also at the video
        bus.io_write_byte(0x5000_E07F, 0x05);
        bus.io_write_byte(0x5000_E037, 0x2B);
        assert_eq!(bus.io_read_byte(0x5000_E037), Some(0x2B));
        assert_eq!(bus.video_read(0xF980_007C, 4), Some(0x05));
        assert_eq!(bus.video_read(0xF980_017C, 4), Some(0x05));

        // Read only: the version, a bank that doesn't exist
        for reg in [0xE003, 0xE01B] {
            let old = bus.io_read_byte(0x5000_0000 + reg);
            bus.io_write_byte(0x5000_0000 + reg, 0x11);
            assert_eq!(bus.io_read_byte(0x5000_0000 + reg), old);
        }
        assert_eq!(bus.io_read_byte(0x5000_E01B), Some(0x3F));

        // Bank 0 keeps its base and takes the addressing mode
        bus.io_write_byte(0x5000_E07F, 0x10);
        bus.io_write_byte(0x5000_E007, 0x3F);
        assert_eq!(bus.io_read_byte(0x5000_E007), Some(0));
        assert_eq!(bus.io_read_byte(0x5000_E07F), Some(0x10));
    }

    /// A card in the slot reads and writes the RAM by itself at its tick
    #[test]
    fn a_card_masters_the_bus() {
        use crate::mac::pds::tests::{DmaCard, PATTERN};

        const FROM: Address = 0x1000;
        const TO: Address = 0x2000;

        let mut bus = bus();
        let card = Box::new(DmaCard {
            from: FROM,
            to: TO,
            not_ram: 0x4000_0000,
        });
        bus.pds.attach("0", MadeDevice::Pds(card)).unwrap();
        // The RAM is at its addresses once the boot overlay is off
        bus.overlay = false;
        let from = bus.ram_index(FROM).unwrap();
        let to = bus.ram_index(TO).unwrap();
        bus.ram[from..from + PATTERN.len()].copy_from_slice(&PATTERN);
        let generation = bus.inspect_generation();

        bus.tick(1, ()).unwrap();
        assert_eq!(bus.ram[to..to + PATTERN.len()], PATTERN);
        // The memory views are told of a write that the CPU didn't make
        assert_ne!(bus.inspect_generation(), generation);
    }

    /// The interrupt line of a card is the slot interrupt of slot $E, in VIA 2
    #[test]
    fn a_card_interrupts_through_via2() {
        use crate::mac::pds::tests::IrqCard;

        let mut bus = bus();
        let card = |irqs| MadeDevice::Pds(Box::new(IrqCard { irqs }));
        bus.pds.attach("0", card(0)).unwrap();
        bus.tick(1, ()).unwrap();
        assert!(bus.via2.a_in.v2irq6());

        bus.pds.detach("0").unwrap();
        bus.pds.attach("0", card(1)).unwrap();
        bus.tick(1, ()).unwrap();
        assert!(!bus.via2.a_in.v2irq6());
    }
}
