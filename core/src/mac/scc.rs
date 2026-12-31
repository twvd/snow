use std::collections::VecDeque;

use super::geoport::GeoPortAdapter;
use crate::{
    bus::{Address, BusMember},
    tickable::Ticks,
    types::{Byte, Field16},
};
use log::*;
use num_derive::{FromPrimitive, ToPrimitive};
use num_traits::{FromPrimitive, ToPrimitive};
use proc_bitfield::bitfield;
use serde::{Deserialize, Serialize};

#[derive(Debug, FromPrimitive, ToPrimitive)]
enum SccCommand {
    Null = 0b000,
    PointHigh = 0b001,
    ResetExtStatusInt = 0b010,
    /// Send Abort (SDLC)
    SendAbort = 0b011,
    /// Enable interrupt on next RX character
    IntNextRx = 0b100,
    /// Reset TX interrupt pending
    ResetTxInt = 0b101,
    ResetError = 0b110,
    ResetHighestIUS = 0b111,
}

#[derive(Debug, FromPrimitive, ToPrimitive)]
enum SccIrqPending {
    BTxEmpty = 0b000,
    BExtStatusChange = 0b001,
    BRxAvailable = 0b010,
    BSpecialReceive = 0b011,
    ATxEmpty = 0b100,
    AExtStatusChange = 0b101,
    ARxAvailable = 0b110,
    ASpecialReceive = 0b111,
}

bitfield! {
    /// SCC read register 0
    /// Transmit and Receive buffer status and external status
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct RdReg0(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        /// RX character available
        pub rx_char: bool @ 0,
        /// Zero Count
        pub zero: bool @ 1,
        /// TX buffer empty
        pub tx_empty: bool @ 2,
        /// DCD
        pub dcd: bool @ 3,
        /// Sync/hunt
        pub sync_hunt: bool @ 4,
        /// CTS
        pub cts: bool @ 5,
        /// TX underrun/EOM
        pub tx_underrun: bool @ 6,
        /// Break/abort
        pub break_abort: bool @ 7,
    }
}

bitfield! {
    /// SCC read register 1
    /// Special Receive Condition status bits and the residue codes for the l-field in SDLC mode
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize,Default)]
    pub struct RdReg1(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub all_sent: bool @ 0,
        pub residue: u8 @ 1..=3,
        pub parity_error: bool @ 4,
        pub rx_overrun_err: bool @ 5,
        pub crc_framing_err: bool @ 6,
        pub end_of_frame: bool @ 7,
    }
}

bitfield! {
    /// SCC read register 2
    /// Interrupt vector/status bits
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RdReg2(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub intvec: u8 @ 0..=7,
        pub status_low: u8 @ 1..=3,
        pub status_high: u8 @ 4..=6,
    }
}

bitfield! {
    /// SCC read register 3
    /// Interrupt pending
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct RdReg3(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub b_ext_status_ip: bool @ 0,
        pub b_tx_ip: bool @ 1,
        pub b_rx_ip: bool @ 2,
        pub a_ext_status_ip: bool @ 3,
        pub a_tx_ip: bool @ 4,
        pub a_rx_ip: bool @ 5,
    }
}

bitfield! {
    /// SCC write register 0
    /// CRC initialize, initialization commands for the various modes, register pointers
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct WrReg0(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub reg: u8 @ 0..=2,
        pub cmdcode: u8 [try_get_fn SccCommand::from_u8 -> Option<SccCommand>] @ 3..=5,
        pub crcreset: u8 @ 6..=7,
    }
}

bitfield! {
    /// SCC write register 1
    /// Transmit/Receive Interrupt and Data Transfer Mode Definition
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct WrReg1(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub ext_ie: bool @ 0,
        pub tx_ie: bool @ 1,
        pub parity_special: bool @ 2,
        pub rx_ie: u8 @ 3..=4,
        /// /W//REQ follows the receiver (else the transmitter)
        pub wreq_rx: bool @ 5,
        /// /W//REQ is a DMA request (else a wait)
        pub wreq_request: bool @ 6,
        /// /W//REQ is enabled
        pub wreq_enable: bool @ 7,
    }
}

bitfield! {
    /// SCC write register 3
    /// Receive Parameters and Control
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct WrReg3(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub rx_enable: bool @ 0,
        pub sync_load_inhibit: bool @ 1,
        pub sdlc_address_search: bool @ 2,
        pub rx_crc_enable: bool @ 3,
        /// Enable hunt mode
        pub hunt: bool @ 4,
        /// Automatic control of DCD/CTS
        pub auto_enables: bool @ 5,
        pub data_bits: u8 @ 6..=7,
    }
}

bitfield! {
    /// SCC write register 5
    /// Transmit parameters and controls
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct WrReg5(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub tx_crc: bool @ 0,
        pub rts: bool @ 1,
        pub sdlc: bool @ 2,
        pub tx_enable: bool @ 3,
        pub send_break: bool @ 4,
        pub databits: u8 @ 5..=6,
        pub dtr: bool @ 7,
    }
}

bitfield! {
    /// SCC write register 9
    /// Master Interrupt Control and Reset
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct WrReg9(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        /// Vector Includes Status
        pub vis: bool @ 0,
        /// No Vector
        pub nv: bool @ 1,
        pub dlc: bool @ 2,
        /// Master Interrupt Enable
        pub mie: bool @ 3,
        /// Status high/status low
        pub st_high_low: bool @ 4,
        pub intack: bool @ 5,
    }
}

bitfield! {
    /// SCC write register 15
    /// External/status interrupt control
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct WrReg15(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        /// WR7' enable (alternate register access) - should always be 0
        pub wr7_prime_en: bool @ 0,
        pub zero_count: bool @ 1,
        /// SDLC status FIFO enable
        pub sdlc_fifo: bool @ 2,
        pub dcd: bool @ 3,
        pub sync_hunt: bool @ 4,
        pub cts: bool @ 5,
        /// TX underrun / EOM
        pub tx_underrun: bool @ 6,
        pub break_abort: bool @ 7,
    }
}

bitfield! {
    /// SCC read register 15
    /// External/status interrupt control
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct RdReg15(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        pub zero_count: bool @ 1,
        pub dcd: bool @ 3,
        pub sync_hunt: bool @ 4,
        pub cts: bool @ 5,
        /// TX underrun / EOM
        pub tx_underrun: bool @ 6,
        pub break_abort: bool @ 7,
    }
}

/// What a DMA request pin of the SCC asks for, and whether it asks now
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaRequest {
    Rx(bool),
    Tx(bool),
}

#[derive(
    Debug, ToPrimitive, Eq, PartialEq, Copy, Clone, Serialize, Deserialize, strum::EnumIter,
)]
pub enum SccCh {
    A = 0,
    B = 1,
}

