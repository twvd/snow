//! Apple Civic, the built-in video of the Quadra 840AV, with its Sebastian
//! CLUT/DAC
//!
//! Civic's registers are one bit wide, one per long word, on D0: a register of
//! n bits at offset o has its bit i at o + 4i. The timing registers give the
//! size of the picture (HAL and HFP in units of 2 pixels, VAL and VFP in half
//! lines), RowWords and BaseAddr the length of a row of the frame buffer and
//! its start, in units of 32 bytes.
//!
//! The VRAM is two banks of 512 KB, at $5010 0000 and $5020 0000, or 2 MB with
//! the VRAM upgrade.
//!
//! Sebastian has its registers in the high byte of a long word: the address of
//! the CLUT, its data (red, green, blue, then one more byte per entry, for the
//! video input) and a control register, whose bits 2-0 are the depth.
//!
//! Video input: the decoder and the scaler (see `video_in`) put the picture into
//! the VRAM, 2 KB into its second half, in rows of 1024 bytes (1536 with
//! VidInSize), as 16-bit RGB or 8-bit grey. While VDCClk is 0 the pictures keep
//! coming, 25 or 30 a second, and each sets VDCInt (active low, cleared through
//! VDCClr), on the VBL's interrupt line. Civic shows the buffer in a window of
//! the screen (VInHAL/VInHFP and VInVAL/VInVFP, in the display's timing;
//! VInDoubleLine shows each row twice) while Sebastian's control bit 7 is set;
//! at 8 bits per pixel and fewer, only where the screen has a colour whose CLUT
//! entry has its 4th byte set, the key colour. Control bit 6 switches the CLUT
//! data port to the video input's table, of 3 bytes an entry.

use std::fmt::Display;
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::bus::{Address, BusMember};
use crate::debuggable::Debuggable;
use crate::devices::{
    BusKind, DeviceModel, DeviceOps, DisplayConfig, DisplayFunction, DisplayInfo, DisplayStatus,
    FunctionConfig, FunctionInfo, FunctionMut, ModelInfo,
};
use crate::emulator::EmuContext;
use crate::mac::MacModel;
use crate::mac::MacMonitor;
use crate::mac::quadra::video_in::{self, VideoInChips, VideoInput, VideoSource};
use crate::renderer::channel::ChannelRenderer;
use crate::renderer::{DisplayBuffer, FrameReceiver, render_packed};
use crate::tickable::{Tickable, Ticks};

/// Sizes of the VRAM: 1 MB on the board, 2 MB with the VRAM upgrade
pub const VRAM_SIZES: &[usize] = &[1024 * 1024, 2 * 1024 * 1024];

/// Monitors which Civic supports
pub const MONITORS: &[MacMonitor] = &[
    MacMonitor::RGB12,
    MacMonitor::HiRes14,
    MacMonitor::VGA,
    MacMonitor::PortraitBW,
    MacMonitor::RGB16,
    MacMonitor::RGB19,
    MacMonitor::RGB21,
    MacMonitor::NoMonitor,
];

/// Where Civic's devices are, as offsets in the I/O space at $5000 0000
const REGS: Address = 0x03_6000;
const REGS_END: Address = REGS + 4 * REG_BITS as Address - 1;
const VRAM: Address = 0x10_0000;
const VRAM_END: Address = 0x2F_FFFF;
const CLOCK: Address = 0xF2_E000;
const CLOCK_END: Address = 0xF2_FFFF;
const DAC: Address = 0xF3_0800;
const DAC_END: Address = 0xF3_0FFF;

/// Number of bits in Civic's register space
const REG_BITS: usize = 0x700 / 4;

/// Registers, by the offset of their bit 0
const R_VBL_INT: usize = 0x000;
const R_ENABLE: usize = 0x004;
/// Video input frame done, active low, its clear and its enable
const R_VDC_INT: usize = 0x008;
const R_VDC_CLR: usize = 0x00C;
const R_VDC_ENB: usize = 0x010;
/// Rows of the video input's buffer of 1536 bytes instead of 1024
const R_VID_IN_SIZE: usize = 0x014;
/// Video input capture stopped
const R_VDC_CLK: usize = 0x018;
/// Interlaced
const R_SCAN_CTL: usize = 0x01C;
const R_SENSE0: usize = 0x05C;
const R_SENSE1: usize = 0x060;
const R_SENSE2: usize = 0x064;
const R_READ_SENSE: usize = 0x080;
const R_ROW_WORDS: usize = 0x08C;
const R_BASE_ADDR: usize = 0x0C0;
const R_VBL_ENB: usize = 0x110;
const R_VBL_CLR: usize = 0x120;
/// The window of the video input, 12 bits each, and its rows shown twice
const R_VIN_HAL: usize = 0x1C0;
const R_VIN_DOUBLE: usize = 0x208;
const R_VIN_HFP: usize = 0x240;
const R_VIN_VAL: usize = 0x5C0;
const R_VIN_VFP: usize = 0x600;
const R_HAL: usize = 0x380;
const R_HFP: usize = 0x3C0;
const R_VAL: usize = 0x580;
const R_VFP: usize = 0x640;
const R_CUR_LINE: usize = 0x6C0;

