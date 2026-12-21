use std::cell::Cell;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::{DisplayBuffer, FRAME_QUEUE_LEN, FrameReceiver};
use crate::tickable::Ticks;

/// The pacer's latest mapping from emulated time to the host clock: a native tick count,
/// when it is due on the host, and the seconds per tick with and without the audio trim
pub type MachineClock = (Ticks, Instant, f64, f64);

thread_local! {
    /// The machine's time on the host's clock, while the machine is paced
    static CLOCK: Cell<Option<MachineClock>> = const { Cell::new(None) };

    /// Frames that can wait for the frontend
    static QUEUE_LEN: Cell<usize> = const { Cell::new(1) };
}

/// Sets the machine's time on the host's clock for the frames rendered on this thread.
///
/// None when the machine isn't paced. A paced machine stamps each frame with when it's
/// due, and lets up to [`FRAME_QUEUE_LEN`] frames wait for the frontend, which draws each
/// one when it's due. An unpaced one stamps them as made and lets one wait.
pub fn set_clock(clock: Option<MachineClock>) {
    CLOCK.set(clock);
    QUEUE_LEN.set(if clock.is_some() { FRAME_QUEUE_LEN } else { 1 });
}

/// When the machine was due to reach `ticks` on the host's clock, or now without them
fn due_at(ticks: Option<Ticks>) -> Instant {
    let now = Instant::now();
    let (Some(ticks), Some((at, due, per_tick, _))) = (ticks, CLOCK.get()) else {
        return now;
    };
    let seconds = (ticks as f64 - at as f64) * per_tick;
    if seconds >= 0.0 {
        due + Duration::from_secs_f64(seconds)
    } else {
        due.checked_sub(Duration::from_secs_f64(-seconds))
            .unwrap_or(now)
    }
}

/// A renderer that feeds it display buffer back over a channel.
pub struct ChannelRenderer {
    displaybuffer: DisplayBuffer,
    channel: FrameReceiver,
    /// The machine's native ticks when the next frame is rendered
    at: Option<Ticks>,
}

impl Default for ChannelRenderer {
    fn default() -> Self {
        Self {
            displaybuffer: DisplayBuffer::new(0usize, 0usize),
            channel: Default::default(),
            at: None,
        }
    }
}

impl ChannelRenderer {
    pub fn get_receiver(&self) -> FrameReceiver {
        self.channel.clone()
    }

    /// Gets a reference to the back buffer
    pub fn buffer_mut(&mut self) -> &mut DisplayBuffer {
        &mut self.displaybuffer
    }

    /// False while the frontend has as many frames waiting as it takes, so that
    /// rendering a new one can be skipped
    pub fn frame_wanted(&self) -> bool {
        self.channel.lock().unwrap().frames.len() < QUEUE_LEN.get()
    }

    /// Tells the machine's time, in its native ticks, at which the next frame is rendered,
    /// so that it's due on screen then. Without it, a frame is due as it's made.
    pub const fn set_time(&mut self, ticks: Ticks) {
        self.at = Some(ticks);
    }

    /// Renders changes to screen
    pub fn update(&mut self) -> Result<()> {
        let new_buffer = self.displaybuffer.new_from_this();
        let mut buffer = std::mem::replace(&mut self.displaybuffer, new_buffer);
        let ticks = self.at.take();
        buffer.due = Some(due_at(ticks));
        buffer.machine_time = ticks.zip(CLOCK.get().map(|(_, _, _, nominal)| nominal));
        let dropped = {
            let mut queue = self.channel.lock().unwrap();
            queue.frames.push_back(buffer);
            let dropped = (queue.frames.len() > FRAME_QUEUE_LEN)
                .then(|| queue.frames.pop_front())
                .flatten();
            if dropped.is_some() {
                queue.dropped += 1;
            }
            dropped
        };
        // Freed after the lock is let go
        drop(dropped);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_due_by_the_machines_time() {
        let mut renderer = ChannelRenderer::default();
        let frames = renderer.get_receiver();
        let start = Instant::now();
        // A machine of 1000 ticks a second, due at tick 1000 one second from now
        set_clock(Some((1000, start + Duration::from_secs(1), 0.001, 0.001)));

        renderer.set_time(1500);
        renderer.update().unwrap();
        // Paced: room for another
        assert!(renderer.frame_wanted());
        renderer.set_time(500);
        renderer.update().unwrap();
        assert!(!renderer.frame_wanted());
        let dues: Vec<_> = frames
            .lock()
            .unwrap()
            .frames
            .iter()
            .map(|f| f.due())
            .collect();
        assert_eq!(dues[0], Some(start + Duration::from_millis(1500)));
        assert_eq!(dues[1], Some(start + Duration::from_millis(500)));
        // Stamped with the tick count and seconds per tick
        assert_eq!(
            frames.lock().unwrap().frames[1].machine_time(),
            Some((500, 0.001))
        );

        // A third pushes out the oldest
        renderer.update().unwrap();
        assert_eq!(frames.lock().unwrap().frames.len(), FRAME_QUEUE_LEN);
        assert_eq!(frames.lock().unwrap().dropped, 1);

        // Not paced: one frame waits, due as it's made
        set_clock(None);
        frames.lock().unwrap().frames.clear();
        renderer.set_time(500);
        let before = Instant::now();
        renderer.update().unwrap();
        assert!(!renderer.frame_wanted());
        let due = frames.lock().unwrap().frames[0].due().unwrap();
        assert!(due >= before);
    }
}
