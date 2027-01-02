//! Integrated Wozniak Machine

use anyhow::Result;
use log::*;
use proc_bitfield::bitfield;
use serde::{Deserialize, Serialize};
use snow_floppy::TrackType;

use super::stream::FloppyStream;
use super::{FluxTransitionTime, MOTOR_TIMER, Place, Swim, SwimChip, SwimMode};
use crate::bus::Address;
use crate::tickable::Ticks;
use crate::types::Byte;

bitfield! {
    /// IWM handshake register
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct IwmHandshake(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        /// Write buffer underrun
        /// 1 = no under-run, 0 = under-run occurred
        pub underrun: bool @ 6,

        /// Register ready for data
        /// 1 = ready, 0 = not ready
        pub ready: bool @ 7,
    }
}

impl Default for IwmHandshake {
    fn default() -> Self {
        Self(0xFF)
    }
}

bitfield! {
    /// IWM status register
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct IwmStatus(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        /// Lower bits of MODE
        pub mode_low: u8 @ 0..=4,

        /// Enable active
        /// Enable means: disk locked, drive light on, drive ready
        /// Does not mean motor active
        /// Follows the 'ENABLE' I/O
        pub enable: bool @ 5,

        /// MZ (always 0)
        pub mz: bool @ 6,

        /// SENSE (current register read)
        pub sense: bool @ 7,
    }
}

bitfield! {
    /// IWM mode
    #[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct IwmMode(pub u8): Debug, FromStorage, IntoStorage, DerefStorage {
        /// Full MODE register
        pub mode: u8 @ 0..=7,

        /// Lower bits of MODE (to write to status)
        pub mode_low: u8 @ 0..=4,

        /// Latch mode (1)
        pub latch: bool @ 0,

        /// 0 = synchronous, 1 = asynchronous
        pub sync: bool @ 1,

        /// One-sec output enabled (0)
        pub onesec: bool @ 2,

        /// 0 = slow mode, 1 = fast mode
        pub fast: bool @ 3,

        /// Clock speed (0 = 7 MHz, 1 = 8 MHz)
        pub speed: bool @ 4,

        /// Test mode
        pub test: bool @ 5,

        /// MZ-Reset
        pub mzreset: bool @ 6,

        /// Reserved
        pub reserved: bool @ 7,
    }
}

/// The clock of the IWM's serial logic, CLK, comes from its FCLK input: "In fast mode the CLK
/// clock is equivalent to the clock input on FCLK. In slow mode CLK is equivalent to the clock
/// input on FCLK divided by two." A bit cell is 16 CLK periods with the 8 MHz clock descriptor
/// and 14 with the 7 MHz one: "in 7M and slow mode the bit cell time will be 28 FCLK clock
/// input periods in duration, in 8M and slow mode the cell time will be 32 periods, and in 8M
/// and fast mode the cell time will be 16 periods" (IWM specification, rev 19, page 2). The
/// controller ticks at FCLK, so these are counts of its ticks.
///
/// The Macintosh gets 2 us cells either way: the 128K, 512K and Plus clock FCLK at 7.8336 MHz
/// in fast mode ($1F), the later Macs at 15.6672 MHz in slow mode ($17).
impl IwmMode {
    /// Gets the FCLK periods in a CLK period
    pub fn get_fclks_per_clk(self) -> Ticks {
        if self.fast() { 1 } else { 2 }
    }

    /// Gets the CLK periods in a bit cell
    pub fn get_clks_per_cell(self) -> Ticks {
        if self.speed() { 16 } else { 14 }
    }

    /// Gets the FCLK periods in a bit cell
    pub fn get_fclks_per_cell(self) -> Ticks {
        self.get_clks_per_cell() * self.get_fclks_per_clk()
    }
}

impl Swim {
    /// The MOTOR-ON state: ENABLE is on, or the one-second timer still holds
    /// it. It enables the selected drive, and selects the registers.
    pub(super) fn iwm_drive_enabled(&self) -> bool {
        self.enable || self.enable_hold > self.cycles
    }

