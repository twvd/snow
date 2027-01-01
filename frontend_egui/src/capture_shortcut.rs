//! The host keyboard shortcut that captures and releases the mouse

use egui_winit::winit::keyboard::KeyCode;

/// The shortcut, as toasts and help texts name it
#[cfg(target_os = "macos")]
pub const CAPTURE_SHORTCUT: &str = "CTRL+OPTION+G";
#[cfg(not(target_os = "macos"))]
pub const CAPTURE_SHORTCUT: &str = "CTRL+ALT+G";

/// What to do with a key
#[derive(Debug, PartialEq, Eq)]
pub enum KeyUse {
    /// Pass it to the machine
    Machine,
    /// Capture the mouse, or release it
    ToggleCapture,
    /// Nothing: it belongs to the shortcut
    Ignore,
}

/// Recognizes the shortcut in the keys pressed on the host.
///
/// Only the left modifiers count: the right ones can be the Mac's Cmd key, and AltGr is Ctrl
/// and the right Alt on Windows. The machine sees the modifiers, but not the G.
#[derive(Default)]
pub struct CaptureShortcut {
    ctrl: bool,
    alt: bool,
    /// The G of the shortcut is down
    g: bool,
}

impl CaptureShortcut {
    /// Follows the modifiers. Takes every key event, also those the machine doesn't get.
    pub fn track_modifiers(&mut self, key: KeyCode, pressed: bool) {
        match key {
            KeyCode::ControlLeft => self.ctrl = pressed,
            KeyCode::AltLeft => self.alt = pressed,
            _ => (),
        }
    }

    /// Decides what to do with a key meant for the machine. `available`: the mouse can be
    /// captured now.
    pub fn filter_key(&mut self, key: KeyCode, pressed: bool, available: bool) -> KeyUse {
        if key != KeyCode::KeyG {
            return KeyUse::Machine;
        }
        if pressed {
            self.g = available && self.ctrl && self.alt;
            if self.g {
                return KeyUse::ToggleCapture;
            }
        } else if std::mem::take(&mut self.g) {
            return KeyUse::Ignore;
        }
        KeyUse::Machine
    }

    /// Forgets the keys that are down, when the window loses the keyboard
    pub fn release_all(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(shortcut: &mut CaptureShortcut, key: KeyCode, available: bool) -> KeyUse {
        shortcut.track_modifiers(key, true);
        shortcut.filter_key(key, true, available)
    }

    fn release(shortcut: &mut CaptureShortcut, key: KeyCode) -> KeyUse {
        shortcut.track_modifiers(key, false);
        shortcut.filter_key(key, false, true)
    }

    #[test]
    fn ctrl_alt_g_toggles_the_capture() {
        let mut s = CaptureShortcut::default();
        assert_eq!(press(&mut s, KeyCode::KeyG, true), KeyUse::Machine);
        assert_eq!(release(&mut s, KeyCode::KeyG), KeyUse::Machine);

        assert_eq!(press(&mut s, KeyCode::ControlLeft, true), KeyUse::Machine);
        assert_eq!(press(&mut s, KeyCode::AltLeft, true), KeyUse::Machine);
        assert_eq!(press(&mut s, KeyCode::KeyG, true), KeyUse::ToggleCapture);
        // The G stays hidden from the machine when the modifiers go up first
        assert_eq!(release(&mut s, KeyCode::AltLeft), KeyUse::Machine);
        assert_eq!(release(&mut s, KeyCode::KeyG), KeyUse::Ignore);
        assert_eq!(press(&mut s, KeyCode::KeyG, true), KeyUse::Machine);
    }

    #[test]
    fn other_keys_reach_the_machine() {
        // Without a mouse to capture
        let mut s = CaptureShortcut::default();
        press(&mut s, KeyCode::ControlLeft, false);
        press(&mut s, KeyCode::AltLeft, false);
        assert_eq!(press(&mut s, KeyCode::KeyG, false), KeyUse::Machine);
        assert_eq!(release(&mut s, KeyCode::KeyG), KeyUse::Machine);

        // The right Alt is Cmd or AltGr
        let mut s = CaptureShortcut::default();
        press(&mut s, KeyCode::ControlLeft, true);
        press(&mut s, KeyCode::AltRight, true);
        assert_eq!(press(&mut s, KeyCode::KeyG, true), KeyUse::Machine);

        // The window lost the keyboard
        let mut s = CaptureShortcut::default();
        press(&mut s, KeyCode::ControlLeft, true);
        press(&mut s, KeyCode::AltLeft, true);
        s.release_all();
        assert_eq!(press(&mut s, KeyCode::KeyG, true), KeyUse::Machine);
    }
}
