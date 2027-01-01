use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use proc_bitfield::bitfield;
use serde::{Deserialize, Serialize};

use super::{NubusSlot, bus_long, lanes, standard_offset};
use crate::bus::Address;
use crate::debuggable::Debuggable;
use crate::devices::{
    BusKind, DeviceConfig, DeviceModel, DeviceOps, DisplayConfig, DisplayFunction, DisplayInfo,
    DisplayStatus, FunctionConfig, FunctionInfo, FunctionMut, MadeDevice, ModelInfo, RomInfo,
};
use crate::emulator::EmuContext;
use crate::mac::MacMonitor;
use crate::mac::dma::DmaOps;
use crate::renderer::channel::ChannelRenderer;
use crate::renderer::{DisplayBuffer, FrameReceiver, MONOCHROME_LUT, render_packed};
use crate::tickable::Ticks;
use crate::types::{Field32, LatchingEvent, Word};

bitfield! {
    /// Control register
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct CtrlReg(pub Word): Debug, FromStorage, IntoStorage, DerefStorage {
        pub low: u8 @ 0..=7,
        pub high: u8 @ 8..=15,

        pub reset: bool @ 15,
        pub pixelclock: u8 @ 12..=14,

        pub sense_out: u8 @ 9..=11,
        pub sense_in2: bool @ 9,
        pub sense_in1: bool @ 10,
        pub sense_in0: bool @ 11,

        pub transfer: bool @ 6,
        pub convolution: bool @ 5,
        pub interlace: bool @ 4,
        pub refresh: bool @ 3,
        pub rgb: bool @ 2,
        pub ram: bool @ 0,
    }
}

bitfield! {
    /// RAMDAC control register
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RamdacCtrlReg(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub mode: u8 @ 1..=4,
        pub conv: bool @ 0,
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Copy, strum::IntoStaticStr, Serialize, Deserialize)]
pub enum Bpp {
    /// 1bpp (black & white)
    One,

    /// 2bpp paletted (4 colors)
    Two,

    /// 4bpp paletted (16 colors)
    Four,

    /// 8bpp paletted (256 colors)
    Eight,

    /// 24-bit direct color ('Millions' of colors)
    TwentyFour,
}

/// Macintosh Display Card 1.2.341-0868
#[derive(Serialize, Deserialize)]
pub struct Mdc12 {
    #[serde(skip)]
    renderer: ChannelRenderer,
    /// The card has drawn a frame: a card loaded from a save state has one to show
    has_drawn: bool,

    /// The monitor that was chosen for the card, if one was
    chosen_monitor: Option<MacMonitor>,
    /// The file its ROM came from, if it was read from one
    rom_path: Option<PathBuf>,
    /// What is on its connector
    monitor: MacMonitor,
    rom: Vec<u8>,
    ctrl: CtrlReg,
    ramdac_ctrl: RamdacCtrlReg,
    vblank_irq: bool,
    vblank_enable: bool,
    vblank_ticks: Ticks,
    pub vram: Vec<u8>,
    toggle: bool,
    pub render: LatchingEvent,
    base: Field32,
    stride: Field32,
    pub palette: Vec<u32>,
    palette_addr: Field32,
    palette_wr: Field32,
    palette_cnt: usize,
}

/// The size of its video RAM
const VRAM_SIZE: usize = 0x20_0000;

fn create(config: &DeviceConfig) -> Result<MadeDevice> {
    let FunctionConfig::Display(display) = &config.function else {
        bail!("Not the Config of a display");
    };
    let path = config
        .rom
        .as_ref()
        .with_context(|| format!("The {} needs its ROM file", INFO.name))?;
    let rom = std::fs::read(path).with_context(|| format!("Cannot read '{}'", path.display()))?;
    let mut card = Mdc12::new(&rom, display.monitor);
    card.rom_path = Some(path.clone());
    Ok(MadeDevice::Nubus(Box::new(card)))
}

pub const INFO: ModelInfo = ModelInfo {
    fixed: true,
    rom: Some(RomInfo {
        label: "Display Card 8-24 ROM (341-0868)",
        digests: &["e2e763a6b432c9196f619a9f90107726ab1a84a1d54242fe5f5182bf3c97b238"],
        optional: false,
        verify: None,
    }),
    create: Some(create),
    ..ModelInfo::base(
        DeviceModel::DisplayCard824,
        "Macintosh Display Card 8-24",
        BusKind::Nubus,
        FunctionInfo::Display(DISPLAY),
    )
};

