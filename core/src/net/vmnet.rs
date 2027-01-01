//! Ethernet through Apple's vmnet framework (macOS)
//!
//! vmnet puts the emulated adapter on a network of macOS's: shared (macOS's NAT and DHCP, the
//! host and the other virtual machines on it reach it), host-only, or bridged onto a host
//! interface, on the network the host is on. Starting an interface needs root, as for QEMU: Snow
//! has to run with sudo. [`super::socket_vmnet`] needs no root in Snow.

use super::bridge::{LinkReceiver, LinkSender, STOP_POLL_INTERVAL};
use super::{EthRxSink, EthernetPort};
use crate::devices::VmnetMode;

use anyhow::{Result, bail};

use std::ffi::{CString, c_char, c_void};
use std::sync::Arc;

unsafe extern "C" {
    fn snow_vmnet_start(
        mode: u32,
        bridge_if: *const c_char,
        out: *mut *mut c_void,
        max_packet: *mut u64,
    ) -> u32;
    fn snow_vmnet_wait(h: *mut c_void, timeout_ms: u32) -> i32;
    fn snow_vmnet_read(h: *mut c_void, buf: *mut u8, len: usize) -> i64;
    fn snow_vmnet_write(h: *mut c_void, buf: *const u8, len: usize) -> u32;
    fn snow_vmnet_stop(h: *mut c_void);
    fn snow_vmnet_bridge_interfaces(buf: *mut c_char, len: usize) -> usize;
}

// vmnet's operation modes and results (vmnet/vmnet.h)
const VMNET_HOST_MODE: u32 = 1000;
const VMNET_SHARED_MODE: u32 = 1001;
const VMNET_BRIDGED_MODE: u32 = 1002;
const VMNET_SUCCESS: u32 = 1000;

/// What a vmnet result means
fn vmnet_error(status: u32) -> String {
    match status {
        1001 => "general failure".to_string(),
        1002 => "out of memory".to_string(),
        1003 => "invalid argument".to_string(),
        1004 => "interface setup incomplete".to_string(),
        1005 => "permission denied: Snow must run as root (sudo) to use vmnet".to_string(),
        1006 => "packet too big".to_string(),
        1007 => "buffers exhausted".to_string(),
        1008 => "too many packets".to_string(),
        1009 => "the sharing service is busy".to_string(),
        1010 => "not authorized".to_string(),
        s => format!("error {s}"),
    }
}

/// A started vmnet interface, stopped when the last of the link's threads lets it go
struct Interface(*mut c_void);

// vmnet's calls may come from any thread; the receive thread reads, the send thread writes
unsafe impl Send for Interface {}
unsafe impl Sync for Interface {}

impl Drop for Interface {
    fn drop(&mut self) {
        unsafe { snow_vmnet_stop(self.0) };
        log::info!("vmnet interface stopped");
    }
}

fn io_error(status: u32) -> std::io::Error {
    std::io::Error::other(format!("vmnet: {}", vmnet_error(status)))
}

struct VmnetReceiver(Arc<Interface>);

impl LinkReceiver for VmnetReceiver {
    fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        loop {
            let n = unsafe { snow_vmnet_read(self.0.0, buf.as_mut_ptr(), buf.len()) };
            if n > 0 {
                return Ok(Some(n as usize));
            }
            if n < 0 {
                return Err(io_error((-n) as u32));
            }
            // None waiting: until the interface says some came
            let timeout = STOP_POLL_INTERVAL.as_millis() as u32;
            if unsafe { snow_vmnet_wait(self.0.0, timeout) } == 0 {
                return Ok(None);
            }
        }
    }
}

struct VmnetSender(Arc<Interface>);

impl LinkSender for VmnetSender {
    fn send(&mut self, frame: &[u8]) -> std::io::Result<()> {
        match unsafe { snow_vmnet_write(self.0.0, frame.as_ptr(), frame.len()) } {
            VMNET_SUCCESS => Ok(()),
            s => Err(io_error(s)),
        }
    }
}

impl EthernetPort {
    pub(super) fn start_vmnet(&mut self, mode: &VmnetMode, sink: Arc<dyn EthRxSink>) -> Result<()> {
        let (code, bridge_if) = match mode {
            VmnetMode::Shared => (VMNET_SHARED_MODE, None),
            VmnetMode::HostOnly => (VMNET_HOST_MODE, None),
            VmnetMode::Bridged(name) => (VMNET_BRIDGED_MODE, Some(CString::new(name.as_str())?)),
        };
        log::info!("Starting vmnet interface ({:?})", mode);
        let mut handle = std::ptr::null_mut();
        let mut max_packet = 0;
        let status = unsafe {
            snow_vmnet_start(
                code,
                bridge_if.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                &mut handle,
                &mut max_packet,
            )
        };
        if status != VMNET_SUCCESS {
            // Without root vmnet says no more than that it failed
            if !nix::unistd::geteuid().is_root() {
                bail!(
                    "Failed to start the vmnet interface ({}): vmnet needs Snow to run as root \
                     (sudo); socket_vmnet needs no root in Snow",
                    vmnet_error(status)
                );
            }
            bail!(
                "Failed to start the vmnet interface: {}",
                vmnet_error(status)
            );
        }
        log::info!("vmnet interface started, frames up to {max_packet} bytes");
        let interface = Arc::new(Interface(handle));
        self.start_link_threads(
            "vmnet",
            VmnetReceiver(interface.clone()),
            VmnetSender(interface),
            sink,
        )
    }
}

/// The host interfaces vmnet can bridge onto
pub fn vmnet_bridge_interfaces() -> Vec<String> {
    let mut buf = vec![0u8; 4096];
    let n = unsafe { snow_vmnet_bridge_interfaces(buf.as_mut_ptr().cast(), buf.len()) };
    String::from_utf8_lossy(&buf[..n.min(buf.len())])
        .lines()
        .map(str::to_string)
        .collect()
}
