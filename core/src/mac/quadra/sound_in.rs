//! The sound input of the PSC: what the host records, through Singer's input gain
//!
//! The frontend records at IN_RATE, stereo, in bursts. The PSC takes a frame of samples at its
//! own rate at the end of each frame, so the samples wait until there is a little more than a
//! frame's worth, and wait again after they ran out. More than twice that, the host's clock ran
//! ahead: the oldest go.

use std::collections::VecDeque;

use crate::renderer::AudioSource;
use crate::tickable::Ticks;

/// The rate the host records at
pub const IN_RATE: Ticks = 48_000;

/// Samples are kept for this long more than a frame, as the host's come in bursts
const IN_DELAY_MS: Ticks = 50;

/// After this long without anything from the host, its input is off: no microphone, or
/// recording from it isn't allowed
const QUIET_MS: Ticks = 500;

#[derive(Default)]
pub struct SoundIn {
    source: Option<Box<dyn AudioSource>>,
    active: bool,
    /// What the host recorded, at IN_RATE, interleaved left and right
    host: VecDeque<f32>,
    /// Enough was there to start
    primed: bool,
    /// The noise of an input with nothing on it
    noise: u32,
    /// How long, in samples at IN_RATE of the Mac's time, the host has sent nothing
    quiet: Ticks,
}

impl SoundIn {
    pub fn set_source(&mut self, source: Box<dyn AudioSource>) {
        source.set_active(self.active);
        self.source = Some(source);
    }

    /// The Mac records, or stops
    pub fn set_active(&mut self, active: bool) {
        if active == self.active {
            return;
        }
        self.active = active;
        self.host.clear();
        self.primed = false;
        self.quiet = 0;
        if let Some(source) = &self.source {
            source.set_active(active);
        }
    }

    /// The Mac records what the host's input sends. The host records in real time, so the
    /// emulation can't run faster than that without running out.
    pub fn live(&self) -> bool {
        self.active && self.source.is_some() && self.quiet < IN_RATE * QUIET_MS / 1000
    }

    /// A frame of `count` samples at `rate`, left and right, with the gains of Singer in
    /// 1.5 dB steps. Without a sound, or with the input that has nothing on it (`live`
    /// false), a little noise: total silence upsets speech recognition.
    pub fn frame(
        &mut self,
        count: usize,
        rate: Ticks,
        gain: [u8; 2],
        live: bool,
        out: &mut Vec<[i16; 2]>,
    ) {
        let before = self.host.len();
        if let Some(source) = &self.source {
            source.read(&mut self.host);
        }
        let have = self.host.len() / 2;
        let step = IN_RATE as f64 / rate as f64;
        let want = (count as f64 * step).ceil() as usize;
        if self.host.len() > before {
            self.quiet = 0;
        } else {
            self.quiet = self.quiet.saturating_add(want as Ticks);
        }
        let target = want + (IN_RATE * IN_DELAY_MS / 1000) as usize;
        if have >= target {
            self.primed = true;
        }
        if have > 2 * target {
            self.host.drain(..2 * (have - target));
        }
        if self.primed && have < want {
            self.primed = false;
        }

        let scale: [f32; 2] = gain.map(|g| 32767.0 * 10f32.powf(f32::from(g) * 0.075));
        out.clear();
        let mut pos = 0.0;
        let mut taken = 0;
        for _ in 0..count {
            if !self.primed {
                out.push(self.noise());
                continue;
            }
            // The host's samples that this one covers, averaged
            let end = ((pos + step) as usize).max(taken + 1);
            if !live {
                taken = end;
                pos += step;
                out.push(self.noise());
                continue;
            }
            let mut sum = [0.0; 2];
            for i in taken..end {
                sum[0] += self.host[2 * i];
                sum[1] += self.host[2 * i + 1];
            }
            let n = (end - taken) as f32;
            taken = end;
            pos += step;
            out.push(std::array::from_fn(|ch| {
                (sum[ch] / n * scale[ch]).clamp(-32768.0, 32767.0) as i16
            }));
        }
        self.host.drain(..2 * taken);
    }

    fn noise(&mut self) -> [i16; 2] {
        self.noise = self.noise.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let n = ((self.noise >> 16) % 3) as i16 - 1;
        [n, n]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Source(Arc<Mutex<VecDeque<f32>>>);

    impl AudioSource for Source {
        fn set_active(&self, _active: bool) {}

        fn read(&self, into: &mut VecDeque<f32>) {
            into.extend(self.0.lock().unwrap().drain(..));
        }
    }

    fn recorder() -> (SoundIn, Arc<Mutex<VecDeque<f32>>>) {
        let host = Arc::new(Mutex::new(VecDeque::new()));
        let mut input = SoundIn::default();
        input.set_source(Box::new(Source(host.clone())));
        input.set_active(true);
        (input, host)
    }

    #[test]
    fn waits_for_a_little_more_than_a_frame() {
        let (mut input, host) = recorder();
        let mut out = vec![];
        host.lock().unwrap().extend([0.5; 2 * 480]);
        input.frame(240, 24_000, [0, 0], true, &mut out);
        // 10 ms is there, 60 ms is wanted: noise
        assert!(out.iter().all(|s| s[0].abs() <= 1));

        host.lock().unwrap().extend([0.5; 2 * 2400]);
        input.frame(240, 24_000, [0, 0], true, &mut out);
        assert_eq!(out.len(), 240);
        assert!(out.iter().all(|s| s == &[16383, 16383]));
        // Two host samples for each at 24 kHz
        assert_eq!(input.host.len(), 2 * (2880 - 480));
    }

    #[test]
    fn gain_and_channels() {
        let (mut input, host) = recorder();
        let mut out = vec![];
        host.lock()
            .unwrap()
            .extend([0.25, -0.25].iter().cycle().take(2 * 4800));
        // 4 steps of 1.5 dB is 6 dB, twice as loud
        input.frame(480, 48_000, [4, 0], true, &mut out);
        assert!((out[0][0] - 16334).abs() < 20, "{:?}", out[0]);
        assert_eq!(out[0][1], -8191);
    }

    #[test]
    fn drops_what_is_too_late() {
        let (mut input, host) = recorder();
        let mut out = vec![];
        host.lock().unwrap().extend([0.0; 2 * 48_000]);
        input.frame(480, 48_000, [0, 0], true, &mut out);
        assert_eq!(input.host.len(), 2 * (480 + 2400 - 480));
    }

    #[test]
    fn live_while_the_host_sends() {
        let (mut input, host) = recorder();
        let mut out = vec![];
        assert!(input.live());
        // Half a second of the Mac's time without anything: the host's input is off
        for _ in 0..50 {
            input.frame(480, 48_000, [0, 0], true, &mut out);
        }
        assert!(!input.live());
        host.lock().unwrap().extend([0.0; 2 * 480]);
        input.frame(480, 48_000, [0, 0], true, &mut out);
        assert!(input.live());
        input.set_active(false);
        assert!(!input.live());
    }
}
