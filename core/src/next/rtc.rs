//! MC68HC68T1 real-time clock with 32 bytes of NVRAM, bit-banged through SCR2 bits 10:8

use std::path::{Path, PathBuf};

use chrono::{Datelike, Local, NaiveDateTime, Timelike};
use log::*;
use serde::{Deserialize, Serialize};

/// Known-good NVRAM: boot "sd", power-on test off, 2 x 16 MB page mode
pub const DEFAULT_NVRAM: [u8; 32] = [
    0x94, 0x0F, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2D, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x73, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xB8, 0x5E,
];

/// NVRAM bytes 18-29: the boot command, NUL-padded
const BOOT_COMMAND: std::ops::Range<usize> = 18..30;
/// NVRAM bytes 30-31: the checksum, big-endian
const CHECKSUM: usize = 30;

/// The device the ROM boots at power on, which the NVRAM boot command names
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, strum::EnumIter)]
pub enum NextBootDevice {
    ScsiDisk,
    Floppy,
    Network,
    /// An empty boot command: the ROM stops at the `NeXT>` prompt
    Monitor,
}

impl NextBootDevice {
    pub fn name(self) -> &'static str {
        match self {
            Self::ScsiDisk => "SCSI disk",
            Self::Floppy => "Floppy",
            Self::Network => "Network",
            Self::Monitor => "ROM monitor",
        }
    }

    fn command(self) -> &'static [u8] {
        match self {
            Self::ScsiDisk => b"sd",
            Self::Floppy => b"fd",
            Self::Network => b"en",
            Self::Monitor => b"",
        }
    }
}