/// Sebastian's control: the video buffer is 16-bit RGB, the data port goes to the video
/// table, the video window shows
const DAC_VIDEO_16: u8 = 0x08;
const DAC_VIDEO_TABLE: u8 = 0x40;
const DAC_VIDEO_ON: u8 = 0x80;

/// The video input's buffer, from the start of the VRAM's second half
const VIDEO_BUF: usize = 0x800;

/// Largest picture
const MAX_WIDTH: usize = 1152;
const MAX_HEIGHT: usize = 870;

/// Geometry of the programmed video mode
struct Geometry {
    width: usize,
    height: usize,
    /// Bytes from a row of the frame buffer to the next
    stride: usize,
    /// Offset of the frame buffer in the VRAM
    base: usize,
}

#[derive(Serialize, Deserialize)]
pub struct Civic {
    #[serde(skip)]
    renderer: ChannelRenderer,

    /// The monitor and the VRAM size that were chosen for it, if they were
    chosen_monitor: Option<MacMonitor>,
    chosen_vram_size: Option<usize>,

    monitor: MacMonitor,

    pub vram: Vec<u8>,

    /// Civic's register bits
    bits: Vec<bool>,
    /// The VBL interrupt is pending
    vbl: bool,

    /// CLUT, red, green and blue of each entry
    clut: Vec<u8>,
    /// Fourth byte of each CLUT entry, which marks the colours that show the
    /// video input
    clut_key: Vec<u8>,
    /// Addressed CLUT entry, and byte in it
    dac_index: u8,
    dac_step: u8,
    /// Sebastian's control register
    dac_ctrl: u8,

    /// Registers of the pixel clock generator, only stored
    clock_regs: [u8; 4],

    /// Native ticks into the current frame
    frame_ticks: Ticks,

    /// The video input's chips, its picture and its table
    pub(crate) video_chips: VideoInChips,
    video_input: VideoInput,
    #[serde(skip)]
    video_source: Option<Arc<dyn VideoSource>>,
    video_table: Vec<u8>,
    /// A picture has come since VDCClr
    vdc_pending: bool,
    /// Native ticks into the current picture, and pictures so far
    video_ticks: Ticks,
    video_frames: u64,
    #[serde(skip)]
    picture: Vec<u32>,
}

impl Civic {
    /// The video, from the Config of its device config
    pub fn with_config(config: &DisplayConfig) -> Self {
        let FunctionInfo::Display(info) = INFO.function else {
            unreachable!()
        };
        let monitor = config.monitor.or_else(|| info.default_monitor()).unwrap();
        let vram_size = config
            .vram_size
            .or_else(|| info.default_vram_size())
            .unwrap();
        Self {
            chosen_monitor: config.monitor,
            chosen_vram_size: config.vram_size,
            ..Self::new(monitor, vram_size)
        }
    }

    pub fn new(monitor: MacMonitor, vram_size: usize) -> Self {
        let mut civic = Self {
            renderer: ChannelRenderer::default(),
            chosen_monitor: None,
            chosen_vram_size: None,
            monitor,
            vram: vec![0; vram_size],
            bits: vec![false; REG_BITS],
            vbl: false,
            clut: vec![0; 256 * 3],
            clut_key: vec![0; 256],
            dac_index: 0,
            dac_step: 0,
            dac_ctrl: 0,
            clock_regs: [0; 4],
            frame_ticks: 0,
            video_chips: VideoInChips::default(),
            video_input: VideoInput::None,
            video_source: None,
            video_table: vec![0; 256 * 3],
            vdc_pending: false,
            video_ticks: 0,
            video_frames: 0,
            picture: vec![],
        };
        civic.reset();
        civic
    }

    pub fn reset(&mut self) {
        self.bits.fill(false);
        // No sense line driven, and the video input stopped
        self.bits[R_SENSE0 / 4] = true;
        self.bits[R_VDC_CLK / 4] = true;
        self.vbl = false;
        self.dac_index = 0;
        self.dac_step = 0;
        self.dac_ctrl = 0;
        self.clut_key.fill(0);
        self.frame_ticks = 0;
        self.video_chips.reset();
        self.vdc_pending = false;
        self.video_ticks = 0;
    }

