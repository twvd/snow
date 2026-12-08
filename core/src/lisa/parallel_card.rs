//! The Apple Parallel Interface Card: two parallel port connectors in an expansion slot
//!
//! Each connector has a 6522 VIA of its own, with the lines of the built-in port on it, and a
//! 2K ROM tests the card and boots from a ProFile on a connector (Lisa Parallel Interface Card
//! manual, 029-0176-A, Technical Appendix).
//!
//! In its slot's 16K, the card has its ROM in the low 8K, on the lower byte lane, and its VIAs
//! in the high 8K: the lower connector's at `$2000`, the upper connector's at `$2800`. A VIA's
//! registers are 8 bytes apart, on the lower byte lane.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use proc_bitfield::bitfield;
use serde::{Deserialize, Serialize};

use super::parallel_port::ParallelPort;
use super::via::LisaVia;
use crate::bus::Address;
use crate::debuggable::{Debuggable, DebuggableProperties};
use crate::devices::{
    AddedBusInfo, BusKind, BusOps, DeviceConfig, DeviceModel, DeviceOps, FunctionConfig,
    FunctionInfo, FunctionMut, MadeDevice, ModelInfo, RomInfo,
};
use crate::mac::MacModel;
use crate::mac::via_common::{LineState, ViaLine, ViaReg, ViaWiring};
use crate::tickable::{Tickable, Ticks};
use crate::types::Byte;

bitfield! {
    /// Port B of a VIA of the card (manual, Technical Appendix, Table 1)
    #[derive(Clone, Copy, Serialize, Deserialize)]
    pub struct CardRegisterB(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        /// Open cable detect: high is nothing attached
        pub ocd: bool @ 0,
        /// Busy, active low
        pub not_bsy: bool @ 1,
        pub not_den: bool @ 2,
        pub drw: bool @ 3,
        pub not_cmd: bool @ 4,
        /// Low resets the parity error latch
        pub not_parity_reset: bool @ 5,
        /// The manual has CRES read back here, the reproduction schematic (Lisa-PCBs) the
        /// drive's parity. LOS 3.1 and XENIX 3.0 don't read it.
        pub parity: bool @ 6,
        /// Reset of the drive, active low
        pub not_cres: bool @ 7,
    }
}

pub struct CardViaWiring;

impl ViaWiring for CardViaWiring {
    type RegisterA = u8;
    type RegisterB = CardRegisterB;
    type RegisterIRQ = u8;
}

type CardVia = LisaVia<CardViaWiring>;

/// The card makes the clock of its VIAs from the CPU clock with two flip-flops: 1.25 MHz on
/// a 5 MHz Lisa (manual, "Differences from Lisa Internal Connector")
const CPU_PER_VIA: Ticks = 4;

/// The ROM's size
const ROM_SIZE: usize = 0x800;

/// The high 8K of the slot holds the VIAs
const VIA_BASE: Address = 0x2000;

/// A connector of the card, with its VIA
#[derive(Serialize, Deserialize)]
struct Connector {
    via: CardVia,
    port: ParallelPort,
}

impl Connector {
    fn new() -> Self {
        Self {
            via: CardVia::new(),
            port: ParallelPort::new(),
        }
    }

    fn read(&mut self, reg: ViaReg) -> Byte {
        let val = self.via.read(reg);
        // CA2 pulses, which clocks a byte
        if reg == ViaReg::A {
            self.port.strobe_read();
        }
        self.sync();
        val
    }

    fn write(&mut self, reg: ViaReg, val: Byte) {
        self.via.write(reg, val);
        if reg == ViaReg::A {
            self.port.strobe_write(val);
        }
        let ddra = self.via.read(ViaReg::DDRA);
        let pb = self.via.pb();
        self.port.set_not_reset(pb.not_cres());
        self.port.set_cmd(!pb.not_cmd(), self.via.pa() | !ddra);
        self.sync();
    }

    /// The lines from the drive into the VIA. The parity is always good: the error latch
    /// on CB2 never sets.
    fn sync(&mut self) {
        self.via.b_in.set_ocd(self.port.ocd());
        self.via.b_in.set_not_bsy(self.port.not_busy());
        self.via.a_in = self.port.data();
        if let Some(not_busy) = self.port.busy_change() {
            self.via.set_line(ViaLine::CA1, LineState::from(not_busy));
        }
    }
}

/// A Parallel Interface Card
#[derive(Serialize, Deserialize)]
pub struct ParallelCard {
    rom: Vec<Byte>,
    rom_path: PathBuf,
    /// The lower connector, then the upper one
    connectors: [Connector; 2],
    /// CPU clocks towards a tick of the VIAs
    via_clock: Ticks,
}

impl ParallelCard {
    pub fn new(rom: &[Byte], rom_path: &Path) -> Result<Self> {
        if rom.len() != ROM_SIZE {
            bail!("The {} needs a ROM of {} bytes", INFO.name, ROM_SIZE);
        }
        Ok(Self {
            rom: rom.to_vec(),
            rom_path: rom_path.to_path_buf(),
            connectors: [Connector::new(), Connector::new()],
            via_clock: 0,
        })
    }

    /// The connector and the VIA register at `offset` in the high 8K: A11 selects the VIA,
    /// A3-A6 the register, and the other bits aren't decoded
    fn via_register(offset: Address) -> (usize, ViaReg) {
        let connector = ((offset >> 11) & 1) as usize;
        (connector, CardVia::register(offset >> 3))
    }

    /// A read of the byte at `offset` in the slot
    pub fn read(&mut self, offset: Address) -> Byte {
        if offset < VIA_BASE {
            // A1-A11 address the ROM
            return self.rom[(offset as usize >> 1) % ROM_SIZE];
        }
        let (connector, reg) = Self::via_register(offset);
        self.connectors[connector].read(reg)
    }