/// The checksum the ROM expects in bytes 30-31: the inverted end-around-carry sum of the 15
/// big-endian words before it
fn checksum(nvram: &[u8; 32]) -> u16 {
    let mut sum = 0u32;
    for word in nvram[..CHECKSUM].chunks(2) {
        sum += u32::from(u16::from_be_bytes([word[0], word[1]]));
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

pub const SCR2_RTDATA: u32 = 1 << 10;
pub const SCR2_RTCLK: u32 = 1 << 9;
pub const SCR2_RTCE: u32 = 1 << 8;

#[derive(Serialize, Deserialize)]
pub struct Rtc {
    pub nvram: [u8; 32],
    #[serde(skip)]
    path: Option<PathBuf>,
    /// The boot device chosen in the machine settings, written over the NVRAM's at power on.
    /// None: the NVRAM's own.
    boot_device: Option<NextBootDevice>,
    ce: bool,
    sck: bool,
    nbits: u32,
    addr: u8,
    wdata: u8,
    rdata: u8,
    out_enable: bool,
    out: bool,
    status: u8,
    clock_ctl: u8,
    int_ctl: u8,
    /// The guest's time when `emu_seconds` was 0, in seconds since 1970. Taken from the host at
    /// power on; the clock then runs in emulated time, so that runs are repeatable.
    base: i64,
    /// Emulated seconds elapsed, which make the seconds register move in emulated time
    pub emu_seconds: u64,
    /// Frozen time for one CE cycle
    snapshot: [u8; 7],
    pub power_off: bool,
}

fn bcd(v: u32) -> u8 {
    (((v / 10) << 4) | (v % 10)) as u8
}

fn from_bcd(v: u8) -> u32 {
    u32::from(v >> 4) * 10 + u32::from(v & 0xF)
}

impl Rtc {
    pub fn new(boot_device: Option<NextBootDevice>) -> Self {
        let mut rtc = Self {
            nvram: DEFAULT_NVRAM,
            path: None,
            boot_device,
            ce: false,
            sck: false,
            nbits: 0,
            addr: 0,
            wdata: 0,
            rdata: 0,
            out_enable: false,
            out: true,
            status: 0,
            clock_ctl: 0xB0,
            int_ctl: 0,
            base: Local::now().naive_local().and_utc().timestamp(),
            emu_seconds: 0,
            snapshot: [0; 7],
            power_off: false,
        };
        rtc.apply_boot_device();
        rtc
    }

    /// Writes the chosen boot device into the boot command, as the monitor's configuration
    /// would. Returns whether the NVRAM changed.
    fn apply_boot_device(&mut self) -> bool {
        let Some(device) = self.boot_device else {
            return false;
        };
        let old = self.nvram;
        let mut command = [0u8; 12];
        command[..device.command().len()].copy_from_slice(device.command());
        self.nvram[BOOT_COMMAND].copy_from_slice(&command);
        let sum = checksum(&self.nvram);
        self.nvram[CHECKSUM..].copy_from_slice(&sum.to_be_bytes());
        self.nvram != old
    }

    pub fn load_pram(&mut self, path: &Path) {
        match std::fs::read(path) {
            Ok(data) if data.len() == 32 => {
                self.nvram.copy_from_slice(&data);
                info!("NeXT NVRAM loaded from {}", path.display());
                if self.apply_boot_device() {
                    let _ = std::fs::write(path, self.nvram);
                }
            }
            Ok(data) if !data.is_empty() => {
                // Some other file, like the PRAM of a Mac: leave it alone
                error!(
                    "NeXT NVRAM: {} is not 32 bytes, NVRAM changes won't be saved",
                    path.display()
                );
                return;
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                error!("NeXT NVRAM: cannot read {}: {}", path.display(), e);
                return;
            }
            _ => {
                info!("NeXT NVRAM: new file {}", path.display());
                let _ = std::fs::write(path, self.nvram);
            }
        }
        self.path = Some(path.to_path_buf());
    }

    pub fn set_datetime(&mut self, dt: NaiveDateTime) {
        self.base = dt.and_utc().timestamp() - self.emu_seconds as i64;
    }

    fn now(&self) -> NaiveDateTime {
        // Emulated seconds drive the clock so that the ROM's tick test sees it move
        chrono::DateTime::from_timestamp(self.base + self.emu_seconds as i64, 0)
            .unwrap_or_default()
            .naive_utc()
    }

    fn take_snapshot(&mut self) {
        let t = self.now();
        // Plain BCD year: the NeXTSTEP 3.3 kernel rejects tens digits past 9
        let y = (t.year() % 100) as u32;
        self.snapshot = [
            bcd(t.second()),
            bcd(t.minute()),
            bcd(t.hour()),
            t.weekday().number_from_sunday() as u8,
            bcd(t.day()),
            bcd(t.month()),
            (((y / 10) << 4) | (y % 10)) as u8,
        ];
    }

    fn read_reg(&mut self, addr: u8) -> u8 {
        match addr {
            0x00..=0x1F => self.nvram[addr as usize],
            0x20..=0x26 => self.snapshot[(addr - 0x20) as usize],
            0x30 => {
                let s = self.status;
                self.status &= 0x04;
                s
            }
            0x31 => self.clock_ctl,
            0x32 => self.int_ctl,
            _ => 0,
        }
    }

    fn write_reg(&mut self, addr: u8, val: u8) {
        match addr {
            0x00..=0x1F => {
                self.nvram[addr as usize] = val;
                if let Some(p) = &self.path {
                    let _ = std::fs::write(p, self.nvram);
                }
            }
            0x20..=0x26 => {
                self.snapshot[(addr - 0x20) as usize] = val;
                let s = &self.snapshot;
                // Two digits: 70 to 99 are in the 1900s, 00 to 69 in the 2000s
                let y = (s[6] >> 4) as i32 * 10 + (s[6] & 0xF) as i32;
                let y = if y < 70 { 2000 + y } else { 1900 + y };
                if let Some(dt) = chrono::NaiveDate::from_ymd_opt(y, from_bcd(s[5]), from_bcd(s[4]))
                    .and_then(|d| {
                        d.and_hms_opt(from_bcd(s[2] & 0x3F), from_bcd(s[1]), from_bcd(s[0]))
                    })
                {
                    self.set_datetime(dt);
                }
            }
            0x31 => self.clock_ctl = val,
            0x32 => {
                self.int_ctl = val;
                if val & 0x40 != 0 {
                    info!("NeXT RTC: power off");
                    self.power_off = true;
                }
            }
            _ => (),
        }
    }

    /// The RTC bits of an SCR2 write
    pub fn write_scr2(&mut self, scr2: u32) {
        let ce = scr2 & SCR2_RTCE != 0;
        let sck = scr2 & SCR2_RTCLK != 0;
        let data = scr2 & SCR2_RTDATA != 0;
        if ce && !self.ce {
            self.nbits = 0;
            self.out_enable = false;
            self.take_snapshot();
        } else if !ce {
            self.nbits = 0;
            self.out_enable = false;
        }
        if ce && self.ce {
            if !sck && self.sck {
                // Falling edge: latch
                if self.nbits < 8 {
                    self.addr = (self.addr << 1) | u8::from(data);
                    self.nbits += 1;
                    if self.nbits == 8 && self.addr & 0x80 == 0 {
                        self.rdata = self.read_reg(self.addr & 0x3F);
                        trace!(target: "nextrtc", "read {:02X} = {:02X}", self.addr, self.rdata);
                        self.out_enable = true;
                        self.out = self.rdata & 0x80 != 0;
                    }
                } else if self.addr & 0x80 != 0 {
                    self.wdata = (self.wdata << 1) | u8::from(data);
                    self.nbits += 1;
                    if self.nbits == 16 {
                        trace!(target: "nextrtc", "write {:02X} = {:02X}", self.addr, self.wdata);
                        self.write_reg(self.addr & 0x3F, self.wdata);
                        self.addr = (self.addr & 0xE0) | ((self.addr + 1) & 0x1F);
                        self.nbits = 8;
                    }
                } else {
                    self.nbits += 1;
                    if self.nbits == 16 {
                        self.addr = (self.addr & 0xE0) | ((self.addr + 1) & 0x1F);
                        self.rdata = self.read_reg(self.addr & 0x3F);
                        self.nbits = 8;
                    }
                }
            } else if sck && !self.sck && self.nbits >= 8 && self.addr & 0x80 == 0 {
                // Rising edge: shift the next bit out
                self.out = (self.rdata << (self.nbits - 8)) & 0x80 != 0;
            }
        }
        self.ce = ce;
        self.sck = sck;
    }

    /// Level of bit 10 on an SCR2 read
    pub fn data_out(&self) -> bool {
        if self.out_enable { self.out } else { true }
    }
}

impl Default for Rtc {
    fn default() -> Self {
        Self::new(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_nvram_checksum() {
        assert_eq!(
            checksum(&DEFAULT_NVRAM).to_be_bytes(),
            DEFAULT_NVRAM[30..32]
        );
    }

    #[test]
    fn a_file_of_another_size_is_left_alone() {
        let path = std::env::temp_dir().join(format!("snow-nvram-{}", std::process::id()));
        let mac_pram = [0xA5; 256];
        std::fs::write(&path, mac_pram).unwrap();
        let mut rtc = Rtc::default();
        rtc.load_pram(&path);
        rtc.write_reg(0, 0x12);
        assert_eq!(std::fs::read(&path).unwrap(), mac_pram);

        // No file yet: the NVRAM goes there, and follows its changes
        std::fs::remove_file(&path).unwrap();
        rtc.load_pram(&path);
        rtc.write_reg(1, 0x34);
        let saved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(saved, rtc.nvram);
        assert_eq!(saved[..2], [0x12, 0x34]);
    }

    #[test]
    fn the_guest_sets_the_date() {
        for (year, century) in [(0x26, 2000), (0x99, 1900)] {
            let mut rtc = Rtc::default();
            rtc.take_snapshot();
            // Seconds to hours, the day of the week, then the 1st of January
            for (reg, val) in [0x00, 0x30, 0x12, 1, 0x01, 0x01, year]
                .into_iter()
                .enumerate()
            {
                rtc.write_reg(0x20 + reg as u8, val);
            }
            let now = rtc.now();
            assert_eq!((now.month(), now.day(), now.hour()), (1, 1, 12));
            assert_eq!(now.year(), century + from_bcd(year) as i32);
        }
    }

    #[test]
    fn boot_device() {
        let rtc = Rtc::new(Some(NextBootDevice::Floppy));
        assert_eq!(rtc.nvram[18..21], *b"fd\0");
        assert_eq!(checksum(&rtc.nvram).to_be_bytes(), rtc.nvram[30..32]);
        let rtc = Rtc::new(Some(NextBootDevice::Monitor));
        assert_eq!(rtc.nvram[18], 0);
        assert_eq!(Rtc::new(None).nvram, DEFAULT_NVRAM);
    }
}