    /// Where the video input's picture comes from. The host's camera comes as a source.
    pub fn set_video_input(&mut self, input: VideoInput, source: Option<Arc<dyn VideoSource>>) {
        if let Some(old) = self.video_source.take() {
            old.set_active(false);
        }
        self.video_input = input;
        self.video_source = source;
        self.video_chips.signal = self.video_input != VideoInput::None;
    }

    pub fn video_input(&self) -> &VideoInput {
        &self.video_input
    }

    /// Pictures go into the VRAM: the scaler runs and the capture clock too
    fn capturing(&self) -> bool {
        self.video_chips.running() && !self.bits[R_VDC_CLK / 4]
    }

    /// Bytes from a row of the video input's buffer to the next
    fn video_stride(&self) -> usize {
        if self.bits[R_VID_IN_SIZE / 4] {
            1536
        } else {
            1024
        }
    }

    fn video_buf(&self) -> usize {
        self.vram.len() / 2 + VIDEO_BUF
    }

    /// The next picture into the buffer, in the scaler's size and format
    fn capture(&mut self) {
        let format = self.video_chips.format();
        let stride = self.video_stride();
        let start = self.video_buf();
        let width = self
            .video_chips
            .width()
            .min(stride / format.bytes_per_pixel());
        let lines = self
            .video_chips
            .lines()
            .min(self.vram.len().saturating_sub(start) / stride);
        if width == 0 || lines == 0 {
            return;
        }
        self.picture.resize(width * lines, 0);
        let grabbed = match self.video_input {
            VideoInput::None => false,
            VideoInput::ColourBars => {
                video_in::colour_bars(self.video_frames, width, lines, &mut self.picture);
                true
            }
            VideoInput::Camera => self
                .video_source
                .as_ref()
                .is_some_and(|s| s.grab(width, lines, &mut self.picture)),
        };
        if !grabbed {
            self.picture.fill(0);
        }
        let row_bytes = width * format.bytes_per_pixel();
        for (y, src) in self.picture.chunks_exact(width).enumerate() {
            let row = start + y * stride;
            video_in::convert_row(format, src, &mut self.vram[row..row + row_bytes]);
        }
    }

    /// The window of the video input on the screen, in pixels: x0, y0, x1, y1, the last two
    /// excluded. The VIn registers count as the display's: horizontally from HAL in units of 2
    /// pixels (1 with a 16-bit video buffer or screen), vertically from VAL in half lines (lines
    /// when interlaced).
    fn video_window(&self, width: usize, height: usize) -> Option<[usize; 4]> {
        if self.dac_ctrl & DAC_VIDEO_ON == 0 {
            return None;
        }
        let hal = self.reg(R_HAL, 12) as isize;
        let val = self.reg(R_VAL, 12) as isize;
        let k = if self.dac_ctrl & DAC_VIDEO_16 != 0 || self.dac_ctrl & 7 == 4 {
            1
        } else {
            2
        };
        let half = u32::from(self.reg(R_SCAN_CTL, 1) == 0);
        let x0 = ((self.reg(R_VIN_HAL, 12) as isize + 1 - hal).max(0) * k) as usize;
        let x1 = ((self.reg(R_VIN_HFP, 12) as isize + 1 - hal) * k).clamp(0, width as isize);
        let y0 = ((self.reg(R_VIN_VAL, 12) as isize - val).max(0) >> half) as usize;
        let y1 = ((self.reg(R_VIN_VFP, 12) as isize - val) >> half).clamp(0, height as isize);
        let (x1, y1) = (x1 as usize, y1 as usize);
        (x0 < x1 && y0 < y1).then_some([x0, y0, x1, y1])
    }

