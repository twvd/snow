//! Normandy decoder implementation for the Macintosh Portable and PowerBook 100.
//! Also known as the "CPU GLU" or "Coarse Address Decode and GLU".
//! Aside from the address decoding duties, this chip also handled mapping and timing for the
//! SLIM card system.

use crate::bus::{Address, BusMember};
use crate::debuggable::{Debuggable, DebuggableProperties};
use crate::tickable::{Tickable, Ticks};
use anyhow::Result;
use proc_bitfield::bitfield;
use serde::{Deserialize, Serialize};

/// Wait states of a RAM or ROM bus cycle at idle speed
const IDLE_WAITS: Ticks = 64;
/// Wait states of a slot access until its DTACK delay is loaded
const SLOT_UNLOADED_WAITS: Ticks = 17;
/// Clocks per tick of the bus error timer
const BERR_PERIOD: Ticks = 16;
/// Timer ticks until a bus error
const BERR_PERIODS: Ticks = 240;
/// Clocks from the last timer tick to the end of the cycle
const BERR_END: Ticks = 6;
/// Clocks from a tick of the VIA clock to the end of a VIA access
pub const VIA_END: Ticks = 13;

bitfield! {
    #[derive(Clone, Serialize, Deserialize)]
    struct SlimMapper(u8): {
        slot_a20: bool @ 0,
        slot_a19: bool @ 1,
        /// Controls whether the memory range is mapped to SLIM_CS0 or SLIM_CS1
        cs: bool @ 2,
    }
}

bitfield! {
    #[derive(Serialize, Deserialize)]
    struct SlimAdapter(u8): {
        speed0: bool @ 0,
        speed1: bool @ 1,
        select: bool @ 2,
        /// SLIM card adapter installed
        installed: bool @ 3,
    }
}

bitfield! {
    #[derive(Serialize, Deserialize)]
    struct SlimStatus(u8): {
        /// SLIM card is read-only
        readonly: bool @ 2,
        /// SLIM card is inserted
        inserted: bool @ 3,
    }
}

bitfield! {
    #[derive(Serialize, Deserialize)]
    struct SlimEject(u8): {
        /// Low to eject
        eject: bool @ 3,
    }
}

bitfield! {
    #[derive(Serialize, Deserialize)]
    struct SlimProtect(u8): {
        /// SLIM card is write protected
        protect: bool @ 3,
    }
}

