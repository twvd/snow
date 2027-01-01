//! Non-Turbo mono 68040 NeXTstation: the board
//!
//! The board has no timing model.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use log::*;
use serde::{Deserialize, Serialize};

use crate::bus::access::{Bus68040, BusAccess, BusResponse, bus_access_long};
use crate::bus::{
    Address, Bus, BusMember, InspectRun, InspectableBus, IrqSource, inspect_read_bytes,
};
use crate::debuggable::Debuggable;
use crate::devices::{BusOps, DeviceConfig, DeviceModel, DeviceOps, built_in, bus_id};
use crate::emulator::comm::EmulatorSpeed;
use crate::emulator::{EmuContext, MachineConfig, MouseMode};
use crate::keymap::KeyEvent;
use crate::mac::scc::{Scc, SccCh};
use crate::mac::scsi::bus::ScsiBus;
use crate::mac::scsi::esp::Esp;
use crate::mac::sound::audiopath::{AudioPath, Panning};
use crate::mac::{AbsoluteMouse, MacModel};
use crate::next::dma::{
    self, CH_ENETRX, CH_ENETTX, CH_SCSI, CH_SOUNDOUT, CH_VIDEO, CSR_BUSEXC, Dma,
};
use crate::next::enet::{self, Mb8795};
use crate::next::floppy::Fdc82077;
use crate::next::kms::Kms;
use crate::next::rtc::{Rtc, SCR2_RTDATA};
use crate::next::tablet::Tablet;
use crate::next::video::{self, NextMonoVideo, VRAM_SIZE};
use crate::next::video_color::{self, NextColorVideo};
use crate::renderer::{AUDIO_BUFFER_SAMPLES, AUDIO_CHANNELS, AudioProvider, null_audio_sink};
use crate::tickable::{Tickable, Ticks};
use crate::types::Byte;

const BUS_FREQUENCY: Ticks = 25_000_000;
const CYCLES_PER_US: Ticks = 25;
/// 68.38 Hz
const VBL_PERIOD: Ticks = BUS_FREQUENCY * 100 / 6838;
/// The mouse event goes out this long before each VBL, so that NeXTSTEP has it when the VBL
/// handler accelerates the motion
const MOUSE_LEAD: Ticks = BUS_FREQUENCY / 1000;

const SCR1: u32 = 0x0001_1002;
/// Machine type 3, NeXTstation Color
const SCR1_COLOR: u32 = 0x0001_3002;
/// Colour RAM banks: 8 MB windows
const COLOR_BANK_SIZE: usize = 8 << 20;
const SCR2_SOFTINT1: u32 = 1 << 24;
const SCR2_SOFTINT2: u32 = 1 << 25;
const SCR2_TIMER_IPL7: u32 = 1 << 15;
/// Mask bits that read as always enabled. Based on the observed behaviour of the Previous emulator,
/// no code copied.
const MASK_FORCED: u32 = 0x8002_7640;

const INT_NMI: u32 = 1 << 31;
const INT_TIMER: u32 = 1 << 29;
const INT_ENETX_DMA: u32 = 1 << 28;
const INT_ENETR_DMA: u32 = 1 << 27;
const INT_SCSI_DMA: u32 = 1 << 26;
const INT_SOUNDOUT_DMA: u32 = 1 << 23;
const INT_SCC: u32 = 1 << 17;
/// The colour video's VBL, on the old "DISK" (ESDI) bit
const INT_C16VIDEO: u32 = 1 << 13;
const INT_SCSI: u32 = 1 << 12;
/// The 82077
const INT_FLOPPY: u32 = 1 << 7;
const INT_ENETX: u32 = 1 << 10;
const INT_ENETR: u32 = 1 << 9;
const INT_VIDEO: u32 = 1 << 5;
const INT_KBD: u32 = 1 << 3;
const INT_POWER: u32 = 1 << 2;
/// How long a click of the power key holds it down
const POWER_KEY_HOLD: Ticks = BUS_FREQUENCY * 3 / 10;
/// Sound out sample rate
const SOUND_RATE: Ticks = 44_100;
const INT_SOFT1: u32 = 1 << 1;
const INT_SOFT0: u32 = 1 << 0;

/// SCSI control register bits
const SCSICTL_INTENB: u8 = 0x20;
const SCSICTL_DMAMOD: u8 = 0x10;
const SCSICTL_FLUSH: u8 = 0x04;
const SCSICTL_RESET: u8 = 0x02;

#[derive(Serialize, Deserialize)]
pub struct NextStationBus {
    model: MacModel,
    rom: Vec<u8>,
    pub(crate) ram: Vec<u8>,
    bank_size: usize,
    /// Banks fitted: 2 on a real station, 4 for the 64 MB "trick" (the ROM sizes all four)
    #[serde(default)]
    banks: usize,

    pub(crate) video: NextMonoVideo,
    /// The colour video, on a NeXTstation Color
    #[serde(default)]
    pub(crate) cvideo: Option<Box<NextColorVideo>>,
    /// "Warp 9C" DRAM and VRAM timing registers of the colour station, stored
    #[serde(default)]
    warp9c: [u8; 16],
    pub(crate) scc: Scc,
    /// The serial tablet on SCC channel B, the absolute pointer, if attached
    tablet: Option<Tablet>,
    pub(crate) scsi: Esp,
    scsi_ctl: u8,
    scsi_stat: u8,
    rtc: Rtc,
    kms: Kms,
    dma: Dma,

    scr2: u32,
    int_mask: u32,
    bmap: [u32; 16],
    memtiming: [u8; 5],
    scc_clksel: u32,

    // Hardclock
    hc_latch: u16,
    hc_count: u16,
    hc_enable: bool,
    hc_period_start: Ticks,
    hc_irq: bool,
    /// Event counter latch
    eventc: u32,

    enet: Mb8795,
    /// Bytes of a transmitted frame whose buffer had no end-of-packet flag
    #[serde(default)]
    enet_tx: Vec<u8>,
    #[serde(default)]
    fdc: Fdc82077,
    printer: [u8; 16],
    mo: [u8; 32],

    /// CPU cycles
    cycles: Ticks,
    vbl_clock: Ticks,
    sound_clock: Ticks,
    /// Sound out to the host
    #[serde(default)]
    audio: AudioPath,
    /// Last sample frame read, for the 22 kHz doubling
    #[serde(default)]
    sound_last: (i16, i16),
    #[serde(default)]
    sound_phase: bool,
    /// The power key is held until this cycle
    #[serde(default)]
    power_key_until: Ticks,

    pub(crate) speed: EmulatorSpeed,
    #[serde(skip, default = "Instant::now")]
    vblank_time: Instant,
    #[serde(skip, default = "Instant::now")]
    speed_time: Instant,
    speed_cycles: Ticks,
    effective_speed: f64,

    mouse_mode: MouseMode,
    reset_request: bool,
}

/// Memory write function of a 2-bit pixel: old, new -> stored (0 white, 3 black). The order of the
/// functions and their rounding are based on the observed behaviour of the Previous emulator, no
/// code copied.
fn mwf(f: u32, old: u32, new: u32) -> u32 {
    match f {
        0 => (old * new + 1) / 3,
        1 => (old + new).min(3),
        2 => (old * (3 - new) + 1) / 3,
        _ => old + new - (old * new + 1) / 3,
    }
}

