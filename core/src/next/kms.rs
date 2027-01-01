//! KMS: keyboard, mouse, sound and monitor link (0x0200E000), with the monitor model behind it

use std::collections::VecDeque;

use log::*;
use serde::{Deserialize, Serialize};

use crate::keymap::{KeyEvent, Keymap};

/// NeXTSTEP 3.3's default mouse acceleration, applied once per VBL to the counts d = |dx| + |dy|
/// received since the last VBL: d <= 2 moves 1x, 3: 2x, 4: 4x, 5: 6x, 6: 8x, 7 and up: 10x. Based
/// on observed behaviour. The monitor sends one event per VBL with the counts that give the host's
/// motion, pixel for pixel; what no count gives waits for the next VBL.
fn mouse_factor(counts: i32) -> i32 {
    match counts {
        0..=2 => 1,
        3 => 2,
        4 => 4,
        5 => 6,
        6 => 8,
        _ => 10,
    }
}

/// Counts (|dx| + |dy|) whose accelerated motion comes closest to `pixels` without passing it
fn mouse_counts_for(pixels: i32) -> i32 {
    if pixels >= 70 {
        (pixels / 10).min(126)
    } else {
        (0..=6)
            .rev()
            .find(|&c| c * mouse_factor(c) <= pixels)
            .unwrap_or(0)
    }
}

/// Byte 1: keyboard/mouse
const KM_INT: u8 = 0x80;
const KM_RECV: u8 = 0x40;
const KM_OVERRUN: u8 = 0x20;
const KM_NMI: u8 = 0x10;
/// Byte 2: link enable
const KMS_EN: u8 = 0x02;

/// Modifier bits of the event word, bits 14-8, as a byte
const MOD_CTRL: u8 = 0x01;
const MOD_LSHIFT: u8 = 0x02;
const MOD_RSHIFT: u8 = 0x04;
const MOD_LCMD: u8 = 0x08;
const MOD_RCMD: u8 = 0x10;
const MOD_LALT: u8 = 0x20;
const MOD_RALT: u8 = 0x40;

/// The mouse buttons that are down
const BUTTON_LEFT: u8 = 0x01;
const BUTTON_RIGHT: u8 = 0x02;

#[derive(Serialize, Deserialize, Default)]
pub struct Kms {
    regs: [u8; 4],
    data: u32,
    event: u32,
    queue: VecDeque<u32>,
    poll_mask: u32,
    mods: u8,
    /// The other keys down, as NeXT key codes the guest was told of
    keys_down: Vec<u8>,
    buttons: u8,
    pub nmi_reset_request: bool,
    /// Mouse motion and button changes not sent yet: the monitor polls the mouse every ~8 ms
    #[serde(skip)]
    mouse_host: (f32, f32),
    #[serde(skip)]
    mouse_frac: (f32, f32),
    mouse_dirty: bool,
    /// Buttons as last sent
    mouse_buttons_sent: u8,
    /// Sound out enabled (command 0x0F etc.)
    pub sound_out: bool,
    /// Sound out takes 22.05 kHz samples and doubles them (command bit 4); bit 5 doubles by
    /// zero-fill instead of repetition
    pub sound_double: bool,
    pub sound_zero_fill: bool,
    /// Speaker and headphones muted (0xC4 bit 4)
    pub mute: bool,
    /// Attenuation in 2 dB steps, 0 = loudest, 43 and up = silent
    pub atten_l: u8,
    pub atten_r: u8,
    /// Volume shift register of the monitor: bits shifted, and the word
    vol_bits: u8,
    vol_word: u16,
    vol_clk: bool,
}

