//! The Ethernet controller on the logic board of the Quadra 840AV: an AMD Am79C940 MACE
//!
//! The MACE has 32 byte registers, one every 16 bytes. Its FIFOs are emptied and filled by the
//! PSC's DMA, which moves whole frames: the frames go between the PSC and the network here, and
//! the registers give the setup, the addresses and the interrupt status. The address PROM is a
//! separate chip, read one byte every 16 bytes.

use std::collections::VecDeque;
use std::sync::RwLock;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::{APPLE, mac_prom_byte};
use crate::bus::Address;
use crate::debuggable::{Debuggable, DebuggableProperties};
use crate::devices::{
    BusKind, DeviceConfig, DeviceModel, DeviceOps, FunctionConfig, FunctionInfo, FunctionMut,
    ModelInfo, built_in, built_in_config,
};
use crate::mac::MacModel;
use crate::net::{EthAdapterPort, EthRxPush, EthRxQueue, EthRxSink, EthernetPort};

/// Registers
const RCVFIFO: usize = 0;
const XMTFIFO: usize = 1;
const XMTFC: usize = 2;
const XMTFS: usize = 3;
const XMTRC: usize = 4;
const RCVFC: usize = 5;
const RCVFS: usize = 6;
const FIFOCC: usize = 12;
const IR: usize = 8;
const IMR: usize = 9;
const PR: usize = 10;
const BIUCC: usize = 11;
const MACCC: usize = 13;
const CHIPID0: usize = 16;
const CHIPID1: usize = 17;
const IAC: usize = 18;
const LADRF: usize = 20;
const PADR: usize = 21;
const MPC: usize = 24;
const RNTPC: usize = 26;
const RCVCC: usize = 27;
const UTR: usize = 29;

/// IR: a frame was received, or sent
const IR_RCVINT: u8 = 0x02;
const IR_XMTINT: u8 = 0x01;
/// MACCC: the receiver and the transmitter are on, and every frame is taken
const MACCC_ENRCV: u8 = 0x01;
const MACCC_ENXMT: u8 = 0x02;
const MACCC_PROM: u8 = 0x80;
/// BIUCC: software reset
const BIUCC_SWRST: u8 = 0x01;
/// IAC: an address is being changed, and which one is written through PADR or LADRF
const IAC_ADDRCHG: u8 = 0x80;
const IAC_PHYADDR: u8 = 0x04;
const IAC_LOGADDR: u8 = 0x02;
/// XMTFC: short frames are padded
const XMTFC_APAD: u8 = 0x01;
/// XMTFS and PR: the transmit status is valid
const XMTFS_XMTSV: u8 = 0x80;
const PR_XMTSV: u8 = 0x80;
/// RCVFC: the FCS of a received frame is stripped
const RCVFC_ASTRP: u8 = 0x01;
/// UTR: one of the loopback modes
const UTR_LOOP: u8 = 0x06;

/// CHIPID of the Am79C940
const CHIP_ID: u16 = 0x0940;

/// Shortest frame on the wire, without its FCS, and the longest the PSC takes
const MIN_FRAME: usize = 60;
const MAX_FRAME: usize = 2044;

fn fits(mac: MacModel) -> bool {
    mac.has_built_in(DeviceModel::BuiltInMace)
}

/// The MACE on the logic board of a Quadra 840AV
pub const INFO: ModelInfo = ModelInfo {
    fits,
    fixed: true,
    ..ModelInfo::base(
        DeviceModel::BuiltInMace,
        "Built-in Ethernet",
        BusKind::BuiltIn,
        FunctionInfo::Ethernet(APPLE),
    )
};

/// What the address filter looks at
#[derive(Default, Clone, Copy, Serialize, Deserialize)]
struct AddressFilter {
    maccc: u8,
    utr: u8,
    padr: [u8; 6],
    ladrf: [u8; 8],
}