    /// The video input's picture over the screen, in its window
    fn render_video(&self, geo: &Geometry, buf: &mut [u8]) {
        let Some([x0, y0, x1, y1]) = self.video_window(geo.width, geo.height) else {
            return;
        };
        let bpp = self.bpp();
        let stride = self.video_stride();
        let double = self.reg(R_VIN_DOUBLE, 1);
        for y in y0..y1 {
            let fb = geo.base + y * geo.stride;
            let row = self.video_buf() + ((y - y0) >> double) * stride;
            let line = &mut buf[y * geo.width * 4..(y + 1) * geo.width * 4];
            for x in x0..x1 {
                // Below 16 bits, only where the screen has a key colour
                if bpp <= 8 {
                    let bit = x * bpp;
                    let Some(&byte) = self.vram.get(fb + bit / 8) else {
                        continue;
                    };
                    let v = (usize::from(byte) >> (8 - bpp - (bit & 7))) & ((1 << bpp) - 1);
                    if self.clut_key[((v << (8 - bpp)) | (0xFF >> bpp)) & 0xFF] == 0 {
                        continue;
                    }
                }
                let i = x - x0;
                let px = if self.dac_ctrl & DAC_VIDEO_16 != 0 {
                    let Some(b) = self.vram.get(row + i * 2..row + i * 2 + 2) else {
                        continue;
                    };
                    let c = u16::from_be_bytes([b[0], b[1]]);
                    let expand = |v: u16| ((v & 0x1F) as u8) << 3 | ((v & 0x1F) as u8) >> 2;
                    [expand(c >> 10), expand(c >> 5), expand(c), 0xFF]
                } else {
                    let Some(&v) = self.vram.get(row + i) else {
                        continue;
                    };
                    [v, v, v, 0xFF]
                };
                line[x * 4..x * 4 + 4].copy_from_slice(&px);
            }
        }
    }

    /// A register of `n` bits, from the offset of its bit 0
    fn reg(&self, offset: usize, n: usize) -> usize {
        (0..n).fold(0, |v, i| v | usize::from(self.bits[offset / 4 + i]) << i)
    }

    /// The VBL interrupt, to the PSC, which the video input's shares
    pub fn get_irq(&self) -> bool {
        (self.vbl && self.bits[R_VBL_ENB / 4]) || (self.vdc_pending && self.bits[R_VDC_ENB / 4])
    }

    /// Refresh rate of the monitor, in Hz
    fn refresh_rate(&self) -> Ticks {
        match self.monitor {
            MacMonitor::RGB12 | MacMonitor::VGA => 60,
            MacMonitor::HiRes14 => 67,
            _ => 75,
        }
    }

    /// The sense lines. The ROM drives one line low at a time through Sense2-0:
    /// 001 none, 101 line A, 011 line B, 000 line C.
    fn read_sense(&self) -> u8 {
        let msense = self.monitor.sense();
        match self.reg(R_SENSE0, 1) | self.reg(R_SENSE1, 1) << 1 | self.reg(R_SENSE2, 1) << 2 {
            0b101 => msense[1],
            0b011 => msense[2],
            0b000 => msense[3],
            _ => msense[0],
        }
    }

    /// Depth in bits per pixel, from Sebastian's control register
    fn bpp(&self) -> usize {
        match self.dac_ctrl & 7 {
            d @ 0..=4 => 1 << d,
            _ => 32,
        }
    }

    /// Size of the picture: the monitor's, until the timing is programmed
    fn size(&self) -> (usize, usize) {
        let hal = self.reg(R_HAL, 12);
        let hfp = self.reg(R_HFP, 12);
        let val = self.reg(R_VAL, 12);
        let vfp = self.reg(R_VFP, 12);
        let width = hfp.saturating_sub(hal) * 2;
        let mut height = vfp.saturating_sub(val);
        if self.reg(R_SCAN_CTL, 1) == 0 {
            height /= 2;
        }
        if width == 0 || height == 0 || width > MAX_WIDTH || height > MAX_HEIGHT {
            (self.monitor.width(), self.monitor.height())
        } else {
            (width, height)
        }
    }

    /// Geometry of the programmed video mode, if it is on
    fn geometry(&self) -> Option<Geometry> {
        let (width, height) = self.size();
        // Interlaced, the two fields are in alternate rows
        let stride = (self.reg(R_ROW_WORDS, 8) * 32) >> self.reg(R_SCAN_CTL, 1);
        let base = self.reg(R_BASE_ADDR, 9) * 32;
        if self.reg(R_ENABLE, 1) == 0 || stride == 0 {
            return None;
        }
        Some(Geometry {
            width,
            height,
            stride,
            base,
        })
    }

    /// Line being scanned: the active lines, then about 5% for the blanking
    fn cur_line(&self, bus_frequency: Ticks) -> usize {
        let (_, height) = self.size();
        let total = height + height / 20 + 2;
        let frame = bus_frequency / self.refresh_rate();
        (self.frame_ticks as usize * total / frame as usize) % total
    }

