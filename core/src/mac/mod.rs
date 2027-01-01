use std::fmt::Display;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bus::Address;
use crate::cpu_m68k::{CpuM68kType, M68000, M68020, M68030, M68040};
use crate::devices::{Bus, BusKind, Device, DeviceModel, FunctionConfig, Slot, bus_id};
use crate::keymap::Keymap;
use crate::lisa::bus::LisaBus;
use crate::lisa::{fdc_sim, parallel_port, slots};
use crate::tickable::Ticks;
use compact::bus::CompactMacBus;
use macii::bus::MacIIBus;
use maclc::lc_475_bus::Lc475Bus;
use maclc::lc_i_bus::LcIBus;
use maclc::lc_iii_bus::LcIIIBus;
use pds::Pds;
use portable::bus::MacPortableBus;
use quadra::bus::Quadra700Bus;
use quadra::q800_bus::Quadra800Bus;
use scsi::bus::ScsiBus;
use swim::chain::Chain;

pub mod adb;
pub mod compact;
pub mod cuda;
pub mod declrom;
pub mod dma;
pub mod egret;
pub mod egret_common;
#[cfg(feature = "ethernet")]
pub mod ethernet;
pub mod iic;
pub mod localtalk_bridge;
pub mod machine_bus;
pub mod macii;
pub mod maclc;
pub mod nubus;
pub mod pds;
pub mod pluskbd;
pub mod portable;
pub mod quadra;
pub mod rtc;
pub mod scc;
pub mod scsi;
pub mod serial_bridge;
pub mod sound;
pub mod swim;
pub mod traps;
pub mod via;
pub mod via_common;

/// Warm start signature: the ROM skips its memory test when it finds it
pub const WARM_START_SIGNATURE: (Address, u32) = (0x000CFC, 0x574C5343);

/// What the low memory globals of the OS should hold for a new position of
/// the mouse in absolute mode, each as (X, Y)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbsoluteMouse {
    pub mtemp: (u16, u16),
    pub rawmouse: (u16, u16),
}

/// Differentiation of Macintosh models and their features
#[derive(
    Debug,
    Copy,
    Clone,
    PartialOrd,
    Ord,
    PartialEq,
    Eq,
    strum::EnumIter,
    Serialize,
    Deserialize,
    strum::EnumString,
)]
pub enum MacModel {
    /// Macintosh 128K
    Early128K,
    /// Macintosh 512K
    Early512K,
    /// Macintosh 512Ke
    Early512Ke,
    /// Macintosh Plus
    Plus,
    /// Macintosh SE
    SE,
    /// Macintosh SE (FDHD)
    SeFdhd,
    /// Macintosh Classic
    Classic,
    /// Macintosh Portable
    Portable,
    /// Macintosh Portable (15MB RAM Mod)
    Portable15MB,
    /// Macintosh II
    MacII,
    /// Macintosh II FDHD
    MacIIFDHD,
    /// Macintosh IIx
    MacIIx,
    /// Macintosh IIcx
    MacIIcx,
    /// Macintosh SE/30
    SE30,
    /// Macintosh LC
    LC,
    /// Macintosh LC II
    LCII,
    /// Macintosh LC III
    LCIII,
    /// Macintosh LC 475
    LC475,
    /// Macintosh Quadra 700
    Quadra700,
    /// Macintosh Quadra 800
    Quadra800,
    /// Apple Lisa 1, with Twiggy drives
    Lisa1,
    /// Apple Lisa 2/5
    Lisa25,
    Lisa210,
}

#[allow(clippy::match_like_matches_macro)]
impl MacModel {
    pub const fn is_lisa(self) -> bool {
        matches!(self, Self::Lisa1 | Self::Lisa25 | Self::Lisa210)
    }

    /// Lisa boot ROM rev 3A, for the Screen Kit, the two halves merged
    const LISA_ROM_3A: &str = "898d6a0b577c6028c2a627da0cdcb35d13a7cf60fe1de22f6e2fa22ecd0b5c1b";

