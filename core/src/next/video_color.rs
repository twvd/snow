//! Colour video of the non-Turbo NeXTstation Color
//!
//! 2 MB of VRAM at 0x2C000000, 1120 x 832 at 16 bits per pixel (4 bits each of red, green,
//! blue and an alpha that isn't shown), a Brooktree Bt463 RAMDAC and the "C16" command
//! register (research notes 04, 1.2 and 1.6)

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_big_array::BigArray;

use crate::debuggable::Debuggable;
use crate::devices::{
    BusKind, DeviceModel, DeviceOps, DisplayConfig, DisplayFunction, DisplayInfo, DisplayStatus,
    FunctionConfig, FunctionInfo, FunctionMut, ModelInfo,
};
use crate::mac::MacModel;
use crate::renderer::FrameReceiver;
use crate::renderer::channel::ChannelRenderer;

pub const VRAM_SIZE: usize = 2 * 1024 * 1024;
const WIDTH: usize = 1120;
const HEIGHT: usize = 832;
/// 1152 pixels per line in memory, the last 32 not shown
const STRIDE: usize = 0x900;

/// C16 command register bits (Previous, and how ROM v66 uses them)
pub const C16_VBL_CLEAR: u8 = 0x01;
pub const C16_VBL_ENABLE: u8 = 0x02;
pub const C16_VIDEO_ON: u8 = 0x04;

/// Bt463 palette entries
const PALETTE_ENTRIES: usize = 528;

/// Brooktree Bt463 RAMDAC, as far as the ROM and NeXTSTEP use it: the palette that does the
/// gamma correction and the brightness, and its internal registers stored
#[derive(Serialize, Deserialize)]
pub struct Bt463 {
    /// Address register, 12 bits
    addr: u16,
    /// Byte of a 3-byte access (R, G, B) in progress
    cycle: usize,
    #[serde(with = "BigArray")]
    palette: [[u8; 3]; PALETTE_ENTRIES],
    cursor: [[u8; 3]; 2],
    /// Window type table, low byte first
    wtt: [[u8; 3]; 16],
    /// Command and mask registers 0x200-0x220, stored
    #[serde(with = "BigArray")]
    regs: [u8; 0x21],
}

impl Default for Bt463 {
    fn default() -> Self {
        Self {
            addr: 0,
            cycle: 0,
            palette: [[0; 3]; PALETTE_ENTRIES],
            cursor: [[0; 3]; 2],
            wtt: [[0; 3]; 16],
            regs: [0; 0x21],
        }
    }
}

impl Bt463 {
    fn advance(&mut self) {
        self.cycle = 0;
        self.addr = (self.addr + 1) & 0xFFF;
    }

    /// The three-byte internal registers: cursor colours and the window type table
    fn triple(&mut self) -> Option<&mut [u8; 3]> {
        match self.addr {
            0x100..=0x101 => Some(&mut self.cursor[usize::from(self.addr - 0x100)]),
            0x300..=0x30F => Some(&mut self.wtt[usize::from(self.addr - 0x300)]),
            _ => None,
        }
    }

    /// C1:C0 select the register: 0 address low, 1 address high, 2 internal register, 3 palette
    pub fn write(&mut self, c: u32, val: u8) {
        match c & 3 {
            0 => {
                self.addr = (self.addr & 0xF00) | u16::from(val);
                self.cycle = 0;
            }
            1 => {
                self.addr = (self.addr & 0xFF) | (u16::from(val & 0xF) << 8);
                self.cycle = 0;
            }
            2 => {
                let cycle = self.cycle;
                if let Some(t) = self.triple() {
                    t[cycle] = val;
                    self.cycle += 1;
                    if self.cycle == 3 {
                        self.advance();
                    }
                } else {
                    if let 0x200..=0x220 = self.addr {
                        self.regs[usize::from(self.addr - 0x200)] = val;
                    }
                    self.advance();
                }
            }
            _ => {
                if usize::from(self.addr) < PALETTE_ENTRIES {
                    self.palette[usize::from(self.addr)][self.cycle] = val;
                }
                self.cycle += 1;
                if self.cycle == 3 {
                    self.advance();
                }
            }
        }
    }