    /// The RGBA pixel of each of the N colours of a depth below 16 bits. These
    /// are the top entries of the CLUT: a pixel v of b bits is entry
    /// (v << (8 - b)) | ($FF >> b). On a monochrome monitor, they are grey (the
    /// blue channel).
    fn palette_lut<const N: usize>(&self) -> [[u8; 4]; N] {
        let bits = N.trailing_zeros();
        let color = self.monitor.has_color();
        std::array::from_fn(|v| {
            let i = ((v << (8 - bits)) | (0xFF >> bits)) & 0xFF;
            let [r, g, b] = [self.clut[i * 3], self.clut[i * 3 + 1], self.clut[i * 3 + 2]];
            if color {
                [r, g, b, 0xFF]
            } else {
                [b, b, b, 0xFF]
            }
        })
    }

    /// Renders the currently displayed frame to the target DisplayBuffer
    pub fn render_to(&self, buf: &mut DisplayBuffer) {
        let Some(geo) = self.geometry() else {
            buf.set_size(self.monitor.width(), self.monitor.height());
            buf.fill(0);
            return;
        };
        buf.set_size(geo.width, geo.height);

        let rowbytes = (geo.width * self.bpp()).div_ceil(8);
        match self.bpp() {
            1 => self.render_indexed::<2>(&geo, rowbytes, buf),
            2 => self.render_indexed::<4>(&geo, rowbytes, buf),
            4 => self.render_indexed::<16>(&geo, rowbytes, buf),
            8 => self.render_indexed::<256>(&geo, rowbytes, buf),
            // Direct colour, x-5-5-5
            16 => self.render_lines(&geo, rowbytes, buf, |fb, line| {
                let expand = |v: u16| ((v & 0x1F) as u8) << 3 | ((v & 0x1F) as u8) >> 2;
                for (px, src) in line.chunks_exact_mut(4).zip(fb.chunks_exact(2)) {
                    let c = u16::from_be_bytes([src[0], src[1]]);
                    px.copy_from_slice(&[expand(c >> 10), expand(c >> 5), expand(c), 0xFF]);
                }
            }),
            // Direct colour, x-8-8-8
            _ => self.render_lines(&geo, rowbytes, buf, |fb, line| {
                for (px, src) in line.chunks_exact_mut(4).zip(fb.chunks_exact(4)) {
                    px.copy_from_slice(&[src[1], src[2], src[3], 0xFF]);
                }
            }),
        }
        self.render_video(&geo, buf);
    }

    /// Renders the visible lines of pixels of log2(N) bits through the CLUT
    fn render_indexed<const N: usize>(&self, geo: &Geometry, rowbytes: usize, buf: &mut [u8]) {
        let lut = self.palette_lut::<N>();
        self.render_lines(geo, rowbytes, buf, |fb, line| {
            render_packed(fb, line, &lut);
        });
    }

    /// Renders the visible lines, each from the `rowbytes` of VRAM it starts at.
    /// Lines past the end of the VRAM stay black.
    fn render_lines(
        &self,
        geo: &Geometry,
        rowbytes: usize,
        buf: &mut [u8],
        mut render_line: impl FnMut(&[u8], &mut [u8]),
    ) {
        for (y, line) in buf.chunks_exact_mut(geo.width * 4).enumerate() {
            let row = geo.base + y * geo.stride;
            let Some(fb) = self.vram.get(row..row + rowbytes) else {
                line.fill(0);
                continue;
            };
            render_line(fb, line);
        }
    }

    pub fn render(&mut self) -> Result<()> {
        // We have to move the renderer so we don't upset the borrow checker.
        let mut renderer = std::mem::take(&mut self.renderer);
        self.render_to(renderer.buffer_mut());
        self.renderer = renderer;
        self.renderer.update()?;
        Ok(())
    }

    /// Offset in `vram` of an offset in the VRAM window. With 1 MB, bank B at
    /// $10 0000 is the upper half of the VRAM, which also shows after bank A.
    fn vram_index(&self, offset: Address) -> Option<usize> {
        let offset = offset as usize;
        let half = self.vram.len() / 2;
        if offset < self.vram.len() {
            Some(offset)
        } else if self.vram.len() < VRAM_SIZES[1] && (0x10_0000..0x10_0000 + half).contains(&offset)
        {
            Some(offset - 0x10_0000 + half)
        } else {
            None
        }
    }

    /// Moves to the next byte of the CLUT, four per entry, or of the video table, three
    fn dac_step(&mut self) {
        self.dac_step += 1;
        if self.dac_step
            == if self.dac_ctrl & DAC_VIDEO_TABLE != 0 {
                3
            } else {
                4
            }
        {
            self.dac_step = 0;
            self.dac_index = self.dac_index.wrapping_add(1);
        }
    }

