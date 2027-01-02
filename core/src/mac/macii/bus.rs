use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::via2::Via2;
use crate::bus::access::{Bus68020, BusAccess, BusResponse, bus_access_byte, bus_access_long};
use crate::bus::native_clock::{C16M_PER_VIA, DeviceCycle, NativeClock, WaitTicks};
use crate::bus::{
    Address, Bus, BusMember, InspectRun, InspectableBus, IrqSource, inspect_read_bytes,
};
use crate::cpu_m68k::M68020;
use crate::debuggable::Debuggable;
use crate::devices::{
    BusOps, DeviceConfig, DeviceModel, DeviceOps, built_in, built_in_config, bus_id,
};
use crate::emulator::comm::EmulatorSpeed;
use crate::emulator::{EmuContext, MachineConfig, MouseMode};
use crate::keymap::KeyEvent;
use crate::mac::adb::{AdbEvent, AdbKeyboard, AdbMouse};
use crate::mac::dma::{self, DmaOps, DmaOutcome, DmaRam, NubusDma};
use crate::mac::nubus::Nubus;
use crate::mac::nubus::se30video::SE30Video;
use crate::mac::pds::Pds;
use crate::mac::rtc::Rtc;
use crate::mac::scc::{RTXC_FREQUENCY, Scc, SccCh};
use crate::mac::scsi::bus::ScsiBus;
use crate::mac::scsi::controller::ScsiController;
use crate::mac::sound::asc::Asc;
use crate::mac::swim::Swim;
use crate::mac::via::Via;
use crate::mac::via_common::{LineState, ViaLine};
use crate::mac::{AbsoluteMouse, MacModel, WARM_START_SIGNATURE};
use crate::renderer::{AUDIO_BUFFER_SAMPLES, AUDIO_CHANNELS, AudioProvider, null_audio_sink};
use crate::tickable::{Tickable, Ticks};
use crate::types::{Byte, LatchingEvent, MouseEvent};

use anyhow::Result;
use log::*;
use num_traits::ToBytes;
use serde::{Deserialize, Serialize};

/// Frequency of the bus of the real hardware, without overclocking: C16M,
/// which the CPU runs at
const BUS_FREQUENCY: Ticks = 15_667_200;

/// Frequency of the master clock (C16M) the VIA clock is derived from
const C16M_FREQUENCY: Ticks = 15_667_200;

/// Wait states of a NuBus transaction, approximate: the 10 MHz NuBus and
/// the crossing between its clock and the CPU's add up to about 7 clocks
const NUBUS_WAITS: Ticks = 4;

/// Time the SCC needs between accesses (2.2us)
const SCC_RECOVERY: Ticks = BUS_FREQUENCY * 22 / 10_000_000;

struct RamConfig {
    size: usize,
    expected_sz: u8,
    mirror: bool,
}

const RAMSZ_256K: u8 = 0;
const RAMSZ_1M: u8 = 1;
const RAMSZ_4M: u8 = 2;
const RAMSZ_16M: u8 = 3;

/// What answers in a 16MB block of the address space
#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    None,
    Ram,
    Rom,
    /// ROM in place of the RAM during the boot overlay
    RomOverlay,
    /// I/O devices, repeating every 128KB
    Io,
    /// Test software region / extension ROM
    ExtRom,
    /// NuBus super slots
    SuperSlot,
    /// NuBus standard slots $9-$E
    Slot,
}

/// Offset in a RAM of `ram_len` bytes of the byte at physical address `addr`, if it is in RAM
fn ram_offset(overlay: bool, ram_mask: usize, ram_len: usize, addr: Address) -> Option<usize> {
    let idx = addr as usize & ram_mask;
    (MAP[usize::from(overlay)][(addr >> 24) as usize] == Region::Ram && idx < ram_len)
        .then_some(idx)
}

/// The machine's RAM, as a device that masters the bus reaches it. It borrows only the fields
/// the DMA operations need, so that the bus can lend it while it ticks its cards.
struct Dma<'a> {
    ram: &'a mut [u8],
    ram_mask: usize,
    overlay: bool,
    /// The wait states of an access to the RAM, as `MacIIBus::mem_waits()` gives them
    ram_waits: Ticks,
    writes: &'a mut u32,
}

impl DmaRam for Dma<'_> {
    fn ram(&mut self) -> &mut [u8] {
        self.ram
    }

    fn ram_offset(&self, addr: Address) -> Option<usize> {
        ram_offset(self.overlay, self.ram_mask, self.ram.len(), addr)
    }

    fn ram_timing(&self, _write: bool) -> (u32, Ticks) {
        (4, self.ram_waits)
    }
}

impl DmaOps for Dma<'_> {
    fn read(&mut self, addr: Address, data: &mut [u8]) -> DmaOutcome {
        dma::read_ram(self, addr, data)
    }

    fn write(&mut self, addr: Address, data: &[u8]) -> DmaOutcome {
        // Counted even when it stops short: what was written until then is in the RAM
        *self.writes = self.writes.wrapping_add(1);
        dma::write_ram(self, addr, data)
    }
}

