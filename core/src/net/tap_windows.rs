//! TAP interface bridge (Windows)
//!
//! Through the TAP-Windows driver (tap0901, as OpenVPN installs it): an adapter of it is a
//! network connection of its own in Windows, which can be bridged with the host's adapter or
//! shared. Its frames are read and written on its device, `\\.\Global\{GUID}.tap`, with
//! overlapped I/O, so that the receive thread can look at the stop signal.

use super::bridge::{LinkReceiver, LinkSender, STOP_POLL_INTERVAL};
use super::{EthRxSink, EthernetPort};

use anyhow::{Context, Result, anyhow};

use std::ffi::c_void;
use std::sync::Arc;

use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::core::{HSTRING, PCWSTR, PWSTR};

/// The network adapters' class, in the registry
const ADAPTER_CLASS: &str =
    r"SYSTEM\CurrentControlSet\Control\Class\{4D36E972-E325-11CE-BFC1-08002BE10318}";
/// The network connections, by the adapters' GUIDs, with their names
const CONNECTIONS: &str =
    r"SYSTEM\CurrentControlSet\Control\Network\{4D36E972-E325-11CE-BFC1-08002BE10318}";
/// The TAP-Windows driver's component IDs
const TAP_COMPONENTS: [&str; 2] = ["tap0901", "root\\tap0901"];

/// TAP_WIN_IOCTL_SET_MEDIA_STATUS: CTL_CODE(FILE_DEVICE_UNKNOWN, 6, METHOD_BUFFERED,
/// FILE_ANY_ACCESS). The adapter shows as connected while the status is 1.
const TAP_WIN_IOCTL_SET_MEDIA_STATUS: u32 = (0x22 << 16) | (6 << 2);

/// A string value under HKEY_LOCAL_MACHINE\`key`
fn reg_string(key: &str, value: &str) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(key),
            &HSTRING::from(value),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            Some(&mut size),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let len = (size as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..len]);
    Some(s.trim_end_matches('\0').to_string())
}