/// Mac ADB key code to NeXT key code (0 = none)
fn adb_to_next(sc: u8) -> Option<u8> {
    Some(match sc {
        0x00 => 0x39, // a
        0x01 => 0x3A, // s
        0x02 => 0x3B, // d
        0x03 => 0x3C, // f
        0x04 => 0x40, // h
        0x05 => 0x3D, // g
        0x06 => 0x31, // z
        0x07 => 0x32, // x
        0x08 => 0x33, // c
        0x09 => 0x34, // v
        0x0B => 0x35, // b
        0x0C => 0x42, // q
        0x0D => 0x43, // w
        0x0E => 0x44, // e
        0x0F => 0x45, // r
        0x10 => 0x47, // y
        0x11 => 0x48, // t
        0x12 => 0x4A, // 1
        0x13 => 0x4B, // 2
        0x14 => 0x4C, // 3
        0x15 => 0x4D, // 4
        0x16 => 0x4F, // 6
        0x17 => 0x50, // 5
        0x18 => 0x1C, // =
        0x19 => 0x1F, // 9
        0x1A => 0x4E, // 7
        0x1B => 0x1D, // -
        0x1C => 0x1E, // 8
        0x1D => 0x20, // 0
        0x1E => 0x04, // ]
        0x1F => 0x07, // o
        0x20 => 0x46, // u
        0x21 => 0x05, // [
        0x22 => 0x06, // i
        0x23 => 0x08, // p
        0x24 => 0x2A, // return
        0x25 => 0x2D, // l
        0x26 => 0x3F, // j
        0x27 => 0x2B, // '
        0x28 => 0x3E, // k
        0x29 => 0x2C, // ;
        0x2A => 0x03, // backslash
        0x2B => 0x2E, // ,
        0x2C => 0x30, // /
        0x2D => 0x37, // n
        0x2E => 0x36, // m
        0x2F => 0x2F, // .
        0x30 => 0x41, // tab
        0x31 => 0x38, // space
        0x32 => 0x26, // `
        0x33 => 0x1B, // delete
        0x35 => 0x49, // esc
        0x3B => 0x09, // left
        0x3C => 0x10, // right
        0x3D => 0x0F, // down
        0x3E => 0x16, // up
        0x41 => 0x0C, // keypad .
        0x43 => 0x25, // keypad *
        0x45 => 0x15, // keypad +
        0x4B => 0x28, // keypad /
        0x4C => 0x0D, // enter
        0x4E => 0x24, // keypad -
        0x51 => 0x27, // keypad =
        0x52 => 0x0B, // keypad 0
        0x53 => 0x11,
        0x54 => 0x17,
        0x55 => 0x14,
        0x56 => 0x12,
        0x57 => 0x18,
        0x58 => 0x13,
        0x59 => 0x21,
        0x5B => 0x22,
        0x5C => 0x23,
        // F-keys: brightness and volume
        0x7A => 0x01, // F1: brightness down
        0x78 => 0x19, // F2: brightness up
        0x63 => 0x02, // F3: volume down
        0x76 => 0x1A, // F4: volume up
        _ => return None,
    })
}

fn adb_modifier(sc: u8) -> Option<u8> {
    Some(match sc {
        0x36 | 0x7D => MOD_CTRL,
        0x38 => MOD_LSHIFT,
        0x7B => MOD_RSHIFT,
        0x37 => MOD_LCMD,
        0x3A => MOD_LALT,
        0x7C => MOD_RALT,
        _ => return None,
    })
}

impl Kms {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn irq_kbd(&self) -> bool {
        self.regs[1] & KM_INT != 0
    }

    pub fn nmi(&self) -> bool {
        self.regs[1] & KM_NMI != 0
    }

    fn deliver(&mut self) {
        if self.regs[1] & KM_RECV == 0
            && let Some(ev) = self.queue.pop_front()
        {
            self.event = ev;
            self.regs[1] |= KM_INT | KM_RECV;
        }
    }

    fn queue_event(&mut self, ev: u32) {
        self.queue.push_back(ev);
        self.deliver();
    }

