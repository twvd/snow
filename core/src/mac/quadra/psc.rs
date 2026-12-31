//! Apple PSC (Peripheral Subsystem Controller) of the Quadra 840AV
//!
//! The PSC holds VIA 1 (a VIA of its own here), a pseudo-VIA 2 for the slots,
//! the 53C96 and the floppy controller, four more interrupt levels with flag
//! and enable registers of their own, a DMA engine for the SCSI, the Ethernet,
//! the floppy and the SCC, and the sound engine.
//!
//! The pseudo-VIA 2 has VIA register n at n x $200, byte wide. Only the IFR,
//! the IER and the slot register (1 and 15, active low) work; the ACR and PCR
//! read fixed values.
//!
//! In the PSC's registers, levels 3 to 6 each have a flag register at
//! $130 + $10 x (level - 3), and its enable register 4 bytes on, in their most
//! significant byte. Bit 7 of the flags reads whether any enabled flag is set,
//! writing a 1 clears an event.
//!
//! The sound engine plays and records a buffer of two halves of sndSize stereo
//! 16-bit samples, and interrupts at the end of each half, a frame. It plays
//! the sample at the current phase, at 24, 32 or 48 kHz, converted to a 48 kHz
//! output. Singer's output attenuation isn't applied, only its mute. Nothing
//! is recorded: the input buffer is left as it is.
//!
//! Each DMA channel has a control register at $C00 + $10 x channel, and two
//! register sets, at $1000 + $20 x channel + $10 x set: address, count, and a
//! command in the high word of the third long. A channel moves data with its
//! current set, and goes on with the other one when that one is ready, so the
//! driver can arm the next transfer while one runs. Channel 0 is the SCSI,
//! 1 and 2 the Ethernet receive and transmit, 3 the floppy, 4 and 5 the SCC's
//! channels A and B on their /W//REQ pins, 6 channel A's transmitter on its
//! /DTR//REQ pin (Apple's driver receives on 4 and transmits on 5 and 6).
//!
//! DSPOVERRUN, at $21C, holds the DSP3210 in reset, and records a sound frame
//! whose pulse the DSP hadn't taken yet; the machine runs the DSP (see
//! `dsp_port`).

use serde::{Deserialize, Serialize};

use crate::bus::Address;
use crate::debuggable::Debuggable;
use crate::emulator::comm::EmulatorSpeed;
use crate::mac::dma::DmaOps;
use crate::mac::quadra::sound_in::SoundIn;
use crate::mac::scc::{DmaRequest, Scc, SccCh};
use crate::mac::scsi::esp::Esp;
use crate::mac::sound::audiopath::{AudioPath, Panning};
use crate::mac::sound::rate_converter::RateConverter;
use crate::renderer::{AudioSink, AudioSource};
use crate::tickable::Ticks;

/// Pseudo-VIA 2 IFR bits
const PV_SCSI_DRQ: u8 = 1 << 0;
const PV_ANY_SLOT: u8 = 1 << 1;
const PV_SCSI_IRQ: u8 = 1 << 3;
const PV_FDC: u8 = 1 << 5;
const PV_SND_FRAME: u8 = 1 << 6;

/// Pseudo-VIA 2 registers that work
const PV_SLOTS: usize = 1;
const PV_ACR: usize = 11;
const PV_PCR: usize = 12;
const PV_IFR: usize = 13;
const PV_IER: usize = 14;
const PV_SLOTS_NH: usize = 15;

/// Slot line of the built-in video's VBL. Lines 3 to 5 are NuBus slots $C to $E.
pub const SLOT_VIDEO: u8 = 6;

/// Interrupt sources of levels 3 to 6, by level and bit
const LV3_ENET: (usize, u8) = (0, 1 << 0);
const LV4_SCC: (usize, u8) = (1, 1 << 1);
const LV4_DMA: (usize, u8) = (1, 1 << 3);
const LV6_SCC: (usize, u8) = (3, 1 << 1);
/// Level 5: the DSP's doorbell, a change of its BIO0 pin, and a sound frame it missed
const LV5_DSP: (usize, u8) = (2, 1 << 0);
const LV5_FRMOVRN: (usize, u8) = (2, 1 << 1);

/// Number of DMA channels
const DMA_CHANNELS: usize = 9;

/// Registers, as offsets in the PSC's register space
const REG_LEVELS: Address = 0x130;
const REG_LEVELS_END: Address = 0x16F;
const REG_SND_COM: Address = 0x200;
const REG_SINGER_CTL: Address = 0x204;
const REG_SINGER_STATUS: Address = 0x208;
const REG_SND_PHASE: Address = 0x20C;
const REG_SND_IN_BASE: Address = 0x210;
const REG_SND_OUT_BASE: Address = 0x214;
const REG_SND_SIZE: Address = 0x218;
const REG_DSP_OVERRUN: Address = 0x21C;
const REG_DMA_IRQ: Address = 0x804;
const REG_DMA_CTRL: Address = 0xC00;
const REG_DMA_CTRL_END: Address = REG_DMA_CTRL + 0x10 * DMA_CHANNELS as Address - 1;
const REG_DMA_SETS: Address = 0x1000;
const REG_DMA_SETS_END: Address = REG_DMA_SETS + 0x20 * DMA_CHANNELS as Address - 1;

/// sndComCtl: interrupt at the end of each frame, and the output on
const SNDCOM_FRMIE: u16 = 0x0040;
const SNDCOM_INEN: u16 = 0x0080;
const SNDCOM_OUTEN: u16 = 0x0100;
/// Rate of the sound output
pub const OUT_RATE: Ticks = 48_000;
/// sndComCtl bits 10-9: the sample rate
const SND_RATES: [Ticks; 4] = [24_000, 32_000, 48_000, 48_000];

/// singerStatus: a microphone in the sound input jack
const SINGER_STATUS_MIC: u32 = 0x04;
/// singerCtl: output muted
const SINGER_MUTE: u32 = 0x0040_0000;
/// The input, 3 for the CD, else the microphone
const SINGER_INPUT_CD: u32 = 0x0030_0000;
/// DSPOVERRUN: the DSP is held in reset
const OVRN_DSPRESET: u8 = 0x01;
const OVRN_FRMOVRN: u8 = 0x04;

/// DMA channels
const DMA_SCSI: usize = 0;
const DMA_ENET_RX: usize = 1;
const DMA_ENET_TX: usize = 2;
const DMA_FDC: usize = 3;
const DMA_SCCA: usize = 4;
const DMA_SCCB: usize = 5;
const DMA_SCCA_TX: usize = 6;

/// DMA channel control. Written with bit 15 set, the bits written are set,
/// else they are cleared; it reads with bit 15 set.
const CTRL_SET: u16 = 0x0001;
const CTRL_CIRQ: u16 = 0x0100;
const CTRL_FLUSH: u16 = 0x0200;
const CTRL_PAUSE: u16 = 0x0400;
const CTRL_SWRESET: u16 = 0x0800;
const CTRL_CIE: u16 = 0x1000;
const CTRL_BERR: u16 = 0x2000;
const CTRL_FROZEN: u16 = 0x4000;
const CTRL_SETBITS: u16 = 0x8000;

