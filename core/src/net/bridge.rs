//! Links that run on threads of their own, taking and giving whole Ethernet frames: a TAP
//! device, vmnet, socket_vmnet
//!
//! A link gives a receiver and a sender; the port runs each on a thread, the receiver's frames
//! go to the adapter's sink, and the adapter's frames to the sender.

use super::{EthRxPush, EthRxSink, EthernetPort, PACKET_QUEUE_SIZE};

use anyhow::Result;

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often the threads look at the stop signal, at least
pub(super) const STOP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The largest frame the adapters take: 1500 bytes of data and the 14-byte header, no FCS
const MAX_FRAME: usize = 1514;

/// How many of the frames it sent last a link remembers, to tell its echoes from the frames of
/// another adapter with the same address
const SENT_REMEMBERED: usize = 64;

/// Statistics of a link
#[derive(Default)]
pub(super) struct BridgeStats {
    pub(super) rx_total: AtomicUsize,
    pub(super) rx_total_bytes: AtomicUsize,
    pub(super) rx_dropped_echo: AtomicUsize,
    /// Frames of another adapter on the network with this adapter's address
    pub(super) rx_dropped_twin: AtomicUsize,
    pub(super) rx_dropped_too_large: AtomicUsize,
    pub(super) rx_dropped_invalid: AtomicUsize,
    pub(super) rx_dropped_full: AtomicUsize,

    pub(super) tx_total: AtomicUsize,
    pub(super) tx_total_bytes: AtomicUsize,
}

/// The receiving end of a link
pub(super) trait LinkReceiver: Send + 'static {
    /// Waits for the next frame, into `buf`, for about STOP_POLL_INTERVAL at most: its length,
    /// or None if none came. An error ends the link.
    fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>>;
}

/// The sending end of a link
pub(super) trait LinkSender: Send + 'static {
    /// Sends a frame. An error ends the link.
    fn send(&mut self, frame: &[u8]) -> std::io::Result<()>;
}

/// The frames a link sent last, by their hashes
#[derive(Default)]
struct SentFrames(Mutex<VecDeque<u64>>);

impl SentFrames {
    fn hash(frame: &[u8]) -> u64 {
        let mut hasher = DefaultHasher::new();
        frame.hash(&mut hasher);
        hasher.finish()
    }

    fn note(&self, frame: &[u8]) {
        let mut sent = self.0.lock().unwrap();
        if sent.len() == SENT_REMEMBERED {
            sent.pop_front();
        }
        sent.push_back(Self::hash(frame));
    }

    /// Whether the link sent `frame` lately: then it is an echo
    fn sent(&self, frame: &[u8]) -> bool {
        self.0.lock().unwrap().contains(&Self::hash(frame))
    }
}