#[derive(Default, Serialize, Deserialize)]
struct SccChannel {
    sdlc: bool,
    hunt: bool,
    tx_enable: bool,
    rx_enable: bool,
    ext_ip: bool,
    tx_ip: bool,
    tx_ie: bool,
    rx_ip: bool,
    /// TX underrun/EOM latch (RR0 bit 6): cleared by the WR0 crcreset
    /// 0b11 command, set by the SCC when a frame finishes transmitting
    tx_underrun: bool,
    /// RX interrupt mode from WR1 bits 3-4:
    /// 0 = disabled, 1 = first char or special, 2 = all chars or special, 3 = special only
    rx_int_mode: u8,
    /// First character flag - set when enabling "int on first char" mode
    first_char: bool,
    ext_ie: bool,
    dcd: bool,
    dcd_ie: bool,

    reg15: u8,

    /// The /W//REQ pin setup, WR1 bits 5-7
    #[serde(default)]
    wreq: u8,
    /// The /DTR//REQ pin is a transmit DMA request (WR14 bit 2)
    #[serde(default)]
    dtr_req: bool,

    /// Local loopback (WR14 bit 4)
    loopback: bool,

    /// Baud rate generator enabled (WR14 bit 0)
    brg_enable: bool,
    /// Baud rate generator time constant
    brg_constant: Field16,
    /// Elapsed SCC clocks in the current baud rate generator period
    brg_clocks: Ticks,
    zero_count: bool,
    zero_count_ie: bool,

    tx_queue: VecDeque<u8>,
    rx_queue: VecDeque<u8>,

    /// SDLC station address (WR6) - used for LocalTalk node address
    sdlc_address: u8,
    /// SDLC address search mode (WR3 bit 2) - hardware destination filter
    sdlc_address_search_mode: bool,

    // LocalTalk/SDLC frame state
    /// Current LocalTalk RX frame (complete LLAP packet)
    lt_rx_frame: Option<Vec<u8>>,
    /// Offset into current frame (including 2 CRC bytes at end)
    lt_rx_offset: usize,
    /// End of frame flag (set after CRC bytes read)
    lt_end_of_frame: bool,
    /// Pre-buffered RX byte
    lt_rx_buff: u8,
    /// RX character available flag
    lt_rx_chr_avail: bool,
    /// Flag set when LocalTalk needs to be polled (RX just re-enabled)
    localtalk_poll_needed: bool,

    // LocalTalk/SDLC TX frame state
    /// SDLC TX frame accumulation buffer
    lt_tx_frame: Vec<u8>,
    /// The guest ended a frame since the bridge last asked
    lt_tx_frame_ended: bool,
    /// A frame the receiver was turned off on before the guest read any
    /// of it, for the bridge to deliver again
    lt_rx_unread: Option<Vec<u8>>,
    /// RTxC clocks since the guest finished reading a received frame
    lt_rx_quiet: Ticks,
}

/// Clock of the RTxCA and RTxCB pins of the SCC on most Macs, C3.7M, which
/// the baud rate generators run from
pub const RTXC_FREQUENCY: Ticks = 3_672_000;

/// Zilog Z8530 Serial Communications Controller
#[derive(Default, Serialize, Deserialize)]
pub struct Scc {
    /// Channels
    /// 0 = Channel A, 1 = Channel B
    ch: [SccChannel; 2],

    /// Frequency of the RTxC pins
    rtxc_frequency: Ticks,
    /// RTxC clocks times the frequency of tick(), not yet passed on
    rtxc_clock: Ticks,
    /// RTxC clocks since the SCC was created: emulated time, for the
    /// bridges' timers
    rtxc_elapsed: Ticks,

    /// Selected register
    reg: usize,

    /// Interrupt vector
    intvec: u8,

    /// Master interrupt control (register 9)
    mic: WrReg9,

    /// A GeoPort Telecom Adapter on channel A
    #[serde(default)]
    geoport: Option<GeoPortAdapter>,
}

impl Scc {
    /// Creates an SCC whose RTxC pins get `rtxc_frequency`
    pub fn new(rtxc_frequency: Ticks) -> Self {
        let mut scc = Self {
            rtxc_frequency,
            ..Self::default()
        };
        // The Z8530 resets with RR0 = 01xxx100: the Tx Underrun/EOM
        // latch (bit 6) and Tx Empty (bit 2) both set (the
        // datasheet's reset state)
        for ch in &mut scc.ch {
            ch.tx_underrun = true;
        }
        scc
    }

    fn read_data(&mut self, ch: SccCh) -> u8 {
        let chi = ch.to_usize().unwrap();

        // LocalTalk/SDLC mode: read from frame buffer
        if self.ch[chi].sdlc {
            return self.read_data_sdlc(chi);
        }

        self.ch[chi].first_char = false;
        let val = self.ch[chi].rx_queue.pop_front().unwrap_or(0);
        if self.ch[chi].rx_queue.is_empty() {
            self.ch[chi].rx_ip = false;
        }
        val
    }

    /// Read data byte in SDLC mode (LocalTalk)
    fn read_data_sdlc(&mut self, chi: usize) -> u8 {
        // Get the pre-buffered value
        let value = self.ch[chi].lt_rx_buff;

        // Clear first_char flag after reading (important for RxIntMode 1)
        self.ch[chi].first_char = false;

        // Advance to next byte
        self.lt_rx_buff_advance(chi);

        value
    }

    /// Whether the LocalTalk frame trace prints: it follows the built-in
    /// AppleTalk node's wire debug switch
    fn lt_trace() -> bool {
        crate::mac::localtalk_bridge::LocalTalkBridge::wire_debug()
    }

    /// Advance the RX buffer to the next byte
    fn lt_rx_buff_advance(&mut self, chi: usize) {
        // If no frame, clear chr_avail and set flag byte
        let Some(ref frame) = self.ch[chi].lt_rx_frame else {
            self.ch[chi].lt_rx_buff = 0x7E;
            self.ch[chi].lt_rx_chr_avail = false;
            return;
        };

        let frame_len = frame.len();
        let offset = self.ch[chi].lt_rx_offset;

        if offset < frame_len {
            // Return frame data
            self.ch[chi].lt_rx_buff = frame[offset];
        } else {
            // CRC bytes
            let crc_offset = offset - frame_len;
            // After reading second CRC byte (crc_offset == 1), signal end of frame
            if crc_offset == 1 {
                // Clear the frame and signal EOF
                self.ch[chi].lt_rx_quiet = 0;
                self.ch[chi].lt_rx_frame = None;
                self.ch[chi].lt_end_of_frame = true;
                self.ch[chi].hunt = true;
                // Check for queued frames
                self.lt_check_queued_frame(chi);
            }
            self.ch[chi].lt_rx_buff = 0; // CRC byte value
        }

        self.ch[chi].lt_rx_offset += 1;
    }