    #[rustfmt::skip]
    const ROMS: &[(&str, &[Self])] = &[
        // Macintosh 128K
        ("13fe8312cf6167a2bb4351297b48cc1ee29c523b788e58270434742bfeda864c", &[Self::Early128K]),
        // Macintosh 512K
        ("fe6a1ceff5b3eefe32f20efea967cdf8cd4cada291ede040600e7f6c9e2dfc0e", &[Self::Early512K]),
        // Macintosh Plus v1
        ("c5d862605867381af6200dd52f5004cc00304a36ab996531f15e0b1f8a80bc01", &[Self::Plus, Self::Early512Ke]),
        // Macintosh Plus v2
        ("06f598ff0f64c944e7c347ba55ae60c792824c09c74f4a55a32c0141bf91b8b3", &[Self::Plus, Self::Early512Ke]),
        // Macintosh Plus v3
        ("dd908e2b65772a6b1f0c859c24e9a0d3dcde17b1c6a24f4abd8955846d7895e7", &[Self::Plus, Self::Early512Ke]),
        // Macintosh Plus Japanese ROM
        ("969269ced56dcb76402f2bc32e4d41343b5af00e5ad828e6f08098d5e4b1ad05", &[Self::Plus, Self::Early512Ke]),
        // Macintosh SE
        ("0dea05180e66fddb5f5577c89418de31b97e2d9dc6affe84871b031df8245487", &[Self::SE]),
        // Macintosh SE FDHD
        ("bb0cb4786e2e004b701dda9bec475598bc82a4f27eb7b11e6b78dfcee1434f71", &[Self::SeFdhd]),
        // Macintosh Classic
        ("c1c47260bacac2473e21849925fbfdf48e5ab584aaef7c6d54569d0cb6b41cce", &[Self::Classic]),
        // Macintosh Portable
        ("3de29198fc61859ed6146dae0b84cec6c980045f4e3efd64a683aab4db8e04a4", &[Self::Portable, Self::Portable15MB]),
        // PowerBook 100
        ("62558d5faae58e1d6642a8b046f5ec432fe99073e018ac46597ec024b773b6a8", &[Self::Portable]),
        // Macintosh II v1
        ("cc6d754cfa7841644971718ada1121bc5f94ff954918f502a75abb0e6fd90540", &[Self::MacII]),
        // Macintosh II v2
        ("97f2a22bdb8972bfcc1f16aff1ebbe157887c26787a1c81747a9842fa7b97a06", &[Self::MacII]),
        // Macintosh II FDHD / IIx / IIcx / SE/30
        ("79fae48e2d5cfde68520e46616503963f8c16430903f410514b62c1379af20cb", &[Self::MacIIFDHD, Self::MacIIx, Self::MacIIcx, Self::SE30]),
        // ROMinator II
        ("adb794a53976b5ddfe7e580c4071a2f38a89d0b8583bf5d342306228c1d58a4f", &[Self::MacIIx, Self::MacIIcx, Self::SE30]),
        // Macintosh LC
        ("129391cc72f84c2b321709cad8281e30a45e50b3cf6e7afe7434c4d32c7b9d5b", &[Self::LC]),
        // Macintosh LC II
        ("18c3de07ca15cf66dfbaa5984aca34b48a2d7b4d0d8c7656f79533899ccec0a0", &[Self::LCII]),
        // Macintosh LC III
        ("b2a411c1b24c92af8f6b58f745e52e0545cc0d4dcdc1e15a90e0a78937cde61e", &[Self::LCIII]),
        // Lisa boot ROM rev H, the two halves merged
        ("4eb245a5a133a202cb07757a7430437a996d91acddfba2c1a3b787e8b5b9d8f5", &[Self::Lisa25, Self::Lisa210, Self::Lisa1]),
        (Self::LISA_ROM_3A, &[Self::Lisa25, Self::Lisa210]),
        // Lisa boot ROM rev F, the two halves merged
        ("50c404fe559814324dde6f6c28b577a5115da52babcdc8bd221f9c467060c3e3", &[Self::Lisa25, Self::Lisa210, Self::Lisa1]),
        // Macintosh LC III (older)
        ("00e3b10758b01ba998bb3aba9366c29b15f52c5b0667658ec82ee674dde9b4e2", &[Self::LCIII]),
        // Macintosh Quadra 700
        ("c2093476e9c9a7d76973910a91fbfba23ca71163b84eb2623adf8608a6b03ed2", &[Self::Quadra700]),
        // Macintosh LC 475
        ("9c758473a523ffe40ed0d20d27ff37216ed2df064335d7da815a89cff5607b34", &[Self::LC475]),
        // Macintosh Quadra 800, Centris 610 and 650
        ("05ad753fb594e656cf078023ec189e09e2a7655a780de993b75b8c51ed6b09ca", &[Self::Quadra800]),
        // Macintosh Quadra 800, Centris 610 and 650 (older)
        ("7d9cb8c3bae0e26171adf9f24bedf10bf6371ae3c9bdbcdfd3b94e5350099fb6", &[Self::Quadra800]),
    ];

    pub const fn has_adb(self) -> bool {
        match self {
            Self::Early128K
            | Self::Early512K
            | Self::Early512Ke
            | Self::Plus
            | Self::Lisa1
            | Self::Lisa25
            | Self::Lisa210 => false,
            _ => true,
        }
    }

    /// Default RAM size
    pub const fn ram_size_default(self) -> usize {
        match self {
            Self::Early128K => 128 * 1024,
            Self::Early512K | Self::Early512Ke => 512 * 1024,
            Self::Plus | Self::SE | Self::SeFdhd | Self::Classic => 4096 * 1024,
            Self::Portable15MB => 15 * 1024 * 1024,
            Self::Portable
            | Self::MacII
            | Self::MacIIFDHD
            | Self::MacIIx
            | Self::MacIIcx
            | Self::SE30 => 8 * 1024 * 1024,
            Self::LC | Self::LCII => 10 * 1024 * 1024,
            Self::LCIII => 36 * 1024 * 1024,
            Self::Quadra700 => 8 * 1024 * 1024,
            Self::LC475 => 36 * 1024 * 1024,
            Self::Quadra800 => 40 * 1024 * 1024,
            Self::Lisa1 | Self::Lisa25 | Self::Lisa210 => 1024 * 1024,
        }
    }

