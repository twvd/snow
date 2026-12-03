//! SummaGraphics MM 1201 (SummaSketch) serial tablet on SCC channel B
//!
//! From the MM 1201/961 Technical Reference. NeXTSTEP's InstallTablet driver knows it. It gives
//! the guest an absolute pointer: the host pointer's place on the guest screen is the stylus's
//! place.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::tickable::Ticks;

/// MM 1201 active area: 11.7 inches square, in tenths of an inch
const AREA_TENTHS: u32 = 117;
/// Factory line rate: one 10-bit byte every 1/960 s
const BYTES_PER_SECOND: Ticks = 960;

const PHASING: u8 = 0x80;
const IDENTIFIER: u8 = 0x20;
const X_POSITIVE: u8 = 0x10;
const Y_POSITIVE: u8 = 0x08;
/// The configuration reply's fixed flag bits
const CONFIG_FLAGS: u8 = 0x98;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Mode {
    Stream,
    SwitchStream,
    Point,
    RemoteRequest,
    Delta,
}

#[derive(Serialize, Deserialize)]
pub struct Tablet {
    /// The command being received, for those with argument bytes
    command: Vec<u8>,
    mode: Mode,
    /// Lines per inch in X and Y
    resolution: (u32, u32),
    upper_left: bool,
    /// Reports per second
    rate: u32,
    identifier: bool,
    /// Transmission stopped by DC3
    stopped: bool,
    echo: bool,
    /// Stylus position in lines, and the one last reported
    pos: (u32, u32),
    reported: (u32, u32),
    /// Sw1-Sw3
    buttons: u8,
    reported_buttons: u8,
    /// A change not reported yet
    changed: bool,
    /// Bytes waiting for the line
    out: VecDeque<u8>,
    /// The first of them is on the line, arriving at the host in `byte_wait` ticks
    on_line: bool,
    byte_wait: Ticks,
    /// A reply to a command: it starts once the command byte has crossed the line
    replying: bool,
    /// Ticks until the next report may go
    report_wait: Ticks,
}

impl Default for Tablet {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            mode: Mode::SwitchStream,
            resolution: (500, 500),
            upper_left: false,
            rate: 100,
            identifier: false,
            stopped: false,
            echo: false,
            pos: (0, 0),
            reported: (0, 0),
            buttons: 0,
            reported_buttons: 0,
            changed: false,
            out: VecDeque::new(),
            on_line: false,
            byte_wait: 0,
            replying: false,
            report_wait: 0,
        }
    }
}

impl Tablet {
    /// The largest X and Y at the current resolution
    fn max(&self) -> (u32, u32) {
        (
            AREA_TENTHS * self.resolution.0 / 10,
            AREA_TENTHS * self.resolution.1 / 10,
        )
    }

    /// Sets the lines per inch in X and Y. The stylus stays where it is.
    fn set_resolution(&mut self, x: u32, y: u32) {
        let (old_x, old_y) = self.resolution;
        for pos in [&mut self.pos, &mut self.reported] {
            *pos = (pos.0 * x / old_x, pos.1 * y / old_y);
        }
        self.resolution = (x, y);
    }

    /// Whether the driver has started input, in absolute or relative mode
    pub fn active(&self) -> bool {
        matches!(self.mode, Mode::Stream | Mode::Delta) && !self.stopped
    }

    /// The report's flag byte. Bit 6 clear: the stylus is always in proximity.
    fn flags(&self) -> u8 {
        let id = if self.identifier { IDENTIFIER } else { 0 };
        PHASING | id | X_POSITIVE | Y_POSITIVE | self.buttons
    }

    fn send_coordinates(&mut self, flags: u8, x: u32, y: u32) {
        self.out.extend([
            flags,
            (x & 0x7F) as u8,
            ((x >> 7) & 0x7F) as u8,
            (y & 0x7F) as u8,
            ((y >> 7) & 0x7F) as u8,
        ]);
    }