    fn write_data(&mut self, ch: SccCh, val: u8) {
        let chi = ch.to_usize().unwrap();
        if ch == SccCh::A
            && let Some(pod) = &mut self.geoport
        {
            pod.tx(val, self.rtxc_elapsed);
        }
        // In SDLC mode the LocalTalk bridge extracts complete packets
        // from the byte stream, so have the emulator poll it right away:
        // the driver's CTS poll window is too short to wait for the next
        // tick batch
        if self.ch[chi].sdlc {
            self.ch[chi].localtalk_poll_needed = true;
        }
        if self.ch[chi].tx_enable && self.ch[chi].tx_ie && self.mic.mie() {
            self.ch[chi].tx_ip = true;
        }

        if self.ch[chi].loopback {
            // Do local loopback
            self.ch[chi].rx_queue.push_back(val);
            if self.mic.mie() && self.ch[chi].rx_int_mode != 0 {
                self.ch[chi].rx_ip = true;
            }
            return;
        }

        // Always push to tx_queue for the byte-stream path (try_extract_packets)
        self.ch[chi].tx_queue.push_back(val);

        // In SDLC mode, also accumulate for frame boundary detection
        if self.ch[chi].sdlc {
            self.ch[chi].lt_tx_frame.push(val);
        }
    }

    fn get_irq_pending(&self) -> Option<SccIrqPending> {
        if !self.mic.mie() {
            return None;
        }

        // Check channel A TX first (highest priority after master disable)
        if self.ch[0].tx_ip && self.ch[0].tx_ie {
            return Some(SccIrqPending::ATxEmpty);
        }

        // Channel B receive interrupt (based on RxIntMode)
        let b_rx_int = self.check_rx_interrupt(1);
        if b_rx_int {
            return Some(SccIrqPending::BRxAvailable);
        }

        // Channel B special receive (EndOfFrame)
        let b_rx_special = self.ch[1].lt_end_of_frame && self.ch[1].rx_int_mode != 0;
        if b_rx_special {
            return Some(SccIrqPending::BSpecialReceive);
        }

        // Channel B TX
        if self.ch[1].tx_ip && self.ch[1].tx_ie {
            return Some(SccIrqPending::BTxEmpty);
        }

        // Channel A receive interrupt (based on RxIntMode)
        if self.check_rx_interrupt(0) {
            return Some(SccIrqPending::ARxAvailable);
        }

        // External/status interrupts
        if self.ch[0].ext_ip && self.ch[0].ext_ie {
            return Some(SccIrqPending::AExtStatusChange);
        }
        if self.ch[1].ext_ip && self.ch[1].ext_ie {
            return Some(SccIrqPending::BExtStatusChange);
        }

        None
    }

    /// Check if a receive interrupt should fire based on RxIntMode
    fn check_rx_interrupt(&self, chi: usize) -> bool {
        let ch = &self.ch[chi];
        let rx_chr_avail = self.has_rx_available(chi);

        match ch.rx_int_mode {
            0 => false, // disabled
            1 => {
                // Rx INT on 1st char or special condition
                rx_chr_avail && ch.first_char
            }
            2 => {
                // INT on all Rx char or special condition
                rx_chr_avail
            }
            3 => false, // special condition only (handled separately)
            _ => false,
        }
    }

    /// Check if channel has RX data available (considers SDLC mode)
    fn has_rx_available(&self, chi: usize) -> bool {
        if self.ch[chi].sdlc {
            self.ch[chi].lt_rx_chr_avail
        } else {
            !self.ch[chi].rx_queue.is_empty()
        }
    }

    fn read_ctrl(&mut self, ch: SccCh) -> u8 {
        let chi = ch.to_usize().unwrap();
        if ch == SccCh::A
            && self.reg == 0
            && let Some(pod) = &mut self.geoport
        {
            pod.rx_poll(self.rtxc_elapsed);
        }

        // Determine RX char available based on mode
        let rx_char_avail = if self.ch[chi].sdlc {
            // SDLC/LocalTalk mode: use lt_rx_chr_avail flag
            self.ch[chi].lt_rx_chr_avail
        } else {
            // Normal mode: char available if rx_queue not empty
            !self.ch[chi].rx_queue.is_empty()
        };

        let result = match (self.reg, ch) {
            (0 | 4, _) => *RdReg0::default()
                .with_zero(self.ch[chi].zero_count)
                .with_rx_char(rx_char_avail)
                .with_tx_empty(true)
                .with_tx_underrun(self.ch[chi].tx_underrun)
                .with_sync_hunt(self.ch[chi].hunt)
                .with_dcd(self.ch[chi].dcd),
            (1 | 5, _) => *RdReg1::default()
                .with_all_sent(true)
                .with_end_of_frame(self.ch[chi].lt_end_of_frame),
            (2 | 6, SccCh::B) => {
                // Modified interrupt vector
                let v = self
                    .get_irq_pending()
                    .map(|i| i.to_u8().unwrap())
                    .unwrap_or(0b011);
                if self.mic.st_high_low() {
                    let inv = ((v & 0b100) >> 2) | (v & 0b010) | ((v & 0b001) << 2);
                    *RdReg2(self.intvec).with_status_high(inv)
                } else {
                    *RdReg2(self.intvec).with_status_low(v)
                }
            }
            (2 | 6, SccCh::A) => self.intvec,
            (3, SccCh::B) => 0,
            (3, SccCh::A) => *RdReg3::default()
                .with_b_ext_status_ip(self.ch[1].ext_ip)
                .with_b_tx_ip(self.ch[1].tx_ip)
                .with_b_rx_ip(self.ch[1].rx_ip)
                .with_a_ext_status_ip(self.ch[0].ext_ip)
                .with_a_tx_ip(self.ch[0].tx_ip)
                .with_a_rx_ip(self.ch[0].rx_ip),
            (10, _) => {
                // Misc. status bits
                0
            }
            (12, _) => self.ch[chi].brg_constant.lsb(),
            (13, _) => self.ch[chi].brg_constant.msb(),
            (15, _) => self.ch[chi].reg15,
            _ => {
                warn!("Ch {:?} unimplemented ctrl read {}", ch, self.reg);
                0
            }
        };
        //debug!("Ch {:?} read ctrl {} = {:02X}", ch, self.reg, result);

        self.reg = 0;
        result
    }

