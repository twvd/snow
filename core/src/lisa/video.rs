//! The Lisa video circuit
//!
//! A counter addresses a 256-byte PROM, whose outputs give the sync signals,
//! the blanking, and when to restart the counter and the video address. It runs
//! at a state per 16 dots, 4 CPU clocks. Bit 7 of the PROM holds the serial number
//! of the machine, one bit per state.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::devices::{
    BusKind, DeviceConfig, DeviceModel, DeviceOps, DisplayConfig, DisplayFunction, DisplayInfo,
    DisplayStatus, FunctionConfig, FunctionInfo, FunctionMut, ModelInfo, RomInfo,
};
use crate::mac::{MacModel, MacMonitor};
use crate::renderer::FrameReceiver;
use crate::renderer::channel::ChannelRenderer;
use crate::tickable::Ticks;

/// Size of the video state PROM
const PROM_SIZE: usize = 256;

/// CPU clocks per state of the video PROM
const CPU_PER_STATE: Ticks = 4;

/// Size of the 16-bit words the video scans
const DOTS_PER_WORD: usize = 16;

/// A line counts as displayed if vertical sync is off this far into it
const FIRST_WORDS_OF_LINE: usize = 6;

/// Size of the area of RAM that the video latch can select
const PAGE_SHIFT: u32 = 15;

/// PROM outputs
const PROM_END_OF_LINE: u8 = 1 << 0;
const PROM_END_OF_FRAME: u8 = 1 << 3;
const PROM_NOT_BLANK: u8 = 1 << 2;
const PROM_NOT_VSYNC: u8 = 1 << 1;
const PROM_NOT_INTERRUPT: u8 = 1 << 5;
const PROM_CSYNC: u8 = 1 << 4;
const PROM_SERIAL: u8 = 1 << 7;

// The PROMs that Snow makes when there is no PROM file.
//
// The video PROM holds timing, not a program: the 68000 never runs it, and can only read its
// serial number bit. Each byte gives the level of 8 signals, for the time of 16 dots. This is
// the "Video State Machine" of the Lisa Hardware Manual (1982), section 4.5.3.
//
// The tables below list the signals that are on along each kind of line, and make_prom() turns
// them into the 256 bytes, the same ones as in the PROMs of the Lisa and of the Screen Kit.

/// The signals, as the tables name them
const END_OF_LINE: u8 = PROM_END_OF_LINE;
const END_OF_FRAME: u8 = PROM_END_OF_FRAME;
const VSYNC: u8 = PROM_NOT_VSYNC;
const CSYNC: u8 = PROM_CSYNC;
/// Vertical retrace interrupt
const VINT: u8 = PROM_NOT_INTERRUPT;
/// No picture, and the video address doesn't advance
const BLANK: u8 = PROM_NOT_BLANK;
/// Horizontal sync for the video board. Nothing in Snow needs it.
const HSYNC: u8 = 1 << 6;

/// The signals whose PROM output is 0 when they are on
const ACTIVE_LOW: u8 = VSYNC | CSYNC | VINT | BLANK;

/// States in a bank of the PROM. A bank describes one line.
const BANK_SIZE: usize = 64;