const DISPLAY: DisplayInfo = DisplayInfo {
    // VGA and 19" monitors are not known to work with this card
    monitors: &[
        MacMonitor::RGB12,
        MacMonitor::HiRes14,
        MacMonitor::PortraitBW,
        MacMonitor::RGB16,
        MacMonitor::RGB21,
        MacMonitor::TwoPageBW,
        MacMonitor::NoMonitor,
    ],
    // The 14" high-res
    default_monitor: 1,
    vram_sizes: &[VRAM_SIZE],
    default_vram_size: 0,
};

impl DeviceOps for Mdc12 {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn rom(&self) -> Option<&Path> {
        self.rom_path.as_deref()
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Display(DisplayConfig {
            monitor: self.chosen_monitor,
            vram_size: None,
        })
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Display(self)
    }

    fn debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        self.get_debug_properties()
    }
}

impl Mdc12 {
    /// A card with the contents of its ROM, and `monitor` on its connector: the default
    /// monitor if none is given
    pub fn new(rom: &[u8], monitor: Option<MacMonitor>) -> Self {
        Self {
            renderer: ChannelRenderer::default(),
            has_drawn: false,
            chosen_monitor: monitor,
            rom_path: None,
            monitor: monitor.or_else(|| DISPLAY.default_monitor()).unwrap(),
            rom: rom.to_owned(),
            ctrl: CtrlReg(0),
            ramdac_ctrl: RamdacCtrlReg(0),
            vblank_irq: false,
            vblank_enable: false,
            vram: vec![0; VRAM_SIZE],
            toggle: false,
            vblank_ticks: 0,
            palette: vec![0; 256],
            palette_addr: Field32(0),
            palette_wr: Field32(0),
            render: LatchingEvent::default(),
            base: Field32(0),
            stride: Field32(0),
            palette_cnt: 0,
        }
    }

    fn read_ctrl(&self) -> CtrlReg {
        let msense = self.monitor.sense();
        let mut sense = msense[0];
        if self.ctrl.sense_in0() {
            sense &= msense[1];
        }
        if self.ctrl.sense_in1() {
            sense &= msense[2];
        }
        if self.ctrl.sense_in2() {
            sense &= msense[3];
        }

        self.ctrl.with_sense_out(sense)
    }

    pub fn bpp(&self) -> Bpp {
        match self.ramdac_ctrl.mode() {
            0 => Bpp::One,
            0x04 => Bpp::Two,
            0x08 => Bpp::Four,
            0x0C => Bpp::Eight,
            0x0D => Bpp::TwentyFour,
            _ => panic!("Unknown RAMDAC mode {:02X}", self.ramdac_ctrl.mode()),
        }
    }

    pub fn framebuffer(&self) -> &[u8] {
        let base_offset = match self.bpp() {
            // ??? not sure why this is off by 2 scanlines
            Bpp::TwentyFour => ((self.base.0 as usize) * 64 * 4) - (self.monitor.width() * 8),

            _ => (self.base.0 as usize) * 32,
        };
        &self.vram[base_offset..]
    }

    pub fn stride(&self) -> usize {
        let shift = if self.bpp() == Bpp::TwentyFour { 3 } else { 2 };
        (self.stride.0 as usize) << shift
    }

    /// Renders current dislayed frame to target DisplayBuffer
    pub fn render_to(&self, buf: &mut DisplayBuffer) {
        let fb = self.framebuffer();
        let pixels = self.monitor.width() * self.monitor.height();
        buf.set_size(self.monitor.width(), self.monitor.height());
        // With nothing on the connector, there is no picture
        if self.monitor == MacMonitor::NoMonitor {
            return;
        }
        let out = &mut buf[..pixels * 4];
        match self.bpp() {
            Bpp::One => render_packed(fb, out, &MONOCHROME_LUT),
            Bpp::Two => render_packed(fb, out, &self.palette_lut::<4>()),
            Bpp::Four => render_packed(fb, out, &self.palette_lut::<16>()),
            Bpp::Eight => render_packed(fb, out, &self.palette_lut::<256>()),
            Bpp::TwentyFour => {
                assert!(self.monitor.has_color());
                for (px, src) in out
                    .chunks_exact_mut(4)
                    .zip(fb[..pixels * 4].chunks_exact(4))
                {
                    px.copy_from_slice(&[src[1], src[2], src[3], 0xFF]);
                }
            }
        }
    }