    /// Selectable RAM size configurations
    #[allow(clippy::identity_op)]
    pub const fn ram_size_options(self) -> &'static [usize] {
        match self {
            Self::Early128K => &[128 * 1024],
            Self::Early512K => &[512 * 1024],
            Self::Early512Ke => &[128 * 1024, 512 * 1024],
            Self::Plus | Self::SE | Self::SeFdhd | Self::Classic => {
                &[1024 * 1024, 2048 * 1024, 4096 * 1024]
            }
            Self::Portable => &[
                1 * 1024 * 1024,
                2 * 1024 * 1024,
                3 * 1024 * 1024,
                4 * 1024 * 1024,
                5 * 1024 * 1024,
                8 * 1024 * 1024,
                9 * 1024 * 1024,
            ],
            Self::Portable15MB => &[
                1 * 1024 * 1024,
                2 * 1024 * 1024,
                3 * 1024 * 1024,
                4 * 1024 * 1024,
                5 * 1024 * 1024,
                8 * 1024 * 1024,
                9 * 1024 * 1024,
                10 * 1024 * 1024,
                11 * 1024 * 1024,
                12 * 1024 * 1024,
                13 * 1024 * 1024,
                14 * 1024 * 1024,
                15 * 1024 * 1024,
            ],
            Self::MacII => &[
                1 * 1024 * 1024,
                2 * 1024 * 1024,
                4 * 1024 * 1024,
                8 * 1024 * 1024,
                // Original Mac II ROM breaks > 8 MB; SCSI stops working.
            ],
            Self::MacIIFDHD | Self::MacIIx | Self::MacIIcx | Self::SE30 => {
                &[
                    1 * 1024 * 1024,
                    2 * 1024 * 1024,
                    4 * 1024 * 1024,
                    8 * 1024 * 1024,
                    // Configurations > 8MB require 32-bit addressing mode
                    // and the MODE32 extension.
                    16 * 1024 * 1024,
                    32 * 1024 * 1024,
                    128 * 1024 * 1024,
                ]
            }
            Self::LC => &[
                2 * 1024 * 1024,
                4 * 1024 * 1024,
                6 * 1024 * 1024,
                10 * 1024 * 1024,
            ],
            Self::LCII => &[
                4 * 1024 * 1024,
                6 * 1024 * 1024,
                8 * 1024 * 1024,
                10 * 1024 * 1024,
            ],
            Self::LCIII => &[
                4 * 1024 * 1024,
                5 * 1024 * 1024,
                6 * 1024 * 1024,
                8 * 1024 * 1024,
                12 * 1024 * 1024,
                20 * 1024 * 1024,
                36 * 1024 * 1024,
            ],
            // 4 MB on the board and one SIMM
            Self::LC475 => &[
                4 * 1024 * 1024,
                6 * 1024 * 1024,
                8 * 1024 * 1024,
                12 * 1024 * 1024,
                20 * 1024 * 1024,
                36 * 1024 * 1024,
            ],
            Self::Quadra700 => &[
                4 * 1024 * 1024,
                8 * 1024 * 1024,
                16 * 1024 * 1024,
                32 * 1024 * 1024,
                64 * 1024 * 1024,
            ],
            // 8 MB on the board and up to four SIMMs
            Self::Quadra800 => &[
                8 * 1024 * 1024,
                16 * 1024 * 1024,
                24 * 1024 * 1024,
                40 * 1024 * 1024,
                72 * 1024 * 1024,
                136 * 1024 * 1024,
            ],
            Self::Lisa1 | Self::Lisa25 | Self::Lisa210 => &[512 * 1024, 1024 * 1024, 2048 * 1024],
        }
    }

    /// Supports high-density floppies, implying SWIM controller
    pub const fn fdd_hd(self) -> bool {
        match self {
            Self::Early128K | Self::Early512K | Self::Early512Ke | Self::Plus | Self::SE => false,
            Self::SeFdhd | Self::Classic | Self::Portable | Self::Portable15MB => true,
            Self::MacII => false,
            Self::MacIIFDHD
            | Self::MacIIx
            | Self::MacIIcx
            | Self::SE30
            | Self::LC
            | Self::LCII
            | Self::LCIII
            | Self::Quadra700
            | Self::LC475
            | Self::Quadra800 => true,
            Self::Lisa1 | Self::Lisa25 | Self::Lisa210 => false,
        }
    }

    /// List of FDD drive types and amount
    /// The floppy drives this Mac model has, each with the id of its slot on the `SWIM` bus
    pub(crate) const fn floppy_drives(self) -> &'static [(&'static str, DeviceModel)] {
        use DeviceModel::{Mac400KDrive, Mac800KDrive, MacSuperDrive};

        match self {
            Self::Early128K | Self::Early512K => &[("1", Mac400KDrive), ("2", Mac400KDrive)],
            Self::Early512Ke | Self::Plus => &[("1", Mac800KDrive), ("2", Mac800KDrive)],
            Self::SE => &[
                ("1", Mac800KDrive),
                ("2", Mac800KDrive),
                ("3", Mac800KDrive),
            ],
            Self::SeFdhd => &[
                ("1", MacSuperDrive),
                ("2", MacSuperDrive),
                ("3", MacSuperDrive),
            ],
            Self::Classic => &[("1", MacSuperDrive), ("2", MacSuperDrive)],
            Self::Portable | Self::Portable15MB => &[
                ("1", MacSuperDrive),
                ("2", MacSuperDrive),
                ("3", MacSuperDrive),
            ],
            Self::MacII => &[("1", Mac800KDrive), ("2", Mac800KDrive)],
            Self::MacIIFDHD
            | Self::MacIIx
            | Self::MacIIcx
            | Self::SE30
            | Self::LC
            | Self::LCII
            | Self::Quadra700 => &[("1", MacSuperDrive), ("2", MacSuperDrive)],
            Self::LCIII | Self::LC475 | Self::Quadra800 => &[("1", MacSuperDrive)],
            Self::Lisa1 | Self::Lisa25 | Self::Lisa210 => &[],
        }
    }

    /// Whether the drive select output of the VIA selects the second internal floppy drive, the
    /// one in slot 3, rather than the one in slot 1.
    ///
    /// On the Macintosh SE, "When vDriveSel is set high, the /ENBL1 line of the IWM selects the
    /// lower internal floppy disk drive. When vDriveSel is set low, the /ENBL1 line selects the
    /// (optional) upper internal floppy disk drive" (Guide to the Macintosh Family Hardware, 2nd
    /// edition, VIA data register A). The .Sony driver in the ROMs of the SE, SE FDHD and Portable
    /// sets the output for the first internal drive and clears it for the second.
    pub(crate) const fn selects_second_internal_drive(self, drivesel: bool) -> bool {
        match self {
            Self::SE | Self::SeFdhd | Self::Portable | Self::Portable15MB => !drivesel,
            _ => drivesel,
        }
    }

    /// The buses this Mac model has before any optional device is added, with the device each
    /// slot has without being asked. A description only: no machine needs to exist.
    pub fn buses(self) -> Vec<Bus> {
        let mut buses = vec![];
        if self.has_swim() {
            buses.push(Bus {
                kind: BusKind::Swim,
                id: bus_id::SWIM.to_string(),
                title: "Floppy".to_string(),
                slots: self
                    .floppy_drives()
                    .iter()
                    .map(|(slot, model)| Slot {
                        id: slot.to_string(),
                        device: Some(Device {
                            model: *model,
                            rom: None,
                            function: FunctionConfig::Floppy,
                            name: None,
                        }),
                    })
                    .collect(),
            });
        }
        if self.is_lisa() {
            // The Lisa 1 has two Twiggy drives, the upper one first, and the Lisa 2 one Sony
            let (drives, drive) = if self == Self::Lisa1 {
                (&fdc_sim::SLOT_IDS[..], DeviceModel::LisaTwiggyDrive)
            } else {
                (&fdc_sim::SLOT_IDS[..1], DeviceModel::Lisa400KDrive)
            };
            buses.push(Bus {
                kind: BusKind::LisaFdc,
                id: bus_id::LISA_FDC.to_string(),
                title: "Floppy".to_string(),
                slots: drives
                    .iter()
                    .map(|slot| Slot {
                        id: slot.to_string(),
                        device: Some(Device {
                            model: drive,
                            rom: None,
                            function: FunctionConfig::Floppy,
                            name: None,
                        }),
                    })
                    .collect(),
            });
            buses.push(Bus::new(
                BusKind::LisaParallel,
                bus_id::LISA_PARALLEL,
                "Parallel port",
                &parallel_port::SLOT_IDS,
            ));
            buses.push(Bus::new(
                BusKind::LisaSlot,
                bus_id::LISA_SLOT,
                "Expansion",
                &slots::Slots::SLOT_IDS,
            ));
        }
        if self.has_scsi() {
            buses.push(Bus::new(
                BusKind::Scsi,
                bus_id::SCSI,
                "SCSI",
                &ScsiBus::SLOT_IDS,
            ));
        }
        if self.has_hd20_port() {
            buses.push(Bus::new(
                BusKind::Hd20,
                bus_id::HD20,
                "HD20",
                &Chain::SLOT_IDS,
            ));
        }
        // The devices on the logic board, before the cards: the built-in video is the first
        // display of a machine
        let built_in = self.built_in();
        if !built_in.is_empty() {
            buses.push(Bus {
                kind: BusKind::BuiltIn,
                id: bus_id::BUILT_IN.to_string(),
                title: "Built-in".to_string(),
                slots: built_in
                    .iter()
                    .map(|(slot, model)| Slot {
                        id: slot.to_string(),
                        device: Some(Device {
                            model: *model,
                            rom: None,
                            function: model.info().function.default_config(),
                            name: None,
                        }),
                    })
                    .collect(),
            });
        }
        if !self.nubus_slots().is_empty() {
            buses.push(Bus::new(
                BusKind::Nubus,
                bus_id::NUBUS,
                "NuBus",
                self.nubus_slots(),
            ));
        }
        match self {
            Self::LC | Self::LCII | Self::LCIII | Self::LC475 => buses.push(Bus::new(
                BusKind::LcPds,
                bus_id::PDS_LC,
                "PDS Slot",
                &Pds::SLOT_IDS,
            )),
            Self::SE30 => buses.push(Bus::new(
                BusKind::Se30Pds,
                bus_id::PDS_SE30,
                "PDS Slot",
                &Pds::SLOT_IDS,
            )),
            _ => (),
        }
        buses
    }

    /// Whether the machine has the floppy controller of the `SWIM` bus, an IWM or a SWIM.
    /// Every Mac has one.
    pub const fn has_swim(self) -> bool {
        !self.is_lisa()
    }

    /// The devices on the logic board of this model, by the id of their slot on the `Built-in`
    /// bus: the table of its machine
    fn built_in(self) -> &'static [(&'static str, DeviceModel)] {
        match self {
            Self::Early128K
            | Self::Early512K
            | Self::Early512Ke
            | Self::Plus
            | Self::SE
            | Self::SeFdhd
            | Self::Classic => CompactMacBus::BUILT_IN,
            Self::Portable | Self::Portable15MB => MacPortableBus::BUILT_IN,
            Self::MacII | Self::MacIIFDHD | Self::MacIIx | Self::MacIIcx => &[],
            Self::SE30 => MacIIBus::BUILT_IN_SE30,
            Self::LC | Self::LCII => LcIBus::BUILT_IN,
            Self::LCIII => LcIIIBus::BUILT_IN,
            Self::LC475 => Lc475Bus::BUILT_IN,
            Self::Quadra700 => Quadra700Bus::BUILT_IN,
            Self::Quadra800 => Quadra800Bus::BUILT_IN,
            Self::Lisa1 | Self::Lisa25 | Self::Lisa210 => LisaBus::BUILT_IN,
        }
    }

    /// Whether this model has a device of a device model on its logic board
    pub fn has_built_in(self, model: DeviceModel) -> bool {
        self.built_in().iter().any(|(_, m)| *m == model)
    }

    /// Whether HD20s can be chained on the external floppy port: the Macs whose ROM, or Apple's
    /// HD20 INIT, drives an HD20 (see docs/HD20.md). The SWIM2 of the LC III, LC 475 and
    /// Quadra 800 has no IWM mode (Apple's SWIM2 ERS describes an ISM only). The LC, LC II and
    /// Quadra 700 are left out until someone checks that their ROM drives an HD20. A Lisa has
    /// no such port.
    pub const fn has_hd20_port(self) -> bool {
        !self.is_lisa()
            && !matches!(
                self,
                Self::LC
                    | Self::LCII
                    | Self::LCIII
                    | Self::LC475
                    | Self::Quadra700
                    | Self::Quadra800
            )
    }

    pub const fn has_scsi(self) -> bool {
        match self {
            Self::Early128K
            | Self::Early512K
            | Self::Early512Ke
            | Self::Lisa1
            | Self::Lisa25
            | Self::Lisa210 => false,
            _ => true,
        }
    }

    pub const fn keymap(self) -> Keymap {
        match self {
            Self::Early128K | Self::Early512K | Self::Early512Ke | Self::Plus => Keymap::AkM0110,
            _ => Keymap::AekM0115,
        }
    }

    /// Memory controller interleave timing for shared access between CPU and video circuit
    /// Returns true if the CPU has access
    pub const fn ram_interleave_cpu(self, cycles: Ticks) -> bool {
        match self {
            // 50/50 ratio for early macs
            Self::Early128K | Self::Early512K | Self::Early512Ke | Self::Plus => cycles % 8 >= 4,
            // 75/25 for SE and onwards
            Self::SE | Self::SeFdhd | Self::Classic => cycles % 16 >= 4,
            // No interleave for Portable, MacII (and probably onwards)
            _ => true,
        }
    }

    pub const fn cpu_type(self) -> CpuM68kType {
        match self {
            Self::Early128K
            | Self::Early512K
            | Self::Early512Ke
            | Self::Plus
            | Self::SE
            | Self::SeFdhd
            | Self::Classic
            | Self::Portable
            | Self::Portable15MB
            | Self::Lisa1
            | Self::Lisa25
            | Self::Lisa210 => M68000,
            Self::MacII | Self::MacIIFDHD | Self::LC => M68020,
            Self::MacIIx | Self::MacIIcx | Self::SE30 | Self::LCII | Self::LCIII => M68030,
            Self::Quadra700 | Self::LC475 | Self::Quadra800 => M68040,
        }
    }

    pub fn via1_a_in(self) -> via::RegisterA {
        match self {
            Self::Early128K
            | Self::Early512K
            | Self::Early512Ke
            | Self::Plus
            | Self::SE
            | Self::SeFdhd
            | Self::Portable
            | Self::Portable15MB
            | Self::Lisa1
            | Self::Lisa25
            | Self::Lisa210 => via::RegisterA(0xFF),
            Self::Classic => {
                // Mac Classic has a pulldown (R79) as model identifier
                via::RegisterA(0xFF).with_sndpg2(false)
            }
            // The ROM identifies the model from PA6 and PB3 of VIA2:
            //
            //   PA6  PB3
            //    0    0   Macintosh IIx
            //    0    1   Macintosh II
            //    1    0   Macintosh SE/30
            //    1    1   Macintosh IIcx
            //
            // PA0-PA2 go to the burn-in connector and are pulled up. The ROM
            // detects the burn-in fixture by toggling PA0 and checking whether
            // PA1 follows.
            Self::MacII | Self::MacIIFDHD | Self::MacIIx => via::RegisterA(0xFF).with_model6(false),
            Self::MacIIcx | Self::SE30 => via::RegisterA(0xFF),
            // CPU ID: PA6, PA4 and PA2 high, PA1 low
            Self::LC | Self::LCII => via::RegisterA(0xD5),
            // The machine is identified by the CPU ID register
            Self::LCIII => via::RegisterA(0x80),
            // No ID pins: the machine is identified by the CPU ID register
            Self::LC475 => via::RegisterA(0x80),
            // Bit 0 = diagnostic mode (active low)
            Self::Quadra700 => via::RegisterA(0xC1),
            // ID pins PA6, PA4, PA2 and PA1: $12, the Quadra 800. PA1 high
            // also tells the ROM that the RAM has both data buses.
            Self::Quadra800 => via::RegisterA(0x93),
        }
    }

    /// The ids of the NuBus slots of this model that take a card
    pub fn nubus_slots(self) -> &'static [&'static str] {
        match self {
            Self::MacII | Self::MacIIFDHD | Self::MacIIx => &["9", "A", "B", "C", "D", "E"],
            Self::MacIIcx => &["9", "A", "B"],
            Self::Quadra700 => &["D", "E"],
            Self::Quadra800 => &["C", "D", "E"],
            _ => &[],
        }
    }

    pub fn via2_b_in(self) -> macii::via2::RegisterB {
        match self {
            Self::Early128K
            | Self::Early512K
            | Self::Early512Ke
            | Self::Plus
            | Self::SE
            | Self::SeFdhd
            | Self::Portable
            | Self::Portable15MB
            | Self::Classic
            | Self::LC
            | Self::LCII
            | Self::LCIII
            | Self::Lisa1
            | Self::Lisa25
            | Self::Lisa210 => panic!("Invalid operation for this model"),
            Self::MacII | Self::MacIIFDHD | Self::MacIIcx => macii::via2::RegisterB(0xFF),
            Self::MacIIx | Self::SE30 => macii::via2::RegisterB(0x87),
            Self::Quadra700 | Self::LC475 | Self::Quadra800 => macii::via2::RegisterB(0xCF),
        }
    }

    /// ASC channel outputs are backwards on these models
    pub const fn asc_swapped_outputs(self) -> bool {
        matches!(self, Self::SE30 | Self::MacII | Self::MacIIFDHD)
    }
}