/// A frame from the network, to the adapter, as the statistics count it
fn deliver(
    sink: &dyn EthRxSink,
    stats: &BridgeStats,
    sent: &SentFrames,
    mac: [u8; 6],
    frame: &[u8],
) {
    stats.rx_total.fetch_add(1, Ordering::Relaxed);
    stats
        .rx_total_bytes
        .fetch_add(frame.len(), Ordering::Relaxed);
    if frame.len() > MAX_FRAME {
        log::warn!("Dropped RX too large packet ({})", frame.len());
        stats.rx_dropped_too_large.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if frame.len() < 14 {
        log::warn!("Dropped RX invalid packet: {:02X?}", frame);
        stats.rx_dropped_invalid.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if frame[6..12] == mac {
        if sent.sent(frame) {
            // Echo of our own frame
            stats.rx_dropped_echo.fetch_add(1, Ordering::Relaxed);
        } else {
            // Another adapter on the network has this address
            if stats.rx_dropped_twin.fetch_add(1, Ordering::Relaxed) == 0 {
                log::warn!(
                    "Another adapter on the network uses this adapter's Ethernet address {:02x?}",
                    mac
                );
            }
        }
        return;
    }
    match sink.push_packet(frame.to_vec()) {
        EthRxPush::Taken | EthRxPush::Filtered => {}
        EthRxPush::Full => {
            stats.rx_dropped_full.fetch_add(1, Ordering::Relaxed);
            log::error!("RX queue overflow");
        }
    }
}

impl EthernetPort {
    /// Starts a link on its receiver and sender, named `name` in the log and the statistics
    pub(super) fn start_link_threads(
        &mut self,
        name: &'static str,
        mut receiver: impl LinkReceiver,
        mut sender: impl LinkSender,
        sink: Arc<dyn EthRxSink>,
    ) -> Result<()> {
        // A new bool, rather than flipping a possibly still used one back to false
        self.bridge_stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(BridgeStats::default());
        self.bridge_stats = Some((name, stats.clone()));

        let (emulator_tx, bridge_rx) = crossbeam_channel::bounded(PACKET_QUEUE_SIZE);
        self.tx = Some(emulator_tx);

        let rx_stop = self.bridge_stop.clone();
        let tx_stop = self.bridge_stop.clone();
        let rx_stats = stats.clone();
        let tx_stats = stats;
        let rx_sent = Arc::new(SentFrames::default());
        let tx_sent = rx_sent.clone();
        let mac = self.mac;

        // Network -> emulator
        let rx_thread = std::thread::spawn(move || {
            let mut buffer = vec![0u8; 65536];
            loop {
                if rx_stop.load(Ordering::Relaxed) {
                    log::info!("{name} link terminated (stop)");
                    return;
                }
                match receiver.recv(&mut buffer) {
                    Ok(Some(size)) => {
                        deliver(sink.as_ref(), &rx_stats, &rx_sent, mac, &buffer[..size]);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::info!("{name} link terminated (read error: {e})");
                        return;
                    }
                }
            }
        });

        // Emulator -> network
        let tx_thread = std::thread::spawn(move || {
            use crossbeam_channel::RecvTimeoutError;

            loop {
                match bridge_rx.recv_timeout(STOP_POLL_INTERVAL) {
                    Ok(packet) => {
                        tx_stats.tx_total.fetch_add(1, Ordering::Relaxed);
                        tx_stats
                            .tx_total_bytes
                            .fetch_add(packet.len(), Ordering::Relaxed);
                        tx_sent.note(&packet);
                        if let Err(e) = sender.send(&packet) {
                            log::info!("{name} link terminated (write error: {e})");
                            return;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(e) => {
                        log::info!("{name} link terminated (channel closed: {e})");
                        return;
                    }
                }
                if tx_stop.load(Ordering::Relaxed) {
                    log::info!("{name} link terminated (stop)");
                    return;
                }
            }
        });
        self.bridge_threads = vec![rx_thread, tx_thread];
        Ok(())
    }

    /// Stops the threads of the link and waits for them to exit, which closes what the link
    /// had open
    pub(super) fn stop_link_threads(&mut self) {
        self.bridge_stop.store(true, Ordering::Release);
        for thread in self.bridge_threads.drain(..) {
            if thread.join().is_err() {
                log::error!("A thread of the Ethernet link panicked");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Sink(Mutex<Vec<Vec<u8>>>);

    impl EthRxSink for Sink {
        fn push_packet(&self, frame: Vec<u8>) -> EthRxPush {
            self.0.lock().unwrap().push(frame);
            EthRxPush::Taken
        }
    }

    #[test]
    fn deliver_drops_echoes_and_bad_frames() {
        let sink = Sink::default();
        let stats = BridgeStats::default();
        let sent = SentFrames::default();
        let mac = [2, 0, 0, 0, 0, 1];
        let mut frame = vec![0xFF; 6];
        frame.extend([2, 0, 0, 0, 0, 2]);
        frame.extend([0x80, 0x9B]);
        frame.resize(60, 0);
        deliver(&sink, &stats, &sent, mac, &frame);
        // Its own frame, a runt, a giant
        let mut echo = frame.clone();
        echo[6..12].copy_from_slice(&mac);
        sent.note(&echo);
        deliver(&sink, &stats, &sent, mac, &echo);
        deliver(&sink, &stats, &sent, mac, &frame[..10]);
        deliver(&sink, &stats, &sent, mac, &vec![0; 1515]);
        // A frame with its address that it didn't send: another adapter's
        let mut twin = echo.clone();
        twin[20] = 1;
        deliver(&sink, &stats, &sent, mac, &twin);
        assert_eq!(*sink.0.lock().unwrap(), vec![frame]);
        assert_eq!(stats.rx_total.load(Ordering::Relaxed), 5);
        assert_eq!(stats.rx_dropped_echo.load(Ordering::Relaxed), 1);
        assert_eq!(stats.rx_dropped_twin.load(Ordering::Relaxed), 1);
        assert_eq!(stats.rx_dropped_invalid.load(Ordering::Relaxed), 1);
        assert_eq!(stats.rx_dropped_too_large.load(Ordering::Relaxed), 1);
    }
}
