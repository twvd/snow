//! The expansion slots of the Lisa
//!
//! Three slots, each with 16K of the I/O space: slot 1 at `$FC0000`, slot 2 at `$FC4000`, slot 3
//! at `$FC8000` (Lisa Hardware Manual, the I/O space map). A read in an empty slot is a bus error,
//! which is how the boot ROM tells that a slot is empty.

use serde::{Deserialize, Serialize};

use crate::bus::Address;
use crate::devices::{BusOps, DeviceOps};

/// The expansion slots of a Lisa, with the cards in them
#[derive(Default, Serialize, Deserialize)]
pub struct Slots {}

impl Slots {
    /// The ids of the slots, the numbers of the Lisa's card cage
    pub const SLOT_IDS: [&str; 3] = ["1", "2", "3"];

    /// A read in the slots' part of the I/O space, at `addr` from its start. None: no card
    /// answers, a bus error.
    pub fn read(&mut self, _addr: Address, _len: u32) -> Option<u32> {
        None
    }

    /// A write in the slots' part of the I/O space, as `read`
    pub fn write(&mut self, _addr: Address, _len: u32, _val: u32) -> Option<()> {
        None
    }
}

impl BusOps for Slots {
    fn device(&mut self, _slot: &str) -> Option<&mut dyn DeviceOps> {
        None
    }
}