/// DMA command: the set is done, the direction (device to memory), the
/// terminal count was reached, the set is enabled, and it interrupts when done
const CMD_IF: u16 = 0x0100;
const CMD_DIR: u16 = 0x0200;
const CMD_TERMCNT: u16 = 0x0400;
const CMD_ENABLED: u16 = 0x0800;
const CMD_IE: u16 = 0x1000;
/// Circular mode, as the GeoPort's serial layer uses it: set 0 moves the data, and when its
/// count runs out it starts over from set 1's address and count and sets IF. PAUSE in the
/// channel's control holds it.
const CMD_CIRCULAR: u16 = 0x4000;

/// A received Ethernet frame takes 2 KB of the buffer, its status first
pub const ENET_RX_SLOT: usize = 0x800;

/// One of the two register sets of a DMA channel
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct DmaSet {
    addr: u32,
    count: u32,
    cmd: u16,
}

/// When the PSC's sound output goes to the host
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SoundPace {
    #[default]
    Always,
    WhenSounding,
    Never,
}

#[derive(Serialize, Deserialize)]
pub struct Psc {
    /// Frequency of the ticks the PSC is given
    frequency: Ticks,

    /// Pseudo-VIA 2 flags and enables
    ifr: u8,
    ier: u8,
    /// Slot interrupt lines, active high here
    slot_lines: u8,

    /// Levels 3 to 6: what their sources drive, the events latched, and the
    /// enables
    level_src: [u8; 4],
    level_latch: [u8; 4],
    level_ier: [u8; 4],

    /// Sound registers
    snd_com: u16,
    singer_ctl: u32,
    snd_in_base: u32,
    snd_out_base: u32,
    snd_size: u16,
    dsp_overrun: u8,
    /// Ticks since the sound clock started over, and frames played since
    snd_clock: Ticks,
    snd_frames: Ticks,
    /// The output, converted to OUT_RATE, and the ticks into its current sample
    out: AudioPath,
    /// When the output goes to the host. The host's queue takes it at the rate it plays, which
    /// holds the emulation to the speed of the real machine.
    #[serde(skip)]
    pace: SoundPace,
    /// A phone line is open on the GeoPort adapter: the far end runs in real time
    #[serde(skip)]
    line_open: bool,
    /// The last output sample
    #[serde(skip)]
    last_out: [i16; 2],
    out_src: [RateConverter; 2],
    out_clock: Ticks,
    /// The host's sound input, and a frame of it
    #[serde(skip)]
    input: SoundIn,
    #[serde(skip)]
    recorded: Vec<[i16; 2]>,

    /// DMA registers
    dma_ctrl: [u16; DMA_CHANNELS],
    /// A circular channel is in the second of its two blocks
    #[serde(default)]
    circ_second: [bool; DMA_CHANNELS],
    dma_sets: [[DmaSet; 2]; DMA_CHANNELS],
}

impl Psc {
    /// A PSC given ticks at `frequency`
    pub fn new(frequency: Ticks) -> Self {
        let mut psc = Self {
            frequency,
            ifr: 0,
            ier: 0,
            slot_lines: 0,
            level_src: [0; 4],
            level_latch: [0; 4],
            level_ier: [0; 4],
            snd_com: 0,
            singer_ctl: 0,
            snd_in_base: 0,
            snd_out_base: 0,
            snd_size: 0,
            dsp_overrun: 0,
            snd_clock: 0,
            snd_frames: 0,
            out: AudioPath::default(),
            pace: SoundPace::Always,
            line_open: false,
            last_out: [0; 2],
            out_src: Default::default(),
            out_clock: 0,
            input: SoundIn::default(),
            recorded: vec![],
            dma_ctrl: [0; DMA_CHANNELS],
            circ_second: [false; DMA_CHANNELS],
            dma_sets: [[DmaSet::default(); 2]; DMA_CHANNELS],
        };
        psc.reset();
        psc
    }

    /// Resets what the CPU's RESET resets: the flags of the sources stay as they drive them
    pub fn reset(&mut self) {
        self.ifr &= !PV_SND_FRAME;
        self.ier = 0;
        self.level_latch = [0; 4];
        self.level_ier = [0; 4];
        self.snd_com = 0;
        self.input.set_active(false);
        self.singer_ctl = SINGER_MUTE;
        // 10 ms at 24 kHz
        self.snd_size = 240;
        self.dsp_overrun = OVRN_DSPRESET;
        self.level_src[LV5_FRMOVRN.0] &= !LV5_FRMOVRN.1;
        self.snd_restart();
        self.dma_ctrl = [0; DMA_CHANNELS];
        self.dma_sets = [[DmaSet::default(); 2]; DMA_CHANNELS];
    }

    fn snd_rate(&self) -> Ticks {
        SND_RATES[usize::from((self.snd_com >> 9) & 3)]
    }

    /// Samples in a frame, half the buffer
    fn snd_frame_size(&self) -> Ticks {
        Ticks::from(self.snd_size.max(4))
    }

    /// The sound clock starts over, at the first sample of the buffer
    fn snd_restart(&mut self) {
        self.snd_clock = 0;
        self.snd_frames = 0;
    }

    /// Samples played since the sound clock started over, in 64ths
    fn snd_ticks64(&self) -> Ticks {
        (u128::from(self.snd_clock) * u128::from(self.snd_rate() * 64) / u128::from(self.frequency))
            as Ticks
    }

    /// sndPhase: the sample being played in the buffer, in bits 17-6, and the
    /// 64ths of it
    fn snd_phase(&self) -> u32 {
        let t = self.snd_ticks64();
        let pos = (t >> 6) % (2 * self.snd_frame_size());
        (((pos & 0xFFF) << 6) | (t & 63)) as u32
    }

    /// Advances the sound clock. At the end of each frame, the frame flag is set if
    /// its interrupt is on.
    /// Runs the sound engine. True if a frame ended with its interrupt on: the DSP is given
    /// an IR1 pulse.
    pub fn tick(&mut self, ticks: Ticks, ram: &mut dyn DmaOps) -> bool {
        // Up to each output sample, which is taken at its time
        let mut left = ticks;
        while left > 0 {
            let step = left.min((self.frequency - self.out_clock).div_ceil(OUT_RATE));
            left -= step;
            self.snd_clock += step;
            self.out_clock += step * OUT_RATE;
            if self.out_clock >= self.frequency {
                self.out_clock -= self.frequency;
                let samples = self.out_sample(ram);
                // Recording from the host, or a phone line to another emulator, holds the
                // emulation to its real time too
                let play = self.input.live()
                    || self.line_open
                    || match self.pace {
                        SoundPace::Always => true,
                        SoundPace::WhenSounding => {
                            !self.out.is_silent() || samples != self.last_out
                        }
                        SoundPace::Never => false,
                    };
                self.last_out = samples;
                if play {
                    // A full sink only means the host plays behind
                    let _ = self.out.push(samples, Panning::STEREO, 0.0);
                }
            }
        }

        let frames = (self.snd_ticks64() >> 6) / self.snd_frame_size();
        if frames > self.snd_frames {
            self.snd_frames = frames;
            if self.snd_com & SNDCOM_INEN != 0 {
                self.record(ram);
            }
            if self.snd_com & SNDCOM_FRMIE != 0 {
                self.ifr |= PV_SND_FRAME;
                return true;
            }
        }
        false
    }

