//! The video input of the Quadra 840AV: a Philips SAA7191 colour decoder and an SAA7186 scaler
//! on the Cuda's IIC bus, and where the picture comes from
//!
//! Only the chips' registers are here. Civic puts the picture into its VRAM at the size and in
//! the format that the scaler is set to, and shows it (see `civic`).
//!
//! A write to either chip starts with a register number, and goes on to the next registers. The
//! decoder's one readable byte is its status: bit 6 set while it has no horizontal lock, bit 5
//! set for 60 Hz fields, bit 0 set when it finds colour. It only locks onto a source that is
//! there.
//!
//! The picture is chosen with `VideoInput`: none, colour bars, or the host's camera, which a
//! frontend gives as a `VideoSource`.

use std::fmt::Display;

use serde::{Deserialize, Serialize};

use crate::mac::iic::IicBus;

/// The chips' addresses on the IIC bus, as the address byte of a write
const DECODER_ADDR: u8 = 0x8A;
const SCALER_ADDR: u8 = 0xB8;

const DECODER_REGS: usize = 0x19;
const SCALER_REGS: usize = 0x11;

/// Decoder status
const STATUS_NO_LOCK: u8 = 0x40;
const STATUS_60HZ: u8 = 0x20;
const STATUS_COLOUR: u8 = 0x01;

/// The scaler's output formats, register 0 bits 1-0
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Rgb555,
    Rgb888,
    Yuv422,
    Mono,
}

impl Format {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb888 => 4,
            Self::Mono => 1,
            _ => 2,
        }
    }
}

/// Where the picture of the video input comes from
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, strum::EnumIter)]
pub enum VideoInput {
    /// Nothing is plugged in: the decoder finds no signal
    #[default]
    None,
    /// Colour bars, with a white block going across
    ColourBars,
    /// The host's camera, which the frontend gives
    Camera,
}

impl Display for VideoInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, "None"),
            Self::ColourBars => write!(f, "Colour bars"),
            Self::Camera => write!(f, "Camera"),
        }
    }
}

/// A picture from the host, such as a camera's, as a frontend gives it
pub trait VideoSource: Send + Sync {
    /// Opens or closes the source: it only runs while the Mac captures
    fn set_active(&self, active: bool);
    /// The latest picture, scaled to `width` x `height`, as $00RRGGBB. False if there is none
    /// yet.
    fn grab(&self, width: usize, height: usize, out: &mut [u32]) -> bool;
}

/// The two chips, as the Cuda addresses them
#[derive(Serialize, Deserialize)]
pub struct VideoInChips {
    decoder: Vec<u8>,
    scaler: Vec<u8>,
    /// The chip a transaction is with, by its address byte
    addressed: Option<u8>,
    /// The register the next byte goes to, once the transaction's first byte has come
    sub: Option<u8>,
    /// A source is there
    pub signal: bool,
}

impl Default for VideoInChips {
    fn default() -> Self {
        Self {
            decoder: vec![0; DECODER_REGS],
            scaler: vec![0; SCALER_REGS],
            addressed: None,
            sub: None,
            signal: false,
        }
    }
}

impl VideoInChips {
    pub fn reset(&mut self) {
        self.decoder.fill(0);
        self.scaler.fill(0);
        self.addressed = None;
        self.sub = None;
    }

    fn status(&self) -> u8 {
        if !self.signal {
            return STATUS_NO_LOCK;
        }
        // The source follows the standard the decoder is set to
        STATUS_COLOUR | if self.fields_50hz() { 0 } else { STATUS_60HZ }
    }

    /// The decoder is set to a 50 Hz standard, PAL or SECAM
    pub fn fields_50hz(&self) -> bool {
        self.decoder[0x0D] & 1 != 0
    }

    /// The scaler sends pictures
    pub fn running(&self) -> bool {
        self.scaler[0] & 0x10 != 0
    }

    pub fn format(&self) -> Format {
        match self.scaler[0] & 3 {
            0 => Format::Rgb555,
            1 => Format::Rgb888,
            2 => Format::Yuv422,
            _ => Format::Mono,
        }
    }

    /// Size of the scaler's picture
    pub fn width(&self) -> usize {
        usize::from(self.scaler[1]) | usize::from(self.scaler[4] & 3) << 8
    }

    /// Registers 5 and 8 hold the number of lines plus one
    pub fn lines(&self) -> usize {
        (usize::from(self.scaler[5]) | usize::from(self.scaler[8] & 3) << 8).saturating_sub(1)
    }
}

impl IicBus for VideoInChips {
    fn start(&mut self, address: u8) -> bool {
        self.sub = None;
        let chip = address & !1;
        if chip == DECODER_ADDR || chip == SCALER_ADDR {
            self.addressed = Some(address);
            true
        } else {
            self.addressed = None;
            false
        }
    }