    fn write_ctrl(&mut self, ch: SccCh, val: u8) {
        let chi = ch.to_usize().unwrap();
        let reg = self.reg;
        self.reg = 0;

        match reg {
            0 => {
                let r = WrReg0(val);
                // Register pointer
                self.reg = r.reg() as usize;

                match r.cmdcode().unwrap() {
                    SccCommand::Null => (),
                    SccCommand::ResetError => {
                        // Error Reset - clears EndOfFrame status
                        self.ch[chi].lt_end_of_frame = false;
                    }
                    SccCommand::PointHigh => self.reg |= 1 << 3,
                    SccCommand::ResetExtStatusInt => {
                        self.ch[chi].ext_ip = false;
                        self.ch[chi].zero_count = false;
                        self.ch[chi].lt_end_of_frame = false;
                    }
                    SccCommand::ResetTxInt => {
                        self.ch[chi].tx_ip = false;
                    }
                    SccCommand::IntNextRx => {
                        // "Enable Int on next Rx char" - sets FirstChar flag
                        self.ch[chi].first_char = true;
                        self.ch[chi].rx_ip = false;
                    }
                    SccCommand::SendAbort => {
                        // Abort SDLC frame in progress
                        self.ch[chi].lt_tx_frame.clear();
                    }
                    _ => {
                        warn!("unimplemented command {:?}", r.cmdcode().unwrap());
                    }
                }

                // CRC reset commands (bits 6-7 of WR0)
                match r.crcreset() {
                    0b10 => {
                        // Reset TX CRC Generator - prepare for new frame
                        self.ch[chi].lt_tx_frame.clear();
                    }
                    0b11 => {
                        // Reset TX Underrun/EOM Latch - the latch is set
                        // again when the frame finishes transmitting
                        self.ch[chi].tx_underrun = false;
                        if self.ch[chi].sdlc && !self.ch[chi].lt_tx_frame.is_empty() {
                            let frame = std::mem::take(&mut self.ch[chi].lt_tx_frame);
                            if Self::lt_trace() {
                                log::debug!(
                                    "SCC {:?}: sent frame {:02x?}, {} bytes",
                                    ch,
                                    &frame[..frame.len().min(3)],
                                    frame.len()
                                );
                            }
                            // The frame is fully transmitted at the
                            // boundary, so the underrun/EOM latch sets
                            self.ch[chi].tx_underrun = true;
                            self.ch[chi].lt_tx_frame_ended = true;
                            self.ch[chi].localtalk_poll_needed = true;
                        }
                    }
                    _ => {}
                }
            }
            1 => {
                let r = WrReg1(val);
                // The receiver asks for DMA, with its interrupts off
                if ch == SccCh::A
                    && val & 0xE0 == 0xE0
                    && val & 0x18 == 0
                    && let Some(pod) = &mut self.geoport
                {
                    pod.rx_dma(self.rtxc_elapsed, self.rtxc_frequency);
                }
                self.ch[chi].wreq = val & 0xE0;
                self.ch[chi].tx_ie = r.tx_ie();
                self.ch[chi].ext_ie = r.ext_ie();

                // RxIntMode from bits 3-4
                let new_rx_int_mode = r.rx_ie();
                if self.ch[chi].rx_int_mode != new_rx_int_mode {
                    self.ch[chi].rx_int_mode = new_rx_int_mode;
                    // When enabling "int on first char" mode, set first_char flag
                    if new_rx_int_mode == 1 {
                        self.ch[chi].first_char = true;
                    }
                }
            }
            2 => {
                self.intvec = val;
            }
            3 => {
                let r = WrReg3(val);
                let was_rx_enabled = self.ch[chi].rx_enable;
                if ch == SccCh::A
                    && r.rx_enable()
                    && !was_rx_enabled
                    && let Some(pod) = &mut self.geoport
                {
                    pod.rx_on();
                }

                // Track SDLC address search mode for bridge filtering
                self.ch[chi].sdlc_address_search_mode = r.sdlc_address_search();

                // Enter Hunt Mode takes effect immediately, even when a
                // frame is still buffered: the receiver stops tracking the
                // current frame (the buffered bytes stay readable)
                if r.hunt() {
                    self.ch[chi].hunt = true;
                    self.ch[chi].lt_end_of_frame = false;
                }
                // If RX is being disabled, clear the frame and chr_avail
                if !r.rx_enable() && was_rx_enabled {
                    // A frame the guest has not read a byte of goes back
                    // to the bridge. On a real line its sender would not
                    // have had a CTS from a receiver that is off, and
                    // would have sent it later (LLAP's RTS/CTS dialog,
                    // Inside AppleTalk ch1); dropping it lost frames the
                    // guest turned its receiver off on to answer the
                    // previous one
                    if self.ch[chi].lt_rx_offset <= 1 {
                        self.ch[chi].lt_rx_unread = self.ch[chi].lt_rx_frame.take();
                        if Self::lt_trace() && self.ch[chi].lt_rx_unread.is_some() {
                            log::debug!("SCC {:?}: receiver off, unread frame returned", ch);
                        }
                    } else if Self::lt_trace() && self.ch[chi].lt_rx_frame.is_some() {
                        log::debug!(
                            "SCC {:?}: receiver off, frame lost after {} bytes",
                            ch,
                            self.ch[chi].lt_rx_offset - 1
                        );
                    }
                    self.ch[chi].hunt = true;
                    self.ch[chi].lt_rx_frame = None;
                    self.ch[chi].lt_end_of_frame = false;
                    self.ch[chi].lt_rx_chr_avail = false;
                }
                if self.ch[chi].sdlc && r.rx_enable() != was_rx_enabled && Self::lt_trace() {
                    log::debug!(
                        "SCC {:?}: receiver {}",
                        ch,
                        if r.rx_enable() { "on" } else { "off" }
                    );
                }
                self.ch[chi].rx_enable = r.rx_enable();

                // If RX is being enabled (was disabled, now enabled), and we're in SDLC mode,
                // signal that LocalTalk bridge should be polled immediately
                if r.rx_enable() && !was_rx_enabled && self.ch[chi].sdlc {
                    self.ch[chi].localtalk_poll_needed = true;
                    // Start any frame that arrived while RX was disabled
                    self.lt_check_queued_frame(chi);
                }
            }
            5 => {
                let r = WrReg5(val);
                if ch == SccCh::A
                    && let Some(pod) = &mut self.geoport
                {
                    pod.dtr(r.dtr());
                }
                let was_tx_enabled = self.ch[chi].tx_enable;
                self.ch[chi].tx_enable = r.tx_enable();
                self.ch[chi].tx_ip = false;

                // When TxEnable transitions to true in SDLC mode, clear TX frame buffer
                if r.tx_enable() && !was_tx_enabled && self.ch[chi].sdlc {
                    self.ch[chi].lt_tx_frame.clear();
                }
            }
            6 => {
                // WR6: SDLC station address - used for LocalTalk node address
                self.ch[chi].sdlc_address = val;
            }
            4 => {
                // Z8530 manual, WR4: bits 3-2 = 00 select the synchronous
                // modes, and with them bits 5-4 = 10 select SDLC
                let sdlc = val & 0x3C == 0x20;
                if sdlc != self.ch[chi].sdlc {
                    log::info!(
                        "SCC {:?}: SDLC mode {}",
                        ch,
                        if sdlc { "on" } else { "off" }
                    );
                }
                self.ch[chi].sdlc = sdlc;
            }
            9 => {
                self.mic.0 = val;
                // Bits 7-6: 01 resets channel B, 10 channel A, 11 both.
                // Z8530 manual, Table 2-7: channel reset clears WR1 interrupt
                // enables, WR3 rx_enable, WR5 tx_enable, pending interrupts,
                // returns WR4 to async mode, and flushes receive/transmit state.
                for (reset, chi) in [(0x40, 1), (0x80, 0)] {
                    if val & reset != 0 {
                        let ch = &mut self.ch[chi];
                        ch.sdlc = false;
                        ch.rx_enable = false;
                        ch.tx_enable = false;
                        ch.rx_int_mode = 0;
                        ch.first_char = false;
                        ch.tx_ie = false;
                        ch.ext_ie = false;
                        ch.rx_ip = false;
                        ch.tx_ip = false;
                        ch.ext_ip = false;
                        ch.loopback = false;
                        ch.wreq = 0;
                        ch.dtr_req = false;
                        ch.tx_underrun = true;
                        ch.rx_queue.clear();
                        ch.tx_queue.clear();
                        ch.lt_rx_frame = None;
                        ch.lt_rx_offset = 0;
                        ch.lt_end_of_frame = false;
                        ch.lt_rx_chr_avail = false;
                        ch.lt_tx_frame.clear();
                        ch.lt_rx_unread = None;
                        ch.localtalk_poll_needed = false;
                    }
                }
            }
            12 => {
                self.ch[chi].brg_constant.set_lsb(val);
            }
            13 => {
                self.ch[chi].brg_constant.set_msb(val);
            }
            14 => {
                self.ch[chi].loopback = val & (1 << 4) != 0;
                self.ch[chi].dtr_req = val & (1 << 2) != 0;

                let enable = val & (1 << 0) != 0;
                if enable && !self.ch[chi].brg_enable {
                    self.ch[chi].brg_clocks = 0;
                }
                self.ch[chi].brg_enable = enable;
            }
            15 => {
                // WR15 controls external/status interrupt enables
                // Note: Bit 0 is WR7' enable, NOT SDLC mode enable
                // (SDLC mode is selected in WR4)
                let wrval = WrReg15(val);
                self.ch[chi].dcd_ie = wrval.dcd();
                self.ch[chi].zero_count_ie = val & (1 << 1) != 0;
                self.ch[chi].reg15 = val & !0b101;
            }
            _ => {
                warn!("{:?} unimplemented wr reg {} {:02X}", ch, reg, val);
            }
        }
    }