    /// The frame that has just ended, recorded into its half of the input buffer
    fn record(&mut self, ram: &mut dyn DmaOps) {
        let size = self.snd_frame_size();
        let half = (self.snd_frames - 1) & 1;
        let gain = [
            (self.singer_ctl >> 16) as u8 & 0xF,
            (self.singer_ctl >> 12) as u8 & 0xF,
        ];
        // Nothing is on the CD input
        let mic = self.singer_ctl & SINGER_INPUT_CD != SINGER_INPUT_CD;
        self.input.frame(
            size as usize,
            self.snd_rate(),
            gain,
            mic,
            &mut self.recorded,
        );
        let bytes: Vec<u8> = self
            .recorded
            .iter()
            .flat_map(|[l, r]| [l.to_be_bytes(), r.to_be_bytes()].concat())
            .collect();
        ram.write(
            self.snd_in_base.wrapping_add((half * size * 4) as u32),
            &bytes,
        );
    }

    /// DSPRESET of DSPOVERRUN holds the DSP in reset
    pub fn dsp_held(&self) -> bool {
        self.dsp_overrun & OVRN_DSPRESET != 0
    }

    /// The DSP changed its BIO0 pin: it rings the host
    pub fn dsp_doorbell(&mut self) {
        self.level_latch[LV5_DSP.0] |= LV5_DSP.1;
    }

    /// The DSP hadn't taken the last frame's pulse when the next frame came: a level on level 5
    /// until the host clears it in DSPOVERRUN
    pub fn dsp_frame_overrun(&mut self) {
        self.dsp_overrun |= OVRN_FRMOVRN;
        self.level_src[LV5_FRMOVRN.0] |= LV5_FRMOVRN.1;
    }

    /// The sample being played, left and right: silent while the output is off or muted
    fn playing(&self, ram: &mut dyn DmaOps) -> [i16; 2] {
        if self.snd_com & SNDCOM_OUTEN == 0 || self.singer_ctl & SINGER_MUTE != 0 {
            return [0; 2];
        }
        let pos = (self.snd_ticks64() >> 6) % (2 * self.snd_frame_size());
        let mut bytes = [0; 4];
        ram.read(self.snd_out_base.wrapping_add(pos as u32 * 4), &mut bytes);
        [
            i16::from_be_bytes([bytes[0], bytes[1]]),
            i16::from_be_bytes([bytes[2], bytes[3]]),
        ]
    }

    /// The next sample of the output, at OUT_RATE
    fn out_sample(&mut self, ram: &mut dyn DmaOps) -> [i16; 2] {
        let playing = self.playing(ram);
        let rate = self.snd_rate();
        if rate >= OUT_RATE {
            return playing;
        }
        let step = (rate << 16) / OUT_RATE;
        std::array::from_fn(|ch| {
            self.out_src[ch]
                .convert(step as u16, || Some(playing[ch]))
                .unwrap_or(0)
        })
    }

    /// Sends the output to the host as `speed` wants: at the speed of the real machine
    /// always, only while there is sound, or never, as the emulation then runs as fast as
    /// it can
    /// Whether a phone line is open on the GeoPort adapter
    pub fn set_line_open(&mut self, open: bool) {
        self.line_open = open;
    }

    pub fn set_speed(&mut self, speed: EmulatorSpeed) {
        self.pace = match speed {
            EmulatorSpeed::Accurate => SoundPace::Always,
            EmulatorSpeed::Dynamic => SoundPace::WhenSounding,
            EmulatorSpeed::Uncapped | EmulatorSpeed::Video | EmulatorSpeed::FastForward(_) => {
                SoundPace::Never
            }
        };
    }

    pub fn set_sink(&mut self, sink: Box<dyn AudioSink>) {
        self.out.set_sink(sink);
    }

    /// The host's sound input, for the Mac to record from
    pub fn set_source(&mut self, source: Box<dyn AudioSource>) {
        self.input.set_source(source);
    }

    pub fn after_deserialize(&mut self) {
        self.out.after_deserialize();
        self.input.set_active(self.snd_com & SNDCOM_INEN != 0);
    }

    /// The highest interrupt level the PSC asks for, from 2 to 6. VIA 1 has level 1
    /// of its own.
    pub fn irq_level(&self) -> Option<u8> {
        (3..=6)
            .rev()
            .find(|&l| {
                let i = usize::from(l - 3);
                (self.level_src[i] | self.level_latch[i]) & self.level_ier[i] & 0x7F != 0
            })
            .or_else(|| (self.ifr & self.ier & 0x7F != 0).then_some(2))
    }

    fn set_ifr(&mut self, bit: u8, level: bool) {
        if level {
            self.ifr |= bit;
        } else {
            self.ifr &= !bit;
        }
    }

    fn set_level_src(&mut self, (level, bit): (usize, u8), active: bool) {
        if active {
            self.level_src[level] |= bit;
        } else {
            self.level_src[level] &= !bit;
        }
    }

    /// The 53C96's interrupt
    pub fn set_scsi_irq(&mut self, active: bool) {
        self.set_ifr(PV_SCSI_IRQ, active);
    }

    /// The 53C96's DMA request
    pub fn set_scsi_drq(&mut self, active: bool) {
        self.set_ifr(PV_SCSI_DRQ, active);
    }

    /// The floppy controller's interrupt
    pub fn set_fdc_irq(&mut self, active: bool) {
        self.set_ifr(PV_FDC, active);
    }

    /// The SCC's interrupt, on levels 4 and 6
    pub fn set_scc_irq(&mut self, active: bool) {
        self.set_level_src(LV4_SCC, active);
        self.set_level_src(LV6_SCC, active);
    }

    /// The Ethernet controller's interrupt
    pub fn set_enet_irq(&mut self, active: bool) {
        self.set_level_src(LV3_ENET, active);
    }

    /// The slot interrupt lines, active high, bit n for line n
    pub fn set_slot_lines(&mut self, lines: u8) {
        self.slot_lines = lines & 0x7F;
        self.set_ifr(PV_ANY_SLOT, self.slot_lines != 0);
    }

    /// A byte of the pseudo-VIA 2
    pub fn via2_read(&self, addr: Address) -> u8 {
        match (addr as usize >> 9) & 0xF {
            PV_SLOTS | PV_SLOTS_NH => !self.slot_lines & 0x7F,
            PV_ACR => 0xC0,
            PV_PCR => 0x26,
            PV_IFR => {
                self.ifr
                    | if self.ifr & self.ier & 0x7F != 0 {
                        0x80
                    } else {
                        0
                    }
            }
            PV_IER => self.ier | 0x80,
            _ => 0xFF,
        }
    }