    fn dac_read(&mut self, offset: Address) -> u8 {
        match offset & 0x30 {
            0x00 => {
                self.dac_step = 0;
                self.dac_index
            }
            0x10 => {
                let i = usize::from(self.dac_index);
                let val = match self.dac_step {
                    3 => self.clut_key[i],
                    s if self.dac_ctrl & DAC_VIDEO_TABLE != 0 => {
                        self.video_table[i * 3 + usize::from(s)]
                    }
                    s => self.clut[i * 3 + usize::from(s)],
                };
                self.dac_step();
                val
            }
            0x20 => self.dac_ctrl,
            _ => 0,
        }
    }

    fn dac_write(&mut self, offset: Address, val: u8) {
        match offset & 0x30 {
            0x00 => {
                self.dac_index = val;
                self.dac_step = 0;
            }
            0x10 => {
                let i = usize::from(self.dac_index);
                match self.dac_step {
                    3 => self.clut_key[i] = val,
                    s if self.dac_ctrl & DAC_VIDEO_TABLE != 0 => {
                        self.video_table[i * 3 + usize::from(s)] = val;
                    }
                    s => self.clut[i * 3 + usize::from(s)] = val,
                }
                self.dac_step();
            }
            0x20 => self.dac_ctrl = val,
            _ => (),
        }
    }

    fn reg_read(&self, offset: Address, bus_frequency: Ticks) -> bool {
        let reg = offset as usize & !3;
        match reg {
            R_VBL_INT => self.vbl,
            R_VDC_INT => !self.vdc_pending,
            R_READ_SENSE..=0x08B => self.read_sense() >> ((reg - R_READ_SENSE) / 4) & 1 != 0,
            R_CUR_LINE..=0x6EF => self.cur_line(bus_frequency) >> ((reg - R_CUR_LINE) / 4) & 1 != 0,
            _ => self.bits[reg / 4],
        }
    }

    fn reg_write(&mut self, offset: Address, val: bool) {
        let reg = offset as usize & !3;
        self.bits[reg / 4] = val;
        // Writing 0 clears the VBL interrupt, and the video input's
        if reg == R_VBL_CLR && !val {
            self.vbl = false;
        }
        if reg == R_VDC_CLR && !val {
            self.vdc_pending = false;
        }
    }

    /// A byte of the I/O space at an offset from $5000 0000, at the frequency of
    /// the bus, which the current line is counted in
    pub fn read_io(&mut self, offset: Address, bus_frequency: Ticks) -> Option<u8> {
        match offset {
            // The register bits are on D0
            REGS..=REGS_END if offset & 3 == 3 => {
                Some(u8::from(self.reg_read(offset - REGS, bus_frequency)))
            }
            REGS..=REGS_END => Some(0),
            VRAM..=VRAM_END => Some(self.vram_index(offset - VRAM).map_or(0, |i| self.vram[i])),
            CLOCK..=CLOCK_END => Some(self.clock_regs[(offset as usize >> 4) & 3]),
            // Sebastian is on D31-D24
            DAC..=DAC_END if offset & 3 == 0 => Some(self.dac_read(offset - DAC)),
            DAC..=DAC_END => Some(0),
            _ => None,
        }
    }

    pub fn write_io(&mut self, offset: Address, val: u8) -> Option<()> {
        match offset {
            REGS..=REGS_END if offset & 3 == 3 => self.reg_write(offset - REGS, val & 1 != 0),
            VRAM..=VRAM_END => {
                if let Some(i) = self.vram_index(offset - VRAM) {
                    self.vram[i] = val;
                }
            }
            CLOCK..=CLOCK_END => self.clock_regs[(offset as usize >> 4) & 3] = val,
            DAC..=DAC_END if offset & 3 == 0 => self.dac_write(offset - DAC, val),
            REGS..=REGS_END | DAC..=DAC_END => (),
            _ => return None,
        }
        Some(())
    }
}

fn fits_civic(mac: MacModel) -> bool {
    mac.has_built_in(DeviceModel::CivicVideo)
}

/// Civic, on the Quadra 840AV
pub const INFO: ModelInfo = ModelInfo {
    fits: fits_civic,
    fixed: true,
    ..ModelInfo::base(
        DeviceModel::CivicVideo,
        "Built-in video",
        BusKind::BuiltIn,
        FunctionInfo::Display(DisplayInfo {
            monitors: MONITORS,
            // The 14" high-res
            default_monitor: 1,
            vram_sizes: VRAM_SIZES,
            // 1 MB
            default_vram_size: 0,
        }),
    )
};