impl AddressFilter {
    /// Whether the receiver takes a frame from the wire
    fn accept(&self, frame: &[u8]) -> bool {
        if self.maccc & MACCC_ENRCV == 0 || self.utr & UTR_LOOP != 0 || frame.len() < 14 {
            return false;
        }
        self.wanted(frame)
    }

    /// Whether a frame is for this station: its own address, a broadcast, a multicast its
    /// logical address filter has the bit of, or any frame when it is promiscuous
    fn wanted(&self, frame: &[u8]) -> bool {
        let dest = &frame[..6];
        if self.maccc & MACCC_PROM != 0 || dest == self.padr || dest == [0xFF; 6] {
            return true;
        }
        if dest[0] & 1 == 0 {
            return false;
        }
        // The top 6 bits of the CRC of the address, without its final inversion
        let crc = !crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(dest);
        let bit = (crc >> 26) as usize;
        self.ladrf[bit >> 3] & (1 << (bit & 7)) != 0
    }
}

/// The receive side: a copy of the address filter, which the chip updates, and the queue of the
/// frames it takes. A save state has the filter; the queue of a restored chip is empty.
#[derive(Default, Serialize, Deserialize)]
struct MaceSink {
    filter: RwLock<AddressFilter>,
    #[serde(skip)]
    queue: EthRxQueue<()>,
}

impl EthRxSink for MaceSink {
    fn push_packet(&self, frame: Vec<u8>) -> EthRxPush {
        if self.filter.read().unwrap().accept(&frame) {
            self.queue.push(frame, ())
        } else {
            self.queue.filtered()
        }
    }
}

/// Where the frames go to and come from: the PSC's Ethernet DMA channels
pub trait MaceDma {
    /// Puts a received frame, with its four status bytes, in the receive channel. False if the
    /// channel has no buffer for it.
    fn receive(&mut self, frame: &[u8], status: [u8; 4]) -> bool;
    /// The next frame of the transmit channel, if it has one
    fn transmit(&mut self) -> Option<Vec<u8>>;
}

/// The Ethernet controller of a logic board. Its machine decodes the addresses of the PROM and
/// of the registers, and wires the chip's interrupt and the DMA.
#[derive(Serialize, Deserialize)]
pub struct BuiltInMace {
    regs: [u8; 32],
    padr: [u8; 6],
    ladrf: [u8; 8],
    /// The byte of PADR or LADRF the next access is to
    addr_index: usize,
    /// A frame for the receiver that waits for a buffer
    pending: Option<Vec<u8>>,
    /// Frames looped back to the receiver
    loopback: VecDeque<Vec<u8>>,
    /// The connection to the host's network, and the receive side, which its links push into
    net: EthAdapterPort<MaceSink>,
}

impl BuiltInMace {
    /// The controller of a machine, with the Ethernet address that the list of device configs
    /// of the machine has for it, and its link down
    pub(crate) fn new(devices: &[DeviceConfig]) -> Result<Self> {
        let Some(DeviceConfig {
            function: FunctionConfig::Ethernet(ethernet),
            ..
        }) = built_in_config(devices, built_in::ETHERNET)
        else {
            bail!("The built-in Ethernet needs an Ethernet adapter's config");
        };
        let mac = ethernet
            .mac
            .context("An Ethernet adapter needs an Ethernet address")?;
        Ok(Self::with_port(EthernetPort::new(mac)))
    }

    fn with_port(port: EthernetPort) -> Self {
        let mut mace = Self {
            regs: [0; 32],
            padr: [0; 6],
            ladrf: [0; 8],
            addr_index: 0,
            pending: None,
            loopback: VecDeque::new(),
            net: EthAdapterPort::new(port, MaceSink::default()),
        };
        mace.reset();
        mace
    }

    /// A hardware reset: the station address is that of the PROM until the driver sets one
    pub fn reset(&mut self) {
        self.soft_reset();
        self.padr = self.net.port().mac();
        self.ladrf = [0; 8];
        self.update_filter();
    }