fn mwf_byte(f: u32, old: u8, new: u8) -> u8 {
    let mut out = 0;
    for px in 0..4 {
        let sh = px * 2;
        let o = u32::from(old >> sh) & 3;
        let n = u32::from(new >> sh) & 3;
        out |= (mwf(f, o, n) as u8) << sh;
    }
    out
}

impl NextStationBus {
    pub const BUILT_IN: &[(&str, DeviceModel)] = &[
        (built_in::VIDEO, DeviceModel::NextMonoVideo),
        #[cfg(feature = "ethernet")]
        (built_in::ETHERNET, DeviceModel::NextEthernet),
    ];
    pub const BUILT_IN_COLOR: &[(&str, DeviceModel)] = &[
        (built_in::VIDEO, DeviceModel::NextColorVideo),
        #[cfg(feature = "ethernet")]
        (built_in::ETHERNET, DeviceModel::NextEthernet),
    ];

    pub fn new(machine: &MachineConfig, _devices: &[DeviceConfig]) -> Self {
        let ram_size = machine
            .ram_size
            .unwrap_or_else(|| machine.model.ram_size_default());
        let mut rom = machine.rom.to_vec();
        rom.resize(0x20000, 0xFF);
        let color = machine.model == MacModel::NeXTstationColor;
        #[cfg(feature = "ethernet")]
        let enet = {
            use crate::devices::{FunctionConfig, built_in_config};
            let mac = match built_in_config(_devices, built_in::ETHERNET) {
                Some(DeviceConfig {
                    function: FunctionConfig::Ethernet(e),
                    ..
                }) => e.mac,
                _ => None,
            };
            // The station address is in the ROM, under a CRC the ROM checks: give the guest
            // the adapter's address
            let mac = mac.unwrap_or_else(|| rom[8..14].try_into().unwrap());
            rom[8..14].copy_from_slice(&mac);
            let crc = enet::crc32(&rom[0..22]);
            rom[22..26].copy_from_slice(&crc.to_be_bytes());
            Mb8795::new(crate::net::EthernetPort::new(mac))
        };
        #[cfg(not(feature = "ethernet"))]
        let enet = Mb8795::new();
        let (bank_size, banks) = if color {
            (
                COLOR_BANK_SIZE,
                ram_size.div_ceil(COLOR_BANK_SIZE).clamp(1, 4),
            )
        } else if ram_size > 32 << 20 {
            (ram_size / 4, 4)
        } else {
            (ram_size / 2, 2)
        };
        Self {
            model: machine.model,
            rom,
            ram: vec![0; ram_size],
            bank_size,
            banks,
            video: NextMonoVideo::default(),
            cvideo: color.then(Box::default),
            warp9c: [0; 16],
            scc: Scc::new(3_686_400),
            tablet: machine.next_tablet.then(Tablet::default),
            scsi: Esp::new(false),
            scsi_ctl: 0,
            scsi_stat: 0,
            rtc: Rtc::new(machine.next_boot_device),
            kms: Kms::new(),
            dma: Dma::default(),
            scr2: 0,
            int_mask: 0,
            bmap: [0; 16],
            memtiming: [0; 5],
            scc_clksel: 0,
            hc_latch: 0,
            hc_count: 0xFFFF,
            hc_enable: false,
            hc_period_start: 0,
            hc_irq: false,
            eventc: 0,
            enet,
            enet_tx: vec![],
            fdc: Fdc82077::default(),
            printer: [0; 16],
            mo: [0; 32],
            cycles: 0,
            vbl_clock: 0,
            sound_clock: 0,
            audio: AudioPath::default(),
            sound_last: (0, 0),
            sound_phase: false,
            power_key_until: 0,
            speed: EmulatorSpeed::Accurate,
            vblank_time: Instant::now(),
            speed_time: Instant::now(),
            speed_cycles: 0,
            effective_speed: 1.0,
            mouse_mode: machine.mouse_mode,
            reset_request: false,
        }
    }

    fn usec(&self) -> Ticks {
        self.cycles / CYCLES_PER_US
    }

    // --- Memory ---

    fn ram_index(&self, addr: Address) -> Option<usize> {
        if self.cvideo.is_some() {
            // Four 8 MB windows from 0x04000000; above them, nothing
            let bank = ((addr - 0x0400_0000) as usize) / COLOR_BANK_SIZE;
            if bank >= self.banks {
                return None;
            }
            let idx = bank * COLOR_BANK_SIZE + (addr as usize & (COLOR_BANK_SIZE - 1));
            return (idx < self.ram.len()).then_some(idx);
        }
        let bank = ((addr >> 24) & 3) as usize;
        if bank >= self.banks.max(2) || self.bank_size == 0 {
            return None;
        }
        Some(bank * self.bank_size + (addr as usize & (self.bank_size - 1)))
    }