    pub fn via2_write(&mut self, addr: Address, val: u8) {
        match (addr as usize >> 9) & 0xF {
            // Only the sound frame flag is cleared here, the others at their source
            PV_IFR => {
                if val & PV_SND_FRAME != 0 {
                    self.ifr &= !PV_SND_FRAME;
                }
            }
            PV_IER => {
                if val & 0x80 != 0 {
                    self.ier |= val & 0x7F;
                } else {
                    self.ier &= !val & 0x7F;
                }
            }
            _ => (),
        }
    }

    /// The flags of a level, with bit 7 set if any enabled one is
    fn level_flags(&self, level: usize) -> u8 {
        let flags = self.level_src[level] | self.level_latch[level];
        flags
            | if flags & self.level_ier[level] & 0x7F != 0 {
                0x80
            } else {
                0
            }
    }

    /// The channel interrupts, on level 4: a channel interrupts while one of its
    /// sets that interrupts is done, if its interrupts are on
    fn dma_update_irq(&mut self) {
        let mut any = false;
        for (ctrl, sets) in self.dma_ctrl.iter_mut().zip(&self.dma_sets) {
            *ctrl &= !CTRL_CIRQ;
            if sets
                .iter()
                .any(|s| s.cmd & (CMD_IE | CMD_IF) == CMD_IE | CMD_IF)
            {
                *ctrl |= CTRL_CIRQ;
            }
            any |= *ctrl & (CTRL_CIRQ | CTRL_CIE) == CTRL_CIRQ | CTRL_CIE;
        }
        self.set_level_src(LV4_DMA, any);
    }

    /// The channels that interrupt, channel n in bit 31 - n
    fn dma_irq_status(&self) -> u32 {
        self.dma_ctrl
            .iter()
            .enumerate()
            .filter(|(_, ctrl)| *ctrl & (CTRL_CIRQ | CTRL_CIE) == CTRL_CIRQ | CTRL_CIE)
            .fold(0, |v, (c, _)| v | 0x8000_0000 >> c)
    }

    fn dma_ctrl_write(&mut self, c: usize, val: u16) {
        let ctrl = &mut self.dma_ctrl[c];
        if val & CTRL_SETBITS != 0 {
            *ctrl |= val & (CTRL_CIE | CTRL_PAUSE);
            if val & CTRL_SWRESET != 0 {
                *ctrl = (*ctrl & CTRL_CIE) | CTRL_FROZEN | CTRL_PAUSE;
                for set in &mut self.dma_sets[c] {
                    set.cmd &= !CMD_ENABLED;
                }
            }
            if val & CTRL_PAUSE != 0 {
                *ctrl |= CTRL_FROZEN;
            }
            // A flush ends the current set with what it has moved: it is done, as when its
            // count runs out, which the Mac waits for
            if val & CTRL_FLUSH != 0 {
                let set = &mut self.dma_sets[c][usize::from(*ctrl & CTRL_SET)];
                set.cmd = (set.cmd & !CMD_ENABLED) | CMD_IF;
                *ctrl = (*ctrl ^ CTRL_SET) | CTRL_PAUSE | CTRL_FROZEN;
            }
        } else {
            *ctrl &= !(val & (CTRL_CIE | CTRL_PAUSE | CTRL_BERR));
            if val & CTRL_PAUSE != 0 {
                *ctrl &= !CTRL_FROZEN;
            }
        }
        self.dma_update_irq();
    }

    /// The set a channel moves data with: the current one, else the other one if it is
    /// ready, which becomes the current one
    fn dma_ready_set(&mut self, c: usize) -> Option<usize> {
        if self.dma_ctrl[c] & CTRL_PAUSE != 0 {
            return None;
        }
        let ready = |set: &DmaSet| set.cmd & CMD_ENABLED != 0 && set.count > 0;
        let cur = usize::from(self.dma_ctrl[c] & CTRL_SET);
        if ready(&self.dma_sets[c][cur]) {
            return Some(cur);
        }
        if ready(&self.dma_sets[c][cur ^ 1]) {
            self.dma_ctrl[c] ^= CTRL_SET;
            return Some(cur ^ 1);
        }
        None
    }

    /// A set is done: it interrupts, and the channel goes on with the other set if that one
    /// is enabled
    fn dma_set_done(&mut self, c: usize) {
        let cur = usize::from(self.dma_ctrl[c] & CTRL_SET);
        let set = &mut self.dma_sets[c][cur];
        set.cmd = (set.cmd & !CMD_ENABLED) | CMD_IF;
        if self.dma_sets[c][cur ^ 1].cmd & CMD_ENABLED != 0 {
            self.dma_ctrl[c] ^= CTRL_SET;
        }
        self.dma_update_irq();
    }

    /// The SCSI channel: while the 53C96 asks for data and the current set is enabled, it
    /// moves a word at a time through the chip's DMA port, a byte for the last odd one. The
    /// SCSI channel stays on its set when it is done.
    pub fn scsi_dma(&mut self, esp: &mut Esp, ram: &mut dyn DmaOps) {
        loop {
            let ctrl = self.dma_ctrl[DMA_SCSI];
            let set = &mut self.dma_sets[DMA_SCSI][usize::from(ctrl & CTRL_SET)];
            if ctrl & CTRL_PAUSE != 0
                || !esp.get_drq()
                || set.cmd & CMD_ENABLED == 0
                || set.count == 0
            {
                return;
            }
            let size = if set.count == 1 { 1 } else { 2 };
            let mut data = [0; 2];
            if set.cmd & CMD_DIR != 0 {
                data = esp.dack_read();
                ram.write(set.addr, &data[..size]);
            } else {
                ram.read(set.addr, &mut data[..size]);
                if size == 1 {
                    data[1] = data[0];
                }
                esp.dack_write(data);
            }
            set.addr = set.addr.wrapping_add(size as u32);
            set.count -= size as u32;
            if set.count == 0 {
                set.cmd = (set.cmd & !CMD_ENABLED) | CMD_IF;
                self.dma_update_irq();
            }
        }
    }

    /// The floppy channel: the controller moves whole sectors at once. A set that runs out
    /// goes on in the other one. Returns the bytes moved.
    pub fn fdc_dma(&mut self, buf: &mut [u8], to_mem: bool, ram: &mut dyn DmaOps) -> usize {
        let mut done = 0;
        while done < buf.len()
            && let Some(s) = self.dma_ready_set(DMA_FDC)
        {
            let set = &mut self.dma_sets[DMA_FDC][s];
            let n = (buf.len() - done).min(set.count as usize);
            if to_mem {
                ram.write(set.addr, &buf[done..done + n]);
            } else {
                ram.read(set.addr, &mut buf[done..done + n]);
            }
            set.addr = set.addr.wrapping_add(n as u32);
            set.count -= n as u32;
            done += n;
            if set.count == 0 {
                self.dma_set_done(DMA_FDC);
            }
        }
        done
    }