    /// A memory-mapped I/O address was accessed
    pub(super) fn iwm_access(&mut self, offset: Address) {
        let reading = !self.q6 && !self.q7;
        self.iwm_set_state_bit(offset);
        if !reading && !self.q6 && !self.q7 {
            self.chip.read_entered = Some(self.cycles);
        }
    }

    fn iwm_set_state_bit(&mut self, offset: Address) {
        match (offset >> 9) & 0x0F {
            0 => self.ca0 = false,
            1 => self.ca0 = true,
            2 => self.ca1 = false,
            3 => self.ca1 = true,
            4 => self.ca2 = false,
            5 => self.ca2 = true,
            6 => self.lstrb = false,
            7 => {
                // The drive latches its control register on the rising edge of LSTRB,
                // so touching LSTRBH while it is already high does nothing.
                // "For any communication with the drive, the /ENBL line must
                // be low" (Apple 400K drive spec 699-0285 and 800K drive ERS
                // 669-0452, section 3.1).
                if !self.lstrb {
                    self.lstrb = true;
                    if !self.iwm_drive_enabled() {
                        return;
                    }

                    self.strobe();
                }
            }
            8 => {
                if self.enable && !self.chip.iwm_mode.onesec() {
                    // The IWM patent (US 4,742,448) gives "one-half
                    // millisecond" for the timer when the LATCH mode bit is
                    // set.
                    let hold = if self.chip.iwm_mode.latch() {
                        self.base_frequency / 2000
                    } else {
                        MOTOR_TIMER
                    };
                    self.enable_hold = self.cycles + hold;
                }
                self.enable = false;
            }
            9 => {
                self.enable = true;
            }
            10 => self.extdrive = false,
            11 => self.extdrive = true,
            12 => self.q6 = false,
            13 => self.q6 = true,
            14 => {
                self.q7 = false;
            }
            15 => {
                if !self.q7 {
                    // "In asynchronous mode the write shift register is loaded every 8 bit
                    // cell times starting seven CLK periods after the write state begins"
                    // (IWM specification, rev 19, page 2)
                    let mode = self.chip.iwm_mode;
                    self.chip.write_phase =
                        mode.get_fclks_per_cell() - 7 * mode.get_fclks_per_clk();
                }
                self.q7 = true;
            }
            _ => (),
        }
    }

    /// A read on a bus that gives no timing: the register that the state selects, with A0 (A9
    /// here) low. With A0 high, the IWM leaves the bus undriven, and writes the register with
    /// `bus` when L6 and L7 are set (see `Swim::read_in_cycle()`).
    pub(super) fn iwm_read(&mut self, addr: Address, bus: u8) -> Option<u8> {
        self.iwm_access(addr);
        if addr & (1 << 9) == 0 {
            Some(self.iwm_read_register(false))
        } else {
            self.iwm_write_register(bus);
            None
        }
    }

    /// The register that the state selects, as read on the bus. `timed`: the controller
    /// has been run up to the time of the read, so that the data register can keep its
    /// byte for the time the IWM does. Otherwise a read of the data register takes its
    /// byte.
    pub(super) fn iwm_read_register(&mut self, timed: bool) -> u8 {
        match (self.q6, self.q7) {
            (false, false) => {
                // Data register
                if !self.iwm_drive_enabled() {
                    0xFF
                } else if timed {
                    self.iwm_read_data()
                } else {
                    std::mem::replace(&mut self.chip.datareg, 0)
                }
            }
            (true, false) => {
                // Read status register
                let sense = self.sense();
                self.chip.iwm_status.set_sense(sense);
                self.chip
                    .iwm_status
                    .set_mode_low(self.chip.iwm_mode.mode_low());
                self.chip.iwm_status.set_enable(self.iwm_drive_enabled());
                self.chip.iwm_status.0
            }
            (false, true) => {
                // Read handshake register
                let mut result = IwmHandshake::default();

                result
                    .set_underrun(!(self.chip.write_pos == 0 && self.chip.write_buffer.is_none()));
                result.set_ready(self.chip.write_buffer.is_none());
                result.0
            }
            (true, true) if matches!(self.selected(), Place::Chain(_)) => {
                // The .Sony DCD code touches Q6H with a read while in write mode;
                // the value is thrown away
                0
            }
            _ => {
                warn!("IWM unknown read q6 = {:?} q7 = {:?}", self.q6, self.q7);
                0
            }
        }
    }

