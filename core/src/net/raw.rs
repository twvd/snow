//! Raw socket bridge

use super::{EthRxPush, EthRxSink, EthernetPort, PACKET_QUEUE_SIZE};

use anyhow::Result;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How often the receive thread looks at the stop signal when no frame comes
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(250);

impl EthernetPort {
    pub(super) fn start_bridge(&mut self, ifidx: u32, sink: Arc<dyn EthRxSink>) -> Result<()> {
        // This all doesn't work very well:
        //  - without MAC rewrite enabled, it doesn't work on some (all?) adapters
        //  - on modern adapters with TSO, GSO, etc, the Mac receives way too large packets
        //  - with MAC rewrite enabled, the Mac will see all of the hosts packets
        //    (better not be streaming 4K while running the emulator!)
        // Code kept for posterity

        use anyhow::bail;

        // Enable to rewrite MAC-addresses of the emulated system to the hosts MAC-address
        const REWRITE_MACS: bool = false;

        let Some(interface) = pnet::datalink::interfaces()
            .into_iter()
            .find(|i| i.index == ifidx)
        else {
            bail!("Cannot find interface index {}", ifidx)
        };

        let (emulator_tx, bridge_rx) = crossbeam_channel::bounded(PACKET_QUEUE_SIZE);
        self.tx = Some(emulator_tx);

        let bridge_config = pnet::datalink::Config {
            promiscuous: true,
            read_timeout: Some(STOP_POLL_INTERVAL),
            ..Default::default()
        };
        self.raw_stop = Arc::new(AtomicBool::new(false));
        let stop = self.raw_stop.clone();

        match pnet::datalink::channel(&interface, bridge_config) {
            Ok(pnet::datalink::Channel::Ethernet(mut physical_tx, mut physical_rx)) => {
                log::info!(
                    "Starting ethernet bridge for interface '{}'",
                    interface.name
                );

                // Physical RX -> Virtual RX
                let t_emu_mac = self.mac;
                let t_physical_mac: pnet::datalink::MacAddr = if REWRITE_MACS {
                    interface.mac.unwrap()
                } else {
                    t_emu_mac.into()
                };
                std::thread::spawn(move || {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            log::info!("Bridge terminated (stopped)");
                            return;
                        }
                        match physical_rx.next() {
                            Ok(packet) => {
                                // Squelch echos
                                let mut packet = packet.to_vec();
                                let Some(mut ethpacket) =
                                    pnet::packet::ethernet::MutableEthernetPacket::new(&mut packet)
                                else {
                                    log::warn!("Dropped RX invalid packet: {:02X?}", packet);
                                    continue;
                                };
                                let dest = ethpacket.get_destination();
                                let src = ethpacket.get_source();
                                if src == t_physical_mac {
                                    continue;
                                }

                                // Rewrite MAC-addresses
                                if REWRITE_MACS && dest == t_physical_mac {
                                    ethpacket.set_destination(t_emu_mac.into());
                                }

                                //log::debug!("Physical RX: {:?} {:02X?}", &ethpacket, &packet);

                                match sink.push_packet(packet.to_vec()) {
                                    EthRxPush::Taken | EthRxPush::Filtered => {}
                                    EthRxPush::Full => {
                                        log::error!("RX queue overflow");
                                    }
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                            Err(e) => {
                                log::info!("Bridge terminated (physical_rx closed: {})", e);
                                return;
                            }
                        }
                    }
                });
                // Virtual TX -> Physical TX
                std::thread::spawn(move || {
                    loop {
                        use pnet::packet::{MutablePacket, Packet};

                        match bridge_rx.recv() {
                            Ok(mut packet) => {
                                let Some(mut ethpacket) =
                                    pnet::packet::ethernet::MutableEthernetPacket::new(&mut packet)
                                else {
                                    log::warn!("Dropped TX invalid packet: {:02X?}", packet);
                                    continue;
                                };
                                if REWRITE_MACS && ethpacket.get_source() == t_emu_mac {
                                    ethpacket.set_source(t_physical_mac);
                                }
                                if REWRITE_MACS
                                    && ethpacket.get_ethertype()
                                        == pnet::packet::ethernet::EtherTypes::Arp
                                {
                                    if let Some(mut arppacket) =
                                        pnet::packet::arp::MutableArpPacket::new(
                                            ethpacket.payload_mut(),
                                        )
                                    {
                                        arppacket.set_sender_hw_addr(t_physical_mac);
                                    }
                                }

                                // Minimum frame size
                                //if out_packet.len() < 64 {
                                //    out_packet.resize(64, 0);
                                //}
                                //log::debug!("Physical TX: {:02X?}", &ethpacket);

                                match physical_tx.send_to(ethpacket.packet(), None).unwrap() {
                                    Ok(_) => {}
                                    Err(e) => {
                                        log::info!("Bridge terminated (physical_tx closed: {})", e);
                                        return;
                                    }
                                }
                            }
                            Err(e) => {
                                log::info!("Bridge terminated (bridge_rx closed: {})", e);
                                return;
                            }
                        }
                    }
                });
            }
            Ok(_) => {
                bail!("Failed opening bridge channel");
            }
            Err(e) => {
                bail!("Failed opening bridge channel: {:?}", e);
            }
        }

        Ok(())
    }

    /// Stops the raw bridge. Its receive thread sees the stop signal within
    /// STOP_POLL_INTERVAL, its transmit thread when the transmit queue closes.
    pub(super) fn stop_bridge(&self) {
        self.raw_stop.store(true, Ordering::Relaxed);
    }
}
