//! CRT video handling module
//!
//! Code here deals with the timings of the CRTs and video circuitry of the original
//! compact Macs (128K, 512K, SE, Classic).
//!
//! ## Timing
//! Video runs off a 15.667 MHz pixel clock, which is a multiple of 2 from the CPU
//! clock.
//! Many clocks and timings are branched off (with divisors) from the pixel clock
//! or synced to the blanking periods. For example:
//!  - A sound sample is loaded on HBlank.
//!  - Disk drive spindle motor speed PWM is loaded on HBlank.
//!
//! The effective screen refresh rate is 60.14 Hz.
//!
//! ## Shared RAM access for frame buffer
//! The video framebuffer lives in main system RAM. This means access to the RAM is
//! shared between the audio/video circuitry and the main CPU. While the video
//! circuitry is accessing the RAM, the memory controller de-asserts DTACK if the
//! CPU accesses RAM, making the CPU insert wait states.
//!
//! ## Frame buffer layout
//! The framebuffer has a simple 1-bit-per-pixel layout. The MSbit is the left-most
//! pixel. A zero indicates a white pixel, a one indicates a black pixel.
//!
//! ## Frame Layout
//!  - VBlank: 28 lines (0 to 27)
//!  - Visible Area: 342 lines (28 to 369)
//!  - Visible dots: 512 dots per scanline (only in the visible area)
//!  - HBlank: 192 dots per scanline (at the end of each scanline)
//!
//! +------------------------------- CRT Frame -------------------------------+
//! |                              VBlank (28 lines)                          |
//! |   +------------------------------- Scanline 0 ------------------------+ |
//! |   |        No Visible Dots (VBlank)        | HBlank (192 dots)        | |
//! |   +------------------------------- Scanline 1 ------------------------+ |
//! |   |        No Visible Dots (VBlank)        | HBlank (192 dots)        | |
//! |   +------------------------------- Scanline 2 ------------------------+ |
//! |   |        No Visible Dots (VBlank)        | HBlank (192 dots)        | |
//! |   ... (28 total lines of vertical blanking)                             |
//! |   +------------------------------- Scanline 27 -----------------------+ |
//! |   |        No Visible Dots (VBlank)        | HBlank (192 dots)        | |
//! |                             Visible Area (342 lines)                    |
//! |   +------------------------------- Scanline 28 -----------------------+ |
//! |   |      Visible (512 dots)             | HBlank (192 dots)           | |
//! |   +------------------------------- Scanline 29 -----------------------+ |
//! |   |      Visible (512 dots)             | HBlank (192 dots)           | |
//! |   +------------------------------- Scanline 30 -----------------------+ |
//! |   |      Visible (512 dots)             | HBlank (192 dots)           | |
//! |                                                                         |
//! |   ... (repeat for 342 visible lines)                                    |
//! |                                                                         |
//! |   +------------------------------- Scanline 369 ----------------------+ |
//! |   |      Visible (512 dots)             | HBlank (192 dots)           | |
//! +-------------------------------------------------------------------------+

use crate::bus::Address;
use crate::debuggable::Debuggable;
use crate::devices::{
    BusKind, DeviceModel, DeviceOps, DisplayConfig, DisplayFunction, DisplayInfo, DisplayStatus,
    FunctionConfig, FunctionInfo, FunctionMut, ModelInfo,
};
use crate::mac::MacModel;
use crate::renderer::channel::ChannelRenderer;
use crate::renderer::{FrameReceiver, render_packed};
use crate::tickable::{Tickable, Ticks};
use crate::types::LatchingEvent;

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Visible dots in one scanline
const H_VISIBLE_DOTS: usize = 512;

/// Length of HBlank, in dots.
const HBLANK_DOTS: usize = 192;

/// Total scanline length, including HBlank, in dots.
const H_DOTS: usize = H_VISIBLE_DOTS + HBLANK_DOTS;

/// Visible lines in one frame
const V_VISIBLE_LINES: usize = 342;

/// Length of VBlank, in lines.
const VBLANK_LINES: usize = 28;

/// Total scanlines, including VBlank.
const V_LINES: usize = V_VISIBLE_LINES + VBLANK_LINES;

/// Total dots in one frame, including blanking periods.
const FRAME_DOTS: usize = H_DOTS * V_LINES;