    /// Reads the data register. A read that sees bit 7 set clears that bit 14 FCLK
    /// periods later (IWM specification, rev 19, page 3), and only that bit, as a real
    /// Macintosh SE shows. A byte that comes in before then stays.
    fn iwm_read_data(&mut self) -> u8 {
        if self.chip.datareg_clear.is_some_and(|at| self.cycles >= at) {
            self.chip.datareg &= 0x7F;
            self.chip.datareg_clear = None;
        }
        if self.chip.datareg & 0x80 != 0 && self.chip.datareg_clear.is_none() {
            self.chip.datareg_clear = Some(self.cycles + 14);
        }
        self.chip.datareg
    }

    /// A write on a bus that gives no timing. With A0 (A9 here) low, it writes no register:
    /// the IWM drives the one the state selects onto the bus.
    pub(super) fn iwm_write(&mut self, addr: Address, value: Byte) {
        // UDS/LDS are not connected to IWM, so ignore the lower address bit here.
        self.iwm_access(addr);
        if addr & (1 << 9) != 0 {
            self.iwm_write_register(value);
        }
    }

    /// Writes the register that the state selects
    pub(super) fn iwm_write_register(&mut self, value: Byte) {
        match (self.q6, self.q7, self.iwm_drive_enabled()) {
            (true, true, false) => {
                // Write MODE. Four writes in a row with data bit 6 = 1, 0, 1, 1 switch a
                // SWIM to the ISM; its other bits don't matter (SWIM chip specification,
                // 1987-07, "Switching Modes").
                self.chip.ism_switch_bits = (self.chip.ism_switch_bits << 1) | ((value >> 6) & 1);
                if self.ism_available && self.chip.ism_switch_bits & 0x0F == 0b1011 {
                    self.mode = SwimMode::Ism;
                    self.chip.ism_mode.set_ism(true);
                    self.chip.ism_switch_bits = 0;
                    return;
                }
                if ![0x17, 0x1F].contains(&(value & 0x1F)) {
                    warn!("Non-standard IWM mode: {:02X}", value);
                }
                self.chip.iwm_mode.set_mode(value);
            }
            (true, true, true) => {
                if self.chip.write_buffer.is_some() {
                    debug!("Disk write while write buffer not empty");
                }
                self.chip.write_buffer = Some(value);
            }
            _ => (),
        }
    }

    /// Update current drive PWM signal from the sound buffer
    pub fn push_pwm(&mut self, pwm: u8) -> Result<()> {
        const VALUE_TO_LEN: [u8; 64] = [
            0, 1, 59, 2, 60, 40, 54, 3, 61, 32, 49, 41, 55, 19, 35, 4, 62, 52, 30, 33, 50, 12, 14,
            42, 56, 16, 27, 20, 36, 23, 44, 5, 63, 58, 39, 53, 31, 48, 18, 34, 51, 29, 11, 13, 15,
            26, 22, 43, 57, 38, 47, 17, 28, 10, 25, 21, 37, 46, 9, 24, 45, 8, 7, 6,
        ];

        let pulse = VALUE_TO_LEN[usize::from(pwm) % VALUE_TO_LEN.len()];
        self.sync_devices();
        for device in self.devices_mut() {
            device.set_pwm(pulse);
        }
        Ok(())
    }
}