    pub fn read(&mut self, c: u32) -> u8 {
        match c & 3 {
            0 => self.addr as u8,
            1 => (self.addr >> 8) as u8,
            2 => {
                let cycle = self.cycle;
                if let Some(t) = self.triple() {
                    let v = t[cycle];
                    self.cycle += 1;
                    if self.cycle == 3 {
                        self.advance();
                    }
                    v
                } else {
                    let v = match self.addr {
                        // ID and revision (Previous)
                        0x200 => 0x2A,
                        0x220 => 0x0A,
                        0x201..=0x21F => self.regs[usize::from(self.addr - 0x200)],
                        _ => 0,
                    };
                    self.advance();
                    v
                }
            }
            _ => {
                let v = self
                    .palette
                    .get(usize::from(self.addr))
                    .map_or(0, |e| e[self.cycle]);
                self.cycle += 1;
                if self.cycle == 3 {
                    self.advance();
                }
                v
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct NextColorVideo {
    #[serde(skip)]
    renderer: ChannelRenderer,
    pub vram: Vec<u8>,
    pub ramdac: Bt463,
    /// C16 command register
    pub cmd: u8,
    /// VBL interrupt pending (interrupt status bit 13)
    pub vbl_pending: bool,
    /// Powered off: the screen stays dark
    pub dark: bool,
}

impl Default for NextColorVideo {
    fn default() -> Self {
        Self {
            renderer: ChannelRenderer::default(),
            vram: vec![0; VRAM_SIZE],
            ramdac: Bt463::default(),
            cmd: 0,
            vbl_pending: false,
            dark: false,
        }
    }
}

impl NextColorVideo {
    /// A write of the C16 command register: bit 0 clears a pending VBL interrupt, bit 1
    /// enables the next one, bit 2 turns the video on
    pub fn write_cmd(&mut self, val: u8) {
        if val & C16_VBL_CLEAR != 0 {
            self.vbl_pending = false;
        }
        self.cmd = val;
    }

    /// A vertical blank: the interrupt fires once per enable (Previous's model, and how the
    /// ROM re-arms it with 0x06 at each VBL)
    pub fn vbl(&mut self) {
        if self.cmd & C16_VBL_ENABLE != 0 {
            self.vbl_pending = true;
            self.cmd &= !C16_VBL_ENABLE;
        }
    }

    pub fn render(&mut self) -> Result<()> {
        // Each 4-bit component goes to the RAMDAC as the top nibble of its 8-bit input (the
        // ROM sets the pixel read mask to 0xF0), so it picks palette entry c << 4. In true
        // colour mode each channel looks up its own column of the palette.
        let on = self.cmd & C16_VIDEO_ON != 0 && !self.dark;
        let mut lut = [[0u8; 3]; 16];
        if on {
            for (c, e) in lut.iter_mut().enumerate() {
                for (ch, v) in e.iter_mut().enumerate() {
                    *v = self.ramdac.palette[c << 4][ch];
                }
            }
        }
        let buf = self.renderer.buffer_mut();
        buf.set_size(WIDTH, HEIGHT);
        for line in 0..HEIGHT {
            let src = &self.vram[line * STRIDE..line * STRIDE + WIDTH * 2];
            let out = &mut buf[line * WIDTH * 4..(line + 1) * WIDTH * 4];
            for (px, o) in src.chunks_exact(2).zip(out.chunks_exact_mut(4)) {
                let r = usize::from(px[0] >> 4);
                let g = usize::from(px[0] & 0xF);
                let b = usize::from(px[1] >> 4);
                o.copy_from_slice(&[lut[r][0], lut[g][1], lut[b][2], 0xFF]);
            }
        }
        self.renderer.update()
    }

    pub fn frame_wanted(&self) -> bool {
        self.renderer.frame_wanted()
    }
}

fn fits(mac: MacModel) -> bool {
    mac.has_built_in(DeviceModel::NextColorVideo)
}

pub const INFO: ModelInfo = ModelInfo {
    fits,
    fixed: true,
    ..ModelInfo::base(
        DeviceModel::NextColorVideo,
        "Built-in video",
        BusKind::BuiltIn,
        FunctionInfo::Display(DisplayInfo {
            monitors: &[],
            default_monitor: 0,
            vram_sizes: &[],
            default_vram_size: 0,
        }),
    )
};

impl DeviceOps for NextColorVideo {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Display(DisplayConfig::default())
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Display(self)
    }

    fn debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        self.get_debug_properties()
    }
}

impl DisplayFunction for NextColorVideo {
    fn status(&self) -> DisplayStatus {
        DisplayStatus { connected: true }
    }

    fn blank(&mut self) -> Result<()> {
        self.vram.fill(0);
        self.render()
    }

    fn frames(&self) -> FrameReceiver {
        self.renderer.get_receiver()
    }
}

impl Debuggable for NextColorVideo {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        vec![]
    }
}
