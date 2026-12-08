//! Apple IIe Card for the Macintosh LC family (PDS slot $E).
//!
//! The card combines a 65C02 CPU, the LSI Logic "Gemini" ASIC (a Mega II
//! derivative providing the Apple IIe memory model, soft switches and the
//! host-side register block), an IWM disk controller and 256 KB of RAM.
//! It has no IIe ROM chips: the IIe Startup application on the Mac loads
//! the ROM image (a patched enhanced IIe ROM, boot shim and vectors) into
//! card RAM through the Slinky and then releases the 65C02 from reset.
//! The Mac's 68020 acts as the service processor, polling the card's trap
//! registers, rendering the screen in the V8's 560×384 Apple II mode and
//! emulating the slot devices.
//!
//! `docs/misc/apple-iie-card.md` describes the card, its host protocol and
//! the evidence behind each fact.  "The spec" below is that document.
//!
//! # Card RAM layout (256 KB)
//!
//! The card has no IIe ROM chips: the IIe Startup application downloads
//! the images into the upper half through the Slinky (validated by the
//! self-test, `replays_the_iie_selftest`):
//!
//! | Offset    | Size  | Contents                                    |
//! |-----------|-------|---------------------------------------------|
//! | `0x00000` | 64 KB | IIe main RAM; language card bank 2 is at    |
//! |           |       | `$C000`, bank 1 at `$D000`, the rest at     |
//! |           |       | `$E000`–`$FFFF`                             |
//! | `0x10000` | 64 KB | IIe aux RAM (same layout)                   |
//! | `0x20000` | 16 KB | the **main** ROM (A2EMonitorROM, CPU        |
//! |           |       | `$C000`–`$FFFF` = card addr − `$C000`; the  |
//! |           |       | normal view, RESET vector at `+0x3FFA`)     |
//! | `0x24000` | 16 KB | D1 (the alternate firmware bank: the        |
//! |           |       | NMI-IRQ receiver at `+0x1000` = CPU `$D000`,|
//! |           |       | INTCX `+0x03FA`, PFI `+0x1400`–`+0x36FF`,   |
//! |           |       | vectors `+0x3FFA`)                          |
//! | `0x28000` | 16 KB | D2 (the second alternate bank, `$C02B`      |
//! |           |       | bit 3)                                      |
//! | `0x2C000` | 16 KB | slot ROM bank (`$C100`–`$C7FF` slot ROMs,   |
//! |           |       | 5.25" `$C800` code at bank `$F000`)         |
//! | `0x30000` | 64 KB | upper-aux half (the Slinky's `$11` lane     |
//! |           |       | with `$0D` bit 3 set); in place of aux RAM  |
//! |           |       | for the 65C02 while `$0D` bit 2 is set      |
//!
//! # The trap mechanism
//!
//! When the 65C02 touches an area that the Mac-side IIe Startup
//! application must see (display stores, video soft switches, slot I/O —
//! full list in Apple TN AIIE #10), the Gemini halts the CPU and latches
//! the address, the data and a trap code.  The host polls the register
//! block, handles the trap, and writes the ack.  The CPU stops at the bus
//! cycle itself, and a read gets the host's answer (see [`cpu`] for the
//! CPU-side contract).  While a disk turns, display stores don't stop it.
//!
//! # Host register block
//!
//! Sixteen-bit big-endian registers at offsets `$00`–`$20`, repeated every
//! `$40` bytes where A23-A20 = `$E`.  The card shows them while the slot's
//! /FC3 line is low, and its declaration ROM while it is high.
//! The card is a **16-bit port**, and the Slinky transfers once per bus
//! cycle (a word moves main+aux at the same address, one increment; a byte
//! moves one lane, one increment).
//!
//! | Offset | Read                        | Write                          |
//! |--------|-----------------------------|--------------------------------|
//! | `$01`  | trap code (0 = none)        | —                              |
//! | `$04`  | trap address                | —                              |
//! | `$08`  | video soft-switch byte      | —                              |
//! | `$09`  | bit 7 = keyboard strobe     | —                              |
//! | `$0C`  | trap data                   | **trap ack / resume**          |
//! | `$0D`  | control register (bit 7 AKD,| same                           |
//! |        | 6 VBL, 4 firmware write, 3  |                                |
//! |        | Slinky upper half, 2 upper  |                                |
//! |        | aux for the 65C02)          |                                |
//! | `$10`  | Slinky main lane            | Slinky main lane               |
//! | `$11`  | Slinky aux lane             | Slinky aux lane                |
//! | `$18`  | as written                  | key code (a new key)           |
//! | `$19`  | as written                  | read-trap answer (resumes)     |
//! | `$1C`  | Slinky address              | same                           |
//! | `$20`  | control reg 2 / 3           | same (bit 7 = run, 5 = IRQ,    |
//! |        |                             | 4 = motor, 3 = free run)       |
//!
//! The trap-code table, the `$0D`/`$20` bit meanings and the memory map
//! are validated by the self-test; the remaining provisional pieces are
//! marked in the source.

pub mod cpu;
pub mod disk;
pub mod unidisk;

use std::cell::RefCell;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::bus::native_clock::C16M_FREQUENCY;
use crate::debuggable::{Debuggable, DebuggableProperties};
use crate::devices::{
    AddedBusInfo, AppleIIeCardFunction, BusKind, BusOps, DeviceConfig, DeviceModel, DeviceOps,
    FunctionConfig, FunctionInfo, FunctionMut, MadeDevice, ModelInfo, bus_id,
};
use crate::emulator::EmuContext;
use crate::mac::dma::DmaOps;
use crate::mac::pds::PdsSlot;
use crate::tickable::Ticks;
#[cfg(feature = "iie-debug")]
use log::{Level, log_enabled};

use cpu::cpu::Cpu;
use cpu::{Address, Bus6502, ReadKind, Variant};
use disk::DiskII;

/// A device on the card's external disk port (the Y-cable's floppy
/// connector)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum IieDiskDevice {
    /// Nothing connected
    #[default]
    None,
    /// An Apple 5.25 Drive
    Apple525,
    /// A UniDisk 3.5
    UniDisk35,
}

/// Settings of the Apple IIe Card, chosen with the machine
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IieCardSettings {
    /// The Egret's J17 "security" jumper is installed, which locks out
    /// the Option Panel configuration
    pub security_jumper: bool,
    /// The devices on the external disk port, in daisy-chain order.
    /// A UniDisk 3.5 must come first; the second device plugs into
    /// the first.
    pub disk_chain: [IieDiskDevice; 2],
}

impl Default for IieCardSettings {
    fn default() -> Self {
        Self {
            security_jumper: false,
            disk_chain: [IieDiskDevice::Apple525, IieDiskDevice::None],
        }
    }
}

impl IieCardSettings {
    /// The number of 5.25" drives on the external disk port. The IIe
    /// numbers them in chain order, so with a UniDisk first the 5.25"
    /// drive behind it is drive 1.
    pub fn drives_525(&self) -> usize {
        self.disk_chain
            .iter()
            .filter(|&&d| d == IieDiskDevice::Apple525)
            .count()
    }

    /// Whether a UniDisk 3.5 is on the external disk port.
    pub fn has_unidisk(&self) -> bool {
        self.disk_chain[0] == IieDiskDevice::UniDisk35
    }
}

/// What is connected to the card's game port (the Y-cable's 9-pin
/// connector), as the host sees it
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamePort {
    /// Paddle (joystick axis) positions, 0 to 255, or None if nothing
    /// is connected. The 9-pin connector has paddles 0 and 1 only, as
    /// on the IIc [INF].
    pub paddles: [Option<u8>; 2],
    /// Buttons 0 and 1
    pub buttons: [bool; 2],
    /// Host keys are driving the joystick. Once they stop, it stays
    /// connected and centred until the next reset of the IIe: a game
    /// that found it would take an empty port for a stick held down and
    /// to the right.
    pub keep_stick: bool,
}

/// Debug output for the card, compiled in only with the `iie-debug`
/// cargo feature.
macro_rules! iie_debug {
    ($($arg:tt)*) => {
        #[cfg(feature = "iie-debug")]
        log::debug!($($arg)*);
    };
}

/// Size of the card RAM: 256 KB.
pub const RAM_SIZE: usize = 256 * 1024;

/// Offset of the IIe main RAM (64 KB).  `$0000`–`$BFFF` is plain RAM;
/// `$C000`–`$FFFF` is the language-card RAM (see [`BusState::lc_index`]).
pub const MAIN_RAM: usize = 0x0_0000;
/// Offset of the IIe aux RAM (64 KB); same layout as the main bank.
pub const AUX_RAM: usize = 0x1_0000;
/// Offset of the upper-main half's first 16 KB (card `0x20000`): the
/// **main** ROM (A2EMonitorROM, CPU `$C000`–`$FFFF`) — the normal ROM
/// view, with the RESET vector at `+0x3FFA`.
pub const FW_MAIN: usize = 0x2_0000;
/// Offset of D1 (card `0x24000`): the alternate firmware bank — the
/// NMI-IRQ receiver at `+0x1000` (CPU `$D000`), INTCX at `+0x03FA`,
/// PFI at `+0x1400`–`+0x36FF`, vectors at `+0x3FFA`.
pub const FW_D1: usize = 0x2_4000;
/// Offset of D2 (card `0x28000`): the second alternate bank, selected
/// by `$C02B` bit 3.
pub const FW_D2: usize = 0x2_8000;
/// Offset of the slot ROM bank (16 KB, IIe `$C100`–`$C7FF` slot ROMs,
/// slot 1–7 `$C8xx` images at bank `$C800`+n·`$800`); the top quarter
/// of the upper-main half.
pub const FW_SLOT_ROMS: usize = 0x2_C000;
/// Base of the upper-aux half (64 KB), the Slinky's `$11` lane with
/// `$0D` bit 3 set, and the 65C02's aux memory with `$0D` bit 2 set.
pub const UPPER_AUX: usize = 0x3_0000;

/// The card's declaration ROM, which tells the Mac's Slot Manager what the card
/// is.  Read from a real card.
///
/// It has the format of "Designing Cards and Drivers for the Macintosh Family":
/// lists of 4-byte entries, each an ID and a 24-bit value or the offset of the
/// data from the entry.  ID `$FF` ends a list.  The length and the checksum in
/// the format block are 0.
#[rustfmt::skip]
pub const DECL_ROM: [u8; 128] = [
    // $00: the directory, the board's resource and the card's own
    0x01, 0x00, 0x00, 0x0C,
    0x80, 0x00, 0x00, 0x20,
    0xFF, 0x00, 0x00, 0x00,
    // $0C: the board's type, name and board ID
    0x01, 0x00, 0x00, 0x10,
    0x02, 0x00, 0x00, 0x2C,
    0x20, 0x00, 0x00, 0x2F,
    0xFF, 0x00, 0x00, 0x00,
    // $1C: category 1 (board), type 0, software 0, hardware 0
    0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    // $24: the card's type and name, and an ID of its own
    0x01, 0x00, 0x00, 0x10,
    0x02, 0x00, 0x00, 0x28,
    0x80, 0x00, 0x80, 0x07,
    0xFF, 0x00, 0x00, 0x00,
    // $34: category 10 (CPU), type 21, software 1, hardware 1
    0x00, 0x0A, 0x00, 0x15, 0x00, 0x01, 0x00, 0x01,
    // $3C: "Apple IIe Emulator"
    0x41, 0x70, 0x70, 0x6C, 0x65, 0x20, 0x49, 0x49, 0x65, 0x20,
    0x45, 0x6D, 0x75, 0x6C, 0x61, 0x74, 0x6F, 0x72, 0x00, 0x00,
    // $50: "CPU_AppleII_AppleIIe_DblExp"
    0x43, 0x50, 0x55, 0x5F, 0x41, 0x70, 0x70, 0x6C, 0x65, 0x49, 0x49, 0x5F,
    0x41, 0x70, 0x70, 0x6C, 0x65, 0x49, 0x49, 0x65, 0x5F,
    0x44, 0x62, 0x6C, 0x45, 0x78, 0x70, 0x00,
    // $6C: the format block: offset of the directory, length, checksum,
    // revision 1, format 1, test pattern, reserved, all four byte lanes
    0x00, 0xFF, 0xFF, 0x94,
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x01, 0x01, 0x5A, 0x93, 0x2B, 0xC7, 0x00, 0x0F,
];

/// The card's own crystal, the Apple IIe's 14.318 MHz, in Hz
const CRYSTAL_HZ: i64 = 14_318_180;
/// The 65C02's clock in normal mode, without the long cycle that an Apple IIe
/// makes once in 65 (measured on a real card)
const NORMAL_HZ: i64 = CRYSTAL_HZ / 14;
/// Its effective clock in fast mode, `$C02B` bit 2: one cycle in 32 is lost
/// (measured on a real card), probably to refresh the RAM [INF]
const FAST_HZ: i64 = CRYSTAL_HZ / 7 * 31 / 32;

/// The IWM's clock is half the crystal's, whatever the speed of the 65C02.
/// These are its clocks in a cycle of the 65C02, in 31sts because of the cycles
/// lost in fast mode.
const IWM_CLOCK_FRACTION: Ticks = 31;
const IWM_CLOCKS_NORMAL: Ticks = 7 * IWM_CLOCK_FRACTION;
const IWM_CLOCKS_FAST: Ticks = 7 * 32 / 2;

/// C16M, in which the machine counts the card's time, in Hz
const C16M_HZ: i64 = C16M_FREQUENCY as i64;

/// A paddle timer's length per count of PREAD, in normal-mode cycles:
/// PREAD (`$FB1E`) is an 11 µs loop, and 255 takes about 2.82 ms (Apple
/// TN AIIE #6). Its loop reads `$C064,X` every 11 cycles, the first
/// read 10 cycles after the `$C070` trigger.
const PADDLE_CYCLES_PER_COUNT: i64 = 11;
/// A paddle timer's length at position 0, in normal-mode cycles: half a
/// PREAD loop before its first read, so that position n reads as n
const PADDLE_BASE_CYCLES: i64 = 5;
/// The position of a joystick kept connected after `GamePort::keep_stick`
const PADDLE_CENTRE: u8 = 128;
/// How long the IIe stays in front after the host last wrote `$20`. IIe
/// Startup's VBL task writes it about 60 times a second while the IIe is in
/// front, with gaps of a little over 0.1 s while a 5.25" disk is read, and not
/// at all while the Option Panel or another Mac application is (seen running
/// IIe Startup 2.2).
const IN_FRONT_TIMEOUT: Ticks = C16M_FREQUENCY / 2;
/// How long the host must keep writing `$20` before the IIe is in front: at
/// launch, IIe Startup's self-test writes it for about 0.1 s with the Mac
/// desktop still shown.
const IN_FRONT_SETTLE: Ticks = C16M_FREQUENCY;

/// What kind of access trapped the 65C02.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum TrapKind {
    /// Store to a text/lores or hires page, with the bank, page and
    /// mode that determine the trap code.
    Display { aux: bool, page2: bool, hires: bool },
    /// Write to the 80STORE / 80COL / ALTCHARSET switches
    SoftSwitch,
    /// `$C050`–`$C057` display switches (read or write)
    DisplaySwitch,
    /// `$C058`–`$C05F` annunciators (read or write)
    Annunciator,
    /// `$C040`–`$C04F`, a strobe of the IIe's game connector that the card
    /// doesn't have
    Strobe,
    /// `$C060`–`$C067` buttons and paddles (`$21` bit 1)
    GamePort,
    /// Slot I/O (`$C090`–`$C0DF`, `$C0F0`–`$C0FF`)
    SlotIo,
    /// `$C070`–`$C07F` — the host-service cells: PDLTRIG, the `$C072`
    /// `$5A`/`$00` handshake, the `$C078`–`$C07C` register mailbox
    /// (A, X, Y, P, S) and `$C07D` the service-call number.  Writes
    /// deliver the data via `$0C`, reads are answered via `$19`.
    Mailbox,
    /// `$CFFF` (any access: clears INTC8ROM), with the selected slot
    C8Switch { slot: u8 },
    /// Slot 6 motor switch (`$C0E8` off / `$C0E9` on, read or write)
    Motor { on: bool },
    /// Any other access, while `$20` bit 3 is clear
    Step,
}

impl TrapKind {
    /// The trap kind for a given trapped address.
    fn of(addr: u16) -> Self {
        match addr {
            0xC040..=0xC04F => Self::Strobe,
            0xC050..=0xC057 => Self::DisplaySwitch,
            0xC058..=0xC05F => Self::Annunciator,
            0xC060..=0xC067 => Self::GamePort,
            0xC070..=0xC07F => Self::Mailbox,
            0xC0E8 => Self::Motor { on: false },
            0xC0E9 => Self::Motor { on: true },
            _ => Self::SlotIo,
        }
    }

    /// Trap code as seen in the host register `$01`, per the self-test
    /// (`Conf` 1000/1001) and the driver's dispatch table.  Bits 7:6
    /// come from `$0D` bits 1:0; the driver masks with `& $3F`.
    ///
    /// - Display stores: `$02` text / `$04` hires, `+$08` aux,
    ///   `+$20` page 2, `+$01` while `$20` bit 4 (motor) is set.
    /// - `$20`/`$21` the `$C0xx` switch writes/reads (data via `$0C`,
    ///   answers via `$19`).
    /// - `$08`/`$09` slot I/O write/read.
    /// - `$10`–`$1F` access to `$CFFF`: bit 0 is set for a read, bits 3:1
    ///   are the number of the chosen slot, in reverse order.
    /// - `$38`/`$28` motor on/off (read or write).
    fn code(self, write: bool, ctrl: u8, ctrl2: u8) -> u8 {
        let hi = (ctrl & 0x03) << 6;
        let base = match self {
            Self::Display { aux, page2, hires } => {
                // text = $02, hires = $04; +$08 aux, +$20 page 2,
                // +$01 while `$20` bit 4 (motor) is set.
                let mut c = if hires { 0x04 } else { 0x02 };
                if aux {
                    c |= 0x08;
                }
                if page2 {
                    c |= 0x20;
                }
                if ctrl2 & 0x10 != 0 {
                    c |= 0x01;
                }
                c
            }
            Self::SoftSwitch => 0x20,
            Self::DisplaySwitch
            | Self::Annunciator
            | Self::Strobe
            | Self::GamePort
            | Self::Mailbox => {
                if write {
                    0x20
                } else {
                    0x21
                }
            }
            Self::C8Switch { slot } => {
                // The slot's three bits are in reverse order
                0x10 | (slot.reverse_bits() >> 5) << 1 | !write as u8
            }
            Self::SlotIo => {
                if write {
                    0x08
                } else {
                    0x09
                }
            }
            Self::Motor { on } => {
                if on {
                    0x38
                } else {
                    0x28
                }
            }
            Self::Step => 0x01,
        };
        base | hi
    }
}

/// A latched trap, as reported through the host register block.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
struct Trap {
    /// The trap code (see [`TrapKind::code`]).
    code: u8,
    /// The IIe address, as the host sees it in `$04`
    addr: u16,
    /// The byte written or, for a read, what is on the 65C02's bus
    data: u8,
}

/// The Apple IIe soft switches: the state the 65C02 itself sets by
/// touching `$C000`–`$C0FF`, the slot ROM space and `$CFFF`, held by the
/// Gemini as the IIe's MMU and IOU would.  A soft reset puts them all
/// back to [`SoftSwitches::default`].  The rest of the card's state
/// (memory, the Mac host registers, the interrupt lines, peripherals)
/// is in [`BusState`].
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
struct SoftSwitches {
    // --- Memory configuration ($C000-$C00F)
    /// 80STORE: PAGE2 selects main or aux for text page 1 (and hi-res page 1 with HIRES).
    store80: bool,
    /// RAMRD: reads of `$0200`–`$BFFF` come from aux RAM.
    ramrd: bool,
    /// RAMWRT: writes to `$0200`–`$BFFF` go to aux RAM.
    ramwrt: bool,
    /// INTCXROM: `$C100`–`$CFFF` shows the internal ROM, not the slot ROMs.
    intcxrom: bool,
    /// ALTZP: the zero page, the stack and the language card use aux RAM.
    altzp: bool,
    /// INTC3ROM (SLOTC3ROM off): `$C300`–`$C3FF` shows the internal 80-column firmware.
    intc3rom: bool,
    /// 80COL: the display shows 80 columns.
    col80: bool,
    /// ALTCHARSET: the alternate character set (MouseText, no flashing).
    altchar: bool,

    // --- Expansion ROM space ($C100-$CFFF)
    /// INTC8ROM: `$C800`–`$CFFF` shows the internal ROM (set by any
    /// `$C300`–`$C3FF` access with INTC3ROM on, cleared by any `$CFFF`
    /// access).
    intc8rom: bool,
    /// The slot whose `$C8xx` image shows at `$C800`–`$CFFF` (selected
    /// by any `$Cn00`–`$CnFF` access with INTCXROM off; 0 before that).
    cnxx_slot: u8,

    // --- Display ($C050-$C05F)
    /// TEXT: text mode (`$C051`), graphics when off (`$C050`).
    text: bool,
    /// MIXED: four lines of text below the graphics.
    mixed: bool,
    /// PAGE2: display page 2 (with 80STORE, the main/aux select instead).
    page2: bool,
    /// HIRES: hi-res graphics rather than lo-res.
    hires: bool,
    /// DHIRES: double hi-res (the inverse of AN3, `$C05E` on).
    dhires: bool,
    /// AN0–AN3: the game port's annunciator outputs (`$C058`–`$C05F`).
    an: [bool; 4],

    // --- Language card ($C080-$C08F)
    /// The `$D000`–`$DFFF` window shows LC bank 2 rather than bank 1.
    lc_bank2: bool,
    /// Reads of `$D000`–`$FFFF` come from LC RAM, not the ROM.
    lc_read: bool,
    /// Writes to `$D000`–`$FFFF` go to LC RAM.
    lc_write: bool,
    /// The last access to a language card switch was a read of an odd
    /// address: one more enables the writes (the IIe's prewrite).
    lc_prewrite: bool,

    // --- Card-specific
    /// `$C02B` control register: bit 3 = alternate firmware bank (0 = D1,
    /// 1 = D2), bit 2 = fast mode, bit 1 = HDSEL, bit 0 = /3.5DISK.  Apple's
    /// firmware uses the others too, but they have no effect on a real card.
    c02b: u8,
    /// `$C072` latch: the firmware writes `$5A` or `$00`, to ask the host
    /// for `$0D` bit 4 on or off.
    c072: u8,
    /// `$C029` switched in the alternate firmware bank (D1/D2).
    alt_fw: bool,
    /// `$C030` speaker toggle.
    speaker: bool,
}

impl Default for SoftSwitches {
    fn default() -> Self {
        Self {
            store80: false,
            ramrd: false,
            ramwrt: false,
            // SLOTCXROM at reset (the slot ROMs show at $C100+; the
            // firmware's own INIT thunk sets $C007 before it jumps
            // there, see its $C20A exit).
            intcxrom: false,
            altzp: false,
            intc3rom: true,
            col80: false,
            altchar: false,
            intc8rom: false,
            cnxx_slot: 0,
            // All display switches start OFF: the Mac-side driver's
            // displayed-mode copy starts at 0 ("graphics") and only
            // recomputes after a switch trap that changes the switch
            // copy, so register $08 must read $00 until the 65C02
            // runs — with TEXT on at reset the app would never
            // recompute the mode and every full redraw would come out
            // lo-res.
            text: false,
            mixed: false,
            page2: false,
            hires: false,
            dhires: false,
            an: [false; 4],
            lc_bank2: true,
            // After reset the LC windows read the ROM image until the
            // LC switches enable RAM reads.
            lc_read: false,
            lc_write: false,
            lc_prewrite: false,
            c02b: 0,
            c072: 0,
            alt_fw: false,
            speaker: false,
        }
    }
}

/// The Mac host registers that the 65C02's side of the card uses (the
/// host block's control registers).  The host-only ones, such as the
/// data-out register, are in [`PdsIIeCard`].
#[derive(Serialize, Deserialize, Default)]
struct HostRegs {
    /// The `$0D` control register: bit 7 AKD (any key down, read at
    /// `$C010`), bit 6 VBL (read at `$C019`), bit 4 ROM write enable,
    /// bit 3 Slinky upper-128K select, bit 2 upper aux for the 65C02,
    /// bits 1:0 echoed in the trap code's bits 7:6.
    ctrl: u8,
    /// The `$20` control register: bit 7 run, bit 5 IRQ to the 65C02,
    /// bit 4 the host's motor state (display traps report odd codes),
    /// bit 3 free run: while it is clear, every bus cycle traps.
    ctrl2: u8,
    /// The `$21` control register (host register `$20` low byte): the
    /// **display-trap enable mask** (§4.3 of the spec) — bit 7 hi-res
    /// page 1, 6 hi-res page 2, 5 text page 1, 4 text page 2, 3 aux
    /// text, 2 aux hi-res; bit 1 enables the traps of `$C060`-`$C067`.
    ctrl3: u8,
}