impl DeviceOps for Civic {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Display(DisplayConfig {
            monitor: self.chosen_monitor,
            vram_size: self.chosen_vram_size,
        })
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Display(self)
    }

    fn debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        self.get_debug_properties()
    }
}

impl DisplayFunction for Civic {
    fn status(&self) -> DisplayStatus {
        DisplayStatus {
            connected: self.monitor != MacMonitor::NoMonitor,
        }
    }

    fn blank(&mut self) -> Result<()> {
        self.vram.fill(0);
        self.render()?;
        Ok(())
    }

    fn frames(&self) -> FrameReceiver {
        self.renderer.get_receiver()
    }
}

impl BusMember<Address> for Civic {
    /// The VRAM, by its offset in the window: for the views of the memory
    fn read(&mut self, addr: Address) -> Option<u8> {
        self.vram_index(addr).map(|i| self.vram[i])
    }

    fn write(&mut self, addr: Address, val: u8) -> Option<()> {
        let i = self.vram_index(addr)?;
        self.vram[i] = val;
        Some(())
    }
}

impl Tickable<&dyn EmuContext> for Civic {
    fn tick(&mut self, ticks: Ticks, ctx: &dyn EmuContext) -> Result<Ticks> {
        let frame = ctx.bus_frequency() / self.refresh_rate();
        self.frame_ticks += ticks;
        if self.frame_ticks >= frame {
            self.frame_ticks %= frame;
            if self.renderer.frame_wanted() {
                self.render()?;
            }
            self.vbl = true;
        }

        // The video input, at the rate of the decoder's standard
        let picture = ctx.bus_frequency()
            / if self.video_chips.fields_50hz() {
                25
            } else {
                30
            };
        self.video_ticks += ticks;
        if self.video_ticks >= picture {
            self.video_ticks %= picture;
            let capturing = self.capturing() && self.video_input != VideoInput::None;
            if let Some(source) = &self.video_source {
                source.set_active(capturing);
            }
            if capturing {
                self.capture();
                self.video_frames += 1;
                self.vdc_pending = true;
            }
        }
        Ok(ticks)
    }
}

impl Debuggable for Civic {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_bool, dbgprop_byte, dbgprop_byte_bin, dbgprop_enum, dbgprop_long};
        use crate::{dbgprop_str, dbgprop_string, dbgprop_udec};

        let geo = self.geometry();
        vec![
            dbgprop_enum!("Monitor", self.monitor),
            dbgprop_udec!("Bits per pixel", self.bpp()),
            if let Some(geo) = geo.as_ref() {
                dbgprop_string!("Resolution", format!("{}x{}", geo.width, geo.height))
            } else {
                dbgprop_str!("Resolution", "Off")
            },
            dbgprop_long!("Screen base", self.reg(R_BASE_ADDR, 9) as u32 * 32),
            dbgprop_long!("Row bytes", self.reg(R_ROW_WORDS, 8) as u32 * 32),
            dbgprop_byte_bin!("Monitor sense", self.read_sense()),
            dbgprop_byte!("Sebastian control", self.dac_ctrl),
            dbgprop_udec!("CLUT index", self.dac_index),
            dbgprop_bool!("VBL IRQ enable", self.bits[R_VBL_ENB / 4]),
            dbgprop_bool!("VBL IRQ", self.vbl),
        ]
    }
}