impl MacModel {
    fn rom_digest(rom: &[u8]) -> String {
        let mut hash = Sha256::new();
        hash.update(rom);
        let digest = hash.finalize();
        hex::encode(digest)
    }

    /// Detects the Mac model from a given ROM file
    pub fn detect_from_rom(rom: &[u8]) -> Option<Self> {
        let digest = Self::rom_digest(rom);

        // For auto-detect, only return the first model in the list so e.g.
        // the Plus is chosen for the Plus ROMs and not the 512Ke
        Self::ROMS
            .iter()
            .find(|(h, _)| h == &digest)
            .map(|(_, models)| models[0])
    }

    /// Whether a Lisa boot ROM is the Screen Kit's, rev 3A
    pub fn is_lisa_screen_kit_rom(rom: &[u8]) -> bool {
        Self::rom_digest(rom) == Self::LISA_ROM_3A
    }

    /// Checks whether the provided ROM is valid for this model
    pub fn is_valid_rom(&self, rom: &[u8]) -> bool {
        let digest = Self::rom_digest(rom);

        Self::ROMS
            .iter()
            .any(|(h, models)| h == &digest && models.contains(self))
    }
}

impl Display for MacModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Early128K => "Macintosh 128K",
                Self::Early512K => "Macintosh 512K",
                Self::Early512Ke => "Macintosh 512Ke",
                Self::Plus => "Macintosh Plus",
                Self::SE => "Macintosh SE",
                Self::SeFdhd => "Macintosh SE (FDHD)",
                Self::Classic => "Macintosh Classic",
                Self::Portable => "Macintosh Portable",
                Self::Portable15MB => "Macintosh Portable (15MB RAM Mod)",
                Self::MacII => "Macintosh II",
                Self::MacIIFDHD => "Macintosh II (FDHD)",
                Self::MacIIx => "Macintosh IIx",
                Self::MacIIcx => "Macintosh IIcx",
                Self::SE30 => "Macintosh SE/30",
                Self::LC => "Macintosh LC",
                Self::LCII => "Macintosh LC II",
                Self::LCIII => "Macintosh LC III",
                Self::Quadra700 => "Macintosh Quadra 700",
                Self::LC475 => "Macintosh LC 475",
                Self::Quadra800 => "Macintosh Quadra 800",
                Self::Lisa1 => "Apple Lisa 1",
                Self::Lisa25 => "Apple Lisa 2/5",
                Self::Lisa210 => "Apple Lisa 2/10",
            }
        )
    }
}