/// Total visible dots in one frame.
const FRAME_VISIBLE_DOTS: usize = H_VISIBLE_DOTS * V_VISIBLE_LINES;

/// Offset in dots of where the visible area begins.
const FRAME_VISIBLE_OFFSET: usize = VBLANK_LINES * H_DOTS;

/// Size (in bytes) of a single framebuffer.
pub const FRAMEBUFFER_SIZE: usize = FRAME_DOTS / 8;

/// Offset of main framebuffer (from END of RAM)
pub const FRAMEBUFFER_MAIN_OFFSET: Address = 0xD900;

/// Offset of alternate framebuffer (from END of RAM)
pub const FRAMEBUFFER_ALT_OFFSET: Address = 0x5900;

/// CRT/video circuitry state
#[derive(Serialize, Deserialize)]
pub struct Video {
    #[serde(skip)]
    renderer: ChannelRenderer,

    /// Absolute beam position
    dots: Ticks,

    /// Latch for entered VBlank
    event_vblank: LatchingEvent,

    /// Latch for entered HBlank
    event_hblank: LatchingEvent,

    /// Primary and alternate framebuffer
    pub framebuffers: [Vec<u8>; 2],

    /// Video page to be used by video circuitry
    /// (true = main, false = alternate)
    /// (lives in VIA, copied here)
    pub framebuffer_select: bool,

    /// Debug mode: both framebuffers
    pub debug_framebuffers: bool,
}

impl Video {
    /// Tests if currently in any blanking period.
    pub fn in_blanking_period(&self) -> bool {
        self.in_hblank() || self.in_vblank()
    }

    /// Tests if currently in VBlank period.
    pub fn in_vblank(&self) -> bool {
        self.dots < FRAME_VISIBLE_OFFSET as u64
    }

    /// Tests if currently in HBlank period (also during VBlank)
    pub fn in_hblank(&self) -> bool {
        self.dots % H_DOTS as u64 >= H_VISIBLE_DOTS as u64
    }

    /// Dots until the next start or end of a blanking period
    fn dots_to_edge(&self) -> u64 {
        let x = self.dots % H_DOTS as u64;
        let h = if x < H_VISIBLE_DOTS as u64 {
            H_VISIBLE_DOTS as u64 - x
        } else {
            H_DOTS as u64 - x
        };
        let v = if self.dots < FRAME_VISIBLE_OFFSET as u64 {
            FRAME_VISIBLE_OFFSET as u64 - self.dots
        } else {
            FRAME_DOTS as u64 - self.dots
        };
        h.min(v)
    }

    /// CPU cycles (two dots each) up to the one that reaches the next
    /// blanking edge
    pub fn cycles_to_edge(&self) -> Ticks {
        self.dots_to_edge().div_ceil(2)
    }

    /// The memory controller runs RAM cycles of 4 CPU clocks (8 dots) back
    /// to back, on a grid that starts with every line. The video circuitry
    /// takes some of them to read the screen or the sound buffer, and the
    /// CPU gets the others. The start of a line:
    ///
    ///   dot in the line   0       8       16      24      32      40
    ///                     +-------+-------+-------+-------+-------+----
    ///   SE, visible       |  CPU  | video |  CPU  |  CPU  |  CPU  | video
    ///   Plus, visible     |  CPU  | video |  CPU  | video |  CPU  | video
    ///   blanking          |  CPU  |  CPU  |  CPU  |  CPU  |  CPU  |  CPU
    ///
    /// A video cycle reads two words of the screen on the SE, so one in four
    /// is enough, and one word on the Plus (Designing Cards and Drivers for
    /// the Macintosh II and Macintosh SE, 1987, chapter 12, "RAM"). On every
    /// line, the last RAM cycle (dots 696 to 703) reads the sound buffer.
    ///
    /// A RAM access gets the first CPU cycle that starts at or after its own
    /// start, and ends with it. It takes 4 clocks, plus one wait state for
    /// each clock it waits for that cycle. On a visible line of the SE, an
    /// access that starts at dot 2 skips the video cycle at dot 8, gets the
    /// one at dot 16 and ends at dot 24. That is 11 clocks, 7 of them wait
    /// states.
    ///
    /// Returns the CPU clocks from now to the end of the RAM cycle that an
    /// access starting `cycles` clocks from now gets, on the SE and Classic.
    pub fn se_ram_cycle_end(&self, cycles: Ticks) -> Ticks {
        let mut dots = (self.dots + 2 * cycles).next_multiple_of(8);
        while Self::ram_cycle_for_se_video(dots % FRAME_DOTS as u64) {
            dots += 8;
        }
        (dots + 8 - self.dots) / 2
    }

