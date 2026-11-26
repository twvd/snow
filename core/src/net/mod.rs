//! Host side of the emulated Ethernet adapters
//!
//! An [`EthernetPort`] connects an adapter model to the host network
//! (NAT, TAP, raw bridge) and carries the packet capture. The frames from the network go to
//! the adapter's sink (see [`rx`]).

mod pcap;
#[cfg(feature = "ethernet_raw")]
mod raw;
mod rx;
#[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
mod tap;

use crate::debuggable::DebuggableProperties;
use crate::devices::{EthernetConfig, EthernetFunction, EthernetLinkType, EthernetStatus};

use anyhow::Result;
use serde::{Deserialize, Serialize};
#[cfg(feature = "ethernet_nat")]
use snow_nat::NatEngineStats;

use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(any(
    feature = "ethernet_raw",
    all(feature = "ethernet_tap", target_os = "linux")
))]
use std::sync::atomic::AtomicBool;
#[cfg(any(
    feature = "ethernet_nat",
    all(feature = "ethernet_tap", target_os = "linux")
))]
use std::sync::atomic::Ordering;

use pcap::PcapCaptureState;
#[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
use tap::BridgeStats;

pub use rx::{EthAdapterPort, EthRxPush, EthRxQueue, EthRxSink};

type BasicPacket = Vec<u8>;

/// Maximum amount of packets to buffer in the RX/TX queues
const PACKET_QUEUE_SIZE: usize = 512;

/// Locally administered MAC address of the NAT gateway visible from the emulated Mac.
#[cfg(feature = "ethernet_nat")]
const NAT_MAC_ADDRESS: [u8; 6] = [0xAA, 0x55, 0xAA, 0x55, 0xAA, 0x55];

/// Connection of an emulated Ethernet adapter to the host network
#[derive(Serialize, Deserialize)]
pub struct EthernetPort {
    /// MAC address
    mac: [u8; 6],

    /// Transmit queue (Mac -> network)
    #[serde(skip)]
    tx: Option<crossbeam_channel::Sender<BasicPacket>>,

    /// The adapter's sink, where the links push the frames from the network. The adapter's
    /// [`EthAdapterPort`] gives it, again after a restore.
    #[serde(skip)]
    sink: Option<Arc<dyn EthRxSink>>,

    /// Link type
    #[serde(skip)]
    link: EthernetLinkType,

    /// The port's place on the network of its NAT gateway
    #[cfg(feature = "ethernet_nat")]
    #[serde(skip)]
    nat_attachment: Option<snow_nat::NatAttachment>,

    /// The NAT gateway that a NAT link attaches to
    #[serde(skip)]
    nat: SharedNat,

    /// NAT engine statistics
    #[cfg(feature = "ethernet_nat")]
    #[serde(skip)]
    nat_stats: Option<Arc<NatEngineStats>>,

    /// Tap bridge statistics
    #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
    #[serde(skip)]
    tap_stats: Option<Arc<BridgeStats>>,

    /// Raw bridge stop signal
    #[cfg(feature = "ethernet_raw")]
    #[serde(skip)]
    raw_stop: Arc<AtomicBool>,

    /// TAP stop signal
    #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
    #[serde(skip)]
    tap_stop: Arc<AtomicBool>,

    /// The receive and transmit threads of the TAP bridge. They keep the TAP device open until
    /// they exit.
    #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
    #[serde(skip)]
    tap_threads: Vec<std::thread::JoinHandle<()>>,

    /// Pcap capture state
    #[serde(skip)]
    pcap_capture: Option<PcapCaptureState>,

    /// Pcap packet sender channel
    #[serde(skip)]
    pcap_tx: Option<crossbeam_channel::Sender<(std::time::SystemTime, Vec<u8>)>>,
}

/// The NAT gateway of a machine
///
/// Its Ethernet adapters on a NAT link all attach to it, so they are on one network; it starts
/// with the first of them. A port has one of its own until the machine gives it the machine's
/// (`EthernetFunction::set_shared_nat()`).
#[derive(Clone, Default)]
pub struct SharedNat {
    #[cfg(feature = "ethernet_nat")]
    network: Arc<std::sync::Mutex<Option<snow_nat::NatNetwork>>>,
}

