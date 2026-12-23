//! Chooses which frame of the emulator to draw on each redraw, by when the frames are due
//! and when the display refreshes.
//!
//! Without this, a redraw draws whatever frame waits for it. A redraw starts a millisecond
//! or two either side of a refresh. While the machine's frames, which drift slowly against
//! the display, are due near that time, they land on either side of it by chance, and show
//! for 0 or 2 refreshes in bursts of a dozen. The more the redraws vary, the longer the
//! bursts: on Windows, where vsync paces them, about 10 to 15 frames.
//!
//! Instead, a frame is drawn once it is due before a fixed point of the refresh, the
//! cutoff. Each drift past the cutoff then costs one frame, shown twice or not at all.
//! The cutoff is taken once per redraw, from the refresh nearest its start, so that a
//! redraw starting just before a refresh or just after it gets the same one. It's early
//! enough that a frame due before it has reached the frontend by the time the redraw
//! starts. The emulator hands over up to two frames, so that one due just after the
//! cutoff doesn't push out the one before it.
//!
//! When the display refreshes is taken from, in order:
//! - the display link on macOS, which also paces the redraws ([`crate::frame_pacer`])
//! - the compositor on Windows ([`crate::dwm_timing`]), unless the redraws come at
//!   another rate, as when the window is on a display other than the main one
//! - an estimate from the redraws themselves, where vsync keeps them to the refreshes
//!
//! Without any, a frame is drawn once it's due.

use std::cell::Cell;
use std::time::{Duration, Instant};

/// Where the times of the refreshes come from
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    DisplayLink,
    #[cfg(windows)]
    Compositor,
    Redraws,
}

impl Source {
    /// Where the cutoff is, after the refresh (negative: before it)
    const fn cutoff_offset(self) -> i64 {
        match self {
            // A refresh the display had; the redraw comes after it
            Self::DisplayLink => -2000,
            #[cfg(windows)]
            Self::Compositor => -2000,
            // The estimate is of when redraws start, which vary by a millisecond or two
            Self::Redraws => -3000,
        }
    }
}

/// Timing of a redraw
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Redraw {
    /// When the redraw started
    pub start: Instant,
    /// The refresh this redraw targets, and its timing source; None if refresh timing is
    /// unknown
    pub refresh: Option<(Instant, Source)>,
}

impl Redraw {
    /// Frames due by this time are drawn in this redraw
    pub fn cutoff(self) -> Option<Instant> {
        let (refresh, source) = self.refresh?;
        cutoff_of(refresh, source)
    }
}

thread_local! {
    /// The current redraw
    static REDRAW: Cell<Option<Redraw>> = const { Cell::new(None) };
}

/// The time a frame must be due by to be drawn in this redraw, or None without the
/// display's refreshes
pub fn cutoff() -> Option<Instant> {
    REDRAW.get().and_then(Redraw::cutoff)
}

/// The current redraw, or None before the first one
pub fn redraw() -> Option<Redraw> {
    REDRAW.get()
}

/// Takes the start of a redraw: for the estimate of the refreshes, and to take the
/// redraw's cutoff
pub fn note_redraw(start: Instant) {
    ESTIMATE.with(|e| e.note(start));
    REDRAW.set(Some(Redraw {
        start,
        refresh: refresh_at(start),
    }));
}

/// The cutoff for a redraw targeting `refresh`
fn cutoff_of(refresh: Instant, source: Source) -> Option<Instant> {
    let offset = source.cutoff_offset();
    let off = Duration::from_micros(offset.unsigned_abs());
    if offset >= 0 {
        Some(refresh + off)
    } else {
        refresh.checked_sub(off)
    }
}

/// The display's refresh period, from the first source available: the display link, the
/// compositor, or the redraw-timing estimate once it has settled
pub fn refresh_period() -> Option<Duration> {
    if let Some((_, period)) = crate::frame_pacer::last_refresh() {
        return Some(period);
    }
    #[cfg(windows)]
    if let Some((_, period)) = crate::dwm_timing::refresh_grid() {
        return Some(period);
    }
    ESTIMATE.with(|e| e.settled().then(|| Duration::from_secs_f64(e.period.get())))
}