    fn send_report(&mut self) {
        let (x, y) = self.pos;
        if self.mode == Mode::Delta {
            let (px, py) = self.reported;
            let dx = x as i32 - px as i32;
            // Y grows upwards with the lower-left origin
            let dy = if self.upper_left {
                y as i32 - py as i32
            } else {
                py as i32 - y as i32
            };
            let mut flags = PHASING | self.buttons;
            flags |= if self.identifier { IDENTIFIER } else { 0 };
            flags |= if dx >= 0 { X_POSITIVE } else { 0 };
            flags |= if dy >= 0 { Y_POSITIVE } else { 0 };
            self.out.extend([
                flags,
                dx.unsigned_abs().min(0x7F) as u8,
                dy.unsigned_abs().min(0x7F) as u8,
            ]);
        } else {
            let y = if self.upper_left { y } else { self.max().1 - y };
            self.send_coordinates(self.flags(), x, y);
        }
        self.reported = self.pos;
        self.reported_buttons = self.buttons;
        self.changed = false;
    }

    fn reset(&mut self) {
        // Reset keeps the baud rate, which this model doesn't have
        *self = Self::default();
    }

    /// A byte from the host, on SCC channel B's transmitter
    pub fn receive(&mut self, val: u8) {
        let idle = self.out.is_empty();
        self.handle(val);
        if idle && !self.out.is_empty() {
            self.replying = true;
        }
    }

    fn handle(&mut self, val: u8) {
        if self.echo && val != 0 {
            self.out.push_back(val);
            return;
        }
        self.command.push(val);
        let len = match self.command[0] {
            b'I' | b'G' => 2,
            b'r' => 5,
            _ => 1,
        };
        if self.command.len() < len {
            return;
        }
        let command = std::mem::take(&mut self.command);
        log::debug!(target: "nexttablet", "command {:02X?}", command);
        match command[0] {
            0x00 => self.reset(),
            b'@' => self.mode = Mode::Stream,
            b'A' => self.mode = Mode::SwitchStream,
            b'B' => self.mode = Mode::Point,
            b'D' => self.mode = Mode::RemoteRequest,
            b'E' => self.mode = Mode::Delta,
            b'P' => self.send_report(),
            b'T' => self.rate = 2,
            b'S' => self.rate = 20,
            b'R' => self.rate = 50,
            b'Q' => self.rate = 100,
            b'f' => self.set_resolution(254, 254),
            b'i' => self.set_resolution(508, 508),
            b'q' => self.set_resolution(1016, 1016),
            b'd' => self.set_resolution(100, 100),
            b'e' => self.set_resolution(200, 200),
            b'g' => self.set_resolution(400, 400),
            b'h' => self.set_resolution(500, 500),
            b'j' => self.set_resolution(1000, 1000),
            b'r' => {
                // The new maximum X and Y, as lines per inch over the active area
                let x = u32::from(u16::from_le_bytes([command[1], command[2]]));
                let y = u32::from(u16::from_le_bytes([command[3], command[4]]));
                let lpi = |max: u32| max * 10 / AREA_TENTHS;
                let (mut new_x, mut new_y) = self.resolution;
                if (1..=508).contains(&lpi(x)) {
                    new_x = lpi(x);
                }
                if (1..=508).contains(&lpi(y)) {
                    new_y = lpi(y);
                }
                self.set_resolution(new_x, new_y);
            }
            b'b' => self.upper_left = true,
            b'c' => self.upper_left = false,
            0x11 => self.stopped = false,
            0x13 => self.stopped = true,
            b'0' => self.identifier = false,
            b'1' => self.identifier = true,
            b'a' => {
                let (x, y) = self.max();
                let id = if self.identifier { IDENTIFIER } else { 0 };
                self.send_coordinates(CONFIG_FLAGS | id, x, y);
            }
            b'k' => self.echo = true,
            // The manual gives no reply format. This one is based on the observed behaviour of the
            // Previous emulator, no code copied.
            b'x' => self.out.extend(b".#B044"),
            // Baud rate, increment, axis update, round off, self test and its results,
            // factory test: nothing to do or answer here
            _ => (),
        }
    }

    /// The host pointer on the guest screen, `width` x `height` pixels
    pub fn move_to(&mut self, x: u16, y: u16, width: u16, height: u16) {
        let (max_x, max_y) = self.max();
        let scale =
            |v: u16, size: u16, max: u32| (u32::from(v) * max / u32::from(size.max(1))).min(max);
        let pos = (scale(x, width, max_x), scale(y, height, max_y));
        if pos != self.pos {
            self.pos = pos;
            self.changed = true;
        }
    }