#[cfg(feature = "ethernet_nat")]
impl SharedNat {
    /// Attaches an adapter, as `NatNetwork::attach()` does, starting the gateway if it isn't
    /// yet. Also returns the gateway's statistics.
    fn attach(
        &self,
        mac: [u8; 6],
        deliver: impl Fn(BasicPacket) -> snow_nat::GuestDelivery + Send + Sync + 'static,
        https_stripping: bool,
    ) -> (
        crossbeam_channel::Sender<BasicPacket>,
        snow_nat::NatAttachment,
        Arc<NatEngineStats>,
    ) {
        #[cfg(not(feature = "ethernet_nat_https_stripping"))]
        let _ = https_stripping;
        let mut network = self.network.lock().unwrap();
        let nat = network.get_or_insert_with(|| {
            snow_nat::NatNetwork::start(NAT_MAC_ADDRESS, [10, 0, 0, 1], 8, PACKET_QUEUE_SIZE)
        });
        let (tx, attachment) = nat.attach(
            mac,
            deliver,
            #[cfg(feature = "ethernet_nat_https_stripping")]
            https_stripping,
        );
        let stats = nat.stats();
        drop(network);
        (tx, attachment, stats)
    }
}

impl EthernetPort {
    /// A port with the Ethernet address `mac`, and its link down
    pub fn new(mac: [u8; 6]) -> Self {
        Self {
            mac,
            tx: None,
            sink: None,
            link: EthernetLinkType::Down,
            nat: SharedNat::default(),
            #[cfg(feature = "ethernet_nat")]
            nat_attachment: None,
            #[cfg(feature = "ethernet_nat")]
            nat_stats: None,
            #[cfg(feature = "ethernet_raw")]
            raw_stop: Arc::new(AtomicBool::new(false)),
            #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
            tap_stop: Arc::new(AtomicBool::new(false)),
            #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
            tap_threads: Vec::new(),
            #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
            tap_stats: None,
            pcap_capture: None,
            pcap_tx: None,
        }
    }

    /// MAC address
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// Sends a frame to the network
    pub fn send(&mut self, packet: &[u8]) {
        if self.tx.is_none() && self.link != EthernetLinkType::Down {
            // Initialize link
            let link = self.link.clone();
            if let Err(e) = self.set_link(link) {
                log::error!("Failed to set ethernet link: {}", e);
            }
        }

        // Capture packet before sending
        self.capture_packet(packet);

        if let Some(ref tx) = self.tx {
            match tx.try_send(packet.to_owned()) {
                Ok(_) => {}
                Err(e) => log::error!("Failed to send packet {:?}", e),
            }
        }
    }

    /// Gives the port the adapter's sink, where the links push the frames from the network
    fn set_sink(&mut self, sink: Arc<dyn EthRxSink>) {
        self.sink = Some(sink);
    }

    /// Notes a frame the adapter took from its queue, for the capture
    pub fn received(&mut self, frame: &[u8]) {
        self.capture_packet(frame);
    }

    pub fn link(&self) -> EthernetLinkType {
        self.link.clone()
    }

    /// The Config of the adapter of this port, as it is now: the address it was made with, or
    /// the random one it got
    pub fn config(&self) -> EthernetConfig {
        EthernetConfig {
            mac: Some(self.mac),
            link: self.link(),
        }
    }

    pub fn set_link(&mut self, link: EthernetLinkType) -> Result<()> {
        // Terminate active links: dropping the sender closes the channel
        self.tx = None;
        #[cfg(feature = "ethernet_nat")]
        {
            self.nat_attachment = None;
            self.nat_stats = None;
        }
        #[cfg(feature = "ethernet_raw")]
        self.stop_bridge();
        #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
        self.stop_tap_bridge();
        // Stays down if the new link fails to start, so that send() does not retry it on every
        // frame
        self.link = EthernetLinkType::Down;

        let started = match &link {
            EthernetLinkType::Down => {
                log::info!("Ethernet link down");
                Ok(())
            }
            #[cfg(feature = "ethernet_raw")]
            EthernetLinkType::Bridge(i) => {
                log::info!("Ethernet link bridge to interface {}", i);
                let sink = self.link_sink()?;
                self.start_bridge(*i, sink)
            }
            #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
            EthernetLinkType::TapBridge(name) => {
                log::info!("Ethernet link TAP bridge: {}", name);
                let sink = self.link_sink()?;
                self.start_tap_bridge(name, sink)
            }
            #[cfg(feature = "ethernet_nat")]
            EthernetLinkType::NAT => self.start_nat(false),
            #[cfg(feature = "ethernet_nat_https_stripping")]
            EthernetLinkType::NATHttpsStripping => self.start_nat(true),
            // A link this build has no support for
            #[allow(unreachable_patterns)]
            _ => Err(anyhow::anyhow!("This build has no support for this link")),
        };
        if let Err(e) = started {
            // A link that fails to start may have set its channels already, and frames sent to
            // them would go nowhere
            self.tx = None;
            return Err(e);
        }
        self.link = link;
        Ok(())
    }