/// Everything the 65C02's bus needs to answer an access: the card RAM,
/// the soft switches, the Mac host registers, the Gemini's trap and interrupt
/// logic and the IIe peripherals.  Shared between the 65C02 side
/// ([`PdsIIeBus`]) and the host side ([`PdsIIeCard`]).
#[derive(Serialize, Deserialize, Default)]
struct BusState {
    // --- Memory and switches
    /// The 256 KB card RAM.
    ram: Vec<u8>,
    /// The IIe soft switches.
    sw: SoftSwitches,

    // --- Mac host registers
    /// The host registers the 65C02's side uses.
    host: HostRegs,

    // --- Traps and run control
    /// The latched trap; the 65C02 is suspended while this is set.
    trap: Option<Trap>,
    /// The display store that the card recorded while `$20` bit 4 (motor) is
    /// set, until the host reads its address in `$04`.  It doesn't stop the
    /// 65C02.  `$01`, `$04` and `$0C` show it in place of `trap`.
    recorded: Option<Trap>,
    /// The host's answer to the read that the 65C02 is stopped at, if it
    /// gave one: the 65C02 gets it instead of what is on its bus.
    answer: Option<u8>,

    // --- Interrupts
    /// The 65C02 took an NMI and hasn't done an RTI yet: the pages `$D0`
    /// and `$FF` show the alternate firmware (D1/D2 per `$C02B` bit 3),
    /// which has the vector and the handler.  The rest stays in the bank
    /// in place, so that the handler can read the `nn` operand at the call
    /// site.  [INF] the exact pages: a real card showed the alternate
    /// firmware at `$D000`–`$D05D` and at the vector, and not at `$D100`,
    /// `$D1A0`, `$E000`, `$E1A0` and `$F1A0`.
    in_nmi: bool,
    /// The IRQ line to the 65C02 (`$20` bit 5).
    irq: bool,
    /// The NMI line to the 65C02: the Gemini asserts it when the 65C02
    /// fetches a `$02` opcode (a `$02 nn` host call, spec §9), until
    /// the 65C02 takes the NMI.
    nmi: bool,

    // --- Peripherals
    /// Last key pressed (7 bits).
    kbd: u8,
    /// The keyboard strobe: a key is waiting (`$C000` bit 7, cleared by `$C010`).
    kbd_strobe: bool,
    /// Paddle timers in nanoseconds left, started by `$C070` and
    /// counted down in real time, as the 558 timer runs whatever the
    /// 65C02's speed. None never times out: nothing is attached to the
    /// game port, as on a IIe without a joystick, so its read stays at
    /// 255. Games such as Lode Runner then choose the keyboard.
    paddle: [Option<u32>; 4],
    /// The game port's button inputs (`$C061`, `$C062`)
    btn: [bool; 2],
    /// The game port's state, set by the host. Unlike the timers, it
    /// survives a reset of the 65C02.
    game_port: GamePort,
    /// `GamePort::keep_stick` was set since the last reset
    stick_kept: bool,
    /// Slot 6 drive motor (set by the trapped `$C0E8`/`$C0E9` accesses).
    motor_on: bool,
    /// The Disk II controller + two 5.25" drives.
    disk: DiskII,
    /// The part of an IWM clock not given to `disk` yet, in 31sts
    iwm_fraction: Ticks,

    // --- Debug log state (iie-debug)
    /// Last logged 65C02 I/O access (0 = read, 1 = write, address,
    /// value), to deduplicate the I/O log.
    #[cfg(feature = "iie-debug")]
    last_io: Option<(u8, u16, u8)>,
    /// Last logged bank-served read (address, tag), to deduplicate the
    /// bank log.
    #[cfg(feature = "iie-debug")]
    last_bank: Option<(u16, u8)>,
    /// Last logged RAM-bank read (address, 0 = main, 1 = aux), to
    /// deduplicate the RAM bank log.
    #[cfg(feature = "iie-debug")]
    last_ram: Option<(u16, u8)>,
}

impl BusState {
    /// Whether the given access traps the CPU (TN AIIE #10 table, with
    /// the screen holes, motor and display-mode exceptions).
    fn trap_kind(&self, addr: u16, write: bool) -> Option<TrapKind> {
        let screen_hole = (addr & 0x0078) == 0x0078;
        match addr {
            // Display area stores (writes only), except the screen holes,
            // gated on the `$21` enable mask: bit 7 hi-res p1, 6 hi-res p2,
            // 5 text p1, 4 text p2.  A store that lands in aux also needs
            // bit 3 for text, or 2 for hi-res (measured on a real card).
            0x0400..=0x0BFF | 0x2000..=0x5FFF if write => {
                if screen_hole {
                    return None;
                }
                let aux = self.aux_side(addr, true);
                let hires = addr >= 0x2000;
                let page2 = matches!(addr, 0x0800..=0x0BFF | 0x4000..=0x5FFF);
                let page_bit = match (hires, page2) {
                    (true, false) => 0x80,
                    (true, true) => 0x40,
                    (false, false) => 0x20,
                    (false, true) => 0x10,
                };
                let aux_bit = match (aux, hires) {
                    (false, _) => 0,
                    (true, false) => 0x08,
                    (true, true) => 0x04,
                };
                let needed = page_bit | aux_bit;
                if self.host.ctrl3 & needed != needed {
                    return None;
                }
                Some(TrapKind::Display { aux, page2, hires })
            }
            // 80STORE / 80COL / ALTCHARSET writes
            0xC000..=0xC001 | 0xC00C..=0xC00F if write => Some(TrapKind::SoftSwitch),
            // Display switches, annunciators, the host-service cells
            // ($C070–$C07F: PDLTRIG, the $C072 $5A handshake, the
            // $C078–$C07C register mailbox, $C07D the service-call
            // number) and the motor.
            0xC040..=0xC05F | 0xC070..=0xC07F | 0xC0E8..=0xC0E9 => Some(TrapKind::of(addr)),
            // The buttons and paddles, while `$21` bit 1 is set: the host
            // answers the buttons from the Mac's modifier keys.  "Restart
            // IIe" answers `$C061` with `$FF` once, so RESET sees Open-Apple
            // down and cold-starts, then clears the bit.
            0xC060..=0xC067 if self.host.ctrl3 & 0x02 != 0 => Some(TrapKind::GamePort),
            // Slot 1–7 hardware (except the slot-6 IWM)
            0xC090..=0xC0DF | 0xC0F0..=0xC0FF => Some(TrapKind::SlotIo),
            0xCFFF => Some(TrapKind::C8Switch {
                slot: self.sw.cnxx_slot,
            }),
            _ => None,
        }
    }

    /// Whether an access below `$C000` addresses the auxiliary bank.
    fn aux_side(&self, addr: u16, write: bool) -> bool {
        match addr {
            0x0000..=0x01FF => self.sw.altzp,
            0x0200..=0xBFFF => {
                if self.sw.store80 {
                    // 80STORE on (spec §5.3): PAGE2 selects the bank
                    // for the display page-1 ranges — `$0400`–`$07FF`
                    // always, `$2000`–`$3FFF` only with HIRES — and no
                    // longer selects the displayed page.  RAMRD/RAMWRT
                    // keep controlling everything else; in particular
                    // `$0800`–`$0BFF` and `$4000`–`$5FFF` do NOT move
                    // to aux.  The 80-column firmware writes the even
                    // columns with `STA $C055 / STA $04xx` (aux) and
                    // the odd with `STA $C054 / STA $04xx` (main)
                    // (main ROM `$CCD5`–`$CCE2`); the trap code reports
                    // the bank the store lands in (`$8A` vs `$82`).
                    match addr {
                        0x0400..=0x07FF => self.sw.page2,
                        0x2000..=0x3FFF if self.sw.hires => self.sw.page2,
                        _ => {
                            if write {
                                self.sw.ramwrt
                            } else {
                                self.sw.ramrd
                            }
                        }
                    }
                } else if write {
                    self.sw.ramwrt
                } else {
                    self.sw.ramrd
                }
            }
            _ => false,
        }
    }

    fn ram_read(&self, addr: u16) -> u8 {
        let base = self.ram_base(addr, false);
        self.ram[base + addr as usize]
    }

    /// The aux memory of the 65C02: upper aux while `$0D` bit 2 is set
    /// (measured on a real card).
    fn aux_base(&self) -> usize {
        if self.host.ctrl & 0x04 != 0 {
            UPPER_AUX
        } else {
            AUX_RAM
        }
    }

    /// The language-card window's index in the ALTZP-selected bank.  Bank 2
    /// of `$D000`–`$DFFF` is at `$C000`, and the rest at its own address
    /// (measured on a real card).
    fn lc_index(&self, addr: u16) -> usize {
        let base = if self.sw.altzp {
            self.aux_base()
        } else {
            MAIN_RAM
        };
        let bank2 = addr < 0xE000 && self.sw.lc_bank2;
        base + addr as usize - if bank2 { 0x1000 } else { 0 }
    }

    /// A side-effect-free read of the byte at `addr`, for the
    /// instruction trace (the opcode the 65C02 is about to fetch).
    /// The `$C0xx` window is the only side-effectful range, and the
    /// CPU never fetches instructions from it.
    #[cfg(feature = "iie-debug")]
    fn peek(&self, addr: u16) -> u8 {
        match addr {
            0x0000..=0xBFFF => self.ram_read(addr),
            0xC000..=0xC0FF => 0xFF,
            0xC100..=0xFFFF => self.rom_read(addr),
        }
    }