    /// The SCC channels: a byte at a time while the SCC's request pin asks for one in the
    /// direction the set moves, going on in the other set when one runs out. Channel A's
    /// transmit channel sends while the transmitter takes bytes: the serial driver of Mac OS
    /// keeps /W//REQ A on the receiver and /DTR//REQ A off.
    pub fn scc_dma(&mut self, scc: &mut Scc, ram: &mut dyn DmaOps) {
        for (c, ch) in [
            (DMA_SCCA, SccCh::A),
            (DMA_SCCB, SccCh::B),
            (DMA_SCCA_TX, SccCh::A),
        ] {
            loop {
                let circular = self.dma_sets[c][0].cmd & CMD_CIRCULAR != 0;
                let s = if circular {
                    if self.dma_ctrl[c] & CTRL_PAUSE != 0 || self.dma_sets[c][0].count == 0 {
                        break;
                    }
                    0
                } else if let Some(s) = self.dma_ready_set(c) {
                    s
                } else {
                    break;
                };
                let rest = self.dma_sets[c][1].count & 3;
                let set = &mut self.dma_sets[c][s];
                let to_mem = set.cmd & CMD_DIR != 0;
                let asks = if c == DMA_SCCA_TX {
                    // A circular stream goes out at the pace of the GeoPort adapter's clock
                    !to_mem && scc.tx_ready(ch) && (!circular || scc.geoport_take_tx_credit())
                } else {
                    match scc.wreq(ch) {
                        Some(DmaRequest::Rx(asks)) => to_mem && asks,
                        Some(DmaRequest::Tx(asks)) => !to_mem && asks,
                        None => false,
                    }
                };
                if !asks {
                    break;
                }
                if to_mem {
                    ram.write(set.addr, &[scc.dma_read(ch)]);
                } else {
                    let mut b = [0];
                    ram.read(set.addr, &mut b);
                    scc.dma_write(ch, b[0]);
                }
                set.addr = set.addr.wrapping_add(1);
                set.count -= 1;
                // A circular channel moves whole 4-byte frames, in two blocks that take
                // turns: set 1's address, and that plus its count rounded up to 4. The
                // GeoPort's serial layer gives a count of $142 and reads $140 bytes at its
                // base and at base + $144.
                if circular && set.count <= rest {
                    let (base, count) = (self.dma_sets[c][1].addr, self.dma_sets[c][1].count);
                    self.circ_second[c] = !self.circ_second[c];
                    if c != DMA_SCCB {
                        scc.geoport_block_switch(c == DMA_SCCA_TX);
                    }
                    let addr = if self.circ_second[c] {
                        base.wrapping_add((count + 3) & !3)
                    } else {
                        base
                    };
                    // The control register's set bit shows the block the DMA is in: the
                    // driver's interrupt code reads it to tell the DSP which block is done
                    self.dma_ctrl[c] =
                        (self.dma_ctrl[c] & !CTRL_SET) | u16::from(self.circ_second[c]);
                    let set = &mut self.dma_sets[c][0];
                    set.addr = addr;
                    set.count = count;
                    set.cmd |= CMD_IF;
                    self.dma_update_irq();
                } else if set.count == 0 {
                    self.dma_set_done(c);
                }
            }
        }
    }

    /// A received Ethernet frame, into the next 2 KB slot of the receive channel: the four
    /// status bytes, each in both bytes of a word, then the frame. The count is in slots.
    /// Returns false if the channel has no room.
    pub fn enet_receive(&mut self, frame: &[u8], status: [u8; 4], ram: &mut dyn DmaOps) -> bool {
        let Some(s) = self.dma_ready_set(DMA_ENET_RX) else {
            return false;
        };
        let mut header = [0; 16];
        for (i, b) in status.into_iter().enumerate() {
            header[2 * i] = b;
            header[2 * i + 1] = b;
        }
        let set = &mut self.dma_sets[DMA_ENET_RX][s];
        let len = frame.len().min(ENET_RX_SLOT - header.len());
        ram.write(set.addr, &header);
        ram.write(set.addr.wrapping_add(header.len() as u32), &frame[..len]);
        set.addr = set.addr.wrapping_add(ENET_RX_SLOT as u32);
        set.count -= 1;
        if set.count > 0 {
            set.cmd |= CMD_IF;
            self.dma_update_irq();
        } else {
            self.dma_set_done(DMA_ENET_RX);
        }
        true
    }

    /// The next Ethernet frame the transmit channel has, a set each
    pub fn enet_transmit(&mut self, ram: &mut dyn DmaOps) -> Option<Vec<u8>> {
        let s = self.dma_ready_set(DMA_ENET_TX)?;
        let set = &mut self.dma_sets[DMA_ENET_TX][s];
        let mut frame = vec![0; (set.count as usize).min(ENET_RX_SLOT)];
        ram.read(set.addr, &mut frame);
        set.addr = set.addr.wrapping_add(set.count);
        set.count = 0;
        self.dma_set_done(DMA_ENET_TX);
        Some(frame)
    }

    /// A register long, at an offset aligned to 4
    fn read_long(&self, reg: Address) -> u32 {
        match reg {
            REG_LEVELS..=REG_LEVELS_END if reg & 0xF < 8 => {
                let level = ((reg - REG_LEVELS) >> 4) as usize;
                let val = if reg & 4 != 0 {
                    self.level_ier[level]
                } else {
                    self.level_flags(level)
                };
                u32::from(val) << 24
            }
            REG_SND_COM => u32::from(self.snd_com) << 16,
            REG_SINGER_CTL => self.singer_ctl,
            REG_SINGER_STATUS => SINGER_STATUS_MIC,
            REG_SND_PHASE => self.snd_phase(),
            REG_SND_IN_BASE => self.snd_in_base,
            REG_SND_OUT_BASE => self.snd_out_base,
            REG_SND_SIZE => u32::from(self.snd_size) << 16,
            REG_DSP_OVERRUN => u32::from(self.dsp_overrun) << 24,
            REG_DMA_IRQ => self.dma_irq_status(),
            REG_DMA_CTRL..=REG_DMA_CTRL_END => {
                let c = ((reg - REG_DMA_CTRL) >> 4) as usize;
                u32::from(self.dma_ctrl[c] | CTRL_SETBITS) << 16
            }
            REG_DMA_SETS..=REG_DMA_SETS_END => {
                let c = ((reg - REG_DMA_SETS) >> 5) as usize;
                let set = &self.dma_sets[c][((reg >> 4) & 1) as usize];
                match reg & 0xC {
                    0 => set.addr,
                    4 => set.count,
                    8 => {
                        let termcnt = if set.count == 0 { CMD_TERMCNT } else { 0 };
                        u32::from(set.cmd | termcnt) << 16
                    }
                    _ => 0,
                }
            }
            _ => {
                log::warn!("PSC: read of register {:03X}", reg);
                0
            }
        }
    }