    fn soft_reset(&mut self) {
        self.regs = [0; 32];
        self.regs[XMTFC] = XMTFC_APAD;
        self.regs[RCVFC] = RCVFC_ASTRP;
        self.regs[FIFOCC] = 0x0F;
        self.addr_index = 0;
        self.pending = None;
        self.loopback.clear();
        self.net.sink().queue.flush();
        self.update_filter();
    }

    fn update_filter(&self) {
        *self.net.sink().filter.write().unwrap() = AddressFilter {
            maccc: self.regs[MACCC],
            utr: self.regs[UTR],
            padr: self.padr,
            ladrf: self.ladrf,
        };
    }

    /// The interrupt, to the PSC
    pub fn irq(&self) -> bool {
        self.regs[IR] & !self.regs[IMR] != 0
    }

    /// A byte of the address PROM, at an offset in its space: one every 16 bytes, in the odd
    /// byte lane
    pub(crate) fn prom_byte(&self, offset: Address) -> u8 {
        if offset & 0xF != 1 {
            return 0;
        }
        mac_prom_byte(self.net.port().mac(), ((offset >> 4) & 7) as usize)
    }

    /// A register, at an offset in the chip's space
    pub fn read(&mut self, offset: Address) -> u8 {
        let reg = ((offset >> 4) & 31) as usize;
        match reg {
            // The DMA empties the FIFO
            RCVFIFO | RCVFS => 0,
            IR | MPC | RNTPC | RCVCC => std::mem::take(&mut self.regs[reg]),
            XMTFS => {
                self.regs[PR] &= !PR_XMTSV;
                std::mem::take(&mut self.regs[XMTFS])
            }
            CHIPID0 => CHIP_ID as u8,
            CHIPID1 => (CHIP_ID >> 8) as u8,
            LADRF => {
                let val = self.ladrf[self.addr_index & 7];
                self.addr_index += 1;
                val
            }
            PADR => {
                let val = self.padr[self.addr_index % 6];
                self.addr_index += 1;
                val
            }
            _ => self.regs[reg],
        }
    }

    pub fn write(&mut self, offset: Address, val: u8) {
        let reg = ((offset >> 4) & 31) as usize;
        log::trace!("MACE: register {} written: {:02X}", reg, val);
        match reg {
            BIUCC if val & BIUCC_SWRST != 0 => self.soft_reset(),
            // The address change takes at once: ADDRCHG reads back clear
            IAC => {
                self.regs[IAC] = val & !IAC_ADDRCHG;
                if val & (IAC_PHYADDR | IAC_LOGADDR) != 0 {
                    self.addr_index = 0;
                }
            }
            LADRF => {
                self.ladrf[self.addr_index & 7] = val;
                self.addr_index += 1;
                self.update_filter();
            }
            PADR => {
                self.padr[self.addr_index % 6] = val;
                self.addr_index += 1;
                self.update_filter();
            }
            XMTFIFO | IR | CHIPID0 | CHIPID1 => (),
            _ => {
                self.regs[reg] = val;
                if matches!(reg, MACCC | UTR) {
                    self.update_filter();
                }
            }
        }
    }

    /// Sends the frames the PSC has for the wire, and gives it the frames received
    pub fn tick(&mut self, dma: &mut dyn MaceDma) {
        while self.regs[MACCC] & MACCC_ENXMT != 0
            && let Some(frame) = dma.transmit()
        {
            self.transmit(frame);
        }

        if self.regs[MACCC] & MACCC_ENRCV == 0 {
            return;
        }
        loop {
            let frame = match self.pending.take() {
                Some(frame) => frame,
                None => match self.loopback.pop_front() {
                    Some(frame) => frame,
                    None => match self.net.sink().queue.pop() {
                        Some((frame, ())) => {
                            self.net.port_mut().received(&frame);
                            frame
                        }
                        None => return,
                    },
                },
            };
            if !self.deliver(frame, dma) {
                return;
            }
        }
    }

