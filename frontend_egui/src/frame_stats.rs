//! Frame pacing statistics, for measuring judder.
//!
//! Enabled with `SNOW_FRAME_STATS=1`. Each display logs a summary every
//! [`REPORT_INTERVAL`], plus a setup line (display size and refresh timing source)
//! whenever those change. The summary has:
//! - host: the display's refresh rate
//! - machine: the emulated machine's intended frame rate, from the emulated time between
//!   frames. Only known in Accurate speed, where the pacer runs.
//! - redraws: redraws per second, and the mean and standard deviation of the interval
//!   between them
//! - frames: frames received per second, and the standard deviation of the interval
//!   between their due times ("due jitter"). Near zero in Accurate speed, where the pacer
//!   schedules the frames.
//! - shown, late, held: frames displayed; frames that were due in time for an earlier
//!   redraw but arrived too late for it; and how many refreshes each frame stayed on
//!   screen
//! - dropped: frames never shown, either skipped by the frontend (which draws only the
//!   newest due frame) or dropped from the emulator's full queue
//! - judder: the standard deviation (rms) and the peak-to-peak spread (p-p) of how much
//!   each frame's time on screen differs from its intended duration. That's the change
//!   in display delay from one frame to the next, so a slow drift of the delay, which
//!   can't be seen, barely counts. The floor is the least possible at the display's
//!   refresh rate ([`judder_floor`]): 0 when the refresh rate is a multiple of the frame
//!   rate.
//!
//! Each display is measured separately.

use std::time::{Duration, Instant};

use snow_core::tickable::Ticks;

use crate::frame_choice::{self, Redraw, Source};

/// Interval between reports
const REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// Gaps between displayed frames longer than this are pauses, not holds
const MAX_HOLD: Duration = Duration::from_millis(250);

/// Running count, mean, standard deviation and peak-to-peak spread
#[derive(Default, Clone, Copy)]
struct Running {
    n: u64,
    sum: f64,
    sum_sq: f64,
    min: f64,
    max: f64,
}

impl Running {
    fn add(&mut self, x: f64) {
        if self.n == 0 {
            (self.min, self.max) = (x, x);
        } else {
            self.min = self.min.min(x);
            self.max = self.max.max(x);
        }
        self.n += 1;
        self.sum += x;
        self.sum_sq = x.mul_add(x, self.sum_sq);
    }

    fn mean(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.sum / self.n as f64
        }
    }

    fn stddev(&self) -> f64 {
        if self.n < 2 {
            return 0.0;
        }
        let mean = self.mean();
        mean.mul_add(-mean, self.sum_sq / self.n as f64)
            .max(0.0)
            .sqrt()
    }

    /// Largest minus smallest value
    fn peak_to_peak(&self) -> f64 {
        self.max - self.min
    }
}

/// The least judder possible for frames `frame` seconds apart on a display refreshing every
/// `period` seconds.
///
/// If a frame lasts `r` refreshes, with `f` the fractional part of `r`, frames are at best
/// held for the whole refreshes either side of it: a fraction `f` of them one refresh
/// longer than `r`, the rest shorter. Each differs from its intended duration by
/// `(1 - f) * period` or `-f * period`, a standard deviation of `period * sqrt(f * (1 - f))`.
fn judder_floor(frame: f64, period: f64) -> f64 {
    let f = (frame / period).fract();
    period * (f * (1.0 - f)).sqrt()
}

/// How many refreshes of length `period` a frame shown for `gap` was held for
fn refreshes_held(gap: Duration, period: Duration) -> usize {
    if period.is_zero() {
        return 0;
    }
    (gap.as_secs_f64() / period.as_secs_f64()).round() as usize
}

/// `a - b` in seconds, negative if `a` is earlier
fn signed_secs(a: Instant, b: Instant) -> f64 {
    if a >= b {
        (a - b).as_secs_f64()
    } else {
        -(b - a).as_secs_f64()
    }
}

/// A report, produced every [`REPORT_INTERVAL`]
pub struct Report {
    /// The setup line, if the display size or refresh source changed since the last report
    pub setup: Option<String>,
    /// The summary line
    pub line: String,
}

/// Display size and refresh timing source, reported when they change
#[derive(Clone, Copy, PartialEq, Eq)]
struct Setup {
    display_size: [u16; 2],
    source: Option<Source>,
}

impl Setup {
    fn line(self) -> String {
        let [width, height] = self.display_size;
        let source = self
            .source
            .map_or_else(|| "none".to_string(), |source| format!("{source:?}"));
        format!("frame stats: display {width}x{height}, refresh source {source}")
    }
}

/// Median of `values`, which are sorted in place
fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    Some(values[values.len() / 2])
}