/// The refresh nearest the start of a redraw, and where its time came from
fn refresh_at(start: Instant) -> Option<(Instant, Source)> {
    if let Some((refresh, period)) = crate::frame_pacer::last_refresh() {
        return Some((
            nearest_refresh(refresh, period, start)?,
            Source::DisplayLink,
        ));
    }
    #[cfg(windows)]
    if let Some((refresh, period)) = crate::dwm_timing::refresh_grid()
        && ESTIMATE.with(|e| e.agrees_with(period))
    {
        return Some((nearest_refresh(refresh, period, start)?, Source::Compositor));
    }
    ESTIMATE
        .with(|e| e.nearest(start))
        .map(|r| (r, Source::Redraws))
}

/// The refresh nearest `t`, of those `period` apart from `refresh`
fn nearest_refresh(refresh: Instant, period: Duration, t: Instant) -> Option<Instant> {
    if period.is_zero() {
        return None;
    }
    let half = period / 2;
    if refresh <= t {
        let n = (t - refresh + half).as_nanos() / period.as_nanos();
        Some(refresh + period * u32::try_from(n).ok()?)
    } else {
        let n = (refresh - t + half).as_nanos() / period.as_nanos();
        refresh.checked_sub(period * u32::try_from(n).ok()?)
    }
}

/// Gaps between redraws the period is first taken from, by their median: the first redraws
/// of a window come at odd times
const SEED_GAPS: usize = 15;
/// Redraws off the grid in a row after which the period is taken again
const MAX_MISSES: u32 = 15;
/// How far the redraws' period can be from another source's, as a share of it, for that
/// source to be used
const MAX_PERIOD_DIFFERENCE: f64 = 0.05;
/// Redraws seen before the estimate is used
const ESTIMATE_WARMUP: u32 = 60;
/// How much of each redraw's error the estimate takes on
const PERIOD_GAIN: f64 = 0.02;
const PHASE_GAIN: f64 = 0.05;
/// Most the redraws can vary from the estimate, on average, for it to be used. More, and
/// they don't keep to the refreshes (no vsync, or a variable refresh rate).
const MAX_MEAN_ERROR: f64 = 0.0015;

thread_local! {
    static ESTIMATE: Estimate = const { Estimate::new() };
}

/// The refreshes of the display, estimated from the redraws, which vsync keeps to them:
/// a grid of times a period apart, fitted to when the redraws start
struct Estimate {
    /// Start of the last redraw
    last: Cell<Option<Instant>>,
    /// Time between refreshes, in seconds
    period: Cell<f64>,
    /// A point of the grid
    grid: Cell<Option<Instant>>,
    /// Average distance of the redraws from the grid, in seconds
    mean_error: Cell<f64>,
    /// Redraws on the grid so far
    count: Cell<u32>,
    /// The last gaps between redraws of a refresh rate between 24 and 250 Hz, in seconds,
    /// oldest first, and how many there are
    gaps: Cell<[f64; SEED_GAPS]>,
    gap_count: Cell<usize>,
    /// Redraws off the grid in a row
    misses: Cell<u32>,
}

impl Estimate {
    const fn new() -> Self {
        Self {
            last: Cell::new(None),
            period: Cell::new(0.0),
            grid: Cell::new(None),
            mean_error: Cell::new(0.0),
            count: Cell::new(0),
            gaps: Cell::new([0.0; SEED_GAPS]),
            gap_count: Cell::new(0),
            misses: Cell::new(0),
        }
    }

    /// The median of the last gaps, once there are enough
    fn seed_period(&self) -> Option<f64> {
        if self.gap_count.get() < SEED_GAPS {
            return None;
        }
        let mut gaps = self.gaps.get();
        gaps.sort_by(f64::total_cmp);
        Some(gaps[SEED_GAPS / 2])
    }

    /// Starts the grid again from the redraw at `now`
    fn restart(&self, now: Instant) {
        self.grid.set(Some(now));
        self.count.set(0);
        self.mean_error.set(0.0);
    }