    /// On the Macintosh SE and Classic: whether the RAM cycle that starts at
    /// `dots` is for the video circuitry, to read the screen or the sound
    /// buffer (see se_ram_cycle_end())
    fn ram_cycle_for_se_video(dots: u64) -> bool {
        let x = dots % H_DOTS as u64;
        let visible = dots >= FRAME_VISIBLE_OFFSET as u64 && x < H_VISIBLE_DOTS as u64;
        (visible && x % 32 == 8) || x == H_DOTS as u64 - 8
    }

    /// The same as se_ram_cycle_end(), on the Macintosh 128K, 512K and Plus,
    /// whose video takes every other RAM cycle of a visible line
    pub fn plus_ram_cycle_end(&self, cycles: Ticks) -> Ticks {
        let mut dots = (self.dots + 2 * cycles).next_multiple_of(8);
        while Self::ram_cycle_for_plus_video(dots % FRAME_DOTS as u64) {
            dots += 8;
        }
        (dots + 8 - self.dots) / 2
    }

    /// On the Macintosh 128K, 512K and Plus: whether the RAM cycle that starts
    /// at `dots` is for the video circuitry, to read the screen or the sound
    /// buffer (see se_ram_cycle_end())
    fn ram_cycle_for_plus_video(dots: u64) -> bool {
        let x = dots % H_DOTS as u64;
        let visible = dots >= FRAME_VISIBLE_OFFSET as u64 && x < H_VISIBLE_DOTS as u64;
        (visible && x % 16 == 8) || x == H_DOTS as u64 - 8
    }

    /// On the Macintosh 128K, 512K and Plus: CPU clocks from now to the end
    /// of an SCC access starting `cycles` clocks from now. The SCC does not
    /// use the RAM, but its access ends with a RAM cycle that is the CPU's on
    /// a visible line, such as the one at dot 0 or 16 (see
    /// se_ram_cycle_end()), in the blanking too. It takes at least one wait
    /// state.
    pub fn plus_scc_cycle_end(&self, cycles: Ticks) -> Ticks {
        let dots = (self.dots + 2 * cycles + 2).next_multiple_of(16) + 8;
        (dots - self.dots) / 2
    }

    /// Gets the current active scanline
    pub fn get_scanline(&self) -> usize {
        (self.dots / H_DOTS as u64).try_into().unwrap()
    }

    /// Gets the current scanline, offset from the top of the visible frame.
    pub fn get_visible_scanline(&self) -> Option<usize> {
        if self.in_vblank() {
            None
        } else {
            Some(self.get_scanline() - VBLANK_LINES)
        }
    }

    /// Reads and clears 'entered vblank' latch
    pub fn get_clr_vblank(&mut self) -> bool {
        self.event_vblank.get_clear()
    }

    /// Reads and clears 'entered hblank' latch
    pub fn get_clr_hblank(&mut self) -> bool {
        self.event_hblank.get_clear()
    }

    #[inline(always)]
    fn render_buf_to<const LINE_LIMIT: usize, const LINE_OFFSET: usize>(
        fb: &[u8],
        buf: &mut [u8],
        white: u8,
        black: u8,
    ) {
        // A line limit puts the lines side by side with those of another
        // framebuffer, in a buffer twice as wide
        const { assert!(LINE_LIMIT == 0 || LINE_LIMIT == H_VISIBLE_DOTS) };
        let out_width = if LINE_LIMIT > 0 {
            LINE_LIMIT * 2
        } else {
            H_VISIBLE_DOTS
        };
        let lut = [[white, white, white, 0xFF], [black, black, black, 0xFF]];
        for (line, fb_line) in fb[..FRAME_VISIBLE_DOTS / 8]
            .chunks_exact(H_VISIBLE_DOTS / 8)
            .enumerate()
        {
            let start = (line * out_width + LINE_OFFSET) * 4;
            render_packed(fb_line, &mut buf[start..start + H_VISIBLE_DOTS * 4], &lut);
        }
    }

