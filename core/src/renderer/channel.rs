use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use super::{DisplayBuffer, FrameReceiver};

thread_local! {
    /// Whether the frames rendered on this thread are held until released, rather than
    /// handed to the frontend as they are made
    static HOLDING: Cell<bool> = const { Cell::new(false) };

    /// Frames held, each with where it goes
    static HELD: RefCell<Vec<(FrameReceiver, DisplayBuffer)>> = const { RefCell::new(Vec::new()) };
}

/// Whether a frame is held. Read after each instruction, so it's a plain flag rather than
/// a thread local, which costs more to reach. With several emulators in one process, as in
/// tests, a frame held by one only ends the runs of instructions of the others early.
static ANY_HELD: AtomicBool = AtomicBool::new(false);

/// Called from the emulator's thread each time a display's new frame is handed over
static FRAME_NOTIFY: RwLock<Option<fn()>> = RwLock::new(None);

/// Has the frontend told of each new frame of any display from now on, so it can draw it
/// right away rather than at its next redraw
pub fn set_frame_notify(notify: fn()) {
    *FRAME_NOTIFY.write().unwrap() = Some(notify);
}

/// Tells the frontend that a new frame was handed over
fn notify_frame() {
    let notify = *FRAME_NOTIFY.read().unwrap();
    if let Some(notify) = notify {
        notify();
    }
}

/// Holds the frames rendered on this thread from now on, until [`release_frames`].
///
/// A frame is due on screen when the machine's time reaches it. The emulator runs ahead of
/// the host's clock between the pacer's sleeps, so a frame handed over as it is made would
/// reach the frontend early, by however far ahead the machine was then. The emulator ends a
/// run of instructions on a held frame, sleeps until it is due and then releases it.
pub fn hold_frames() {
    HOLDING.set(true);
}

/// Hands the held frames to the frontend, and stops holding them
pub fn release_frames() {
    HOLDING.set(false);
    ANY_HELD.store(false, Ordering::Relaxed);
    let held = HELD.take();
    if held.is_empty() {
        return;
    }
    for (channel, buffer) in held {
        *channel.lock().unwrap() = Some(buffer);
    }
    notify_frame();
}

/// Whether a frame is held on this thread
pub fn frame_held() -> bool {
    ANY_HELD.load(Ordering::Relaxed)
}

/// A renderer that feeds it display buffer back over a channel.
pub struct ChannelRenderer {
    displaybuffer: DisplayBuffer,
    channel: FrameReceiver,
}

impl Default for ChannelRenderer {
    fn default() -> Self {
        Self {
            displaybuffer: DisplayBuffer::new(0usize, 0usize),
            channel: Default::default(),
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

    /// False while the last frame has not been picked up yet, so that
    /// rendering a new one can be skipped
    pub fn frame_wanted(&self) -> bool {
        self.channel.lock().unwrap().is_none()
            && HELD.with_borrow(|held| !held.iter().any(|(c, _)| Arc::ptr_eq(c, &self.channel)))
    }

    /// Renders changes to screen
    pub fn update(&mut self) -> Result<()> {
        let new_buffer = self.displaybuffer.new_from_this();
        let buffer = std::mem::replace(&mut self.displaybuffer, new_buffer);
        if HOLDING.get() {
            HELD.with_borrow_mut(|held| held.push((self.channel.clone(), buffer)));
            ANY_HELD.store(true, Ordering::Relaxed);
        } else {
            *self.channel.lock().unwrap() = Some(buffer);
            notify_frame();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_frames_until_released() {
        let mut renderer = ChannelRenderer::default();
        let frames = renderer.get_receiver();

        hold_frames();
        renderer.update().unwrap();
        assert!(frame_held());
        assert!(frames.lock().unwrap().is_none());
        // A held frame isn't taken yet, so no new one is wanted
        assert!(!renderer.frame_wanted());

        release_frames();
        assert!(!frame_held());
        assert!(frames.lock().unwrap().is_some());

        // Not holding: a frame is handed over as it is made
        frames.lock().unwrap().take();
        renderer.update().unwrap();
        assert!(frames.lock().unwrap().is_some());
    }
}