    pub fn get_irq(&mut self) -> bool {
        self.get_irq_pending().is_some()
    }

    /// Check the LocalTalk poll needed flag for a channel, without clearing it
    pub fn localtalk_poll_needed(&self, ch: SccCh) -> bool {
        self.ch[ch.to_usize().unwrap()].localtalk_poll_needed
    }

    /// Check and clear the LocalTalk poll needed flag for a channel.
    /// Returns true if the flag was set (meaning we should poll the bridge immediately).
    pub fn take_localtalk_poll_needed(&mut self, ch: SccCh) -> bool {
        let chi = ch.to_usize().unwrap();
        let needed = self.ch[chi].localtalk_poll_needed;
        self.ch[chi].localtalk_poll_needed = false;
        needed
    }

    /// Whether the LocalTalk bridge can deliver a frame: the receiver is
    /// on, holds no frame and has none queued, the guest is not in the
    /// middle of sending one, and the last frame it received ended an
    /// interdialog gap ago. A real sender gets no CTS from the guest
    /// until then, so the frame waits in the bridge.
    pub fn is_rx_ready_for_data(&self, ch: SccCh) -> bool {
        let chi = ch.to_usize().unwrap();
        // The interdialog gap, at least 400 us on the line (Inside
        // AppleTalk ch1): the bridge's frames otherwise follow each other
        // at once, and the guest's driver empties the FIFO after a frame
        // (an LC III under 7.1 reads it three times in hunt mode), which
        // took the first bytes of the next frame and lost it
        let gap = self.rtxc_frequency * 400 / 1_000_000;
        self.ch[chi].rx_enable
            && !self.ch[chi].lt_rx_chr_avail
            && self.ch[chi].rx_queue.is_empty()
            && self.ch[chi].lt_tx_frame.is_empty()
            && self.ch[chi].lt_rx_quiet >= gap
    }

    /// Whether the guest ended a frame since the last call
    pub fn take_tx_frame_ended(&mut self, ch: SccCh) -> bool {
        std::mem::take(&mut self.ch[ch.to_usize().unwrap()].lt_tx_frame_ended)
    }

    /// The frame the receiver was turned off on before the guest read
    /// any of it, for the bridge to deliver again
    pub fn take_unread_frame(&mut self, ch: SccCh) -> Option<Vec<u8>> {
        self.ch[ch.to_usize().unwrap()].lt_rx_unread.take()
    }

    /// The whole seconds of emulated time the SCC has run for
    pub fn elapsed_seconds(&self) -> Ticks {
        self.rtxc_elapsed
            .checked_div(self.rtxc_frequency)
            .unwrap_or(0)
    }

    /// Advances the SCC by `ticks` of a clock of `frequency`
    pub fn tick(&mut self, ticks: Ticks, frequency: Ticks) {
        self.rtxc_clock += ticks * self.rtxc_frequency;
        let clocks = self.rtxc_clock / frequency;
        self.rtxc_clock -= clocks * frequency;
        self.rtxc_elapsed += clocks;
        if let Some(pod) = &mut self.geoport {
            let held = self.ch[0].rx_queue.len();
            let out = pod.tick(self.rtxc_elapsed, self.rtxc_frequency, held);
            if !out.is_empty() {
                self.push_rx(SccCh::A, &out);
            }
        }
        for ch in &mut self.ch {
            ch.lt_rx_quiet = ch.lt_rx_quiet.saturating_add(clocks);
        }
        self.tick_brg(clocks);
    }

    /// Advances the baud rate generators by the given amount of RTxC clocks
    fn tick_brg(&mut self, clocks: Ticks) {
        for chi in 0..2 {
            if !self.ch[chi].brg_enable {
                continue;
            }

            let period = Ticks::from(self.ch[chi].brg_constant.0) + 2;
            self.ch[chi].brg_clocks += clocks;
            if self.ch[chi].brg_clocks < period {
                continue;
            }
            self.ch[chi].brg_clocks %= period;

            self.ch[chi].zero_count = true;
            if self.mic.mie() && self.ch[chi].zero_count_ie {
                self.ch[chi].ext_ip = true;
            }
        }
    }