    /// Button 1 (the stylus tip)
    pub fn button(&mut self, down: bool) {
        let buttons = u8::from(down);
        if buttons != self.buttons {
            self.buttons = buttons;
            self.changed = true;
        }
    }

    /// Runs the line for `ticks` at `frequency`. Returns a byte that has crossed the line, if
    /// the host is `ready` for it; otherwise the byte waits.
    pub fn tick(&mut self, ticks: Ticks, frequency: Ticks, ready: bool) -> Option<u8> {
        self.report_wait = self.report_wait.saturating_sub(ticks);
        if self.report_wait == 0 && !self.stopped && self.out.is_empty() {
            let pressed = self.buttons != 0 && self.reported_buttons == 0;
            let due = match self.mode {
                Mode::Stream | Mode::Delta => self.changed,
                Mode::SwitchStream => self.buttons != 0 || self.reported_buttons != 0,
                Mode::Point => pressed,
                Mode::RemoteRequest => false,
            };
            if due {
                self.send_report();
                self.report_wait = frequency / Ticks::from(self.rate);
            }
        }
        // Each byte reaches the host a byte time after it starts; a reply starts a byte time
        // after the command was written, the time the command takes to arrive
        if self.out.is_empty() {
            return None;
        }
        if !self.on_line {
            self.on_line = true;
            let bytes = if std::mem::take(&mut self.replying) {
                2
            } else {
                1
            };
            self.byte_wait = bytes * (frequency / BYTES_PER_SECOND);
        }
        self.byte_wait = self.byte_wait.saturating_sub(ticks);
        if self.byte_wait > 0 || !ready {
            return None;
        }
        self.on_line = false;
        self.out.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: Ticks = 25_000_000;

    /// The bytes over 100 ms, with a host always ready
    fn run(t: &mut Tablet) -> Vec<u8> {
        (0..100)
            .filter_map(|_| t.tick(HZ / 1000, HZ, true))
            .collect()
    }

    #[test]
    fn configuration() {
        let mut t = Tablet::default();
        t.receive(b'a');
        // 5850 = 0x16DA: low 7 bits 0x5A, high 0x2D
        assert_eq!(run(&mut t), [0x98, 0x5A, 0x2D, 0x5A, 0x2D]);
    }

    #[test]
    fn stream_reports_position() {
        let mut t = Tablet::default();
        t.receive(b'@');
        t.move_to(1120 / 2, 832 / 4, 1120, 832);
        // X half of 5850; Y a quarter down from the top with the lower-left origin
        let r = run(&mut t);
        let x = u32::from(r[1]) | u32::from(r[2]) << 7;
        let y = u32::from(r[3]) | u32::from(r[4]) << 7;
        assert_eq!((r[0], x, y), (0x98, 2925, 5850 - 1462));
        assert!(run(&mut t).is_empty(), "no change, no report");
    }

    #[test]
    fn a_lower_resolution_keeps_the_stylus_in_place() {
        let mut t = Tablet::default();
        t.receive(b'@');
        // The lower right corner
        t.move_to(1120, 832, 1120, 832);
        run(&mut t);
        for command in [b'd', b'P'] {
            t.receive(command);
        }
        // X 1170 = 0x492 at 100 lines per inch, Y 0
        assert_eq!(run(&mut t), [0x98, 0x12, 0x09, 0, 0]);
    }

    #[test]
    fn bytes_are_paced() {
        let mut t = Tablet::default();
        t.receive(b'a');
        // The command's byte time, then the first reply byte's, then one per byte
        let byte = HZ / 960;
        assert_eq!(t.tick(byte, HZ, true), None);
        assert_eq!(t.tick(byte, HZ, true), Some(0x98));
        assert_eq!(t.tick(byte / 2, HZ, true), None);
        // A busy host keeps the byte back
        assert_eq!(t.tick(byte, HZ, false), None);
        assert_eq!(t.tick(1, HZ, true), Some(0x5A));
    }
}