impl SwimChip {
    /// Shifts a bit into the read data shift register
    fn iwm_shift_bit(&mut self, bit: bool) {
        self.shdata <<= 1;
        if bit {
            self.shdata |= 1;
        }

        if self.shdata & 0x80 != 0 {
            // Data is moved to the data register when the most significant bit is set.
            // Because the Mac uses GCR encoding, the most significant bit is always set in
            // any valid data.
            self.datareg = self.shdata;
            self.datareg_clear = None;
            self.shdata = 0;
        }
    }

    fn iwm_tick_flux(
        &mut self,
        stream: &mut FloppyStream,
        head: usize,
        ticks: Ticks,
        cycles: Ticks,
        reading: bool,
    ) -> Result<()> {
        // Run up to each flux transition within the ticks in turn
        let mut left = ticks;
        while left > 0 {
            let step = left.min(stream.ticks_to_transition());
            left -= step;
            if !stream.advance_flux(step) {
                continue;
            }
            if reading {
                self.iwm_flux_transition(stream, head, cycles - left);
            } else {
                stream.next_transition(head);
            }
        }

        if self.write_pos == 0 && self.write_buffer.is_some() {
            // Write idle and new data in write FIFO
            error!(
                "Writing to track {} (flux track) is unsupported!",
                stream.track()
            );
            self.write_buffer = None;
        }

        Ok(())
    }

    /// Handles a flux transition passing under the head at `cycles`. With a status register on
    /// RD, the IWM sees no transition: the interval reads as zeros.
    fn iwm_flux_transition(&mut self, stream: &mut FloppyStream, head: usize, cycles: Ticks) {
        // The time since the last transition, or since the bit cell timer started again, in the
        // unit of flux_left. The transition passed flux_left after the last tick.
        let mut since = stream.measure_interval();
        if let Some(entered) = self.read_entered.take() {
            let timer = stream.measure_since(cycles - entered);
            if timer < since {
                since = timer.max(0);
                self.clk_phase = 0;
            }
        }

        // Check bit cell window, counted in periods of the IWM's CLK. The IWM synchronizes
        // RDDATA with CLK (IWM specification, rev 19, pp. 3-4): it counts the CLK edges between
        // two transitions, so an interval reads a CLK longer or shorter as its ends fall
        // between edges.
        let clks = stream.count_clk_edges(
            since,
            self.iwm_mode.get_fclks_per_clk(),
            &mut self.clk_phase,
        );
        if let Some(time) =
            FluxTransitionTime::from_ticks_ex(clks, self.iwm_mode.fast(), self.iwm_mode.speed())
        {
            // Transition occured within the window, shift bits into the
            // IWM shift register.
            if self.rd_data {
                for _ in 0..(time.get_zeroes()) {
                    self.iwm_shift_bit(stream.read_cell(false));
                }
                self.iwm_shift_bit(stream.read_cell(true));
            } else {
                // A steady level: after 8 zeros the shift register holds nothing
                for _ in 0..=time.get_zeroes().min(8) {
                    self.iwm_shift_bit(false);
                }
            }
        }

        // Advance image to the next transition
        stream.next_transition(head);
    }

    fn iwm_tick_bitstream(
        &mut self,
        stream: &mut FloppyStream,
        head: usize,
        ticks: Ticks,
        cycles: Ticks,
        reading: bool,
    ) -> Result<()> {
        // A turn of the zone holds the track's bits (MOOF format: a track is a turn)
        let rate = stream.cell_rate(head);
        if rate == 0 {
            return Ok(());
        }
        // The IWM writes on its own clock while the disk turns under the head
        let write_cell = self.iwm_mode.get_fclks_per_cell();
        let mut left = ticks;
        while left > 0 {
            let step = if self.iwm_writing() {
                left.min(write_cell.saturating_sub(self.write_phase).max(1))
            } else {
                left
            };
            left -= step;
            self.iwm_turn_disk(stream, head, step, rate, cycles - left, reading)?;
            if self.iwm_writing() {
                self.write_phase += step;
                if self.write_phase >= write_cell {
                    self.write_phase -= write_cell;
                    self.iwm_write_cell(stream, head);
                }
            }
        }
        Ok(())
    }