    fn transmit(&mut self, mut frame: Vec<u8>) {
        frame.truncate(MAX_FRAME);
        if frame.len() < MIN_FRAME {
            frame.resize(MIN_FRAME, 0);
        }
        if self.regs[UTR] & UTR_LOOP != 0 {
            // The driver's self test: straight back to the receiver
            self.loopback.push_back(frame);
        } else {
            self.net.port_mut().send(&frame);
        }
        self.regs[XMTFS] = XMTFS_XMTSV;
        self.regs[XMTRC] = 0;
        self.regs[PR] |= PR_XMTSV;
        self.regs[IR] |= IR_XMTINT;
    }

    /// Gives the PSC a frame for the receiver. False if it has no buffer for it: the frame
    /// waits.
    fn deliver(&mut self, mut frame: Vec<u8>, dma: &mut dyn MaceDma) -> bool {
        let filter = *self.net.sink().filter.read().unwrap();
        if frame.len() < 14 || !filter.wanted(&frame) {
            return true;
        }
        frame.truncate(MAX_FRAME);
        if frame.len() < MIN_FRAME {
            frame.resize(MIN_FRAME, 0);
        }
        // Without ASTRP, the chip passes the FCS on
        if self.regs[RCVFC] & RCVFC_ASTRP == 0 {
            let fcs = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(&frame);
            frame.extend_from_slice(&fcs.to_le_bytes());
        }
        let len = frame.len();
        let status = [
            len as u8,
            ((len >> 8) & 0x0F) as u8,
            self.regs[RNTPC],
            self.regs[RCVCC],
        ];
        if !dma.receive(&frame, status) {
            self.pending = Some(frame);
            return false;
        }
        self.regs[IR] |= IR_RCVINT;
        true
    }
}

/// The device config of the built-in Ethernet, for the tests of the machine
#[cfg(test)]
pub(crate) fn test_config() -> DeviceConfig {
    use crate::devices::{EthernetConfig, EthernetLinkType, bus_id};

    DeviceConfig {
        bus: bus_id::BUILT_IN.into(),
        slot: built_in::ETHERNET.into(),
        model: Some(DeviceModel::BuiltInMace),
        rom: None,
        function: FunctionConfig::Ethernet(EthernetConfig {
            mac: Some([0x08, 0x00, 0x07, 0x12, 0x34, 0x56]),
            link: EthernetLinkType::Down,
        }),
    }
}

impl Debuggable for BuiltInMace {
    fn get_debug_properties(&self) -> DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_bool, dbgprop_byte, dbgprop_group};

        let mut props = vec![
            dbgprop_byte!("IR", self.regs[IR]),
            dbgprop_byte!("IMR", self.regs[IMR]),
            dbgprop_byte!("MACCC", self.regs[MACCC]),
            dbgprop_byte!("UTR", self.regs[UTR]),
            dbgprop_bool!("Interrupt", self.irq()),
            dbgprop_bool!("Frame waiting for a buffer", self.pending.is_some()),
        ];
        props.extend(self.net.sink().queue.debug_properties());
        props.push(dbgprop_group!("Port", self.net.port().debug_properties()));
        props
    }
}

