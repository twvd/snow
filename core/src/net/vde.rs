//! VDE (Virtual Distributed Ethernet) bridge (Unix: Linux, macOS, etc.)
//!
//! Connects an emulated Ethernet adapter to a VDE switch or module URL by loading
//! `libvdeplug` dynamically at runtime so Snow does not require `libvdeplug` headers at build time.

use super::tap::{BridgeStats, process_rx_frame};
use super::{EthRxSink, EthernetPort, PACKET_QUEUE_SIZE};

use anyhow::{Result, bail};

use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const LIBVDEPLUG_INTERFACE_VERSION: c_int = 1;

fn libvdeplug_candidates() -> Vec<CString> {
    #[cfg(target_os = "macos")]
    {
        const NAMES: &[&str] = &[
            "libvdeplug.3.dylib",
            "libvdeplug.2.dylib",
            "libvdeplug.dylib",
        ];
        let mut candidates = Vec::new();
        for name in NAMES {
            if let Ok(c) = CString::new(*name) {
                candidates.push(c);
            }
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(prefix) = std::env::var_os("HOMEBREW_PREFIX") {
            let prefix = PathBuf::from(prefix);
            dirs.push(prefix.join("lib"));
            dirs.push(prefix.join("opt/vde/lib"));
        }
        for dir in [
            "/opt/homebrew/lib",
            "/opt/homebrew/opt/vde/lib",
            "/usr/local/lib",
            "/usr/local/opt/vde/lib",
            "/opt/local/lib",
        ] {
            dirs.push(PathBuf::from(dir));
        }
        for dir in dirs {
            for name in NAMES {
                if let Ok(c) = CString::new(dir.join(name).to_string_lossy().as_bytes()) {
                    candidates.push(c);
                }
            }
        }
        candidates
    }
    #[cfg(not(target_os = "macos"))]
    {
        vec![
            c"libvdeplug.so.2".to_owned(),
            c"libvdeplug.so.3".to_owned(),
            c"libvdeplug.so".to_owned(),
        ]
    }
}

/// Opaque handle returned by `vde_open_real`.
enum VdeConnRaw {}

type VdeOpenRealFn = unsafe extern "C" fn(
    vde_url: *mut c_char,
    descr: *mut c_char,
    interface_version: c_int,
    open_args: *mut c_void,
) -> *mut VdeConnRaw;
type VdeRecvFn = unsafe extern "C" fn(
    conn: *mut VdeConnRaw,
    buf: *mut c_void,
    len: usize,
    flags: c_int,
) -> isize;
type VdeSendFn = unsafe extern "C" fn(
    conn: *mut VdeConnRaw,
    buf: *const c_void,
    len: usize,
    flags: c_int,
) -> isize;
type VdeFdFn = unsafe extern "C" fn(conn: *mut VdeConnRaw) -> c_int;
type VdeCloseFn = unsafe extern "C" fn(conn: *mut VdeConnRaw) -> c_int;

struct LibVdePlug {
    vde_open_real: VdeOpenRealFn,
    vde_recv: VdeRecvFn,
    vde_send: VdeSendFn,
    vde_datafd: VdeFdFn,
    vde_ctlfd: VdeFdFn,
    vde_close: VdeCloseFn,
}

impl LibVdePlug {
    fn get() -> Result<&'static Self> {
        static LIB: OnceLock<Result<LibVdePlug, String>> = OnceLock::new();
        LIB.get_or_init(|| Self::load().map_err(|e| e.to_string()))
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn load() -> Result<Self> {
        let mut last_err = None;
        let mut handle = ptr::null_mut();

        let candidates = libvdeplug_candidates();
        for candidate in &candidates {
            let h = unsafe { libc::dlopen(candidate.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
            if !h.is_null() {
                handle = h;
                break;
            }
            last_err = Some(format!(
                "{}: {}",
                candidate.to_string_lossy(),
                dlerror_string()
            ));
        }

        if handle.is_null() {
            #[cfg(target_os = "macos")]
            let hint = "brew install vde";
            #[cfg(not(target_os = "macos"))]
            let hint = "install libvdeplug2/vdeplug";
            bail!(
                "Could not load libvdeplug ({hint}): {}",
                last_err.unwrap_or_else(|| "unknown error".to_string())
            );
        }

        unsafe {
            let vde_open_real: VdeOpenRealFn = load_symbol(handle, c"vde_open_real")?;
            let vde_recv: VdeRecvFn = load_symbol(handle, c"vde_recv")?;
            let vde_send: VdeSendFn = load_symbol(handle, c"vde_send")?;
            let vde_datafd: VdeFdFn = load_symbol(handle, c"vde_datafd")?;
            let vde_ctlfd: VdeFdFn = load_symbol(handle, c"vde_ctlfd")?;
            let vde_close: VdeCloseFn = load_symbol(handle, c"vde_close")?;

            Ok(Self {
                vde_open_real,
                vde_recv,
                vde_send,
                vde_datafd,
                vde_ctlfd,
                vde_close,
            })
        }
    }
}

fn dlerror_string() -> String {
    let err = unsafe { libc::dlerror() };
    if err.is_null() {
        "unknown dlopen/dlsym error".to_string()
    } else {
        unsafe { CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned()
    }
}

unsafe fn load_symbol<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T> {
    let sym = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if sym.is_null() {
        bail!(
            "Missing symbol '{}' in libvdeplug: {}",
            name.to_string_lossy(),
            dlerror_string()
        );
    }
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    Ok(unsafe { std::mem::transmute_copy(&sym) })
}

struct VdeConn {
    lib: &'static LibVdePlug,
    raw: *mut VdeConnRaw,
}

// `VDECONN` is guarded by a `Mutex` when shared between the RX and TX threads.
unsafe impl Send for VdeConn {}

fn vde2_fallback_path(vde_url: &str) -> Option<&str> {
    vde_url.strip_prefix("vde://")
}

impl VdeConn {
    fn open_once(lib: &'static LibVdePlug, vde_url: &str, descr: &str) -> Result<Self> {
        // `vde_open_real` accepts mutable C strings and may modify them in place.
        let mut url_buf = CString::new(vde_url)
            .map_err(|_| anyhow::anyhow!("VDE URL contains a NUL byte"))?
            .into_bytes_with_nul();
        let mut descr_buf = CString::new(descr)
            .map_err(|_| anyhow::anyhow!("VDE description contains a NUL byte"))?
            .into_bytes_with_nul();
        let raw = unsafe {
            (lib.vde_open_real)(
                url_buf.as_mut_ptr().cast::<c_char>(),
                descr_buf.as_mut_ptr().cast::<c_char>(),
                LIBVDEPLUG_INTERFACE_VERSION,
                // Pass NULL per libvdeplug(3); vdeplug4 rejects a non-NULL zeroed struct.
                ptr::null_mut(),
            )
        };
        if raw.is_null() {
            let err = io::Error::last_os_error();
            let target = if vde_url.is_empty() {
                "(default switch)"
            } else {
                vde_url
            };
            bail!("Failed to open VDE connection '{}': {}", target, err);
        }

        let conn = Self { lib, raw };
        if conn.data_fd() < 0 {
            bail!("VDE connection '{}' returned an invalid data fd", vde_url);
        }
        Ok(conn)
    }

    fn open(vde_url: &str, descr: &str) -> Result<Self> {
        let lib = LibVdePlug::get()?;
        match Self::open_once(lib, vde_url, descr) {
            Ok(conn) => Ok(conn),
            // VDE 2's libvdeplug (e.g. Homebrew on macOS) expects plain socket paths rather than
            // `vde://` URLs, so retry with the stripped path.
            Err(first_err) => {
                if let Some(path) = vde2_fallback_path(vde_url) {
                    Self::open_once(lib, path, descr).map_err(|_| first_err)
                } else {
                    Err(first_err)
                }
            }
        }
    }

    fn data_fd(&self) -> c_int {
        unsafe { (self.lib.vde_datafd)(self.raw) }
    }

    fn ctl_fd(&self) -> c_int {
        unsafe { (self.lib.vde_ctlfd)(self.raw) }
    }

    fn recv(&mut self, buf: &mut [u8], flags: c_int) -> io::Result<usize> {
        let n = unsafe { (self.lib.vde_recv)(self.raw, buf.as_mut_ptr().cast(), buf.len(), flags) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    fn send(&mut self, buf: &[u8], flags: c_int) -> io::Result<usize> {
        let n = unsafe { (self.lib.vde_send)(self.raw, buf.as_ptr().cast(), buf.len(), flags) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }
}

impl Drop for VdeConn {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                (self.lib.vde_close)(self.raw);
            }
        }
    }
}

fn is_vde_switch_dir(dir: &Path) -> bool {
    let ctl = dir.join("ctl");
    fs::metadata(ctl).is_ok_and(|meta| meta.file_type().is_socket())
}

fn discover_vde_switches_in(roots: &[&Path], extra_candidates: &[PathBuf]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();

    let mut try_add = |path: &Path| {
        if !is_vde_switch_dir(path) {
            return;
        }
        let Ok(canon) = fs::canonicalize(path) else {
            return;
        };
        if seen.insert(canon) {
            result.push(path.to_string_lossy().into_owned());
        }
    };

    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            try_add(&path);
        }
    }

    for candidate in extra_candidates {
        try_add(candidate);
    }

    result.sort();
    result
}

/// Discovers running local `vde_switch` control socket directories in standard locations.
pub fn discover_vde_switches() -> Vec<String> {
    let temp_dir = std::env::temp_dir();
    let roots = [
        Path::new("/run"),
        Path::new("/var/run"),
        Path::new("/run/vde2"),
        Path::new("/var/run/vde2"),
        Path::new("/tmp"),
        temp_dir.as_path(),
    ];
    let mut extra = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        extra.push(PathBuf::from(home).join(".vde2/default.switch"));
    }
    discover_vde_switches_in(&roots, &extra)
}

impl EthernetPort {
    pub(super) fn start_vde_bridge(
        &mut self,
        vde_url: &str,
        sink: Arc<dyn EthRxSink>,
    ) -> Result<()> {
        let descr = format!(
            "snow {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.mac[0], self.mac[1], self.mac[2], self.mac[3], self.mac[4], self.mac[5]
        );
        let target = if vde_url.is_empty() {
            "(default switch)"
        } else {
            vde_url
        };
        log::info!("Opening VDE connection '{}'", target);

        let conn = VdeConn::open(vde_url, &descr)?;
        let data_fd = conn.data_fd();
        let ctl_fd = conn.ctl_fd();
        let conn = Arc::new(Mutex::new(conn));

        log::info!("VDE connection '{}' opened successfully", target);

        // This creates a new bool, rather than flipping a possibly still used one back to false.
        self.tap_stop = Arc::new(AtomicBool::new(false));

        let vde_stats = Arc::new(BridgeStats::default());
        self.tap_stats = Some(vde_stats.clone());

        let (emulator_tx, bridge_rx) = crossbeam_channel::bounded(PACKET_QUEUE_SIZE);
        self.tx = Some(emulator_tx);

        let rx_stop = self.tap_stop.clone();
        let tx_stop = self.tap_stop.clone();
        let rx_conn = conn.clone();
        let tx_conn = conn;
        let tx_stats = vde_stats.clone();
        let rx_stats = vde_stats;
        let t_mac = self.mac;

        // VDE RX -> Emulator RX
        let rx_thread = std::thread::spawn(move || {
            use nix::errno::Errno;
            use nix::poll;
            use std::os::fd::BorrowedFd;

            // `rx_conn` stays alive for the duration of this thread, keeping both fds valid.
            let data_borrowed = unsafe { BorrowedFd::borrow_raw(data_fd) };
            let ctl_borrowed = (ctl_fd >= 0).then(|| unsafe { BorrowedFd::borrow_raw(ctl_fd) });
            let mut buffer = vec![0u8; 65536];

            loop {
                if rx_stop.load(Ordering::Relaxed) {
                    log::info!("VDE bridge terminated (stopped)");
                    return;
                }

                let mut pfds = [
                    poll::PollFd::new(data_borrowed, poll::PollFlags::POLLIN),
                    poll::PollFd::new(
                        ctl_borrowed.unwrap_or(data_borrowed),
                        poll::PollFlags::POLLIN,
                    ),
                ];
                let nfds = if ctl_borrowed.is_some() { 2 } else { 1 };

                match poll::poll(&mut pfds[..nfds], 100_u16) {
                    Ok(0) | Err(Errno::EAGAIN) | Err(Errno::EINTR) => {}
                    Ok(_) => {
                        if ctl_borrowed.is_some() {
                            let ctl_revents = pfds[1].revents().unwrap_or(poll::PollFlags::empty());
                            if ctl_revents.intersects(
                                poll::PollFlags::POLLHUP
                                    | poll::PollFlags::POLLERR
                                    | poll::PollFlags::POLLNVAL,
                            ) {
                                log::info!("VDE bridge terminated (control socket closed)");
                                rx_stop.store(true, Ordering::Release);
                                return;
                            }
                            if ctl_revents.contains(poll::PollFlags::POLLIN) {
                                let mut byte = [0u8; 1];
                                let n = unsafe {
                                    libc::read(ctl_fd, byte.as_mut_ptr().cast(), byte.len())
                                };
                                if n == 0 {
                                    log::info!("VDE bridge terminated (control socket EOF)");
                                    rx_stop.store(true, Ordering::Release);
                                    return;
                                }
                                if n < 0 {
                                    let err = io::Error::last_os_error();
                                    if !matches!(
                                        err.kind(),
                                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                                    ) {
                                        log::info!(
                                            "VDE bridge terminated (control socket error: {})",
                                            err
                                        );
                                        rx_stop.store(true, Ordering::Release);
                                        return;
                                    }
                                }
                            }
                        }

                        let data_revents = pfds[0].revents().unwrap_or(poll::PollFlags::empty());
                        if data_revents.contains(poll::PollFlags::POLLIN) {
                            let recv_res = {
                                let mut guard = rx_conn.lock().unwrap();
                                guard.recv(&mut buffer, libc::MSG_DONTWAIT)
                            };
                            match recv_res {
                                Ok(0) => {
                                    log::info!("VDE bridge terminated (switch closed connection)");
                                    rx_stop.store(true, Ordering::Release);
                                    return;
                                }
                                // Per libvdeplug(3), return value 1 means a packet was received
                                // and must be dropped silently.
                                Ok(1) => {}
                                Ok(size) => {
                                    process_rx_frame(&buffer[..size], t_mac, &rx_stats, &sink);
                                }
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                                    ) => {}
                                Err(e) => {
                                    log::info!("VDE bridge terminated (read error: {})", e);
                                    rx_stop.store(true, Ordering::Release);
                                    return;
                                }
                            }
                        } else if data_revents.intersects(
                            poll::PollFlags::POLLHUP
                                | poll::PollFlags::POLLERR
                                | poll::PollFlags::POLLNVAL,
                        ) {
                            log::info!("VDE bridge terminated (data socket closed)");
                            rx_stop.store(true, Ordering::Release);
                            return;
                        }
                    }
                    Err(e) => {
                        log::error!("VDE bridge poll() error: {:?}", e);
                        rx_stop.store(true, Ordering::Release);
                        return;
                    }
                }
            }
        });

        // Emulator TX -> VDE TX
        let tx_thread = std::thread::spawn(move || {
            use crossbeam_channel::RecvTimeoutError;

            loop {
                match bridge_rx.recv_timeout(std::time::Duration::from_millis(100)) {
                    Ok(packet) => {
                        tx_stats.tx_total.fetch_add(1, Ordering::Relaxed);
                        tx_stats
                            .tx_total_bytes
                            .fetch_add(packet.len(), Ordering::Relaxed);
                        let send_res = {
                            let mut guard = tx_conn.lock().unwrap();
                            guard.send(&packet, 0)
                        };
                        if let Err(e) = send_res {
                            log::info!("VDE bridge terminated (write error: {})", e);
                            tx_stop.store(true, Ordering::Release);
                            return;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(e) => {
                        log::info!("VDE bridge terminated (bridge_rx closed: {})", e);
                        tx_stop.store(true, Ordering::Release);
                        return;
                    }
                }

                if tx_stop.load(Ordering::Relaxed) {
                    log::info!("VDE bridge terminated (stopped)");
                    return;
                }
            }
        });

        self.tap_threads = vec![rx_thread, tx_thread];
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debuggable::DebuggablePropertyValue;
    use crate::devices::EthernetLinkType;
    use crate::net::{EthRxPush, EthRxQueue};
    use std::os::unix::net::UnixListener;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "{}_{}_{}",
                prefix,
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct VdeSwitchGuard {
        child: Child,
        sock_dir: PathBuf,
    }

    impl VdeSwitchGuard {
        fn start(sock_dir: PathBuf) -> Option<Self> {
            let child = Command::new("vde_switch")
                .arg("-sock")
                .arg(&sock_dir)
                // Keep stdin open so foreground vde_switch does not exit immediately on EOF.
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;

            let mut guard = Self { child, sock_dir };
            let ctl = guard.sock_dir.join("ctl");
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if fs::metadata(&ctl).is_ok_and(|m| m.file_type().is_socket()) {
                    return Some(guard);
                }
                if let Some(status) = guard.child.try_wait().unwrap() {
                    panic!("vde_switch exited early with status {status}");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("Timed out waiting for vde_switch ctl socket at {ctl:?}");
        }
    }

    impl Drop for VdeSwitchGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[derive(Default)]
    struct TakeAll(EthRxQueue<()>);

    impl EthRxSink for TakeAll {
        fn push_packet(&self, frame: Vec<u8>) -> EthRxPush {
            self.0.push(frame, ())
        }
    }

    fn wait_for_frame(sink: &TakeAll, description: &str) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((frame, ())) = sink.0.pop() {
                return frame;
            }
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for {description}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn make_frame(dst: [u8; 6], src: [u8; 6], payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0u8; (14 + payload.len()).max(60)];
        frame[0..6].copy_from_slice(&dst);
        frame[6..12].copy_from_slice(&src);
        frame[12..14].copy_from_slice(&[0x88, 0xB5]);
        frame[14..14 + payload.len()].copy_from_slice(payload);
        frame
    }

    fn vde_counter(port: &EthernetPort, name: &str) -> Option<u64> {
        let props = port.debug_properties();
        for prop in props {
            if prop.name() == "VDE bridge"
                && let DebuggablePropertyValue::Nested(children) = prop.value()
            {
                for child in children {
                    if child.name() == name
                        && let DebuggablePropertyValue::UnsignedDecimal(v) = child.value()
                    {
                        return Some(*v);
                    }
                }
            }
        }
        None
    }

    #[test]
    fn vde_link_type_serde_round_trip() {
        let link = EthernetLinkType::VdeBridge("vde:///tmp/vde.ctl".to_string());
        let json = serde_json::to_string(&link).unwrap();
        let decoded: EthernetLinkType = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, link);
    }

    #[test]
    fn libvdeplug_candidates_and_vde2_fallback() {
        let candidates = libvdeplug_candidates();
        assert!(!candidates.is_empty());
        #[cfg(not(target_os = "macos"))]
        assert!(candidates.contains(&c"libvdeplug.so.2".to_owned()));
        #[cfg(target_os = "macos")]
        assert!(candidates.contains(&c"libvdeplug.dylib".to_owned()));

        assert_eq!(
            vde2_fallback_path("vde:///tmp/vde.ctl"),
            Some("/tmp/vde.ctl")
        );
        assert_eq!(vde2_fallback_path("/tmp/vde.ctl"), None);
        assert_eq!(vde2_fallback_path("vxvde://239.0.0.1"), None);
    }

    #[test]
    fn discovers_vde_switch_dirs_and_deduplicates_symlinks() {
        let tmp = TempDir::new("snow_vde_discover");
        let root_a = tmp.path().join("root_a");
        let root_b = tmp.path().join("root_b");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        let switch_dir = root_a.join("test.ctl");
        fs::create_dir_all(&switch_dir).unwrap();
        let _listener = UnixListener::bind(switch_dir.join("ctl")).unwrap();

        // A non-socket file named `ctl` should be ignored.
        let fake_dir = root_a.join("fake.ctl");
        fs::create_dir_all(&fake_dir).unwrap();
        fs::write(fake_dir.join("ctl"), b"not a socket").unwrap();

        // Symlink to the same switch dir in another root should deduplicate.
        std::os::unix::fs::symlink(&switch_dir, root_b.join("alias.ctl")).unwrap();

        let found = discover_vde_switches_in(&[&root_a, &root_b], &[]);
        assert_eq!(found, vec![switch_dir.to_string_lossy().into_owned()]);
    }

    #[test]
    fn vde_bridge_passes_frames_between_two_ports() {
        let tmp = TempDir::new("snow_vde_e2e");
        let sock_dir = tmp.path().join("vde.ctl");
        let Some(_switch) = VdeSwitchGuard::start(sock_dir.clone()) else {
            eprintln!("Skipping VDE integration test: vde_switch not found in PATH");
            return;
        };

        let found = discover_vde_switches_in(&[tmp.path()], &[]);
        assert_eq!(found, vec![sock_dir.to_string_lossy().into_owned()]);

        let path_url = sock_dir.to_string_lossy().into_owned();
        let scheme_url = format!("vde://{path_url}");

        let mut a = EthernetPort::new([0x08, 0x00, 0x07, 0x11, 0x22, 0x33]);
        let mut b = EthernetPort::new([0x08, 0x00, 0x07, 0x44, 0x55, 0x66]);
        let a_sink = Arc::new(TakeAll::default());
        let b_sink = Arc::new(TakeAll::default());
        a.set_sink(a_sink.clone());
        b.set_sink(b_sink.clone());

        a.set_link(EthernetLinkType::VdeBridge(path_url)).unwrap();
        b.set_link(EthernetLinkType::VdeBridge(scheme_url)).unwrap();

        let f_ab = make_frame(b.mac(), a.mac(), b"hello-from-a");
        a.send(&f_ab);
        assert_eq!(wait_for_frame(&b_sink, "unicast a -> b"), f_ab);

        let f_ba = make_frame(a.mac(), b.mac(), b"hello-from-b");
        b.send(&f_ba);
        assert_eq!(wait_for_frame(&a_sink, "unicast b -> a"), f_ba);

        let f_bcast = make_frame([0xFF; 6], a.mac(), b"broadcast-from-a");
        a.send(&f_bcast);
        assert_eq!(wait_for_frame(&b_sink, "broadcast a -> b"), f_bcast);

        assert!(vde_counter(&a, "TX total (packets)").unwrap_or(0) >= 2);
        assert!(vde_counter(&a, "RX total (packets)").unwrap_or(0) >= 1);
        assert!(vde_counter(&b, "RX total (packets)").unwrap_or(0) >= 2);
        assert!(vde_counter(&b, "TX total (packets)").unwrap_or(0) >= 1);

        a.set_link(EthernetLinkType::Down).unwrap();
        assert_eq!(vde_counter(&a, "TX total (packets)"), None);

        assert!(
            a.set_link(EthernetLinkType::VdeBridge(
                "/nonexistent/snow_vde_missing.ctl".to_string()
            ))
            .is_err()
        );
        assert_eq!(a.link(), EthernetLinkType::Down);
    }
}