/// Frame statistics for one display
pub struct FrameStats {
    /// Source of the refresh period: the frame choice, or a fixed value in tests
    refresh_period: fn() -> Option<Duration>,
    /// Start of the current reporting interval
    start: Option<Instant>,
    /// Refresh period used to count holds, read at the start of the interval
    period: Option<Duration>,
    /// Refresh timing source at the last redraw
    source: Option<Source>,
    /// The refresh the last redraw targeted
    refresh: Option<(Instant, Source)>,
    /// Start of the last redraw
    last_redraw: Option<Instant>,
    redraw_gaps: Running,
    /// Cutoffs of the last redraw and the one before it
    cutoff: Option<Instant>,
    previous_cutoff: Option<Instant>,
    /// Frames that were due in time for an earlier redraw than the one that showed them
    late: u64,
    /// Due time of the last frame received
    last_due: Option<Instant>,
    /// Tick count and seconds per tick of the last frame received
    last_machine_time: Option<(Ticks, f64)>,
    /// Emulated time between consecutive frames, in seconds
    frame_periods: Vec<f64>,
    due_gaps: Running,
    /// When the last frame was displayed
    last_shown: Option<Instant>,
    /// Number of frames held for 0, 1, 2, 3, and 4 or more refreshes
    holds: [u64; 5],
    shown: u64,
    skipped: u64,
    /// The display queue's dropped frame total, at the last redraw and at the interval start
    dropped: u64,
    dropped_at_start: u64,
    /// How much each frame's time on screen differed from its intended duration, in seconds
    judder: Running,
    /// Display delay of the last frame shown, in seconds
    last_lateness: Option<f64>,
    /// The setup as last reported
    setup: Option<Setup>,
}

impl FrameStats {
    /// New statistics, if enabled by `SNOW_FRAME_STATS`
    pub fn from_env() -> Option<Self> {
        std::env::var("SNOW_FRAME_STATS")
            .is_ok_and(|v| !v.is_empty() && v != "0")
            .then(|| Self::new(frame_choice::refresh_period))
    }

    fn new(refresh_period: fn() -> Option<Duration>) -> Self {
        Self {
            refresh_period,
            start: None,
            period: None,
            source: None,
            refresh: None,
            last_redraw: None,
            redraw_gaps: Running::default(),
            cutoff: None,
            previous_cutoff: None,
            late: 0,
            last_due: None,
            last_machine_time: None,
            frame_periods: Vec::new(),
            due_gaps: Running::default(),
            last_shown: None,
            holds: [0; 5],
            shown: 0,
            skipped: 0,
            dropped: 0,
            dropped_at_start: 0,
            judder: Running::default(),
            last_lateness: None,
            setup: None,
        }
    }

    /// Starts a new reporting interval, keeping the state needed to measure the next frames
    fn restart(&mut self, now: Instant) {
        *self = Self {
            start: Some(now),
            period: (self.refresh_period)(),
            last_redraw: self.last_redraw,
            refresh: self.refresh,
            cutoff: self.cutoff,
            previous_cutoff: self.previous_cutoff,
            last_due: self.last_due,
            last_machine_time: self.last_machine_time,
            last_shown: self.last_shown,
            last_lateness: self.last_lateness,
            dropped: self.dropped,
            dropped_at_start: self.dropped,
            setup: self.setup,
            ..Self::new(self.refresh_period)
        };
    }

    /// Records the start of a redraw. `dropped` is the display queue's running total of
    /// dropped frames. Returns a report every [`REPORT_INTERVAL`].
    pub fn note_redraw(
        &mut self,
        redraw: Redraw,
        dropped: u64,
        display_size: [u16; 2],
    ) -> Option<Report> {
        let start = redraw.start;
        // Ignore a second draw of this display in the same redraw
        if self.last_redraw == Some(start) {
            return None;
        }
        self.previous_cutoff = self.cutoff;
        self.cutoff = redraw.cutoff();
        self.dropped = dropped;
        let Some(begun) = self.start else {
            self.restart(start);
            self.last_redraw = Some(start);
            return None;
        };
        if let Some(last) = self.last_redraw.replace(start) {
            self.redraw_gaps
                .add(start.saturating_duration_since(last).as_secs_f64());
        }
        self.refresh = redraw.refresh;
        self.source = redraw.refresh.map(|(_, source)| source);
        let elapsed = start.saturating_duration_since(begun);
        if elapsed < REPORT_INTERVAL {
            return None;
        }
        let setup = Setup {
            display_size,
            source: self.source,
        };
        let report = Report {
            setup: (self.setup != Some(setup)).then(|| setup.line()),
            line: self.report(elapsed, self.dropped.wrapping_sub(self.dropped_at_start)),
        };
        self.setup = Some(setup);
        self.restart(start);
        Some(report)
    }