impl DeviceOps for BuiltInMace {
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
        // The Ethernet function of an adapter is that of its port
        FunctionMut::Ethernet(self.net.port_mut())
    }

    fn debug_properties(&self) -> DebuggableProperties {
        self.get_debug_properties()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x08, 0x00, 0x07, 0x12, 0x34, 0x56];

    /// The PSC's channels: frames to send, and the frames received with their status
    #[derive(Default)]
    struct Psc {
        tx: VecDeque<Vec<u8>>,
        rx: Vec<(Vec<u8>, [u8; 4])>,
        rx_room: usize,
    }

    impl MaceDma for Psc {
        fn receive(&mut self, frame: &[u8], status: [u8; 4]) -> bool {
            if self.rx_room == 0 {
                return false;
            }
            self.rx_room -= 1;
            self.rx.push((frame.to_vec(), status));
            true
        }

        fn transmit(&mut self) -> Option<Vec<u8>> {
            self.tx.pop_front()
        }
    }

    fn reg(r: usize) -> Address {
        (r as Address) << 4
    }

    fn mace() -> BuiltInMace {
        BuiltInMace::with_port(EthernetPort::new(MAC))
    }

    #[test]
    fn chip_id_and_prom() {
        let mut m = mace();
        assert_eq!(m.read(reg(CHIPID0)), 0x40);
        assert_eq!(m.read(reg(CHIPID1)), 0x09);
        let prom: Vec<u8> = (0..8).map(|i| m.prom_byte(i * 16 + 1)).collect();
        assert_eq!(prom[..3], [0x10, 0x00, 0xE0]);
        assert_eq!(prom.iter().fold(0, |x, b| x ^ b), 0xFF);
        assert_eq!(m.prom_byte(0), 0);
    }

    #[test]
    fn physical_address_is_written_through_padr() {
        let mut m = mace();
        m.write(reg(IAC), IAC_ADDRCHG | IAC_PHYADDR);
        assert_eq!(m.read(reg(IAC)), IAC_PHYADDR);
        for b in [1, 2, 3, 4, 5, 6] {
            m.write(reg(PADR), b);
        }
        assert_eq!(m.padr, [1, 2, 3, 4, 5, 6]);
        let filter = *m.net.sink().filter.read().unwrap();
        assert_eq!(filter.padr, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn loopback_frame_comes_back_with_its_status() {
        let mut m = mace();
        m.write(reg(UTR), 0x02);
        m.write(reg(MACCC), MACCC_ENRCV | MACCC_ENXMT);
        let mut frame = MAC.to_vec();
        frame.extend_from_slice(&[0xAA; 20]);
        let mut psc = Psc {
            tx: VecDeque::from([frame.clone()]),
            rx_room: 1,
            ..Default::default()
        };
        m.tick(&mut psc);
        assert!(m.irq());
        assert_eq!(m.read(reg(IR)), IR_XMTINT | IR_RCVINT);
        assert!(!m.irq());
        assert_eq!(m.read(reg(XMTFS)), XMTFS_XMTSV);
        let (received, status) = &psc.rx[0];
        // Padded to 60 bytes, FCS stripped
        assert_eq!(received.len(), 60);
        assert_eq!(received[..frame.len()], frame[..]);
        assert_eq!(status[..2], [60, 0]);
    }

    #[test]
    fn frame_waits_for_a_buffer() {
        let mut m = mace();
        m.write(reg(UTR), 0x02);
        m.write(reg(MACCC), MACCC_ENRCV | MACCC_ENXMT);
        let mut psc = Psc {
            tx: VecDeque::from([[0xFF; 64].to_vec()]),
            ..Default::default()
        };
        m.tick(&mut psc);
        assert!(psc.rx.is_empty());
        assert_eq!(m.read(reg(IR)), IR_XMTINT);
        psc.rx_room = 1;
        m.tick(&mut psc);
        assert_eq!(psc.rx.len(), 1);
        assert_eq!(m.read(reg(IR)), IR_RCVINT);
    }

    #[test]
    fn address_filter() {
        let mut filter = AddressFilter {
            maccc: MACCC_ENRCV,
            padr: MAC,
            ..Default::default()
        };
        let frame = |dest: [u8; 6]| [dest.as_slice(), &[0; 54]].concat();
        assert!(filter.accept(&frame(MAC)));
        assert!(filter.accept(&frame([0xFF; 6])));
        assert!(!filter.accept(&frame([0x08, 0, 7, 0, 0, 1])));
        // A multicast address needs its bit in the logical address filter
        let multicast = [0x09, 0x00, 0x07, 0xFF, 0xFF, 0xFF];
        assert!(!filter.accept(&frame(multicast)));
        filter.ladrf = [0xFF; 8];
        assert!(filter.accept(&frame(multicast)));
        filter.maccc |= MACCC_PROM;
        assert!(filter.accept(&frame([0x08, 0, 7, 0, 0, 1])));
        // Nothing from the wire in loopback
        filter.utr = 0x02;
        assert!(!filter.accept(&frame(MAC)));
    }
}