    pub fn push_rx(&mut self, ch: SccCh, data: &[u8]) {
        let chi = ch.to_usize().unwrap();
        // For LocalTalk/SDLC mode, push as a complete frame, queued while
        // the receiver is off
        if self.ch[chi].sdlc {
            self.push_rx_frame(ch, data.to_vec());
            return;
        }

        if !self.ch[chi].rx_enable {
            return;
        }

        self.ch[chi].rx_queue.extend(data.iter());
        // Set interrupt if enabled (rx_int_mode 1 or 2)
        if self.mic.mie() && self.ch[chi].rx_int_mode != 0 {
            self.ch[chi].rx_ip = true;
        }
    }

    /// Push a complete LocalTalk/SDLC frame for reception
    pub fn push_rx_frame(&mut self, ch: SccCh, frame: Vec<u8>) {
        let chi = ch.to_usize().unwrap();

        // If the receiver is disabled, queue the frame and deliver it
        // when the receiver is re-enabled
        if !self.ch[chi].rx_enable {
            if Self::lt_trace() {
                log::debug!(
                    "SCC {:?}: frame {:02x?} queued, receiver off",
                    ch,
                    &frame[..frame.len().min(3)]
                );
            }
            self.ch[chi].rx_queue.push_back((frame.len() >> 8) as u8);
            self.ch[chi].rx_queue.push_back(frame.len() as u8);
            self.ch[chi].rx_queue.extend(frame.iter());
            return;
        }

        // If there's already a frame being received (chr_avail set), queue this one
        if self.ch[chi].lt_rx_chr_avail {
            if Self::lt_trace() {
                log::debug!(
                    "SCC {:?}: frame {:02x?} queued, receiver busy",
                    ch,
                    &frame[..frame.len().min(3)]
                );
            }
            // Queue for later - use rx_queue as a frame queue
            // Prefix with length so we can extract it later
            self.ch[chi].rx_queue.push_back((frame.len() >> 8) as u8);
            self.ch[chi].rx_queue.push_back(frame.len() as u8);
            self.ch[chi].rx_queue.extend(frame.iter());
            return;
        }

        // Start receiving this frame
        if Self::lt_trace() {
            log::debug!(
                "SCC {:?}: receiving frame {:02x?}, {} bytes",
                ch,
                &frame[..frame.len().min(3)],
                frame.len()
            );
        }
        self.ch[chi].lt_rx_frame = Some(frame);
        self.ch[chi].lt_rx_offset = 0;
        self.ch[chi].lt_end_of_frame = false;
        // The whole frame is received at once, so the receiver is already
        // back in hunt mode and the line is idle (carrier sense)
        self.ch[chi].hunt = true;

        // Pre-buffer the first byte
        self.lt_rx_buff_advance(chi);

        // Set chr_avail and first_char to signal data is ready and trigger interrupt
        self.ch[chi].lt_rx_chr_avail = true;
        self.ch[chi].first_char = true; // For interrupt mode 1 ("int on first char")
        if self.mic.mie() && self.check_rx_interrupt(chi) {
            self.ch[chi].rx_ip = true;
        }
    }

    /// Check if there's a queued frame and start receiving it
    fn lt_check_queued_frame(&mut self, chi: usize) {
        // Only start a new frame if chr_avail is false (no frame being processed)
        if !self.ch[chi].lt_rx_chr_avail && self.ch[chi].rx_queue.len() >= 2 {
            // Extract queued frame
            let len_hi = self.ch[chi].rx_queue.pop_front().unwrap() as usize;
            let len_lo = self.ch[chi].rx_queue.pop_front().unwrap() as usize;
            let len = (len_hi << 8) | len_lo;

            if self.ch[chi].rx_queue.len() >= len {
                let frame: Vec<u8> = self.ch[chi].rx_queue.drain(..len).collect();
                if Self::lt_trace() {
                    log::debug!(
                        "SCC channel {}: receiving queued frame {:02x?}, {} bytes",
                        chi,
                        &frame[..frame.len().min(3)],
                        frame.len()
                    );
                }
                self.ch[chi].lt_rx_frame = Some(frame);
                self.ch[chi].lt_rx_offset = 0;
                self.ch[chi].lt_end_of_frame = false;
                self.ch[chi].hunt = true;

                // Pre-buffer the first byte
                self.lt_rx_buff_advance(chi);
                self.ch[chi].lt_rx_chr_avail = true;
                self.ch[chi].first_char = true; // For interrupt mode 1
                if self.mic.mie() && self.check_rx_interrupt(chi) {
                    self.ch[chi].rx_ip = true;
                }
            }
        }
    }

    pub fn take_tx(&mut self, ch: SccCh) -> Vec<u8> {
        self.ch[ch.to_usize().unwrap()].tx_queue.drain(..).collect()
    }

    pub fn has_tx_data(&self, ch: SccCh) -> bool {
        !self.ch[ch.to_usize().unwrap()].tx_queue.is_empty()
    }

    /// Connects a GeoPort Telecom Adapter to channel A, or takes it away
    pub fn set_geoport(&mut self, on: bool) {
        if on != self.geoport.is_some() {
            self.geoport = on.then(GeoPortAdapter::default);
        }
    }

    pub fn geoport(&self) -> bool {
        self.geoport.is_some()
    }

    /// A sound frame of the Mac began: the GeoPort adapter runs on the sound clock
    pub fn geoport_frame(&mut self) {
        let now = self.rtxc_elapsed;
        if let Some(pod) = &mut self.geoport {
            pod.frame(now);
        }
    }

    /// Whether the GeoPort adapter streams the phone line
    pub fn geoport_streaming(&self) -> bool {
        self.geoport.as_ref().is_some_and(|pod| pod.streaming())
    }

    /// The PSC's DMA of channel A's GeoPort stream switched blocks, receiving or sending
    pub fn geoport_block_switch(&mut self, tx: bool) {
        if let Some(pod) = &mut self.geoport {
            pod.block_switch(tx);
        }
    }

    /// Whether the GeoPort adapter's clock lets channel A send another byte
    pub fn geoport_take_tx_credit(&mut self) -> bool {
        self.geoport
            .as_mut()
            .is_some_and(|pod| pod.take_tx_credit())
    }

    /// Whether the transmitter takes a byte: it is enabled, and its buffer is always empty
    pub fn tx_ready(&self, ch: SccCh) -> bool {
        self.ch[ch.to_usize().unwrap()].tx_enable
    }