    /// Writes the bits of `mask` of a register long, at an offset aligned to 4
    fn write_long(&mut self, reg: Address, val: u32, mask: u32) {
        let merge = |old: u32| (old & !mask) | (val & mask);
        match reg {
            REG_LEVELS..=REG_LEVELS_END if reg & 0xF < 8 => {
                if mask & 0xFF00_0000 == 0 {
                    return;
                }
                let level = ((reg - REG_LEVELS) >> 4) as usize;
                let bits = (val >> 24) as u8;
                if reg & 4 != 0 {
                    if bits & 0x80 != 0 {
                        self.level_ier[level] |= bits & 0x7F;
                    } else {
                        self.level_ier[level] &= !bits & 0x7F;
                    }
                } else {
                    self.level_latch[level] &= !bits;
                }
            }
            REG_SND_COM => {
                let old = self.snd_com;
                self.snd_com = (merge(u32::from(old) << 16) >> 16) as u16;
                if (old ^ self.snd_com) & (3 << 9) != 0 {
                    self.snd_restart();
                }
                self.input.set_active(self.snd_com & SNDCOM_INEN != 0);
            }
            REG_SINGER_CTL => self.singer_ctl = merge(self.singer_ctl),
            REG_SND_IN_BASE => self.snd_in_base = merge(self.snd_in_base) & !0xF,
            REG_SND_OUT_BASE => self.snd_out_base = merge(self.snd_out_base) & !0xF,
            REG_SND_SIZE => {
                self.snd_size = (merge(u32::from(self.snd_size) << 16) >> 16) as u16 & 0x7FC;
                self.snd_restart();
            }
            REG_DSP_OVERRUN => {
                if mask & 0xFF00_0000 != 0 {
                    let bits = (val >> 24) as u8;
                    if bits & 0x80 != 0 {
                        self.dsp_overrun |= bits & 7;
                    } else {
                        self.dsp_overrun &= !bits & 7;
                    }
                    let (level, bit) = LV5_FRMOVRN;
                    if self.dsp_overrun & OVRN_FRMOVRN != 0 {
                        self.level_src[level] |= bit;
                    } else {
                        self.level_src[level] &= !bit;
                    }
                }
            }
            REG_DMA_CTRL..=REG_DMA_CTRL_END => {
                if mask & 0xFFFF_0000 != 0 {
                    self.dma_ctrl_write(((reg - REG_DMA_CTRL) >> 4) as usize, (val >> 16) as u16);
                }
            }
            REG_DMA_SETS..=REG_DMA_SETS_END => {
                let c = ((reg - REG_DMA_SETS) >> 5) as usize;
                let set = &mut self.dma_sets[c][((reg >> 4) & 1) as usize];
                match reg & 0xC {
                    0 => set.addr = merge(set.addr),
                    4 => set.count = merge(set.count),
                    // Bit 15 tells whether the bits written are set or cleared
                    8 if mask & 0xFFFF_0000 != 0 => {
                        let bits = (val >> 16) as u16
                            & (CMD_IE | CMD_ENABLED | CMD_DIR | CMD_IF | CMD_CIRCULAR);
                        if val & 0x8000_0000 != 0 {
                            set.cmd |= bits;
                        } else {
                            set.cmd &= !bits;
                        }
                    }
                    _ => (),
                }
                // A new set 0 address: a circular channel starts with its first block
                if reg & 0x1C == 0 {
                    self.circ_second[c] = false;
                }
                self.dma_update_irq();
            }
            _ => log::warn!("PSC: write {:08X} to register {:03X}", val, reg),
        }
    }

    /// An access of `len` bytes to the PSC's registers, as the bus gives it
    pub fn read(&self, addr: Address, len: u32) -> u32 {
        let shift = 8 * (4 - (addr & 3) - len);
        let mask = if len == 4 { !0 } else { (1 << (8 * len)) - 1 };
        (self.read_long(addr & 0x1FFC) >> shift) & mask
    }

    pub fn write(&mut self, addr: Address, len: u32, val: u32) {
        let shift = 8 * (4 - (addr & 3) - len);
        let mask = if len == 4 {
            !0
        } else {
            ((1 << (8 * len)) - 1) << shift
        };
        self.write_long(addr & 0x1FFC, val << shift, mask);
    }
}

