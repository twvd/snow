//! The receive side of an Ethernet adapter
//!
//! A link pushes each frame from the network into the adapter's sink, an [`EthRxSink`], from the
//! link's own thread. The sink applies the adapter's receive filter, and queues the frames the
//! adapter takes in the adapter's [`EthRxQueue`], each with what the adapter notes about it.
//! The adapter holds its port and its sink together, in an [`EthAdapterPort`].

use super::{EthernetPort, PACKET_QUEUE_SIZE};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use serde::{Deserialize, Serialize, Serializer};

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// What became of a frame pushed into a sink
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EthRxPush {
    /// In the adapter's queue
    Taken,
    /// Dropped by the adapter's filter: not for the adapter, or its receiver is off
    Filtered,
    /// The adapter's queue is full: dropped
    Full,
}

/// Where a link pushes the frames it receives: the adapter's receive filter and queue
pub trait EthRxSink: Send + Sync {
    fn push_packet(&self, frame: Vec<u8>) -> EthRxPush;
}

/// Counters of an adapter's queue
#[derive(Default)]
struct EthRxStats {
    unicast: AtomicUsize,
    multicast: AtomicUsize,
    broadcast: AtomicUsize,
    filtered: AtomicUsize,
    full: AtomicUsize,
}

/// The queue of the frames an adapter took, each with what the adapter notes about it (`T`)
///
/// The adapter's sink pushes into it from the links' threads, and the adapter takes from it.
/// Both hold a clone: the clones are the same queue.
pub struct EthRxQueue<T> {
    tx: Sender<(Vec<u8>, T)>,
    rx: Receiver<(Vec<u8>, T)>,
    stats: Arc<EthRxStats>,
}

impl<T> Clone for EthRxQueue<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            rx: self.rx.clone(),
            stats: self.stats.clone(),
        }
    }
}

impl<T> Default for EthRxQueue<T> {
    fn default() -> Self {
        let (tx, rx) = crossbeam_channel::bounded(PACKET_QUEUE_SIZE);
        Self {
            tx,
            rx,
            stats: Default::default(),
        }
    }
}

impl<T> EthRxQueue<T> {
    /// Queues a frame the adapter takes, with its note
    pub fn push(&self, frame: Vec<u8>, note: T) -> EthRxPush {
        let counter = match frame.get(0..6) {
            Some([0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]) => &self.stats.broadcast,
            Some(dest) if dest[0] & 1 != 0 => &self.stats.multicast,
            _ => &self.stats.unicast,
        };
        match self.tx.try_send((frame, note)) {
            Ok(()) => {
                counter.fetch_add(1, Ordering::Relaxed);
                EthRxPush::Taken
            }
            // The queue holds its own receiver, so it is never disconnected
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.stats.full.fetch_add(1, Ordering::Relaxed);
                EthRxPush::Full
            }
        }
    }

    /// Counts a frame the adapter's filter drops
    pub fn filtered(&self) -> EthRxPush {
        self.stats.filtered.fetch_add(1, Ordering::Relaxed);
        EthRxPush::Filtered
    }

    /// Takes the next frame, with its note
    pub fn pop(&self) -> Option<(Vec<u8>, T)> {
        self.rx.try_recv().ok()
    }

    /// Whether no frame is waiting
    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }

    /// How many frames are waiting
    pub fn len(&self) -> usize {
        self.rx.len()
    }

    /// Drops all waiting frames
    pub fn flush(&self) {
        while self.rx.try_recv().is_ok() {}
    }

    pub fn debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_group, dbgprop_udec};

        let count = |c: &AtomicUsize| c.load(Ordering::Relaxed);
        vec![dbgprop_group!(
            "RX queue",
            vec![
                dbgprop_udec!("Length", self.len()),
                dbgprop_udec!("Taken: unicast", count(&self.stats.unicast)),
                dbgprop_udec!("Taken: multicast", count(&self.stats.multicast)),
                dbgprop_udec!("Taken: broadcast", count(&self.stats.broadcast)),
                dbgprop_udec!("Filtered", count(&self.stats.filtered)),
                dbgprop_udec!("Dropped: queue full", count(&self.stats.full)),
            ]
        )]
    }
}

/// An adapter's port with the adapter's sink. A save state has the port and what the sink saves
/// of itself, and a restored port has its sink again.
#[derive(Serialize, Deserialize)]
#[serde(
    from = "SavedEthAdapterPort<S>",
    bound(
        serialize = "S: Serialize",
        deserialize = "S: EthRxSink + Deserialize<'de> + 'static"
    )
)]
pub struct EthAdapterPort<S> {
    port: EthernetPort,
    #[serde(serialize_with = "serialize_sink")]
    sink: Arc<S>,
}

impl<S: EthRxSink + 'static> EthAdapterPort<S> {
    /// `port`, whose links push the frames from the network into `sink`
    pub fn new(mut port: EthernetPort, sink: S) -> Self {
        let sink = Arc::new(sink);
        port.set_sink(sink.clone());
        Self { port, sink }
    }
}

impl<S> EthAdapterPort<S> {
    pub fn port(&self) -> &EthernetPort {
        &self.port
    }

    pub fn port_mut(&mut self) -> &mut EthernetPort {
        &mut self.port
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }
}

/// An [`EthAdapterPort`] as a save state has it
#[derive(Deserialize)]
struct SavedEthAdapterPort<S> {
    port: EthernetPort,
    sink: S,
}

impl<S: EthRxSink + 'static> From<SavedEthAdapterPort<S>> for EthAdapterPort<S> {
    fn from(saved: SavedEthAdapterPort<S>) -> Self {
        Self::new(saved.port, saved.sink)
    }
}

fn serialize_sink<S: Serialize, Ser: Serializer>(
    sink: &Arc<S>,
    serializer: Ser,
) -> Result<Ser::Ok, Ser::Error> {
    sink.as_ref().serialize(serializer)
}