    /// The /W//REQ pin of a channel set up as a DMA request asks for a transfer: on the
    /// receiver, a character is there to take; on the transmitter, the buffer is empty,
    /// which it always is. None if the pin isn't a DMA request.
    pub fn wreq(&self, ch: SccCh) -> Option<DmaRequest> {
        let c = &self.ch[ch.to_usize().unwrap()];
        let r = WrReg1(c.wreq);
        if !r.wreq_enable() || !r.wreq_request() {
            return None;
        }
        Some(if r.wreq_rx() {
            DmaRequest::Rx(!c.sdlc && !c.rx_queue.is_empty())
        } else {
            DmaRequest::Tx(true)
        })
    }

    /// The /DTR//REQ pin of a channel set up as a transmit DMA request asks for a byte: the
    /// transmit buffer is empty, which it always is
    pub fn dtr_req(&self, ch: SccCh) -> bool {
        self.ch[ch.to_usize().unwrap()].dtr_req
    }

    /// A DMA read of the receive buffer
    pub fn dma_read(&mut self, ch: SccCh) -> u8 {
        self.read_data(ch)
    }

    /// A DMA write of the transmit buffer
    pub fn dma_write(&mut self, ch: SccCh, val: u8) {
        self.write_data(ch, val);
    }

    pub fn decode_addr(addr: Address) -> (SccCh, bool) {
        let ch = if addr & (1 << 0) == 0 {
            SccCh::B
        } else {
            SccCh::A
        };
        let ctrl = addr & (1 << 1) == 0;
        (ch, ctrl)
    }

    pub fn set_dcd(&mut self, ch: SccCh, val: bool) {
        let chi = ch.to_usize().unwrap();

        if self.ch[chi].dcd == val {
            // No change in state
            return;
        }

        if self.ch[chi].dcd_ie {
            // Trigger interrupt
            self.ch[chi].ext_ip = true;
        }
        self.ch[chi].dcd = val;
    }

    pub fn get_dcd(&self, ch: SccCh) -> bool {
        let chi = ch.to_usize().unwrap();
        self.ch[chi].dcd
    }

    /// Get the SDLC station address (WR6) for a channel
    pub fn sdlc_address(&self, ch: SccCh) -> u8 {
        self.ch[ch.to_usize().unwrap()].sdlc_address
    }

    /// Get the SDLC address search mode state (WR3 bit 2) for a channel
    pub fn is_address_search_mode(&self, ch: SccCh) -> bool {
        self.ch[ch.to_usize().unwrap()].sdlc_address_search_mode
    }
}

impl BusMember<Address> for Scc {
    fn read(&mut self, addr: Address) -> Option<Byte> {
        let (ch, ctrl) = Self::decode_addr(addr);
        if ctrl {
            Some(self.read_ctrl(ch))
        } else {
            Some(self.read_data(ch))
        }
    }

