//! Fujitsu MB8795 Ethernet data link controller of the non-Turbo NeXT
//!
//! From docs/NeXT/specs/ethernet.md and specs/cleanroom/ethernet.md. The chip has no packet
//! memory: the NeXT DMA channels move every byte, and the bus does the DMA. This holds its
//! registers, the address filter, the loopback path and the host port.

use std::collections::VecDeque;
#[cfg(feature = "ethernet")]
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

#[cfg(feature = "ethernet")]
use crate::net::{EthAdapterPort, EthRxPush, EthRxQueue, EthRxSink, EthernetPort};
use crate::tickable::Ticks;

pub const TXSTAT: usize = 0;
pub const TXMASK: usize = 1;
pub const RXSTAT: usize = 2;
pub const RXMASK: usize = 3;
pub const TXMODE: usize = 4;
pub const RXMODE: usize = 5;
pub const RESET: usize = 6;

const TXSTAT_READY: u8 = 0x80;
pub const RXSTAT_OK: u8 = 0x80;
pub const RXSTAT_OVERFLOW: u8 = 0x01;
/// TXMODE bit 1, "loopback disabled": 0 puts the MB502A encoder/decoder in loopback
const TXMODE_LB_DISABLE: u8 = 0x02;
const RXMODE_ADDR_SIZE: u8 = 0x10;
const RESET_HOLD: u8 = 0x80;

/// Bus ticks per byte on the wire: 0.8 us at 10 Mbit/s, at 25 MHz
pub const TICKS_PER_BYTE: Ticks = 20;
/// Smallest frame without its FCS
const MIN_FRAME: usize = 60;
/// Frames kept for the receiver while its DMA isn't ready
const LOOPBACK_QUEUE: usize = 64;

/// The Ethernet CRC-32 (IEEE 802.3), as zlib computes it
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A frame in a log line: addresses, EtherType, and UDP ports for IPv4
fn describe(f: &[u8]) -> String {
    if f.len() < 14 {
        return "(runt)".into();
    }
    let hex = |b: &[u8]| {
        b.iter()
            .map(|x| format!("{x:02x}"))
            .collect::<Vec<_>>()
            .join(":")
    };
    let ty = u16::from_be_bytes([f[12], f[13]]);
    let mut s = format!("{} -> {} type {:04x}", hex(&f[6..12]), hex(&f[0..6]), ty);
    if ty == 0x0800 && f.len() >= 38 && f[23] == 17 {
        let sp = u16::from_be_bytes([f[34], f[35]]);
        let dp = u16::from_be_bytes([f[36], f[37]]);
        s += &format!(" UDP {sp} -> {dp}");
        if dp == 111 && f.len() >= 66 {
            // Sun RPC: the program, and for a portmapper CALLIT the program it carries
            let w = |o: usize| {
                f.get(o..o + 4)
                    .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
            };
            let (prog, proc_) = (w(54).unwrap_or(0), w(62).unwrap_or(0));
            s += &format!(" RPC prog {prog} proc {proc_}");
            if prog == 100000 && proc_ == 5 {
                // Skip the credentials and the verifier
                let mut o = 66;
                for _ in 0..2 {
                    let len = w(o + 4).unwrap_or(0) as usize;
                    o += 8 + len.next_multiple_of(4);
                }
                if let (Some(p), Some(v), Some(pr)) = (w(o), w(o + 4), w(o + 8)) {
                    s += &format!(" CALLIT prog {p} vers {v} proc {pr}");
                }
            }
        }
        if (dp == 67 || dp == 68) && f.len() >= 342 {
            // BOOTP: the vendor area
            s += &format!(" vend {}", hex(&f[278..342]));
        }
    }
    s
}

/// The receiver's address filter: the receiver on, RXMODE and the node ID
#[derive(Default, Clone, Copy, Serialize, Deserialize)]
struct AddressFilter {
    on: bool,
    rxmode: u8,
    node: [u8; 6],
}

impl AddressFilter {
    /// RXMODE bits 1-0 and 4: the address match (MB8795B data sheet, receive mode register)
    fn accept(&self, frame: &[u8]) -> bool {
        if !self.on || frame.len() < 6 {
            return false;
        }
        let node = self.node;
        let n = if self.rxmode & RXMODE_ADDR_SIZE != 0 {
            5
        } else {
            6
        };
        let dest = &frame[..6];
        let own = dest[..n] == node[..n];
        let broadcast = dest == [0xFF; 6];
        let multicast = dest[0] & 1 != 0 && !broadcast;
        match self.rxmode & 3 {
            0 => false,
            1 => own || broadcast || (multicast && dest[..3] == node[..3]),
            2 => own || broadcast || multicast,
            _ => true,
        }
    }
}