    /// Which physical bank serves a read of the ROM/RAM window, for
    /// the bank log (mirrors the `rom_read` decisions):
    /// 0 = ROM (selected bank), 1 = slot ROM, 2 = slot `$C8xx` image,
    /// 3 = main LC bank 1, 4 = main LC bank 2, 5 = aux LC bank 1,
    /// 6 = aux LC bank 2.
    #[cfg(feature = "iie-debug")]
    fn bank_tag(&self, addr: u16) -> u8 {
        match addr {
            0xC100..=0xC2FF | 0xC400..=0xC7FF if !self.sw.intcxrom => 1,
            0xC300..=0xC3FF if !self.sw.intc3rom => 1,
            0xC800..=0xCFFF if !self.sw.intcxrom && !self.sw.intc8rom => 2,
            0xD000..=0xFFFF => {
                if self.sw.lc_read && !self.is_nmi_page(addr) {
                    let aux = self.sw.altzp as u8;
                    if addr < 0xE000 && self.sw.lc_bank2 {
                        4 + aux * 2 // main/aux LC bank 2
                    } else {
                        3 + aux * 2 // main/aux LC bank 1
                    }
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    fn ram_write(&mut self, addr: u16, val: u8) {
        let base = self.ram_base(addr, true);
        self.ram[base + addr as usize] = val;
    }

    /// The card-RAM base for a `$0000`–`$BFFF` access.
    fn ram_base(&self, addr: u16, write: bool) -> usize {
        if self.aux_side(addr, write) {
            self.aux_base()
        } else {
            MAIN_RAM
        }
    }

    /// Whether an NMI puts the alternate firmware at `addr`
    fn is_nmi_page(&self, addr: u16) -> bool {
        self.in_nmi && matches!(addr >> 8, 0xD0 | 0xFF)
    }

    /// The base of the firmware bank that shows at `addr`
    fn rom_base(&self, addr: u16) -> usize {
        if !self.is_nmi_page(addr) && !self.sw.alt_fw {
            FW_MAIN
        } else if self.sw.c02b & 0x08 != 0 {
            FW_D2
        } else {
            FW_D1
        }
    }

    /// The `$CFFF`/`$Cnxx` side effects of a CPU access (spec §6.4): any
    /// `$Cn00`–`$CnFF` access with INTCXROM off selects slot n (for slot 3
    /// only with SLOTC3ROM on, i.e. INTC3ROM off).  A `$C3xx` access with
    /// INTC3ROM on sets INTC8ROM instead — on the real IIe this happens
    /// regardless of INTCXROM (Sather; MAME `apple2e.cpp` `c300_int_r`).
    /// `$CFFF` clears INTC8ROM.  Unlike on an Apple IIe, whose cards let go
    /// of the space then, the slot stays selected (measured on a real card).
    fn c8_select(&mut self, addr: u16) {
        if addr == 0xCFFF {
            self.sw.intc8rom = false;
        } else if matches!(addr, 0xC100..=0xC7FF) {
            let n = ((addr >> 8) & 0x0F) as u8;
            if n == 3 && self.sw.intc3rom {
                self.sw.intc8rom = true;
            } else if !self.sw.intcxrom {
                self.sw.cnxx_slot = n;
            }
        }
    }

    /// The RAM index that serves a `$C800`–`$CFFF` access: the internal
    /// ROM image when INTCXROM or INTC8ROM is set, otherwise the
    /// selected slot's `$C8xx` image.  Before any slot is selected, that is
    /// the image of a slot 0, at the base of the slot ROM bank (measured on
    /// a real card).
    /// `base` is the active ROM bank.
    fn c8_index(&self, addr: u16, base: usize) -> usize {
        if self.sw.intcxrom || self.sw.intc8rom {
            base + addr as usize - 0xC000
        } else {
            let slot = self.sw.cnxx_slot as usize;
            FW_SLOT_ROMS + slot * 0x800 + (addr as usize - 0xC800)
        }
    }

    /// The RAM index of the firmware that shows at `$C100`–`$FFFF`: the
    /// slot-ROM areas, the C8 space or the active ROM bank.
    fn rom_index(&self, addr: u16) -> usize {
        let base = self.rom_base(addr);
        match addr {
            // The slots' pages, when the internal ROM is switched off
            0xC100..=0xC2FF | 0xC400..=0xC7FF if !self.sw.intcxrom => {
                FW_SLOT_ROMS + addr as usize - 0xC000
            }
            0xC300..=0xC3FF if !self.sw.intc3rom => FW_SLOT_ROMS + addr as usize - 0xC000,
            0xC800..=0xCFFF => self.c8_index(addr, base),
            _ => base + addr as usize - 0xC000,
        }
    }

    /// Reads `$C100`–`$FFFF`: the firmware, or the language card where its
    /// switches enable RAM reads.  The pages that an NMI changes are firmware
    /// even then (measured on a real card for `$FFFA`).
    fn rom_read(&self, addr: u16) -> u8 {
        if addr >= 0xD000 && self.sw.lc_read && !self.is_nmi_page(addr) {
            self.ram[self.lc_index(addr)]
        } else {
            self.ram[self.rom_index(addr)]
        }
    }

    /// Language card switch: `$C088`+ selects bank 1.  An access to an even
    /// address protects the RAM.  Two reads of odd addresses in a row, the
    /// prewrite, enable its writes (Sather, Understanding the Apple IIe;
    /// checked on a real card).
    fn lc_switch(&mut self, addr: u16, write: bool) {
        self.sw.lc_bank2 = addr & 0x08 == 0;
        self.sw.lc_read = matches!(addr & 0x03, 0 | 3);
        let odd_read = addr & 0x01 != 0 && !write;
        if addr & 0x01 == 0 {
            self.sw.lc_write = false;
        } else if odd_read && self.sw.lc_prewrite {
            self.sw.lc_write = true;
        }
        self.sw.lc_prewrite = odd_read;
    }

    /// Reads the soft-switch window `$C000`–`$C0FF` (side effects!).  The
    /// card has no floating bus: bits that nothing drives are those of the
    /// last key code (measured on a real card).
    fn io_read(&mut self, addr: u16) -> u8 {
        let b7 = |v: bool| if v { 0x80 } else { 0x00 };
        match addr {
            // Keyboard: `$C000` returns the key with the strobe in bit 7
            // (no side effect); `$C010` returns AKD (`$0D` bit 7) in
            // bit 7 and clears the strobe.
            0xC000 => self.kbd | if self.kbd_strobe { 0x80 } else { 0 },
            0xC010 => {
                self.kbd_strobe = false;
                b7(self.host.ctrl & 0x80 != 0) | self.kbd
            }
            // The display switches are read-sensitive on the IIe: any
            // access (read or write) triggers the switch.  The card's
            // own firmware relies on it — the clear/scroll routine
            // flips PAGE2 with `BIT $C055` / `BIT $C054` around its
            // `STA ($28),Y` stores (main ROM `$CCD5`–`$CCE2`), which
            // selects the aux or main bank for the store.
            0xC050 => {
                self.sw.text = false;
                self.kbd
            }
            0xC051 => {
                self.sw.text = true;
                self.kbd
            }
            0xC052 => {
                self.sw.mixed = false;
                self.kbd
            }
            0xC053 => {
                self.sw.mixed = true;
                self.kbd
            }
            0xC054 => {
                self.sw.page2 = false;
                self.kbd
            }
            0xC055 => {
                self.sw.page2 = true;
                self.kbd
            }
            0xC056 => {
                self.sw.hires = false;
                self.kbd
            }
            0xC057 => {
                self.sw.hires = true;
                self.kbd
            }
            // Soft-switch state reads: bit 7 is the state, bits 0-6
            // the keyboard latch (the IIe returns it there — TN AIIE
            // #10).
            0xC011 => b7(self.sw.lc_bank2) | self.kbd,
            0xC012 => b7(self.sw.lc_read) | self.kbd,
            0xC013 => b7(self.sw.ramrd) | self.kbd,
            0xC014 => b7(self.sw.ramwrt) | self.kbd,
            // Bit 7 = 1 when the internal ROM is selected (the
            // $FBB4 thunk saves it with BIT/PHP and the $C20A exit
            // restores it with PLP/BMI/STA $C006).
            0xC015 => b7(self.sw.intcxrom) | self.kbd,
            0xC016 => b7(self.sw.altzp) | self.kbd,
            0xC017 => b7(!self.sw.intc3rom) | self.kbd,
            0xC018 => b7(self.sw.store80) | self.kbd,
            0xC019 => b7(self.host.ctrl & 0x40 != 0) | self.kbd,
            0xC01A => b7(self.sw.text) | self.kbd,
            0xC01B => b7(self.sw.mixed) | self.kbd,
            0xC01C => b7(self.sw.page2) | self.kbd,
            0xC01D => b7(self.sw.hires) | self.kbd,
            0xC01E => b7(self.sw.altchar) | self.kbd,
            0xC01F => b7(self.sw.col80) | self.kbd,
            // Firmware bank selects
            0xC028 => {
                self.sw.alt_fw = false;
                self.kbd
            }
            0xC029 => {
                self.sw.alt_fw = true;
                self.kbd
            }
            // Card control register.
            0xC02B => self.sw.c02b,
            // Speaker toggle.
            0xC030 => {
                self.sw.speaker = !self.sw.speaker;
                self.kbd
            }
            // Game I/O: the buttons when not trapped (`$21` bit 1
            // clear), and the paddles.
            0xC061..=0xC062 => b7(self.btn[(addr - 0xC061) as usize]) | self.kbd,
            0xC064..=0xC067 => b7(self.paddle[(addr - 0xC064) as usize] != Some(0)) | self.kbd,
            // The card's connector has no cassette input and no third
            // button: both read 1 (measured on a real card).
            0xC060 | 0xC063 => 0x80 | self.kbd,
            // Language card switches ($C08C/$C08D included: the Disk
            // II firmware reaches the IWM via `LDA $C08C,X` with
            // X=$60, i.e. $C0EC).
            0xC080..=0xC08F => {
                self.lc_switch(addr, false);
                self.kbd
            }
            // The Disk II soft switches are read-sensitive: the access
            // applies the same effect as a write to the address (the
            // firmware's seek routine steps by *reading* the phase
            // switches, and turns the motor/drive select on by reading
            // $C0E9/$C0EA), and bit 7 returns the state.
            0xC0E0..=0xC0E7 => {
                let p = ((addr - 0xC0E0) / 2) as usize;
                self.disk.phase_write(p, addr & 1 != 0);
                b7(self.disk.phase_bits(p))
            }
            0xC0E8 | 0xC0E9 => {
                self.motor_on = addr == 0xC0E9;
                b7(self.motor_on)
            }
            0xC0EA | 0xC0EB => {
                self.disk.selected = addr == 0xC0EB;
                b7(self.disk.selected)
            }
            // PDLTRIG: a read starts the paddle timers too, as PREAD
            // does it with `LDA $C070`. The read traps and the host
            // answers it.
            0xC070 => {
                self.trigger_paddles();
                self.kbd
            }
            // The IWM registers: the reads return the data, status
            // or handshake register per Q6/Q7 (MAME iwm.cpp — the
            // odd addresses return the same register).
            0xC0EC..=0xC0EF => {
                let active = self.disk.active(self.motor_on);
                self.disk.iwm_access(addr, false, 0, active);
                self.disk.iwm_read(active)
            }
            _ => self.kbd,
        }
    }

    /// Writes the soft-switch window `$C000`–`$C0FF` (side effects!).
    fn io_write(&mut self, addr: u16, val: u8) {
        match addr {
            0xC000 => self.sw.store80 = false,
            0xC001 => self.sw.store80 = true,
            0xC002 => self.sw.ramrd = false,
            0xC003 => self.sw.ramrd = true,
            0xC004 => self.sw.ramwrt = false,
            0xC005 => self.sw.ramwrt = true,
            // $C006 = SETSLOTCXROM (the $C100-$CFFF range shows the
            // slot ROMs); $C007 = SETINTCXROM (the internal ROM).
            0xC006 => self.sw.intcxrom = false,
            0xC007 => self.sw.intcxrom = true,
            0xC008 => self.sw.altzp = false,
            0xC009 => self.sw.altzp = true,
            0xC00A => self.sw.intc3rom = true,
            0xC00B => self.sw.intc3rom = false,
            0xC00C => self.sw.col80 = false,
            0xC00D => self.sw.col80 = true,
            0xC00E => self.sw.altchar = false,
            0xC00F => self.sw.altchar = true,
            0xC010 => self.kbd_strobe = false,
            // TAPEOUT: no cassette I/O on the card.
            0xC020 => {}
            0xC028 => self.sw.alt_fw = false,
            0xC029 => self.sw.alt_fw = true,
            0xC02B => self.sw.c02b = val,
            0xC050 => self.sw.text = false,
            0xC051 => self.sw.text = true,
            0xC052 => self.sw.mixed = false,
            0xC053 => self.sw.mixed = true,
            0xC054 => self.sw.page2 = false,
            0xC055 => self.sw.page2 = true,
            0xC056 => self.sw.hires = false,
            0xC057 => self.sw.hires = true,
            0xC058 => self.sw.an[0] = false,
            0xC059 => self.sw.an[0] = true,
            0xC05A => self.sw.an[1] = false,
            0xC05B => self.sw.an[1] = true,
            0xC05C => self.sw.an[2] = false,
            0xC05D => self.sw.an[2] = true,
            // $C05E/$C05F: annunciator 3, doubled as DHIRES on/off in
            // 80-column mode.
            0xC05E => {
                self.sw.an[3] = false;
                self.sw.dhires = true;
            }
            0xC05F => {
                self.sw.an[3] = true;
                self.sw.dhires = false;
            }
            0xC070 => self.trigger_paddles(),
            0xC072 => self.sw.c072 = val,
            // Aux memory-card bank select: host-emulated pseudo-device.
            0xC073 => {}
            // IOUDIS: not implemented on the card (TN AIIE #10).
            0xC07E | 0xC07F => {}
            0xC080..=0xC08F => self.lc_switch(addr, true),
            // The Disk II switches act on writes too.
            0xC0E0..=0xC0E7 => {
                let p = ((addr - 0xC0E0) / 2) as usize;
                self.disk.phase_write(p, addr & 1 != 0);
            }
            0xC0E8 => self.motor_on = false,
            0xC0E9 => self.motor_on = true,
            0xC0EA => self.disk.selected = false,
            0xC0EB => self.disk.selected = true,
            // The IWM registers: any access toggles Q6/Q7 (the
            // parity rule); a Q6+Q7 write loads the mode (motor off)
            // or the write data (motor on).
            0xC0EC..=0xC0EF => {
                let active = self.disk.active(self.motor_on);
                self.disk.iwm_access(addr, true, val, active);
            }
            _ => {}
        }
    }

    /// Latches a trap (keeps the first one until the host resumes).
    /// The code carries `$0D` bits 1:0 in bits 7:6 and, for display stores,
    /// the `$20` bit 4 motor state.
    fn latch(&mut self, kind: TrapKind, addr: u16, data: u8, write: bool) {
        if self.trap.is_none() {
            self.trap = Some(Trap {
                code: kind.code(write, self.host.ctrl, self.host.ctrl2),
                addr,
                data,
            });
        }
    }

    /// Whether display stores go on without a stop, because code that reads a
    /// disk counts cycles: the host has set `$20` bit 4, or the motor switch
    /// is on.
    fn disk_runs(&self) -> bool {
        self.host.ctrl2 & 0x10 != 0 || self.motor_on
    }

    /// Records a display store for the host, if `$20` bit 4 is set and the
    /// host has read the one before.
    fn record(&mut self, kind: TrapKind, addr: u16, data: u8) {
        if self.host.ctrl2 & 0x10 != 0 && self.recorded.is_none() {
            self.recorded = Some(Trap {
                code: kind.code(true, self.host.ctrl, self.host.ctrl2),
                addr,
                data,
            });
        }
    }

    /// The trap of a bus cycle that has no trap of its own: none while the
    /// 65C02 runs freely.
    fn step_trap(&self) -> Option<TrapKind> {
        (self.host.ctrl2 & 0x08 == 0).then_some(TrapKind::Step)
    }

    /// A 65C02 bus read, with the trap check.
    fn read(&mut self, addr: u16) -> u8 {
        // The C8-space selection applies in hardware even to trapped
        // accesses (see `c8_select`).
        self.c8_select(addr);

        // A trapped access still takes effect, and the 65C02 gets what is
        // on the bus unless the host gives another answer.
        let trap = self.trap_kind(addr, false).or_else(|| self.step_trap());
        let v = match addr {
            0x0000..=0xBFFF => self.ram_read(addr),
            // The soft-switch window; the rest of the ROM image
            // ($C100+) reads through rom_read.
            0xC000..=0xC0FF => self.io_read(addr),
            0xC100..=0xFFFF => self.rom_read(addr),
        };
        if let Some(kind) = trap {
            self.latch(kind, addr, v, false);
        }

        // The 65C02's own accesses to its devices, and which physical
        // bank the ROM/RAM window served (deduplicated per (address,
        // value) to keep the loops small).
        #[cfg(feature = "iie-debug")]
        if log_enabled!(Level::Debug) {
            if matches!(addr, 0xC000..=0xC0FF) && self.last_io != Some((0, addr, v)) {
                self.last_io = Some((0, addr, v));
                log::debug!("IIe Card io read {:04X} -> {:02X}", addr, v);
            }
            if matches!(addr, 0x0200..=0xBFFF) {
                // Which RAM bank served the access (the aux_side rule),
                // to catch bank-mapping errors in relocated code.
                let tag = if self.aux_side(addr, false) { 1 } else { 0 };
                if self.last_ram != Some((addr, tag)) {
                    self.last_ram = Some((addr, tag));
                    log::debug!(
                        "IIe Card ram read {:04X} <- {:02X} ({})",
                        addr,
                        v,
                        if tag == 0 { "main" } else { "aux" }
                    );
                }
            }
            if matches!(addr, 0xD000..=0xFFFF) {
                let tag = self.bank_tag(addr);
                if self.last_bank != Some((addr, tag)) {
                    self.last_bank = Some((addr, tag));
                    log::debug!(
                        "IIe Card bank read {:04X} <- {:02X} ({})",
                        addr,
                        v,
                        BANK_NAMES[tag as usize]
                    );
                }
            }
        }
        v
    }

    /// A 65C02 bus write, with the trap check.
    fn write(&mut self, addr: u16, val: u8) {
        // The C8-space selection applies in hardware even to trapped
        // accesses (see `c8_select`).
        self.c8_select(addr);

        // A trapped access still takes effect.
        let mut trap = self.trap_kind(addr, true);
        if let Some(kind @ TrapKind::Display { .. }) = trap
            && self.disk_runs()
        {
            self.record(kind, addr, val);
            trap = None;
        }
        let trap = trap.or_else(|| self.step_trap());
        match addr {
            0x0000..=0xBFFF => self.ram_write(addr, val),
            0xC000..=0xC0FF => self.io_write(addr, val),
            0xD000..=0xFFFF if self.sw.lc_write => {
                let i = self.lc_index(addr);
                self.ram[i] = val;
            }
            // `$0D` bit 4 write-enables the firmware.  Apple's alternate
            // firmware gets it with `$C072`, for work space at `$C800`.
            0xC100..=0xFFFF => {
                if self.host.ctrl & 0x10 != 0 {
                    let i = self.rom_index(addr);
                    self.ram[i] = val;
                }
            }
        }
        #[cfg(feature = "iie-debug")]
        if log_enabled!(Level::Debug)
            && matches!(addr, 0xC000..=0xC0FF)
            && self.last_io != Some((1, addr, val))
        {
            self.last_io = Some((1, addr, val));
            log::debug!("IIe Card io write {:04X} <- {:02X}", addr, val);
        }
        if let Some(kind) = trap {
            self.latch(kind, addr, val, true);
        }
    }

    /// Whether the 65C02 runs in fast mode.  While the motor switch is on, it
    /// runs at normal speed (measured on a real card).
    fn is_fast(&self) -> bool {
        self.sw.c02b & 0x04 != 0 && !self.motor_on
    }

    /// The 65C02's clock, in Hz
    fn clock_hz(&self) -> i64 {
        if self.is_fast() { FAST_HZ } else { NORMAL_HZ }
    }

    /// Gives the IWM and the drives the time of `cycles` cycles of the 65C02.
    fn tick_disk(&mut self, cycles: Ticks) {
        let clocks = if self.is_fast() {
            IWM_CLOCKS_FAST
        } else {
            IWM_CLOCKS_NORMAL
        };
        self.iwm_fraction += cycles * clocks;
        let motor = self.motor_on;
        self.disk
            .tick(self.iwm_fraction / IWM_CLOCK_FRACTION, motor);
        self.iwm_fraction %= IWM_CLOCK_FRACTION;
    }

    /// The packed video-switch byte for the host register `$08` (the
    /// self-test checks `$FF` after the eight "set" writes and `$00`
    /// after the eight "clear" writes).  The bit order is the driver's
    /// (its switch handlers set/clear the mirror bits at init,
    /// code_5 0x2D4): bit 7 ALTCHAR, 6 TEXT, 5 HIRES, 4 AN3, 3 80COL,
    /// 2 MIXED, 1 PAGE2, 0 80STORE.
    fn video_switches(&self) -> u8 {
        (self.sw.altchar as u8) << 7
            | (self.sw.text as u8) << 6
            | (self.sw.hires as u8) << 5
            | (self.sw.an[3] as u8) << 4
            | (self.sw.col80 as u8) << 3
            | (self.sw.mixed as u8) << 2
            | (self.sw.page2 as u8) << 1
            | (self.sw.store80 as u8)
    }

    /// `$C070` starts the four paddle timers. A timer still running
    /// is not restarted: its capacitor only discharges when it times
    /// out (Apple TN AIIE #6).
    fn trigger_paddles(&mut self) {
        let kept = self.stick_kept.then_some(PADDLE_CENTRE);
        for (i, timer) in self.paddle.iter_mut().enumerate() {
            if timer.is_some_and(|t| t > 0) {
                continue;
            }
            let pos = match self.game_port.paddles.get(i) {
                Some(pos) => pos.or(kept),
                // Paddles 2 and 3 are not on the connector
                None => None,
            };
            *timer = pos.map(|pos| {
                let cycles = PADDLE_BASE_CYCLES + PADDLE_CYCLES_PER_COUNT * pos as i64;
                (cycles * 1_000_000_000 / NORMAL_HZ) as u32
            });
        }
    }

    /// Soft reset (a released 65C02 reset or a Mac-side reset).
    fn soft_reset(&mut self) {
        self.sw = SoftSwitches::default();
        self.motor_on = false;
        self.trap = None;
        self.answer = None;
        // The key code stays (measured on a real card)
        self.kbd_strobe = false;
        self.paddle = [None; 4];
        self.stick_kept = self.game_port.keep_stick;
        self.btn = self.game_port.buttons;
        self.disk.reset();
        self.irq = false;
        self.nmi = false;
        self.in_nmi = false;
    }
}

/// The 65C02's view of the card: the IIe memory model, the soft switches
/// and the Gemini trap logic.
///
/// Owned by the [`Cpu`]; the mutable state lives behind a `RefCell`
/// because [`Bus6502::read`] takes `&self` but has side effects (traps,
/// keyboard strobe, switches).
#[derive(Serialize, Deserialize)]
pub struct PdsIIeBus {
    /// The card's state, shared with the host side.
    state: RefCell<BusState>,
}

impl PdsIIeBus {
    fn new() -> Self {
        Self {
            state: RefCell::new(BusState {
                ram: vec![0; RAM_SIZE],
                ..BusState::default()
            }),
        }
    }
}

impl Bus6502 for PdsIIeBus {
    fn read(&self, addr: Address, kind: ReadKind) -> u8 {
        let mut s = self.state.borrow_mut();
        let val = s.read(addr as u16);
        // The Gemini sees the opcode fetch (SYNC).  To the 65C02, `$02`
        // is a 2-byte NOP: it runs it and takes the NMI after it, so the
        // stacked return address is just past the `nn` operand, which
        // the receiver reads back.  [INF] when exactly the Gemini
        // asserts NMI; it only has to be before the NOP ends.
        if kind == ReadKind::Opcode && val == 0x02 {
            s.nmi = true;
        }
        val
    }

    fn write(&mut self, addr: Address, val: u8) {
        self.state.borrow_mut().write(addr as u16, val);
    }

    fn get_nmi(&mut self) -> bool {
        self.state.borrow().nmi
    }

    fn get_int(&mut self) -> bool {
        self.state.borrow().irq
    }

    fn nmi_taken(&mut self) {
        let mut s = self.state.borrow_mut();
        s.nmi = false;
        s.in_nmi = true;
    }

    fn rti(&mut self) {
        self.state.borrow_mut().in_nmi = false;
    }

    fn resumed_read(&mut self, val: u8) -> u8 {
        self.state.borrow_mut().answer.take().unwrap_or(val)
    }

    /// The 65C02 addresses 16 bits.
    fn get_mask(&self) -> Address {
        0xFFFF
    }

    /// Peripheral (non-CPU) time in 65C02 cycles: the paddle timers
    /// and the Disk II spindle.
    fn tick(&mut self, cycles: Ticks) -> Result<Ticks> {
        let mut s = self.state.borrow_mut();
        let ns = (cycles as i64 * 1_000_000_000 / s.clock_hz()) as u32;
        for p in s.paddle.iter_mut().flatten() {
            *p = p.saturating_sub(ns);
        }
        s.tick_disk(cycles);
        Ok(cycles)
    }

    fn is_suspended(&self) -> bool {
        self.state.borrow().trap.is_some()
    }
}

/// The Apple IIe Card for the Macintosh LC family: the 65C02 and its bus,
/// the host register block, and the C16M clock divider.
#[derive(Serialize, Deserialize)]
pub struct PdsIIeCard {
    /// What the card was made with
    settings: IieCardSettings,

    /// The 65C02, which owns the card's bus.
    pub(crate) cpu: Cpu<PdsIIeBus>,

    /// The last key code written to `$18`, all 8 bits: the host reads it back
    key_code: u8,
    /// Data-out (`$19`): the value returned for a trapped read.
    data_out: u8,
    /// Slinky address (`$1C`).
    mem_addr: u16,
    /// C16M ticks received, scaled by the CPU clock in Hz, less the 65C02
    /// cycles run, scaled by C16M in Hz. It goes below zero when an
    /// instruction takes more cycles than the ticks received.
    clock_acc: i64,
    /// C16M ticks with the speaker high, and in all, since the last
    /// `sound_pin_value()`.
    speaker_high: Ticks,
    speaker_total: Ticks,
    /// C16M ticks since the host last wrote `$20`, up to `IN_FRONT_TIMEOUT`
    ctrl2_idle: Ticks,
    /// C16M ticks the 65C02 has been running with the host writing `$20`, up
    /// to `IN_FRONT_SETTLE`
    front_time: Ticks,
    /// Last (code, address) pair logged for a trap, to keep the
    /// repeated-trap debug output to the distinct cases.
    #[cfg(feature = "iie-debug")]
    #[serde(skip, default)]
    last_trap_log: (u8, u16),
    /// Instruction trace ring: the last
    /// `TRACE_DEPTH` executed instructions, dumped to the log when the
    /// 65C02 executes a BRK (a firmware crash or a deliberate
    /// software call into the monitor) or first enters the `$C8xx`
    /// disk-ROM space or the `$A000`–`$BFFF` RAM (a jump into
    /// unloaded memory).
    #[cfg(feature = "iie-debug")]
    #[serde(skip, default)]
    trace: std::collections::VecDeque<(u16, u8, u8, u8, u8, u8)>,
    /// The previous recorded PC, for edge-triggering the trace dumps.
    #[cfg(feature = "iie-debug")]
    #[serde(skip, default)]
    trace_prev_pc: Option<u16>,
    /// The full instruction stream, for offline analysis: written to the
    /// file named by `SNOW_IIE_TRACE`, restarted at every 65C02 boot (a
    /// line per instruction makes the boot very slow).
    #[cfg(feature = "iie-debug")]
    #[serde(skip, default)]
    trace_file: Option<std::fs::File>,
}

/// How many instructions the BRK trace ring keeps.
#[cfg(feature = "iie-debug")]
const TRACE_DEPTH: usize = 8192;

/// The bank names for the bank log (`bank_tag`).
#[cfg(feature = "iie-debug")]
const BANK_NAMES: [&str; 7] = ["rom", "slot", "slot-c8", "lc1", "lc2", "aux-lc1", "aux-lc2"];

/// Makes the card, with the drives its settings name on its disk port
fn create(config: &DeviceConfig) -> Result<MadeDevice> {
    let FunctionConfig::AppleIIeCard(settings) = &config.function else {
        bail!("Not the Config of an Apple IIe Card");
    };
    Ok(MadeDevice::Pds(Box::new(PdsIIeCard::with_settings(
        settings,
    )?)))
}

pub const INFO: ModelInfo = ModelInfo {
    fixed: true,
    create: Some(create),
    buses: &[AddedBusInfo {
        kind: BusKind::IieDisk,
        id_prefix: "Floppy",
        title: "Apple IIe disk",
        slot_ids: &DiskII::SLOT_IDS,
        made_by_device: true,
    }],
    ..ModelInfo::base(
        DeviceModel::AppleIIePdsCard,
        "Apple IIe Card",
        BusKind::LcPds,
        FunctionInfo::AppleIIeCard,
    )
};

impl DeviceOps for PdsIIeCard {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::AppleIIeCard(self.settings)
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::AppleIIeCard(self)
    }

    fn debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        self.get_debug_properties()
    }

    /// The card adds its disk port to the buses of the machine.
    fn extra_buses(&mut self) -> Vec<&mut dyn BusOps> {
        vec![&mut self.cpu.bus.state.get_mut().disk]
    }
}

impl AppleIIeCardFunction for PdsIIeCard {
    /// The IIe is in front when its 65C02 runs, and the host keeps writing
    /// `$20`
    fn in_front(&self) -> bool {
        self.front_time >= IN_FRONT_SETTLE
    }

    /// Sets what the host has on the game port: the paddle positions
    /// for the next `$C070` and the buttons.
    fn set_game_port(&mut self, port: GamePort) {
        let mut s = self.cpu.bus.state.borrow_mut();
        s.game_port = port;
        s.stick_kept |= port.keep_stick;
        s.btn = port.buttons;
    }
}

impl PdsIIeCard {
    /// Creates a card with its 65C02 stopped and the default settings.
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_settings(&IieCardSettings::default()).unwrap()
    }

    /// Creates a card with its 65C02 stopped.  The host loads the
    /// firmware and sets control register 2 bit 7 to run it.
    ///
    /// The card makes the drives of its disk port, each with the create
    /// function of its device model: a UniDisk 3.5 first if the settings
    /// have one, then the 5.25" drives.
    pub fn with_settings(settings: &IieCardSettings) -> Result<Self> {
        let cpu = Cpu::new(PdsIIeBus::new(), Variant::M65C02);
        let mut card = Self {
            settings: *settings,
            cpu,
            key_code: 0,
            data_out: 0,
            mem_addr: 0,
            clock_acc: 0,
            speaker_high: 0,
            speaker_total: 0,
            ctrl2_idle: IN_FRONT_TIMEOUT,
            front_time: 0,
            #[cfg(feature = "iie-debug")]
            last_trap_log: (0, 0),
            #[cfg(feature = "iie-debug")]
            trace: std::collections::VecDeque::new(),
            #[cfg(feature = "iie-debug")]
            trace_prev_pc: None,
            #[cfg(feature = "iie-debug")]
            trace_file: None,
        };

        let unidisk = settings.has_unidisk().then_some(DeviceModel::UniDisk35);
        let drives = std::iter::repeat_n(DeviceModel::Apple525Drive, settings.drives_525());
        let disk = &mut card.cpu.bus.state.get_mut().disk;
        for (slot, model) in DiskII::SLOT_IDS
            .iter()
            .zip(unidisk.into_iter().chain(drives))
        {
            let info = model.info();
            let create = info
                .create
                .with_context(|| format!("{} can't be made", info.name))?;
            let config = DeviceConfig {
                bus: bus_id::IIE_DISK.to_string(),
                slot: slot.to_string(),
                model: Some(model),
                rom: None,
                function: FunctionConfig::Floppy,
            };
            disk.attach(slot, create(&config)?)?;
        }
        Ok(card)
    }

    /// Reads one bus cycle of `len` bytes (1 or 2) from the host
    /// register block.  The Slinky (`$10`/`$11`) transfers once per
    /// cycle: a word cycle moves main and aux at the same address, a
    /// byte cycle moves one lane — either way the pointer advances
    /// once.  Returns `None` outside the block.
    pub fn host_read(&mut self, offset: u16, len: u32) -> Option<u32> {
        // The Slinky handles the cycle as a whole.
        if offset & !1 == 0x10 {
            let s = self.cpu.bus.state.borrow();
            let (bm, ba) = self.slinky_bases();
            let a = self.mem_addr as usize;
            let v: u32 = match (len, offset & 1) {
                (2.., _) => ((s.ram[bm + a] as u32) << 8) | s.ram[ba + a] as u32,
                (_, 0) => s.ram[bm + a] as u32,
                _ => s.ram[ba + a] as u32,
            };
            // What the host reads back through the Slinky (the driver
            // renders the IIe screen this way): the lane addresses, the
            // `$0D` half and the values.
            iie_debug!(
                "IIe Card slinky read {:04X} (main {:02X} aux {:02X}, half {})",
                a,
                s.ram[bm + a],
                s.ram[ba + a],
                s.host.ctrl & 0x08
            );
            self.mem_addr = self.mem_addr.wrapping_add(1);
            return Some(v);
        }

        let mut v = 0u32;
        for i in 0..len {
            v = v << 8 | u32::from(self.host_read_byte(offset.wrapping_add(i as u16))?);
        }

        if offset & !1 == 0x04 {
            self.cpu.bus.state.borrow_mut().recorded = None;
        }
        Some(v)
    }

    /// One byte of the host register block (big-endian 16-bit registers
    /// at the even offsets).
    fn host_read_byte(&self, offset: u16) -> Option<u8> {
        let reg = offset & !1;
        let hi = offset & 1 == 0;
        let s = self.cpu.bus.state.borrow();
        let v: u16 = match reg {
            // Bits 7:6 come from the current $0D bits 1:0, so a $0D
            // write that lands while the trap is latched shows up in
            // the next code read (the self-test relies on this: the
            // 68k sets $0D=3 right after the ack).
            0x00 => self
                .shown_trap()
                .map_or(0, |t| (t.code & 0x3F) | ((s.host.ctrl & 0x03) << 6))
                as u16,
            0x04 => self.shown_trap().map_or(0, |t| t.addr),
            // $08: the packed video-switch byte (high byte); $09 bit 7
            // = the keyboard strobe (low byte).
            0x08 => {
                if hi {
                    (s.video_switches() as u16) << 8
                } else {
                    (s.kbd_strobe as u16) << 7
                }
            }
            // $0C high byte: trap data; $0D low byte: the control
            // register.
            0x0C => {
                if hi {
                    (self.shown_trap().map_or(0, |t| t.data) as u16) << 8
                } else {
                    s.host.ctrl as u16
                }
            }
            0x18 => (self.key_code as u16) << 8 | self.data_out as u16,
            0x1C => self.mem_addr,
            0x20 => (s.host.ctrl2 as u16) << 8 | s.host.ctrl3 as u16,
            _ => return None,
        };
        Some(if hi { (v >> 8) as u8 } else { v as u8 })
    }

    /// Writes one bus cycle of `len` bytes to the host register block.
    /// The Slinky transfers once per cycle (see [`Self::host_read`]).
    /// Returns `None` where the card doesn't answer: the read-only registers,
    /// and the low byte of the Slinky address alone (measured on a real card).
    pub fn host_write(&mut self, offset: u16, len: u32, val: u32) -> Option<()> {
        if offset & !1 == 0x10 {
            let (bm, ba) = self.slinky_bases();
            let a = self.mem_addr as usize;
            {
                let mut s = self.cpu.bus.state.borrow_mut();
                match (len, offset & 1) {
                    (2.., _) => {
                        s.ram[bm + a] = (val >> 8) as u8;
                        s.ram[ba + a] = val as u8;
                    }
                    (_, 0) => s.ram[bm + a] = val as u8,
                    _ => s.ram[ba + a] = val as u8,
                }
            }
            self.mem_addr = self.mem_addr.wrapping_add(1);
            return Some(());
        }

        if offset == 0x1D {
            return None;
        }

        for i in 0..len {
            let off = offset.wrapping_add(i as u16);
            let b = (val >> (8 * (len - 1 - i))) as u8;
            self.host_write_byte(off, b)?;
        }
        Some(())
    }

    /// One byte of the host register block.
    fn host_write_byte(&mut self, offset: u16, val: u8) -> Option<()> {
        let reg = offset & !1;
        let hi = offset & 1 == 0;
        match reg {
            0x0C => {
                if hi {
                    // $0C high byte: the trap ack/resume.
                    self.release(None);
                } else {
                    // $0D low byte: the control register.
                    let mut s = self.cpu.bus.state.borrow_mut();
                    s.host.ctrl = val;
                }
            }
            0x18 => {
                if hi {
                    self.key_code = val;
                    let mut s = self.cpu.bus.state.borrow_mut();
                    s.kbd = val & 0x7F;
                    s.kbd_strobe = true;
                    // Dump the stack on the keypress, to see the call
                    // chain the 65C02 has when it processes the key.
                    #[cfg(feature = "iie-debug")]
                    if log_enabled!(Level::Debug) {
                        log::debug!(
                            "IIe Card keypress {:02X}: stack top (S {:02X}):",
                            val,
                            self.cpu.regs.s
                        );
                        for i in 0..24 {
                            let a = 0x0100 + ((self.cpu.regs.s as usize + 1 + i) & 0xFF);
                            log::debug!("  {:04X} {:02X}", a, s.ram[MAIN_RAM + a]);
                        }
                    }
                } else {
                    self.data_out = val;
                    // The answer completes the trap: the driver's read
                    // handlers write $19 without a separate ack.
                    self.release(Some(val));
                }
            }
            0x1C => {
                if hi {
                    self.mem_addr = (self.mem_addr & 0x00FF) | (val as u16) << 8;
                } else {
                    self.mem_addr = (self.mem_addr & 0xFF00) | val as u16;
                }
            }
            0x20 => {
                if hi {
                    self.ctrl2_idle = 0;
                    let mut s = self.cpu.bus.state.borrow_mut();
                    // Start a fresh full instruction trace per boot.
                    #[cfg(feature = "iie-debug")]
                    if s.host.ctrl2 & 0x80 == 0 && val & 0x80 != 0 {
                        self.trace_file = std::env::var_os("SNOW_IIE_TRACE")
                            .and_then(|p| std::fs::File::create(p).ok());
                    }
                    s.host.ctrl2 = val;
                    if let Some(kind) = s.step_trap()
                        && val & 0x80 == 0
                    {
                        // The 65C02 stops at its next bus cycle, before it
                        // can notice the reset (measured on a real card).
                        s.latch(kind, self.cpu.regs.pc, 0, false);
                        self.clock_acc = self.clock_acc.max(0);
                    }
                    drop(s);
                    self.reset_65c02();
                } else {
                    let mut s = self.cpu.bus.state.borrow_mut();
                    s.host.ctrl3 = val;
                }
            }
            _ => return None,
        }
        Some(())
    }

    /// Lets the 65C02 go on after the bus cycle that trapped.  If that was a
    /// read, the 65C02 gets `answer`, or without one what is on its bus.  A
    /// recorded store that hides the trap stays (measured on a real card).
    fn release(&mut self, answer: Option<u8>) {
        if !self.suspended() {
            return;
        }
        let mut s = self.cpu.bus.state.borrow_mut();
        s.trap = None;
        s.answer = answer;
        drop(s);
        self.reset_65c02();
    }

    /// Resets the 65C02 and the IIe's switches if `$20` bit 7 is clear.  Like
    /// any 65C02 it needs a clock cycle for that: while it is stopped in a
    /// trap, nothing happens until the host releases it (measured on a real
    /// card).
    fn reset_65c02(&mut self) {
        let mut s = self.cpu.bus.state.borrow_mut();
        if s.host.ctrl2 & 0x80 != 0 {
            return;
        }
        if self.clock_acc < 0 && s.step_trap().is_none() {
            // It notices the reset before it gets to the trap
            s.trap = None;
        }
        if s.trap.is_none() {
            s.soft_reset();
            drop(s);
            self.cpu.reset();
            self.clock_acc = 0;
        }
    }

    /// The card-RAM bases of the two Slinky lanes, per `$0D` bit 3: the
    /// lower 128 KB (main + aux) or the upper 128 KB (the ROM images
    /// and the upper-aux half).
    fn slinky_bases(&self) -> (usize, usize) {
        if self.cpu.bus.state.borrow().host.ctrl & 0x08 != 0 {
            (FW_MAIN, UPPER_AUX)
        } else {
            (MAIN_RAM, AUX_RAM)
        }
    }

    /// Whether the 65C02 is currently suspended in a trap.
    pub fn suspended(&self) -> bool {
        self.current_trap().is_some()
    }

    /// The trap where the 65C02 is stopped.  The core runs an instruction up to
    /// the cycle that traps at once, but the host sees nothing before the end
    /// of that cycle.
    fn current_trap(&self) -> Option<Trap> {
        let trap = self.cpu.bus.state.borrow().trap;
        trap.filter(|_| self.clock_acc >= 0)
    }

    /// What the host sees in `$01`, `$04` and `$0C`
    fn shown_trap(&self) -> Option<Trap> {
        let recorded = self.cpu.bus.state.borrow().recorded;
        recorded.or_else(|| self.current_trap())
    }

    /// The trap code that the host sees (0 when there is none).
    pub fn trap_code(&self) -> u8 {
        self.shown_trap().map_or(0, |t| t.code)
    }

    /// The trap address that the host sees.
    pub fn trap_addr(&self) -> u16 {
        self.shown_trap().map_or(0, |t| t.addr)
    }

    /// The register at an address on the CPU's bus, if the card answers there
    /// with /FC3 low.  A23-A20 = `$E` select the card, and it decodes only
    /// A5-A2 and A0 of the rest: `$12` is `$10`, and both words of a long
    /// access go to the same register (measured on a real card).
    fn register(addr: u32) -> Option<u16> {
        let reg = (addr & 0x3D) as u16;
        let answers = addr & 0xF0_0000 == 0xE0_0000 && !matches!(reg, 0x14..=0x17 | 0x24..=0x3F);
        answers.then_some(reg)
    }

    /// Reads the declaration ROM, which the card shows at every address of
    /// the slot with /FC3 high.
    fn decl_rom_read(addr: u32, len: u32) -> u32 {
        (addr..addr + len).fold(0, |v, a| {
            v << 8 | u32::from(DECL_ROM[a as usize % DECL_ROM.len()])
        })
    }

    /// Loads firmware into a bank through the host path, at the load
    /// address from a Monx resource header (the firmware offset,
    /// relative to card `0x20000`): `$0000`–`$3FFF` = the main ROM
    /// (FW_MAIN), `$4000`–`$7FFF` = D1, `$8000`–`$BFFF` = D2,
    /// `$C000`–`$FFFF` = the slot ROM bank.
    pub fn load_firmware(&mut self, load_addr: u16, data: &[u8]) -> Result<()> {
        let win = (load_addr & 0xC000) as usize;
        let base = match win {
            0x0000 => FW_MAIN,
            0x4000 => FW_D1,
            0x8000 => FW_D2,
            0xC000 => FW_SLOT_ROMS,
            _ => anyhow::bail!("no firmware bank for load address ${load_addr:04X}"),
        };
        let start = base + (load_addr as usize - win);
        anyhow::ensure!(
            start + data.len() <= base + 0x4000,
            "firmware write crosses a bank boundary"
        );
        let mut s = self.cpu.bus.state.borrow_mut();
        s.ram[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }

    /// Resets the card.  A hard reset also clears the card RAM; either
    /// way the 65C02 is stopped until the host sets control register 2
    /// bit 7.
    pub fn reset_card(&mut self, hard: bool) {
        {
            let mut s = self.cpu.bus.state.borrow_mut();
            if hard {
                s.ram.fill(0);
            }
            s.soft_reset();
            s.recorded = None;
            s.kbd = 0;
            s.host.ctrl = 0;
            s.host.ctrl2 = 0x00;
            s.host.ctrl3 = 0;
        }
        self.key_code = 0;
        self.data_out = 0;
        self.mem_addr = 0;
        self.clock_acc = 0;
        self.cpu.reset();
    }

    /// The 65C02 and its bus, for the debugger and tests.
    pub fn cpu(&self) -> &Cpu<PdsIIeBus> {
        &self.cpu
    }
}

#[typetag::serde]
impl PdsSlot for PdsIIeCard {
    /// /FC3 selects what the card shows: the declaration ROM when it is high,
    /// the registers when it is low (measured on a real card).
    fn read(&mut self, addr: u32, size: u32, map32: bool) -> Option<u32> {
        let v = if map32 {
            Self::decl_rom_read(addr, size)
        } else {
            self.host_read(Self::register(addr)?, size)?
        };
        iie_debug!("IIe Card read {:08X}.{} -> {:X}", addr, size, v);
        Some(v)
    }

    /// The declaration ROM ignores writes.
    fn write(&mut self, addr: u32, size: u32, map32: bool, val: u32) -> Option<()> {
        if map32 {
            return Some(());
        }
        iie_debug!("IIe Card write {:08X}.{} <- {:X}", addr, size, val);
        self.host_write(Self::register(addr)?, size, val)
    }

    /// Measured on a real card in an LC III. The other Macs are assumed to
    /// wait as long. The registers that aren't in the list weren't measured.
    fn access_time(&self, addr: u32, size: u32, map32: bool, write: bool) -> Ticks {
        if map32 {
            // The ROM is 8 bits wide
            return if write { 0 } else { 465 * Ticks::from(size) };
        }
        match (Self::register(addr), write) {
            (Some(0x10 | 0x11), false) => 930,
            (Some(0x10 | 0x11), true) => 1470,
            (Some(0x0C | 0x1C | 0x20), false) => 335,
            (Some(_), false) => 615,
            (Some(_), true) => 735,
            (None, _) => 0,
        }
    }

    /// The card's interrupt to the Mac isn't modelled.
    fn irqs(&self) -> u8 {
        0
    }

    /// The card is an independent computer: only a hard reset (power
    /// on) resets it.  The host reloads the firmware after.
    fn reset(&mut self, hard: bool) {
        if hard {
            self.reset_card(true);
        }
    }

    fn tick(&mut self, ticks: Ticks, _: &dyn EmuContext, _: &mut dyn DmaOps) -> Result<()> {
        self.run(ticks)
    }

    /// The card drives the Apple IIe's speaker onto the SNDOUT line of
    /// the slot.
    fn sound_pin_value(&mut self) -> f32 {
        let level = if self.speaker_total == 0 {
            0.0
        } else {
            self.speaker_high as f32 / self.speaker_total as f32
        };
        self.speaker_high = 0;
        self.speaker_total = 0;
        level
    }
}

impl PdsIIeCard {
    /// Runs the card for `ticks` ticks of C16M.
    fn run(&mut self, ticks: Ticks) -> Result<()> {
        let mut s = self.cpu.bus.state.borrow_mut();
        // `$20` bit 5 asserts the 65C02's IRQ (host-driven).
        s.irq = s.host.ctrl2 & 0x20 != 0;
        // Stopped until control register 2 bit 7 is set.
        let run = s.host.ctrl2 & 0x80 != 0;
        if !run && let Some(kind) = s.step_trap() {
            // In reset the 65C02 still does bus cycles, and they trap too.
            s.latch(kind, self.cpu.regs.pc, 0, false);
        }
        let hz = s.clock_hz();
        // The speaker kept its level since the previous tick.
        if s.sw.speaker {
            self.speaker_high += ticks;
        }
        self.speaker_total += ticks;
        drop(s);
        self.ctrl2_idle = (self.ctrl2_idle + ticks).min(IN_FRONT_TIMEOUT);
        self.front_time = if run && self.ctrl2_idle < IN_FRONT_TIMEOUT {
            (self.front_time + ticks).min(IN_FRONT_SETTLE)
        } else {
            0
        };
        if !run {
            return Ok(());
        }

        self.clock_acc += ticks as i64 * hz;
        while self.clock_acc >= C16M_HZ {
            self.clock_acc -= C16M_HZ;
            #[cfg(feature = "iie-debug")]
            let prev = {
                let s = self.cpu.bus.state.borrow();
                // The instruction about to run, for the BRK trace ring.
                let trace = log_enabled!(Level::Debug).then(|| {
                    (
                        self.cpu.regs.pc,
                        s.peek(self.cpu.regs.pc),
                        self.cpu.regs.c as u8,
                        self.cpu.regs.x as u8,
                        self.cpu.regs.y as u8,
                        self.cpu.regs.s as u8,
                    )
                });
                (s.trap.is_some(), s.in_nmi, trace)
            };
            let resumed = self.cpu.is_unfinished();
            let cyc = self.cpu.step()?;
            let stopped = self.cpu.bus.is_suspended();
            if resumed && cyc == 0 && !stopped {
                // The trap was at the last cycle of the instruction: the next
                // one starts now.
                self.clock_acc += C16M_HZ;
                continue;
            }
            // One cycle of host time was charged on the loop entry; charge the
            // rest of the cycles.  In a trap the 65C02 waits for one cycle at
            // a time, and for one at least, while the disk goes on turning.
            if stopped {
                self.cpu.bus.state.borrow_mut().tick_disk(1);
                self.clock_acc -= cyc as i64 * C16M_HZ;
            } else {
                self.clock_acc -= cyc.saturating_sub(1) as i64 * C16M_HZ;
            }
            #[cfg(feature = "iie-debug")]
            {
                // An instruction actually executed: record it in the
                // trace ring and dump the ring on a BRK (a firmware
                // crash or a deliberate call into the monitor) or on
                // the first entry into the $C8xx disk-ROM space or the
                // $A000-$BFFF RAM (a jump into unloaded memory).
                #[cfg(feature = "iie-debug")]
                if let Some((pc, op, a, x, y, sp)) = prev.2
                    && cyc > 0
                    && !self.cpu.is_unfinished()
                {
                    // The full instruction stream, for offline analysis.
                    if let Some(f) = self.trace_file.as_mut() {
                        use std::io::Write;
                        let _ = writeln!(
                            f,
                            "{:04X} {:02X} A {:02X} X {:02X} Y {:02X} S {:02X} P {:02X}",
                            pc, op, a, x, y, sp, self.cpu.regs.p
                        );
                    }
                    let prev_pc = self.trace_prev_pc.replace(pc);
                    let entered = |lo: u16, hi: u16| {
                        (lo..=hi).contains(&pc) && prev_pc.is_none_or(|p| !(lo..=hi).contains(&p))
                    };
                    self.trace.push_back((pc, op, a, x, y, sp));
                    if self.trace.len() > TRACE_DEPTH {
                        self.trace.pop_front();
                    }
                    if op == 0x00
                        || entered(0xC800, 0xCFFF)
                        || entered(0xA000, 0xBFFF)
                        || entered(0x4000, 0x5FFF)
                    {
                        log::debug!(
                            "IIe Card trace dump at {:04X} (op {:02X}, A {:02X} X {:02X} Y {:02X} S {:02X}) — last instructions:",
                            pc,
                            op,
                            a,
                            x,
                            y,
                            sp
                        );
                        for (p, o, ra, rx, ry, rs) in &self.trace {
                            log::debug!(
                                "IIe Card trace {:04X} {:02X} A {:02X} X {:02X} Y {:02X} S {:02X}",
                                p,
                                o,
                                ra,
                                rx,
                                ry,
                                rs
                            );
                        }
                        self.trace.clear();
                    }
                }
            }
            #[cfg(feature = "iie-debug")]
            {
                let s = self.cpu.bus.state.borrow();
                if s.in_nmi && !prev.1 {
                    log::debug!("IIe Card NMI taken, pc {:04X}", self.cpu.regs.pc);
                }
                if let Some(t) = s.trap
                    && !prev.0
                    && (t.code, t.addr) != self.last_trap_log
                {
                    self.last_trap_log = (t.code, t.addr);
                    log::debug!(
                        "IIe Card trap {:02X} @ {:04X} from pc {:04X}",
                        t.code,
                        t.addr,
                        self.cpu.regs.pc
                    );
                }
            }
        }
        Ok(())
    }
}

impl Debuggable for PdsIIeCard {
    fn get_debug_properties(&self) -> DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_byte, dbgprop_byte_bin, dbgprop_header, dbgprop_udec, dbgprop_word};

        let r = &self.cpu.regs;
        let s = self.cpu.bus.state.borrow();
        vec![
            dbgprop_header!("Apple IIe Card"),
            dbgprop_udec!("CPU cycles", self.cpu.cycles),
            dbgprop_word!("PC", r.pc),
            dbgprop_byte!("A", r.c as u8),
            dbgprop_byte!("X", r.x as u8),
            dbgprop_byte!("Y", r.y as u8),
            dbgprop_byte!("S", r.s as u8),
            dbgprop_byte_bin!("P", r.p),
            dbgprop_byte_bin!("$C02B", s.sw.c02b),
            dbgprop_byte_bin!("Ctrl 2", s.host.ctrl2),
            dbgprop_byte_bin!("Ctrl 3", s.host.ctrl3),
            dbgprop_byte!("Trap code", self.shown_trap().map_or(0, |t| t.code)),
            dbgprop_word!("Trap address", self.shown_trap().map_or(0, |t| t.addr)),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a big-endian 16-bit value to a host register as one word
    /// cycle (the card is a 16-bit port).
    fn hw16(card: &mut PdsIIeCard, reg: u16, val: u16) {
        card.host_write(reg, 2, val as u32).unwrap();
    }

    /// Reads a big-endian 16-bit host register as one word cycle.
    fn hr16(card: &mut PdsIIeCard, reg: u16) -> u16 {
        card.host_read(reg, 2).unwrap() as u16
    }

    /// Loads a 65C02 program into main RAM through the Slinky: the
    /// address is set once and the bytes are streamed, exercising the
    /// per-cycle auto-increment.
    fn load_program(card: &mut PdsIIeCard, addr: u16, bytes: &[u8]) {
        hw16(card, 0x1C, addr);
        for b in bytes {
            card.host_write(0x10, 1, *b as u32).unwrap();
        }
    }

    /// Starts a card running a program at `addr` (the $20 bit 7 edge
    /// with bit 3 set boots the 65C02 directly, without the
    /// reset-vector-fetch trap; the PC is then forced for the test).
    fn run_program(card: &mut PdsIIeCard, addr: u16) {
        hw16(card, 0x20, 0x8800);
        card.cpu.reset_pc(addr);
    }

    /// Runs the 65C02 for `steps` CPU instructions worth of time.
    fn run(card: &mut PdsIIeCard, steps: usize) {
        for _ in 0..steps * 16 {
            card.run(16).unwrap();
        }
    }

    #[test]
    fn the_card_provides_its_function_and_its_config() {
        let settings = IieCardSettings {
            security_jumper: true,
            disk_chain: [IieDiskDevice::UniDisk35, IieDiskDevice::Apple525],
        };
        let mut card = PdsIIeCard::with_settings(&settings).unwrap();
        assert_eq!(card.info().model, DeviceModel::AppleIIePdsCard);
        assert_eq!(card.config(), FunctionConfig::AppleIIeCard(settings));
        let FunctionMut::AppleIIeCard(iie) = card.function() else {
            panic!("The card has another function");
        };
        assert!(!iie.in_front());
    }

    #[test]
    fn read_only_registers_dont_take_writes() {
        let mut card = PdsIIeCard::new();
        for reg in [0x00, 0x01, 0x04, 0x05, 0x08, 0x09, 0x1D] {
            assert_eq!(card.host_write(reg, 1, 0), None, "byte at ${reg:02X}");
        }
        for reg in [0x00, 0x04, 0x08] {
            assert_eq!(card.host_write(reg, 2, 0), None, "word at ${reg:02X}");
        }
        assert_eq!(card.host_write(0x1C, 2, 0x1234), Some(()));
        assert_eq!(card.host_write(0x1C, 1, 0x56), Some(()));
        assert_eq!(hr16(&mut card, 0x1C), 0x5634);
    }

    #[test]
    fn host_register_block() {
        let mut card = PdsIIeCard::new();

        // Slinky: one transfer per bus cycle — a word cycle moves main
        // and aux at the same address, a byte cycle moves one lane —
        // with one address increment per cycle.
        hw16(&mut card, 0x1C, 0x0400);
        card.host_write(0x10, 2, 0x55AA).unwrap();
        assert_eq!(hr16(&mut card, 0x1C), 0x0401);
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[MAIN_RAM + 0x0400], 0x55);
            assert_eq!(s.ram[AUX_RAM + 0x0400], 0xAA);
        }
        // Byte accesses move one lane each, also one increment.
        hw16(&mut card, 0x1C, 0x0400);
        card.host_write(0x10, 1, 0x11).unwrap();
        card.host_write(0x11, 1, 0x22).unwrap();
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[MAIN_RAM + 0x0400], 0x11);
            assert_eq!(s.ram[AUX_RAM + 0x0401], 0x22);
        }
        assert_eq!(hr16(&mut card, 0x1C), 0x0402);
        // Reads increment too.
        hw16(&mut card, 0x1C, 0x0400);
        assert_eq!(card.host_read(0x10, 1).unwrap(), 0x11);
        assert_eq!(card.host_read(0x11, 1).unwrap(), 0x22);
        assert_eq!(hr16(&mut card, 0x1C), 0x0402);

        // Keyboard through $18 high byte.
        card.host_write(0x18, 1, 0x41).unwrap();
        assert_eq!(card.host_read(0x18, 1).unwrap(), 0x41); // as written
        // Control registers round-trip.
        hw16(&mut card, 0x20, 0x1234);
        assert_eq!(hr16(&mut card, 0x20), 0x1234);
    }

    #[test]
    fn slinky_upper_half_follows_0d_bit_3() {
        let mut card = PdsIIeCard::new();

        // Lower half (bit 3 clear): main + aux.
        hw16(&mut card, 0x1C, 0x0400);
        card.host_write(0x10, 2, 0x55AA).unwrap();
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[MAIN_RAM + 0x0400], 0x55);
            assert_eq!(s.ram[AUX_RAM + 0x0400], 0xAA);
            assert_eq!(s.ram[FW_MAIN + 0x0400], 0x00);
        }

        // Upper half (bit 3 set): image 0 (upper-main) and upper-aux.
        card.host_write(0x0D, 1, 0x08).unwrap();
        hw16(&mut card, 0x1C, 0x0400);
        card.host_write(0x10, 2, 0x5A5A).unwrap();
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[FW_MAIN + 0x0400], 0x5A);
            assert_eq!(s.ram[UPPER_AUX + 0x0400], 0x5A);
            assert_eq!(s.ram[MAIN_RAM + 0x0400], 0x55);
        }
    }

    #[test]
    fn display_write_traps_and_updates_ram() {
        let mut card = PdsIIeCard::new();
        // LDA #$41 / STA $0400 / JMP $1005
        load_program(
            &mut card,
            0x1000,
            &[0xA9, 0x41, 0x8D, 0x00, 0x04, 0x4C, 0x05, 0x10],
        );
        run_program(&mut card, 0x1000);
        // $21 = 0x20: text page 1 stores trap (everything else is
        // gated off until the host programs the mask).
        card.host_write(0x21, 1, 0x20).unwrap();

        run(&mut card, 8);
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x02); // display store (text p1, main)
        assert_eq!(card.trap_addr(), 0x0400);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x41); // trap data
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[MAIN_RAM + 0x0400], 0x41); // RAM updated
        }

        // Ack through $0C: the CPU goes on to the JMP loop.
        card.host_write(0x0C, 1, 0x00).unwrap();
        assert!(!card.suspended());
        run(&mut card, 2);
        assert_eq!(card.cpu.regs.pc, 0x1005);
    }

    #[test]
    fn video_switch_byte_packs_in_the_drivers_bit_order() {
        let mut card = PdsIIeCard::new();
        // Reset default: every display switch off, so $08 reads $00
        // until the 65C02 sets the real mode (the app's displayed-mode
        // copy starts at 0 and only recomputes after a switch change;
        // TEXT on at reset would strand it in lo-res).
        assert_eq!(card.host_read(0x08, 1).unwrap(), 0x00);
        {
            let mut s = card.cpu.bus.state.borrow_mut();
            s.sw.altchar = true; // bit 7
            s.sw.text = true; // bit 6
            s.sw.hires = false; // bit 5 clear
            s.sw.an[3] = true; // bit 4 (AN3 on = DHIRES off)
            s.sw.col80 = true; // bit 3
            s.sw.mixed = true; // bit 2
            s.sw.page2 = true; // bit 1
            s.sw.store80 = true; // bit 0
        }
        assert_eq!(card.host_read(0x08, 1).unwrap(), 0xDF);
        {
            let mut s = card.cpu.bus.state.borrow_mut();
            s.sw.hires = true; // bit 5
        }
        assert_eq!(card.host_read(0x08, 1).unwrap(), 0xFF);
    }

    /// "Restart IIe" reads $08 between stopping and starting the 65C02:
    /// the switches of the previous run must be gone by then.
    #[test]
    fn stopping_the_65c02_resets_the_switches() {
        let mut card = PdsIIeCard::new();
        card.host_write(0x20, 1, 0x88).unwrap();
        card.cpu.bus.state.borrow_mut().sw.text = true;
        assert_eq!(card.host_read(0x08, 1).unwrap(), 0x40);
        card.host_write(0x20, 1, 0x08).unwrap();
        assert_eq!(card.host_read(0x08, 1).unwrap(), 0x00);
    }

    #[test]
    fn display_traps_gate_on_21() {
        let mut card = PdsIIeCard::new();
        // LDA #$41 / STA $2000 (hi-res p1) / STA $0400 (text p1) /
        // JMP $1008
        load_program(
            &mut card,
            0x1000,
            &[
                0xA9, 0x41, 0x8D, 0x00, 0x20, 0x8D, 0x00, 0x04, 0x4C, 0x08, 0x10,
            ],
        );
        run_program(&mut card, 0x1000);

        // $21 = 0: nothing traps; both stores land in RAM.
        run(&mut card, 16);
        assert!(!card.suspended());
        assert_eq!(card.cpu.regs.pc, 0x1008);
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[MAIN_RAM + 0x2000], 0x41);
            assert_eq!(s.ram[MAIN_RAM + 0x0400], 0x41);
        }

        // $21 = 0x80 (hi-res p1): the $2000 store traps ($04); the
        // $0400 text store (bit 5 clear) still does not.
        card.cpu.reset_pc(0x1000);
        card.host_write(0x21, 1, 0x80).unwrap();
        run(&mut card, 16);
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x04);
        assert_eq!(card.trap_addr(), 0x2000);
        card.host_write(0x0C, 1, 0x00).unwrap();
        run(&mut card, 16);
        assert!(!card.suspended());
        assert_eq!(card.cpu.regs.pc, 0x1008);

        // With RAMWRT on, the $0400 store lands in aux: it needs bit 3
        // (aux text) as well as bit 5.
        load_program(
            &mut card,
            0x1000,
            &[
                0xA9, 0x41, 0x8D, 0x05, 0xC0, 0x8D, 0x00, 0x04, 0x4C, 0x08, 0x10,
            ],
        );
        run_program(&mut card, 0x1000);
        for ctrl3 in [0x08, 0x20] {
            card.host_write(0x21, 1, ctrl3).unwrap();
            card.cpu.reset_pc(0x1000);
            run(&mut card, 16);
            assert!(!card.suspended());
        }
        card.host_write(0x21, 1, 0x28).unwrap();
        card.cpu.reset_pc(0x1000);
        run(&mut card, 16);
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x0A); // text + aux
        assert_eq!(card.trap_addr(), 0x0400);
    }

    #[test]
    fn store80_page2_selects_the_display_page_banks() {
        let mut card = PdsIIeCard::new();

        // One pass through the 80STORE/PAGE2/HIRES combinations the
        // spec §5.3 rule covers (each switch write traps $20):
        //   LDA #$41
        //   STA $C001  80STORE on
        //   STA $C055  PAGE2 on
        //   STA $C057  HIRES on
        //   STA $0400  → aux   (0x0A)
        //   STA $0800  → main  (0x02)  [$0800 does NOT move to aux]
        //   STA $2000  → aux   (0x0C)  [PAGE2 + HIRES]
        //   STA $4000  → main  (0x04)  [$4000 does NOT move to aux]
        //   STA $C054  PAGE2 off
        //   STA $0400  → main  (0x02)
        //   STA $0800  → main  (0x02)
        //   STA $2000  → main  (0x04)
        //   STA $4000  → main  (0x04)
        //   STA $C056  HIRES off
        //   STA $C055  PAGE2 on
        //   STA $2000  → main  (0x04)  [no HIRES: PAGE2 no longer moves it]
        //   STA $C000  80STORE off
        //   STA $0400  → main  (0x02)  [no 80STORE: PAGE2 has no effect]
        //   JMP $1035
        let mut prog = vec![0xA9, 0x41];
        for ins in [
            &[0x8D, 0x01, 0xC0][..],
            &[0x8D, 0x55, 0xC0][..],
            &[0x8D, 0x57, 0xC0][..],
            &[0x8D, 0x00, 0x04][..],
            &[0x8D, 0x00, 0x08][..],
            &[0x8D, 0x00, 0x20][..],
            &[0x8D, 0x00, 0x40][..],
            &[0x8D, 0x54, 0xC0][..],
            &[0x8D, 0x00, 0x04][..],
            &[0x8D, 0x00, 0x08][..],
            &[0x8D, 0x00, 0x20][..],
            &[0x8D, 0x00, 0x40][..],
            &[0x8D, 0x56, 0xC0][..],
            &[0x8D, 0x55, 0xC0][..],
            &[0x8D, 0x00, 0x20][..],
            &[0x8D, 0x00, 0xC0][..],
            &[0x8D, 0x00, 0x04][..],
        ] {
            prog.extend_from_slice(ins);
        }
        prog.extend_from_slice(&[0x4C, 0x35, 0x10]); // JMP $1035 (self-loop)
        assert_eq!(prog.len(), 56);
        load_program(&mut card, 0x1000, &prog);
        run_program(&mut card, 0x1000);
        // $21 = $FC: every display area traps (text p1/p2, hires
        // p1/p2, aux text, aux hires) — after the boot word write.
        card.host_write(0x21, 1, 0xFC).unwrap();

        for code in [
            0x20, 0x20, 0x20, // 80STORE, PAGE2, HIRES on
            0x0A, 0x22, 0x0C, 0x24, // 0400 aux / 0800 main / 2000 aux / 4000 main
            0x20, // PAGE2 off
            0x02, 0x22, 0x04, 0x24, // all main
            0x20, 0x20, // HIRES off, PAGE2 on
            0x04, // 2000 main again
            0x20, // 80STORE off
            0x02, // 0400 main
        ] {
            wait_trap(&mut card);
            assert_eq!(card.trap_code(), code);
            card.host_write(0x0C, 1, 0x00).unwrap();
        }

        // The RAM itself: the PAGE2-on stores landed in aux, the rest
        // in main.
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[AUX_RAM + 0x0400], 0x41);
            assert_eq!(s.ram[MAIN_RAM + 0x0400], 0x41);
            assert_eq!(s.ram[AUX_RAM + 0x2000], 0x41);
            assert_eq!(s.ram[MAIN_RAM + 0x2000], 0x41);
            assert_eq!(s.ram[MAIN_RAM + 0x0800], 0x41);
            assert_eq!(s.ram[AUX_RAM + 0x0800], 0x00);
            assert_eq!(s.ram[MAIN_RAM + 0x4000], 0x41);
            assert_eq!(s.ram[AUX_RAM + 0x4000], 0x00);
        }
    }

    #[test]
    fn display_switch_reads_flip_the_switch() {
        let mut card = PdsIIeCard::new();
        // The card firmware's clear/scroll routine flips PAGE2 with
        // `BIT $C055` / `BIT $C054` (main ROM $CCD5-$CCE2): the reads
        // must select the bank for the following store.
        //   STA $C001  (80STORE on)          → trap $20
        //   BIT $C055  (PAGE2 on)            → trap $21 @ C055
        //   LDA #$41 / STA $0400             → aux → trap $0A
        //   BIT $C054  (PAGE2 off)           → trap $21 @ C054
        //   LDA #$42 / STA $0400             → main → trap $02
        //   JMP $1015
        load_program(
            &mut card,
            0x1000,
            &[
                0xA9, 0x00, 0x8D, 0x01, 0xC0, // STA $C001
                0x2C, 0x55, 0xC0, // BIT $C055
                0xA9, 0x41, 0x8D, 0x00, 0x04, // STA $0400
                0x2C, 0x54, 0xC0, // BIT $C054
                0xA9, 0x42, 0x8D, 0x00, 0x04, // STA $0400
                0x4C, 0x15, 0x10,
            ],
        );
        run_program(&mut card, 0x1000);
        // $21 = $3C: text p1 (main + aux) stores trap.
        card.host_write(0x21, 1, 0x3C).unwrap();

        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x20); // STA $C001
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!((card.trap_code(), card.trap_addr()), (0x21, 0xC055));
        card.host_write(0x19, 1, 0x00).unwrap(); // answer the read
        wait_trap(&mut card);
        assert_eq!((card.trap_code(), card.trap_addr()), (0x0A, 0x0400)); // aux
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!((card.trap_code(), card.trap_addr()), (0x21, 0xC054));
        card.host_write(0x19, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!((card.trap_code(), card.trap_addr()), (0x02, 0x0400)); // main
        card.host_write(0x0C, 1, 0x00).unwrap();

        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[AUX_RAM + 0x0400], 0x41);
            assert_eq!(s.ram[MAIN_RAM + 0x0400], 0x42);
        }
    }

    /// While `$20` bit 3 is clear, the 65C02 stops at every bus cycle with
    /// code `$01`, and an ack runs one cycle (measured on a real card).
    #[test]
    fn ctrl2_bit3_clear_steps_by_bus_cycle() {
        let mut card = PdsIIeCard::new();
        // LDA $12 / STA $13 / JMP $1000
        load_program(&mut card, 0x1000, &[0xA5, 0x12, 0x85, 0x13, 0x4C, 0, 0x10]);
        load_program(&mut card, 0x0012, &[0x77]);
        run_program(&mut card, 0x1000);
        run(&mut card, 2);
        assert!(!card.suspended());

        card.host_write(0x20, 1, 0x80).unwrap();
        let mut seen = vec![];
        for _ in 0..18 {
            run(&mut card, 2);
            assert_eq!(card.trap_code(), 0x01);
            seen.push((card.trap_addr(), card.host_read(0x0C, 1).unwrap() as u8));
            card.host_write(0x0C, 1, 0).unwrap();
        }
        let start = seen.iter().position(|&(addr, _)| addr == 0x1000).unwrap();
        let cycles = [
            (0x1000, 0xA5),
            (0x1001, 0x12),
            (0x0012, 0x77),
            (0x1002, 0x85),
            (0x1003, 0x13),
            (0x0013, 0x77),
            (0x1004, 0x4C),
            (0x1005, 0x00),
            (0x1006, 0x10),
        ];
        assert_eq!(seen[start..start + 9], cycles);

        // Bit 3 set again: the cycle it stopped at still needs an ack
        run(&mut card, 2);
        card.host_write(0x20, 1, 0x88).unwrap();
        run(&mut card, 2);
        assert_eq!(card.trap_code(), 0x01);
        card.host_write(0x0C, 1, 0).unwrap();
        let cycles = card.cpu.cycles;
        run(&mut card, 4);
        assert!(!card.suspended());
        assert!(card.cpu.cycles > cycles + 10);
    }

    /// Started with `$20` bit 3 clear, the 65C02 shows its reset sequence:
    /// three reads, three of the stack, the vector (measured on a real card).
    #[test]
    fn reset_sequence_shows_by_bus_cycle() {
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x3FFC, &[0x62, 0x7A]).unwrap(); // main, $FFFC
        // In reset, with bit 3 clear: stopped in a trap
        run(&mut card, 1);
        assert_eq!(card.host_read(0x01, 1).unwrap(), 0x01);

        hw16(&mut card, 0x20, 0x0800);
        card.host_write(0x0C, 1, 0).unwrap();
        run(&mut card, 1);
        assert_eq!(card.host_read(0x01, 1).unwrap(), 0x00);

        hw16(&mut card, 0x20, 0x8000);
        let mut seen = vec![];
        for _ in 0..8 {
            run(&mut card, 1);
            assert_eq!(card.trap_code(), 0x01);
            seen.push(card.trap_addr());
            card.host_write(0x0C, 1, 0).unwrap();
        }
        let expected = [0, 0, 0, 0x0100, 0x01FF, 0x01FE, 0xFFFC, 0xFFFD];
        assert_eq!(seen, expected);
        run(&mut card, 1);
        assert_eq!(card.trap_addr(), 0x7A62);
    }

    /// A reset takes effect with a cycle of the 65C02: while it is stopped in
    /// a trap, `$20` bit 7 can go off and on without one (measured on a real
    /// card).
    #[test]
    fn reset_needs_a_bus_cycle() {
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x3FFC, &[0x00, 0x10]).unwrap(); // main, $FFFC
        // INX / LDA $C0F0 / JMP $1004
        let program = [0xE8, 0xAD, 0xF0, 0xC0, 0x4C, 0x04, 0x10];
        load_program(&mut card, 0x1000, &program);
        card.host_write(0x20, 1, 0x88).unwrap();

        // The register X counts the starts
        run(&mut card, 30);
        assert_eq!((card.suspended(), card.cpu.regs.x), (true, 1));
        card.host_write(0x20, 1, 0x08).unwrap();
        card.host_write(0x20, 1, 0x88).unwrap();
        card.host_write(0x0C, 1, 0).unwrap();
        run(&mut card, 30);
        assert_eq!((card.suspended(), card.cpu.regs.x), (false, 1));

        // Running freely
        card.host_write(0x20, 1, 0x08).unwrap();
        card.host_write(0x20, 1, 0x88).unwrap();
        run(&mut card, 30);
        assert_eq!((card.suspended(), card.cpu.regs.x), (true, 2));

        // Stopped, with an ack in between
        card.host_write(0x20, 1, 0x08).unwrap();
        card.host_write(0x0C, 1, 0).unwrap();
        card.host_write(0x20, 1, 0x88).unwrap();
        run(&mut card, 30);
        assert_eq!((card.suspended(), card.cpu.regs.x), (true, 3));
    }

    /// The IIe is in front once it has run with the host writing `$20` for
    /// `IN_FRONT_SETTLE`, until the writes stop for `IN_FRONT_TIMEOUT` or the
    /// 65C02 stops
    #[test]
    fn in_front_while_the_host_writes_ctrl2() {
        let mut card = PdsIIeCard::new();
        let step = IN_FRONT_SETTLE / 20;
        for _ in 0..20 {
            assert!(!card.in_front());
            card.host_write(0x20, 1, 0x88).unwrap();
            card.run(step).unwrap();
        }
        assert!(card.in_front());
        card.run(IN_FRONT_TIMEOUT - step - 1).unwrap();
        assert!(card.in_front());
        card.run(1).unwrap();
        assert!(!card.in_front());

        // A short burst of writes, as the self-test at launch makes
        for _ in 0..2 {
            card.host_write(0x20, 1, 0x88).unwrap();
            card.run(step).unwrap();
        }
        card.run(IN_FRONT_TIMEOUT).unwrap();
        assert!(!card.in_front());

        // Stopped
        for _ in 0..20 {
            card.host_write(0x20, 1, 0x88).unwrap();
            card.run(step).unwrap();
        }
        card.host_write(0x20, 1, 0x08).unwrap();
        card.run(1).unwrap();
        assert!(!card.in_front());
    }

    /// The game buttons trap while `$21` bit 1 is set: "Restart IIe"
    /// answers `$C061` with `$FF` (Open-Apple down) so that RESET
    /// cold-starts.  With the bit clear they read the card's own state.
    #[test]
    fn button_reads_trap_with_ctrl3_bit_1() {
        // LDA $C061 / JMP $1003
        let program = [0xAD, 0x61, 0xC0, 0x4C, 0x03, 0x10];

        let mut card = PdsIIeCard::new();
        load_program(&mut card, 0x1000, &program);
        run_program(&mut card, 0x1000);
        card.cpu.bus.state.borrow_mut().host.ctrl3 = 0x02;
        run(&mut card, 8);
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x21);
        assert_eq!(card.trap_addr(), 0xC061);
        card.host_write(0x19, 1, 0xFF).unwrap();
        for _ in 0..4 {
            card.run(16).unwrap();
        }
        assert_eq!(card.cpu.regs.c as u8, 0xFF);
        assert_eq!(card.cpu.regs.pc, 0x1003);

        let mut card = PdsIIeCard::new();
        load_program(&mut card, 0x1000, &program);
        run_program(&mut card, 0x1000);
        run(&mut card, 8);
        assert!(!card.suspended());
        assert_eq!(card.cpu.regs.c as u8, 0x00);
    }

    /// Which accesses to `$C000`–`$C0FF` trap, and what the others read with
    /// the key `$41` (measured on a real card).
    #[test]
    fn io_page_as_on_a_real_card() {
        let mut s = BusState {
            kbd: 0x41,
            host: HostRegs {
                ctrl2: 0x88,
                ..HostRegs::default()
            },
            ..BusState::default()
        };
        for (ctrl3, game_port) in [(0x00, false), (0x01, false), (0x02, true), (0xFC, false)] {
            s.host.ctrl3 = ctrl3;
            for addr in 0xC000..=0xC0FF_u16 {
                let code = |write| s.trap_kind(addr, write).map(|k| k.code(write, 0, 0));
                let (read, write) = match addr {
                    0xC000..=0xC001 | 0xC00C..=0xC00F => (None, Some(0x20)),
                    0xC040..=0xC05F | 0xC070..=0xC07F => (Some(0x21), Some(0x20)),
                    0xC060..=0xC067 if game_port => (Some(0x21), Some(0x20)),
                    0xC0E8 => (Some(0x28), Some(0x28)),
                    0xC0E9 => (Some(0x38), Some(0x38)),
                    0xC090..=0xC0DF | 0xC0F0..=0xC0FF => (Some(0x09), Some(0x08)),
                    _ => (None, None),
                };
                assert_eq!((code(false), code(true)), (read, write), "{addr:04X}");
            }
        }
        for addr in (0xC000..=0xC08F).filter(|&addr| addr != 0xC02B) {
            let high = matches!(addr, 0xC011 | 0xC060 | 0xC063..=0xC067);
            s.sw = SoftSwitches::default();
            assert_eq!(
                s.io_read(addr),
                if high { 0xC1 } else { 0x41 },
                "{addr:04X}"
            );
        }
    }

    /// A button read acked without an answer reads the game port's
    /// button, not the last `$19` answer.
    #[test]
    fn button_read_acked_without_answer_reads_the_button() {
        // LDA $C061 / JMP $1003
        let program = [0xAD, 0x61, 0xC0, 0x4C, 0x03, 0x10];
        for pressed in [false, true] {
            let mut card = PdsIIeCard::new();
            load_program(&mut card, 0x1000, &program);
            run_program(&mut card, 0x1000);
            // A stale answer from an earlier trap
            card.host_write(0x19, 1, 0xFF).unwrap();
            {
                let mut s = card.cpu.bus.state.borrow_mut();
                s.host.ctrl3 = 0x02;
                s.btn[0] = pressed;
            }
            run(&mut card, 8);
            assert_eq!(card.trap_addr(), 0xC061);
            card.host_write(0x0C, 1, 0).unwrap();
            run(&mut card, 8);
            assert_eq!(card.cpu.regs.pc, 0x1003);
            assert_eq!(card.cpu.regs.c as u8 & 0x80, if pressed { 0x80 } else { 0 });
        }
    }

    /// A recorded display store hides the trap where the 65C02 is stopped.  An
    /// ack or an answer releases that trap, and a read of either byte of `$04`
    /// frees the store (measured on a real card).
    #[test]
    fn an_ack_releases_a_hidden_trap() {
        for (release, read) in [(0x0C, 0x04), (0x19, 0x05)] {
            let mut card = PdsIIeCard::new();
            // STA $0400, STA $C07D, then a loop
            let program = [0x8D, 0x00, 0x04, 0x8D, 0x7D, 0xC0, 0x4C, 0x06, 0x10];
            load_program(&mut card, 0x1000, &program);
            run_program(&mut card, 0x1000);
            card.host_write(0x21, 1, 0x20).unwrap();
            card.host_write(0x20, 1, 0x98).unwrap();
            run(&mut card, 20);
            assert!(card.suspended());
            assert_eq!(card.trap_code(), 0x03);

            card.host_write(release, 1, 0).unwrap();
            run(&mut card, 20);
            assert!(!card.suspended());
            assert_eq!(card.trap_code(), 0x03);
            card.host_read(read, 1).unwrap();
            assert_eq!(card.trap_code(), 0x00);
        }
    }

    /// A recorded display store hides the trap where the 65C02 is stopped.  An
    /// ack resets the 65C02 anyway, and the store is still there after it.
    #[test]
    fn a_recorded_store_survives_a_reset() {
        let mut card = PdsIIeCard::new();
        // STA $0400, STA $C07D
        load_program(&mut card, 0x1000, &[0x8D, 0x00, 0x04, 0x8D, 0x7D, 0xC0]);
        run_program(&mut card, 0x1000);
        card.host_write(0x21, 1, 0x20).unwrap();
        card.host_write(0x20, 1, 0x98).unwrap();
        card.run(1000).unwrap();
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x03);

        // Stop and start as IIe Startup does
        card.host_write(0x20, 2, 0x0802).unwrap();
        card.host_write(0x0C, 1, 0).unwrap();
        card.host_write(0x20, 1, 0x80).unwrap();
        card.run(1000).unwrap();
        assert_eq!(card.host_read(0x01, 1).unwrap(), 0x03);
        assert_eq!(card.host_read(0x04, 2).unwrap(), 0x0400);
        let mut acks = 0;
        while card.host_read(0x04, 2).unwrap() != 0xFFFC {
            assert_eq!(card.host_read(0x01, 1).unwrap(), 0x01);
            card.host_write(0x0C, 1, 0).unwrap();
            card.run(1000).unwrap();
            acks += 1;
            assert!(acks < 10);
        }
    }

    /// `$20` = `$00` also stops a running 65C02 at a bus cycle, so it takes an
    /// ack to reset it.
    #[test]
    fn a_stop_at_bus_cycles_delays_the_reset() {
        for (off, ack, restarts) in [
            (0x08, false, true),
            (0x08, true, true),
            (0x00, false, false),
            (0x00, true, true),
        ] {
            let mut card = PdsIIeCard::new();
            // INC $1800, then a loop.  The reset vector points to it.
            load_program(&mut card, 0x1000, &[0xEE, 0x00, 0x18, 0x4C, 0x03, 0x10]);
            run_program(&mut card, 0x1000);
            let starts = |card: &PdsIIeCard| card.cpu.bus.state.borrow().ram[MAIN_RAM + 0x1800];
            {
                let mut s = card.cpu.bus.state.borrow_mut();
                s.ram[FW_MAIN + 0x3FFC..FW_MAIN + 0x3FFE].copy_from_slice(&[0x00, 0x10]);
            }
            card.run(1000).unwrap();
            let before = starts(&card);

            card.host_write(0x20, 1, off).unwrap();
            if ack {
                card.host_write(0x0C, 1, 0).unwrap();
            }
            card.run(1000).unwrap();
            card.host_write(0x20, 1, 0x88).unwrap();
            card.host_write(0x0C, 1, 0).unwrap();
            card.run(1000).unwrap();
            assert_eq!(
                starts(&card) - before,
                u8::from(restarts),
                "off {off:02X}, ack {ack}"
            );
        }
    }

    /// The host sees a trap when the 65C02 gets to its cycle.  Here that is the
    /// last one of STA $C07D.  Until then an ack does nothing, and a reset
    /// comes before the trap.
    #[test]
    fn a_trap_shows_at_its_cycle() {
        let cycle = C16M_HZ / NORMAL_HZ;
        for ctrl2 in [0x88, 0x08] {
            let mut card = PdsIIeCard::new();
            load_program(&mut card, 0x1000, &[0x8D, 0x7D, 0xC0]);
            run_program(&mut card, 0x1000);
            let mut ticks = cycle + 1;
            card.run(ticks as Ticks).unwrap();
            card.host_write(0x0C, 1, 0).unwrap();
            card.host_write(0x20, 1, ctrl2).unwrap();
            while card.trap_code() == 0 && ticks < 20 * cycle {
                card.run(1).unwrap();
                ticks += 1;
            }
            if ctrl2 == 0x08 {
                assert_eq!(card.trap_code(), 0);
            } else {
                assert_eq!(card.trap_addr(), 0xC07D);
                assert!((5 * cycle..=6 * cycle).contains(&ticks), "{ticks}");
            }
        }
    }

    /// The time from an ack to the next trap is that of the program and half a
    /// cycle on average, until the next clock (measured on a real card for
    /// traps at the last cycle of an instruction).
    #[test]
    fn a_trap_costs_half_a_cycle() {
        let cycle = C16M_HZ as f64 / NORMAL_HZ as f64;
        // Each with a JMP back to it: the cycles from each trap to the next
        for (opcode, addr, cycles) in [
            (0x8D, 0x7D, &[7][..]),   // STA $C07D
            (0xAD, 0x74, &[7]),       // LDA $C074
            (0xEE, 0xF0, &[1, 1, 7]), // INC $C0F0
            (0x9D, 0xF0, &[1, 7]),    // STA $C0F0,X
        ] {
            let mut card = PdsIIeCard::new();
            load_program(&mut card, 0x1000, &[opcode, addr, 0xC0, 0x4C, 0x00, 0x10]);
            run_program(&mut card, 0x1000);
            wait_trap(&mut card);
            for (trap, want) in cycles.iter().enumerate() {
                let mut sum = 0;
                for i in 0..160 {
                    for j in 0..cycles.len() {
                        // Acks at all times of the 65C02's cycle
                        card.run(i * 7 % 32).unwrap();
                        card.host_write(0x0C, 1, 0).unwrap();
                        while !card.suspended() {
                            card.run(1).unwrap();
                            sum += u32::from(j == trap);
                        }
                    }
                }
                let extra = f64::from(sum) / 160.0 / cycle - f64::from(*want);
                assert!((0.4..0.65).contains(&extra), "{opcode:02X} {trap}: {extra}");
            }
        }
    }

    /// The IWM's clock goes on at the same rate while the 65C02 runs into
    /// traps: here the motor goes off after the same time.
    #[test]
    fn the_disk_keeps_its_speed_in_traps() {
        let delay = |program: &[u8]| {
            let mut card = PdsIIeCard::new();
            load_program(&mut card, 0x1000, program);
            run_program(&mut card, 0x1000);
            card.cpu.bus.state.borrow_mut().motor_on = true;
            card.run(1000).unwrap();
            card.cpu.bus.state.borrow_mut().motor_on = false;
            let mut ticks = 0;
            while card.cpu.bus.state.borrow().disk.active(false) {
                card.run(8).unwrap();
                ticks += 8;
                if card.suspended() {
                    card.host_write(0x0C, 1, 0).unwrap();
                }
            }
            ticks
        };
        // JMP, then STA $C07D and INC $C0F0 with a JMP
        let free: i64 = delay(&[0x4C, 0x00, 0x10]);
        for program in [
            [0x8D, 0x7D, 0xC0, 0x4C, 0x00, 0x10],
            [0xEE, 0xF0, 0xC0, 0x4C, 0x00, 0x10],
        ] {
            let traps = delay(&program);
            assert!((traps - free).abs() < 200, "{traps} {free}");
        }
    }

    /// The length of a cycle depends on the register, and on the size for the
    /// 8-bit ROM.
    #[test]
    fn access_times() {
        let card = PdsIIeCard::new();
        let time =
            |reg: u32, size, map32, write| card.access_time(0xFEE0_0000 | reg, size, map32, write);
        assert_eq!(time(0x01, 1, false, false), 615);
        assert_eq!(time(0x1C, 2, false, false), 335);
        assert_eq!(time(0x10, 2, false, false), 930);
        assert_eq!(time(0x11, 1, false, true), 1470);
        assert_eq!(time(0x20, 2, false, true), 735);
        assert_eq!(time(0x14, 2, false, false), 0);
        assert_eq!(time(0x10, 1, true, false), 465);
        assert_eq!(time(0x10, 2, true, false), 930);
    }

    /// The 65C02 runs at its clock rate however finely the host time is
    /// given to it.
    #[test]
    fn cpu_cycles_follow_host_time() {
        // NOP / NOP / NOP / JMP $1000
        let program = [0xEA, 0xEA, 0xEA, 0x4C, 0x00, 0x10];
        for (c02b, motor_on, hz) in [
            (0x00, false, NORMAL_HZ),
            (0x04, false, FAST_HZ),
            (0x04, true, NORMAL_HZ),
        ] {
            let mut card = PdsIIeCard::new();
            load_program(&mut card, 0x1000, &program);
            run_program(&mut card, 0x1000);
            {
                let mut s = card.cpu.bus.state.borrow_mut();
                s.sw.c02b = c02b;
                s.motor_on = motor_on;
            }
            let start = card.cpu.cycles;
            // A tenth of a second
            for _ in 0..C16M_FREQUENCY / 10 {
                card.run(1).unwrap();
            }
            let cycles = (card.cpu.cycles - start) as i64;
            assert!((cycles - hz / 10).abs() <= 3, "{cycles} cycles at {hz} Hz");
        }
    }

    /// The disk turns at its own speed, whatever the 65C02 does.
    #[test]
    fn disk_time_follows_host_time() {
        // STA $C07D, which stops it, or JMP $1000
        for (program, c02b) in [
            ([0x8D, 0x7D, 0xC0], 0x00),
            ([0x4C, 0x00, 0x10], 0x00),
            ([0x4C, 0x00, 0x10], 0x04),
        ] {
            let mut card = PdsIIeCard::new();
            load_program(&mut card, 0x1000, &program);
            run_program(&mut card, 0x1000);
            card.cpu.bus.state.borrow_mut().sw.c02b = c02b;
            let disk_runs = |card: &PdsIIeCard| card.cpu.bus.state.borrow().disk.active(false);

            // The delay after motor off: 2^23 clocks of 7.159 MHz, 1.17 s
            card.cpu.bus.state.borrow_mut().disk.tick(0, true);
            let mut ticks = 0;
            while disk_runs(&card) {
                card.run(160).unwrap();
                ticks += 160;
            }
            let ms = ticks * 1000 / C16M_FREQUENCY;
            assert!((1171..=1172).contains(&ms), "{ms} ms");
        }
    }

    /// With no joystick, a paddle never times out after `$C070`.
    #[test]
    fn paddles_without_joystick_never_time_out() {
        // LDA $C070 / two 256-pass DEX loops / LDA $C064 / JMP $100E
        let program = [
            0xAD, 0x70, 0xC0, 0xA2, 0x00, 0xCA, 0xD0, 0xFD, 0xCA, 0xD0, 0xFD, 0xAD, 0x64, 0xC0,
            0x4C, 0x0E, 0x10,
        ];
        let mut card = PdsIIeCard::new();
        load_program(&mut card, 0x1000, &program);
        run_program(&mut card, 0x1000);
        // $C070 traps to the host, which acks
        run(&mut card, 8);
        assert_eq!(card.trap_addr(), 0xC070);
        card.host_write(0x0C, 1, 0).unwrap();
        run(&mut card, 400);
        assert_eq!(card.cpu.regs.pc, 0x100E);
        assert_eq!(card.cpu.regs.c as u8 & 0x80, 0x80);
    }

    /// Runs the monitor's PREAD loop on paddle 0 at a joystick
    /// position, returns the count in Y.
    fn pread(pos: u8, fast: bool) -> u8 {
        // LDX #0 / LDA $C070 / LDY #0 / NOP / NOP /
        // loop: LDA $C064,X / BPL done / INY / BNE loop / DEY /
        // done: JMP done
        let program = [
            0xA2, 0x00, 0xAD, 0x70, 0xC0, 0xA0, 0x00, 0xEA, 0xEA, 0xBD, 0x64, 0xC0, 0x10, 0x04,
            0xC8, 0xD0, 0xF8, 0x88, 0x4C, 0x12, 0x10,
        ];
        let mut card = PdsIIeCard::new();
        card.set_game_port(GamePort {
            paddles: [Some(pos), None],
            buttons: [false; 2],
            keep_stick: false,
        });
        load_program(&mut card, 0x1000, &program);
        run_program(&mut card, 0x1000);
        if fast {
            card.cpu.bus.state.borrow_mut().sw.c02b |= 0x04;
        }
        // $C070 traps to the host, which acks
        run(&mut card, 8);
        assert_eq!(card.trap_addr(), 0xC070);
        card.host_write(0x0C, 1, 0).unwrap();
        run(&mut card, 400);
        assert_eq!(card.cpu.regs.pc, 0x1012);
        card.cpu.regs.y as u8
    }

    /// PREAD reads back the joystick position at normal speed.
    #[test]
    fn pread_reads_the_joystick() {
        for pos in [0, 1, 2, 100, 127, 128, 254, 255] {
            assert_eq!(pread(pos, false), pos);
        }
    }

    /// A joystick driven by host keys stays connected and centred when
    /// they stop, until a reset empties the port.
    #[test]
    fn keep_stick_lasts_until_a_reset() {
        let mut card = PdsIIeCard::new();
        let timers = |card: &PdsIIeCard| {
            let mut s = card.cpu.bus.state.borrow_mut();
            s.paddle = [None; 4];
            s.trigger_paddles();
            s.paddle
        };
        assert_eq!(timers(&card), [None; 4], "empty port");
        card.set_game_port(GamePort {
            paddles: [Some(0), Some(0)],
            buttons: [false; 2],
            keep_stick: true,
        });
        // The keys stop: the port itself is now empty
        card.set_game_port(GamePort::default());
        let [x, y, p2, p3] = timers(&card);
        assert!(x.is_some() && x == y);
        assert_eq!((p2, p3), (None, None), "not on the connector");
        card.reset_card(false);
        assert_eq!(timers(&card), [None; 4], "empty again after a reset");
    }

    /// The paddle timers run in real time, so in fast mode PREAD counts
    /// further in the same time.
    #[test]
    fn pread_in_fast_mode() {
        let fast = pread(100, true) as i64;
        let expected = 100 * FAST_HZ / NORMAL_HZ;
        assert!((fast - expected).abs() <= 2, "{fast}, expected {expected}");
    }

    /// A trigger does not restart a timer that is still running.
    #[test]
    fn paddle_retrigger_while_running() {
        let mut card = PdsIIeCard::new();
        card.set_game_port(GamePort {
            paddles: [Some(255), None],
            buttons: [false; 2],
            keep_stick: false,
        });
        let mut s = card.cpu.bus.state.borrow_mut();
        s.trigger_paddles();
        let first = s.paddle[0];
        s.paddle[0] = first.map(|t| t / 2);
        s.trigger_paddles();
        assert_eq!(s.paddle[0], first.map(|t| t / 2));
        s.paddle[0] = Some(0);
        s.trigger_paddles();
        assert_eq!(s.paddle[0], first);
        // Nothing connected on paddle 1
        assert_eq!(s.paddle[1], None);
    }

    #[test]
    fn trapped_read_gets_the_answer() {
        let mut card = PdsIIeCard::new();
        // LDA $C05C (trapped option-panel speed read) / JMP $1003
        load_program(&mut card, 0x1000, &[0xAD, 0x5C, 0xC0, 0x4C, 0x03, 0x10]);
        run_program(&mut card, 0x1000);

        run(&mut card, 8);
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x21); // switch read
        assert_eq!(card.trap_addr(), 0xC05C);

        // Host: answer with the option-panel speed (bit 2 = fast).  The
        // $19 write itself completes the trapped read.
        card.host_write(0x19, 1, 0x04).unwrap();
        assert!(!card.suspended());
        for _ in 0..4 {
            card.run(16).unwrap();
        }
        // The LDA got the data-out value.
        assert_eq!(card.cpu.regs.c as u8, 0x04);
        assert_eq!(card.cpu.regs.pc, 0x1003);
    }

    /// The card traps bus cycles, not instructions (measured on a real card):
    /// INC traps for its read, its second read and its write, and uses the
    /// answer to the first read.
    #[test]
    fn rmw_traps_at_each_access() {
        let mut card = PdsIIeCard::new();
        // INC $C078 / JMP $1003
        load_program(&mut card, 0x1000, &[0xEE, 0x78, 0xC0, 0x4C, 0x03, 0x10]);
        run_program(&mut card, 0x1000);

        for answer in [0x41, 0x51] {
            run(&mut card, 12);
            assert_eq!((card.trap_code(), card.trap_addr()), (0x21, 0xC078));
            card.host_write(0x19, 1, answer).unwrap();
        }
        run(&mut card, 12);
        assert_eq!((card.trap_code(), card.trap_addr()), (0x20, 0xC078));
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x42);
        card.host_write(0x0C, 1, 0x00).unwrap();

        run(&mut card, 8);
        assert!(!card.suspended());
        assert_eq!(card.cpu.regs.pc, 0x1003);
    }

    /// The dummy read of an indexed store or INC is at the address itself if
    /// the index crosses no page (measured on a real card).
    #[test]
    fn indexed_dummy_reads_trap() {
        let read = (0x09, 0xC0F0);
        let write = (0x08, 0xC0F0);
        for (program, x, expected) in [
            ([0xFE, 0xF0, 0xC0], 0x00, vec![read, read, read, write]), // INC $C0F0,X
            ([0xDE, 0xF8, 0xBF], 0xF8, vec![read, read, write]),       // DEC $BFF8,X
            ([0x9D, 0xF0, 0xC0], 0x00, vec![read, write]),             // STA $C0F0,X
            ([0x9D, 0xF8, 0xBF], 0xF8, vec![write]),                   // STA $BFF8,X
            ([0xBD, 0xF0, 0xC0], 0x00, vec![read]),                    // LDA $C0F0,X
        ] {
            let mut card = PdsIIeCard::new();
            load_program(&mut card, 0x1000, &program);
            load_program(&mut card, 0x1003, &[0x4C, 0x03, 0x10]);
            run_program(&mut card, 0x1000);
            card.cpu.regs.x = x;
            let mut traps = vec![];
            for _ in 0..6 {
                run(&mut card, 12);
                if card.suspended() {
                    traps.push((card.trap_code(), card.trap_addr()));
                    card.host_write(0x19, 1, 0x41).unwrap();
                }
            }
            assert_eq!(traps, expected, "{program:02X?}");
        }
    }

    /// An instruction that stops in a trap takes no more cycles, and pushes
    /// nothing twice.
    #[test]
    fn instructions_do_their_side_effects_once() {
        let mut card = PdsIIeCard::new();
        // PHA / LDA $C0F0 / PHA / JMP $1005
        let program = [0x48, 0xAD, 0xF0, 0xC0, 0x48, 0x4C, 0x05, 0x10];
        load_program(&mut card, 0x1000, &program);
        run_program(&mut card, 0x1000);
        let cycles = card.cpu.cycles;
        run(&mut card, 12);
        assert_eq!(card.trap_addr(), 0xC0F0);
        // PHA, and the LDA up to its last cycle
        assert_eq!(card.cpu.cycles - cycles, 3 + 4);
        card.host_write(0x19, 1, 0x5A).unwrap();
        card.cpu.step().unwrap();
        assert_eq!(card.cpu.cycles - cycles, 3 + 4);
        assert_eq!(card.cpu.regs.c as u8, 0x5A);
        card.cpu.step().unwrap();
        assert_eq!(card.cpu.regs.s, 0x01FD);
        let s = card.cpu.bus.state.borrow();
        assert_eq!(s.ram[0x01FE], 0x5A);
    }

    #[test]
    fn mailbox_trap_carries_data_both_ways() {
        let mut card = PdsIIeCard::new();
        // LDA #$5A / STA $C07D (mailbox write) / LDA $C07D / JMP $1008
        load_program(
            &mut card,
            0x1000,
            &[
                0xA9, 0x5A, 0x8D, 0x7D, 0xC0, // LDA #$5A / STA $C07D
                0xAD, 0x7D, 0xC0, // LDA $C07D
                0x4C, 0x08, 0x10, // JMP $1008 (self-loop)
            ],
        );
        run_program(&mut card, 0x1000);

        // The STA $C07D traps: the written byte is the trap data.
        run(&mut card, 8);
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x20);
        assert_eq!(card.trap_addr(), 0xC07D);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x5A);
        card.host_write(0x0C, 1, 0x00).unwrap(); // ack

        // The LDA $C07D traps as a read; the host's $19 answer
        // completes it.
        run(&mut card, 6);
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x21);
        card.host_write(0x19, 1, 0x5A).unwrap();
        run(&mut card, 6);
        assert_eq!(card.cpu.regs.c as u8, 0x5A);
        assert_eq!(card.cpu.regs.pc, 0x1008);
    }

    #[test]
    fn firmware_is_write_protected() {
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x3FFC, &[0x62, 0xFA]).unwrap(); // reset vector $FA62

        // After reset the LC window reads the ROM image (empty here).
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[FW_MAIN + 0x1000], 0x00);
            assert_eq!(s.ram[MAIN_RAM + 0xD000], 0x00);
        }

        // LDA #$55 / STA $D000 (no LC write enabled) / JMP $0805.
        load_program(
            &mut card,
            0x0800,
            &[0xA9, 0x55, 0x8D, 0x00, 0xD0, 0x4C, 0x05, 0x08],
        );
        run_program(&mut card, 0x0800);
        run(&mut card, 8);
        {
            let s = card.cpu.bus.state.borrow();
            // The write went nowhere: the LC RAM is untouched.
            assert_eq!(s.ram[MAIN_RAM + 0xD000], 0x00);
        }

        // The IIe prewrite rule: after two reads of an odd switch in a
        // row, STA $D000 lands in the LC RAM (bank 1, main $D000).
        load_program(
            &mut card,
            0x0800,
            &[
                0xAD, 0x8B, 0xC0, // LDA $C08B
                0xAD, 0x8B, 0xC0, // LDA $C08B
                0xA9, 0x55, 0x8D, 0x00, 0xD0, // LDA #$55 / STA $D000
                0x4C, 0x0B, 0x08, // JMP $080B
            ],
        );
        card.cpu.reset_pc(0x0800);
        run(&mut card, 20);
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[MAIN_RAM + 0xD000], 0x55);
            // The ROM image is untouched.
            assert_eq!(s.ram[FW_MAIN + 0x1000], 0x00);
        }
    }

    #[test]
    fn held_in_reset_until_released() {
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x3FFC, &[0x62, 0x7A]).unwrap(); // main, $FFFC

        // Stopped (bit 7 clear): nothing executes.
        let cycles = card.cpu.cycles;
        for _ in 0..10 {
            card.run(16).unwrap();
        }
        assert_eq!(card.cpu.cycles, cycles);

        // The $20 bit 7 0→1 edge boots the CPU at the reset vector of
        // ROM image 0.
        hw16(&mut card, 0x20, 0x0800);
        card.host_write(0x0C, 1, 0).unwrap();
        hw16(&mut card, 0x20, 0x8800);
        card.run(16).unwrap();
        assert_eq!(card.cpu.regs.pc, 0x7A62);
        assert!(card.cpu.cycles > 0);

        // Clearing bit 7 stops it again.
        hw16(&mut card, 0x20, 0x0800);
        let cycles = card.cpu.cycles;
        for _ in 0..10 {
            card.run(16).unwrap();
        }
        assert_eq!(card.cpu.cycles, cycles);
    }

    /// Replays IIe Startup's load sequence: the RAM test as
    /// word fills + per-lane byte readbacks in both Slinky halves, the
    /// upper-half ROM images with their vectors, the boot program in
    /// plain main RAM, and the $20 bit 7 edge booting into a trap.
    #[test]
    fn replays_the_boot_sequence_and_traps() {
        let mut card = PdsIIeCard::new();

        // RAM test, upper half first ($0D bit 3 = 1): 64K word writes
        // of $FFFF, then 64K byte reads per lane.
        card.host_write(0x0D, 1, 0x08).unwrap();
        hw16(&mut card, 0x1C, 0x0000);
        for _ in 0..0x10000 {
            card.host_write(0x10, 2, 0xFFFF).unwrap();
        }
        hw16(&mut card, 0x1C, 0x0000);
        for _ in 0..0x10000 {
            assert_eq!(card.host_read(0x10, 1).unwrap(), 0xFF);
        }
        hw16(&mut card, 0x1C, 0x0000);
        for _ in 0..0x10000 {
            assert_eq!(card.host_read(0x11, 1).unwrap(), 0xFF);
        }
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[FW_MAIN], 0xFF);
            assert_eq!(s.ram[UPPER_AUX], 0xFF);
            assert_eq!(s.ram[MAIN_RAM], 0x00); // lower half untouched
        }

        // Lower half ($0D bit 3 = 0), same test with $0000.
        card.host_write(0x0D, 1, 0x00).unwrap();
        hw16(&mut card, 0x1C, 0x0000);
        for _ in 0..0x10000 {
            card.host_write(0x10, 2, 0x0000).unwrap();
        }
        hw16(&mut card, 0x1C, 0x0000);
        for _ in 0..0x10000 {
            assert_eq!(card.host_read(0x10, 1).unwrap(), 0x00);
        }
        hw16(&mut card, 0x1C, 0x0000);
        for _ in 0..0x10000 {
            assert_eq!(card.host_read(0x11, 1).unwrap(), 0x00);
        }

        // The upper-half ROM images: vectors at image 0 $3FFA and image
        // 1 $7FFA (NMI $D000, RESET $2000, IRQ $2003), the NMI handler
        // at image 1 $5000.
        card.host_write(0x0D, 1, 0x08).unwrap();
        for (addr, bytes) in [
            (0x3FFA, &[0x00, 0xD0, 0x00, 0x20, 0x03, 0x20][..]),
            (0x7FFA, &[0x00, 0xD0, 0x00, 0x20, 0x03, 0x20][..]),
            (0x5000, &[0xA9, 0x02, 0x8D, 0x7D, 0xC0, 0x40][..]),
        ] {
            hw16(&mut card, 0x1C, addr);
            for b in bytes {
                card.host_write(0x10, 1, *b as u32).unwrap();
            }
        }

        // The boot program in plain main RAM at $2000: LDA #$01 /
        // STA $0400 (display store, trapped) / JMP $2005.
        card.host_write(0x0D, 1, 0x00).unwrap();
        hw16(&mut card, 0x1C, 0x2000);
        for b in [0xA9, 0x01, 0x8D, 0x00, 0x04, 0x4C, 0x05, 0x20] {
            card.host_write(0x10, 1, b as u32).unwrap();
        }
        // Patch the main ROM's reset vector (CPU $FFFC ← slinky
        // $3FFC; the RESET vector fetch reads the main bank).
        card.host_write(0x0D, 1, 0x08).unwrap();
        hw16(&mut card, 0x1C, 0x3FFC);
        card.host_write(0x10, 1, 0x00).unwrap();
        card.host_write(0x10, 1, 0x20).unwrap();
        card.host_write(0x0D, 1, 0x00).unwrap();

        // The $20 bit 7 edge (bit 3 set) boots: reset from the main
        // image's $FFFC → $2000; $21 = 0x20 so the text store traps.
        hw16(&mut card, 0x20, 0x8800);
        card.host_write(0x21, 1, 0x20).unwrap();
        run(&mut card, 12);
        assert!(card.suspended());
        assert_eq!(card.trap_code(), 0x02); // display store (text p1, main)
        assert_eq!(card.trap_addr(), 0x0400);
        // Ack through $0C: the CPU resumes past the trapped write.
        card.host_write(0x0C, 1, 0x00).unwrap();
        assert!(!card.suspended());
        card.run(16).unwrap();
        assert_eq!(card.cpu.regs.pc, 0x2005);
    }

    #[test]
    fn alt_firmware_bank_switch() {
        // $C029 switches to the alternate bank: D1 (c02b bit 3 clear)
        // or D2 (set).  The D1/D2 banks hold only the interrupt
        // receivers, INTCX, PFI and the vectors.
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x6000, &[0xAB]).unwrap(); // D1's $E000
        card.load_firmware(0xA000, &[0x77]).unwrap(); // D2's $E000

        // LDA $C029 / LDA $E000 (D1) / LDA #$08 / STA $C02B / LDA
        // $C029 / LDA $E000 (D2) / JMP $1010
        load_program(
            &mut card,
            0x1000,
            &[
                0xAD, 0x29, 0xC0, 0xAD, 0x00, 0xE0, // D1 → 0xAB
                0xA9, 0x08, 0x8D, 0x2B, 0xC0, // select D2
                0xAD, 0x29, 0xC0, 0xAD, 0x00, 0xE0, // D2 → 0x77
                0x4C, 0x11, 0x10,
            ],
        );
        run_program(&mut card, 0x1000);
        run(&mut card, 8);
        assert_eq!(card.cpu.regs.c as u8, 0x77);
        assert_eq!(card.cpu.regs.pc, 0x1011);

        // $C028 switches back to the main ROM.
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x3FFC, &[0xCD, 0xEF]).unwrap(); // main, $FFFC
        load_program(
            &mut card,
            0x1000,
            &[0xAD, 0x28, 0xC0, 0xAD, 0xFC, 0xFF, 0x4C, 0x06, 0x10],
        );
        run_program(&mut card, 0x1000);
        run(&mut card, 8);
        assert_eq!(card.cpu.regs.c as u8, 0xCD);
    }

    #[test]
    fn host_call_raises_nmi() {
        // D1's NMI vector ($FFFA) points at its receiver at $D000:
        // LDA #$55 / JMP $D002.
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x7FFA, &[0x00, 0xD0]).unwrap();
        card.load_firmware(0x5000, &[0xA9, 0x55, 0x4C, 0x02, 0xD0])
            .unwrap();

        // A $02 read as an operand or as data is not a host call:
        // LDA #$02 / LDA $0900 (holding $02) / JMP $0805.
        load_program(
            &mut card,
            0x0800,
            &[0xA9, 0x02, 0xAD, 0x00, 0x09, 0x4C, 0x05, 0x08],
        );
        load_program(&mut card, 0x0900, &[0x02]);
        run_program(&mut card, 0x0800);
        run(&mut card, 8);
        assert_eq!(card.cpu.regs.c as u8, 0x02);
        assert_eq!(card.cpu.regs.pc, 0x0805);

        // `02 42` / JMP $0802: the NMI is taken after the 2-byte NOP,
        // with the return address $0802 on the stack.
        load_program(&mut card, 0x0800, &[0x02, 0x42, 0x4C, 0x02, 0x08]);
        run_program(&mut card, 0x0800);
        run(&mut card, 8);
        assert_eq!(card.cpu.regs.c as u8, 0x55);
        assert_eq!(card.cpu.regs.pc, 0xD002);
        let s = card.cpu.bus.state.borrow();
        assert_eq!(s.ram[MAIN_RAM + 0x01FF], 0x08);
        assert_eq!(s.ram[MAIN_RAM + 0x01FE], 0x02);
        assert!(!s.nmi);
    }

    /// What `$C800` shows, and the codes of the `$CFFF` traps (measured on a
    /// real card).
    #[test]
    fn c8_space_as_on_a_real_card() {
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x0800, &[0x13]).unwrap();
        for slot in 0..=7 {
            let image = [0x50 + slot as u8];
            card.load_firmware(0xC000 + slot * 0x800, &image).unwrap();
        }
        let mut s = card.cpu.bus.state.borrow_mut();
        s.host.ctrl2 = 0x88;

        s.write(0xC006, 0);
        s.write(0xC00B, 0);
        let cfff = |s: &mut BusState, write: bool| {
            if write {
                s.write(0xCFFF, 0);
            } else {
                s.read(0xCFFF);
            }
            s.trap.take().unwrap().code
        };
        assert_eq!(cfff(&mut s, false), 0x11);
        assert_eq!(s.read(0xC800), 0x50); // "slot 0"
        s.read(0xC1A0);
        assert_eq!(s.read(0xC800), 0x51);
        s.read(0xC4A0);
        assert_eq!(s.read(0xC800), 0x54);
        s.read(0xC3A0);
        assert_eq!(s.read(0xC800), 0x53);
        assert_eq!(cfff(&mut s, true), 0x1C);
        assert_eq!(s.read(0xC800), 0x53);
        s.write(0xC4A0, 0);
        assert_eq!(s.read(0xC800), 0x54);

        // The internal firmware, from $C3xx to $CFFF
        s.write(0xC00A, 0);
        s.read(0xC3A0);
        assert_eq!(s.read(0xC800), 0x13);
        s.read(0xC4A0);
        assert_eq!(s.read(0xC800), 0x13);
        s.write(0xC00B, 0);
        assert_eq!(s.read(0xC800), 0x13);
        assert_eq!(cfff(&mut s, true), 0x12);
        assert_eq!(s.read(0xC800), 0x54);

        // And with INTCXROM, where the slots' pages select nothing
        s.read(0xC6A0);
        s.write(0xC007, 0);
        assert_eq!(s.read(0xC800), 0x13);
        s.read(0xC2A0);
        s.write(0xC006, 0);
        assert_eq!(s.read(0xC800), 0x56);
        assert_eq!(cfff(&mut s, false), 0x17);
    }

    /// Where the 65C02's stores land (measured on a real card).
    #[test]
    fn stores_land_as_on_a_real_card() {
        const ALTZP: u16 = 0xC009;
        const RAMWRT: u16 = 0xC005;
        const STORE80: u16 = 0xC001;
        const PAGE2: u16 = 0xC055;
        const INTCX: u16 = 0xC007;
        const ALT_FW: u16 = 0xC029;
        const LC2: u16 = 0xC083;
        const LC1: u16 = 0xC08B;
        /// The store, the switches written before it, the language card switch
        /// read twice before it; where it lands with $0D = 0, 4 and $10
        type Case<'a> = (u16, &'a [u16], Option<u16>, [Option<usize>; 3]);
        let lc_aux = [ALTZP];
        #[rustfmt::skip]
        let cases: &[Case] = &[
            (0x0080, &[], None, [Some(0x0_0080); 3]),
            (0x0080, &[ALTZP], None, [Some(0x1_0080), Some(0x3_0080), Some(0x1_0080)]),
            (0x0180, &[ALTZP], None, [Some(0x1_0180), Some(0x3_0180), Some(0x1_0180)]),
            (0x0300, &[], None, [Some(0x0_0300); 3]),
            (0x0300, &[RAMWRT], None, [Some(0x1_0300), Some(0x3_0300), Some(0x1_0300)]),
            (0x0410, &[STORE80, PAGE2], None, [Some(0x1_0410), Some(0x3_0410), Some(0x1_0410)]),
            (0xD010, &[], Some(LC2), [Some(0x0_C010); 3]),
            (0xD010, &[], Some(LC1), [Some(0x0_D010); 3]),
            (0xE010, &[], Some(LC2), [Some(0x0_E010); 3]),
            (0xD010, &lc_aux, Some(LC2), [Some(0x1_C010), Some(0x3_C010), Some(0x1_C010)]),
            (0xD010, &lc_aux, Some(LC1), [Some(0x1_D010), Some(0x3_D010), Some(0x1_D010)]),
            (0xE010, &lc_aux, Some(LC1), [Some(0x1_E010), Some(0x3_E010), Some(0x1_E010)]),
            (0xD110, &[], None, [None, None, Some(0x2_1110)]),
            (0xD110, &[ALT_FW], None, [None, None, Some(0x2_5110)]),
            (0xC110, &[], None, [None, None, Some(0x2_C110)]),
            (0xC110, &[INTCX], None, [None, None, Some(0x2_0110)]),
            (0xC810, &[0xC4A0], None, [None, None, Some(0x2_E010)]),
            (0xC810, &[INTCX], None, [None, None, Some(0x2_0810)]),
            // $C083 only once, and written
            (0xD010, &[LC2, LC2], None, [None, None, Some(0x2_1010)]),
        ];
        for &(addr, switches, lc, expected) in cases {
            for (ctrl, expected) in [0x00, 0x04, 0x10].into_iter().zip(expected) {
                // $C02B bits 4 to 7 change nothing
                for c02b in [0x00, 0xF0] {
                    let card = PdsIIeCard::new();
                    let mut s = card.cpu.bus.state.borrow_mut();
                    s.host.ctrl2 = 0x88;
                    s.write(0xC02B, c02b);
                    for &switch in switches {
                        s.write(switch, 0);
                    }
                    if let Some(lc) = lc {
                        s.read(lc);
                        s.read(lc);
                    }
                    s.host.ctrl = ctrl;
                    s.write(addr, 0x5A);
                    let landed = s.ram.iter().position(|&b| b == 0x5A);
                    assert_eq!(landed, expected, "{addr:04X} {switches:04X?} {ctrl:02X}");
                }
            }
        }
    }

    /// While the motor bit or the motor switch is on, display stores don't stop
    /// the 65C02.  The bit makes the card record one until the host reads its
    /// address (measured on a real card).
    #[test]
    fn display_stores_with_the_motor_on() {
        for (ctrl2, motor_on, code) in [(0x98, false, 0x03), (0x98, true, 0x03), (0x88, true, 0)] {
            let mut card = PdsIIeCard::new();
            // Three stores, $10 to $0400, $11 to $0405 and $12 to $0810,
            // then $77 to $C07D
            #[rustfmt::skip]
            let program = [
                0xA9, 0x10, 0x8D, 0x00, 0x04,
                0xA9, 0x11, 0x8D, 0x05, 0x04,
                0xA9, 0x12, 0x8D, 0x10, 0x08,
                0xA9, 0x77, 0x8D, 0x7D, 0xC0,
            ];
            load_program(&mut card, 0x1000, &program);
            run_program(&mut card, 0x1000);
            hw16(&mut card, 0x20, ctrl2 << 8 | 0xFC);
            card.cpu.bus.state.borrow_mut().motor_on = motor_on;
            run(&mut card, 40);

            assert!(card.suspended());
            if code != 0 {
                // The first store; the next two are lost
                assert_eq!((card.trap_code(), card.trap_addr()), (code, 0x0400));
                assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x10);
                card.host_read(0x04, 2).unwrap();
            }
            assert_eq!((card.trap_code(), card.trap_addr()), (0x20, 0xC07D));
            assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x77);
            card.host_write(0x0C, 1, 0).unwrap();
            assert!(!card.suspended());
            let s = card.cpu.bus.state.borrow();
            assert_eq!(
                [s.ram[0x0400], s.ram[0x0405], s.ram[0x0810]],
                [0x10, 0x11, 0x12]
            );
        }
    }

    /// Until the RTI, an NMI handler has the pages `$D0` and `$FF` of the
    /// alternate firmware over the bank in place, whatever it does with
    /// `$C028` and `$C029` (measured on a real card).
    #[test]
    fn nmi_shows_two_pages_of_the_alternate_firmware() {
        let mut card = PdsIIeCard::new();
        for (bank, id) in [(0x0000, 0x11), (0x4000, 0x22), (0x8000, 0x33)] {
            for page in (0x1000..0x4000).step_by(0x100) {
                card.load_firmware(bank + page, &[id]).unwrap();
            }
        }
        let expect = |card: &PdsIIeCard, pages: u8, rest: u8| {
            let s = card.cpu.bus.state.borrow();
            for addr in (0xD000..=0xFF00).step_by(0x100) {
                let id = if matches!(addr, 0xD000 | 0xFF00) {
                    pages
                } else {
                    rest
                };
                assert_eq!(s.rom_read(addr), id, "{addr:04X}");
            }
        };

        for (c02b, alt) in [(0x00, 0x22), (0x08, 0x33)] {
            card.cpu.bus.write(0xC02B, c02b);
            card.cpu.bus.nmi_taken();
            expect(&card, alt, 0x11);
            card.cpu.bus.write(0xC028, 0x80);
            expect(&card, alt, 0x11);
            card.cpu.bus.rti();
            expect(&card, 0x11, 0x11);

            card.cpu.bus.nmi_taken();
            card.cpu.bus.write(0xC029, 0x00);
            expect(&card, alt, alt);
            card.cpu.bus.rti();
            expect(&card, alt, alt);
            card.cpu.bus.write(0xC028, 0x00);

            // The same with reads from the language card, which is empty
            card.cpu.bus.write(0xC080, 0x00);
            expect(&card, 0x00, 0x00);
            card.cpu.bus.nmi_taken();
            expect(&card, alt, 0x00);
            card.cpu.bus.rti();
            expect(&card, 0x00, 0x00);
            card.cpu.bus.write(0xC082, 0x00);
        }
    }

    /// An IRQ and a BRK take the vector of the bank in place.
    #[test]
    fn irq_and_brk_stay_in_the_bank_in_place() {
        // CLI / NOP / NOP / JMP $1003, and BRK
        for program in [&[0x58, 0xEA, 0xEA, 0x4C, 0x03, 0x10][..], &[0x00, 0x00][..]] {
            for (switch, handler) in [(0xC028, 0x2000), (0xC029, 0x3000)] {
                let mut card = PdsIIeCard::new();
                card.load_firmware(0x3FFE, &[0x00, 0x20]).unwrap();
                card.load_firmware(0x7FFE, &[0x00, 0x30]).unwrap();
                for handler in [0x2000, 0x3000] {
                    load_program(
                        &mut card,
                        handler,
                        &[0x4C, handler as u8, (handler >> 8) as u8],
                    );
                }
                load_program(&mut card, 0x1000, program);
                run_program(&mut card, 0x1000);
                card.cpu.bus.write(switch, 0x00);
                card.host_write(0x20, 1, 0xA8).unwrap();
                run(&mut card, 20);
                assert_eq!(card.cpu.regs.pc, handler);
            }
        }
    }

    /// The 65C02 looks at the IRQ line before the last cycle of an
    /// instruction.  One that comes while that cycle is stopped in a trap waits
    /// for the next instruction (measured on a real card).
    #[test]
    fn irq_in_a_trap_waits_for_one_instruction() {
        let mut card = PdsIIeCard::new();
        card.load_firmware(0x3FFE, &[0x00, 0x20]).unwrap();
        load_program(&mut card, 0x2000, &[0x4C, 0x00, 0x20]);
        // CLI / STA $C07D / NOP / NOP / JMP $1006
        let program = [0x58, 0x8D, 0x7D, 0xC0, 0xEA, 0xEA, 0x4C, 0x06, 0x10];
        load_program(&mut card, 0x1000, &program);
        run_program(&mut card, 0x1000);
        wait_trap(&mut card);
        card.host_write(0x20, 1, 0xA8).unwrap();
        card.host_write(0x0C, 1, 0x00).unwrap();
        run(&mut card, 20);
        assert_eq!(card.cpu.regs.pc, 0x2000);
        let s = card.cpu.bus.state.borrow();
        assert_eq!(s.ram[0x01FE..=0x01FF], [0x05, 0x10]);
    }

    #[test]
    fn screen_holes_do_not_trap() {
        let mut card = PdsIIeCard::new();
        // LDA #$41 / STA $0478 (screen hole) / JMP $1008 (self-loop)
        load_program(
            &mut card,
            0x1000,
            &[
                0xA9, 0x41, 0x8D, 0x78, 0x04, 0x4C, 0x08, 0x10, 0x4C, 0x08, 0x10,
            ],
        );
        run_program(&mut card, 0x1000);
        for _ in 0..8 {
            card.run(16).unwrap();
        }
        assert!(!card.suspended());
        assert_eq!(card.cpu.regs.pc, 0x1008);
    }

    /// The Slot Manager's way through the declaration ROM: from the format
    /// block at the top of the slot to the directory, and to each resource.
    #[test]
    fn declaration_rom_layout() {
        let long = |addr| PdsIIeCard::decl_rom_read(addr, 4);
        // The address that an entry or the directory's offset points to
        let target = |addr: u32| addr.wrapping_add_signed((long(addr) << 8) as i32 >> 8);
        // The entry of a list with this ID
        let entry = |list: u32, id: u32| {
            (list..)
                .step_by(4)
                .take_while(|a| long(*a) >> 24 != 0xFF)
                .find(|a| long(*a) >> 24 == id)
                .unwrap()
        };
        let name = |resource| {
            let start = target(entry(resource, 2)) as usize % DECL_ROM.len();
            let end = DECL_ROM[start..].iter().position(|b| *b == 0).unwrap();
            std::str::from_utf8(&DECL_ROM[start..start + end]).unwrap()
        };

        assert_eq!(long(0xFEFF_FFFA), 0x5A93_2BC7);
        assert_eq!(PdsIIeCard::decl_rom_read(0xFEFF_FFFF, 1), 0x0F);
        let directory = target(0xFEFF_FFEC);
        assert_eq!(directory, 0xFEFF_FF80);

        let board = target(entry(directory, 0x01));
        assert_eq!(long(target(entry(board, 1))), 0x0001_0000);
        assert_eq!(name(board), "Apple IIe Emulator");
        assert_eq!(long(entry(board, 0x20)), 0x2000_002F);

        let card = target(entry(directory, 0x80));
        assert_eq!(long(target(entry(card, 1))), 0x000A_0015);
        assert_eq!(long(target(entry(card, 1)) + 4), 0x0001_0001);
        assert_eq!(name(card), "CPU_AppleII_AppleIIe_DblExp");
    }

    #[test]
    fn motor_switches_trap_with_their_codes() {
        let mut card = PdsIIeCard::new();
        // LDA #$01 / STA $C0E9 (motor on) / LDA $C0E9 / STA $C0E8 /
        // JMP $100B (self-loop)
        load_program(
            &mut card,
            0x1000,
            &[
                0xA9, 0x01, 0x8D, 0xE9, 0xC0, // motor on → $38
                0xAD, 0xE9, 0xC0, // read → $38
                0x8D, 0xE8, 0xC0, // motor off → $28
                0x4C, 0x0B, 0x10, // JMP $100B (self-loop)
            ],
        );
        run_program(&mut card, 0x1000);

        for code in [0x38, 0x38, 0x28] {
            wait_trap(&mut card);
            assert_eq!(card.trap_code(), code);
            card.host_write(0x0C, 1, 0x00).unwrap();
        }
        run(&mut card, 8);
        assert_eq!(card.cpu.regs.pc, 0x100B);
        {
            let s = card.cpu.bus.state.borrow();
            assert!(!s.motor_on);
        }
    }

    /// Runs the 65C02 until it traps (or panics after a while).
    fn wait_trap(card: &mut PdsIIeCard) {
        for _ in 0..100_000 {
            if card.suspended() {
                return;
            }
            card.run(16).unwrap();
        }
        panic!("the 65C02 never trapped");
    }

    /// The ROM's internal-firmware thunk at `$FBB4` (`BIT $C015 /
    /// PHP / STA $C007 / JMP $C100`): with SLOTCXROM selected (the
    /// reset default) a direct `JSR $C100` runs the slot-1 ROM, and
    /// the thunk's `STA $C007` then makes the same address run the
    /// internal ROM.  The self-test can't catch the polarity — only
    /// the thunk can.
    #[test]
    fn fbb4_thunk_selects_slot_then_internal_rom() {
        let mut card = PdsIIeCard::new();
        // The thunk at CPU $FBB4 (main fw $3BB4).
        card.load_firmware(
            0x3BB4,
            &[0x2C, 0x15, 0xC0, 0x48, 0x8D, 0x07, 0xC0, 0x4C, 0x00, 0xC1],
        )
        .unwrap();
        // The internal ROM's $C100 dispatcher: PLA (the thunk's
        // PHP'd flags) / LDA #$55 / RTS.
        card.load_firmware(0x0100, &[0x68, 0xA9, 0x55, 0x60])
            .unwrap();
        // The slot-1 ROM: LDA #$33 / RTS.
        card.load_firmware(0xC100, &[0xA9, 0x33, 0x60]).unwrap();

        // STA $C006 (slot ROMs — the reset default) / JSR $C100 /
        // STA $C07D / JSR $FBB4 (thunk → internal) / STA $C07D /
        // LDA $C015 / STA $C07D / JMP $2017.
        load_program(
            &mut card,
            0x2000,
            &[
                0xA9, 0x00, 0x8D, 0x06, 0xC0, // slot ROMs
                0x20, 0x00, 0xC1, // JSR $C100 → slot ROM → A = $33
                0x8D, 0x7D, 0xC0, // mailbox $33
                0x20, 0xB4, 0xFB, // thunk → internal → A = $55
                0x8D, 0x7D, 0xC0, // mailbox $55
                0xAD, 0x15, 0xC0, // $C015: bit 7 = internal now
                0x8D, 0x7D, 0xC0, // mailbox $80
                0x4C, 0x17, 0x20,
            ],
        );
        run_program(&mut card, 0x2000);

        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x33); // slot ROM ran
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x55); // internal ran
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x80); // $C015 bit 7
        card.host_write(0x0C, 1, 0x00).unwrap();
    }

    /// The `$02` call's receiver reads its `nn` operand from the call
    /// site, which lives in the main ROM — so the interrupt-time
    /// alternate-bank routing must NOT cover the call site.  A minimal
    /// receiver reproduces the D1 receiver's stack arithmetic: the
    /// operand ends up in the `$C07D` trap's data.
    #[test]
    fn service_call_operand_comes_from_the_main_bank() {
        let mut card = PdsIIeCard::new();

        // Vectors in D1 (NMI $D000) and main (RESET unused).
        card.host_write(0x0D, 1, 0x08).unwrap();
        hw16(&mut card, 0x1C, 0x7FFA);
        for b in [0x00, 0xD0, 0x00, 0x00, 0x00, 0x00] {
            card.host_write(0x10, 1, b as u32).unwrap();
        }
        // The minimal receiver at D1 $D000: TSX / INX / INX /
        // LDA $0100,X / SEC / SBC #1 / STA $00 / LDA $0101,X /
        // SBC #0 / STA $01 / LDA ($00) / STA $C07D / RTI.
        hw16(&mut card, 0x1C, 0x5000);
        for b in [
            0xBA, 0xE8, 0xE8, 0xBD, 0x00, 0x01, 0x38, 0xE9, 0x01, 0x85, 0x00, 0xBD, 0x01, 0x01,
            0xE9, 0x00, 0x85, 0x01, 0xB2, 0x00, 0x8D, 0x7D, 0xC0, 0x40,
        ] {
            card.host_write(0x10, 1, b as u32).unwrap();
        }
        // The call site in the main ROM at CPU $F000 (fw $3000; the
        // real call sites are at $FAB4/$FAC0 — `$C100` would be
        // slot-ROM territory since SLOTCXROM is the reset default):
        // `02 7F` (the $02 call with nn = $7F) then RTS.
        hw16(&mut card, 0x1C, 0x3000);
        for b in [0x02, 0x7F, 0x60] {
            card.host_write(0x10, 1, b as u32).unwrap();
        }
        card.host_write(0x0D, 1, 0x00).unwrap();

        // Boot with bit 3 set and jump straight to the call site.
        hw16(&mut card, 0x20, 0x8800);
        card.cpu.reset_pc(0xF000);
        wait_trap(&mut card);
        // The operand must be $7F from the main bank (D1's $F001 is
        // empty, so a wrong routing would give 0).
        assert_eq!(card.trap_code(), 0x20);
        assert_eq!(card.trap_addr(), 0xC07D);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x7F);
    }

    /// The IIe Startup self-test (`Conf` 1000/1001), replayed in Rust.
    ///
    /// Apple's own acceptance test of the Gemini runs a 65C02 shim step
    /// by step and checks the exact trap code, address or data for each
    /// access.  The shim itself is Apple's code, so it is deliberately
    /// **not** shipped or loaded here; instead this test reproduces its
    /// *behaviour* with hand-assembled micro-programs that make the
    /// same accesses, and the host side checks the same trap code,
    /// address and data per step.
    #[test]
    fn replays_the_iie_selftest() {
        let mut card = PdsIIeCard::new();

        // Step 1: $0D=0, $20=$0802, read $04, ack; RAM-test both
        // Slinky halves (the upper half first, then the lower).
        card.host_write(0x0D, 1, 0x00).unwrap();
        hw16(&mut card, 0x20, 0x0802);
        card.host_read(0x04, 2).unwrap();
        card.host_write(0x0C, 1, 0x00).unwrap();
        for ctrl in [0x08, 0x00] {
            card.host_write(0x0D, 1, ctrl).unwrap();
            hw16(&mut card, 0x1C, 0x0000);
            for _ in 0..0x8000 {
                card.host_write(0x10, 2, 0xFFFF).unwrap();
            }
            hw16(&mut card, 0x1C, 0x0000);
            for _ in 0..0x8000 {
                assert_eq!(card.host_read(0x10, 1).unwrap(), 0xFF);
            }
            hw16(&mut card, 0x1C, 0x0000);
            for _ in 0..0x8000 {
                assert_eq!(card.host_read(0x11, 1).unwrap(), 0xFF);
            }
            hw16(&mut card, 0x1C, 0x0000);
            for _ in 0..0x8000 {
                card.host_write(0x10, 2, 0x0000).unwrap();
            }
            hw16(&mut card, 0x1C, 0x0000);
            for _ in 0..0x8000 {
                assert_eq!(card.host_read(0x10, 1).unwrap(), 0x00);
            }
            hw16(&mut card, 0x1C, 0x0000);
            for _ in 0..0x8000 {
                assert_eq!(card.host_read(0x11, 1).unwrap(), 0x00);
            }
        }

        // Step 2: the vectors (NMI $D000, RESET $2000, IRQ $2003) in
        // BOTH the main ROM (slinky $3FFA — the RESET fetch reads the
        // main bank) and D1 (slinky $7FFA — the NMI/IRQ fetches read
        // the alternate bank), and the NMI handler at D1 $5000.
        card.host_write(0x0D, 1, 0x08).unwrap();
        for addr in [0x3FFA, 0x7FFA] {
            hw16(&mut card, 0x1C, addr);
            for b in [0x00, 0xD0, 0x00, 0x20, 0x03, 0x20] {
                card.host_write(0x10, 1, b as u32).unwrap();
            }
        }
        hw16(&mut card, 0x1C, 0x5000);
        for b in [0xA9, 0x02, 0x8D, 0x7D, 0xC0, 0x40] {
            card.host_write(0x10, 1, b as u32).unwrap();
        }
        card.host_write(0x0D, 1, 0x00).unwrap();

        // Step 3: $21=$FC, $20=$80 — acks up to the reset vector fetch at
        // $FFFC; $20=$88 + ack boots the CPU at $2000.
        card.host_write(0x21, 1, 0xFC).unwrap();
        card.host_write(0x20, 1, 0x80).unwrap();
        wait_trap(&mut card);
        while card.trap_addr() != 0xFFFC {
            card.host_write(0x0C, 1, 0x00).unwrap();
            wait_trap(&mut card);
        }
        card.host_write(0x20, 1, 0x88).unwrap();
        card.host_write(0x0C, 1, 0x00).unwrap();
        card.cpu.step().unwrap();
        assert_eq!(card.cpu.regs.pc, 0x2000);

        // Step 4: with $0D=3 the mailbox traps carry the code bits 7:6 —
        // LDA $C07D traps $E1 (answered with $19) and STA $C07D traps
        // $E0 with the answer as its data.
        card.host_write(0x0D, 1, 0x03).unwrap();
        load_program(
            &mut card,
            0x2000,
            &[0xAD, 0x7D, 0xC0, 0x8D, 0x7D, 0xC0, 0x4C, 0x06, 0x20],
        );
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0xE1);
        assert_eq!(card.trap_addr(), 0xC07D);
        card.host_write(0x19, 1, 0x5A).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0xE0);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x5A);
        card.host_write(0x0C, 1, 0x00).unwrap();

        // Step 5: the eight display stores — aux first (codes $0A/$2A/
        // $0C/$2C), then main ($02/$22/$04/$24); both banks hold $41.
        card.host_write(0x0D, 1, 0x00).unwrap();
        load_program(
            &mut card,
            0x2000,
            &[
                0xA9, 0x41, 0x8D, 0x05, 0xC0, 0x8D, 0x00, 0x04, 0x8D, 0x00, 0x08, 0x8D, 0x00, 0x20,
                0x8D, 0x00, 0x40, 0x8D, 0x04, 0xC0, 0x8D, 0x00, 0x04, 0x8D, 0x00, 0x08, 0x8D, 0x00,
                0x20, 0x8D, 0x00, 0x40, 0x4C, 0x20, 0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        for code in [0x0A, 0x2A, 0x0C, 0x2C, 0x02, 0x22, 0x04, 0x24] {
            wait_trap(&mut card);
            assert_eq!(card.trap_code(), code);
            card.host_write(0x0C, 1, 0x00).unwrap();
        }
        // One word cycle moves both lanes at the same address.
        hw16(&mut card, 0x1C, 0x0400);
        assert_eq!(card.host_read(0x10, 2).unwrap(), 0x4141);

        // Step 6: motor on — STA/LDA $C0E9 trap $38/$38; the read's
        // answer comes back through $19 (here via the mailbox).
        load_program(
            &mut card,
            0x2000,
            &[
                0x8D, 0xE9, 0xC0, 0xAD, 0xE9, 0xC0, 0x8D, 0x7D, 0xC0, 0x4C, 0x09, 0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x38);
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x38);
        card.host_write(0x19, 1, 0x42).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x42);
        card.host_write(0x0C, 1, 0x00).unwrap();

        // Step 7: $20 bit 4 set (the driver's motor bit, a byte write
        // to $20 — $21 stays $FC): the same display stores, with a store to
        // $C07D after each, now give the odd codes and don't stop the 65C02.
        // $C07D does, behind the recorded store.
        card.host_write(0x20, 1, 0x98).unwrap();
        for (switch, codes) in [
            (0x05, [0x0B, 0x2B, 0x0D, 0x2D]),
            (0x04, [0x03, 0x23, 0x05, 0x25]),
        ] {
            let mut program = vec![0xA9, 0x41, 0x8D, switch, 0xC0];
            for page in [0x04, 0x08, 0x20, 0x40] {
                program.extend([0x8D, 0x00, page, 0x8D, 0x7D, 0xC0]);
            }
            load_program(&mut card, 0x6000, &program);
            card.cpu.reset_pc(0x6000);
            for code in codes {
                wait_trap(&mut card);
                assert_eq!(card.trap_code(), code);
                card.host_read(0x04, 2).unwrap();
                assert_eq!((card.trap_code(), card.trap_addr()), (0x20, 0xC07D));
                card.host_write(0x0C, 1, 0x00).unwrap();
                assert!(!card.suspended());
            }
        }

        // Step 8: motor off — STA/LDA $C0E8 trap $28/$28, then the host
        // clears $20 bit 4 (byte write again).
        card.host_write(0x20, 1, 0x88).unwrap();
        load_program(
            &mut card,
            0x2000,
            &[
                0x8D, 0xE8, 0xC0, 0xAD, 0xE8, 0xC0, 0x8D, 0x7D, 0xC0, 0x4C, 0x09, 0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x28);
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x28);
        card.host_write(0x19, 1, 0x24).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x24);
        card.host_write(0x0C, 1, 0x00).unwrap();

        // Step 9: the self-test clears $21 (= 0) before the slot test,
        // then slot I/O — STA/LDA $C0A0 trap $08/$09; the read's
        // answer via $19.
        card.host_write(0x21, 1, 0x00).unwrap();
        load_program(
            &mut card,
            0x2000,
            &[
                0x8D, 0xA0, 0xC0, 0xAD, 0xA0, 0xC0, 0x8D, 0x7D, 0xC0, 0x4C, 0x09, 0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x08);
        assert_eq!(card.trap_addr(), 0xC0A0);
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x09);
        card.host_write(0x19, 1, 0x77).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x77);
        card.host_write(0x0C, 1, 0x00).unwrap();

        // Step 10: keyboard — $18 sets the key and the strobe ($09 bit
        // 7); $C010 returns AKD ($0D bit 7) and clears the strobe.
        load_program(
            &mut card,
            0x2000,
            &[
                0xAD, 0x00, 0xC0, 0x8D, 0x7D, 0xC0, 0xAD, 0x10, 0xC0, 0x8D, 0x7D, 0xC0, 0xAD, 0x00,
                0xC0, 0x8D, 0x7D, 0xC0, 0xAD, 0x10, 0xC0, 0x8D, 0x7D, 0xC0, 0x4C, 0x18, 0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        card.host_write(0x18, 1, 0xA0).unwrap();
        assert_eq!(card.host_read(0x09, 1).unwrap() & 0x80, 0x80);
        card.host_write(0x0D, 1, 0x80).unwrap();
        wait_trap(&mut card); // LDA $C000 → key | strobe
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0xA0);
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card); // LDA $C010 → AKD | key, strobe cleared
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0xA0);
        assert_eq!(card.host_read(0x09, 1).unwrap() & 0x80, 0x00);
        card.host_write(0x0C, 1, 0x00).unwrap();
        card.host_write(0x0D, 1, 0x00).unwrap();
        wait_trap(&mut card); // LDA $C000 → key, strobe gone
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x20);
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card); // LDA $C010 → key
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x20);
        card.host_write(0x0C, 1, 0x00).unwrap();

        // Step 11: VBL — $C019 reflects $0D bit 6.
        load_program(
            &mut card,
            0x2000,
            &[
                0xAD, 0x19, 0xC0, 0x8D, 0x7D, 0xC0, 0xAD, 0x19, 0xC0, 0x8D, 0x7D, 0xC0, 0x4C, 0x0A,
                0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        card.host_write(0x0D, 1, 0x40).unwrap();
        wait_trap(&mut card);
        // The low bits carry the keyboard latch (still 0x20 from the
        // keyboard step) — only bit 7 is the VBL.
        assert_eq!(card.host_read(0x0C, 1).unwrap() & 0x80, 0x80);
        card.host_write(0x0D, 1, 0x00).unwrap();
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap() & 0x80, 0x00);
        card.host_write(0x0C, 1, 0x00).unwrap();

        // Step 12: the software NMI — the $02 two-byte NOP dispatches
        // the NMI handler at $D000 (its mailbox carries 2) and RTI lands
        // on the following CLI.  Then $20 bit 5 raises the IRQ, whose
        // handler at $2003 also writes the mailbox.
        load_program(
            &mut card,
            0x2000,
            &[
                0x4C, 0x09, 0x20, // $2000: JMP $2009
                0xA9, 0x02, 0x8D, 0x7D, 0xC0, 0x40, // $2003: IRQ handler
                0x02, 0x00, // $2009: the software NMI
                0x58, 0x4C, 0x0C, 0x20, // $200B: CLI; JMP $200C
            ],
        );
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card); // the NMI handler's mailbox
        assert_eq!(card.trap_code(), 0x20);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x02);
        card.host_write(0x0C, 1, 0x00).unwrap();
        card.host_write(0x20, 1, 0x88 | 0x20).unwrap(); // IRQ on
        wait_trap(&mut card); // the IRQ handler's mailbox
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x02);
        card.host_write(0x20, 1, 0x88).unwrap(); // IRQ off
        card.host_write(0x0C, 1, 0x00).unwrap();
        run(&mut card, 2);
        assert_eq!(card.cpu.regs.pc, 0x200C); // back in the wait loop

        // Step 13: with $0D bit 2 the aux accesses go to upper aux.  The
        // program stores $AA to $00 with ALTZP on, then reports main's $00.
        card.host_write(0x0D, 1, 0x00).unwrap();
        hw16(&mut card, 0x1C, 0x0000);
        card.host_write(0x10, 1, 0x11).unwrap(); // main[0]
        hw16(&mut card, 0x1C, 0x0000);
        card.host_write(0x11, 1, 0x22).unwrap(); // aux[0]
        load_program(
            &mut card,
            0x2000,
            &[
                0xA9, 0x01, 0x8D, 0x09, 0xC0, 0xA9, 0xAA, 0x85, 0x00, 0xA9, 0x00, 0x8D, 0x08, 0xC0,
                0xA5, 0x00, 0x8D, 0x7D, 0xC0, 0x4C, 0x13, 0x20,
            ],
        );
        card.host_write(0x0D, 1, 0x04).unwrap();
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x11); // main
        card.host_write(0x0C, 1, 0x00).unwrap();
        hw16(&mut card, 0x1C, 0x0000);
        assert_eq!(card.host_read(0x11, 1).unwrap(), 0x22); // aux[0]
        card.host_write(0x0D, 1, 0x08).unwrap();
        hw16(&mut card, 0x1C, 0x0000);
        assert_eq!(card.host_read(0x11, 1).unwrap(), 0xAA); // upper aux[0]
        card.host_write(0x0D, 1, 0x00).unwrap();
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x11); // main
        card.host_write(0x0C, 1, 0x00).unwrap();
        hw16(&mut card, 0x1C, 0x0000);
        assert_eq!(card.host_read(0x11, 1).unwrap(), 0xAA); // aux[0]

        // Step 14: $0D bit 4 — with the LC write switches off, a store
        // to $E000 lands in the live ROM image and reads back.
        card.host_write(0x0D, 1, 0x00).unwrap();
        load_program(
            &mut card,
            0x2000,
            &[
                0x2C, 0x82, 0xC0, 0xA9, 0x55, 0x8D, 0x00, 0xE0, 0xAD, 0x00, 0xE0, 0x8D, 0x7D, 0xC0,
                0x4C, 0x0E, 0x20,
            ],
        );
        card.host_write(0x0D, 1, 0x10).unwrap();
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card);
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x55);
        card.host_write(0x0C, 1, 0x00).unwrap();
        // The main ROM image itself changed: slinky $2000 = image
        // $E000.
        card.host_write(0x0D, 1, 0x08).unwrap();
        hw16(&mut card, 0x1C, 0x2000);
        assert_eq!(card.host_read(0x10, 1).unwrap(), 0x55);
        card.host_write(0x0D, 1, 0x00).unwrap();

        // Step 15: the sixteen switch writes; $08 reads $FF after the
        // eight "set" writes and $00 after the eight "clear"s.  (The
        // bit order is unknown; any consistent packing passes.)
        load_program(
            &mut card,
            0x2000,
            &[
                0xA9, 0x01, 0x8D, 0x0F, 0xC0, 0xA9, 0x01, 0x8D, 0x51, 0xC0, 0xA9, 0x01, 0x8D, 0x57,
                0xC0, 0xA9, 0x01, 0x8D, 0x5F, 0xC0, 0xA9, 0x01, 0x8D, 0x0D, 0xC0, 0xA9, 0x01, 0x8D,
                0x53, 0xC0, 0xA9, 0x01, 0x8D, 0x55, 0xC0, 0xA9, 0x01, 0x8D, 0x01, 0xC0, 0x4C, 0x22,
                0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        for _ in 0..8 {
            wait_trap(&mut card);
            assert_eq!(card.trap_code(), 0x20);
            card.host_write(0x0C, 1, 0x00).unwrap();
        }
        assert_eq!(card.host_read(0x08, 1).unwrap(), 0xFF);
        // The real self-test re-boots the 65C02 between steps, which
        // resets the soft switches: the set program left
        // 80STORE+PAGE2+HIRES on, and with the correct bank rule the
        // CPU would fetch this shim from aux RAM.  $08 resets the card;
        // $88 boots at the step-2 vector ($2000).
        card.host_write(0x20, 1, 0x08).unwrap();
        card.host_write(0x20, 1, 0x88).unwrap();
        load_program(
            &mut card,
            0x2000,
            &[
                0xA9, 0x00, 0x8D, 0x0E, 0xC0, 0xA9, 0x00, 0x8D, 0x50, 0xC0, 0xA9, 0x00, 0x8D, 0x56,
                0xC0, 0xA9, 0x00, 0x8D, 0x5E, 0xC0, 0xA9, 0x00, 0x8D, 0x0C, 0xC0, 0xA9, 0x00, 0x8D,
                0x52, 0xC0, 0xA9, 0x00, 0x8D, 0x54, 0xC0, 0xA9, 0x00, 0x8D, 0x00, 0xC0, 0x4C, 0x22,
                0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        for _ in 0..8 {
            wait_trap(&mut card);
            assert_eq!(card.trap_code(), 0x20);
            card.host_write(0x0C, 1, 0x00).unwrap();
        }
        assert_eq!(card.host_read(0x08, 1).unwrap(), 0x00);

        // Step 16: the IWM mode round-trips ($C0ED sets Q6, the
        // $C0EF write loads the mode, the $C0EE read returns it
        // through the status register), a BIT $C0E8 traps $28, and
        // the final STX $C07D carries 0 (X = pass).
        load_program(
            &mut card,
            0x2000,
            &[
                0xA9, 0x1F, 0x8D, 0xED, 0xC0, 0x8D, 0xEF, 0xC0, 0xAD, 0xEE, 0xC0, 0x8D, 0x7D, 0xC0,
                0x2C, 0xE8, 0xC0, 0xA2, 0x00, 0x8E, 0x7D, 0xC0, 0x4C, 0x16, 0x20,
            ],
        );
        card.cpu.reset_pc(0x2000);
        wait_trap(&mut card); // the Q7 mailbox
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x1F);
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card); // BIT $C0E8 → motor off
        assert_eq!(card.trap_code(), 0x28);
        card.host_write(0x0C, 1, 0x00).unwrap();
        wait_trap(&mut card); // the pass code
        assert_eq!(card.host_read(0x0C, 1).unwrap(), 0x00);
        card.host_write(0x0C, 1, 0x00).unwrap();

        // Step 17: $20 = $0802 (stop).
        hw16(&mut card, 0x20, 0x0802);
    }

    /// The slot-5 send routine's register protocol (a hand-assembled
    /// equivalent of the real `$C9B3`–`$CAF4`, which has three waits
    /// with no time limit).  The
    /// caller sets the mode to `$07` (latched async) with the motor
    /// off and PH1+PH3 on; the routine sends the `$CAF5` sync bytes
    /// paced by the ready bit, waits out the write underrun, and then
    /// the 10-try `/ACK` poll must time out on the status register
    /// (the sense line stays high — no UniDisk to answer) and return
    /// with C=1.  No disk is inserted: the write shifter runs on the
    /// spindle's cells regardless.  The motor-on read traps to the
    /// host (the `$38` motor snoop).
    #[test]
    fn the_slot5_send_routine_times_out_with_carry() {
        let mut card = PdsIIeCard::new();
        load_program(
            &mut card,
            0x2000,
            &[
                // The caller: the mode write (Q6/Q7 on, motor off)
                // and PH1+PH3.
                0xA9, 0x07, 0x8D, 0xED, 0xC0, 0x8D, 0xEF, 0xC0, 0xAD, 0xE3, 0xC0, 0xAD, 0xE7, 0xC0,
                // JSR the routine; C=1 → $AA at $0300, C=0 → $55.
                0x20, 0x23, 0x20, 0xB0, 0x08, 0xA9, 0x55, 0x8D, 0x00, 0x03, 0x4C, 0x20, 0x20, 0xA9,
                0xAA, 0x8D, 0x00, 0x03, 0x4C, 0x20, 0x20,
                // The routine ($C9B3–$CAF4 equivalent): drive select
                // and motor, then the first wait polls the STATUS
                // register (Q7 goes 0) for the sense line — a 50-try
                // limit.
                0xAD, 0xEA, 0xC0, 0xAD, 0xE9, 0xC0, 0xA0, 0x32, 0xAD, 0xEE, 0xC0, 0x30, 0x06, 0x88,
                0xD0, 0xF8, 0x38, 0xB0, 0x46,
                // PH0 on, then the $CAF5 sync bytes paced by the
                // ready bit (the ASL $C0EC wait has no limit).
                0xAD, 0xE1, 0xC0, 0xA0, 0x05, 0xA9, 0xFF, 0x8D, 0xEF, 0xC0, 0xB9, 0x83, 0x20, 0x0E,
                0xEC, 0xC0, 0x90, 0xFB, 0x8D, 0xED, 0xC0, 0x88, 0x10, 0xED,
                // Two more packet bytes (the $CC4A sends), then the
                // underrun wait (LDA $C0EC / AND #$40 / BNE, no
                // limit), the trailing STA $C0ED, and the 10-try
                // /ACK poll.
                0xA9, 0xAA, 0xAC, 0xEC, 0xC0, 0x10, 0xFB, 0x8D, 0xED, 0xC0, 0xA9, 0xC8, 0xAC, 0xEC,
                0xC0, 0x10, 0xFB, 0x8D, 0xED, 0xC0, 0xAD, 0xEC, 0xC0, 0x29, 0x40, 0xD0, 0xF9, 0x8D,
                0xED, 0xC0, 0xA0, 0x0A, 0x88, 0xD0, 0x05, 0xA9, 0x01, 0x38, 0xB0, 0x06, 0xAD, 0xEE,
                0xC0, 0x30, 0xF3, 0x18,
                // The shared exit: PH0 off, one last data read, RTS.
                0xAD, 0xE0, 0xC0, 0xAD, 0xEC, 0xC0, 0x60,
                // The $CAF5 table: C3 FF FC F3 CF 3F.
                0xC3, 0xFF, 0xFC, 0xF3, 0xCF, 0x3F,
            ],
        );
        run_program(&mut card, 0x2000);
        // The motor-on read traps to the host (the $38 motor snoop);
        // ack it like the real driver does.
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x38);
        card.host_write(0x0C, 1, 0x00).unwrap();
        // The routine then runs to its spin at $2020; the send must
        // have returned with C=1 (no UniDisk to answer the /ACK).
        run(&mut card, 2000);
        let s = card.cpu.bus.state.borrow();
        assert_eq!(
            s.ram[MAIN_RAM + 0x0300],
            0xAA,
            "the slot-5 send routine must time out with C=1"
        );
    }

    /// Calls a routine of the slot 5 `$C800` firmware with zero page
    /// values set, like its own callers do, and returns the carry.
    /// The program selects slot 5's `$C800` image, stores the values,
    /// calls `routine`, saves P at `$0300` and spins; motor switch
    /// traps are acked on the way.
    fn call_slot5(card: &mut PdsIIeCard, zp: &[(u8, u8)], routine: u16) -> bool {
        let mut prog = vec![0xAD, 0x00, 0xC5];
        for &(addr, val) in zp {
            prog.extend_from_slice(&[0xA9, val, 0x85, addr]);
        }
        prog.extend_from_slice(&[0x20, routine as u8, (routine >> 8) as u8]);
        // PHP / PLA / STA $0300 / JMP (spin).
        let spin = 0x2000 + prog.len() as u16 + 5;
        prog.extend_from_slice(&[0x08, 0x68, 0x8D, 0x00, 0x03]);
        prog.extend_from_slice(&[0x4C, spin as u8, (spin >> 8) as u8]);
        load_program(card, 0x2000, &prog);
        run_program(card, 0x2000);
        for _ in 0..2_000_000 {
            if card.suspended() {
                card.host_write(0x0C, 1, 0x00).unwrap();
            }
            card.run(16).unwrap();
            if card.cpu.regs.pc == spin {
                let s = card.cpu.bus.state.borrow();
                return s.ram[MAIN_RAM + 0x0300] & 0x01 != 0;
            }
        }
        panic!("the slot 5 routine at {:04X} never returned", routine);
    }

    /// The card's own slot 5 SmartPort code against the UniDisk: the
    /// bus reset and INIT loop of `$CE4D`, then READBLOCK, WRITEBLOCK
    /// and READBLOCK through the `$C9A8` send and the `$CB05` receive.
    /// The firmware is Apple's and not in the repository: point
    /// `SNOW_IIE_SLOT5_C8` at the 2 KB slot 5 `$C800` image to run it.
    #[test]
    fn the_slot5_firmware_talks_to_the_unidisk() {
        let Some(path) = std::env::var_os("SNOW_IIE_SLOT5_C8") else {
            eprintln!("SNOW_IIE_SLOT5_C8 not set, skipping");
            return;
        };
        let c8 = std::fs::read(path).unwrap();
        let init = [
            (0x42, 0x05),
            (0x43, 0x02),
            (0x54, 0x42),
            (0x55, 0x00),
            (0x5A, 0x01),
            (0x5B, 0x80),
            (0x4D, 0x09),
            (0x4E, 0x00),
        ];

        // Without a UniDisk (a 5.25" drive or nothing on the port) the
        // INIT send fails: no devices.
        for chain in [
            [IieDiskDevice::Apple525, IieDiskDevice::None],
            [IieDiskDevice::None, IieDiskDevice::None],
        ] {
            let settings = IieCardSettings {
                disk_chain: chain,
                ..IieCardSettings::default()
            };
            let mut card = PdsIIeCard::with_settings(&settings).unwrap();
            card.load_firmware(0xC000 + 5 * 0x800, &c8).unwrap();
            call_slot5(&mut card, &[], 0xCEC1);
            assert!(
                call_slot5(&mut card, &init, 0xC9A8),
                "INIT taken by {:?}",
                chain
            );
        }

        let settings = IieCardSettings {
            disk_chain: [IieDiskDevice::UniDisk35, IieDiskDevice::Apple525],
            ..IieCardSettings::default()
        };
        let mut card = PdsIIeCard::with_settings(&settings).unwrap();
        card.load_firmware(0xC000 + 5 * 0x800, &c8).unwrap();
        let mut img = vec![0u8; 1600 * 512];
        for (i, b) in img.iter_mut().enumerate() {
            *b = (i / 512 + i * 3) as u8;
        }
        let unidisk = card.cpu.bus.state.get_mut().disk.smart_unidisk();
        let sectors = snow_floppy::FloppySectorData::new(&img, "disk").unwrap();
        let disk = crate::devices::floppy_manager::FloppyDisk::sectors(sectors, None, false);
        assert!(unidisk.insert_disk(Box::new(disk)).is_ok());

        // `$CEC1`: the bus reset.  Then INIT for unit 1 ($CE5E–$CE91):
        // command 5, 2 parameters, from the buffer at $0042, 9 bytes.
        call_slot5(&mut card, &[], 0xCEC1);
        assert!(!call_slot5(&mut card, &init, 0xC9A8), "INIT was not taken");
        assert!(!call_slot5(&mut card, &[], 0xCB05), "no answer to INIT");
        // The status: nonzero, the last device.
        assert_ne!(card.cpu.bus.state.borrow().ram[MAIN_RAM + 0x4D], 0);
        // INIT for unit 2 times out: one device.
        let mut init2 = init;
        init2[4] = (0x5A, 0x02);
        assert!(call_slot5(&mut card, &init2, 0xC9A8), "INIT 2 was taken");

        // READBLOCK 5 into $1000.
        let readblock = |block: u8| {
            [
                (0x42, 0x01),
                (0x43, 0x03),
                (0x44, 0x00),
                (0x45, 0x10),
                (0x46, block),
                (0x47, 0x00),
                (0x48, 0x00),
                (0x54, 0x42),
                (0x55, 0x00),
                (0x5A, 0x01),
                (0x5B, 0x80),
                (0x4D, 0x09),
                (0x4E, 0x00),
            ]
        };
        let receive = [(0x54, 0x00), (0x55, 0x10)];
        assert!(!call_slot5(&mut card, &readblock(5), 0xC9A8));
        assert!(!call_slot5(&mut card, &receive, 0xCB05));
        {
            let s = card.cpu.bus.state.borrow();
            assert_eq!(s.ram[MAIN_RAM + 0x4D], 0, "READBLOCK status");
            assert_eq!(
                &s.ram[MAIN_RAM + 0x1000..MAIN_RAM + 0x1200],
                &img[5 * 512..6 * 512]
            );
        }

        // WRITEBLOCK 7 from $1000 (block 5's data): the command, the
        // 512-byte data packet, the status.
        let mut writeblock = readblock(7);
        writeblock[0] = (0x42, 0x02);
        assert!(!call_slot5(&mut card, &writeblock, 0xC9A8));
        let data = [
            (0x54, 0x00),
            (0x55, 0x10),
            (0x5B, 0x82),
            (0x4D, 0x00),
            (0x4E, 0x02),
        ];
        assert!(
            !call_slot5(&mut card, &data, 0xC9A8),
            "the data packet was not taken"
        );
        assert!(!call_slot5(
            &mut card,
            &[(0x54, 0x00), (0x55, 0x20)],
            0xCB05
        ));
        assert_eq!(card.cpu.bus.state.borrow().ram[MAIN_RAM + 0x4D], 0);

        // READBLOCK 7 into $1000 again, after clearing it.
        card.cpu.bus.state.borrow_mut().ram[MAIN_RAM + 0x1000..MAIN_RAM + 0x1200].fill(0);
        assert!(!call_slot5(&mut card, &readblock(7), 0xC9A8));
        assert!(!call_slot5(&mut card, &receive, 0xCB05));
        let s = card.cpu.bus.state.borrow();
        assert_eq!(
            &s.ram[MAIN_RAM + 0x1000..MAIN_RAM + 0x1200],
            &img[5 * 512..6 * 512]
        );
    }

    /// The slot 5 send writes most packet bytes without polling the
    /// handshake, exactly 32 cycles apart: the IWM must take a byte
    /// every 32 cycles, or it underruns in the middle of the packet.
    #[test]
    fn unpolled_writes_32_cycles_apart_do_not_underrun() {
        let mut card = PdsIIeCard::new();
        load_program(
            &mut card,
            0x2000,
            &[
                // Mode $07 (Q6+Q7 write with the motor off), motor on.
                0xA9, 0x07, 0x8D, 0xED, 0xC0, 0x8D, 0xEF, 0xC0, 0xAD, 0xE9, 0xC0,
                // The first byte starts writing; wait for ready.
                0xA9, 0xFF, 0x8D, 0xEF, 0xC0, 0x0E, 0xEC, 0xC0, 0x90, 0xFB,
                // 32 bytes, one every 32 cycles: STA $C0ED (4),
                // 10 NOPs (20), BIT $00 (3), DEX (2), BNE (3).
                0xA2, 0x20, 0x8D, 0xED, 0xC0, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA,
                0xEA, 0x24, 0x00, 0xCA, 0xD0, 0xEE,
                // The handshake to $0300, then spin.
                0xAD, 0xEC, 0xC0, 0x8D, 0x00, 0x03, 0x4C, 0x2F, 0x20,
            ],
        );
        run_program(&mut card, 0x2000);
        wait_trap(&mut card);
        assert_eq!(card.trap_code(), 0x38);
        card.host_write(0x0C, 1, 0x00).unwrap();
        run(&mut card, 2000);
        let s = card.cpu.bus.state.borrow();
        assert_eq!(
            s.ram[MAIN_RAM + 0x0300] & 0x40,
            0x40,
            "the IWM underran between writes 32 cycles apart"
        );
    }
}