/// Definitions of Macintosh monitors
#[derive(
    Clone,
    Copy,
    strum::IntoStaticStr,
    Default,
    Serialize,
    Deserialize,
    Debug,
    strum::EnumIter,
    Eq,
    PartialEq,
)]
pub enum MacMonitor {
    /// Macintosh 12" RGB monitor
    RGB12,
    /// Macintosh 14" high-res
    #[default]
    HiRes14,
    /// Macintosh 16" RGB monitor (832x624)
    RGB16,
    /// Macintosh 21" RGB monitor (1152x870)
    RGB21,
    /// Macintosh 15" Portrait monitor (640x870, B&W)
    PortraitBW,
    /// Macintosh 21" Two-Page monitor (1152x870, B&W)
    TwoPageBW,
    /// VGA monitor (640x480)
    VGA,
    /// Macintosh 19" RGB monitor (1024x768)
    RGB19,
    /// Nothing on the connector of the video
    NoMonitor,
    /// The Lisa's own screen
    Lisa,
    /// The screen of a Lisa with the Screen Kit
    LisaScreenKit,
}

/// Timing of a video signal: dots per line and lines per frame, blanking
/// included, and the dot clock
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoTiming {
    pub h_total: Ticks,
    pub v_total: Ticks,
    /// Dots per second
    pub dot_clock: Ticks,
}