    /// The adapter's sink, for a link that starts
    #[cfg(any(
        feature = "ethernet_nat",
        feature = "ethernet_raw",
        all(feature = "ethernet_tap", target_os = "linux")
    ))]
    fn link_sink(&self) -> Result<Arc<dyn EthRxSink>> {
        use anyhow::Context;
        self.sink
            .clone()
            .context("The adapter has given its port no sink")
    }

    /// Attaches the port to its NAT gateway
    #[cfg(feature = "ethernet_nat")]
    fn start_nat(&mut self, https_stripping: bool) -> Result<()> {
        let sink = self.link_sink()?;
        let (tx, attachment, stats) = self
            .nat
            .attach(self.mac, nat_deliver(sink), https_stripping);
        self.tx = Some(tx);
        self.nat_attachment = Some(attachment);
        self.nat_stats = Some(stats);
        Ok(())
    }

    /// Takes the machine's NAT gateway: a NAT link in use moves to it
    pub fn set_shared_nat(&mut self, nat: SharedNat) {
        self.nat = nat;
        #[cfg(feature = "ethernet_nat")]
        if self.nat_stats.is_some() {
            let link = self.link.clone();
            if let Err(e) = self.set_link(link) {
                log::error!("Failed to set ethernet link: {}", e);
            }
        }
    }

    pub fn debug_properties(&self) -> DebuggableProperties {
        #[cfg(any(
            feature = "ethernet_nat",
            all(feature = "ethernet_tap", target_os = "linux")
        ))]
        use crate::dbgprop_group;
        #[cfg(any(
            feature = "ethernet_nat",
            all(feature = "ethernet_tap", target_os = "linux")
        ))]
        use crate::dbgprop_str;
        use crate::dbgprop_udec;
        use crate::debuggable::*;

        let mut result = vec![];

        if let Some(tx) = &self.tx {
            result.push(dbgprop_udec!("TX queue length", tx.len()));
        }
        #[cfg(feature = "ethernet_nat")]
        if let Some(stats) = &self.nat_stats {
            result.push(dbgprop_group!(
                "NAT engine",
                vec![
                    dbgprop_udec!(
                        "Emu -> remote packets",
                        stats.rx_packets.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Emu -> remote bytes",
                        stats.rx_bytes.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Remote -> emu packets",
                        stats.tx_packets.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Remote -> emu bytes",
                        stats.tx_bytes.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Filtered packets",
                        stats.filtered_packets.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Filtered bytes",
                        stats.filtered_bytes.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Active TCP connections",
                        stats.nat_active_tcp.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Active UDP connections",
                        stats.nat_active_udp.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Total TCP connections",
                        stats.nat_total_tcp.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Total UDP connections",
                        stats.nat_total_udp.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "Expired connections",
                        stats.nat_expired.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!("TCP SYNs seen", stats.nat_tcp_syn.load(Ordering::Relaxed)),
                    dbgprop_udec!(
                        "TCP FINs from emulator seen",
                        stats.nat_tcp_fin_local.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "TCP FINs from remote seen",
                        stats.nat_tcp_fin_remote.load(Ordering::Relaxed)
                    ),
                ]
            ));
        } else {
            result.push(dbgprop_str!("NAT engine", "Inactive"));
        }

        #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
        if let Some(stats) = &self.tap_stats {
            result.push(dbgprop_group!(
                "Tap bridge",
                vec![
                    dbgprop_udec!("RX total (packets)", stats.rx_total.load(Ordering::Relaxed)),
                    dbgprop_udec!(
                        "RX total (bytes)",
                        stats.rx_total_bytes.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "RX dropped: echo",
                        stats.rx_dropped_echo.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "RX dropped: too large",
                        stats.rx_dropped_too_large.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "RX dropped: invalid frame",
                        stats.rx_dropped_invalid.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!(
                        "RX dropped: queue full",
                        stats.rx_dropped_full.load(Ordering::Relaxed)
                    ),
                    dbgprop_udec!("TX total (packets)", stats.tx_total.load(Ordering::Relaxed)),
                    dbgprop_udec!(
                        "TX total (bytes)",
                        stats.tx_total_bytes.load(Ordering::Relaxed)
                    ),
                ]
            ));
        } else {
            result.push(dbgprop_str!("Tap bridge", "Inactive"));
        }
        result
    }

    /// Pushes a frame into the adapter's sink, as a link would
    #[cfg(test)]
    pub(crate) fn test_push(&self, frame: Vec<u8>) -> EthRxPush {
        self.sink
            .as_ref()
            .expect("The adapter gives its port a sink")
            .push_packet(frame)
    }
}