    pub fn read(&mut self, off: u32) -> u8 {
        match off & 0xF {
            0..=3 => self.regs[(off & 3) as usize],
            4..=7 => self.data.to_be_bytes()[(off & 3) as usize],
            8..=11 => {
                let b = self.event.to_be_bytes()[(off & 3) as usize];
                if off & 3 == 3 {
                    self.regs[1] &= !(KM_INT | KM_RECV);
                    self.deliver();
                }
                b
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u32, val: u8) {
        match off & 0xF {
            0 => {
                self.regs[0] = (self.regs[0] & !0x88) | (val & 0x88);
                if val & 0x20 != 0 {
                    self.regs[0] &= !0x60;
                }
                if val & 0x02 != 0 {
                    self.regs[0] &= !0x06;
                }
            }
            1 => {
                if val & KM_OVERRUN != 0 {
                    self.regs[1] &= !(KM_INT | KM_RECV | KM_OVERRUN);
                    self.deliver();
                }
                if val & KM_NMI != 0 {
                    self.regs[1] &= !KM_NMI;
                }
            }
            2 => {
                let old = self.regs[2];
                self.regs[2] = val & 0x03;
                if old & KMS_EN != 0 && val & KMS_EN == 0 {
                    self.queue.clear();
                    self.regs[1] = 0;
                    self.regs[0] = 0;
                }
            }
            3 => self.regs[3] = val,
            4..=7 => {
                let i = (off & 3) as usize;
                let mut b = self.data.to_be_bytes();
                b[i] = val;
                self.data = u32::from_be_bytes(b);
                if i == 3 {
                    self.command(self.regs[3], self.data);
                }
            }
            _ => (),
        }
    }

    fn command(&mut self, cmd: u8, data: u32) {
        if self.regs[2] & KMS_EN == 0 {
            return;
        }
        match cmd {
            0xFF => {
                self.queue.clear();
                self.poll_mask = 0;
                self.sound_out = false;
            }
            0xC6 => self.poll_mask = data,
            0xC5 => {
                let dev = (data >> 24) as u8;
                let ev = match dev {
                    0x10 => 0x2000_0000 | 0x1000_0000 | (u32::from(self.mods & 0x7F) << 8),
                    0x11 => {
                        0x2000_0000
                            | 0x0100_0000
                            | (u32::from(self.buttons & BUTTON_RIGHT == 0) << 8)
                            | u32::from(self.buttons & BUTTON_LEFT == 0)
                    }
                    0xF0 => 0x2000_0000 | 0x0100 | 1,
                    0xF1 => 0x2000_0000 | 0x0100_0000 | 0x0100 | 2,
                    _ => 0x7000_0000,
                };
                self.queue_event(ev);
            }
            0xC4 => {
                trace!(target: "nextvol", "C4 {:08X}", data);
                self.volume_control((data >> 24) as u8);
            }
            0xC7 | 0xC2 => (),
            _ if cmd & 0xC7 == 0x07 => {
                self.sound_out = cmd & 0x08 != 0;
                self.sound_double = cmd & 0x10 != 0;
                self.sound_zero_fill = cmd & 0x20 != 0;
                debug!(
                    "KMS sound out {:02X}: on {} double {} mute {} atten {} {} (word {:03X} bits {})",
                    cmd,
                    self.sound_out,
                    self.sound_double,
                    self.mute,
                    self.atten_l,
                    self.atten_r,
                    self.vol_word,
                    self.vol_bits
                );
                if !self.sound_out {
                    self.regs[0] &= !0x60;
                }
            }
            _ if cmd & 0xC7 == 0x03 => (),
            _ => debug!("KMS: unknown command {:02X} {:08X}", cmd, data),
        }
    }

    /// Command 0xC4: mute, de-emphasis, and the volume shift register (VCLK bit 2, VDATA bit
    /// 1, VSTROBE bit 0; 11-bit words 111 R L att5-0, MSB first, shifted on VCLK rising)
    fn volume_control(&mut self, ctl: u8) {
        self.mute = ctl & 0x10 != 0;
        let clk = ctl & 0x04 != 0;
        if clk && !self.vol_clk {
            self.vol_word = ((self.vol_word << 1) | u16::from(ctl & 0x02 != 0)) & 0x7FF;
            self.vol_bits = self.vol_bits.saturating_add(1);
        }
        self.vol_clk = clk;
        if ctl & 0x01 != 0 {
            if self.vol_bits == 11 && self.vol_word >> 8 == 0b111 {
                let att = ((self.vol_word & 0x3F) as u8).min(43);
                if self.vol_word & 0x80 != 0 {
                    self.atten_r = att;
                }
                if self.vol_word & 0x40 != 0 {
                    self.atten_l = att;
                }
            }
            self.vol_bits = 0;
        }
    }

    /// Gain of a channel, from its attenuation and the mute
    pub fn gain(&self, right: bool) -> f32 {
        let att = if right { self.atten_r } else { self.atten_l };
        if self.mute || att >= 43 {
            0.0
        } else {
            10f32.powf(-(2.0 * f32::from(att)) / 20.0)
        }
    }

    fn polled(&self, nibble: u32) -> bool {
        (0..7).any(|i| (self.poll_mask >> (28 - 4 * i)) & 0xF == nibble)
    }

    pub fn key_event(&mut self, ke: KeyEvent) {
        let Some(ke) = ke.translate_scancode(Keymap::AekM0115) else {
            return;
        };
        let (sc, down) = match ke {
            KeyEvent::KeyDown(sc, _) => (sc, true),
            KeyEvent::KeyUp(sc, _) => (sc, false),
        };
        if let Some(m) = adb_modifier(sc) {
            if down {
                self.mods |= m;
            } else {
                self.mods &= !m;
            }
            if self.polled(0) {
                self.queue_event(0x1000_0000 | (u32::from(self.mods) << 8) | 0x80);
            }
            return;
        }
        let Some(code) = adb_to_next(sc) else {
            return;
        };
        let ev = 0x1000_0000
            | (u32::from(self.mods) << 8)
            | 0x8000
            | u32::from(code)
            | if down { 0 } else { 0x80 };
        // NMI: Command(s) + `
        if down && code == 0x26 && self.mods & (MOD_LCMD | MOD_RCMD) != 0 {
            self.regs[1] |= KM_NMI;
            return;
        }
        if down && code == 0x25 && self.mods == (MOD_LCMD | MOD_LALT) {
            self.nmi_reset_request = true;
            return;
        }
        if self.polled(0) {
            self.keys_down.retain(|&k| k != code);
            if down {
                self.keys_down.push(code);
            }
            self.queue_event(ev);
        }
    }

    pub fn nmi_now(&mut self) {
        self.regs[1] |= KM_NMI;
    }

    /// The right button of the host's mouse
    pub fn right_button(&mut self, down: bool) {
        self.set_button(BUTTON_RIGHT, down);
    }

    fn set_button(&mut self, button: u8, down: bool) {
        // A button change goes out with the motion before it
        if self.mouse_dirty {
            self.mouse_poll();
        }
        if down {
            self.buttons |= button;
        } else {
            self.buttons &= !button;
        }
        self.mouse_dirty = true;
    }

    /// Host mouse input: accumulated until the next poll
    pub fn mouse_event(&mut self, dx: i32, dy: i32, button: Option<bool>) {
        if let Some(down) = button {
            self.set_button(BUTTON_LEFT, down);
        }
        self.mouse_host.0 += dx as f32;
        self.mouse_host.1 += dy as f32;
        if dx != 0 || dy != 0 {
            self.mouse_dirty = true;
        }
    }

    /// One poll of the mouse by the monitor, once per VBL: at most one event, with counts that
    /// NeXTSTEP's acceleration turns into the host's motion
    pub fn mouse_poll(&mut self) {
        if !self.mouse_dirty || !self.polled(1) || self.queue.len() >= 8 {
            return;
        }
        let px = self.mouse_host.0 + self.mouse_frac.0;
        let py = self.mouse_host.1 + self.mouse_frac.1;
        self.mouse_host = (0.0, 0.0);
        let total = (px.abs() + py.abs()) as i32;
        let counts = mouse_counts_for(total);
        let (mut sx, mut sy) = (0, 0);
        if counts > 0 {
            // Split the counts between the axes in proportion
            let share = px.abs() / (px.abs() + py.abs());
            let cx = (counts as f32 * share).round() as i32;
            let cy = counts - cx;
            sx = (cx * px.signum() as i32).clamp(-63, 63);
            sy = (cy * py.signum() as i32).clamp(-63, 63);
            let f2 = mouse_factor(sx.abs() + sy.abs()) as f32;
            self.mouse_frac = ((sx as f32).mul_add(-f2, px), (sy as f32).mul_add(-f2, py));
        } else {
            self.mouse_frac = (px, py);
        }
        self.mouse_dirty = self.mouse_frac.0.abs() >= 1.0 || self.mouse_frac.1.abs() >= 1.0;
        if sx == 0 && sy == 0 && self.buttons == self.mouse_buttons_sent {
            return;
        }
        self.mouse_buttons_sent = self.buttons;
        let ev = 0x0100_0000
            | ((((-sy) as u32) & 0x7F) << 9)
            | (u32::from(self.buttons & BUTTON_RIGHT == 0) << 8)
            | ((((-sx) as u32) & 0x7F) << 1)
            | u32::from(self.buttons & BUTTON_LEFT == 0);
        self.queue_event(ev);
    }

    /// Releases every key and button that is down, and tells the guest
    pub fn release_all(&mut self) {
        for code in std::mem::take(&mut self.keys_down) {
            self.queue_event(
                0x1000_0000 | (u32::from(self.mods) << 8) | 0x8000 | 0x80 | u32::from(code),
            );
        }
        if self.mods != 0 {
            self.mods = 0;
            if self.polled(0) {
                self.queue_event(0x1000_0000 | 0x80);
            }
        }
        if self.buttons != 0 {
            self.set_button(BUTTON_LEFT | BUTTON_RIGHT, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The events the guest reads until there are none
    fn events(kms: &mut Kms) -> Vec<u32> {
        let mut events = vec![];
        while kms.irq_kbd() {
            let bytes = [8, 9, 10, 11].map(|off| kms.read(off));
            events.push(u32::from_be_bytes(bytes));
        }
        events
    }

    #[test]
    fn release_all_tells_the_guest() {
        let mut kms = Kms::new();
        kms.write(2, KMS_EN);
        // Poll the keyboard (0) and the mouse (1)
        kms.command(0xC6, 0x01FF_FFFF);
        kms.key_event(KeyEvent::KeyDown(0x38, Keymap::AekM0115)); // shift
        kms.key_event(KeyEvent::KeyDown(0x00, Keymap::AekM0115)); // a
        kms.mouse_event(0, 0, Some(true));
        kms.mouse_poll();
        assert_eq!(
            events(&mut kms),
            [0x1000_0280, 0x1000_8239, 0x0100_0100],
            "pressed"
        );
        kms.release_all();
        kms.mouse_poll();
        assert_eq!(
            events(&mut kms),
            [0x1000_82B9, 0x1000_0080, 0x0100_0101],
            "released"
        );
        kms.release_all();
        kms.mouse_poll();
        assert!(events(&mut kms).is_empty(), "nothing left to release");
    }

    #[test]
    fn mouse_buttons_are_separate() {
        let mut kms = Kms::new();
        kms.write(2, KMS_EN);
        // Poll the keyboard (0) and the mouse (1)
        kms.command(0xC6, 0x01FF_FFFF);
        let mut change = |change: fn(&mut Kms)| {
            change(&mut kms);
            kms.mouse_poll();
            events(&mut kms)
        };
        // A clear bit is a button that is down: bit 8 the right one, bit 0 the left one
        assert_eq!(change(|kms| kms.right_button(true)), [0x0100_0001]);
        assert_eq!(
            change(|kms| kms.mouse_event(0, 0, Some(true))),
            [0x0100_0000]
        );
        assert_eq!(change(|kms| kms.right_button(false)), [0x0100_0100]);
        assert_eq!(change(|kms| kms.right_button(true)), [0x0100_0000]);
        assert_eq!(change(Kms::release_all), [0x0100_0101]);
    }
}