impl VideoTiming {
    pub const fn new(h_total: Ticks, v_total: Ticks, dot_clock: Ticks) -> Self {
        Self {
            h_total,
            v_total,
            dot_clock,
        }
    }

    /// Frames per second
    pub fn refresh_rate(self) -> f64 {
        self.dot_clock as f64 / (self.h_total * self.v_total) as f64
    }

    /// Length of a frame in ticks of a clock of `frequency` ticks per second
    pub const fn frame_period(self, frequency: Ticks) -> Ticks {
        ((frequency as u128 * self.h_total as u128 * self.v_total as u128) / self.dot_clock as u128)
            as Ticks
    }
}

impl Display for MacMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if *self == Self::NoMonitor {
            return write!(f, "No monitor");
        }
        write!(
            f,
            "{} ({}x{})",
            match self {
                Self::RGB12 => "Macintosh 12\" RGB monitor",
                Self::HiRes14 => "Macintosh 14\" high-resolution",
                Self::RGB16 => "Macintosh 16\" RGB monitor",
                Self::RGB21 => "Macintosh 21\" RGB monitor",
                Self::PortraitBW => "Macintosh 15\" Portrait monitor",
                Self::TwoPageBW => "Macintosh 21\" Two-Page monitor",
                Self::VGA => "VGA monitor",
                Self::RGB19 => "Macintosh 19\" RGB monitor",
                Self::NoMonitor => "",
                Self::Lisa => "Standard Lisa",
                Self::LisaScreenKit => "Lisa Screen Kit",
            },
            self.width(),
            self.height()
        )
    }
}

