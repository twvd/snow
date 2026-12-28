//! Shared TAP/VDE bridge helpers (Unix) and TAP interface bridge (Linux)

#[cfg(target_os = "linux")]
use super::PACKET_QUEUE_SIZE;
use super::{EthRxPush, EthRxSink, EthernetPort};

#[cfg(target_os = "linux")]
use anyhow::{Result, bail};

use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Statistics for tap bridge
#[derive(Default)]
pub(super) struct BridgeStats {
    pub(super) rx_total: AtomicUsize,
    pub(super) rx_total_bytes: AtomicUsize,
    pub(super) rx_dropped_echo: AtomicUsize,
    pub(super) rx_dropped_too_large: AtomicUsize,
    pub(super) rx_dropped_invalid: AtomicUsize,
    pub(super) rx_dropped_full: AtomicUsize,

    pub(super) tx_total: AtomicUsize,
    pub(super) tx_total_bytes: AtomicUsize,
}

/// Process an incoming Ethernet frame from a TAP or VDE bridge and push it to the adapter sink.
pub(super) fn process_rx_frame(
    frame: &[u8],
    mac: [u8; 6],
    stats: &BridgeStats,
    sink: &Arc<dyn EthRxSink>,
) {
    let size = frame.len();
    stats.rx_total.fetch_add(1, Ordering::Relaxed);
    stats.rx_total_bytes.fetch_add(size, Ordering::Relaxed);

    if size > 1514 {
        log::warn!("Dropped RX too large packet ({})", size);
        stats.rx_dropped_too_large.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let Some(ethpacket) = pnet::packet::ethernet::EthernetPacket::new(frame) else {
        log::warn!("Dropped RX invalid packet: {:02X?}", frame);
        stats.rx_dropped_invalid.fetch_add(1, Ordering::Relaxed);
        return;
    };
    if ethpacket.get_source().octets() == mac {
        // Echo of our own frame
        stats.rx_dropped_echo.fetch_add(1, Ordering::Relaxed);
        return;
    }

    // Send to emulator
    match sink.push_packet(frame.to_vec()) {
        EthRxPush::Taken | EthRxPush::Filtered => {}
        EthRxPush::Full => {
            stats.rx_dropped_full.fetch_add(1, Ordering::Relaxed);
            log::error!("RX queue overflow");
        }
    }
}

impl EthernetPort {
    #[cfg(target_os = "linux")]
    pub(super) fn start_tap_bridge(
        &mut self,
        tap_name: &str,
        sink: Arc<dyn EthRxSink>,
    ) -> Result<()> {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;

        // This creates a new bool, rather than flipping a possibly still used one back to false.
        self.tap_stop = Arc::new(AtomicBool::new(false));

        let tap_stats = Arc::new(BridgeStats::default());
        self.tap_stats = Some(tap_stats.clone());

        log::info!("Opening TAP device '{}'", tap_name);

        // Open the existing TAP device
        let mut config = tun::Configuration::default();
        config.layer(tun::Layer::L2).tun_name(tap_name);

        config.platform_config(|config| {
            config.ensure_root_privileges(true);
        });

        let dev = match tun::create(&config) {
            Ok(dev) => dev,
            Err(e) => bail!("Failed to open TAP device '{}': {}", tap_name, e),
        };

        log::info!("TAP device '{}' opened successfully", tap_name);

        let (emulator_tx, bridge_rx) = crossbeam_channel::bounded(PACKET_QUEUE_SIZE);
        self.tx = Some(emulator_tx);

        let (mut reader, mut writer) = dev.split();

        let rx_tap_stop = self.tap_stop.clone();
        let tx_tap_stop = self.tap_stop.clone();
        let tx_stats = tap_stats.clone();
        let rx_stats = tap_stats;
        let t_mac = self.mac;

        // TAP RX -> Emulator RX (Physical -> Virtual)
        let rx_thread = std::thread::spawn(move || {
            use nix::errno::Errno;
            use nix::poll;
            use std::os::fd::BorrowedFd;

            // reader must remain alive as long as fd
            let fd = unsafe { BorrowedFd::borrow_raw(reader.as_raw_fd()) };

            let mut buffer = vec![0u8; 65536];

            loop {
                // Checked first, as the frames that are dropped below go straight to the next
                // round
                if rx_tap_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    log::info!("TAP bridge terminated (tap_stop)");
                    return;
                }

                let mut pfd = [poll::PollFd::new(fd, poll::PollFlags::POLLIN)];
                match poll::poll(&mut pfd, 100_u16) {
                    Ok(1) => match reader.read(&mut buffer) {
                        Ok(0) => {
                            log::info!("TAP bridge terminated (TAP device closed)");
                            return;
                        }
                        Ok(size) => {
                            process_rx_frame(&buffer[..size], t_mac, &rx_stats, &sink);
                        }
                        Err(e) => {
                            log::info!("TAP bridge terminated (read error: {})", e);
                            return;
                        }
                    },
                    Ok(_) | Err(Errno::EAGAIN) | Err(Errno::EINTR) => {}
                    Err(e) => {
                        log::error!("TAP bridge poll() error: {:?}", e);
                        return;
                    }
                }
            }
        });

        // Emulator TX -> TAP TX (Virtual -> Physical)
        let tx_thread = std::thread::spawn(move || {
            use crossbeam_channel::RecvTimeoutError;

            loop {
                match bridge_rx.recv_timeout(std::time::Duration::from_millis(100)) {
                    Ok(packet) => {
                        tx_stats.tx_total.fetch_add(1, Ordering::Relaxed);
                        tx_stats
                            .tx_total_bytes
                            .fetch_add(packet.len(), Ordering::Relaxed);
                        match writer.write_all(&packet) {
                            Ok(_) => {}
                            Err(e) => {
                                log::info!("TAP bridge terminated (write error: {})", e);
                                return;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => (),
                    Err(e) => {
                        log::info!("TAP bridge terminated (bridge_rx closed: {})", e);
                        return;
                    }
                }

                if tx_tap_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    log::info!("TAP bridge terminated (tap_stop)");
                    return;
                }
            }
        });
        self.tap_threads = vec![rx_thread, tx_thread];

        Ok(())
    }

    /// Stops the threads of the TAP or VDE bridge and waits for them to exit, which closes the
    /// underlying device or socket. Each thread checks the stop signal at least every 100 ms.
    pub(super) fn stop_tap_bridge(&mut self) {
        self.tap_stop.store(true, Ordering::Release);
        for thread in self.tap_threads.drain(..) {
            if thread.join().is_err() {
                log::error!("A thread of the TAP/VDE bridge panicked");
            }
        }
        self.tap_stats = None;
    }
}