/// The subkeys of HKEY_LOCAL_MACHINE\`key`
fn reg_subkeys(key: &str) -> Vec<String> {
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(key),
            None,
            KEY_READ,
            &mut hkey,
        )
    };
    if err != ERROR_SUCCESS {
        return vec![];
    }
    let mut keys = vec![];
    for index in 0.. {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        let err = unsafe {
            RegEnumKeyExW(
                hkey,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if err != ERROR_SUCCESS {
            break;
        }
        keys.push(String::from_utf16_lossy(&name[..len as usize]));
    }
    let _ = unsafe { RegCloseKey(hkey) };
    keys
}

/// The TAP-Windows adapters: their connection names and GUIDs
fn tap_adapters() -> Vec<(String, String)> {
    let mut adapters = vec![];
    for sub in reg_subkeys(ADAPTER_CLASS) {
        let key = format!(r"{ADAPTER_CLASS}\{sub}");
        let Some(component) = reg_string(&key, "ComponentId") else {
            continue;
        };
        if !TAP_COMPONENTS.contains(&component.to_ascii_lowercase().as_str()) {
            continue;
        }
        let Some(guid) = reg_string(&key, "NetCfgInstanceId") else {
            continue;
        };
        let name = reg_string(&format!(r"{CONNECTIONS}\{guid}\Connection"), "Name")
            .unwrap_or_else(|| guid.clone());
        adapters.push((name, guid));
    }
    adapters.sort();
    adapters
}

/// The TAP-Windows adapters Snow offers, by their connection names
pub fn tap_devices() -> Vec<String> {
    tap_adapters().into_iter().map(|(name, _)| name).collect()
}

/// A handle, closed when the last of its users lets it go
struct Handle(HANDLE);

// The device and events are used from the link's threads, each its own I/O
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The TAP device, open
struct Device {
    handle: Handle,
}

impl Device {
    /// Sets the adapter's media status: connected or not
    fn set_media_status(&self, connected: bool) -> Result<()> {
        let status: u32 = connected.into();
        let mut io = Overlapped::new()?;
        let mut returned = 0u32;
        let r = unsafe {
            DeviceIoControl(
                self.handle.0,
                TAP_WIN_IOCTL_SET_MEDIA_STATUS,
                Some(std::ptr::from_ref(&status).cast::<c_void>()),
                4,
                Some(std::ptr::from_mut(&mut returned).cast::<c_void>()),
                4,
                None,
                Some(io.ov.as_mut()),
            )
        };
        match r {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                io.wait(&self.handle)?;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.set_media_status(false);
    }
}

/// An overlapped operation's state, with its event. Boxed: the driver writes it until the
/// operation is done or cancelled.
struct Overlapped {
    ov: Box<OVERLAPPED>,
    event: Handle,
}

// The OVERLAPPED's pointers are the event handle and the driver's own: each belongs to one
// operation, of one thread at a time
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for Overlapped {}

impl Overlapped {
    fn new() -> Result<Self> {
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }?;
        let mut ov = Box::<OVERLAPPED>::default();
        ov.hEvent = event;
        Ok(Self {
            ov,
            event: Handle(event),
        })
    }

    /// Waits for the operation to be done: the bytes it moved
    fn wait(&mut self, device: &Handle) -> std::io::Result<usize> {
        let mut n = 0u32;
        unsafe { GetOverlappedResult(device.0, self.ov.as_ref(), &mut n, true) }?;
        Ok(n as usize)
    }
}

/// The device's frames, as they come. A read stays pending across calls until a frame comes.
struct TapReceiver {
    device: Arc<Device>,
    io: Overlapped,
    buf: Box<[u8]>,
    pending: bool,
}

impl TapReceiver {
    /// The frame a read brought, into `out`
    fn take(&self, n: usize, out: &mut [u8]) -> Option<usize> {
        let n = n.min(out.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        Some(n)
    }
}

impl LinkReceiver for TapReceiver {
    fn recv(&mut self, out: &mut [u8]) -> std::io::Result<Option<usize>> {
        let handle = &self.device.handle;
        if !self.pending {
            unsafe { ResetEvent(self.io.event.0) }?;
            match unsafe {
                ReadFile(
                    handle.0,
                    Some(&mut self.buf),
                    None,
                    Some(self.io.ov.as_mut()),
                )
            } {
                Ok(()) => {
                    let n = self.io.wait(handle)?;
                    return Ok(self.take(n, out));
                }
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => self.pending = true,
                Err(e) => return Err(e.into()),
            }
        }
        let timeout = STOP_POLL_INTERVAL.as_millis() as u32;
        match unsafe { WaitForSingleObject(self.io.event.0, timeout) } {
            WAIT_OBJECT_0 => {
                self.pending = false;
                let n = self.io.wait(handle)?;
                Ok(self.take(n, out))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}

impl Drop for TapReceiver {
    fn drop(&mut self) {
        // The driver must be done with the buffer and the OVERLAPPED before they go
        if self.pending {
            let handle = &self.device.handle;
            let _ = unsafe { CancelIoEx(handle.0, Some(self.io.ov.as_ref())) };
            let _ = self.io.wait(handle);
        }
    }
}

/// Frames to the device
struct TapSender {
    device: Arc<Device>,
    io: Overlapped,
}

impl LinkSender for TapSender {
    fn send(&mut self, frame: &[u8]) -> std::io::Result<()> {
        let handle = &self.device.handle;
        unsafe { ResetEvent(self.io.event.0) }?;
        match unsafe { WriteFile(handle.0, Some(frame), None, Some(self.io.ov.as_mut())) } {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
            Err(e) => return Err(e.into()),
        }
        self.io.wait(handle)?;
        Ok(())
    }
}

impl EthernetPort {
    pub(super) fn start_tap_bridge(&mut self, name: &str, sink: Arc<dyn EthRxSink>) -> Result<()> {
        let (_, guid) = tap_adapters()
            .into_iter()
            .find(|(n, g)| n == name || g == name)
            .ok_or_else(|| anyhow!("No TAP-Windows adapter named '{name}'"))?;
        let path = format!(r"\\.\Global\{guid}.tap");
        log::info!("Opening TAP device '{name}' ({path})");
        let handle = unsafe {
            CreateFileW(
                &HSTRING::from(path.as_str()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_SYSTEM | FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .with_context(|| format!("Failed to open TAP device '{name}' (in use?)"))?;
        let device = Arc::new(Device {
            handle: Handle(handle),
        });
        device
            .set_media_status(true)
            .with_context(|| format!("Failed to connect TAP device '{name}'"))?;
        log::info!("TAP device '{name}' opened successfully");

        let receiver = TapReceiver {
            device: device.clone(),
            io: Overlapped::new()?,
            buf: vec![0u8; 65536].into_boxed_slice(),
            pending: false,
        };
        let sender = TapSender {
            device,
            io: Overlapped::new()?,
        };
        self.start_link_threads("Tap bridge", receiver, sender, sink)
    }
}