    /// Turns the disk by `ticks` that end at `now`, cell by cell
    fn iwm_turn_disk(
        &mut self,
        stream: &mut FloppyStream,
        head: usize,
        ticks: Ticks,
        rate: Ticks,
        now: Ticks,
        reading: bool,
    ) -> Result<()> {
        let cell = stream.minute_ticks;
        self.disk_phase += ticks * rate;
        while self.disk_phase >= cell {
            self.disk_phase -= cell;
            let cell_end = now - self.disk_phase / rate;
            self.iwm_tick_bit(stream, head, reading, cell_end)?;
        }
        stream.cell_phase = self.disk_phase;
        Ok(())
    }

    /// Whether the IWM writes: it has bits in its shifter or its buffer, or a write is on
    fn iwm_writing(&self) -> bool {
        self.write_pos > 0 || self.write_buffer.is_some() || !self.write_turn.is_empty()
    }

    /// Writes a cell: the IWM shifts a bit out every cell of its own clock. When the write
    /// ends, its bits take the place of the part of the track that turned under the head
    /// meanwhile; a write that goes on for a turn makes the track that turn of bits.
    fn iwm_write_cell(&mut self, stream: &mut FloppyStream, head: usize) {
        if self.write_pos == 0 {
            let Some(v) = self.write_buffer.take() else {
                // No byte when the next one is due: the write ends
                stream.splice_track(head, self.write_start, &self.write_turn);
                self.write_turn.clear();
                return;
            };
            self.write_shift = v;
            self.write_pos = 8;
        }
        let bit = self.write_shift & 0x80 != 0;
        self.write_shift <<= 1;
        self.write_pos -= 1;

        if self.write_turn.is_empty() {
            self.write_start = stream.track_position;
        }
        self.write_turn.push(bit);
        let turn =
            (stream.minute_ticks / (stream.rpm * self.iwm_mode.get_fclks_per_cell())) as usize;
        if self.write_turn.len() >= turn {
            stream.replace_track(head, self.write_start, &self.write_turn);
            self.write_turn.clear();
        }
    }

    /// Whether the bit of a cell that ends at `cell_end` reaches the shift register. The IWM
    /// reads only in the read state. When it enters that state, its bit cell timer starts
    /// again: a 1 in the cell in progress counts only if its transition, in the middle of
    /// the cell, is still to come.
    fn iwm_bit_reaches_shifter(
        &mut self,
        stream: &FloppyStream,
        bit: bool,
        reading: bool,
        cell_end: Ticks,
    ) -> bool {
        if !reading {
            return false;
        }
        let cell = stream.ticks_per_bit();
        match self.read_entered.take() {
            Some(entered) if entered > cell_end.saturating_sub(cell) => {
                bit && cell_end - cell / 2 >= entered
            }
            _ => true,
        }
    }

    /// Moves the head over one bit cell
    fn iwm_tick_bit(
        &mut self,
        stream: &mut FloppyStream,
        head: usize,
        reading: bool,
        cell_end: Ticks,
    ) -> Result<()> {
        // Progress the head over the track. With a status register on RD, the IWM sees a steady
        // level: no transition.
        let bit = stream.next_bit(head) && self.rd_data;
        if self.iwm_bit_reaches_shifter(stream, bit, reading, cell_end) {
            self.iwm_shift_bit(bit);
        }

        Ok(())
    }