    fn cvram_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let v = self.cvideo.as_ref()?;
        let idx = addr as usize & (video_color::VRAM_SIZE - 1);
        Some(
            v.vram[idx..idx + len as usize]
                .iter()
                .fold(0, |v, &b| (v << 8) | u32::from(b)),
        )
    }

    fn cvram_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let v = self.cvideo.as_mut()?;
        let idx = addr as usize & (video_color::VRAM_SIZE - 1);
        v.vram[idx..idx + len as usize].copy_from_slice(&val.to_be_bytes()[4 - len as usize..]);
        Some(())
    }

    fn ram_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let Some(idx) = self.ram_index(addr) else {
            // Empty bank: the address
            return Some(match len {
                4 => addr,
                2 => addr & 0xFFFF,
                _ => addr & 0xFF,
            });
        };
        Some(
            self.ram[idx..idx + len as usize]
                .iter()
                .fold(0, |v, &b| (v << 8) | u32::from(b)),
        )
    }

    fn ram_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        if let Some(idx) = self.ram_index(addr) {
            self.ram[idx..idx + len as usize]
                .copy_from_slice(&val.to_be_bytes()[4 - len as usize..]);
        }
        Some(())
    }

    fn rom_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let idx = addr as usize & 0x1FFFF;
        Some(
            self.rom[idx..idx + len as usize]
                .iter()
                .fold(0, |v, &b| (v << 8) | u32::from(b)),
        )
    }

    fn ignore_write(&mut self, _addr: Address, _len: u32, _val: u32) -> Option<()> {
        Some(())
    }

    fn vram_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let idx = addr as usize & (VRAM_SIZE - 1);
        Some(
            self.video.vram[idx..idx + len as usize]
                .iter()
                .fold(0, |v, &b| (v << 8) | u32::from(b)),
        )
    }

    fn vram_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let idx = addr as usize & (VRAM_SIZE - 1);
        self.video.vram[idx..idx + len as usize]
            .copy_from_slice(&val.to_be_bytes()[4 - len as usize..]);
        Some(())
    }

    fn mwf_read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        let f = if addr < 0x1000_0000 {
            (addr >> 24) & 3
        } else {
            (addr >> 26) & 3
        };
        Some(if f == 0 { 0xFFFF_FFFF } else { 0 })
    }

    fn mwf_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let bytes = val.to_be_bytes();
        for i in 0..len {
            let a = addr + i;
            let new = bytes[(4 - len + i) as usize];
            if a < 0x1000_0000 {
                let f = (a >> 24) & 3;
                let idx = a as usize & (VRAM_SIZE - 1);
                self.video.vram[idx] = mwf_byte(f, self.video.vram[idx], new);
            } else {
                let f = (a >> 26) & 3;
                if let Some(idx) = self.ram_index(0x0400_0000 + (a & 0x03FF_FFFF)) {
                    self.ram[idx] = mwf_byte(f, self.ram[idx], new);
                }
            }
        }
        Some(())
    }

    fn bmap_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let mut v = 0;
        for a in addr..addr + len {
            let reg = ((a >> 2) & 0xF) as usize;
            let mut r = if reg == 4 || reg == 5 {
                0
            } else {
                self.bmap[reg]
            };
            if reg == 2 {
                // No parity: the probe bit reads back 0
                r &= !0x8000_0000;
            }
            if reg == 13 {
                // DATA bit 29: twisted-pair link, active low. None: software stays on thin
                // wire, which is the live path here
                r |= 0x2000_0000;
            }
            v = (v << 8) | ((r >> (8 * (3 - (a & 3)))) & 0xFF);
        }
        Some(v)
    }

    fn bmap_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        for (i, a) in (addr..addr + len).enumerate() {
            let reg = ((a >> 2) & 0xF) as usize;
            let sh = 8 * (3 - (a & 3));
            let b = (val >> (8 * (len - 1 - i as u32))) & 0xFF;
            self.bmap[reg] = (self.bmap[reg] & !(0xFF << sh)) | (b << sh);
        }
        Some(())
    }

    // --- I/O ---

    fn io_read(&mut self, addr: Address, len: u32) -> Option<u32> {
        let v = self.io_read_inner(addr, len);
        trace!(target: "nextio", "R{} {:08X} = {:X?}", len, addr, v);
        v
    }

    fn io_write(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        trace!(target: "nextio", "W{} {:08X} <- {:08X}", len, addr, val);
        self.io_write_inner(addr, len, val)
    }

    fn io_read_inner(&mut self, addr: Address, len: u32) -> Option<u32> {
        let off = addr & 0x1FFFF;
        // 32-bit registers
        if let Some(v) = self.io_read_reg32(off & !3) {
            let sh = 8 * (4 - (off & 3) - len);
            let mask = if len == 4 { !0 } else { (1 << (8 * len)) - 1 };
            return Some((v >> sh) & mask);
        }
        (addr..addr + len).try_fold(0, |v, a| {
            Some((v << 8) | u32::from(self.io_read_byte(a & 0x1FFFF)?))
        })
    }

    fn io_write_inner(&mut self, addr: Address, len: u32, val: u32) -> Option<()> {
        let off = addr & 0x1FFFF;
        if self.io_write_reg32(off, len, val) {
            return Some(());
        }
        for (i, a) in (addr..addr + len).enumerate() {
            let b = (val >> (8 * (len - 1 - i as u32))) as u8;
            self.io_write_byte(a & 0x1FFFF, b)?;
        }
        Some(())
    }

    fn int_status(&mut self) -> u32 {
        let mut s = 0;
        if self.kms.nmi() {
            s |= INT_NMI;
        }
        if self.hc_irq {
            s |= INT_TIMER;
        }
        if self.dma.irq(CH_ENETTX) {
            s |= INT_ENETX_DMA;
        }
        if self.dma.irq(dma::CH_ENETRX) {
            s |= INT_ENETR_DMA;
        }
        if self.dma.irq(CH_SCSI) {
            s |= INT_SCSI_DMA;
        }
        if self.dma.irq(CH_SOUNDOUT) {
            s |= INT_SOUNDOUT_DMA;
        }
        for (c, bit) in [
            (0x05, 25),
            (0x09, 24),
            (0x08, 22),
            (0x0C, 21),
            (0x0D, 20),
            (0x1D, 19),
            (0x1C, 18),
        ] {
            if self.dma.irq(c) {
                s |= 1 << bit;
            }
        }
        if self.scc.get_irq() {
            s |= INT_SCC;
        }
        if self.scsi.get_irq() && self.scsi_ctl & SCSICTL_INTENB != 0 {
            s |= INT_SCSI;
        }
        if self.enet.tint() {
            s |= INT_ENETX;
        }
        if self.enet.rint() {
            s |= INT_ENETR;
        }
        if self.dma.irq(CH_VIDEO) {
            s |= INT_VIDEO;
        }
        if self.cvideo.as_ref().is_some_and(|v| v.vbl_pending) {
            s |= INT_C16VIDEO;
        }
        if self.kms.irq_kbd() {
            s |= INT_KBD;
        }
        if self.fdc.irq() {
            s |= INT_FLOPPY;
        }
        if self.cycles < self.power_key_until {
            s |= INT_POWER;
        }
        if self.scr2 & SCR2_SOFTINT2 != 0 {
            s |= INT_SOFT1;
        }
        if self.scr2 & SCR2_SOFTINT1 != 0 {
            s |= INT_SOFT0;
        }
        s
    }

    fn scr2_read(&self) -> u32 {
        let mut v = self.scr2 & !SCR2_RTDATA;
        if self.rtc.data_out() {
            v |= SCR2_RTDATA;
        }
        v
    }

    fn io_read_reg32(&mut self, off: u32) -> Option<u32> {
        Some(match off {
            0x00000..=0x001FF if off & 0xF == 0 => self.dma.ch[(off >> 4) as usize].csr,
            0x04000..=0x041FF => self.dma.ptr[((off - 0x4000) >> 2) as usize],
            0x04200..=0x043FF => self.dma.ptr[((off - 0x4200) >> 2) as usize],
            0x07000 => self.int_status(),
            0x07800 => self.int_mask,
            0x0C000 | 0x0C800 if self.cvideo.is_some() => SCR1_COLOR,
            0x0C000 | 0x0C800 => SCR1,
            0x0D000 => self.scr2_read(),
            0x0D800 => 0,
            0x18004 => self.scc_clksel,
            _ => return None,
        })
    }

    fn io_write_reg32(&mut self, off: u32, len: u32, val: u32) -> bool {
        let base = off & !3;
        let merge = |old: u32| -> u32 {
            if len == 4 {
                val
            } else {
                let sh = 8 * (4 - (off & 3) - len);
                let mask = ((1u64 << (8 * len)) - 1) as u32;
                (old & !(mask << sh)) | ((val & mask) << sh)
            }
        };
        match base {
            0x00000..=0x001FF if base & 0xF == 0 => {
                let v = merge(0);
                self.dma.write_csr((base >> 4) as usize, v);
            }
            0x04000..=0x041FF => {
                let i = ((base - 0x4000) >> 2) as usize;
                let v = merge(self.dma.ptr[i]);
                self.dma.write_ptr(i, v, false);
            }
            0x04200..=0x043FF => {
                let i = ((base - 0x4200) >> 2) as usize;
                let v = merge(self.dma.ptr[i]);
                self.dma.write_ptr(i, v, true);
            }
            0x07000 => (),
            0x07800 => self.int_mask = merge(self.int_mask) | MASK_FORCED,
            0x0C000 | 0x0C800 | 0x0D800 => (),
            0x0D000 => {
                let old = self.scr2;
                self.scr2 = merge(self.scr2);
                if (old ^ self.scr2) & 0x0700 != 0 {
                    self.rtc.write_scr2(self.scr2);
                }
            }
            0x18004 => self.scc_clksel = merge(self.scc_clksel),
            _ => return false,
        }
        true
    }

    fn io_read_byte(&mut self, off: u32) -> Option<u8> {
        Some(match off {
            0x06000..=0x0600F => self.enet.read((off & 0xF) as usize),
            0x06010..=0x06014 => self.memtiming[(off - 0x6010) as usize],
            0x08000..=0x08007 => 0,
            0x0E000..=0x0E00F => self.kms.read(off),
            0x0F000..=0x0F00F => self.printer[(off & 0xF) as usize],
            0x10000..=0x10003 => self.video.brightness,
            0x12000..=0x1201F => self.mo[(off & 0x1F) as usize],
            0x14000..=0x1400F => match off & 0xF {
                9 | 0xA => 0,
                0xC..=0xF => 1,
                r => self.scsi.read(r << 4).unwrap_or(0),
            },
            0x14020 => self.scsi_ctl,
            0x14021 => self.scsi_stat,
            0x14100..=0x14108 => self.fdc.read(off & 0xF),
            0x16000 => (self.hc_current() >> 8) as u8,
            0x16001 => self.hc_current() as u8,
            0x16004 => {
                self.hc_irq = false;
                if self.hc_enable { 0x80 } else { 0 }
            }
            0x16002..=0x16007 => 0,
            0x18000..=0x18003 => self.scc.read(off & 3).unwrap_or(0),
            0x18100..=0x18103 if self.cvideo.is_some() => {
                self.cvideo.as_mut().unwrap().ramdac.read(off & 3)
            }
            0x18180 if self.cvideo.is_some() => self.cvideo.as_ref().unwrap().cmd,
            0x18190..=0x1819F if self.cvideo.is_some() => self.warp9c[(off & 0xF) as usize],
            0x1A000 => {
                self.eventc = (self.usec() & 0xFFFFF) as u32;
                (self.eventc >> 24) as u8
            }
            0x1A001..=0x1A003 => (self.eventc >> (8 * (3 - (off & 3)))) as u8,
            _ => {
                warn!("NeXT: read of unknown I/O {:05X}", off);
                return None;
            }
        })
    }

    fn io_write_byte(&mut self, off: u32, val: u8) -> Option<()> {
        match off {
            0x06000..=0x0600F => self.enet.write((off & 0xF) as usize, val),
            0x06010..=0x06014 => self.memtiming[(off - 0x6010) as usize] = val,
            0x08000..=0x08007 => (),
            0x0E000..=0x0E00F => self.kms.write(off, val),
            0x0F000..=0x0F00F => self.printer[(off & 0xF) as usize] = val,
            // Once powered off, the screen stays dark
            0x10000..=0x10003 if !self.rtc.power_off => self.video.brightness = val,
            0x10000..=0x10003 => (),
            0x12000..=0x1201F => self.mo[(off & 0x1F) as usize] = val,
            0x14000..=0x1400F => match off & 0xF {
                9..=0xA | 0xC..=0xF => (),
                r => {
                    self.scsi.write(r << 4, val);
                }
            },
            0x14020 => {
                if val & SCSICTL_RESET != 0 {
                    self.scsi.reset();
                }
                if val & SCSICTL_FLUSH != 0 {
                    self.scsi_flush();
                }
                self.scsi_ctl = val;
            }
            0x14021 => self.scsi_stat = val,
            0x14100..=0x14108 => self.fdc.write(off & 0xF, val),
            0x16000 => self.hc_latch = (self.hc_latch & 0xFF) | (u16::from(val) << 8),
            0x16001 => self.hc_latch = (self.hc_latch & 0xFF00) | u16::from(val),
            0x16004 => {
                if val & 0x40 != 0 {
                    self.hc_count = self.hc_latch;
                    self.hc_period_start = self.usec();
                }
                let en = val & 0x80 != 0;
                if !en && self.hc_enable {
                    self.hc_count = self.hc_current();
                } else if en && !self.hc_enable {
                    self.hc_period_start = self.usec();
                }
                self.hc_enable = en;
                self.hc_irq = false;
            }
            0x16002..=0x16007 => (),
            0x18000..=0x18003 => {
                self.scc.write(off & 3, val);
            }
            0x18100..=0x18103 if self.cvideo.is_some() => {
                self.cvideo.as_mut().unwrap().ramdac.write(off & 3, val);
            }
            0x18180 if self.cvideo.is_some() => self.cvideo.as_mut().unwrap().write_cmd(val),
            0x18190..=0x1819F if self.cvideo.is_some() => self.warp9c[(off & 0xF) as usize] = val,
            0x1A000..=0x1A003 => (),
            _ => {
                warn!("NeXT: write of unknown I/O {:05X} {:02X}", off, val);
                return None;
            }
        }
        Some(())
    }

    /// The hardclock's count now
    fn hc_current(&self) -> u16 {
        if !self.hc_enable || self.hc_count == 0 {
            return self.hc_count;
        }
        let elapsed = (self.usec() - self.hc_period_start).min(u64::from(self.hc_count));
        self.hc_count - elapsed as u16
    }

    fn io_cycle(&mut self, acc: BusAccess<Bus68040>) -> BusResponse {
        if acc.pending > 0 {
            return BusResponse::Stall(0);
        }
        bus_access_long(acc, 2, self, Self::io_read, Self::io_write)
    }

    // --- DMA transfers ---

    fn dma_mem_write(&mut self, addr: Address, data: &[u8]) -> bool {
        for (a, &b) in (addr..).zip(data) {
            match a >> 24 {
                0x04..=0x07 => match self.ram_index(a) {
                    Some(i) => self.ram[i] = b,
                    None => return false,
                },
                0x0B if self.cvideo.is_none() => self.video.vram[a as usize & (VRAM_SIZE - 1)] = b,
                0x2C if self.cvideo.is_some() => {
                    self.cvideo.as_mut().unwrap().vram[a as usize & (video_color::VRAM_SIZE - 1)] =
                        b;
                }
                _ => return false,
            }
        }
        true
    }

    fn dma_mem_read(&self, addr: Address, data: &mut [u8]) -> bool {
        for (a, b) in (addr..).zip(data.iter_mut()) {
            *b = match a >> 24 {
                0x04..=0x07 => match self.ram_index(a) {
                    Some(i) => self.ram[i],
                    None => return false,
                },
                0x0B if self.cvideo.is_none() => self.video.vram[a as usize & (VRAM_SIZE - 1)],
                0x2C if self.cvideo.is_some() => {
                    self.cvideo.as_ref().unwrap().vram[a as usize & (video_color::VRAM_SIZE - 1)]
                }
                0x00 | 0x01 => self.rom[a as usize & 0x1FFFF],
                _ => return false,
            };
        }
        true
    }

    fn dma_bus_error(&mut self, c: usize) {
        warn!(
            "NeXT DMA: bus error on channel {:02X} at {:08X}",
            c,
            self.dma.next(c)
        );
        self.dma.ch[c].csr &= !dma::CSR_ENABLE;
        self.dma.ch[c].csr |= CSR_BUSEXC | dma::CSR_COMPLETE;
    }

    /// Writes the buffered bytes of a dev->mem channel to memory
    fn dma_drain_line(&mut self, c: usize) {
        let next = self.dma.next(c);
        let from = (next & 15) as usize;
        let to = self.dma.ch[c].pos;
        if to > from {
            let data = self.dma.ch[c].buf[from..to].to_vec();
            if !self.dma_mem_write(next, &data) {
                self.dma_bus_error(c);
                return;
            }
            self.dma.set_next(c, next + (to - from) as u32);
        }
        self.dma.ch[c].pos = 0;
        if self.dma.next(c) >= self.dma.limit(c) {
            self.dma.buffer_end(c, next);
        }
        self.dma.ch[c].pos = (self.dma.next(c) & 15) as usize;
    }

    /// The device on the shared SCSI/floppy channel wants a transfer: the 82077 when the
    /// floppy control register gives it the channel, else the ESP
    fn dma_dev_drq(&self) -> bool {
        if self.fdc.owns_dma() {
            self.fdc.drq()
        } else {
            self.scsi.get_drq()
        }
    }

    fn dma_dev_read(&mut self) -> u8 {
        if self.fdc.owns_dma() {
            self.fdc.dack_read()
        } else {
            self.scsi.dack_read()[0]
        }
    }

    fn dma_dev_write(&mut self, b: u8) {
        if self.fdc.owns_dma() {
            self.fdc.dack_write(b);
        } else {
            self.scsi.dack_write([b, 0]);
        }
    }

    fn scsi_dma(&mut self) {
        let c = CH_SCSI;
        if self.scsi_ctl & SCSICTL_DMAMOD == 0 {
            return;
        }
        let mut n = 0;
        while (self.dma.enabled(c) || self.dma.holds_bytes_for_device(c))
            && self.dma_dev_drq()
            && n < 4096
        {
            n += 1;
            if self.dma.dev_to_mem(c) {
                if self.dma.next(c) >= self.dma.limit(c) {
                    self.dma.buffer_end(c, self.dma.next(c));
                    continue;
                }
                let b = self.dma_dev_read();
                let ch = &mut self.dma.ch[c];
                if ch.end != 0 {
                    // The buffer still has a line that went to the device, and the guest turned
                    // the channel around without INITBUF: drop it
                    ch.pos = 0;
                    ch.end = 0;
                }
                if ch.pos < (self.dma.ptr[c * 4] & 15) as usize {
                    ch.pos = (self.dma.ptr[c * 4] & 15) as usize;
                }
                let line = self.dma.next(c) & !15;
                let limit = self.dma.limit(c);
                let ch = &mut self.dma.ch[c];
                ch.buf[ch.pos] = b;
                ch.pos += 1;
                if ch.pos == 16 || line + ch.pos as u32 >= limit {
                    self.dma_drain_line(c);
                }
            } else {
                if self.dma.ch[c].pos >= self.dma.ch[c].end {
                    let next = self.dma.next(c);
                    let limit = self.dma.limit(c);
                    if next >= limit {
                        break;
                    }
                    let line_end = ((next & !15) + 16).min(limit);
                    let cnt = (line_end - next) as usize;
                    let mut data = [0u8; 16];
                    if !self.dma_mem_read(next, &mut data[..cnt]) {
                        self.dma_bus_error(c);
                        break;
                    }
                    let ch = &mut self.dma.ch[c];
                    ch.buf[..cnt].copy_from_slice(&data[..cnt]);
                    ch.pos = 0;
                    ch.end = cnt;
                    self.dma.set_next(c, line_end);
                    if line_end >= limit {
                        self.dma.buffer_end(c, next);
                    }
                }
                let ch = &mut self.dma.ch[c];
                let b = ch.buf[ch.pos];
                ch.pos += 1;
                self.dma_dev_write(b);
            }
        }
    }

    fn scsi_flush(&mut self) {
        let c = CH_SCSI;
        if !self.dma.enabled(c) || !self.dma.dev_to_mem(c) || self.dma.next(c) >= self.dma.limit(c)
        {
            return;
        }
        let next = self.dma.next(c);
        let from = (next & 15) as usize;
        let ch = &self.dma.ch[c];
        let mut data = [0u8; 4];
        for (i, d) in data.iter_mut().enumerate() {
            if from + i < ch.pos {
                *d = ch.buf[from + i];
            }
        }
        if !self.dma_mem_write(next, &data) {
            self.dma_bus_error(c);
            return;
        }
        self.dma.set_next(c, next + 4);
        if self.dma.ch[c].pos < from + 4 {
            self.dma.ch[c].pos = from + 4;
        }
        if self.dma.next(c) >= self.dma.limit(c) {
            self.dma.buffer_end(c, next);
            self.dma.ch[c].pos = (self.dma.next(c) & 15) as usize;
        } else if self.dma.ch[c].pos >= 16 {
            self.dma.ch[c].pos = 0;
        }
    }

    /// One sample frame from the sound out channel: 16-bit stereo, big-endian, or silence when
    /// the channel has nothing
    fn sound_fetch(&mut self) -> (i16, i16) {
        let c = CH_SOUNDOUT;
        if !self.dma.enabled(c) {
            return (0, 0);
        }
        let next = self.dma.next(c);
        let limit = self.dma.limit(c);
        if next >= limit {
            self.dma.buffer_end(c, next);
            return (0, 0);
        }
        let mut b = [0u8; 4];
        if !self.dma_mem_read(next, &mut b) {
            self.dma_bus_error(c);
            return (0, 0);
        }
        self.dma.set_next(c, next + 4);
        if next + 4 >= limit {
            self.dma.buffer_end(c, next);
        }
        (
            i16::from_be_bytes([b[0], b[1]]),
            i16::from_be_bytes([b[2], b[3]]),
        )
    }

    /// Sound out at 44.1 kHz: the KMS pulls samples from DMA while sound out is on, at
    /// 22.05 kHz doubled in the doubling modes
    fn sound_tick(&mut self, ticks: Ticks) -> Result<()> {
        self.sound_clock += ticks * SOUND_RATE;
        while self.sound_clock >= BUS_FREQUENCY {
            self.sound_clock -= BUS_FREQUENCY;
            let (l, r) = if !self.kms.sound_out {
                (0, 0)
            } else if self.kms.sound_double && self.sound_phase {
                if self.kms.sound_zero_fill {
                    (0, 0)
                } else {
                    self.sound_last
                }
            } else {
                let frame = self.sound_fetch();
                self.sound_last = frame;
                frame
            };
            self.sound_phase = !self.sound_phase;
            // Queued at real speed, where the audio queue paces the machine, as the Macs do; in
            // Dynamic mode only while sound plays, as the compact Macs do
            let queue = match self.speed {
                EmulatorSpeed::Accurate => true,
                EmulatorSpeed::Dynamic => self.kms.sound_out || !self.audio.is_silent(),
                _ => false,
            };
            if queue {
                let (gl, gr) = (self.kms.gain(false), self.kms.gain(true));
                let samples = [(f32::from(l) * gl) as i16, (f32::from(r) * gr) as i16];
                self.audio.push(samples, Panning::STEREO, 0.0)?;
            }
        }
        Ok(())
    }

    /// BMAP DATA bits 31 and 28 clear: thin wire
    fn enet_thin(&self) -> bool {
        self.bmap[13] & 0x9000_0000 == 0
    }

    fn enet_dma(&mut self, ticks: Ticks) {
        self.enet_tx_dma();
        self.enet_rx_dma(ticks);
    }

    /// Receive: one frame per buffer, its end byte exact in SAVED_LIMIT, then RXSTAT OK. A frame
    /// takes its wire time before the next one comes.
    fn enet_rx_dma(&mut self, ticks: Ticks) {
        let c = CH_ENETRX;
        self.enet.rx_busy = self.enet.rx_busy.saturating_sub(ticks);
        if self.enet.rx_busy > 0 || !self.dma.enabled(c) || !self.dma.dev_to_mem(c) {
            return;
        }
        let Some(frame) = self.enet.next_frame(self.enet_thin()) else {
            return;
        };
        self.enet.rx_busy = frame.len() as Ticks * enet::TICKS_PER_BYTE;
        let mut start = self.dma.next(c);
        let mut at = start;
        let mut rest = &frame[..];
        while !rest.is_empty() {
            let limit = self.dma.limit(c);
            let n = (limit.saturating_sub(at) as usize).min(rest.len());
            if !self.dma_mem_write(at, &rest[..n]) {
                self.dma_bus_error(c);
                return;
            }
            at += n as u32;
            rest = &rest[n..];
            if !rest.is_empty() {
                // The buffer is full before the end of the frame: chain, or overflow
                self.dma.set_next(c, at);
                if self.dma.ch[c].csr & dma::CSR_SUPDATE == 0 {
                    self.dma.ch[c].csr &= !dma::CSR_ENABLE;
                    self.dma.ch[c].csr |= dma::CSR_COMPLETE;
                    self.enet.regs[enet::RXSTAT] |= enet::RXSTAT_OVERFLOW;
                    return;
                }
                self.dma.buffer_end(c, start);
                start = self.dma.next(c);
                at = start;
            }
        }
        self.dma.set_next(c, at);
        self.dma.buffer_end(c, start);
        self.enet.regs[enet::RXSTAT] |= enet::RXSTAT_OK;
    }

    /// Transmit: the frame ends 15 bytes before a LIMIT flagged with bit 31 (end of packet);
    /// a buffer without the flag holds the start of a frame. Based on observed behaviour.
    fn enet_tx_dma(&mut self) {
        let c = CH_ENETTX;
        if self.dma.enabled(c) {
            let next = self.dma.next(c);
            let eop = self.dma.limit(c) & 0x8000_0000 != 0;
            let limit = self.dma.limit(c) & 0x7FFF_FFFF;
            let end = if eop { limit.wrapping_sub(15) } else { limit }.max(next);
            let mut data = vec![0; (end - next) as usize];
            if !self.dma_mem_read(next, &mut data) {
                self.dma_bus_error(c);
                return;
            }
            self.enet_tx.extend_from_slice(&data);
            if eop {
                let frame = std::mem::take(&mut self.enet_tx);
                let thin = self.enet_thin();
                self.enet.transmit(frame, thin);
            }
            self.dma.set_next(c, end);
            self.dma.ptr[c * 4 - 3] = self.dma.limit(c);
            self.dma.ptr[c * 4 - 4] = next;
            let ch = &mut self.dma.ch[c];
            if ch.csr & dma::CSR_SUPDATE != 0 {
                self.dma.ptr[c * 4] = self.dma.ptr[c * 4 + 2];
                self.dma.ptr[c * 4 + 1] = self.dma.ptr[c * 4 + 3];
                self.dma.ch[c].csr &= !dma::CSR_SUPDATE;
            } else {
                ch.csr &= !dma::CSR_ENABLE;
            }
            self.dma.ch[c].csr |= dma::CSR_COMPLETE;
        }
    }

    // --- Interface to the emulator ---

    pub fn after_deserialize(&mut self) {}

    pub fn model(&self) -> MacModel {
        self.model
    }

    pub fn get_effective_speed(&self) -> f64 {
        self.effective_speed
    }

    pub fn set_audio_provider(&mut self, provider: &mut dyn AudioProvider) -> Result<()> {
        let sink = provider
            .create_stream(
                SOUND_RATE as i32,
                AUDIO_CHANNELS as u8,
                AUDIO_BUFFER_SAMPLES as u16,
            )
            .unwrap_or_else(|_| null_audio_sink());
        self.audio.set_sink(sink);
        Ok(())
    }

    /// The power key, pressed and released after a moment: on this board it drives interrupt
    /// status bit 2 while held
    pub fn power_key(&mut self) {
        self.power_key_until = self.cycles + POWER_KEY_HOLD;
    }

    pub fn set_speed(&mut self, speed: EmulatorSpeed) {
        self.speed = speed;
        // Accurate mode keeps to real time from here on: it doesn't wait for the emulated time
        // gained in a faster mode
        self.speed_time = Instant::now();
        self.speed_cycles = self.cycles;
    }

    pub fn set_overclock(&mut self, _bus_frequency: Option<u64>) {}

    pub fn progkey(&mut self) {
        self.kms.nmi_now();
    }

    /// The SCSI bus
    pub(crate) fn scsi_mut(&mut self) -> Option<&mut ScsiBus> {
        Some(self.scsi.bus_mut())
    }

    /// Finishes the SCSI command in flight, if any
    pub(crate) fn scsi_settle(&mut self) {
        self.scsi.settle();
    }

    pub(crate) fn bus_ops(&mut self, bus: &str) -> Option<&mut dyn BusOps> {
        match bus {
            bus_id::SCSI => Some(self.scsi.bus_mut()),
            bus_id::BUILT_IN => Some(self),
            bus_id::SWIM => Some(&mut self.fdc),
            _ => None,
        }
    }

    pub fn mouse_mode(&self) -> MouseMode {
        self.mouse_mode
    }

    pub fn set_mouse_mode(&mut self, mode: MouseMode) {
        self.mouse_mode = mode;
    }

    /// In absolute mouse mode the tablet takes the pointer, once its driver has started it
    fn tablet_in_use(&mut self) -> Option<&mut Tablet> {
        if self.mouse_mode != MouseMode::Absolute {
            return None;
        }
        self.tablet.as_mut().filter(|tablet| tablet.active())
    }

    pub fn mouse_update_rel(&mut self, relx: i16, rely: i16, button: Option<bool>) {
        if let Some(tablet) = self.tablet_in_use() {
            if let Some(down) = button {
                tablet.button(down);
            }
            return;
        }
        self.kms.mouse_event(relx.into(), rely.into(), button);
    }

    /// The right button is always the mouse's: NeXTSTEP's driver ignores the other buttons of
    /// the tablet, based on observed behaviour
    pub fn mouse_right_button(&mut self, down: bool) {
        self.kms.right_button(down);
    }

    /// Absolute mouse mode: the tablet's position. Nothing moves until its driver runs.
    pub fn mouse_update_abs(&mut self, x: u16, y: u16, _raw: (u16, u16)) -> Option<AbsoluteMouse> {
        if let Some(tablet) = self.tablet_in_use() {
            tablet.move_to(x, y, video::WIDTH as u16, video::HEIGHT as u16);
        }
        None
    }

    #[allow(non_snake_case)]
    pub fn display_from_Mac_AuxDCE(&self, _s: u8, _id: u8) -> Option<(String, String, usize)> {
        None
    }

    pub fn keyboard_event(&mut self, ke: KeyEvent) {
        self.kms.key_event(ke);
    }

    pub fn input_release_all(&mut self) {
        self.kms.release_all();
        if let Some(tablet) = self.tablet.as_mut() {
            tablet.button(false);
        }
    }

    pub fn persist_pram(&mut self, path: &Path) {
        self.rtc.load_pram(path);
    }

    pub fn set_datetime(&mut self, dt: chrono::NaiveDateTime) {
        self.rtc.set_datetime(dt);
    }

    fn compute_irq(&mut self) -> Option<u8> {
        let status = self.int_status();
        let pending = status & (self.int_mask | INT_NMI | (1 << 30));
        if pending == 0 {
            return None;
        }
        let top = 31 - pending.leading_zeros();
        Some(match top {
            30..=31 => 7,
            29 if self.scr2 & SCR2_TIMER_IPL7 != 0 => 7,
            18..=29 => 6,
            15..=17 => 5,
            14 => 4,
            2..=13 => 3,
            1 => 2,
            _ => 1,
        })
    }
}