bitfield! {
    #[derive(Serialize, Deserialize)]
    struct RamConfig(u8): {
        stop_clock: bool @ 0,
        range1: bool @ 1,
        range2: bool @ 2,
        outputs_off: bool @ 3,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Normandy {
    // Idle speed register
    pub idle_speed: bool,
    pub(crate) overlay: bool,

    // ROM wait state switch
    rom_ws: bool,

    ram_config: RamConfig,

    slim_mapper: Vec<SlimMapper>,

    slim_adapter: SlimAdapter,
    slim1_wait: Ticks,
    slim1_status: SlimStatus,
    slim1_eject: SlimEject,
    slim1_protect: SlimProtect,
    slim2_wait: Ticks,
    slim2_status: SlimStatus,
    slim2_eject: SlimEject,
    slim2_protect: SlimProtect,

    slim_rom: Vec<u8>,

    #[serde(skip)]
    berr_at: Option<Ticks>,
}

/// Wait states of a cycle that starts at `now`, takes at least `min` clocks
/// and ends `end` clocks into a period of `period` clocks
const fn waits_until(now: Ticks, min: Ticks, period: Ticks, end: Ticks) -> Ticks {
    // A bus cycle without wait states takes 4 clocks
    min - 4 + (period + end - (now + min) % period) % period
}

impl Normandy {
    pub(crate) fn new() -> Self {
        Self {
            idle_speed: false,
            overlay: true,

            // Default to the switch on
            rom_ws: true,

            ram_config: RamConfig(0),

            slim_mapper: vec![SlimMapper(0); 16],

            slim_adapter: SlimAdapter(0x00),
            slim1_wait: SLOT_UNLOADED_WAITS,
            slim1_status: SlimStatus(0x08),
            slim1_eject: SlimEject(0x08),
            slim1_protect: SlimProtect(0),
            slim2_wait: SLOT_UNLOADED_WAITS,
            slim2_status: SlimStatus(0x08),
            slim2_eject: SlimEject(0x08),
            slim2_protect: SlimProtect(0),

            slim_rom: vec![0; 0x10000],

            berr_at: None,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.overlay = true;
        self.idle_speed = false;
        self.ram_config = RamConfig(0);
        self.slim1_wait = SLOT_UNLOADED_WAITS;
        self.slim2_wait = SLOT_UNLOADED_WAITS;
        self.berr_at = None;
    }

    pub(crate) fn wait_states(&mut self, addr: Address, now: Ticks) -> Option<Ticks> {
        let (idle, slim_idle) = if self.idle_speed {
            (IDLE_WAITS + 1, IDLE_WAITS)
        } else {
            (0, 0)
        };
        match addr {
            // Built in RAM
            0x00_0000..=0x0F_FFFF => Some(1 + idle + Ticks::from(self.overlay && self.rom_ws)),
            // Expansion RAM, regular speed 1-5MB
            0x10_0000..=0x4F_FFFF if (self.ram_config.0 & 0b110) >> 1 == 0b11 => Some(1 + idle),
            // Expansion RAM, regular speed 1-2MB
            0x10_0000..=0x1F_FFFF if (self.ram_config.0 & 0b110) >> 1 == 0b01 => Some(1 + idle),
            // Expansion RAM, speed aware
            0x10_0000..=0x8F_FFFF => {
                let block = ((addr >> 19) & 0xF) as usize;
                let wait = if self.slim_mapper[block].cs() {
                    self.slim2_wait + slim_idle
                } else {
                    self.slim1_wait + slim_idle
                };
                Some(wait)
            }
            // ROM
            0x90_0000..=0x9F_FFFF => {
                self.overlay = false;
                let wait = if self.rom_ws { 2 + idle } else { 1 + idle };
                Some(wait)
            }
            // ROM disk space is undecoded (for now)
            0xA0_0000..=0xDF_FFFF => None,
            // SLIM ROM space is undecoded (for now)
            0xE0_0000..=0xEF_FFFF => None,
            // SLIM adapter registers
            0xF0_0000..=0xF0_FFFF => {
                if self.slim_adapter.installed() {
                    Some(0)
                } else {
                    None
                }
            }
            // Nothing decoding this space
            0xF1_0000..=0xF5_FFFF => None,
            // SWIM
            0xF6_0000..=0xF6_FFFF => Some(2),
            // VIA
            0xF7_0000..=0xF7_FFFF => Some(0),
            // Diag ROM
            0xF8_0000..=0xF8_FFFF => Some(5),
            // SCSI
            0xF9_0000..=0xF9_FFFF => Some(2),
            // Video
            0xFA_0000..=0xFA_FFFF => {
                // 8 to 17 clocks
                Some(waits_until(now, 8, 16, 0).min(waits_until(now, 8, 16, 6)))
            }
            // ASC
            0xFB_0000..=0xFB_FFFF => Some(4),
            // Normandy registers
            0xFC_0000..=0xFC_FFFF => Some(1),
            // SCC
            0xFD_0000..=0xFD_FFFF => Some(4),
            // Normandy registers
            0xFE_0000..=0xFE_FFFF => Some(1),
            // Autovector range, ends with E clock
            0xFF_0000..=0xFF_FFFF => Some(waits_until(now, 9, 10, 0)),
            _ => None,
        }
    }

    /// Loads timings from pins when the DTACK load addresses are accessed
    fn dtack_load(&self) -> Ticks {
        let timing = self.slim_adapter.0 & 0b11;
        5 - timing as Ticks
    }

    /// Clocks left until the bus error fires
    pub(crate) fn berr_wait(&mut self, now: Ticks) -> Option<Ticks> {
        let end = now - now % BERR_PERIOD + BERR_PERIODS * BERR_PERIOD + BERR_END;
        let left = self.berr_at.get_or_insert(end).saturating_sub(now);
        if left == 0 {
            self.berr_at = None;
            return None;
        }
        Some(left)
    }

    /// Cancel the bus error time-out for a cycle that was acknowledged
    pub(crate) fn berr_cancel(&mut self) {
        self.berr_at = None;
    }

    pub(crate) fn clock_stopped(&self) -> bool {
        self.ram_config.stop_clock()
    }

    pub(crate) fn outputs_off(&self) -> bool {
        self.ram_config.outputs_off()
    }
}

impl BusMember<Address> for Normandy {
    fn read(&mut self, addr: Address) -> Option<u8> {
        match addr {
            // SLIM adapter ROM
            0xE0_0000..=0xE0_FFFF => Some(0x00),
            0xF0_0000..=0xF0_FFFF => {
                if self.slim_adapter.installed() {
                    match addr {
                        0xF0_0000 => Some(0x00),
                        0xF0_0001 => Some(self.slim1_status.0),
                        0xF0_0011 => Some(self.slim1_eject.0),
                        0xF0_0020 => Some(0x00),
                        0xF0_0021 => Some(self.slim1_protect.0),
                        0xF0_0030 => Some(0x00),
                        0xF0_0031 => Some(self.slim2_status.0),
                        0xF0_0041 => Some(self.slim2_eject.0),
                        0xF0_0050 => Some(0x00),
                        0xF0_0051 => Some(self.slim2_protect.0),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            0xFC_0000..=0xFC_FFFF => match addr & 0x202 {
                0x200 => {
                    self.slim1_wait = self.dtack_load();
                    Some(self.slim_adapter.0)
                }
                0x202 => {
                    self.slim2_wait = self.dtack_load();
                    Some(self.slim_adapter.0)
                }
                _ => Some(self.slim_mapper[((addr >> 1) & 0xF) as usize].0),
            },
            // Idle speed register, RAM config
            0xFE_0000..=0xFE_FFFF => {
                self.idle_speed = addr & 0x2 != 0;
                Some(if addr & 0x200 != 0 {
                    self.ram_config.0
                } else {
                    0
                })
            }
            _ => None,
        }
    }

    fn write(&mut self, addr: Address, val: u8) -> Option<()> {
        match addr {
            0xF0_0000..=0xF0_FFFF => {
                if self.slim_adapter.installed() {
                    Some(())
                } else {
                    None
                }
            }
            0xFC_0000..=0xFC_FFFF => match addr & 0x202 {
                0x200 => {
                    self.slim1_wait = self.dtack_load();
                    Some(())
                }
                0x202 => {
                    self.slim2_wait = self.dtack_load();
                    Some(())
                }
                _ => {
                    // Ignored at idle speed
                    if !self.idle_speed {
                        self.slim_mapper[((addr >> 1) & 0xF) as usize].0 = val & 0x7;
                    }
                    Some(())
                }
            },
            // Idle speed register, RAM config
            0xFE_0000..=0xFE_FFFF => {
                self.idle_speed = addr & 0x2 != 0;
                if addr & 0x200 != 0 {
                    self.ram_config.0 = val & 0xF;
                }
                Some(())
            }
            _ => None,
        }
    }
}

impl Tickable for Normandy {
    fn tick(&mut self, ticks: Ticks, _: ()) -> Result<Ticks> {
        Ok(ticks)
    }
}

impl Debuggable for Normandy {
    fn get_debug_properties(&self) -> DebuggableProperties {
        use crate::dbgprop_bool;
        use crate::dbgprop_byte_bin;
        use crate::dbgprop_udec;
        use crate::debuggable::*;

        vec![
            dbgprop_bool!("Overlay", self.overlay),
            dbgprop_bool!("Idle", self.idle_speed),
            dbgprop_udec!("Slot 1 Wait States", self.slim1_wait),
            dbgprop_udec!("Slot 2 Wait States", self.slim2_wait),
            dbgprop_byte_bin!("RAM config", self.ram_config.0),
        ]
    }
}