    /// A write of the byte at `offset` in the slot. The ROM ignores it.
    pub fn write(&mut self, offset: Address, val: Byte) {
        if offset >= VIA_BASE {
            let (connector, reg) = Self::via_register(offset);
            self.connectors[connector].write(reg, val);
        }
    }

    /// The card's interrupt line: either VIA
    pub fn irq(&self) -> bool {
        self.connectors.iter().any(|c| c.via.irq())
    }

    /// `ticks` CPU clocks passed
    pub fn tick(&mut self, ticks: Ticks) -> Result<()> {
        self.via_clock += ticks;
        let via_ticks = self.via_clock / CPU_PER_VIA;
        self.via_clock %= CPU_PER_VIA;
        for connector in &mut self.connectors {
            if via_ticks > 0 {
                connector.via.tick(via_ticks, ())?;
            }
            connector.port.tick(ticks);
            connector.sync();
        }
        Ok(())
    }

    /// The machine resets, and the card with it
    pub fn reset(&mut self) {
        for connector in &mut self.connectors {
            connector.via = CardVia::new();
            connector.port.reset();
            connector.sync();
        }
    }
}

impl Debuggable for ParallelCard {
    fn get_debug_properties(&self) -> DebuggableProperties {
        use crate::dbgprop_group;
        use crate::debuggable::*;
        vec![
            dbgprop_group!("Lower VIA", self.connectors[0].via.get_debug_properties()),
            dbgprop_group!("Upper VIA", self.connectors[1].via.get_debug_properties()),
        ]
    }
}

/// The ids of a card's connectors on the bus it adds: the lower one, and the upper one
pub const CONNECTOR_IDS: [&str; 2] = ["0", "1"];

/// The card's connectors, as a bus of the machine
impl BusOps for [Connector; 2] {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        let index = CONNECTOR_IDS.iter().position(|id| *id == slot)?;
        self[index].port.device(super::parallel_port::SLOT_IDS[0])
    }

    fn attach(&mut self, slot: &str, device: MadeDevice) -> Result<()> {
        let index = CONNECTOR_IDS
            .iter()
            .position(|id| *id == slot)
            .context("The card has no such connector")?;
        self[index]
            .port
            .attach(super::parallel_port::SLOT_IDS[0], device)
    }

    fn detach(&mut self, slot: &str) -> Result<()> {
        let index = CONNECTOR_IDS
            .iter()
            .position(|id| *id == slot)
            .context("The card has no such connector")?;
        self[index].port.detach(super::parallel_port::SLOT_IDS[0])
    }
}

impl DeviceOps for ParallelCard {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn rom(&self) -> Option<&Path> {
        Some(&self.rom_path)
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::GenericAdapter
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::GenericAdapter
    }

    fn debug_properties(&self) -> DebuggableProperties {
        self.get_debug_properties()
    }

    fn extra_buses(&mut self) -> Vec<&mut dyn BusOps> {
        vec![&mut self.connectors]
    }
}

fn create(config: &DeviceConfig) -> Result<MadeDevice> {
    let path = config
        .rom
        .as_ref()
        .with_context(|| format!("The {} needs its ROM file", INFO.name))?;
    let rom = std::fs::read(path).with_context(|| format!("Cannot read '{}'", path.display()))?;
    Ok(MadeDevice::LisaCard(Box::new(ParallelCard::new(
        &rom, path,
    )?)))
}

fn fits(mac: MacModel) -> bool {
    mac.is_lisa()
}

pub const INFO: ModelInfo = ModelInfo {
    fits,
    fixed: true,
    rom: Some(RomInfo {
        label: "Parallel Interface Card ROM (341-0193)",
        digests: &["02fbd2b9975525c1ce456a8e5cb8eee58a5fc43e9af2a46598fc25756bda7f18"],
        optional: false,
        verify: None,
    }),
    create: Some(create),
    buses: &[AddedBusInfo {
        kind: BusKind::LisaParallel,
        id_prefix: "LisaParallel",
        title: "Parallel Interface Card",
        slot_ids: &CONNECTOR_IDS,
        made_by_device: false,
    }],
    ..ModelInfo::base(
        DeviceModel::LisaParallelCard,
        "Parallel Interface Card",
        BusKind::LisaSlot,
        FunctionInfo::GenericAdapter,
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> ParallelCard {
        let rom: Vec<Byte> = (0..ROM_SIZE).map(|i| i as Byte).collect();
        ParallelCard::new(&rom, Path::new("card.rom")).unwrap()
    }

    #[test]
    fn the_rom_is_on_the_lower_byte_lane() {
        let mut card = card();
        assert_eq!(card.read(0x0001), 0x00);
        assert_eq!(card.read(0x0003), 0x01);
        assert_eq!(card.read(0x0FF9), 0xFC);
        // A12 isn't decoded
        assert_eq!(card.read(0x1003), 0x01);
    }

    #[test]
    fn each_connector_has_its_via() {
        let mut card = card();
        // DDRB, register 2
        card.write(0x2011, 0x1C);
        card.write(0x2811, 0xA0);
        assert_eq!(card.read(0x2011), 0x1C);
        assert_eq!(card.read(0x2811), 0xA0);
        // A7-A10 aren't decoded: LOS reaches port B at $580 too
        assert_eq!(card.read(0x2591), 0x1C);
    }

    #[test]
    fn an_empty_connector_has_no_cable() {
        let mut card = card();
        assert!(card.read(0x2001) & 1 != 0);
    }
}
