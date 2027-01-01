//! Ethernet through socket_vmnet (macOS)
//!
//! socket_vmnet (<https://github.com/lima-vm/socket_vmnet>) runs as root and hands a vmnet
//! network out on a Unix socket, so that Snow needs no root: each frame goes either way with
//! its length before it, 4 bytes big-endian, as QEMU's stream netdev sends them.

use super::bridge::{LinkReceiver, LinkSender, STOP_POLL_INTERVAL};
use super::{EthRxSink, EthernetPort};

use anyhow::{Context, Result};

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;

/// Where socket_vmnet's socket usually is: Homebrew's service on Apple silicon and on Intel, and
/// the project's own install
pub const SOCKET_VMNET_PATHS: [&str; 3] = [
    "/opt/homebrew/var/run/socket_vmnet",
    "/usr/local/var/run/socket_vmnet",
    "/var/run/socket_vmnet",
];

/// The sockets of those that are there
pub fn socket_vmnet_paths() -> Vec<String> {
    SOCKET_VMNET_PATHS
        .iter()
        .filter(|p| Path::new(p).exists())
        .map(|p| p.to_string())
        .collect()
}

/// Frames from the socket: the bytes that came, cut into frames
struct SocketReceiver {
    stream: UnixStream,
    pending: VecDeque<u8>,
}

impl SocketReceiver {
    /// The next whole frame in what came, into `buf`
    fn take_frame(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        if self.pending.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([
            self.pending[0],
            self.pending[1],
            self.pending[2],
            self.pending[3],
        ]) as usize;
        if len > buf.len() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!("socket_vmnet sent a frame of {len} bytes"),
            ));
        }
        if self.pending.len() < 4 + len {
            return Ok(None);
        }
        self.pending.drain(..4);
        for (b, p) in buf.iter_mut().zip(self.pending.drain(..len)) {
            *b = p;
        }
        Ok(Some(len))
    }
}

impl LinkReceiver for SocketReceiver {
    fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        if let Some(n) = self.take_frame(buf)? {
            return Ok(Some(n));
        }
        let mut chunk = [0u8; 16384];
        match self.stream.read(&mut chunk) {
            Ok(0) => Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "socket_vmnet closed the connection",
            )),
            Ok(n) => {
                self.pending.extend(&chunk[..n]);
                self.take_frame(buf)
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
            Err(e) if e.kind() == ErrorKind::Interrupted => Ok(None),
            Err(e) => Err(e),
        }
    }
}

struct SocketSender(UnixStream);

impl LinkSender for SocketSender {
    fn send(&mut self, frame: &[u8]) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(4 + frame.len());
        out.extend((frame.len() as u32).to_be_bytes());
        out.extend(frame);
        self.0.write_all(&out)
    }
}

impl EthernetPort {
    pub(super) fn start_socket_vmnet(
        &mut self,
        path: &str,
        sink: Arc<dyn EthRxSink>,
    ) -> Result<()> {
        log::info!("Connecting to socket_vmnet at {path}");
        let stream = UnixStream::connect(path)
            .with_context(|| format!("Failed to connect to socket_vmnet at {path}"))?;
        stream.set_read_timeout(Some(STOP_POLL_INTERVAL))?;
        let sender = SocketSender(stream.try_clone()?);
        self.start_link_threads(
            "socket_vmnet",
            SocketReceiver {
                stream,
                pending: VecDeque::new(),
            },
            sender,
            sink,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames go out with their lengths, and come back whole however the bytes are cut
    #[test]
    fn frames_with_their_lengths() {
        let (a, mut b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(STOP_POLL_INTERVAL)).unwrap();
        let mut sender = SocketSender(a.try_clone().unwrap());
        sender.send(&[1, 2, 3]).unwrap();
        let mut got = [0u8; 7];
        b.read_exact(&mut got).unwrap();
        assert_eq!(got, [0, 0, 0, 3, 1, 2, 3]);

        let mut receiver = SocketReceiver {
            stream: a,
            pending: VecDeque::new(),
        };
        let mut buf = [0u8; 64];
        assert_eq!(receiver.recv(&mut buf).unwrap(), None);
        b.write_all(&[0, 0, 0, 2, 9]).unwrap();
        assert_eq!(receiver.recv(&mut buf).unwrap(), None);
        b.write_all(&[8, 0, 0, 0, 1, 7]).unwrap();
        assert_eq!(receiver.recv(&mut buf).unwrap(), Some(2));
        assert_eq!(&buf[..2], [9, 8]);
        assert_eq!(receiver.recv(&mut buf).unwrap(), Some(1));
        assert_eq!(buf[0], 7);
        drop(b);
        assert!(receiver.recv(&mut buf).is_err());
    }
}