impl BusOps for NextStationBus {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        match slot {
            built_in::VIDEO => match &mut self.cvideo {
                Some(v) => Some(v.as_mut()),
                None => Some(&mut self.video),
            },
            #[cfg(feature = "ethernet")]
            built_in::ETHERNET => Some(&mut self.enet),
            _ => None,
        }
    }
}

impl Bus<Address, Byte> for NextStationBus {
    type Cpu = Bus68040;

    fn get_mask(&self) -> Address {
        0xFFFF_FFFF
    }

    fn access(&mut self, acc: BusAccess<Bus68040>) -> Result<BusResponse> {
        let addr = acc.addr;
        let mut resp = match addr >> 24 {
            0x00 | 0x01 => bus_access_long(acc, 0, self, Self::rom_read, Self::ignore_write),
            0x02 => match (addr >> 16) & 0xFF {
                0x00 | 0x01 | 0x10 | 0x11 => self.io_cycle(acc),
                0x0C => bus_access_long(acc, 0, self, Self::bmap_read, Self::bmap_write),
                _ => BusResponse::BusError,
            },
            0x82 if (addr >> 16) & 0xFF == 0x0C => {
                bus_access_long(acc, 0, self, Self::bmap_read, Self::bmap_write)
            }
            0x04..=0x07 => bus_access_long(acc, 0, self, Self::ram_read, Self::ram_write),
            // The colour station has no MWF windows
            0x0B if self.cvideo.is_none() => {
                bus_access_long(acc, 0, self, Self::vram_read, Self::vram_write)
            }
            0x0C..=0x1F if self.cvideo.is_none() => {
                bus_access_long(acc, 0, self, Self::mwf_read, Self::mwf_write)
            }
            0x2C if self.cvideo.is_some() => {
                bus_access_long(acc, 0, self, Self::cvram_read, Self::cvram_write)
            }
            _ => BusResponse::BusError,
        };
        if resp == BusResponse::BusError {
            debug!(
                "NeXT bus error ({}) at {:08X}",
                if acc.write { "write" } else { "read" },
                addr
            );
        }
        if acc.burst
            && let BusResponse::Ack { burst_reject, .. } = &mut resp
        {
            *burst_reject = false;
        }
        Ok(resp)
    }