impl MacMonitor {
    pub fn sense(self) -> [u8; 4] {
        match self {
            Self::RGB12 => [2, 2, 0, 2],
            Self::HiRes14 => [6, 2, 4, 6],
            /* RGB15 => [5, 1, 0, 1] according to TN HW30, detected as RGB16 */
            Self::RGB16 => [7, 2, 5, 2],
            Self::RGB21 => [0, 0, 0, 0],
            Self::PortraitBW => [1, 1, 1, 0],
            Self::TwoPageBW => [3, 1, 0, 0],
            // 111 then 01 01 11 in the LC III Developer Note, which the LC III
            // ROM only takes with lines 0 and 2 the other way round
            Self::VGA => [7, 1, 1, 6],
            Self::RGB19 => [7, 3, 4, 4],
            // No line is tied to another or to the ground: 111, then 11 11 11 for the other
            // two lines while each is driven low (Macintosh LC III Developer Note, monitor
            // sense codes)
            // The Lisa has no sense lines: as no monitor
            Self::NoMonitor | Self::Lisa | Self::LisaScreenKit => [7, 3, 5, 6],
        }
    }

    pub fn width(self) -> usize {
        match self {
            Self::RGB12 => 512,
            Self::HiRes14 => 640,
            Self::RGB16 => 832,
            Self::RGB21 => 1152,
            Self::PortraitBW => 640,
            Self::TwoPageBW => 1152,
            Self::VGA => 640,
            Self::RGB19 => 1024,
            Self::NoMonitor => 0,
            Self::Lisa => 720,
            Self::LisaScreenKit => 608,
        }
    }