    /// Prepares the image and sends it to the frontend renderer
    pub fn render(&mut self) -> Result<()> {
        const WHITE: u8 = 0xEE;
        const DIM: u8 = 0x99;
        const BLACK: u8 = 0x22;

        let renderer = &mut self.renderer;
        let buf = renderer.buffer_mut();

        if self.debug_framebuffers {
            buf.set_size(H_VISIBLE_DOTS * 2, V_VISIBLE_LINES);
            Self::render_buf_to::<{ H_VISIBLE_DOTS }, 0>(
                &self.framebuffers[0],
                buf,
                if !self.framebuffer_select { WHITE } else { DIM },
                BLACK,
            );
            Self::render_buf_to::<{ H_VISIBLE_DOTS }, { H_VISIBLE_DOTS }>(
                &self.framebuffers[1],
                buf,
                if self.framebuffer_select { WHITE } else { DIM },
                BLACK,
            );
        } else {
            buf.set_size(H_VISIBLE_DOTS, V_VISIBLE_LINES);

            let fb = if !self.framebuffer_select {
                &self.framebuffers[0]
            } else {
                &self.framebuffers[1]
            };
            Self::render_buf_to::<0, 0>(fb, buf, WHITE, BLACK);
        }

        renderer.update()?;

        Ok(())
    }
}

impl Default for Video {
    fn default() -> Self {
        Self {
            renderer: ChannelRenderer::default(),
            dots: 0,
            event_vblank: LatchingEvent::default(),
            event_hblank: LatchingEvent::default(),
            framebuffers: [vec![0xFF; FRAMEBUFFER_SIZE], vec![0xFF; FRAMEBUFFER_SIZE]],
            framebuffer_select: false,
            debug_framebuffers: false,
        }
    }
}

fn fits(mac: MacModel) -> bool {
    mac.has_built_in(DeviceModel::CompactVideo)
}

pub const INFO: ModelInfo = ModelInfo {
    fits,
    fixed: true,
    ..ModelInfo::base(
        DeviceModel::CompactVideo,
        "Built-in video",
        BusKind::BuiltIn,
        FunctionInfo::Display(DisplayInfo {
            // The screen is the machine's own
            monitors: &[],
            default_monitor: 0,
            vram_sizes: &[],
            default_vram_size: 0,
        }),
    )
};

impl DeviceOps for Video {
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

impl DisplayFunction for Video {
    fn status(&self) -> DisplayStatus {
        DisplayStatus { connected: true }
    }

    /// Blanks the display and sends an update to the renderer.
    fn blank(&mut self) -> Result<()> {
        self.framebuffers.iter_mut().for_each(|b| b.fill(0xFF));
        self.render()
    }

    fn frames(&self) -> FrameReceiver {
        self.renderer.get_receiver()
    }
}

impl Tickable for Video {
    fn tick(&mut self, ticks: Ticks, _: ()) -> Result<Ticks> {
        // Advance up to the next blanking edge at a time so none is missed
        let mut left = ticks;
        while left > 0 {
            let step = left.min(self.dots_to_edge());
            left -= step;
            let before_vblank = self.in_vblank();
            let before_hblank = self.in_hblank();

            // Update beam position
            self.dots = (self.dots + step) % FRAME_DOTS as u64;

            if !before_vblank && self.in_vblank() {
                // Just entered VBlank
                self.event_vblank.set();
            }

            if !before_hblank && self.in_hblank() {
                // Just entered HBlank
                self.event_hblank.set();
            }

            if before_vblank && !self.in_vblank() && self.renderer.frame_wanted() {
                // Just left VBlank
                self.render()?;
            }
        }

        Ok(ticks)
    }
}

impl Debuggable for Video {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_bool, dbgprop_header, dbgprop_str, dbgprop_udec};