    fn write(&mut self, val: u8) -> bool {
        let regs = match self.addressed {
            Some(DECODER_ADDR) => &mut self.decoder,
            Some(SCALER_ADDR) => &mut self.scaler,
            _ => return false,
        };
        match self.sub {
            None => self.sub = Some(val),
            Some(sub) => {
                log::debug!(
                    "Video input: chip {:02X} register {:02X} = {:02X}",
                    self.addressed.unwrap(),
                    sub,
                    val
                );
                if let Some(r) = regs.get_mut(usize::from(sub)) {
                    *r = val;
                }
                self.sub = Some(sub.wrapping_add(1));
            }
        }
        true
    }

    fn read(&mut self) -> u8 {
        match self.addressed {
            Some(a) if a == DECODER_ADDR | 1 => self.status(),
            Some(a) if a == SCALER_ADDR | 1 => 0,
            _ => 0xFF,
        }
    }
}

/// 75% colour bars, with a white block a frame further across each time
pub fn colour_bars(frame: u64, width: usize, height: usize, out: &mut [u32]) {
    const BARS: [u32; 8] = [
        0xBFBFBF, 0xBFBF00, 0x00BFBF, 0x00BF00, 0xBF00BF, 0xBF0000, 0x0000BF, 0x000000,
    ];
    let block = (frame as usize * 4) % width.max(1);
    for (y, row) in out.chunks_exact_mut(width).take(height).enumerate() {
        let band = y >= height * 3 / 4 && y < height * 7 / 8;
        for (x, px) in row.iter_mut().enumerate() {
            *px = if band && x >= block && x < block + width / 8 {
                0xFFFFFF
            } else {
                BARS[x * 8 / width]
            };
        }
    }
}

/// Writes a row of a picture in the scaler's format. In YUV 4:2:2, pixel pairs are U Y0 V Y1.
pub fn convert_row(format: Format, src: &[u32], dst: &mut [u8]) {
    let luma = |r: i32, g: i32, b: i32| ((77 * r + 150 * g + 29 * b) >> 8) as u8;
    let bpp = format.bytes_per_pixel();
    for (x, (&c, d)) in src.iter().zip(dst.chunks_exact_mut(bpp)).enumerate() {
        let [_, r, g, b] = c.to_be_bytes();
        let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
        match format {
            Format::Rgb555 => {
                let v = ((r >> 3) << 10 | (g >> 3) << 5 | b >> 3) as u16;
                d.copy_from_slice(&v.to_be_bytes());
            }
            Format::Rgb888 => d.copy_from_slice(&(c & 0xFF_FFFF).to_be_bytes()),
            Format::Yuv422 => {
                let chroma = if x & 1 == 0 {
                    // U, from blue
                    128 + (-43 * r - 85 * g + 128 * b) / 256
                } else {
                    // V, from red
                    128 + (128 * r - 107 * g - 21 * b) / 256
                };
                d[0] = chroma.clamp(0, 255) as u8;
                d[1] = luma(r, g, b);
            }
            Format::Mono => d[0] = luma(r, g, b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_status_follows_the_signal() {
        let mut chips = VideoInChips::default();
        assert!(chips.start(DECODER_ADDR | 1));
        assert_eq!(chips.read(), STATUS_NO_LOCK);
        chips.signal = true;
        assert_eq!(chips.read(), STATUS_COLOUR | STATUS_60HZ);
        // PAL
        assert!(chips.start(DECODER_ADDR));
        assert!(chips.write(0x0D));
        assert!(chips.write(0x01));
        assert!(chips.start(DECODER_ADDR | 1));
        assert_eq!(chips.read(), STATUS_COLOUR);
        assert!(!chips.start(0x40));
    }

    #[test]
    fn scaler_registers_go_on_to_the_next() {
        let mut chips = VideoInChips::default();
        assert!(chips.start(SCALER_ADDR));
        for b in [0x00, 0x10, 0x40, 0, 0, 0x01, 0xF1] {
            assert!(chips.write(b));
        }
        assert!(chips.running());
        assert_eq!(chips.format(), Format::Rgb555);
        assert_eq!(chips.width(), 0x140);
        assert_eq!(chips.lines(), 0xF0);
    }

    #[test]
    fn formats() {
        let mut d = [0; 4];
        convert_row(Format::Rgb555, &[0xFF0000, 0x0000FF], &mut d);
        assert_eq!(d, [0x7C, 0x00, 0x00, 0x1F]);
        let mut d = [0; 2];
        convert_row(Format::Mono, &[0xFFFFFF, 0], &mut d);
        assert_eq!(d, [0xFF, 0]);
        let mut d = [0; 4];
        convert_row(Format::Yuv422, &[0x808080, 0x808080], &mut d);
        assert_eq!(d, [128, 128, 128, 128]);
    }
}
