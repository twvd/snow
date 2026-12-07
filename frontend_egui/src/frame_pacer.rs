//! Paces eframe's redraws to the display's refresh on macOS, without vsync.
//!
//! With vsync, the OpenGL buffer swap blocks the main thread until the display
//! refreshes. Pointer events can only be handled between redraws then, so they
//! reach the emulator late and in bunches, which makes the cursor of the
//! absolute mouse mode judder. Instead, vsync is off and a display link lets at
//! most one redraw through per refresh, right after it. A redraw asked for
//! sooner is held back until the next refresh, as with vsync, but without
//! holding up the main thread.
//!
//! The display link is the window's CADisplayLink, which follows the window
//! from display to display and keeps to the actual refreshes of variable
//! refresh rate (ProMotion) displays, which CVDisplayLink does not. It needs
//! macOS 14; on older versions, vsync paces the redraws. It's paused while no
//! redraw waits for it, so an idle window doesn't wake the event loop at every
//! refresh. A redraw is held for [`MAX_HOLD`] at most, as the link can stop for a
//! hidden window.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::{MainThreadOnly, available, define_class, msg_send, sel};
use objc2_app_kit::NSView;
use objc2_foundation::{
    MainThreadMarker, NSObject, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes,
};
use objc2_quartz_core::{CACurrentMediaTime, CADisplayLink, CAFrameRateRange};

thread_local! {
    /// Refreshes of the display so far
    static REFRESHES: Cell<u64> = const { Cell::new(0) };

    /// A redraw waits for the next refresh
    static WAITING: Cell<bool> = const { Cell::new(false) };

    /// The NSView of the main window, from eframe's creation context
    static VIEW: Cell<Option<NonNull<c_void>>> = const { Cell::new(None) };

    /// When the display last refreshed, and the time to the next refresh
    static LAST_REFRESH: Cell<Option<(Instant, Duration)>> = const { Cell::new(None) };
}

/// When the display last refreshed, and the time to the next refresh, as the display link
/// last told. While the link is paused, the refreshes go on from there.
pub fn last_refresh() -> Option<(Instant, Duration)> {
    LAST_REFRESH.get()
}

/// Takes the main window from eframe, for its display link
pub fn set_window(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    if let Ok(handle) = cc.window_handle()
        && let RawWindowHandle::AppKit(handle) = handle.as_raw()
    {
        VIEW.set(Some(handle.ns_view));
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and Target has no Drop
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SnowFramePacerTarget"]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    impl Target {
        #[unsafe(method(refresh:))]
        fn refresh(&self, link: &CADisplayLink) {
            REFRESHES.set(REFRESHES.get() + 1);
            // The link's times are of CACurrentMediaTime's clock: placed on the
            // Instant's clock by taking both together
            let now = Instant::now();
            let ago = CACurrentMediaTime() - link.timestamp();
            let period = link.targetTimestamp() - link.timestamp();
            let refresh = if ago >= 0.0 {
                now.checked_sub(Duration::from_secs_f64(ago))
            } else {
                Some(now + Duration::from_secs_f64(-ago))
            };
            if let Some(refresh) = refresh
                && period > 0.0
            {
                LAST_REFRESH.set(Some((refresh, Duration::from_secs_f64(period))));
            }
            // No redraw waits: rest until one does
            if !WAITING.get() {
                link.setPaused(true);
            }
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: NSObject's init
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

/// Longest a redraw is held for the next refresh. The frontend handles the emulator's
/// events in its redraws, so they go on, if slowly, while the link doesn't fire, as for
/// a minimised or hidden window.
const MAX_HOLD: Duration = Duration::from_millis(200);

pub struct FramePacer {
    /// Made with the window, at its first redraw
    link: Option<Retained<CADisplayLink>>,
    /// Refresh of the last redraw let through, and when
    last_redraw: u64,
    last_redraw_at: Option<Instant>,
}

impl FramePacer {
    /// A frame pacer, where the display links it needs are to be had
    pub fn new() -> Option<Self> {
        available!(macos = 14.0).then_some(Self {
            link: None,
            last_redraw: 0,
            last_redraw_at: None,
        })
    }

    /// Starts following the refreshes of the display the main window is on
    fn start(&mut self) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some(view) = VIEW.get() else {
            log::warn!("No window for the display link: redraws go unpaced");
            return;
        };
        // SAFETY: the NSView of the window eframe made, which lives as long as the
        // window, and so the event loop running this
        let view = unsafe { view.cast::<NSView>().as_ref() };
        let Some(window) = view.window() else {
            return;
        };
        let target = Target::new(mtm);
        // SAFETY: Target has refresh:, which takes the link
        let link = unsafe { window.displayLinkWithTarget_selector(&target, sel!(refresh:)) };
        // Keep to the display's highest refresh rate, rather than the lower
        // ones a variable refresh rate display drops to with little motion
        link.setPreferredFrameRateRange(CAFrameRateRange::new(60.0, 120.0, 120.0));
        // SAFETY: the main run loop, in all its modes, so it goes on during
        // window resizes
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        self.link = Some(link);
    }

    /// Whether a redraw of the window can go ahead now: once per refresh of the
    /// display. If not, it is held back until the next refresh, which wakes the
    /// event loop.
    pub fn try_redraw(&mut self) -> bool {
        let Some(link) = &self.link else {
            self.start();
            return true;
        };
        let refresh = REFRESHES.get();
        if refresh == self.last_redraw && self.next_wake().is_none_or(|t| Instant::now() < t) {
            WAITING.set(true);
            link.setPaused(false);
            return false;
        }
        self.last_redraw = refresh;
        self.last_redraw_at = Some(Instant::now());
        WAITING.set(false);
        true
    }

    /// When a held redraw goes ahead without a refresh, should the link not fire
    pub fn next_wake(&self) -> Option<Instant> {
        self.last_redraw_at.map(|t| t + MAX_HOLD)
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        if let Some(link) = self.link.take() {
            link.invalidate();
        }
    }
}