/// The receive side of the chip: a copy of its address filter, which the chip updates, and the
/// queue of the frames it takes. A save state has the filter; the queue of a restored chip is
/// empty.
#[cfg(feature = "ethernet")]
#[derive(Default, Serialize, Deserialize)]
struct Mb8795Sink {
    filter: RwLock<AddressFilter>,
    #[serde(skip)]
    queue: EthRxQueue<()>,
}

#[cfg(feature = "ethernet")]
impl EthRxSink for Mb8795Sink {
    fn push_packet(&self, frame: Vec<u8>) -> EthRxPush {
        if self.filter.read().unwrap().accept(&frame) {
            self.queue.push(frame, ())
        } else {
            self.queue.filtered()
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Mb8795 {
    pub regs: [u8; 16],
    /// Frames that come back to our own receiver: loopback, and our own broadcasts on thin wire
    loopback: VecDeque<Vec<u8>>,
    /// Ticks before the receiver takes the next frame (wire time of the last one)
    pub rx_busy: Ticks,
    /// Host network connection, and the receive side, which its links push into
    #[cfg(feature = "ethernet")]
    net: EthAdapterPort<Mb8795Sink>,
}

impl Mb8795 {
    #[cfg(feature = "ethernet")]
    pub fn new(port: EthernetPort) -> Self {
        Self {
            regs: Self::reset_regs(),
            loopback: VecDeque::new(),
            rx_busy: 0,
            net: EthAdapterPort::new(port, Mb8795Sink::default()),
        }
    }

    #[cfg(not(feature = "ethernet"))]
    pub fn new() -> Self {
        Self {
            regs: Self::reset_regs(),
            loopback: VecDeque::new(),
            rx_busy: 0,
        }
    }

    fn reset_regs() -> [u8; 16] {
        let mut regs = [0; 16];
        regs[RESET] = RESET_HOLD;
        regs
    }

    pub fn reset(&mut self) {
        self.regs = Self::reset_regs();
        self.loopback.clear();
        self.rx_busy = 0;
        #[cfg(feature = "ethernet")]
        self.update_filter();
    }

    pub fn read(&self, reg: usize) -> u8 {
        match reg {
            // READY: the transmitter is idle once a frame is out, which is at once here
            TXSTAT => self.regs[TXSTAT] | TXSTAT_READY,
            // TDR counter and reserved
            7 | 0xE | 0xF => 0,
            r => self.regs[r],
        }
    }

    pub fn write(&mut self, reg: usize, val: u8) {
        match reg {
            TXSTAT => self.regs[TXSTAT] &= !(val & 0x0F),
            TXMASK => self.regs[TXMASK] = val & 0xAF,
            RXSTAT => self.regs[RXSTAT] &= !(val & 0x8F),
            RXMASK => self.regs[RXMASK] = val & 0x9F,
            // The collision count in bits 7-4 is read only
            TXMODE => self.regs[TXMODE] = val & 0x0F,
            7 | 0xE | 0xF => (),
            r => self.regs[r] = val,
        }
        #[cfg(feature = "ethernet")]
        if reg == RXMODE || reg == RESET || (8..14).contains(&reg) {
            self.update_filter();
        }
    }

    fn address_filter(&self) -> AddressFilter {
        AddressFilter {
            on: !self.in_reset() && self.regs[RXMODE] & 3 != 0,
            rxmode: self.regs[RXMODE],
            node: self.regs[8..14].try_into().unwrap(),
        }
    }

    /// Gives the sink the filter of the registers. Frames waiting when the receiver goes off are
    /// dropped.
    #[cfg(feature = "ethernet")]
    fn update_filter(&self) {
        let filter = self.address_filter();
        *self.net.sink().filter.write().unwrap() = filter;
        if !filter.on {
            self.net.sink().queue.flush();
        }
    }

    /// TINT, system interrupt bit 10
    pub fn tint(&self) -> bool {
        self.read(TXSTAT) & self.regs[TXMASK] != 0
    }

    /// RINT, system interrupt bit 9
    pub fn rint(&self) -> bool {
        self.regs[RXSTAT] & self.regs[RXMASK] != 0
    }

    pub fn in_reset(&self) -> bool {
        self.regs[RESET] & RESET_HOLD != 0
    }

    /// A frame the transmit DMA finished, without its FCS. `thin`: the BMAP selects thin wire.
    pub fn transmit(&mut self, frame: Vec<u8>, thin: bool) {
        if self.in_reset() {
            return;
        }
        log::debug!(target: "nextenet", "TX {} bytes {}", frame.len(), describe(&frame));
        let loopback = thin && self.regs[TXMODE] & TXMODE_LB_DISABLE == 0;
        if loopback {
            // The MB502A sends the frame back to our receiver, and nothing to the wire
            if self.loopback.len() < LOOPBACK_QUEUE {
                self.loopback.push_back(frame);
            }
            return;
        }
        // On coax our receiver sees our own frame; that only matters for broadcasts and
        // multicasts, which software expects to see (cleanroom notes 6, "own-frame reception")
        if thin && frame.first().is_some_and(|b| b & 1 != 0) && self.loopback.len() < LOOPBACK_QUEUE
        {
            self.loopback.push_back(frame.clone());
        }
        #[cfg(feature = "ethernet")]
        self.net.port_mut().send(&frame);
    }

    /// The next frame for the receiver, as the DMA stores it: padded to 60 bytes, with its 4 FCS
    /// bytes (specs/ethernet.md 6.4). Frames the address filter rejects are dropped; the sink
    /// filtered those from the network already.
    pub fn next_frame(&mut self, thin: bool) -> Option<Vec<u8>> {
        let filter = self.address_filter();
        if !filter.on {
            return None;
        }
        loop {
            let loopback = thin && self.regs[TXMODE] & TXMODE_LB_DISABLE == 0;
            let mut frame = match self.loopback.pop_front() {
                Some(f) => {
                    if !filter.accept(&f) {
                        continue;
                    }
                    f
                }
                // In loopback nothing comes from the wire
                None if loopback => return None,
                #[cfg(feature = "ethernet")]
                None => {
                    let (frame, ()) = self.net.sink().queue.pop()?;
                    self.net.port_mut().received(&frame);
                    frame
                }
                #[cfg(not(feature = "ethernet"))]
                None => return None,
            };
            // Host frames can come without padding: pad them as a real sender would
            if frame.len() < MIN_FRAME {
                frame.resize(MIN_FRAME, 0);
            }
            log::debug!(target: "nextenet", "RX {} bytes {}", frame.len(), describe(&frame));
            let fcs = crc32(&frame);
            frame.extend_from_slice(&fcs.to_le_bytes());
            return Some(frame);
        }
    }
}

#[cfg(feature = "ethernet")]
mod device {
    use super::Mb8795;
    use crate::debuggable::DebuggableProperties;
    use crate::devices::{
        BusKind, DeviceModel, DeviceOps, EthernetInfo, FunctionConfig, FunctionInfo, FunctionMut,
        ModelInfo,
    };
    use crate::mac::MacModel;

    /// NeXT's Ethernet address prefix
    const NEXT: EthernetInfo = EthernetInfo {
        oui: [0x00, 0x00, 0x0F],
    };

    fn fits(mac: MacModel) -> bool {
        mac.has_built_in(DeviceModel::NextEthernet)
    }

    pub const INFO: ModelInfo = ModelInfo {
        fits,
        fixed: true,
        ..ModelInfo::base(
            DeviceModel::NextEthernet,
            "Built-in Ethernet",
            BusKind::BuiltIn,
            FunctionInfo::Ethernet(NEXT),
        )
    };

    impl DeviceOps for Mb8795 {
        fn info(&self) -> &'static ModelInfo {
            &INFO
        }

        fn config(&self) -> FunctionConfig {
            FunctionConfig::Ethernet(self.net.port().config())
        }

        fn name(&self) -> Option<String> {
            Some(INFO.name.to_string())
        }

        fn function(&mut self) -> FunctionMut<'_> {
            FunctionMut::Ethernet(self.net.port_mut())
        }

        fn debug_properties(&self) -> DebuggableProperties {
            vec![]
        }
    }
}

#[cfg(feature = "ethernet")]
pub use device::INFO;
