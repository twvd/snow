//! The expansion slots of the Lisa
//!
//! Three slots, each with 16K of the I/O space: slot 1 at `$FC0000`, slot 2 at `$FC4000`, slot 3
//! at `$FC8000` (Lisa Hardware Manual, the I/O space map). A read in an empty slot is a bus error,
//! which is how the boot ROM tells that a slot is empty. A card interrupts at the level of its
//! slot: 5 for slot 1, 4 for slot 2, 3 for slot 3.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::parallel_card::ParallelCard;
use crate::bus::Address;
use crate::devices::{BusOps, DeviceOps, MadeDevice};
use crate::tickable::Ticks;

/// The interrupt level of each slot
const IRQ_LEVELS: [u8; 3] = [5, 4, 3];

/// The expansion slots of a Lisa, with the cards in them
#[derive(Default, Serialize, Deserialize)]
pub struct Slots {
    cards: [Option<Box<ParallelCard>>; 3],
}

impl Slots {
    /// The ids of the slots, the numbers of the Lisa's card cage
    pub const SLOT_IDS: [&str; 3] = ["1", "2", "3"];

    fn index(slot: &str) -> Option<usize> {
        Self::SLOT_IDS.iter().position(|id| *id == slot)
    }

    /// The card at `addr` from the start of the slots' part of the I/O space, and the offset
    /// of `addr` in its slot
    fn card(&mut self, addr: Address) -> Option<(&mut ParallelCard, Address)> {
        let card = self.cards.get_mut((addr >> 14) as usize)?.as_deref_mut()?;
        Some((card, addr & 0x3FFF))
    }

    /// A read of a byte in the slots' part of the I/O space, at `addr` from its start. None:
    /// no card answers, a bus error.
    pub fn read(&mut self, addr: Address, _len: u32) -> Option<u32> {
        let (card, offset) = self.card(addr)?;
        Some(u32::from(card.read(offset)))
    }

    /// A write of a byte in the slots' part of the I/O space, as `read`
    pub fn write(&mut self, addr: Address, _len: u32, val: u32) -> Option<()> {
        let (card, offset) = self.card(addr)?;
        card.write(offset, val as u8);
        Some(())
    }

    /// The highest interrupt level that a card asks for
    pub fn irq(&self) -> Option<u8> {
        self.cards
            .iter()
            .zip(IRQ_LEVELS)
            .find(|(card, _)| card.as_ref().is_some_and(|card| card.irq()))
            .map(|(_, level)| level)
    }

    /// `ticks` CPU clocks passed
    pub fn tick(&mut self, ticks: Ticks) -> Result<()> {
        for card in self.cards.iter_mut().flatten() {
            card.tick(ticks)?;
        }
        Ok(())
    }

    pub fn reset(&mut self) {
        for card in self.cards.iter_mut().flatten() {
            card.reset();
        }
    }
}

impl BusOps for Slots {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        let card = self.cards[Self::index(slot)?].as_mut()?;
        Some(&mut **card)
    }

    fn attach(&mut self, slot: &str, device: MadeDevice) -> Result<()> {
        let index = Self::index(slot).context("The Lisa has no such expansion slot")?;
        let MadeDevice::LisaCard(card) = device else {
            bail!("This is not a card for an expansion slot");
        };
        if self.cards[index].is_some() {
            bail!("The expansion slot already has a card");
        }
        self.cards[index] = Some(card);
        Ok(())
    }

    fn detach(&mut self, slot: &str) -> Result<()> {
        let index = Self::index(slot).context("The Lisa has no such expansion slot")?;
        if self.cards[index].take().is_none() {
            bail!("The expansion slot has no card");
        }
        Ok(())
    }
}