    fn reset(&mut self, hard: bool) -> Result<bool> {
        if hard {
            self.ram.fill(0);
        }
        self.scr2 = 0;
        self.int_mask = 0;
        self.bmap = [0; 16];
        self.dma = Dma::default();
        self.scsi.reset();
        self.fdc.reset();
        self.scsi_ctl = 0;
        self.hc_enable = false;
        self.hc_irq = false;
        self.hc_count = 0xFFFF;
        self.scc = Scc::new(3_686_400);
        if let Some(tablet) = self.tablet.as_mut() {
            *tablet = Tablet::default();
        }
        self.kms = Kms::new();
        self.enet.reset();
        self.enet_tx.clear();
        self.rtc.power_off = false;
        if let Some(v) = &mut self.cvideo {
            v.cmd = 0;
            v.vbl_pending = false;
            v.dark = false;
        }
        Ok(false)
    }

    fn take_reset_request(&mut self) -> bool {
        std::mem::take(&mut self.reset_request)
    }

    fn localtalk_poll_needed(&self) -> bool {
        self.scc.localtalk_poll_needed(SccCh::B)
    }
}

impl Tickable for NextStationBus {
    fn tick(&mut self, ticks: Ticks, _: ()) -> Result<Ticks> {
        struct Ctx {
            speed: EmulatorSpeed,
        }
        impl EmuContext for Ctx {
            fn speed(&self) -> EmulatorSpeed {
                self.speed
            }
            fn bus_frequency(&self) -> Ticks {
                BUS_FREQUENCY
            }
        }
        let ctx = &Ctx { speed: self.speed };

        self.cycles += ticks;
        let now = self.usec();
        self.rtc.emu_seconds = self.cycles / BUS_FREQUENCY;

        // Hardclock
        while self.hc_enable && self.hc_count > 0 {
            let expiry = self.hc_period_start + u64::from(self.hc_count);
            if now < expiry {
                break;
            }
            // Expired: interrupt, and reload from the latch
            self.hc_irq = true;
            self.hc_period_start = expiry;
            self.hc_count = self.hc_latch;
        }

        self.scc.tick(ticks, BUS_FREQUENCY);
        if let Some(tablet) = self.tablet.as_mut() {
            for val in self.scc.take_tx(SccCh::B) {
                tablet.receive(val);
            }
            // A byte goes only to an idle receiver, so none is lost or overruns the guest
            let ready = self.scc.rx_idle(SccCh::B);
            if let Some(val) = tablet.tick(ticks, BUS_FREQUENCY, ready) {
                self.scc.push_rx(SccCh::B, &[val]);
            }
        }
        self.scsi.tick(ticks, ctx)?;
        self.fdc.tick(ticks);
        self.scsi_dma();
        self.sound_tick(ticks)?;
        self.enet_dma(ticks);

        if self.kms.nmi_reset_request {
            self.kms.nmi_reset_request = false;
            self.reset_request = true;
        }

        // Powered off by the RTC: the screen goes dark, so the user knows it is safe to quit
        if self.rtc.power_off && self.video.brightness & 0x40 != 0 {
            info!("NeXT: powered off, blanking the screen");
            self.video.brightness = 0;
            self.video.render()?;
        }
        if let Some(v) = &mut self.cvideo
            && self.rtc.power_off
            && !v.dark
        {
            info!("NeXT: powered off, blanking the screen");
            v.dark = true;
            v.render()?;
        }

        // The mouse event of this VBL, just before it (see kms.rs)
        if self.vbl_clock < VBL_PERIOD - MOUSE_LEAD
            && self.vbl_clock + ticks >= VBL_PERIOD - MOUSE_LEAD
        {
            self.kms.mouse_poll();
        }

        // VBL
        self.vbl_clock += ticks;
        if self.vbl_clock >= VBL_PERIOD {
            self.vbl_clock -= VBL_PERIOD;
            if self.dma.limit(CH_VIDEO) == 0xEA {
                self.dma.ch[CH_VIDEO].csr |= dma::CSR_COMPLETE;
            }
            if let Some(v) = &mut self.cvideo {
                v.vbl();
                if v.frame_wanted() {
                    v.render()?;
                }
            } else if self.video.frame_wanted() {
                self.video.render()?;
            }
            match self.speed {
                EmulatorSpeed::Video => {
                    let frametime = self.vblank_time.elapsed().as_micros() as u64;
                    const DESIRED: u64 = 1_000_000 * 100 / 6838;
                    self.vblank_time = Instant::now();
                    if frametime < DESIRED {
                        thread::sleep(Duration::from_micros(DESIRED - frametime));
                    }
                }
                EmulatorSpeed::FastForward(max_speed) => {
                    let frametime = self.vblank_time.elapsed().as_micros() as u64;
                    let desired = (1_000_000.0 * 100.0 / (6838.0 * max_speed)) as u64;
                    self.vblank_time = Instant::now();
                    if frametime < desired {
                        thread::sleep(Duration::from_micros(desired - frametime));
                    }
                }
                EmulatorSpeed::Accurate => {
                    // Real time
                    let emu =
                        Duration::from_micros((self.cycles - self.speed_cycles) / CYCLES_PER_US);
                    let real = self.speed_time.elapsed();
                    if emu > real {
                        thread::sleep(emu - real);
                    }
                }
                _ => {}
            }
            let real = self.speed_time.elapsed();
            if real >= Duration::from_secs(1) {
                let emu = (self.cycles - self.speed_cycles) as f64 / BUS_FREQUENCY as f64;
                self.effective_speed = emu / real.as_secs_f64();
                self.speed_time = Instant::now();
                self.speed_cycles = self.cycles;
            }
        }
        Ok(ticks)
    }
}