    /// Advances the read/write operation on the disk under the head, by `ticks` up to the
    /// time `cycles`. `reading`: the IWM is in the read state, with L6 and L7 low.
    pub(super) fn iwm_tick(
        &mut self,
        stream: &mut FloppyStream,
        head: usize,
        ticks: Ticks,
        cycles: Ticks,
        reading: bool,
    ) -> Result<()> {
        match stream.track_type(head) {
            TrackType::Bitstream => self.iwm_tick_bitstream(stream, head, ticks, cycles, reading),
            TrackType::Flux => self.iwm_tick_flux(stream, head, ticks, cycles, reading),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::BusMember;
    use crate::devices::floppy_manager::FloppyDisk;
    use crate::mac::swim::drive::DriveType;
    use crate::tickable::Tickable;
    use snow_floppy::{FloppyBitData, FloppyType};

    const CA0L: Address = 0 << 9;
    const CA0H: Address = 1 << 9;
    const LSTRBL: Address = 6 << 9;
    const LSTRBH: Address = 7 << 9;
    const CA1H: Address = 3 << 9;
    const CA2H: Address = 5 << 9;
    const DISABLE: Address = 8 << 9;
    const ENABLE: Address = 9 << 9;

    #[test]
    fn bit_rate_follows_the_pwm_speed() {
        let mut swim = Swim::new(false, 8_000_000).with_drives(&[DriveType::GCR400K]);
        swim.drive(0).disk_insert(FloppyDisk::bits(
            FloppyBitData::new(FloppyType::Mac400K, ""),
            None,
            false,
        ));

        // No drive command in between: these only change the PWM duty cycle
        let mut ticks_per_bit = |pwm| {
            for _ in 0..100 {
                swim.push_pwm(pwm).unwrap();
            }
            swim.drive(0).get_ticks_per_bit()
        };
        let fast = ticks_per_bit(0x2B);
        let slow = ticks_per_bit(0x3E);
        assert!(
            slow > fast,
            "{} ticks at the slow speed, {} at the fast",
            slow,
            fast
        );
    }

    #[test]
    fn lstrb_writes_on_rising_edge_only() {
        let mut swim = Swim::new(false, 16_000_000).with_drives(&[DriveType::GCR800K]);
        swim.read(ENABLE);
        let start = swim.drive(0).stream.track;

        // TRACKUP (all lines low), then TRACKSTEP (CA0 high) with LSTRBH accessed
        // five times: one rising edge, one step
        swim.read(CA0L);
        swim.read(LSTRBH);
        swim.read(LSTRBL);
        swim.read(CA0H);
        for _ in 0..5 {
            swim.read(LSTRBH);
        }
        swim.read(LSTRBL);
        assert_eq!(swim.drive(0).stream.track, start + 1);

        // A new pulse steps again
        swim.read(LSTRBH);
        swim.read(LSTRBL);
        assert_eq!(swim.drive(0).stream.track, start + 2);
    }

    #[test]
    fn strobe_ignored_without_enable() {
        const Q6L: Address = 12 << 9;
        const Q6H: Address = 13 << 9;
        const Q7L: Address = 14 << 9;
        const MODE: Address = 15 << 9;

        let mut swim = Swim::new(false, 16_000_000).with_drives(&[DriveType::GCR800K]);
        swim.drive(0).disk_insert(FloppyDisk::bits(
            FloppyBitData::new(FloppyType::Mac800K, ""),
            None,
            false,
        ));
        // Mode $17, as Mac OS sets it: one-second timer disabled
        swim.read(Q6H);
        swim.write(MODE, 0x17);
        swim.read(Q6L);
        swim.read(Q7L);

        // EJECT (CA2..0 high, SEL low) strobed with the drive disabled
        swim.read(DISABLE);
        swim.read(CA0H);
        swim.read(CA1H);
        swim.read(CA2H);
        swim.read(LSTRBH);
        swim.tick(1, ()).unwrap();
        swim.read(LSTRBL);
        swim.tick(1, ()).unwrap();
        assert!(swim.drive(0).has_disk());

        // The same strobe with the drive enabled ejects
        swim.read(ENABLE);
        swim.read(LSTRBH);
        swim.tick(1, ()).unwrap();
        swim.read(LSTRBL);
        swim.tick(1, ()).unwrap();
        assert!(!swim.drive(0).has_disk());
    }

    #[test]
    fn enable_held_by_timer() {
        let mut swim = Swim::new(false, 16_000_000).with_drives(&[DriveType::GCR800K]);
        swim.drive(0).disk_insert(FloppyDisk::bits(
            FloppyBitData::new(FloppyType::Mac800K, ""),
            None,
            false,
        ));

        // Mode 0, as after a reset: the drive stays enabled for 2^23 FCLK
        // periods after ENABLE goes off
        swim.read(ENABLE);
        swim.read(DISABLE);
        swim.read(CA0H);
        swim.read(CA1H);
        swim.read(CA2H);
        swim.tick((1 << 23) + 1, ()).unwrap();
        swim.read(LSTRBH);
        swim.tick(1, ()).unwrap();
        swim.read(LSTRBL);
        swim.tick(1, ()).unwrap();
        assert!(swim.drive(0).has_disk());

        swim.read(ENABLE);
        swim.read(DISABLE);
        swim.read(LSTRBH);
        swim.tick(1, ()).unwrap();
        swim.read(LSTRBL);
        swim.tick(1, ()).unwrap();
        assert!(!swim.drive(0).has_disk());
    }

    #[test]
    fn a0_decides_whether_an_access_reads_or_writes() {
        const Q6H: Address = 13 << 9;
        const Q7L: Address = 14 << 9;
        const Q7H: Address = 15 << 9;
        const CA0L: Address = 0;

        let mut swim = Swim::new(false, 16_000_000).with_drives(&[DriveType::GCR800K]);
        // A read with A0 high that sets L7 with L6 set writes the mode with the bus value
        swim.read(Q6H);
        assert_eq!(swim.read_on_bus(Q7H, 0x1F), 0x1F);
        // A write with A0 low writes nothing, with L6 and L7 still set
        swim.write(CA0L, 0x17);
        assert_eq!(swim.read(Q7L).unwrap() & 0x1F, 0x1F);
    }

    #[test]
    fn motor_on_held_by_timer() {
        const Q6H: Address = 13 << 9;
        const Q7L: Address = 14 << 9;
        const MODE: Address = 15 << 9;

        // Status register: MOTOR-ON (bit 5) stays set until the timer
        // has counted down
        let mut swim = Swim::new(false, 16_000_000).with_drives(&[DriveType::GCR800K]);
        swim.read(ENABLE);
        swim.read(DISABLE);
        swim.read(Q7L);
        swim.read(Q6H);
        assert_eq!(swim.read(Q7L).unwrap() & 0x20, 0x20);
        swim.tick((1 << 23) + 1, ()).unwrap();
        swim.read(Q6H);
        assert_eq!(swim.read(Q7L).unwrap() & 0x20, 0x00);

        // With LATCH set, the timer runs for half a millisecond
        swim.write(MODE, 0x01);
        swim.read(Q7L);
        swim.read(ENABLE);
        swim.read(DISABLE);
        swim.read(Q6H);
        assert_eq!(swim.read(Q7L).unwrap() & 0x20, 0x20);
        swim.tick(16_000_000 / 2000 + 1, ()).unwrap();
        swim.read(Q6H);
        assert_eq!(swim.read(Q7L).unwrap() & 0x20, 0x00);
    }

    #[test]
    fn eject_brief_strobe() {
        // As the Mac OS driver ejects in IWM mode: drive enabled, LSTRB
        // raised and lowered again
        let mut swim = Swim::new(false, 16_000_000).with_drives(&[DriveType::GCR800K]);
        swim.drive(0).disk_insert(FloppyDisk::bits(
            FloppyBitData::new(FloppyType::Mac800K, ""),
            None,
            false,
        ));
        swim.read(ENABLE);
        swim.read(CA0H);
        swim.read(CA1H);
        swim.read(CA2H);
        swim.read(LSTRBH);
        swim.read(LSTRBL);
        assert!(!swim.drive(0).has_disk());
    }
}