impl Display for Civic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Civic video controller")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUS: Ticks = 40_000_000;

    fn write_reg(civic: &mut Civic, reg: usize, n: usize, val: usize) {
        for i in 0..n {
            let offset = REGS + (reg + 4 * i) as Address;
            civic.write_io(offset + 3, ((val >> i) & 1) as u8).unwrap();
        }
    }

    #[test]
    fn sense_lines_one_driven_at_a_time() {
        let mut civic = Civic::new(MacMonitor::HiRes14, VRAM_SIZES[0]);
        let read = |civic: &mut Civic| {
            (0..3).fold(0, |v, i| {
                let offset = REGS + (R_READ_SENSE + 4 * i) as Address + 3;
                v | civic.read_io(offset, BUS).unwrap() << i
            })
        };
        // The 13" has line C grounded
        assert_eq!(read(&mut civic), 0b110);
        // Line A driven low
        write_reg(&mut civic, R_SENSE0, 3, 0b101);
        assert_eq!(read(&mut civic), 0b010);
    }

    #[test]
    fn video_input_captures_into_bank_b() {
        use crate::mac::iic::IicBus;

        let mut civic = Civic::new(MacMonitor::HiRes14, VRAM_SIZES[0]);
        civic.set_video_input(VideoInput::ColourBars, None);
        // The scaler: running, 16-bit RGB, 320 x 240
        let chips = &mut civic.video_chips;
        assert!(chips.start(0xB8));
        for b in [0x00, 0x10, 0x40, 0, 0, 0x01, 0xF1] {
            chips.write(b);
        }
        write_reg(&mut civic, R_VDC_CLK, 1, 0);
        assert!(civic.capturing());
        civic.capture();
        // The first bar, 75% white
        let start = 0x8_0000 + VIDEO_BUF;
        assert_eq!(civic.vram[start..start + 2], [0x5E, 0xF7]);
        // The last, black, and nothing past the picture's width
        assert_eq!(civic.vram[start + 638..start + 642], [0, 0, 0, 0]);

        // The picture's interrupt, active low, on the VBL's line
        civic.vdc_pending = true;
        write_reg(&mut civic, R_VDC_ENB, 1, 1);
        assert!(civic.get_irq());
        assert_eq!(civic.read_io(REGS + R_VDC_INT as Address + 3, BUS), Some(0));
        write_reg(&mut civic, R_VDC_CLR, 1, 0);
        assert!(!civic.get_irq());
    }

    #[test]
    fn video_window_shows_on_key_colours() {
        let mut civic = Civic::new(MacMonitor::HiRes14, VRAM_SIZES[0]);
        // 640 x 480 at 8 bits, rows of 640 bytes
        write_reg(&mut civic, R_ENABLE, 1, 1);
        write_reg(&mut civic, R_HAL, 12, 100);
        write_reg(&mut civic, R_HFP, 12, 420);
        write_reg(&mut civic, R_VAL, 12, 40);
        write_reg(&mut civic, R_VFP, 12, 1000);
        write_reg(&mut civic, R_ROW_WORDS, 8, 20);
        civic.dac_ctrl = 3 | DAC_VIDEO_ON;
        // The window from pixel 20 to 40 across, lines 10 to 20
        write_reg(&mut civic, R_VIN_HAL, 12, 109);
        write_reg(&mut civic, R_VIN_HFP, 12, 119);
        write_reg(&mut civic, R_VIN_VAL, 12, 60);
        write_reg(&mut civic, R_VIN_VFP, 12, 80);
        assert_eq!(civic.video_window(640, 480), Some([20, 10, 40, 20]));
        // Grey 200 in the buffer, colour 5 a key colour, 6 not
        let start = 0x8_0000 + VIDEO_BUF;
        civic.vram[start..start + 1024].fill(200);
        civic.clut_key[5] = 1;
        civic.vram[10 * 640 + 20] = 5;
        civic.vram[10 * 640 + 21] = 6;
        let mut buf = DisplayBuffer::new(640usize, 480usize);
        civic.render_to(&mut buf);
        let px = |x: usize, y: usize| buf[(y * 640 + x) * 4];
        assert_eq!(px(20, 10), 200);
        assert_ne!(px(21, 10), 200);
    }

    #[test]
    fn bank_b_is_the_upper_half_of_1mb() {
        let mut civic = Civic::new(MacMonitor::HiRes14, VRAM_SIZES[0]);
        civic.write_io(VRAM + 0x10_0000, 0x5A).unwrap();
        assert_eq!(civic.vram[0x8_0000], 0x5A);
        assert_eq!(civic.read_io(VRAM + 0x8_0000, BUS), Some(0x5A));
        // Past bank B, nothing
        assert_eq!(civic.read_io(VRAM + 0x18_0000, BUS), Some(0));
    }

    #[test]
    fn clut_has_four_bytes_per_entry() {
        let mut civic = Civic::new(MacMonitor::HiRes14, VRAM_SIZES[0]);
        civic.write_io(DAC, 0xFF).unwrap();
        for val in [1, 2, 3, 4, 5] {
            civic.write_io(DAC + 0x10, val).unwrap();
        }
        assert_eq!(civic.clut[0xFF * 3..], [1, 2, 3]);
        assert_eq!(civic.clut_key[0xFF], 4);
        // Entry 0 has the next byte
        assert_eq!(civic.clut[0], 5);
    }

    #[test]
    fn one_bit_pixels_use_the_top_of_the_clut() {
        let mut civic = Civic::new(MacMonitor::HiRes14, VRAM_SIZES[0]);
        civic.clut[0x7F * 3] = 0x11;
        civic.clut[0xFF * 3] = 0x22;
        let lut = civic.palette_lut::<2>();
        assert_eq!(lut[0][0], 0x11);
        assert_eq!(lut[1][0], 0x22);
    }
}