impl IrqSource for NextStationBus {
    fn get_irq(&mut self) -> Option<u8> {
        self.compute_irq()
    }
}

impl InspectableBus<Address, Byte> for NextStationBus {
    fn inspect_read(&mut self, addr: Address) -> Option<Byte> {
        match addr >> 24 {
            0x00 | 0x01 => Some(self.rom[addr as usize & 0x1FFFF]),
            0x04..=0x07 => self.ram_index(addr).map(|i| self.ram[i]),
            0x0B if self.cvideo.is_none() => Some(self.video.vram[addr as usize & (VRAM_SIZE - 1)]),
            0x2C => self
                .cvideo
                .as_ref()
                .map(|v| v.vram[addr as usize & (video_color::VRAM_SIZE - 1)]),
            _ => None,
        }
    }

    fn inspect_write(&mut self, addr: Address, val: Byte) -> Option<()> {
        match addr >> 24 {
            0x04..=0x07 => {
                let i = self.ram_index(addr)?;
                self.ram[i] = val;
                Some(())
            }
            0x0B if self.cvideo.is_none() => {
                self.video.vram[addr as usize & (VRAM_SIZE - 1)] = val;
                Some(())
            }
            0x2C => {
                let v = self.cvideo.as_mut()?;
                v.vram[addr as usize & (video_color::VRAM_SIZE - 1)] = val;
                Some(())
            }
            _ => None,
        }
    }