/// A part of a line: how many times it repeats, and the signals that are on in each of its states
type Run = (usize, &'static [u8]);

/// The 4 banks of a PROM, each with a kind of line.
///
/// 6 of the 8 address lines of the PROM come from a counter, the position in the line. The other
/// two are bits 8 and 14 of the video address, which counts the words of the frame. They tell
/// the PROM how far down the frame it is, as nothing counts the lines:
///
/// | Bit 14 | Bit 8 | Bank | Line                                  |
/// |--------|-------|------|---------------------------------------|
/// | 0      | 0     | 0    | Picture                               |
/// | 0      | 1     | 1    | Picture                               |
/// | 1      | 0     | 2    | The picture is over: vertical sync    |
/// | 1      | 1     | 3    | Vertical sync is over: ends the frame |
///
/// In the picture, bit 8 changes every 256 words and means nothing, so banks 0 and 1 are the
/// same. The picture has just under 16384 words, so bit 14 goes on right after it. Bit 8 goes
/// on 256 words later, partway through the last line: bank 3 only gives the rest of that line,
/// and its first states are never reached.
type Lines = [&'static [Run]; 4];

/// What the PROM has after the end of a line. The counter never gets there.
const NOT_REACHED: u8 = END_OF_LINE | END_OF_FRAME | BLANK;

/// The Lisa's own monitor, 720x364: 56 states a line, of which 45 are picture
const LINES_STANDARD: Lines = [
    PICTURE_STANDARD,      // Bit 14 = 0, bit 8 = 0
    PICTURE_STANDARD,      // Bit 14 = 0, bit 8 = 1: the same line
    VSYNC_STANDARD,        // Bit 14 = 1, bit 8 = 0
    END_OF_FRAME_STANDARD, // Bit 14 = 1, bit 8 = 1
];

const PICTURE_STANDARD: &[Run] = &[
    // The picture, 45 words of 16 dots
    (7, &[HSYNC]),
    (36, &[0]),
    (2, &[HSYNC]),
    // Horizontal retrace
    (1, &[HSYNC | BLANK]),
    (5, &[HSYNC | BLANK | CSYNC]),
    (4, &[HSYNC | BLANK]),
    (1, &[HSYNC | BLANK | END_OF_LINE]),
    (8, &[NOT_REACHED]),
];

const VSYNC_STANDARD: &[Run] = &[
    // The video address advances every other state
    (
        3,
        &[
            HSYNC | VSYNC | VINT | CSYNC,
            HSYNC | VSYNC | VINT | CSYNC | BLANK,
        ],
    ),
    (1, &[HSYNC | VSYNC | VINT | CSYNC]),
    (34, &[VSYNC | VINT | CSYNC]),
    // Composite sync goes off before each horizontal sync
    (2, &[VSYNC | VINT]),
    (2, &[HSYNC | VSYNC | VINT]),
    (1, &[HSYNC | VSYNC | VINT | BLANK]),
    (9, &[HSYNC | VSYNC | VINT | CSYNC | BLANK]),
    (1, &[HSYNC | VSYNC | VINT | CSYNC | BLANK | END_OF_LINE]),
    (8, &[NOT_REACHED]),
];

/// The rest of the last line of the frame, after vertical sync
const END_OF_FRAME_STANDARD: &[Run] = &[
    (3, &[HSYNC | VINT, HSYNC | VINT | BLANK]),
    (1, &[HSYNC | VINT]),
    (12, &[VINT | BLANK, VINT]),
    (12, &[VINT | BLANK]),
    (3, &[HSYNC | VINT | BLANK]),
    (5, &[HSYNC | VINT | BLANK | CSYNC]),
    (4, &[HSYNC | VINT | BLANK]),
    (1, &[HSYNC | VINT | BLANK | END_OF_LINE | END_OF_FRAME]),
    (8, &[NOT_REACHED]),
];

/// The Screen Kit, 608x431: 48 states a line, of which 38 are picture. That has no room for a
/// serial number, which takes 56.
const LINES_SCREEN_KIT: Lines = [
    PICTURE_SCREEN_KIT,      // Bit 14 = 0, bit 8 = 0
    PICTURE_SCREEN_KIT,      // Bit 14 = 0, bit 8 = 1: the same line
    VSYNC_SCREEN_KIT,        // Bit 14 = 1, bit 8 = 0
    END_OF_FRAME_SCREEN_KIT, // Bit 14 = 1, bit 8 = 1
];

const PICTURE_SCREEN_KIT: &[Run] = &[
    // The picture, 38 words of 16 dots
    (7, &[HSYNC]),
    (30, &[0]),
    (1, &[HSYNC]),
    // Horizontal retrace
    (1, &[HSYNC | BLANK]),
    (4, &[HSYNC | BLANK | CSYNC]),
    (4, &[HSYNC | BLANK]),
    (1, &[HSYNC | BLANK | END_OF_LINE]),
    (16, &[NOT_REACHED]),
];

const VSYNC_SCREEN_KIT: &[Run] = &[
    (8, &[HSYNC | VSYNC | VINT | CSYNC]),
    (27, &[VSYNC | VINT | CSYNC]),
    // Composite sync goes off before each horizontal sync
    (2, &[VSYNC | VINT]),
    (2, &[HSYNC | VSYNC | VINT]),
    (6, &[HSYNC | VSYNC | VINT | CSYNC]),
    (2, &[HSYNC | VSYNC | VINT | CSYNC | BLANK]),
    (1, &[HSYNC | VSYNC | VINT | CSYNC | BLANK | END_OF_LINE]),
    (16, &[NOT_REACHED]),
];

/// The rest of the last line of the frame, after vertical sync
const END_OF_FRAME_SCREEN_KIT: &[Run] = &[
    (7, &[HSYNC | VINT | BLANK]),
    (1, &[VINT | BLANK]),
    (10, &[VINT]),
    (19, &[VINT | BLANK]),
    (2, &[HSYNC | VINT | BLANK]),
    (4, &[HSYNC | VINT | BLANK | CSYNC]),
    (4, &[HSYNC | VINT | BLANK]),
    (1, &[HSYNC | VINT | BLANK | END_OF_LINE | END_OF_FRAME]),
    (15, &[NOT_REACHED]),
    // Not reached either, but the last byte differs
    (1, &[PROM_SERIAL | HSYNC | END_OF_LINE | END_OF_FRAME]),
];

/// States of every line of the Screen Kit's PROM with the serial number bit on. They don't make
/// a serial number, and what they are for isn't known. Software can read them.
const SERIAL_STATES_SCREEN_KIT: [usize; 2] = [16, 40];

/// Makes the PROM of the Screen Kit
fn make_screen_kit_prom() -> Vec<u8> {
    let mut prom = make_prom(&LINES_SCREEN_KIT);
    for line in prom.chunks_mut(BANK_SIZE) {
        for state in SERIAL_STATES_SCREEN_KIT {
            line[state] |= PROM_SERIAL;
        }
    }
    prom
}

/// Makes the bytes of a PROM from its lines, without a serial number
fn make_prom(lines: &Lines) -> Vec<u8> {
    let mut prom = Vec::with_capacity(PROM_SIZE);
    for line in lines {
        for (times, signals) in *line {
            prom.extend(signals.repeat(*times));
        }
    }
    for outputs in &mut prom {
        *outputs ^= ACTIVE_LOW;
    }
    prom
}

/// Digits of the serial number, without its checksum
pub const SERIAL_DIGITS: usize = 20;

/// Built-in serial number. Installed software is tied to it, don't change it.
pub const DEFAULT_SERIAL: &str = "05832580232000106916";

/// Sync byte of a block of the serial number
const SERIAL_SYNC: u8 = 0xFF;

/// PROM banks, each 64 bytes, selected by A14 of the video address
const SERIAL_BLOCK_BANKS: [[usize; 2]; 2] = [[2, 3], [0, 1]];

/// Checks a serial number as typed, and gives its digits
pub fn parse_serial(serial: &str) -> Result<[u8; SERIAL_DIGITS]> {
    let digits = serial
        .chars()
        .map(|c| c.to_digit(10).map(|d| d as u8))
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| anyhow!("A Lisa serial number has only digits"))?;
    digits
        .try_into()
        .map_err(|_| anyhow!("A Lisa serial number has {} digits", SERIAL_DIGITS))
}

/// Lays out a serial number as the boot ROM reads it: two blocks of a sync byte
/// and 6 bytes. In 4-bit digits: F F d0..d11 F F d12..d19 c2 c1 c0 0, with the
/// sum of all but the checksum, less the Fs, as the decimal number c2 c1 c0.
fn serial_blocks(digits: &[u8; SERIAL_DIGITS]) -> [[u8; 7]; 2] {
    let sum: u32 = digits.iter().map(|&d| u32::from(d)).sum();
    let check = [
        (sum / 100) as u8,
        (sum / 10 % 10) as u8,
        (sum % 10) as u8,
        0,
    ];
    let byte = |pair: &[u8]| (pair[0] << 4) | pair[1];

    let mut blocks = [[SERIAL_SYNC; 7]; 2];
    for (to, from) in blocks[0][1..].iter_mut().zip(digits[..12].chunks(2)) {
        *to = byte(from);
    }
    let rest: Vec<u8> = digits[12..].iter().chain(&check).copied().collect();
    for (to, from) in blocks[1][1..].iter_mut().zip(rest.chunks(2)) {
        *to = byte(from);
    }
    blocks
}

/// The video PROM of a monitor. A serial number only goes in the standard one.
pub fn build_prom(screen_kit: bool, serial: Option<&str>) -> Result<Vec<u8>> {
    if screen_kit {
        return Ok(make_screen_kit_prom());
    }
    let digits = parse_serial(serial.unwrap_or(DEFAULT_SERIAL))?;
    let mut prom = make_prom(&LINES_STANDARD);
    for (block, banks) in serial_blocks(&digits).iter().zip(SERIAL_BLOCK_BANKS) {
        for bank in banks {
            for (i, byte) in block.iter().enumerate() {
                for bit in 0..8 {
                    if byte & (0x80 >> bit) != 0 {
                        prom[bank * BANK_SIZE + i * 8 + bit] |= PROM_SERIAL;
                    }
                }
            }
        }
    }
    Ok(prom)
}

/// A state of the video PROM, in a frame
#[derive(Clone, Copy)]
struct State {
    /// The word the video reads in this state, from the start of its page
    address: u16,
    /// The PROM output
    outputs: u8,
}

#[derive(Serialize, Deserialize)]
pub struct LisaVideo {
    #[serde(skip)]
    renderer: ChannelRenderer,

    prom: Vec<u8>,
    /// The file the PROM came from. None: it is built in.
    prom_path: Option<PathBuf>,
    /// The monitor chosen for the PROM built in
    monitor: Option<MacMonitor>,
    #[serde(skip)]
    states: Vec<State>,
    /// Display size from the PROM
    #[serde(skip)]
    width: usize,
    #[serde(skip)]
    height: usize,
    /// First state with the interrupt output active
    #[serde(skip)]
    interrupt_state: usize,

    /// CPU clocks into the frame
    clock: Ticks,

    /// Video address latch: A15-A20 of the page
    pub latch: u8,
    /// Vertical retrace interrupt pending
    interrupt: bool,
    /// Vertical retrace interrupt disabled
    disabled: bool,
}

impl LisaVideo {
    /// The video of a Lisa, with the PROM file that its device config names, or else the PROM
    /// built in for its monitor and the machine's serial number
    pub fn with_config(config: Option<&DeviceConfig>, serial: Option<&str>) -> Result<Self> {
        let monitor = match config.map(|config| &config.function) {
            Some(FunctionConfig::Display(display)) => display.monitor,
            _ => None,
        };
        let Some(path) = config.and_then(|config| config.rom.as_ref()) else {
            let screen_kit = monitor == Some(MacMonitor::LisaScreenKit);
            let mut video = Self::new(&build_prom(screen_kit, serial)?);
            video.monitor = monitor;
            return Ok(video);
        };
        let prom =
            std::fs::read(path).with_context(|| format!("Cannot read '{}'", path.display()))?;
        if prom.len() != PROM_SIZE {
            bail!("'{}' isn't a PROM of {} bytes", path.display(), PROM_SIZE);
        }
        let mut video = Self::new(&prom);
        video.prom_path = Some(path.clone());
        video.monitor = monitor;
        Ok(video)
    }

    pub fn new(prom: &[u8]) -> Self {
        let mut video = Self {
            renderer: ChannelRenderer::default(),
            prom: prom.to_vec(),
            prom_path: None,
            monitor: None,
            states: vec![],
            width: 0,
            height: 0,
            interrupt_state: 0,
            clock: 0,
            latch: 0x3F,
            interrupt: false,
            disabled: false,
        };
        video.run_prom();
        video
    }

    /// What the PROM gives isn't in a save state. The frame is in the machine's memory, so
    /// it shows at the next frame.
    pub fn after_deserialize(&mut self) {
        self.run_prom();
    }

    pub fn reset(&mut self) {
        self.latch = 0x3F;
        self.interrupt = false;
        self.disabled = false;
    }

    /// Runs a frame through the PROM: the counter is 6 bits, and the PROM has
    /// A8 and A14 of the video address on its address lines A6 and A7.
    fn run_prom(&mut self) {
        let mut states = vec![];
        let (mut counter, mut address) = (0_usize, 0_u16);
        let (mut x, mut y) = (0_usize, 0_usize);
        let (mut width, mut height) = (0, 0);
        loop {
            let index = counter
                | (usize::from(address & (1 << 8) != 0) << 6)
                | (usize::from(address & (1 << 14) != 0) << 7);
            let outputs = self.prom[index];
            states.push(State { address, outputs });

            if outputs & PROM_NOT_BLANK != 0 {
                // Vertical sync starts some words into its first line, which the
                // PROM doesn't blank
                if outputs & PROM_NOT_VSYNC != 0 {
                    width = width.max(x + DOTS_PER_WORD);
                    if x == FIRST_WORDS_OF_LINE * DOTS_PER_WORD {
                        height = height.max(y + 1);
                    }
                }
                address = address.wrapping_add(1);
            }
            if outputs & PROM_END_OF_FRAME != 0 {
                break;
            }
            if outputs & PROM_END_OF_LINE != 0 {
                counter = 0;
                x = 0;
                y += 1;
            } else {
                counter = (counter + 1) & 0x3F;
                x += DOTS_PER_WORD;
            }
        }
        self.interrupt_state = states
            .iter()
            .position(|s| s.outputs & PROM_NOT_INTERRUPT == 0)
            .unwrap_or(0);
        self.states = states;
        self.width = width;
        self.height = height;
    }

    /// The state the PROM is in, `ahead` CPU clocks from the last tick
    fn state(&self, ahead: Ticks) -> State {
        let index = ((self.clock + ahead) / CPU_PER_STATE) as usize;
        self.states[index % self.states.len()]
    }

    /// The Screen Kit's PROM, by the display size it gives
    pub fn is_screen_kit(&self) -> bool {
        self.width == 608
    }

    /// Physical address of the video page
    fn page(&self) -> usize {
        usize::from(self.latch & 0x3F) << PAGE_SHIFT
    }

    /// The serial number bit, in the state the video is in. The boot ROM reads it
    /// with bus cycles one state apart, so the state has to be exact: `ahead` is
    /// the CPU clocks since the last tick.
    pub fn serial_bit(&self, ahead: Ticks) -> bool {
        self.state(ahead).outputs & PROM_SERIAL != 0
    }

    /// The bits of the status register that come from the video: vertical
    /// retrace (active low), video output, composite sync
    pub fn status(&self, ram: &[u8], ahead: Ticks) -> u16 {
        let state = self.state(ahead);
        let word = self.page() + usize::from(state.address) * 2;
        let video_bit = ram.get(word).is_some_and(|&b| b & 1 != 0);
        (if self.interrupt { 0 } else { 1 << 2 })
            | (if video_bit { 1 << 4 } else { 0 })
            | (if state.outputs & PROM_CSYNC != 0 {
                1 << 5
            } else {
                0
            })
    }

    /// VTMSK: disabling also clears a pending interrupt
    pub fn set_disabled(&mut self, val: bool) {
        self.disabled = val;
        if val {
            self.interrupt = false;
        }
    }

    pub fn irq(&self) -> bool {
        self.interrupt
    }

    /// CPU clocks per frame
    pub fn frame_period(&self) -> Ticks {
        self.states.len() as Ticks * CPU_PER_STATE
    }

    /// Advances by CPU clocks, true if a frame ended
    pub fn tick(&mut self, ticks: Ticks, ram: &[u8]) -> Result<bool> {
        let frame = self.frame_period();
        let interrupt_clock = self.interrupt_state as Ticks * CPU_PER_STATE;

        let before = self.clock;
        self.clock += ticks;
        if before < interrupt_clock && self.clock >= interrupt_clock && !self.disabled {
            self.interrupt = true;
        }
        if self.clock >= frame {
            self.clock %= frame;
            self.render(ram)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn render(&mut self, ram: &[u8]) -> Result<()> {
        let (width, height) = (self.width, self.height);
        let stride = width.div_ceil(8);
        let page = self.page();
        let renderer = &mut self.renderer;
        if !renderer.frame_wanted() {
            return Ok(());
        }
        let buf = renderer.buffer_mut();
        buf.set_size(width, height);
        for y in 0..height {
            for x in 0..width {
                let byte = ram.get(page + y * stride + x / 8).copied().unwrap_or(0);
                let level = if byte & (0x80 >> (x % 8)) != 0 {
                    0x22
                } else {
                    0xEE
                };
                let idx = (y * width + x) * 4;
                buf[idx] = level;
                buf[idx + 1] = level;
                buf[idx + 2] = level;
                buf[idx + 3] = 0xFF;
            }
        }
        renderer.update()
    }

    fn blank(&mut self) -> Result<()> {
        let renderer = &mut self.renderer;
        let (width, height) = (self.width, self.height);
        let buf = renderer.buffer_mut();
        buf.set_size(width, height);
        for idx in 0..width * height {
            buf[idx * 4] = 0xEE;
            buf[idx * 4 + 1] = 0xEE;
            buf[idx * 4 + 2] = 0xEE;
            buf[idx * 4 + 3] = 0xFF;
        }
        renderer.update()
    }
}

/// SHA-256 of each PROM known to work, with its serial number cleared: the Lisa's own monitor
/// (341-0229-A) and the Screen Kit's (341-0348-A)
const PROM_DIGESTS: &[&str] = &[
    "31347919b61cfc77e7f54cfdde517018e8d7f36e99206b796204e13fc205c42f",
    "7548b5f60661bb833dae5f0de6b946a787478c5ee68d3af88ab59c8ad7130d2d",
];

/// Checks a dump of the PROM: the serial number differs from one machine to the next
fn verify_prom(prom: &[u8]) -> bool {
    let cleared: Vec<u8> = prom.iter().map(|byte| byte & !PROM_SERIAL).collect();
    PROM_DIGESTS.contains(&hex::encode(Sha256::digest(&cleared)).as_str())
}

/// The video of the Lisa, with its PROM: the Lisa's own monitor (341-0229-A) or the Screen
/// Kit's (341-0348-A)
pub const INFO: ModelInfo = ModelInfo {
    fits: MacModel::is_lisa,
    fixed: true,
    rom: Some(RomInfo {
        label: "Lisa video state PROM",
        // Checked by verify_prom()
        digests: &[],
        // Built in when there is none
        optional: true,
        verify: Some(verify_prom),
    }),
    ..ModelInfo::base(
        DeviceModel::LisaVideo,
        "Built-in video",
        BusKind::BuiltIn,
        FunctionInfo::Display(DisplayInfo {
            // For the PROM built in
            monitors: &[MacMonitor::Lisa, MacMonitor::LisaScreenKit],
            // MacMonitor::Lisa
            default_monitor: 0,
            vram_sizes: &[],
            default_vram_size: 0,
        }),
    )
};

impl DeviceOps for LisaVideo {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn rom(&self) -> Option<&Path> {
        self.prom_path.as_deref()
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Display(DisplayConfig {
            monitor: self.monitor,
            vram_size: None,
        })
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Display(self)
    }
}

impl DisplayFunction for LisaVideo {
    fn status(&self) -> DisplayStatus {
        DisplayStatus { connected: true }
    }

    fn frames(&self) -> FrameReceiver {
        self.renderer.get_receiver()
    }

    fn blank(&mut self) -> Result<()> {
        Self::blank(self)
    }
}

/// A PROM with a frame of one line of 8 words, for the tests that make a Lisa
#[cfg(test)]
pub(crate) fn test_prom() -> Vec<u8> {
    let mut prom = vec![PROM_NOT_BLANK | PROM_NOT_VSYNC | PROM_NOT_INTERRUPT; PROM_SIZE];
    prom[7] |= PROM_END_OF_LINE | PROM_END_OF_FRAME;
    prom
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small PROM: 4 words a line, a line of blanking, 2 lines of video
    fn prom() -> Vec<u8> {
        let visible = PROM_NOT_BLANK | PROM_NOT_VSYNC | PROM_NOT_INTERRUPT;
        let mut prom = vec![visible; 256];
        for bank in 0..4 {
            prom[bank * 64 + 3] = visible | PROM_END_OF_LINE;
        }
        // Address lines A6 and A7 aren't reached in this small frame
        prom[3] = visible | PROM_END_OF_LINE;
        prom
    }

    #[test]
    fn the_prom_of_the_tests_has_a_frame() {
        let video = LisaVideo::new(&test_prom());
        assert_eq!((video.width, video.height), (8 * DOTS_PER_WORD, 1));
    }

    #[test]
    fn serial_from_prom_position() {
        let mut p = prom();
        p[0] |= PROM_SERIAL;
        p[3] &= !PROM_END_OF_LINE;
        p[7] |= PROM_END_OF_FRAME;
        let video = LisaVideo::new(&p);
        assert!(video.serial_bit(0));
        assert_eq!(video.width, 8 * DOTS_PER_WORD);
        assert_eq!(video.height, 1);
    }

    #[test]
    fn interrupt_until_disabled() {
        let mut p = prom();
        p[1] &= !PROM_NOT_INTERRUPT;
        p[3] |= PROM_END_OF_FRAME;
        let mut video = LisaVideo::new(&p);
        let ram = vec![0; 1 << 21];
        assert!(!video.irq());
        video.tick(CPU_PER_STATE, &ram).unwrap();
        assert!(video.irq());
        assert_eq!(video.status(&ram, 0) & (1 << 2), 0);
        video.set_disabled(true);
        assert!(!video.irq());
        assert_eq!(video.status(&ram, 0) & (1 << 2), 1 << 2);
    }

    #[test]
    fn tick_reports_end_of_frame() {
        let mut p = prom();
        p[3] |= PROM_END_OF_FRAME;
        let mut video = LisaVideo::new(&p);
        let ram = vec![0; 1 << 21];
        let period = video.frame_period();
        assert!(!video.tick(period - 1, &ram).unwrap());
        assert!(video.tick(1, &ram).unwrap());
        assert!(!video.tick(period - 1, &ram).unwrap());
        assert!(video.tick(period, &ram).unwrap());
    }
    fn bank_serial_bits(prom: &[u8], bank: usize) -> String {
        prom[bank * 64..bank * 64 + 56]
            .iter()
            .map(|b| if b & PROM_SERIAL != 0 { '1' } else { '0' })
            .collect()
    }

    /// As in the dump of 341-0229-A
    #[test]
    fn default_serial_as_in_the_dump() {
        let prom = build_prom(false, None).unwrap();
        for bank in [0, 1] {
            assert_eq!(
                bank_serial_bits(&prom, bank),
                "11111111000000000001000001101001000101100000011000010000"
            );
        }
        for bank in [2, 3] {
            assert_eq!(
                bank_serial_bits(&prom, bank),
                "11111111000001011000001100100101100000000010001100100000"
            );
        }
    }

    /// The checksum of a serial number
    #[test]
    fn serial_checksum() {
        let digits = parse_serial("12345678901234567890").unwrap();
        let blocks = serial_blocks(&digits);
        let nibbles: Vec<u8> = blocks
            .iter()
            .flatten()
            .flat_map(|b| [b >> 4, b & 0x0F])
            .collect();
        assert_eq!(nibbles.len(), 28);
        let sum: u32 = nibbles[..24].iter().map(|&n| u32::from(n)).sum();
        let check =
            100 * u32::from(nibbles[24]) + 10 * u32::from(nibbles[25]) + u32::from(nibbles[26]);
        assert_eq!(sum + u32::from(nibbles[27]) - 4 * 0xF, check);
    }

    #[test]
    fn serial_must_be_20_digits() {
        assert!(parse_serial("123").is_err());
        assert!(parse_serial("0583258023200010691X").is_err());
        assert!(parse_serial(DEFAULT_SERIAL).is_ok());
    }

    fn frame(prom: &[u8]) -> (usize, usize, usize) {
        let video = LisaVideo::new(prom);
        (video.states.len(), video.width, video.height)
    }

    #[test]
    fn each_line_fills_a_bank() {
        for line in LINES_STANDARD.iter().chain(&LINES_SCREEN_KIT) {
            let states: usize = line.iter().map(|(times, run)| times * run.len()).sum();
            assert_eq!(states, BANK_SIZE);
        }
    }

    #[test]
    fn built_in_frames() {
        assert_eq!(frame(&build_prom(false, None).unwrap()), (20776, 720, 364));
        assert_eq!(frame(&build_prom(true, None).unwrap()), (20976, 608, 431));
    }

    #[test]
    fn built_in_proms_pass_as_dumps_whatever_the_serial() {
        assert!(verify_prom(&build_prom(false, None).unwrap()));
        assert!(verify_prom(
            &build_prom(false, Some("12345678901234567890")).unwrap()
        ));
        assert!(verify_prom(&build_prom(true, None).unwrap()));
        assert!(!verify_prom(&[0; 256]));
    }

    #[test]
    fn the_monitor_chooses_the_prom_built_in() {
        let config = |monitor| DeviceConfig {
            bus: crate::devices::bus_id::BUILT_IN.into(),
            slot: crate::devices::built_in::VIDEO.into(),
            model: Some(DeviceModel::LisaVideo),
            rom: None,
            function: FunctionConfig::Display(DisplayConfig {
                monitor,
                vram_size: None,
            }),
        };
        let video = LisaVideo::with_config(None, None).unwrap();
        assert!(!video.is_screen_kit());
        let kit = config(Some(MacMonitor::LisaScreenKit));
        let video = LisaVideo::with_config(Some(&kit), None).unwrap();
        assert!(video.is_screen_kit());
        assert_eq!(video.config(), kit.function);
        assert!(LisaVideo::with_config(None, Some("123")).is_err());
    }
}