    /// Records a frame received from the emulator: its due time, and its tick count and
    /// seconds per tick if the pacer is running
    pub fn note_received(&mut self, due: Option<Instant>, machine_time: Option<(Ticks, f64)>) {
        if let Some((ticks, per_tick)) = machine_time
            && let Some((last, _)) = self.last_machine_time
            && ticks > last
        {
            self.frame_periods.push((ticks - last) as f64 * per_tick);
        }
        self.last_machine_time = machine_time;
        let Some(due) = due else {
            return;
        };
        if let Some(last) = self.last_due.replace(due)
            && due > last
            && due - last < MAX_HOLD
        {
            self.due_gaps.add((due - last).as_secs_f64());
        }
    }

    /// Records the frame the current redraw shows. `skipped` is how many received frames
    /// were passed over for it.
    pub fn note_shown(&mut self, due: Option<Instant>, skipped: usize) {
        if self.start.is_none() {
            return;
        }
        // When the frame appears: the targeted refresh if known, else the redraw start
        let shown_at = self
            .refresh
            .map(|(refresh, _)| refresh)
            .or(self.last_redraw)
            .unwrap_or_else(Instant::now);
        self.shown += 1;
        self.skipped += skipped as u64;
        if let (Some(due), Some(previous)) = (due, self.previous_cutoff)
            && due <= previous
        {
            self.late += 1;
        }
        // Time since the last frame was shown, unless that was before a pause
        let gap = self
            .last_shown
            .replace(shown_at)
            .map(|last| shown_at.saturating_duration_since(last))
            .filter(|&gap| gap < MAX_HOLD);
        if let Some(gap) = gap
            && let Some(period) = self.period.or_else(|| {
                (self.redraw_gaps.n > 0).then(|| Duration::from_secs_f64(self.redraw_gaps.mean()))
            })
        {
            self.holds[refreshes_held(gap, period).min(4)] += 1;
        }
        let lateness = due.map(|due| signed_secs(shown_at, due));
        if gap.is_some()
            && let (Some(lateness), Some(last)) = (lateness, self.last_lateness)
        {
            self.judder.add(lateness - last);
        }
        self.last_lateness = lateness;
    }

