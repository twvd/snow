//! TAP interface bridge (Linux)

use super::bridge::{LinkReceiver, LinkSender, STOP_POLL_INTERVAL};
use super::{EthRxSink, EthernetPort};

use anyhow::{Result, bail};

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::Arc;

/// The TAP device's frames, as they come
struct TapReceiver<R>(R);

impl<R: Read + AsRawFd + Send + 'static> LinkReceiver for TapReceiver<R> {
    fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        use nix::errno::Errno;
        use nix::poll;

        // The reader keeps the descriptor open
        let fd = unsafe { BorrowedFd::borrow_raw(self.0.as_raw_fd()) };
        let mut pfd = [poll::PollFd::new(fd, poll::PollFlags::POLLIN)];
        let timeout = STOP_POLL_INTERVAL.as_millis() as u16;
        match poll::poll(&mut pfd, timeout) {
            Ok(1) => match self.0.read(buf)? {
                0 => Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "TAP device closed",
                )),
                size => Ok(Some(size)),
            },
            Ok(_) | Err(Errno::EAGAIN) | Err(Errno::EINTR) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

/// Frames to the TAP device
struct TapSender<W>(W);

impl<W: Write + Send + 'static> LinkSender for TapSender<W> {
    fn send(&mut self, frame: &[u8]) -> std::io::Result<()> {
        self.0.write_all(frame)
    }
}

impl EthernetPort {
    pub(super) fn start_tap_bridge(
        &mut self,
        tap_name: &str,
        sink: Arc<dyn EthRxSink>,
    ) -> Result<()> {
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

        let (reader, writer) = dev.split();
        self.start_link_threads("Tap bridge", TapReceiver(reader), TapSender(writer), sink)
    }
}

/// The TAP devices Snow offers: those whose names start with 'tap' or 'snow'
pub fn tap_devices() -> Vec<String> {
    pnet::datalink::interfaces()
        .into_iter()
        .filter(|i| i.name.starts_with("tap") || i.name.starts_with("snow"))
        .map(|i| i.name)
        .collect()
}