    fn note(&self, now: Instant) {
        let Some(last) = self.last.replace(Some(now)) else {
            return;
        };
        let gap = now.saturating_duration_since(last).as_secs_f64();
        // A refresh rate between 24 and 250 Hz
        if (0.004..0.042).contains(&gap) {
            let mut gaps = self.gaps.get();
            gaps.rotate_left(1);
            gaps[SEED_GAPS - 1] = gap;
            self.gaps.set(gaps);
            self.gap_count
                .set((self.gap_count.get() + 1).min(SEED_GAPS));
        }
        let mut period = self.period.get();
        if period == 0.0 || self.misses.get() >= MAX_MISSES {
            let Some(seed) = self.seed_period() else {
                return;
            };
            period = seed;
            self.period.set(period);
            self.misses.set(0);
            self.restart(now);
            return;
        }
        // A gap of about one refresh refines the period; a redraw that missed some
        // refreshes, or came twice in one, doesn't
        if (gap - period).abs() < period / 4.0 {
            self.period.set((gap - period).mul_add(PERIOD_GAIN, period));
        }
        let Some(grid) = self.grid.get() else {
            return;
        };
        let since = signed_secs(now, grid);
        let nearest = (since / period).round() * period;
        let error = since - nearest;
        if error.abs() > period / 4.0 {
            // Far off the grid: start again from this redraw, and take the period again if
            // that keeps happening
            self.restart(now);
            self.misses.set(self.misses.get() + 1);
            return;
        }
        self.misses.set(0);
        self.grid
            .set(Some(add_secs(grid, error.mul_add(PHASE_GAIN, nearest))));
        self.mean_error
            .set((error.abs() - self.mean_error.get()).mul_add(PHASE_GAIN, self.mean_error.get()));
        self.count.set(self.count.get().saturating_add(1));
    }

    /// Whether the estimate is good
    fn settled(&self) -> bool {
        self.count.get() >= ESTIMATE_WARMUP && self.mean_error.get() <= MAX_MEAN_ERROR
    }

    /// Whether the redraws come at about this period, or there's no good estimate yet to
    /// tell otherwise
    #[cfg_attr(
        not(windows),
        allow(dead_code, reason = "only Windows has another source to check")
    )]
    fn agrees_with(&self, period: Duration) -> bool {
        let period = period.as_secs_f64();
        !self.settled() || (self.period.get() - period).abs() <= period * MAX_PERIOD_DIFFERENCE
    }

    /// The point of the grid nearest `now`, once the estimate is good
    fn nearest(&self, now: Instant) -> Option<Instant> {
        let period = self.period.get();
        let grid = self.grid.get()?;
        if !self.settled() {
            return None;
        }
        let since = signed_secs(now, grid);
        Some(add_secs(grid, (since / period).round() * period))
    }
}

/// `a - b`, in seconds
fn signed_secs(a: Instant, b: Instant) -> f64 {
    if a >= b {
        (a - b).as_secs_f64()
    } else {
        -(b - a).as_secs_f64()
    }
}