    fn inspect_read_bulk(&mut self, addr: Address, out: &mut [Byte]) -> InspectRun {
        inspect_read_bytes(self, addr, out, 1 << 16)
    }

    fn inspect_generation(&self) -> u32 {
        0
    }
}

impl Debuggable for NextStationBus {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::dbgprop_nest;
        use crate::debuggable::*;
        vec![dbgprop_nest!("SCSI controller (NCR 53C90A)", self.scsi)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::floppy_manager::{AnyFloppyDisk, FloppyDisk, FloppyDiskMut};
    use crate::devices::{FloppyFunction, MadeDevice};
    use snow_floppy::{FloppySectorData, FloppyType};

    #[test]
    fn a_floppy_write_gets_the_last_line_of_its_dma_buffer() {
        const START: u32 = 0x0400_1000;
        let rom = vec![0; 0x20000];
        let machine = MachineConfig::new(&rom, MacModel::NeXTstation);
        let mut bus = NextStationBus::new(&machine, &[]);
        let drive = MadeDevice::NextFloppy(Box::default());
        bus.fdc.attach("1", drive).unwrap();
        let data = vec![0; FloppyType::Mfm144M.get_logical_size()];
        let sectors = FloppySectorData::new(&data, "test").unwrap();
        let disk = AnyFloppyDisk::Sectors(Box::new(FloppyDisk::sectors(sectors, None, false)));
        assert!(FloppyFunction::insert(&mut bus.fdc.drive, disk).is_ok());

        // A DMA buffer of one sector and no more
        assert!(bus.dma_mem_write(START, &[0x55; 512]));
        bus.io_write_reg32(0x4210, 4, START);
        bus.io_write_reg32(0x4014, 4, START + 512);
        bus.io_write_reg32(0x0010, 4, 0x0001_0000);
        bus.fdc.write(8, crate::next::floppy::CTL_DMA_FLOPPY);
        // WRITE DATA of sector 1
        for b in [0x45, 0, 0, 0, 1, 2, 1, 0x1B, 0xFF] {
            bus.fdc.write(5, b);
        }
        bus.scsi_ctl = SCSICTL_DMAMOD;
        for _ in 0..1000 {
            bus.fdc.tick(1000);
            bus.scsi_dma();
        }
        assert!(bus.fdc.irq());
        let Some(FloppyDiskMut::Sectors(disk)) = bus.fdc.drive.disk_mut() else {
            panic!("no disk");
        };
        assert_eq!(disk.data.data[..512], [0x55; 512]);

        // Then READ DATA of it, without INITBUF as the channel turns around
        while bus.fdc.irq() {
            bus.fdc.read(5);
        }
        bus.io_write_reg32(0x0010, 4, 0x0010_0000);
        bus.io_write_reg32(0x4010, 4, START + 512);
        bus.io_write_reg32(0x4014, 4, START + 1024);
        bus.io_write_reg32(0x0010, 4, 0x0005_0000);
        for b in [0x46, 0, 0, 0, 1, 2, 1, 0x1B, 0xFF] {
            bus.fdc.write(5, b);
        }
        for _ in 0..1000 {
            bus.fdc.tick(1000);
            bus.scsi_dma();
        }
        let mut sector = [0; 512];
        assert!(bus.dma_mem_read(START + 512, &mut sector));
        assert_eq!(sector, [0x55; 512]);
    }
}