impl Debuggable for Psc {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_byte_bin, dbgprop_group};

        vec![
            dbgprop_group!(
                "Pseudo-VIA 2",
                vec![
                    dbgprop_byte_bin!("IFR", self.ifr),
                    dbgprop_byte_bin!("IER", self.ier),
                    dbgprop_byte_bin!("Slot lines", self.slot_lines),
                ]
            ),
            dbgprop_group!(
                "Levels 3-6",
                (0..4)
                    .flat_map(|l| {
                        [
                            dbgprop_byte_bin!(
                                format!("Level {} flags", l + 3),
                                self.level_flags(l)
                            ),
                            dbgprop_byte_bin!(
                                format!("Level {} enables", l + 3),
                                self.level_ier[l]
                            ),
                        ]
                    })
                    .collect()
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mac::dma::DmaOutcome;

    /// No RAM: reads leave the data as it is
    struct NoRam;

    impl DmaOps for NoRam {
        fn read(&mut self, _addr: Address, _data: &mut [u8]) -> DmaOutcome {
            DmaOutcome {
                latency: 0,
                ok: false,
            }
        }

        fn write(&mut self, _addr: Address, _data: &[u8]) -> DmaOutcome {
            DmaOutcome {
                latency: 0,
                ok: false,
            }
        }
    }

    #[test]
    fn scc_interrupts_on_level_4_when_enabled() {
        let mut psc = Psc::new(40_000_000);
        psc.set_scc_irq(true);
        assert_eq!(psc.irq_level(), None);
        // Enable bit 1 of level 4
        psc.write(0x144, 1, 0x82);
        assert_eq!(psc.irq_level(), Some(4));
        assert_eq!(psc.read(0x140, 1), 0x82);
        // Level 6 wins when it is enabled too
        psc.write(0x164, 4, 0x8200_0000);
        assert_eq!(psc.irq_level(), Some(6));
    }

    #[test]
    fn slot_lines_are_active_low_on_the_pseudo_via() {
        let mut psc = Psc::new(40_000_000);
        psc.set_slot_lines(1 << SLOT_VIDEO);
        assert_eq!(psc.via2_read(0x200), 0x3F);
        assert_eq!(psc.via2_read(13 * 0x200), PV_ANY_SLOT);
        psc.via2_write(14 * 0x200, 0x80 | PV_ANY_SLOT);
        assert_eq!(psc.irq_level(), Some(2));
        assert_eq!(psc.via2_read(13 * 0x200), 0x80 | PV_ANY_SLOT);
    }

    #[test]
    fn sound_phase_and_frames() {
        let mut psc = Psc::new(48_000);
        // 48 kHz, frames of 8 samples, with their interrupt
        psc.write(REG_SND_SIZE, 2, 8);
        psc.write(REG_SND_COM, 2, 0x0400 | u32::from(SNDCOM_FRMIE));
        psc.tick(3, &mut NoRam);
        assert_eq!(psc.read(REG_SND_PHASE, 4), 3 << 6);
        assert_eq!(psc.via2_read(13 * 0x200) & PV_SND_FRAME, 0);
        psc.tick(5, &mut NoRam);
        assert_eq!(psc.via2_read(13 * 0x200) & PV_SND_FRAME, PV_SND_FRAME);
        // The phase goes round the two frames
        psc.tick(9, &mut NoRam);
        assert_eq!(psc.read(REG_SND_PHASE, 4), 1 << 6);
    }

    /// A RAM of a few KB
    struct Ram(Vec<u8>);

    impl DmaOps for Ram {
        fn read(&mut self, addr: Address, data: &mut [u8]) -> DmaOutcome {
            let a = addr as usize;
            data.copy_from_slice(&self.0[a..a + data.len()]);
            DmaOutcome {
                latency: 0,
                ok: true,
            }
        }

        fn write(&mut self, addr: Address, data: &[u8]) -> DmaOutcome {
            let a = addr as usize;
            self.0[a..a + data.len()].copy_from_slice(data);
            DmaOutcome {
                latency: 0,
                ok: true,
            }
        }
    }

    /// Keeps what is sent to it
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<f32>>>);

    impl AudioSink for Capture {
        fn send(&self, buffer: crate::renderer::AudioBuffer) -> anyhow::Result<()> {
            self.0.lock().unwrap().extend_from_slice(&buffer);
            Ok(())
        }

        fn is_full(&self) -> bool {
            false
        }

        fn is_empty(&self) -> bool {
            true
        }
    }

    #[test]
    fn sound_goes_to_the_host_as_the_speed_wants() {
        let mut psc = Psc::new(OUT_RATE);
        let captured = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        psc.set_sink(Box::new(Capture(captured.clone())));
        let mut ram = Ram(vec![0; 0x2000]);
        psc.write(REG_SINGER_CTL, 4, 0);
        psc.write(REG_SND_OUT_BASE, 4, 0x100);
        psc.write(REG_SND_SIZE, 2, 0x200);
        psc.write(REG_SND_COM, 2, 0x0400 | u32::from(SNDCOM_OUTEN));
        // Uncapped, nothing holds the emulation back
        psc.set_speed(EmulatorSpeed::Uncapped);
        psc.tick(8192, &mut ram);
        assert!(captured.lock().unwrap().is_empty());
        // Dynamic, silence doesn't either
        psc.set_speed(EmulatorSpeed::Dynamic);
        psc.tick(8192, &mut ram);
        assert!(captured.lock().unwrap().is_empty());
        // Accurate, it all goes
        psc.set_speed(EmulatorSpeed::Accurate);
        psc.tick(8192, &mut ram);
        assert!(!captured.lock().unwrap().is_empty());
    }

    #[test]
    fn sound_output_plays_the_buffer() {
        let mut psc = Psc::new(OUT_RATE);
        let captured = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        psc.set_sink(Box::new(Capture(captured.clone())));
        // A square wave in the buffer at $100, 8 samples up and 8 down
        let mut ram = Ram(vec![0; 0x2000]);
        for i in 0..0x400 {
            let level: i16 = if i & 8 == 0 { 0x4000 } else { -0x4000 };
            let [h, l] = level.to_be_bytes();
            ram.0[0x100 + i * 4..0x104 + i * 4].copy_from_slice(&[h, l, h, l]);
        }
        psc.write(REG_SINGER_CTL, 4, 0);
        psc.write(REG_SND_OUT_BASE, 4, 0x100);
        psc.write(REG_SND_SIZE, 2, 0x200);
        psc.write(REG_SND_COM, 2, 0x0400 | u32::from(SNDCOM_OUTEN));
        psc.tick(4096, &mut ram);
        let peak = |psc_out: &[f32]| psc_out.iter().fold(0f32, |m, s| m.max(s.abs()));
        let out = captured.lock().unwrap().clone();
        assert!(peak(&out[out.len() / 2..]) > 0.3, "{}", peak(&out));

        // Muted, it is silent
        captured.lock().unwrap().clear();
        psc.write(REG_SINGER_CTL, 4, SINGER_MUTE);
        psc.tick(8192, &mut ram);
        let out = captured.lock().unwrap().clone();
        assert!(peak(&out[out.len() / 2..]) < 0.01, "{}", peak(&out));
    }

    struct Source(std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<f32>>>);

    impl AudioSource for Source {
        fn set_active(&self, _active: bool) {}

        fn read(&self, into: &mut std::collections::VecDeque<f32>) {
            into.extend(self.0.lock().unwrap().drain(..));
        }
    }

    #[test]
    fn sound_input_records_each_half() {
        let mut psc = Psc::new(OUT_RATE);
        let host = std::sync::Arc::default();
        psc.set_source(Box::new(Source(std::sync::Arc::clone(&host))));
        host.lock()
            .unwrap()
            .extend([0.5, -0.5].iter().cycle().take(2 * 4000));
        let mut ram = Ram(vec![0; 0x2000]);
        psc.write(REG_SINGER_CTL, 4, 0);
        psc.write(REG_SND_IN_BASE, 4, 0x100);
        psc.write(REG_SND_SIZE, 2, 0x40);
        psc.write(REG_SND_COM, 2, 0x0400 | u32::from(SNDCOM_INEN));
        let sample = |ram: &Ram, i: usize| {
            let b = &ram.0[0x100 + i * 4..0x104 + i * 4];
            [
                i16::from_be_bytes([b[0], b[1]]),
                i16::from_be_bytes([b[2], b[3]]),
            ]
        };
        psc.tick(0x40, &mut ram);
        assert_eq!(sample(&ram, 0), [16383, -16383]);
        assert_eq!(sample(&ram, 0x3F), [16383, -16383]);
        assert_eq!(sample(&ram, 0x40), [0, 0]);
        psc.tick(0x40, &mut ram);
        assert_eq!(sample(&ram, 0x7F), [16383, -16383]);

        // The CD input has nothing on it
        psc.write(REG_SINGER_CTL, 4, SINGER_INPUT_CD);
        psc.tick(0x40, &mut ram);
        assert!(sample(&ram, 0).iter().all(|s| s.abs() <= 1));
    }

    #[test]
    fn dma_command_bits_are_set_or_cleared() {
        let mut psc = Psc::new(40_000_000);
        // Channel 0, set 0: enable and direction, then clear the direction
        psc.write(0x1008, 2, 0x8A00);
        assert_eq!(psc.read(0x1008, 2), 0x0E00);
        psc.write(0x1008, 2, 0x0200);
        assert_eq!(psc.read(0x1008, 2), 0x0C00);
    }

    /// Arms set `s` of channel `c`: its address, count and command bits
    fn arm(psc: &mut Psc, c: u32, s: u32, addr: u32, count: u32, cmd: u16) {
        let set = 0x1000 + 0x20 * c + 0x10 * s;
        psc.write(set, 4, addr);
        psc.write(set + 4, 4, count);
        psc.write(set + 8, 2, 0x8000 | u32::from(cmd));
    }

    /// An SCC register of a channel: A's control port at 1, B's at 0
    fn scc_wr(scc: &mut Scc, ch: SccCh, reg: u8, val: u8) {
        let port = if ch == SccCh::A { 1 } else { 0 };
        crate::bus::BusMember::write(scc, port, reg);
        crate::bus::BusMember::write(scc, port, val);
    }

    #[test]
    fn scc_receive_dma_goes_on_in_the_other_set() {
        let mut psc = Psc::new(40_000_000);
        let mut scc = Scc::new(crate::mac::scc::RTXC_FREQUENCY);
        let mut ram = Ram(vec![0; 0x400]);
        // The receiver on, 8 bits; /W//REQ A: enabled, a DMA request, on the receiver
        scc_wr(&mut scc, SccCh::A, 3, 0xC1);
        scc_wr(&mut scc, SccCh::A, 1, 0xE0);
        psc.write(0xC40, 2, 0x8000 | u32::from(CTRL_CIE));
        arm(&mut psc, 4, 0, 0x100, 4, CMD_ENABLED | CMD_DIR | CMD_IE);
        arm(&mut psc, 4, 1, 0x200, 8, CMD_ENABLED | CMD_DIR);
        psc.scc_dma(&mut scc, &mut ram);
        assert_eq!(&ram.0[0x100..0x104], [0; 4]);

        scc.push_rx(SccCh::A, b"hello!");
        psc.scc_dma(&mut scc, &mut ram);
        assert_eq!(&ram.0[0x100..0x104], b"hell");
        assert_eq!(&ram.0[0x200..0x202], b"o!");
        // The first set is done and interrupts, the second goes on
        assert_eq!(psc.read(0x1088, 2) as u16 & (CMD_IF | CMD_ENABLED), CMD_IF);
        assert_eq!(psc.read(0x1094, 4), 6);
        assert_eq!(psc.read(0x1090, 4), 0x202);
        assert_ne!(psc.read(0xC40, 2) as u16 & CTRL_CIRQ, 0);
        assert_eq!(psc.dma_irq_status(), 0x8000_0000 >> 4);
    }

    #[test]
    fn scc_transmit_dma_on_the_transmitter_and_the_request_pin() {
        let mut psc = Psc::new(40_000_000);
        let mut scc = Scc::new(crate::mac::scc::RTXC_FREQUENCY);
        let mut ram = Ram(vec![0; 0x400]);
        ram.0[0x300..0x303].copy_from_slice(b"abc");
        ram.0[0x340..0x342].copy_from_slice(b"de");
        // Nothing moves while the transmitter is off and the pins aren't asking for it
        arm(&mut psc, 6, 0, 0x300, 3, CMD_ENABLED);
        arm(&mut psc, 5, 0, 0x340, 2, CMD_ENABLED);
        psc.scc_dma(&mut scc, &mut ram);
        assert!(scc.take_tx(SccCh::A).is_empty());
        assert!(scc.take_tx(SccCh::B).is_empty());

        // As the serial driver of Mac OS 8.1 sets up the modem port: /W//REQ A on the
        // receiver, /DTR//REQ A off, the transmitter on. Channel 6 sends as it takes bytes.
        scc_wr(&mut scc, SccCh::A, 1, 0xE4);
        scc_wr(&mut scc, SccCh::A, 14, 0x01);
        scc_wr(&mut scc, SccCh::A, 5, 0xEA);
        // /W//REQ B on the transmitter for channel 5
        scc_wr(&mut scc, SccCh::B, 1, 0xC0);
        psc.scc_dma(&mut scc, &mut ram);
        assert_eq!(scc.take_tx(SccCh::A), b"abc");
        assert_eq!(scc.take_tx(SccCh::B), b"de");
        assert_eq!(psc.read(0x10C8, 2) as u16 & (CMD_IF | CMD_ENABLED), CMD_IF);
    }

    #[test]
    fn a_flush_ends_the_set_as_the_serial_driver_waits_for() {
        // As the serial driver of Mac OS 8.1 does when a program opens the modem port
        let mut psc = Psc::new(40_000_000);
        psc.write(0x1088, 2, 0x9200);
        psc.write(0x1098, 2, 0x9200);
        psc.write(0xC40, 2, 0x9000);
        psc.write(0xC40, 2, 0x0400);
        psc.write(0x1080, 4, 0x1A_F000);
        psc.write(0x1084, 4, 0x800);
        psc.write(0x1088, 2, 0x8800);
        assert_eq!(psc.read(0xC40, 2) as u16 & CTRL_CIRQ, 0);
        psc.write(0xC40, 2, 0x8200);
        assert_ne!(psc.read(0xC40, 2) as u16 & CTRL_CIRQ, 0);
        assert_eq!(psc.read(0x1088, 2) as u16 & (CMD_IF | CMD_ENABLED), CMD_IF);
        assert_eq!(psc.read(0x1084, 4), 0x800);
    }

    #[test]
    fn scc_dma_moves_only_the_way_the_pin_asks() {
        let mut psc = Psc::new(40_000_000);
        let mut scc = Scc::new(crate::mac::scc::RTXC_FREQUENCY);
        let mut ram = Ram(vec![0; 0x400]);
        // /W//REQ A on the receiver, but the set transmits
        scc_wr(&mut scc, SccCh::A, 3, 0xC1);
        scc_wr(&mut scc, SccCh::A, 1, 0xE0);
        arm(&mut psc, 4, 0, 0x100, 4, CMD_ENABLED);
        scc.push_rx(SccCh::A, b"x");
        psc.scc_dma(&mut scc, &mut ram);
        assert!(scc.take_tx(SccCh::A).is_empty());
        assert_eq!(psc.read(0x1084, 4), 4);
        // A wait, not a request: nothing either
        scc_wr(&mut scc, SccCh::A, 1, 0xA0);
        arm(&mut psc, 4, 0, 0x100, 4, CMD_ENABLED | CMD_DIR);
        psc.scc_dma(&mut scc, &mut ram);
        assert_eq!(ram.0[0x100], 0);
    }

    #[test]
    fn circular_receive_takes_turns_in_two_blocks() {
        // As the GeoPort's serial layer sets up channel 4
        let mut psc = Psc::new(40_000_000);
        let mut scc = Scc::new(crate::mac::scc::RTXC_FREQUENCY);
        let mut ram = Ram(vec![0; 0x400]);
        scc_wr(&mut scc, SccCh::A, 3, 0xC1);
        scc_wr(&mut scc, SccCh::A, 1, 0xE0);
        psc.write(0xC40, 2, 0x8400);
        psc.write(0x1090, 4, 0x200);
        psc.write(0x1080, 4, 0x200);
        psc.write(0x1094, 4, 4);
        psc.write(0x1084, 4, 4);
        psc.write(0x1088, 2, 0xD200);
        scc.push_rx(SccCh::A, b"abcdef");
        // Paused: nothing moves
        psc.scc_dma(&mut scc, &mut ram);
        assert_eq!(ram.0[0x200], 0);
        psc.write(0xC40, 2, 0x0400);
        psc.scc_dma(&mut scc, &mut ram);
        assert_eq!(&ram.0[0x200..0x206], b"abcdef");
        assert_eq!(psc.read(0x1084, 4), 2);
        assert_ne!(psc.read(0x1088, 2) as u16 & CMD_IF, 0);
    }
}
