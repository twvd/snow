//! A GeoPort Telecom Adapter on the modem port
//!
//! The adapter (the "pod") is a phone line interface whose modem is software: Apple's GeoPort
//! drivers stream the line's samples through the SCC, and on the Quadra 840AV the DSP3210 does
//! the modem's work. Emulated here is what the drivers need to find the adapter and start its
//! stream; there is no phone line behind it, so the line is silent.
//!
//! - DTR rising wakes the adapter, which answers with its ID packet: sync A5 5A, the ID 0001 (the
//!   original adapter), a second word whose low byte the adapter handler takes as a mode (2 to
//!   5), and the sum of the four bytes less one. The driver reads it either by DMA or by polling
//!   RR0, so the packet goes out 1 ms after the receiver switches to DMA, or at the first poll.
//! - A5 from the Mac, while the adapter is awake, starts the stream. The adapter clocks it, both
//!   ways, at 19200 bytes a second; DTR falling ends it.
//! - The adapter tells the 840AV it is there on the DSP's BIO3 pin (see `DspPort::set_pins()`).

use serde::{Deserialize, Serialize};

use crate::tickable::Ticks;

/// The ID packet, for the original adapter
const ID_PACKET: [u8; 7] = {
    let id = [0x00, 0x01, 0x00, 0x02];
    let sum = 0xFFu8
        .wrapping_add(id[0])
        .wrapping_add(id[1])
        .wrapping_add(id[2])
        .wrapping_add(id[3]);
    [0xA5, 0x5A, id[0], id[1], id[2], id[3], sum]
};

/// Bytes a second of the stream, each way
const STREAM_RATE: Ticks = 19200;

/// Bytes the receiver may hold before the adapter waits for the Mac to take them
const RX_ROOM: usize = 16;

/// Bytes the adapter's clock lets out that the Mac hasn't sent yet, at most
const TX_CREDIT_MAX: u32 = 64;

/// The ID packet, waiting for the driver to look for it, or when it goes out
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Reply {
    Unread,
    At(Ticks),
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GeoPortAdapter {
    /// DTR is high
    awake: bool,
    reply: Option<Reply>,
    /// When the stream's next byte is due, while it runs
    stream: Option<Ticks>,
    tx_credit: u32,
}

impl GeoPortAdapter {
    /// DTR, the adapter's wake-up line
    pub fn dtr(&mut self, high: bool) {
        if high && !self.awake {
            self.reply = Some(Reply::Unread);
        } else if !high {
            self.stream = None;
            self.tx_credit = 0;
            // A wake-up nobody looked at goes unanswered
            if self.reply == Some(Reply::Unread) {
                self.reply = None;
            }
        }
        self.awake = high;
    }

    /// The receiver went to DMA: the ID packet follows 1 ms on
    pub fn rx_dma(&mut self, now: Ticks, frequency: Ticks) {
        if self.reply == Some(Reply::Unread) {
            self.reply = Some(Reply::At(now + frequency / 1000));
        }
    }

    /// The driver polls RR0: the ID packet comes now
    pub fn rx_poll(&mut self, now: Ticks) {
        if self.awake && self.reply == Some(Reply::Unread) {
            self.reply = Some(Reply::At(now));
        }
    }

    /// A byte from the Mac
    pub fn tx(&mut self, val: u8, now: Ticks) {
        if self.awake && val == 0xA5 && self.stream.is_none() {
            self.stream = Some(now);
        }
    }

    /// Whether the adapter's clock lets one more byte out of the Mac
    pub fn take_tx_credit(&mut self) -> bool {
        let ok = self.tx_credit > 0;
        self.tx_credit = self.tx_credit.saturating_sub(1);
        ok
    }

    /// Passes the time: returns what the adapter sends. `rx_held` is what the receiver holds.
    pub fn tick(&mut self, now: Ticks, frequency: Ticks, rx_held: usize) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(Reply::At(at)) = self.reply
            && now >= at
        {
            self.reply = None;
            out.extend_from_slice(&ID_PACKET);
        }
        if let Some(next) = self.stream.as_mut() {
            let step = frequency / STREAM_RATE;
            let mut due = 0;
            while *next + step <= now {
                *next += step;
                due += 1;
            }
            self.tx_credit = (self.tx_credit + due).min(TX_CREDIT_MAX);
            // A silent line
            let room = RX_ROOM.saturating_sub(rx_held + out.len());
            out.resize(out.len() + room.min(due as usize), 0);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQ: Ticks = 3_686_400;

    #[test]
    fn id_packet_checksum() {
        assert_eq!(ID_PACKET, [0xA5, 0x5A, 0x00, 0x01, 0x00, 0x02, 0x02]);
    }

    #[test]
    fn answers_dtr_when_the_driver_reads() {
        let mut pod = GeoPortAdapter::default();
        assert!(pod.tick(0, FREQ, 0).is_empty());
        pod.dtr(true);
        // Not before the driver looks
        assert!(pod.tick(1000, FREQ, 0).is_empty());
        pod.rx_dma(1000, FREQ);
        assert!(pod.tick(1001, FREQ, 0).is_empty());
        assert_eq!(pod.tick(1000 + FREQ / 1000, FREQ, 0), ID_PACKET);
        // Once
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
    }

    #[test]
    fn polled_reply_and_no_reply_unread() {
        let mut pod = GeoPortAdapter::default();
        pod.dtr(true);
        pod.rx_poll(5);
        assert_eq!(pod.tick(5, FREQ, 0), ID_PACKET);
        pod.dtr(false);
        pod.dtr(true);
        pod.dtr(false);
        pod.rx_poll(10);
        pod.rx_dma(10, FREQ);
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
    }

    #[test]
    fn stream_runs_from_a5_until_dtr_falls() {
        let mut pod = GeoPortAdapter::default();
        pod.tx(0xA5, 0);
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
        pod.dtr(true);
        pod.rx_poll(0);
        pod.tick(0, FREQ, 0);
        pod.tx(0xA5, 0);
        let step = FREQ / STREAM_RATE;
        assert_eq!(pod.tick(step * 4, FREQ, 0), [0; 4]);
        assert!(pod.take_tx_credit());
        // The receiver is full: the adapter waits
        assert!(pod.tick(step * 8, FREQ, RX_ROOM).is_empty());
        pod.dtr(false);
        assert!(!pod.take_tx_credit());
        assert!(pod.tick(step * 100, FREQ, 0).is_empty());
    }
}