    fn write(&mut self, addr: Address, val: u8) -> Option<()> {
        let (ch, ctrl) = Self::decode_addr(addr);
        if ctrl {
            Some(self.write_ctrl(ch, val))
        } else {
            Some(self.write_data(ch, val))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An SCC with channel B in SDLC mode (WR4 = $20), as the LocalTalk
    /// drivers set it up
    fn sdlc_scc() -> Scc {
        let mut scc = Scc::new(RTXC_FREQUENCY);
        scc.write(0, 0x04);
        scc.write(0, 0x20);
        scc
    }

    /// Write a register of channel B
    fn wr(scc: &mut Scc, reg: u8, val: u8) {
        scc.write(0, reg);
        scc.write(0, val);
    }

    /// Channel B in asynchronous mode (WR4 = $4C: x16 clock, 2 stop bits),
    /// receiver and transmitter on, interrupts master-enabled
    fn async_scc(wr1: u8) -> Scc {
        let mut scc = Scc::new(RTXC_FREQUENCY);
        wr(&mut scc, 4, 0x4C);
        wr(&mut scc, 3, 0xC1);
        wr(&mut scc, 5, 0x68);
        wr(&mut scc, 1, wr1);
        wr(&mut scc, 9, 0x08);
        scc
    }

    #[test]
    fn test_async_interrupt_driven_transmit() {
        // WR1 bit 1: Tx Int Enable
        let mut scc = async_scc(0x02);
        scc.write(2, b'A');
        // The interrupt says the buffer became empty, and RR0 bit 2 (Tx
        // Buffer Empty) agrees from the first read on
        assert!(scc.get_irq());
        assert_eq!(scc.read(0).unwrap() & 0x04, 0x04);
        // Reset Tx Int Pending (WR0 command 5) clears it
        scc.write(0, 0x28);
        assert!(!scc.get_irq());
        assert_eq!(scc.take_tx(SccCh::B), b"A");
    }

    #[test]
    fn test_async_polled_transmit_and_receive() {
        // No interrupt enabled: the driver polls RR0
        let mut scc = async_scc(0x00);
        scc.write(2, b'B');
        assert!(!scc.get_irq());
        assert_eq!(scc.read(0).unwrap() & 0x04, 0x04);
        assert_eq!(scc.take_tx(SccCh::B), b"B");
        scc.push_rx(SccCh::B, b"xy");
        // Rx Character Available (RR0 bit 0), and no interrupt, even after
        // Enable Int on Next Rx Character (WR0 command 4): with receive
        // interrupts off (WR1 mode 0) the chip does not interrupt
        scc.write(0, 0x20);
        assert_eq!(scc.read(0).unwrap() & 0x01, 0x01);
        assert!(!scc.get_irq());
        assert_eq!(scc.read(2), Some(b'x'));
        assert_eq!(scc.read(2), Some(b'y'));
        assert_eq!(scc.read(0).unwrap() & 0x01, 0);
    }

    #[test]
    fn test_elapsed_seconds_count_emulated_time() {
        let mut scc = Scc::new(RTXC_FREQUENCY);
        // Two and a half seconds of a 15.6672 MHz clock, in uneven steps
        for _ in 0..5 {
            scc.tick(7_833_600, 15_667_200);
        }
        assert_eq!(scc.elapsed_seconds(), 2);
        assert_eq!(Scc::default().elapsed_seconds(), 0);
    }

    #[test]
    fn test_sdlc_mode_follows_wr4_and_resets() {
        let mut scc = sdlc_scc();
        assert!(scc.ch[1].sdlc);
        // Asynchronous, x16 clock, 2 stop bits
        scc.write(0, 0x04);
        scc.write(0, 0x4C);
        assert!(!scc.ch[1].sdlc);
        // Back to SDLC, then a channel reset of B (WR9 = $40)
        scc.write(0, 0x04);
        scc.write(0, 0x20);
        scc.write(0, 0x09);
        scc.write(0, 0x40);
        assert!(!scc.ch[1].sdlc);
        // Address search alone does not select SDLC
        scc.write(0, 0x03);
        scc.write(0, 0x04);
        assert!(!scc.ch[1].sdlc);
    }

    #[test]
    fn test_tx_underrun_latch() {
        let mut scc = sdlc_scc();

        // The datasheet's reset state: RR0 = 01xxx100, so the
        // underrun/EOM latch starts set
        assert_eq!(scc.read(0).unwrap() & 0x40, 0x40);
        // Reset Tx Underrun/EOM with no frame in progress clears it
        scc.write(0, 0xC0);
        assert_eq!(scc.read(0).unwrap() & 0x40, 0);

        // Address search on (WR3)
        scc.write(0, 0x03);
        scc.write(0, 0x04);

        // Frame bytes, then arm the latch and finish the frame
        scc.write(2, 1);
        scc.write(2, 2);
        scc.write(2, 3);
        scc.write(0, 0xC0);
        assert_eq!(scc.read(0).unwrap() & 0x40, 0x40);

        // Re-arming with no frame in progress leaves the latch clear
        scc.write(0, 0xC0);
        assert_eq!(scc.read(0).unwrap() & 0x40, 0);
    }

    #[test]
    fn test_enter_hunt_with_pending_frame() {
        let mut scc = sdlc_scc();

        scc.write(0, 0x03);
        scc.write(0, 0xDD); // WR3: address search, RX enabled, hunt
        scc.push_rx_frame(SccCh::B, vec![10, 20, 30]);
        assert_eq!(scc.read(0).unwrap() & 0x01, 0x01);

        // Enter Hunt again with the frame still buffered: hunt stays
        // set and the buffered data stays readable
        scc.write(0, 0x03);
        scc.write(0, 0xDD);
        assert_eq!(scc.read(0).unwrap() & 0x10, 0x10);
        assert_eq!(scc.read(2).unwrap(), 10);
    }

    #[test]
    fn test_rx_frame_queued_while_disabled() {
        let mut scc = sdlc_scc();

        scc.write(0, 0x03);
        scc.write(0, 0x0C); // WR3: address search, RX disabled
        scc.push_rx_frame(SccCh::B, vec![7, 8, 9]);

        // Not visible while RX is disabled
        assert_eq!(scc.read(0).unwrap() & 0x01, 0);

        // Re-enabling RX surfaces the queued frame
        scc.write(0, 0x03);
        scc.write(0, 0xDD);
        assert_eq!(scc.read(0).unwrap() & 0x01, 0x01);
        assert_eq!(scc.read(2).unwrap(), 7);
    }

    #[test]
    fn test_rx_pushed_while_disabled() {
        let mut scc = sdlc_scc();

        scc.write(0, 0x03);
        scc.write(0, 0x0C); // WR3: address search, RX disabled
        assert!(!scc.is_rx_ready_for_data(SccCh::B));
        // The bridge's frame is queued, not dropped
        scc.push_rx(SccCh::B, &[7, 8, 9]);
        scc.write(0, 0x03);
        scc.write(0, 0xDD);
        assert_eq!(scc.read(2).unwrap(), 7);
    }

    #[test]
    fn test_unread_frame_on_rx_disable() {
        let mut scc = sdlc_scc();

        // The receiver is turned off before the guest reads the frame:
        // it goes back to the bridge
        scc.write(0, 0x03);
        scc.write(0, 0xDD);
        scc.push_rx_frame(SccCh::B, vec![1, 2, 3]);
        scc.write(0, 0x03);
        scc.write(0, 0xCC);
        assert_eq!(scc.take_unread_frame(SccCh::B), Some(vec![1, 2, 3]));
        assert_eq!(scc.take_unread_frame(SccCh::B), None);

        // A frame the guest started reading is lost, as on a real line
        scc.write(0, 0x03);
        scc.write(0, 0xDD);
        scc.push_rx_frame(SccCh::B, vec![4, 5, 6]);
        assert_eq!(scc.read(2).unwrap(), 4);
        scc.write(0, 0x03);
        scc.write(0, 0xCC);
        assert_eq!(scc.take_unread_frame(SccCh::B), None);
    }

    #[test]
    fn test_interdialog_gap() {
        let mut scc = sdlc_scc();

        scc.write(0, 0x03);
        scc.write(0, 0xDD);
        scc.tick(400, 1_000_000);
        assert!(scc.is_rx_ready_for_data(SccCh::B));
        // The guest reads a frame to its CRC
        scc.push_rx_frame(SccCh::B, vec![1, 2, 3]);
        for _ in 0..5 {
            scc.read(2);
        }
        // The next frame waits 400 us after it
        assert!(!scc.is_rx_ready_for_data(SccCh::B));
        scc.tick(300, 1_000_000);
        assert!(!scc.is_rx_ready_for_data(SccCh::B));
        scc.tick(100, 1_000_000);
        assert!(scc.is_rx_ready_for_data(SccCh::B));
    }

    #[test]
    fn test_not_ready_while_transmitting() {
        let mut scc = sdlc_scc();

        scc.write(0, 0x03);
        scc.write(0, 0xDD);
        scc.tick(400, 1_000_000);
        assert!(scc.is_rx_ready_for_data(SccCh::B));
        // In the middle of a frame the guest sends
        scc.write(2, 0x55);
        assert!(!scc.is_rx_ready_for_data(SccCh::B));
        // The frame ends
        scc.write(0, 0xC0);
        assert!(scc.is_rx_ready_for_data(SccCh::B));
    }

    #[test]
    fn dma_request_pins() {
        let mut scc = async_scc(0x00);
        assert_eq!(scc.wreq(SccCh::B), None);
        assert!(!scc.dtr_req(SccCh::B));
        // /W//REQ: enabled, a DMA request, on the receiver
        wr(&mut scc, 1, 0xE0);
        assert_eq!(scc.wreq(SccCh::B), Some(DmaRequest::Rx(false)));
        scc.push_rx(SccCh::B, b"z");
        assert_eq!(scc.wreq(SccCh::B), Some(DmaRequest::Rx(true)));
        assert_eq!(scc.dma_read(SccCh::B), b'z');
        assert_eq!(scc.wreq(SccCh::B), Some(DmaRequest::Rx(false)));
        // On the transmitter, whose buffer is always empty
        wr(&mut scc, 1, 0xC0);
        assert_eq!(scc.wreq(SccCh::B), Some(DmaRequest::Tx(true)));
        scc.dma_write(SccCh::B, b'q');
        assert_eq!(scc.take_tx(SccCh::B), b"q");
        // /DTR//REQ, WR14 bit 2
        wr(&mut scc, 14, 0x04);
        assert!(scc.dtr_req(SccCh::B));
        // A channel reset (WR9 $40 for B) turns both off
        wr(&mut scc, 9, 0x40);
        assert_eq!(scc.wreq(SccCh::B), None);
        assert!(!scc.dtr_req(SccCh::B));
    }
}