    pub fn height(self) -> usize {
        match self {
            Self::RGB12 => 384,
            Self::HiRes14 => 480,
            Self::RGB16 => 624,
            Self::RGB21 => 870,
            Self::PortraitBW => 870,
            Self::TwoPageBW => 870,
            Self::VGA => 480,
            Self::RGB19 => 768,
            Self::NoMonitor => 0,
            Self::Lisa => 364,
            Self::LisaScreenKit => 431,
        }
    }

    /// Timing of the video signal the monitor takes
    pub const fn timing(self) -> VideoTiming {
        match self {
            // 640 x 407 dots at 15.6672 MHz (60.15 Hz)
            Self::RGB12 => VideoTiming::new(640, 407, 15_667_200),
            // 864 x 525 dots at 30.24 MHz (66.67 Hz)
            Self::HiRes14 => VideoTiming::new(864, 525, 30_240_000),
            // 1152 x 667 dots at 57.2832 MHz (74.55 Hz)
            Self::RGB16 => VideoTiming::new(1152, 667, 57_283_200),
            // 832 x 918 dots at 57.2832 MHz (75.00 Hz)
            Self::PortraitBW => VideoTiming::new(832, 918, 57_283_200),
            // 1456 x 915 dots at 100 MHz (68.68 kHz, 75.06 Hz)
            Self::RGB21 | Self::TwoPageBW => VideoTiming::new(1456, 915, 100_000_000),
            // 800 x 525 dots at 25.175 MHz (59.94 Hz)
            Self::VGA => VideoTiming::new(800, 525, 25_175_000),
            // 1328 x 804 dots at 80 MHz (60.24 kHz, 74.93 Hz)
            Self::RGB19 => VideoTiming::new(1328, 804, 80_000_000),
            // Nothing to drive: the card keeps the 60 Hz it had before
            Self::NoMonitor => VideoTiming::new(1, 1, 60),
        }
    }

    pub fn has_color(self) -> bool {
        match self {
            Self::RGB12 | Self::HiRes14 | Self::RGB16 | Self::RGB19 | Self::RGB21 | Self::VGA => {
                true
            }
            Self::PortraitBW
            | Self::TwoPageBW
            | Self::NoMonitor
            | Self::Lisa
            | Self::LisaScreenKit => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_refresh_rates() {
        // The published rates of each monitor
        for (monitor, hz) in [
            (MacMonitor::RGB12, 60.15),
            (MacMonitor::HiRes14, 66.67),
            (MacMonitor::RGB16, 74.55),
            (MacMonitor::PortraitBW, 75.0),
            (MacMonitor::RGB21, 75.06),
            (MacMonitor::TwoPageBW, 75.06),
            (MacMonitor::VGA, 59.94),
            (MacMonitor::RGB19, 74.93),
        ] {
            let rate = monitor.timing().refresh_rate();
            assert!((rate - hz).abs() < 0.01, "{monitor:?}: {rate}");
        }
    }

    #[test]
    fn frame_period_in_ticks() {
        // As the V8 works it out, in cycles of C16M
        assert_eq!(
            MacMonitor::HiRes14.timing().frame_period(15_667_200),
            864 * 525 * 15_667_200 / 30_240_000
        );
        assert_eq!(
            MacMonitor::RGB12.timing().frame_period(15_667_200),
            640 * 407
        );
    }

    #[test]
    fn interleave_early_plus() {
        for m in &[MacModel::Early128K, MacModel::Early512K, MacModel::Plus] {
            assert!(!m.ram_interleave_cpu(0));
            assert!(!m.ram_interleave_cpu(1));
            assert!(!m.ram_interleave_cpu(2));
            assert!(!m.ram_interleave_cpu(3));
            assert!(m.ram_interleave_cpu(4));
            assert!(m.ram_interleave_cpu(5));
            assert!(m.ram_interleave_cpu(6));
            assert!(m.ram_interleave_cpu(7));
            assert!(!m.ram_interleave_cpu(8));
        }
    }

    #[test]
    fn interleave_se_classic() {
        for m in &[MacModel::SE, MacModel::Classic] {
            assert!(!m.ram_interleave_cpu(0));
            assert!(!m.ram_interleave_cpu(1));
            assert!(!m.ram_interleave_cpu(2));
            assert!(!m.ram_interleave_cpu(3));
            assert!(m.ram_interleave_cpu(4));
            assert!(m.ram_interleave_cpu(5));
            assert!(m.ram_interleave_cpu(6));
            assert!(m.ram_interleave_cpu(7));
            assert!(m.ram_interleave_cpu(8));
            assert!(m.ram_interleave_cpu(9));
            assert!(m.ram_interleave_cpu(10));
            assert!(m.ram_interleave_cpu(11));
            assert!(m.ram_interleave_cpu(12));
            assert!(m.ram_interleave_cpu(13));
            assert!(m.ram_interleave_cpu(14));
            assert!(m.ram_interleave_cpu(15));
            assert!(!m.ram_interleave_cpu(16));
        }
    }
}