    /// The RGBA pixel of each of the first N palette entries, in grayscale
    /// (the blue channel) on a monochrome monitor
    fn palette_lut<const N: usize>(&self) -> [[u8; 4]; N] {
        let color = self.monitor.has_color();
        std::array::from_fn(|i| {
            let c = self.palette[i];
            if color {
                [c as u8, (c >> 8) as u8, (c >> 16) as u8, 0xFF]
            } else {
                let b = (c >> 16) as u8;
                [b, b, b, 0xFF]
            }
        })
    }
}

#[typetag::serde]
impl NubusSlot for Mdc12 {
    // VRAM, below the registers at $20_0000, is memory and answers every size.
    // A register is one to a long word, and the card decodes only its address:
    // a write takes the low bits of what the CPU drives, whatever its size, and
    // a read gives the register in the low bits of the long. So MAME models the
    // card (nubus_48gc.cpp: "lane select is ignored and firmware relies on
    // smearing").
    fn read_sized(&mut self, addr: Address, size: u32) -> Option<u32> {
        let offset = standard_offset(addr)?;
        if let Some(bytes) = self.vram.get(offset as usize..(offset + size) as usize) {
            return Some(bytes.iter().fold(0, |v, &b| (v << 8) | u32::from(b)));
        }
        let long = match offset & !3 {
            // Control, with the monitor sense lines
            0x20_0000 => u32::from(self.read_ctrl().0),
            0x20_0008 => self.base.0,
            0x20_000C => self.stride.0,
            // CRTC beam position
            0x20_01C0 => {
                self.toggle = !self.toggle;
                if self.toggle { 0 } else { 4 }
            }
            // This has to read 0
            0x20_01C4 | 0x20_01C8 | 0x20_01CC => 0,
            // RAMDAC
            0x20_0200 => self.palette_addr.0,
            0x20_0208 => u32::from(self.ramdac_ctrl.0),
            // ROM, on byte lane 3
            a @ 0xFE_0000..=0xFF_FFFC => self
                .rom
                .get(((a - 0xFE_0000) / 4) as usize)
                .map_or(0, |&b| u32::from(b)),
            a => {
                log::warn!("{}: read from unimplemented register {:06X}", INFO.name, a);
                0
            }
        };
        Some(lanes(long, offset, size))
    }

    fn write_sized(&mut self, addr: Address, size: u32, val: u32) -> Option<()> {
        let offset = standard_offset(addr)?;
        if let Some(bytes) = self.vram.get_mut(offset as usize..(offset + size) as usize) {
            bytes.copy_from_slice(&val.to_be_bytes()[4 - size as usize..]);
            return Some(());
        }
        let data = bus_long(val, size, offset);
        match offset & !3 {
            // The control, base and stride registers are 16 bits wide
            0x20_0000 => {
                self.ctrl.0 = data as Word;
                self.ctrl.set_reset(false);
            }
            0x20_0008 => self.base.0 = data & 0xFFFF,
            0x20_000C => self.stride.0 = data & 0xFFFF,
            // CRTC: bit 1 disables the VBL interrupt
            0x20_013C => self.vblank_enable = data & (1 << 1) == 0,
            // Clears the interrupt
            0x20_0148 => self.vblank_irq = false,
            // RAMDAC, 8 bits wide: the address starts a new colour
            0x20_0200 => {
                self.palette_addr.0 = data & 0xFF;
                self.palette_wr.0 = 0;
                self.palette_cnt = 0;
            }
            // Palette data, red, green then blue
            0x20_0204 => {
                self.palette_wr.0 >>= 8;
                self.palette_wr.0 |= (data & 0xFF) << 24;
                self.palette_cnt += 1;
                if self.palette_cnt == 3 {
                    self.palette[(self.palette_addr.0 % 256) as usize] = self.palette_wr.0 >> 8;
                    self.palette_wr.0 = 0;
                    self.palette_addr.0 += 1;
                    self.palette_cnt = 0;
                }
            }
            0x20_0208 => self.ramdac_ctrl.0 = data as u8,
            // Not modelled: the RAMDAC clock preload, the CRTC timings and the
            // clock synthesiser
            0x20_0004 | 0x20_0100..=0x20_01FC | 0x20_0300..=0x20_033C => {}
            a => log::warn!(
                "{}: write to unimplemented register {:06X} {:08X}",
                INFO.name,
                a,
                data
            ),
        }
        Some(())
    }

