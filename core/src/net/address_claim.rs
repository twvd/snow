//! The Ethernet addresses the Snows running on this computer use
//!
//! Copies of one workspace carry the same address, and two adapters with the same address on
//! one network get in each other's way: a DHCP server gives both the same IP address. Each Snow
//! holds a lock on a file of its own for every address it uses, in a folder every user of the
//! computer shares; the lock goes with the process when it ends.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::PathBuf;
use std::sync::Mutex;

/// The addresses this Snow holds, with their locked files
static HELD: Mutex<Vec<([u8; 6], File)>> = Mutex::new(Vec::new());

/// The folder of the lock files: on Unix /tmp, which a Snow run with sudo (for vmnet) shares
/// with the others, where each user has a temporary folder of their own
fn lock_dir() -> PathBuf {
    if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    }
}

fn lock_path(mac: [u8; 6]) -> PathBuf {
    lock_dir().join(format!(
        "snow-ethernet-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}.lock",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    ))
}

/// Takes `mac` for this Snow: false if another Snow on this computer uses it. An address this
/// Snow took already is its own. When the lock can't be made, the address counts as free.
pub fn claim(mac: [u8; 6]) -> bool {
    if HELD.lock().unwrap().iter().any(|(m, _)| *m == mac) {
        return true;
    }
    let path = lock_path(mac);
    // Another user's file can only be read, which is enough for the lock
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .or_else(|_| File::open(&path));
    let file = match file {
        Ok(file) => file,
        Err(e) => {
            log::warn!("Can't tell whether another Snow uses this Ethernet address: {e}");
            return true;
        }
    };
    match file.try_lock() {
        Ok(()) => {
            HELD.lock().unwrap().push((mac, file));
            true
        }
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(e)) => {
            log::warn!("Can't tell whether another Snow uses this Ethernet address: {e}");
            true
        }
    }
}

/// Gives up `mac`, which an adapter of this Snow no longer uses
pub fn release(mac: [u8; 6]) {
    HELD.lock().unwrap().retain(|(m, _)| *m != mac);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_another_snow_holds_is_taken() {
        // Addresses of their own, in the range no maker has
        let ours = [0x02, 0x53, 0x4e, 0x01, 0x00, std::process::id() as u8];
        let theirs = [0x02, 0x53, 0x4e, 0x02, 0x00, std::process::id() as u8];

        assert!(claim(ours));
        assert!(claim(ours), "an address of our own stays ours");

        // Another process's lock on the file
        let other = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path(theirs))
            .unwrap();
        other.lock().unwrap();
        assert!(!claim(theirs));
        other.unlock().unwrap();
        assert!(claim(theirs));

        release(ours);
        release(theirs);
        let _ = std::fs::remove_file(lock_path(ours));
        let _ = std::fs::remove_file(lock_path(theirs));
    }
}