/// Stops the link when the port goes away, as when Load ROM replaces the machine: the TAP device
/// closes, so that the new machine can open it
impl Drop for EthernetPort {
    fn drop(&mut self) {
        #[cfg(feature = "ethernet_raw")]
        self.stop_bridge();
        #[cfg(all(feature = "ethernet_tap", target_os = "linux"))]
        self.stop_tap_bridge();
    }
}

/// The NAT engine's way to the adapter: what the sink says, as the NAT counts it
#[cfg(feature = "ethernet_nat")]
fn nat_deliver(
    sink: Arc<dyn EthRxSink>,
) -> impl Fn(BasicPacket) -> snow_nat::GuestDelivery + Send + Sync + 'static {
    use snow_nat::GuestDelivery;
    move |frame| match sink.push_packet(frame) {
        EthRxPush::Taken => GuestDelivery::Taken,
        EthRxPush::Filtered => GuestDelivery::Filtered,
        EthRxPush::Full => GuestDelivery::Full,
    }
}

/// The Ethernet function of every adapter model is its port: the frontend works on the port
impl EthernetFunction for EthernetPort {
    fn status(&self) -> EthernetStatus {
        EthernetStatus {
            mac: self.mac,
            link: self.link(),
            capture: self.capture_status(),
        }
    }

    fn set_link(&mut self, link: EthernetLinkType) -> Result<()> {
        Self::set_link(self, link)
    }

    fn set_shared_nat(&mut self, nat: SharedNat) {
        Self::set_shared_nat(self, nat);
    }

    fn start_capture(&mut self, filename: &Path) -> Result<()> {
        Self::start_capture(self, filename)
    }

    fn stop_capture(&mut self) -> Option<(PathBuf, usize)> {
        Self::stop_capture(self)
    }
}

#[cfg(all(test, feature = "ethernet_nat"))]
mod tests {
    use super::*;

    /// A sink that takes every frame
    #[derive(Default)]
    struct TakeAll(EthRxQueue<()>);

    impl EthRxSink for TakeAll {
        fn push_packet(&self, frame: Vec<u8>) -> EthRxPush {
            self.0.push(frame, ())
        }
    }

    /// Two ports on a NAT link with one gateway are on one network: a frame from one to the
    /// other gets there
    #[test]
    fn ports_with_one_nat_gateway_reach_each_other() {
        let nat = SharedNat::default();
        let mut a = EthernetPort::new([0x08, 0x00, 0x07, 1, 2, 3]);
        let mut b = EthernetPort::new([0x08, 0x00, 0x07, 4, 5, 6]);
        let b_sink = Arc::new(TakeAll::default());
        a.set_sink(Arc::new(TakeAll::default()));
        b.set_sink(b_sink.clone());
        a.set_shared_nat(nat.clone());
        b.set_shared_nat(nat);
        a.set_link(EthernetLinkType::NAT).unwrap();
        b.set_link(EthernetLinkType::NAT).unwrap();

        let mut frame = vec![0; 60];
        frame[0..6].copy_from_slice(&b.mac());
        frame[6..12].copy_from_slice(&a.mac());
        frame[12..14].copy_from_slice(&[0x88, 0xB5]);
        a.send(&frame);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let received = loop {
            if let Some((received, ())) = b_sink.0.pop() {
                break received;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the frame didn't arrive"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert_eq!(received, frame);
    }
}
