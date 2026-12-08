//! A parallel port connector of the Lisa, with the drive plugged in it
//!
//! The built-in port and each connector of a Parallel Interface Card are one each. The VIAs
//! behind a connector differ: the built-in port has its lines on the parallel port VIA and the
//! keyboard VIA, a card has a VIA per connector. Their code reads and drives the lines through
//! this.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use super::profile_sim::ParallelDevice;
use crate::devices::{BusOps, DeviceOps, MadeDevice};
use crate::tickable::Ticks;
use crate::types::Byte;

/// The id of a connector's one slot
pub(crate) const SLOT_IDS: [&str; 1] = ["0"];

/// A parallel port connector, with the drive on it if there is one
#[derive(Serialize, Deserialize)]
pub struct ParallelPort {
    device: Option<Box<dyn ParallelDevice>>,
    /// CRES as the drive last saw it
    not_reset: bool,
    /// BSY as the VIA last saw it
    not_busy: bool,
}

impl ParallelPort {
    pub fn new() -> Self {
        Self {
            device: None,
            not_reset: true,
            not_busy: true,
        }
    }

    /// The CRES line, active low: the drive resets when it goes low
    pub fn set_not_reset(&mut self, not_reset: bool) {
        if !not_reset
            && self.not_reset
            && let Some(device) = &mut self.device
        {
            device.reset();
        }
        self.not_reset = not_reset;
    }

    /// The machine resets: so does the drive, and CRES is high again
    pub fn reset(&mut self) {
        if let Some(device) = &mut self.device {
            device.reset();
        }
        self.not_reset = true;
    }

    pub fn tick(&mut self, ticks: Ticks) {
        if let Some(device) = &mut self.device {
            device.tick(ticks);
        }
    }

    /// The host read a byte with the strobe
    pub fn strobe_read(&mut self) {
        if let Some(device) = &mut self.device {
            device.strobe_read();
        }
    }

    /// The host wrote a byte with the strobe
    pub fn strobe_write(&mut self, val: Byte) {
        if let Some(device) = &mut self.device {
            device.strobe_write(val);
        }
    }

    /// The CMD line, with what the host has on the data lines
    pub fn set_cmd(&mut self, asserted: bool, port: Byte) {
        if let Some(device) = &mut self.device {
            device.set_cmd(asserted, port);
        }
    }

    /// The OCD line: high when nothing is plugged in
    pub fn ocd(&self) -> bool {
        self.device.is_none()
    }

    /// The BSY line: high is not busy, as with nothing plugged in
    pub fn not_busy(&self) -> bool {
        self.device.as_ref().is_none_or(|device| device.not_busy())
    }

    /// The data lines, as the drive drives them: high with nothing plugged in
    pub fn data(&self) -> Byte {
        self.device.as_ref().map_or(0xFF, |device| device.port())
    }

    /// The new level of BSY if it changed since the last call, for the VIA's CA1
    pub fn busy_change(&mut self) -> Option<bool> {
        let not_busy = self.not_busy();
        (not_busy != self.not_busy).then(|| {
            self.not_busy = not_busy;
            not_busy
        })
    }
}

impl BusOps for ParallelPort {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        if !SLOT_IDS.contains(&slot) {
            return None;
        }
        let device = self.device.as_mut()?;
        Some(&mut **device)
    }

    fn attach(&mut self, slot: &str, device: MadeDevice) -> Result<()> {
        if !SLOT_IDS.contains(&slot) {
            bail!("The parallel port has no such slot");
        }
        let MadeDevice::LisaParallel(drive) = device else {
            bail!("This is not a device for the parallel port");
        };
        if self.device.is_some() {
            bail!("The parallel port already has a drive");
        }
        self.device = Some(drive);
        Ok(())
    }

    fn detach(&mut self, slot: &str) -> Result<()> {
        if !SLOT_IDS.contains(&slot) || self.device.is_none() {
            bail!("The parallel port has no drive there");
        }
        self.device = None;
        Ok(())
    }
}
