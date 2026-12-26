//! Mono video of the non-Turbo NeXTstation: 256 KB of VRAM, 1120 x 832 at 2 bits per pixel

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::debuggable::Debuggable;
use crate::devices::{
    BusKind, DeviceModel, DeviceOps, DisplayConfig, DisplayFunction, DisplayInfo, DisplayStatus,
    FunctionConfig, FunctionInfo, FunctionMut, ModelInfo,
};
use crate::mac::MacModel;
use crate::renderer::channel::ChannelRenderer;
use crate::renderer::{FrameReceiver, render_packed};

pub const VRAM_SIZE: usize = 256 * 1024;
pub const WIDTH: usize = 1120;
pub const HEIGHT: usize = 832;
const STRIDE: usize = 288;

/// Brightness codes the ROM writes, by level: a 6-bit LFSR sequence (video-mono.md 4)
const BRIGHTNESS_CODES: [u8; 64] = [
    0x00, 0x01, 0x03, 0x07, 0x0F, 0x1F, 0x3E, 0x3D, 0x3B, 0x37, 0x2F, 0x1E, 0x3C, 0x39, 0x33, 0x27,
    0x0E, 0x1D, 0x3A, 0x35, 0x2B, 0x16, 0x2C, 0x18, 0x30, 0x21, 0x02, 0x05, 0x0B, 0x17, 0x2E, 0x1C,
    0x38, 0x31, 0x23, 0x06, 0x0D, 0x1B, 0x36, 0x2D, 0x1A, 0x34, 0x29, 0x12, 0x24, 0x08, 0x11, 0x22,
    0x04, 0x09, 0x13, 0x26, 0x0C, 0x19, 0x32, 0x25, 0x0A, 0x15, 0x2A, 0x14, 0x28, 0x10, 0x00, 0x00,
];
/// Brightest level the ROM and NeXTSTEP use
const BRIGHTNESS_MAX: usize = 61;

#[derive(Serialize, Deserialize)]
pub struct NextMonoVideo {
    #[serde(skip)]
    renderer: ChannelRenderer,
    pub vram: Vec<u8>,
    /// Brightness register: bit 6 = video on
    pub brightness: u8,
}

impl Default for NextMonoVideo {
    fn default() -> Self {
        Self {
            renderer: ChannelRenderer::default(),
            vram: vec![0; VRAM_SIZE],
            brightness: 0,
        }
    }
}

impl NextMonoVideo {
    pub fn render(&mut self) -> Result<()> {
        // Dimming scales the 4 grey levels, so any brightness renders at the same cost
        let level = if self.brightness & 0x40 == 0 {
            0
        } else {
            let code = self.brightness & 0x3F;
            BRIGHTNESS_CODES[..=BRIGHTNESS_MAX]
                .iter()
                .rposition(|&c| c == code)
                .unwrap_or(BRIGHTNESS_MAX)
        };
        let grey = |v: usize| (v * level / BRIGHTNESS_MAX) as u8;
        let lut = [0xFF, 0xAA, 0x55, 0x00].map(|v| {
            let g = grey(v);
            [g, g, g, 0xFF]
        });
        let buf = self.renderer.buffer_mut();
        buf.set_size(WIDTH, HEIGHT);
        for line in 0..HEIGHT {
            let src = &self.vram[line * STRIDE..line * STRIDE + WIDTH / 4];
            let out = &mut buf[line * WIDTH * 4..(line + 1) * WIDTH * 4];
            render_packed(src, out, &lut);
        }
        self.renderer.update()
    }

    pub fn frame_wanted(&self) -> bool {
        self.renderer.frame_wanted()
    }
}

fn fits(mac: MacModel) -> bool {
    mac.has_built_in(DeviceModel::NextMonoVideo)
}

pub const INFO: ModelInfo = ModelInfo {
    fits,
    fixed: true,
    ..ModelInfo::base(
        DeviceModel::NextMonoVideo,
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

impl DeviceOps for NextMonoVideo {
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

impl DisplayFunction for NextMonoVideo {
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

impl Debuggable for NextMonoVideo {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        vec![]
    }
}