    fn reset(&mut self) {
        self.vblank_irq = false;
        self.vblank_enable = false;
        self.ctrl.0 = 0;
    }

    fn get_irq(&self) -> bool {
        self.vblank_irq
    }

    fn tick(&mut self, ticks: Ticks, ctx: &dyn EmuContext, _dma: &mut dyn DmaOps) -> Result<()> {
        // The card drives each monitor at its own timing
        let period = self.monitor.timing().frame_period(ctx.bus_frequency());
        self.vblank_ticks += ticks;
        if self.vblank_ticks >= period {
            if self.renderer.frame_wanted() {
                self.render()?;
            }

            self.vblank_ticks -= period;
            if self.vblank_enable {
                self.vblank_irq = true;
            }
        }
        Ok(())
    }

    /// The card has one display
    fn display_from_Mac_dCtlSlotId(&self, _dctl_slot_id: u8) -> Option<usize> {
        Some(0)
    }
}

impl Mdc12 {
    /// Prepares the image and sends it to the frontend
    fn render(&mut self) -> Result<()> {
        // We have to move the renderer so we don't upset the borrow checker.
        let mut renderer = std::mem::take(&mut self.renderer);
        self.render_to(renderer.buffer_mut());
        self.renderer = renderer;
        self.renderer.update()?;
        self.has_drawn = true;
        Ok(())
    }
}

impl DisplayFunction for Mdc12 {
    fn status(&self) -> DisplayStatus {
        DisplayStatus {
            connected: self.monitor != MacMonitor::NoMonitor,
        }
    }

    fn blank(&mut self) -> Result<()> {
        self.vram.fill(0xFF);
        self.ctrl.0 = 0;
        self.render()?;
        Ok(())
    }

    fn frames(&self) -> FrameReceiver {
        // A card loaded from a save state has drawn nothing since. If it had drawn before the
        // save, its picture as it is now is left for the frontend, which then has it before
        // the machine runs. A card just made leaves nothing.
        let frames = self.renderer.get_receiver();
        if self.has_drawn {
            let mut frame = DisplayBuffer::new(0usize, 0usize);
            self.render_to(&mut frame);
            *frames.lock().unwrap() = Some(frame);
        }
        frames
    }
}

impl Debuggable for Mdc12 {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_bool, dbgprop_group};
        use crate::{dbgprop_byte_bin, dbgprop_enum, dbgprop_long, dbgprop_word_bin};

        vec![
            dbgprop_group!(
                "Registers",
                vec![
                    dbgprop_word_bin!("Control", self.ctrl.0),
                    dbgprop_long!("Screen base", self.base.0),
                    dbgprop_long!("Screen stride", self.stride.0),
                    dbgprop_byte_bin!("RAMDAC control", self.ramdac_ctrl.0),
                    dbgprop_long!("Palette write index", self.palette_addr.0)
                ]
            ),
            dbgprop_enum!("Monitor", self.monitor),
            dbgprop_enum!("BPP", self.bpp()),
            dbgprop_bool!("VBlank enable", self.vblank_enable),
            dbgprop_bool!("VBlank IRQ", self.vblank_irq),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_card_shows_nothing() {
        let card = Mdc12::new(&[], Some(MacMonitor::RGB12));
        assert!(card.frames().lock().unwrap().is_none());
    }

    #[test]
    fn restored_card_shows_its_picture() {
        let mut card = Mdc12::new(&[], Some(MacMonitor::RGB12));
        card.render().unwrap();
        let saved = serde_json::to_string(&card).unwrap();
        let card: Mdc12 = serde_json::from_str(&saved).unwrap();
        let frame = card.frames().lock().unwrap().take().unwrap();
        assert_eq!((frame.width(), frame.height()), (512, 384));
    }
}