const fn region(overlay: bool, block: usize) -> Region {
    match block {
        0x00..=0x4F if overlay => Region::RomOverlay,
        0x00..=0x3F => Region::Ram,
        0x40..=0x4F => Region::Rom,
        0x50 => Region::Io,
        // In the undecoded $51000000-$5FFFFFFF on the real thing
        0x58..=0x5F => Region::ExtRom,
        0x60..=0xEF => Region::SuperSlot,
        0xF9..=0xFE => Region::Slot,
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

#[derive(Serialize, Deserialize)]
pub struct MacIIBus {
    /// The currently emulated Macintosh model
    model: MacModel,

    rom: Vec<u8>,
    extension_rom: Vec<u8>,
    pub(crate) ram: Vec<u8>,

    pub(crate) via1: Via,
    pub(crate) via2: Via2,
    pub(crate) scc: Scc,
    pub(crate) asc: Asc,
    /// Native time the SCC can be accessed again
    scc_ready: Ticks,
    asc_clock: Ticks,
    mouse_ready: bool,
    pub(crate) swim: Swim,
    pub(crate) scsi: ScsiController,

    ram_mask: usize,
    ram_mirror: bool,
    ram_expected_ramsiz: u8,
    rom_mask: usize,

    overlay: bool,
    /// The Mac II has an AMU for the 24-bit addresses, unless a 68851 takes its place
    amu: bool,
    amu_active: bool,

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

    /// NuBus cards (base address: $9)
    nubus: Nubus,

    /// Counts the writes devices made to the RAM by themselves, which the memory views can't
    /// see otherwise
    #[serde(skip)]
    dma_writes: u32,

    /// The SE/30's video, which answers in slot $E like a card but is
    /// hard-wired
    se30_video: Option<SE30Video>,

    /// The processor-direct slot of the SE/30, the 68030 Direct Slot, with its pseudo-slots
    /// $9, $A and $B
    pds: Pds,

    /// Mouse mode
    mouse_mode: MouseMode,
}

impl MacIIBus {
    /// The devices on the logic board of an SE/30, by the id of their slot on the `Built-in`
    /// bus. The Macintosh IIs have none.
    pub const BUILT_IN_SE30: &[(&str, DeviceModel)] = &[(built_in::VIDEO, DeviceModel::SE30Video)];

    /// RAM configuration properties
    const RAM_CONFIG: [RamConfig; 8] = [
        RamConfig {
            #[allow(clippy::identity_op)]
            size: 1 * 1024 * 1024,
            expected_sz: RAMSZ_256K,
            mirror: false,
        },
        RamConfig {
            size: 2 * 1024 * 1024,
            expected_sz: RAMSZ_256K,
            mirror: true,
        },
        RamConfig {
            size: 4 * 1024 * 1024,
            expected_sz: RAMSZ_1M,
            mirror: false,
        },
        RamConfig {
            size: 8 * 1024 * 1024,
            expected_sz: RAMSZ_1M,
            mirror: true,
        },
        RamConfig {
            size: 16 * 1024 * 1024,
            expected_sz: RAMSZ_4M,
            mirror: false,
        },
        RamConfig {
            size: 32 * 1024 * 1024,
            expected_sz: RAMSZ_4M,
            mirror: true,
        },
        RamConfig {
            // Doesn't work on MacII? Works on IIsi
            size: 64 * 1024 * 1024,
            expected_sz: RAMSZ_16M,
            mirror: false,
        },
        RamConfig {
            size: 128 * 1024 * 1024,
            expected_sz: RAMSZ_16M,
            mirror: true,
        },
    ];

    /// Value to return on open bus
    /// Certain applications (e.g. Animation Toolkit) rely on this.
    const OPENBUS: u8 = 0;

    /// The logic board of a machine, with its built-in devices and nothing in its slots.
    /// `devices` is the list of device configs of the machine: it has what was chosen for a
    /// built-in device, which is the ROM file of the video on an SE/30.
    pub fn new(machine: &MachineConfig, devices: &[DeviceConfig]) -> Result<Self> {
        let &MachineConfig {
            model,
            rom,
            extension_rom,
            ram_size,
            mouse_mode,
            pmmu_enabled,
            ..
        } = machine;
        // A Macintosh II has an AMU, unless a 68851 takes its place
        let amu = matches!(model, MacModel::MacII | MacModel::MacIIFDHD) && !pmmu_enabled;
        let cards = Nubus::new(BUS_FREQUENCY, model.nubus_slots());
        let se30_video = if model == MacModel::SE30 {
            let config = built_in_config(devices, built_in::VIDEO);
            Some(SE30Video::with_config(config)?)
        } else {
            None
        };
        let ram_size = ram_size.unwrap_or_else(|| model.ram_size_default());
        let ram_config = Self::RAM_CONFIG
            .iter()
            .find(|c| c.size == ram_size)
            .unwrap_or_else(|| panic!("Unsupported RAM size: {}", ram_size));

        if extension_rom.is_some() {
            log::info!("Extension ROM present");
        }

        let mut bus = Self {
            model,

            rom: Vec::from(rom),
            extension_rom: extension_rom.map(Vec::from).unwrap_or_default(),
            ram: vec![0; ram_size],
            via1: Via::new(model),
            via2: Via2::new(model),
            scc_ready: 0,
            scc: Scc::new(RTXC_FREQUENCY),
            swim: Swim::new(model.fdd_hd(), BUS_FREQUENCY),
            scsi: ScsiController::new(),
            asc: {
                let asc = Asc::default();
                if model.asc_swapped_outputs() {
                    asc.with_swapped_outputs()
                } else {
                    asc
                }
            },
            asc_clock: 0,
            mouse_ready: false,

            ram_mask: usize::MAX,
            ram_mirror: ram_config.mirror,
            ram_expected_ramsiz: ram_config.expected_sz,
            rom_mask: rom.len() - 1,

            overlay: true,
            amu,
            amu_active: false,
            speed: EmulatorSpeed::Accurate,
            native_clock: NativeClock::new(BUS_FREQUENCY),
            //last_audiosample: 0,
            vblank_time: Instant::now(),
            vblank_clock: 0,
            //vpa_sync: false,
            progkey_pressed: LatchingEvent::default(),

            nubus: cards,
            dma_writes: 0,
            se30_video,
            pds: Pds::new(BUS_FREQUENCY),
            mouse_mode,
        };

        bus.disable_memtest();

        // Initialize ADB devices
        bus.via1.adb.add_device(AdbMouse::new());
        bus.via1.adb.add_device(AdbKeyboard::new());

        Ok(bus)
    }

    /// Reinstalls things that can't be serialized and does some updates upon deserialization
    pub fn after_deserialize(&mut self) {
        // Make sure we have at least the last frame available. A card does so by itself.
        if let Some(video) = self.se30_video.as_mut() {
            video.render().unwrap();
        }

        self.asc.after_deserialize();
    }

    pub fn model(&self) -> MacModel {
        self.model
    }

    pub fn get_effective_speed(&self) -> f64 {
        self.via1.rtc.effective_speed()
    }

    pub fn set_audio_provider(&mut self, provider: &mut dyn AudioProvider) -> Result<()> {
        // Audio sample frequency is tied to monitor's horizontal sync
        // 370 horizontal lines * 60.147 frames/sec = 22.254 KHz
        // Round down to a safe commonly used value (22050), 0.9% off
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

    /// Wait states of a RAM or ROM access: one for the memory, and one for
    /// the address translation by the AMU or PMMU of the 68020 machines
    fn mem_waits(&self) -> Ticks {
        if self.model.cpu_type() == M68020 {
            2
        } else {
            1
        }
    }

    // RAM and ROM transfers stay within an aligned long word, which is in
    // one RAM page: when it is all there, it is one access

    fn ram_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let idx = addr as usize & self.ram_mask;
        if let Some(bytes) = self.ram.get(idx..idx + len as usize) {
            return Some(bytes.iter().fold(0, |v, &b| (v << 8) | u32::from(b)));
        }
        Some((addr..addr + len).fold(0, |v, a| {
            let idx = a as usize & self.ram_mask;
            (v << 8) | u32::from(self.ram.get(idx).copied().unwrap_or(Self::OPENBUS))
        }))
    }

    fn ram_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let idx = addr as usize & self.ram_mask;
        if let Some(ram) = self.ram.get_mut(idx..idx + len as usize) {
            ram.copy_from_slice(&val.to_be_bytes()[4 - len as usize..]);
            return Some(());
        }
        for a in addr..addr + len {
            let idx = a as usize & self.ram_mask;
            // Ignore silently to avoid a lot of spam during memory tests
            if idx < self.ram.len() {
                self.ram[idx] = (val >> (8 * (addr + len - 1 - a))) as Byte;
            }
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

    fn ext_rom_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        Some((addr..addr + len).fold(0, |v, a| {
            let rom = self.extension_rom.get((a - 0x5800_0000) as usize);
            (v << 8) | u32::from(rom.copied().unwrap_or(Self::OPENBUS))
        }))
    }

    fn ignore_write(&mut self, _addr: Address, _len: u32, _val: u32) -> Option<()> {
        Some(())
    }

    fn no_write(&mut self, _addr: Address, _len: u32, _val: u32) -> Option<()> {
        None
    }

    /// A cycle in the standard or super slot space of a pseudo-slot of the SE/30's
    /// processor-direct slot, $9, $A or $B (Designing Cards and Drivers for the Macintosh
    /// Family, 3rd ed., ch. 15, Table 15-12), if a card is there and answers. The card takes the
    /// CPU's cycles as they are, with the address on the 68030's bus, always in the 32-bit map.
    /// Where it doesn't answer, the cycle is what it is without a card.
    fn pds_access(&mut self, acc: BusAccess<Bus68020>) -> Option<BusResponse> {
        let pseudo_slot =
            matches!(acc.addr >> 28, 0x9..=0xB) || matches!(acc.addr >> 24, 0xF9..=0xFB);
        if !pseudo_slot || self.pds.card().is_none() {
            return None;
        }
        let resp = bus_access_long(
            acc,
            NUBUS_WAITS,
            &mut self.pds,
            |pds, a, len| pds.read(a, len, true),
            |pds, a, len, val| pds.write(a, len, true, val),
        );
        (resp != BusResponse::BusError).then_some(resp)
    }

    /// Unimplemented but some stray reads/writes end up here
    fn superslot_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        log::warn!("Unimplemented read from NuBus super slot: {:08X}", addr);
        // Open bus on every byte
        Some(u32::MAX)
    }

    fn superslot_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        log::warn!(
            "Unimplemented write to NuBus super slot: {:08X} {:08X}",
            addr,
            val
        );
        Some(())
    }

    fn via1_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        Some(Self::dev_read(addr, self.via1.read(addr)).into())
    }

    fn via1_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        Self::dev_write(addr, val as Byte, self.via1.write(addr, val as Byte));
        self.sync_via1_pa();
        if let Some(d) = self.se30_video.as_mut() {
            d.vblank_enable = !self.via1.pb().se30_vblank_enable();
            d.fb_select = self.via1.pa().page2();
        }
        Some(())
    }

    /// Syncs the devices driven by the VIA1 port A pins
    fn sync_via1_pa(&mut self) {
        if self.overlay && !self.via1.pa().overlay() {
            debug!("Overlay off");
            self.overlay = false;
        }
        self.swim.sel = self.via1.pa().sel();
        self.swim.intdrive = self.via1.pa().drivesel();
    }

    fn via2_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        Some(Self::dev_read(addr, self.via2.read(addr)).into())
    }

    fn via2_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        Self::dev_write(addr, val as Byte, self.via2.write(addr, val as Byte));
        self.update_amu();

        // Lazy update ramsize
        if self.via2.pa().v2ram0() == self.ram_expected_ramsiz {
            self.ram_mask = if self.ram_mirror {
                self.ram.len() - 1
            } else {
                usize::MAX
            };
        } else {
            self.ram_mask = match self.model {
                MacModel::MacII => {
                    // Just cut everything short to 1MB so the detection proceeds
                    (/* 1 * */1024 * 1024) - 1
                }
                _ => {
                    // Newer models need all RAM visible and do detection differently
                    // Mirroring breaks RAM detection on IIsi, SE/30, etc.
                    // Probably a difference in the newer FDHD ROM and up
                    usize::MAX
                }
            };
        }
        Some(())
    }

    fn scc_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        Some(Self::dev_read(addr, self.scc.read(addr >> 1)).into())
    }

    fn scc_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        Self::dev_write(addr, val as Byte, self.scc.write(addr >> 1, val as Byte))
    }

    fn scsi_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        Some(Self::dev_read(addr, self.scsi.read(addr)).into())
    }

    fn scsi_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        Self::dev_write(addr, val as Byte, self.scsi.write(addr, val as Byte))
    }

    fn scsi_dma_read(&mut self, _addr: Address, _len: u32) -> Option<u32> {
        Some(self.scsi.read_dma().into())
    }

    fn scsi_dma_write(&mut self, _addr: Address, _len: u32, val: u32) -> Option<()> {
        self.scsi.write_dma(val as Byte);
        Some(())
    }

    fn asc_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        Some(Self::dev_read(addr, self.asc.read(addr & 0xFFF)).into())
    }

    fn asc_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        Self::dev_write(addr, val as Byte, self.asc.write(addr & 0xFFF, val as Byte))
    }

    fn swim_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        Some(self.swim.read_on_bus(addr, Self::OPENBUS).into())
    }

    fn swim_write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        Self::dev_write(addr, val as Byte, self.swim.write(addr, val as Byte))
    }

    /// I/O devices are byte-wide, 8-bit ports. Their cycles take native
    /// time: the VIAs are synchronous with the VIA clock, the other devices
    /// start on a native tick, and the GLUE inserts one wait state for the
    /// IWM and the SCSI controller (without handshake), two for ASC reads and
    /// one for ASC writes.
    fn io_cycle(&mut self, acc: BusAccess<Bus68020>) -> BusResponse {
        let device = (acc.addr & 0x1_FFFF) >> 13;
        match device {
            0 => return self.via_cycle(acc, Self::via1_read, Self::via1_write),
            1 => return self.via_cycle(acc, Self::via2_read, Self::via2_write),
            _ => (),
        }
        let w = match self.native_clock.device_sync(&acc) {
            DeviceCycle::Stall(n) => return BusResponse::Stall(n),
            DeviceCycle::Access(w) => w,
        };
        match device {
            2 => self.scc_cycle(acc, w),
            // SCSI pseudo-DMA only takes the lower 4KB of its slot
            3 if acc.addr & 0x1000 == 0 => {
                bus_access_byte(acc, w, self, Self::scsi_dma_read, Self::scsi_dma_write)
            }
            8 => {
                let w = self.native_clock.scale_dev_waits(w, 1);
                bus_access_byte(acc, w, self, Self::scsi_read, Self::scsi_write)
            }
            9 => bus_access_byte(acc, w, self, Self::scsi_dma_read, Self::scsi_dma_write),
            10 => {
                let w = self
                    .native_clock
                    .scale_dev_waits(w, if acc.write { 1 } else { 2 });
                bus_access_byte(acc, w, self, Self::asc_read, Self::asc_write)
            }
            11 => {
                let hold = self.swim.hold(&self.native_clock);
                if hold > 0 {
                    return BusResponse::Stall(self.native_clock.scale_dev_waits(0, hold));
                }
                self.swim.record_access(&self.native_clock);
                let w = self.native_clock.scale_dev_waits(w, 1);
                bus_access_byte(acc, w, self, Self::swim_read, Self::swim_write)
            }
            // Expansion area
            _ => BusResponse::BusError,
        }
    }

    /// The GLUE holds off an access to the SCC until it has had the time it
    /// needs since the previous one
    fn scc_cycle(&mut self, acc: BusAccess<Bus68020>, w: WaitTicks) -> BusResponse {
        // When overclocking, acc.pending is 0 after device_sync(), and native
        // ticks are CPU ticks otherwise
        let now = self.native_clock.native_ticks() + acc.pending;
        let hold = self.scc_ready.saturating_sub(now);
        // The access itself takes 3 clocks
        self.scc_ready = now + hold + 3 + SCC_RECOVERY;
        let w = self.native_clock.scale_dev_waits(w, hold);
        bus_access_byte(acc, w, self, Self::scc_read, Self::scc_write)
    }

    /// VIA accesses are synchronous with the VIA clock: one starts on a VIA
    /// tick and lasts a VIA clock cycle
    fn via_cycle(
        &mut self,
        acc: BusAccess<Bus68020>,
        read: fn(&mut Self, Address, u32) -> Option<u32>,
        write: fn(&mut Self, Address, u32, u32) -> Option<()>,
    ) -> BusResponse {
        match self.native_clock.via_sync(&acc, C16M_PER_VIA / 2) {
            DeviceCycle::Stall(n) => BusResponse::Stall(n),
            DeviceCycle::Access(w) => bus_access_byte(acc, w, self, read, write),
        }
    }

    /// Updates the mouse position (relative coordinates) and button state
    pub fn mouse_update_rel(&mut self, relx: i16, rely: i16, button: Option<bool>) {
        if self.mouse_mode == MouseMode::Disabled {
            return;
        }

        if button.is_some() {
            self.via1.adb.event(&AdbEvent::Mouse(MouseEvent {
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
                self.via1.adb.event(&AdbEvent::Mouse(MouseEvent {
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

    /// Ends the boot overlay, as the ROM does early on, for a test that needs the RAM at its
    /// addresses
    #[cfg(test)]
    pub(crate) fn end_overlay(&mut self) {
        self.overlay = false;
    }

    /// The display of the machine that the guest's Slot Manager knows by the slot number and
    /// the id of the slot resource of its driver's AuxDCE (`dCtlSlot` and `dCtlSlotId`): the
    /// ids of its bus and slot, and its index among the displays of that device. Called by
    /// the emulator, which reads the guest's list of screens. The videos of this machine are
    /// its NuBus cards.
    #[allow(non_snake_case)]
    pub fn display_from_Mac_AuxDCE(
        &self,
        dctl_slot: u8,
        dctl_slot_id: u8,
    ) -> Option<(String, String, usize)> {
        self.nubus.display_from_Mac_AuxDCE(dctl_slot, dctl_slot_id)
    }

    /// Offset in the RAM of the byte at physical address `addr`, if it is in RAM
    fn inspect_ram_offset(&self, addr: Address) -> Option<usize> {
        ram_offset(self.overlay, self.ram_mask, self.ram.len(), addr)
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

    /// Programmer's key pressed
    pub fn progkey(&mut self) {
        self.progkey_pressed.set();
    }

    /// With vFC3 (VIA2 PB3) at 0, the AMU translates 24-bit addresses (Guide to the
    /// Macintosh Family Hardware, 2nd edition, chapter 4, VIA2 data register B)
    fn update_amu(&mut self) {
        if self.amu {
            self.amu_active = !self.via2.pb().vfc3();
        }
    }

    fn amu_translate(&self, addr: Address) -> Address {
        if !self.amu {
            return addr;
        }

        match addr & 0xFFFFFF {
            0x00_0000..=0x7F_FFFF => addr & 0x7F_FFFF,
            0x80_0000..=0x8F_FFFF => 0x4000_0000 | (addr & 0xF_FFFF),
            0x90_0000..=0x9F_FFFF => 0xF900_0000 | (addr & 0xF_FFFF),
            0xA0_0000..=0xAF_FFFF => 0xFA00_0000 | (addr & 0xF_FFFF),
            0xB0_0000..=0xBF_FFFF => 0xFB00_0000 | (addr & 0xF_FFFF),
            0xC0_0000..=0xCF_FFFF => 0xFC00_0000 | (addr & 0xF_FFFF),
            0xD0_0000..=0xDF_FFFF => 0xFD00_0000 | (addr & 0xF_FFFF),
            0xE0_0000..=0xEF_FFFF => 0xFE00_0000 | (addr & 0xF_FFFF),
            0xF0_0000..=0xF7_FFFF => 0x5000_0000 | (addr & 0xF_FFFF),
            0xF8_0000..=0xF9_FFFF => 0x5800_0000 | (addr & 0x1_FFFF),
            0xFA_0000..=0xFF_FFFF => 0x5000_0000 | (addr & 0xF_FFFF),
            _ => unreachable!(),
        }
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
            bus_id::BUILT_IN if self.model == MacModel::SE30 => Some(self),
            bus_id::NUBUS if !self.model.nubus_slots().is_empty() => Some(&mut self.nubus),
            bus_id::PDS_SE30 if self.model == MacModel::SE30 => Some(&mut self.pds),
            _ => None,
        }
    }

    /// Dispatches a key event to the keyboard
    pub fn keyboard_event(&mut self, ke: KeyEvent) {
        self.via1.adb.event(&AdbEvent::Key(ke));
    }

    /// Releases all pressed inputs
    pub fn input_release_all(&mut self) {
        self.via1.adb.event(&AdbEvent::ReleaseAll);
    }

    pub fn rtc_mut(&mut self) -> &mut Rtc {
        &mut self.via1.rtc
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
impl BusOps for MacIIBus {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        match slot {
            built_in::VIDEO => {
                let video = self.se30_video.as_mut()?;
                Some(video)
            }
            _ => None,
        }
    }
}

impl Bus<Address, Byte> for MacIIBus {
    type Cpu = Bus68020;

    fn get_mask(&self) -> Address {
        0xFFFFFFFF
    }

    #[inline(always)]
    fn access(&mut self, mut acc: BusAccess<Bus68020>) -> Result<BusResponse> {
        let amu = self.amu && self.amu_active;
        let vaddr = acc.addr;
        if amu {
            acc.addr = self.amu_translate(acc.addr);
        }

        let overlay = self.overlay && !amu;
        let mem_waits = self.mem_waits();
        let resp = match MAP[usize::from(overlay)][(acc.addr >> 24) as usize] {
            // Everything but RAM and ROM sees the devices up to date, as they are ticked
            Region::SuperSlot | Region::Slot if acc.pending > 0 => BusResponse::Stall(0),
            Region::Ram => bus_access_long(acc, mem_waits, self, Self::ram_read, Self::ram_write),
            Region::Rom => {
                bus_access_long(acc, mem_waits, self, Self::rom_read, Self::ignore_write)
            }
            Region::RomOverlay => {
                bus_access_long(acc, mem_waits, self, Self::rom_read, Self::no_write)
            }
            Region::Io => self.io_cycle(acc),
            Region::ExtRom => {
                bus_access_long(acc, mem_waits, self, Self::ext_rom_read, Self::no_write)
            }
            // What the card of the slot doesn't answer, or an empty slot, stays as
            // superslot_read() and superslot_write() have it
            Region::SuperSlot => match self.nubus.access(acc, NUBUS_WAITS) {
                Some(resp) if resp != BusResponse::BusError => resp,
                _ if let Some(resp) = self.pds_access(acc) => resp,
                _ => bus_access_long(
                    acc,
                    NUBUS_WAITS,
                    self,
                    Self::superslot_read,
                    Self::superslot_write,
                ),
            },
            Region::Slot => {
                if let Some(resp) = self.nubus.access(acc, NUBUS_WAITS) {
                    resp
                } else if let Some(resp) = self.pds_access(acc) {
                    resp
                } else if acc.addr >> 24 == 0xFE
                    && let Some(video) = self.se30_video.as_mut()
                {
                    // The SE/30's video isn't on a NuBus and takes the CPU's cycles
                    // as they are
                    bus_access_long(
                        acc,
                        NUBUS_WAITS,
                        video,
                        |v, a, len| Some(v.read(a & 0xFF_FFFF, len)),
                        |v, a, len, val| {
                            v.write(a & 0xFF_FFFF, len, val);
                            Some(())
                        },
                    )
                } else {
                    BusResponse::BusError
                }
            }
            Region::None => BusResponse::BusError,
        };

        if resp == BusResponse::BusError {
            let rw = if acc.write { "write" } else { "read" };
            if amu {
                warn!(
                    "Bus error ({}) at unmapped address: {:06X} -> {:08X}",
                    rw,
                    vaddr & 0xFFFFFF,
                    acc.addr
                );
            } else {
                warn!("Bus error ({}) at unmapped address: {:08X}", rw, acc.addr);
            }
        }
        Ok(resp)
    }

    fn reset(&mut self, hard: bool) -> Result<bool> {
        if hard {
            // Clear RAM
            self.ram.fill(0);

            self.disable_memtest();
        }

        // Keep the RTC and ADB for PRAM and event channels
        let Via { adb, rtc, .. } = std::mem::replace(&mut self.via1, Via::new(self.model));
        self.via1.adb = adb;
        self.via1.rtc = rtc;

        self.swim.reset();
        self.scc = Scc::new(RTXC_FREQUENCY);
        self.via2 = Via2::new(self.model);
        self.nubus.reset();
        if let Some(video) = self.se30_video.as_mut() {
            video.reset();
        }
        self.pds.reset(hard);
        self.asc.reset();

        self.amu_active = false;
        self.mouse_ready = false;
        self.overlay = true;
        self.sync_via1_pa();
        Ok(false)
    }

    fn localtalk_poll_needed(&self) -> bool {
        self.scc.localtalk_poll_needed(SccCh::B)
    }
}

impl Tickable for MacIIBus {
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

        self.update_amu();

        // The devices run at the native frequency, whatever the CPU is
        // overclocked to.
        //
        // The Mac II generates the VIA clock through some dividers on the logic board.
        // This same logic generates wait states when the VIAs are accessed.
        //
        // The VIA clock is C16M / 20 (783.36 kHz), once every 20 native ticks.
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
                self.via1.tick(1, ())?;
                self.via2.tick(1, ())?;

                // Legacy VBlank interrupt (60.15 Hz)
                //
                // This is the square wave output of VIA2 timer 1 on PB7, which is
                // wired to CA1 of VIA1.
                self.via1
                    .set_line(ViaLine::CA1, self.via2.pb().v2vbl().into());
            }
        }

        // Host frame pacing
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

        // Audio
        // The interrupt output of the ASC is active low
        self.via2
            .set_line(ViaLine::CB1, (!self.asc.get_irq()).into());

        self.asc_clock += native_ticks * C16M_FREQUENCY;
        while self.asc_clock >= self.asc.sample_period() * ctx.bus_frequency {
            self.asc_clock -= self.asc.sample_period() * ctx.bus_frequency;

            self.asc.tick(self.speed == EmulatorSpeed::Accurate)?;
        }

        // NuBus slot IRQs and ticks. A NuBus card's DMA crosses NuBus.
        let ram_waits = self.mem_waits();
        let mut dma = Dma {
            ram: &mut self.ram,
            ram_mask: self.ram_mask,
            overlay: self.overlay,
            ram_waits,
            writes: &mut self.dma_writes,
        };
        let mut nubus_dma = NubusDma {
            dma: &mut dma,
            nubus_waits: NUBUS_WAITS,
        };
        self.nubus.tick(native_ticks, ctx, &mut nubus_dma)?;
        self.pds.tick(native_ticks, ctx, &mut dma)?;
        // The interrupt lines /IRQ1 to /IRQ3 of the SE/30's processor-direct slot, those of its
        // pseudo-slots $9 to $B, are VIA 2 PA0 to PA2, as the slots $9 to $B of a Macintosh II
        // (Designing Cards and Drivers for the Macintosh Family, 3rd ed., ch. 15, "Interrupt
        // handling for the Macintosh SE/30 and Macintosh IIsi 68030 Direct Slot")
        let mut slot_irqs = self.nubus.irqs() | (self.pds.irqs() & 0b111);
        if let Some(video) = self.se30_video.as_mut() {
            video.tick(native_ticks, ctx)?;
            if video.get_irq() {
                // Slot $E
                slot_irqs |= 1 << 5;
            }
        }
        self.via2.a_in.set_v2irqs(!slot_irqs);
        // The GLUE combines the slot interrupts into /SLOTIRQ
        self.via2.set_line(
            ViaLine::CA1,
            if slot_irqs > 0 {
                LineState::Low
            } else {
                LineState::High
            },
        );

        self.scsi.tick(native_ticks, ctx)?;

        // IRQ and DRQ of the SCSI controller are active high and directly
        // connected to CB2 and CA2
        self.via2.set_line(ViaLine::CB2, self.scsi.get_irq().into());
        self.via2.set_line(ViaLine::CA2, self.scsi.get_drq().into());

        self.swim.tick(native_ticks, ())?;
        self.scc.tick(native_ticks, ctx.bus_frequency);

        Ok(1)
    }
}

impl IrqSource for MacIIBus {
    #[inline]
    fn get_irq(&mut self) -> Option<u8> {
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

impl InspectableBus<Address, Byte> for MacIIBus {
    fn inspect_read(&mut self, addr: Address) -> Option<Byte> {
        // Everything up to 0x4FFFFFFF is safe (RAM/ROM only)
        let val = match MAP[usize::from(self.overlay)][(addr >> 24) as usize] {
            Region::Ram => self.ram_read(addr, 1),
            Region::Rom | Region::RomOverlay => self.rom_read(addr, 1),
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
        if let Some(idx) = self.inspect_ram_offset(addr) {
            let max = out
                .len()
                .min((BLOCK - (addr & (BLOCK - 1))) as usize)
                .min(self.ram.len() - idx)
                .min(self.ram_mask + 1 - idx);
            out[..max].copy_from_slice(&self.ram[idx..idx + max]);
            return InspectRun::Data(max);
        }
        inspect_read_bytes(self, addr, out, BLOCK)
    }

    fn inspect_generation(&self) -> u32 {
        (self.dma_writes << 1) | u32::from(self.overlay)
    }
}

impl Debuggable for MacIIBus {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::dbgprop_nest;
        use crate::debuggable::*;

        vec![
            dbgprop_nest!("Apple Desktop Bus", self.via1.adb),
            dbgprop_nest!("Apple Sound Chip", self.asc),
            dbgprop_nest!("SCSI controller (NCR 5380)", self.scsi),
            dbgprop_nest!("SWIM", self.swim),
            dbgprop_nest!("VIA 1 (SY6522)", self.via1),
            dbgprop_nest!("VIA 2 (SY6522)", self.via2),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{FunctionConfig, FunctionMut, MadeDevice, ModelInfo};
    use crate::mac::nubus::NubusSlot;
    use crate::mac::pds::PdsSlot;

    const PATTERN: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];
    const FROM: Address = 0x1000;
    const TO: Address = 0x2000;
    /// Nothing answers in this block of the Mac II's map
    const NOTHING: Address = 0xF000_0000;

    /// A card that masters the bus at each tick: it copies a block of RAM, and tries a block
    /// that nothing answers at
    #[derive(Serialize, Deserialize)]
    struct DmaCard;

    impl DeviceOps for DmaCard {
        fn info(&self) -> &'static ModelInfo {
            &crate::mac::nubus::toby::INFO
        }

        fn config(&self) -> FunctionConfig {
            FunctionConfig::Display(Default::default())
        }

        fn function(&mut self) -> FunctionMut<'_> {
            unreachable!()
        }
    }

    #[typetag::serde]
    impl NubusSlot for DmaCard {
        fn read_sized(&mut self, _addr: Address, _size: u32) -> Option<u32> {
            None
        }

        fn write_sized(&mut self, _addr: Address, _size: u32, _val: u32) -> Option<()> {
            None
        }

        fn get_irq(&self) -> bool {
            false
        }

        fn reset(&mut self) {}

        fn tick(&mut self, _ticks: Ticks, _: &dyn EmuContext, dma: &mut dyn DmaOps) -> Result<()> {
            let mut block = [0; PATTERN.len()];
            // A long word across NuBus: the NuBus transaction, then a single access to the RAM
            // of a Macintosh II, a cycle and two wait states
            assert_eq!(
                dma.read(FROM, &mut block),
                DmaOutcome {
                    latency: NUBUS_WAITS + 3,
                    ok: true
                }
            );
            assert!(dma.write(TO, &block).ok);
            assert!(!dma.read(NOTHING, &mut block).ok);
            assert!(!dma.write(NOTHING, &block).ok);
            Ok(())
        }
    }

    impl Debuggable for DmaCard {
        fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
            vec![]
        }
    }

    #[test]
    fn a_card_reads_and_writes_the_ram_at_its_tick() {
        let rom = vec![0; 256 * 1024];
        let machine = MachineConfig {
            mouse_mode: MouseMode::Disabled,
            ..MachineConfig::new(&rom, MacModel::MacII)
        };
        let mut bus = MacIIBus::new(&machine, &[]).unwrap();
        bus.nubus
            .attach("9", MadeDevice::Nubus(Box::new(DmaCard)))
            .unwrap();
        // The RAM is at its addresses once the boot overlay is off
        bus.overlay = false;
        let from = FROM as usize;
        let to = TO as usize;
        bus.ram[from..from + PATTERN.len()].copy_from_slice(&PATTERN);
        let generation = bus.inspect_generation();

        bus.tick(1, ()).unwrap();
        assert_eq!(bus.ram[to..to + PATTERN.len()], PATTERN);
        // The memory views are told of a write that the CPU didn't make
        assert_ne!(bus.inspect_generation(), generation);
    }

    /// A card in the SE/30's processor-direct slot which reads back the address it is given,
    /// and holds the interrupt lines of pseudo-slots $9 and $B
    #[derive(Serialize, Deserialize)]
    struct Se30PdsCard;

    impl DeviceOps for Se30PdsCard {
        fn info(&self) -> &'static ModelInfo {
            &crate::mac::maclc::pds_iie::INFO
        }

        fn config(&self) -> FunctionConfig {
            FunctionConfig::AppleIIeCard(Default::default())
        }

        fn function(&mut self) -> FunctionMut<'_> {
            unreachable!()
        }
    }

    #[typetag::serde]
    impl PdsSlot for Se30PdsCard {
        fn read(&mut self, addr: Address, _size: u32, map32: bool) -> Option<u32> {
            assert!(map32);
            (addr >> 24 != 0xFB).then_some(addr)
        }

        fn write(&mut self, _addr: Address, _size: u32, _map32: bool, _val: u32) -> Option<()> {
            None
        }

        fn irqs(&self) -> u8 {
            0b101
        }

        fn reset(&mut self, _hard: bool) {}

        fn tick(&mut self, _: Ticks, _: &dyn EmuContext, _: &mut dyn DmaOps) -> Result<()> {
            Ok(())
        }
    }

    impl Debuggable for Se30PdsCard {
        fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
            vec![]
        }
    }

    #[test]
    fn the_se30_runs_the_card_of_its_processor_direct_slot() {
        use crate::bus::access::Bus68020;

        let rom = vec![0; 256 * 1024];
        let machine = MachineConfig {
            mouse_mode: MouseMode::Disabled,
            ..MachineConfig::new(&rom, MacModel::SE30)
        };
        // The SE/30's video needs a ROM file
        let video_rom = std::env::temp_dir().join(format!("snow_se30_pds_{}", std::process::id()));
        std::fs::write(&video_rom, []).unwrap();
        let video = DeviceConfig {
            bus: bus_id::BUILT_IN.into(),
            slot: built_in::VIDEO.into(),
            model: None,
            rom: Some(video_rom.clone()),
            function: FunctionConfig::Display(Default::default()),
        };
        let bus = MacIIBus::new(&machine, &[video]);
        std::fs::remove_file(video_rom).unwrap();
        let mut bus = bus.unwrap();
        let read = |bus: &mut MacIIBus, addr| {
            bus.access(BusAccess::<Bus68020>::read(addr, 4, 0, 0))
                .unwrap()
        };
        // An empty slot is a bus error, as the Slot Manager expects
        assert_eq!(read(&mut bus, 0xF900_1234), BusResponse::BusError);

        bus.pds
            .attach("0", MadeDevice::Pds(Box::new(Se30PdsCard)))
            .unwrap();
        // The card gets the address on the CPU's bus, in the spaces of $9 to $B
        for addr in [0xF900_1234, 0xFA00_0010, 0x9000_0020, 0xB000_0030] {
            assert_eq!(read(&mut bus, addr), BusResponse::ack(4, addr, NUBUS_WAITS));
        }
        // Where it doesn't answer, as without a card; outside the spaces, never
        assert_eq!(read(&mut bus, 0xFB00_0000), BusResponse::BusError);
        assert_eq!(read(&mut bus, 0xFC00_0000), BusResponse::BusError);

        // Its interrupt lines are those of slots $9 to $B, active low
        bus.tick(1, ()).unwrap();
        assert_eq!(bus.via2.a_in.v2irqs(), 0b11_1010);
    }
}