        vec![
            dbgprop_str!(
                "Active framebuffer",
                if self.framebuffer_select {
                    "Primary"
                } else {
                    "Alternate"
                }
            ),
            dbgprop_bool!("In VBlank", self.in_vblank()),
            dbgprop_bool!("In HBlank", self.in_hblank()),
            dbgprop_header!("Beam position"),
            dbgprop_udec!("Horizontal", self.dots % H_DOTS as u64),
            dbgprop_udec!("Vertical", self.get_scanline()),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vblank_period() {
        let mut v = Video::default();

        // Scanline 0 - 27 is VBlank
        assert_eq!(v.get_scanline(), 0);
        assert!(v.in_vblank());

        // Last dot in VBlank
        v.tick((28 * (512 + 192)) - 1, ()).unwrap();
        assert!(v.in_vblank());
        assert_eq!(v.get_scanline(), 27);

        // Exit VBlank
        v.tick(1, ()).unwrap();
        assert_eq!(v.get_scanline(), 28);
        assert!(!v.in_vblank());
        assert!(!v.get_clr_vblank());

        // Last dot in visible area before next VBlank
        v.tick((342 * (512 + 192)) - 1, ()).unwrap();
        assert_eq!(v.get_scanline(), 369);
        assert!(!v.in_vblank());
        assert!(!v.get_clr_vblank());

        // Enter VBlank
        v.tick(1, ()).unwrap();
        assert_eq!(v.get_scanline(), 0);
        assert!(v.in_vblank());
        assert!(v.get_clr_vblank());
        assert_eq!(v.dots, 0);
    }

    #[test]
    fn hblank_period() {
        let mut v = Video::default();

        for _ in 0..370 {
            assert!(!v.in_hblank());
            v.tick(512, ()).unwrap();
            assert!(v.in_hblank());
            v.tick(192, ()).unwrap();
        }
    }

    #[test]
    fn se_ram_cycles() {
        let mut v = Video::default();
        // In the vertical blanking, every RAM cycle is free but the last of
        // the line, which is the sound's
        assert_eq!(v.se_ram_cycle_end(0), 4);
        assert_eq!(v.se_ram_cycle_end(1), 8);
        assert_eq!(v.se_ram_cycle_end(4), 8);
        assert_eq!(v.se_ram_cycle_end(345), 356);
        // On a visible line, the second RAM cycle of every four is the video's
        v.tick(FRAME_VISIBLE_OFFSET as Ticks, ()).unwrap();
        assert_eq!(v.se_ram_cycle_end(0), 4);
        assert_eq!(v.se_ram_cycle_end(2), 12);
        assert_eq!(v.se_ram_cycle_end(8), 12);
        assert_eq!(v.se_ram_cycle_end(17), 28);
        // From the last line to the first one of the next frame
        v.tick((FRAME_DOTS - FRAME_VISIBLE_OFFSET - 8) as Ticks, ())
            .unwrap();
        assert_eq!(v.se_ram_cycle_end(0), 8);
    }

    #[test]
    fn plus_ram_cycles() {
        let mut v = Video::default();
        assert_eq!(v.plus_ram_cycle_end(0), 4);
        assert_eq!(v.plus_ram_cycle_end(2), 8);
        assert_eq!(v.plus_ram_cycle_end(345), 356);
        // On a visible line, every other RAM cycle is the video's
        v.tick(FRAME_VISIBLE_OFFSET as Ticks, ()).unwrap();
        assert_eq!(v.plus_ram_cycle_end(0), 4);
        assert_eq!(v.plus_ram_cycle_end(2), 12);
        assert_eq!(v.plus_ram_cycle_end(8), 12);
        assert_eq!(v.plus_ram_cycle_end(10), 20);
    }

    #[test]
    fn plus_scc_cycles() {
        let mut v = Video::default();
        // 8 wait states down to 1, on an 8-cycle grid
        assert_eq!(v.plus_scc_cycle_end(0), 12);
        assert_eq!(v.plus_scc_cycle_end(7), 12);
        assert_eq!(v.plus_scc_cycle_end(8), 20);
        // The same on a visible line, where it ends with a CPU RAM cycle
        v.tick(FRAME_VISIBLE_OFFSET as Ticks, ()).unwrap();
        assert_eq!(v.plus_scc_cycle_end(0), 12);
        assert_eq!(v.plus_scc_cycle_end(8), 20);
    }

    #[test]
    fn restored_video_has_a_renderer() {
        let saved = serde_json::to_string(&Video::default()).unwrap();
        let mut video: Video = serde_json::from_str(&saved).unwrap();
        let frames = video.frames();
        assert!(frames.lock().unwrap().is_none());

        // The machine draws the last frame again once a state is loaded
        video.render().unwrap();
        let frame = frames.lock().unwrap().take().unwrap();
        assert_eq!(
            (usize::from(frame.width()), usize::from(frame.height())),
            (H_VISIBLE_DOTS, V_VISIBLE_LINES)
        );
    }
}