/// `t + secs`, of either sign
fn add_secs(t: Instant, secs: f64) -> Instant {
    if secs >= 0.0 {
        t + Duration::from_secs_f64(secs)
    } else {
        t.checked_sub(Duration::from_secs_f64(-secs)).unwrap_or(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_refresh_either_side() {
        let base = Instant::now();
        let period = Duration::from_millis(10);
        let at = |ms| base + Duration::from_millis(ms);
        // Just before and just after the refresh at 30 ms
        assert_eq!(nearest_refresh(base, period, at(28)), Some(at(30)));
        assert_eq!(nearest_refresh(base, period, at(33)), Some(at(30)));
        // A refresh the compositor tells ahead of the redraw
        assert_eq!(nearest_refresh(at(50), period, at(28)), Some(at(30)));
        assert_eq!(nearest_refresh(at(50), period, at(33)), Some(at(30)));
    }

    #[test]
    fn each_frame_once_with_redraws_either_side_of_the_refresh() {
        // A Mac Plus's 60.15 frames a second on a 60 Hz display, for 45 s, with redraws
        // starting anywhere from 2.5 ms before a refresh to 2.5 ms after it
        let base = Instant::now() + Duration::from_secs(1);
        let refresh = Duration::from_secs_f64(1.0 / 60.0);
        let frame = 1.0 / 60.15;
        let due: Vec<Instant> = (0..2707)
            .map(|i| add_secs(base, f64::from(i) * frame))
            .collect();
        let jitter = [-2.5, 1.6, -0.4, 2.5, 0.0, -1.9, 0.9, -2.2, 2.1, -1.0, 0.3];
        let mut shown = vec![0u32; due.len()];
        let mut next = 0;
        for k in 1..2700u32 {
            let start = add_secs(
                base + refresh * k,
                jitter[k as usize % jitter.len()] / 1000.0,
            );
            let cutoff = nearest_refresh(base, refresh, start).unwrap()
                - Duration::from_micros(Source::DisplayLink.cutoff_offset().unsigned_abs());
            // The newest frame due by the cutoff, as the framebuffer widget draws
            let mut newest = None;
            while next < due.len() && due[next] <= cutoff {
                newest = Some(next);
                next += 1;
            }
            if let Some(i) = newest {
                shown[i] += 1;
            }
        }
        let once = shown.iter().filter(|&&n| n == 1).count();
        // The machine gains a frame every 6.7 s: about 7 frames dropped, the rest once
        assert!(
            once * 1000 >= shown.len() * 995,
            "{once} of {}",
            shown.len()
        );
    }

    #[test]
    fn estimate_tells_when_the_compositor_disagrees() {
        let e = Estimate::new();
        let base = Instant::now();
        let mut t = 0.0;
        // Nothing to tell yet
        assert!(e.agrees_with(Duration::from_secs_f64(1.0 / 144.0)));
        for _ in 0..300 {
            t += 1.0 / 60.0;
            e.note(add_secs(base, t));
        }
        assert!(e.agrees_with(Duration::from_secs_f64(1.0 / 60.0)));
        assert!(!e.agrees_with(Duration::from_secs_f64(1.0 / 144.0)));
    }

    #[test]
    fn estimate_follows_jittery_redraws() {
        let e = Estimate::new();
        let base = Instant::now();
        let period = 1.0 / 59.94;
        // Redraws 1 ms either side of the refreshes, in a fixed pattern
        let jitter = [0.0, 0.0008, -0.0006, 0.001, -0.001, 0.0003];
        for i in 0..600 {
            let t = (i as f64).mul_add(period, jitter[i % jitter.len()]);
            e.note(add_secs(base, t + 0.002));
        }
        let now = add_secs(base, 600.0_f64.mul_add(period, 0.003));
        let nearest = e.nearest(now).expect("estimate is good");
        // The grid is at the redraws' average, 2 ms after the refreshes
        let want = 600.0_f64.mul_add(period, 0.002);
        assert!((signed_secs(nearest, base) - want).abs() < 0.0005);
        assert!((e.period.get() - period).abs() < 0.0001);
    }

    #[test]
    fn estimate_survives_odd_first_redraws() {
        // As on a Steam Deck: the window's first redraws 7 to 15 ms apart
        let e = Estimate::new();
        let base = Instant::now();
        let period = 1.0 / 60.0;
        let mut t = 0.0;
        for gap in [0.007, 0.01375, 0.01537, 0.01519, 0.01703, 0.01618] {
            t += gap;
            e.note(add_secs(base, t));
        }
        for _ in 0..300 {
            t += period;
            e.note(add_secs(base, t));
        }
        assert!(e.nearest(add_secs(base, t + 0.001)).is_some());
        assert!((e.period.get() - period).abs() < 0.0001);
    }

    #[test]
    fn estimate_follows_a_new_refresh_rate() {
        let e = Estimate::new();
        let base = Instant::now();
        let mut t = 0.0;
        for i in 0..600 {
            t += if i < 300 { 1.0 / 60.0 } else { 1.0 / 90.0 };
            e.note(add_secs(base, t));
        }
        assert!(e.nearest(add_secs(base, t + 0.001)).is_some());
        assert!((e.period.get() - 1.0 / 90.0).abs() < 0.0001);
    }

    #[test]
    fn no_estimate_from_irregular_redraws() {
        let e = Estimate::new();
        let base = Instant::now();
        let mut t = 0.0;
        for i in 0..600 {
            t += [0.016, 0.011, 0.021, 0.0167][i % 4];
            e.note(add_secs(base, t));
        }
        assert!(e.nearest(add_secs(base, t + 0.001)).is_none());
    }
}