    fn report(&mut self, elapsed: Duration, core_dropped: u64) -> String {
        let secs = elapsed.as_secs_f64();
        let ms = |s: f64| s * 1000.0;
        let host = self.period.map_or_else(
            || "unknown".to_string(),
            |p| format!("{:.1} Hz", 1.0 / p.as_secs_f64()),
        );
        // The median ignores the double interval left by a frame the emulator skipped
        let machine = median(&mut self.frame_periods)
            .map_or_else(|| "unknown".to_string(), |p| format!("{:.2} Hz", 1.0 / p));
        let frames = if self.due_gaps.n > 0 {
            format!(
                "{:.2}/s, due jitter {:.3} ms",
                1.0 / self.due_gaps.mean(),
                ms(self.due_gaps.stddev())
            )
        } else {
            "no frames".to_string()
        };
        // The frames' intended interval, on the host's clock
        let floor = self
            .period
            .filter(|_| self.due_gaps.n > 0)
            .map_or_else(String::new, |p| {
                let floor = judder_floor(self.due_gaps.mean(), p.as_secs_f64());
                format!(" (floor {:.2} ms)", ms(floor))
            });
        let [h0, h1, h2, h3, h4] = self.holds;
        format!(
            "frame stats over {secs:.1} s: host {host}, machine {machine} \
             | redraws {:.1}/s, gap {:.2} +/- {:.2} ms \
             | frames {frames} \
             | shown {}, late {}, held 1x{h1} 2x{h2} 3x{h3} 4+x{h4} 0x{h0} \
             | dropped: frontend {}, emulator {core_dropped} \
             | judder {:.2} ms rms, {:.2} ms p-p{floor}",
            self.redraw_gaps.n as f64 / secs,
            ms(self.redraw_gaps.mean()),
            ms(self.redraw_gaps.stddev()),
            self.shown,
            self.late,
            self.skipped,
            ms(self.judder.stddev()),
            ms(self.judder.peak_to_peak()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_mean_and_stddev() {
        let mut r = Running::default();
        for x in [2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0] {
            r.add(x);
        }
        assert!((r.mean() - 5.0).abs() < 1e-12);
        assert!((r.stddev() - 2.0).abs() < 1e-12);
        assert!((r.peak_to_peak() - 7.0).abs() < 1e-12);
    }

    #[test]
    fn holds_by_the_refresh() {
        let period = Duration::from_secs_f64(1.0 / 144.0);
        assert_eq!(refreshes_held(Duration::from_micros(13_900), period), 2);
        assert_eq!(refreshes_held(Duration::from_micros(20_800), period), 3);
        assert_eq!(refreshes_held(Duration::from_micros(8_000), period), 1);
        assert_eq!(refreshes_held(Duration::ZERO, Duration::ZERO), 0);
    }

    #[test]
    fn counts_the_holds_of_60_on_144() {
        // A Mac Plus (60.15 Hz) on a 144 Hz display, showing each frame in the first redraw
        // whose cutoff it meets, as the framebuffer widget does
        let base = Instant::now();
        let period = Duration::from_secs_f64(1.0 / 144.0);
        let frame = Duration::from_secs_f64(1.0 / 60.15);
        let mut stats = FrameStats::new(|| Some(Duration::from_secs_f64(1.0 / 144.0)));
        // Tick counts of a 7.8336 MHz machine
        let per_tick = 1.0 / 7_833_600.0;
        let ticks_at = |due: Instant| ((due - base).as_secs_f64() / per_tick).round() as Ticks;
        let mut next_due = base;
        let mut reports = Vec::new();
        // Long enough for two reports
        for k in 0..(144 * 11) {
            let refresh = base + period * k;
            let redraw = Redraw {
                start: refresh + Duration::from_micros(500),
                refresh: Some((refresh, Source::Redraws)),
            };
            reports.extend(stats.note_redraw(redraw, 0, [512, 342]));
            // Frames due by this redraw's cutoff
            let cutoff = redraw.cutoff().unwrap();
            let mut newest = None;
            while next_due <= cutoff {
                stats.note_received(Some(next_due), Some((ticks_at(next_due), per_tick)));
                newest = Some(next_due);
                next_due += frame;
            }
            if newest.is_some() {
                stats.note_shown(newest, 0);
            }
        }
        assert_eq!(reports.len(), 2);
        // The setup line comes first, and isn't repeated while it stays the same
        assert_eq!(
            reports[0].setup.as_deref(),
            Some("frame stats: display 512x342, refresh source Redraws")
        );
        assert!(reports[1].setup.is_none());
        let report = &reports[1].line;
        let holds = stats.holds;
        // 60.15 Hz on 144 Hz should only hold frames for 2 or 3 refreshes
        assert_eq!(holds[0] + holds[1] + holds[4], 0, "{report}");
        assert!(holds[2] > holds[3] && holds[3] > 0, "{report}");
        assert!(report.contains("late 0"), "{report}");
        assert!(
            report.contains("host 144.0 Hz, machine 60.15 Hz"),
            "{report}"
        );
    }

    #[test]
    fn median_passes_over_a_frame_not_rendered() {
        let mut periods = [0.0166, 0.0166, 0.0332, 0.0166, 0.0166];
        assert_eq!(median(&mut periods), Some(0.0166));
        assert_eq!(median(&mut []), None);
    }

    /// Judder of frames `frame` seconds apart, each shown at the first refresh after it's
    /// due on a display refreshing every `period` seconds
    fn simulated_judder(frame: f64, period: f64) -> f64 {
        let mut judder = Running::default();
        let mut last = None;
        // Long enough for several slips at 60 on 119.8 Hz
        for i in 0..3000 {
            let due = f64::from(i) * frame;
            let lateness = (due / period).ceil().mul_add(period, -due);
            if let Some(last) = last {
                judder.add(lateness - last);
            }
            last = Some(lateness);
        }
        judder.stddev()
    }

    #[test]
    fn judder_of_60_on_144_is_at_the_floor() {
        // A Mac Plus, held for 2 or 3 refreshes
        let (frame, period) = (1.0 / 60.15, 1.0 / 144.0);
        let floor = judder_floor(frame, period);
        assert!(
            0.489f64.mul_add(-period, floor).abs() < 0.001 * period,
            "{floor}"
        );
        let judder = simulated_judder(frame, period);
        assert!((judder - floor).abs() < floor * 0.05, "{judder} vs {floor}");
    }

    #[test]
    fn judder_of_60_on_120_is_near_none() {
        // Each frame held for exactly 2 refreshes, with a slow drift that doesn't count
        let period = 1.0 / 120.0;
        assert!(judder_floor(1.0 / 60.0, period) < 1e-6);
        let (frame, period) = (1.0 / 60.0, 1.0 / 119.8);
        let floor = judder_floor(frame, period);
        assert!(floor < 0.1 * period, "{floor}");
        let judder = simulated_judder(frame, period);
        assert!((judder - floor).abs() < floor * 0.2, "{judder} vs {floor}");
    }
}
