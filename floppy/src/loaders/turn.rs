//! The turns of flux captures that run on past a turn of the disk

use crate::flux::FluxTicks;

use anyhow::{Context, Result};

/// The transitions on each side of the index among which `find_turn_end()` looks for the end
/// of a turn, and on each side of the same time among which `find_start()` looks for the start
/// of another capture
const FOLD_WINDOW: usize = 512;

/// The intervals compared to find the end of a turn or the start of a capture
const FOLD_COMPARE: usize = 2048;

/// A capture of a track: the times between its transitions, the first from the start of the
/// capture, and the time of a turn from index to index (0: unknown)
pub(super) struct Capture {
    pub intervals: Vec<u64>,
    pub turn: u64,
}

/// Gets the flux transitions of one turn of a capture, from the times between its transitions.
/// `turn` is the length of a turn from index to index (0: unknown, the whole capture is taken).
/// A time of the capture is `flux_ticks` / `ticks` flux ticks.
///
/// The index gives the end of the turn only to a few bit cells, and a turn cut there would break
/// the sector across it. The turn ends instead at the transition near the index after which the
/// intervals best repeat those after the first transition: that transition is the first one again.
pub(super) fn convert_turn(
    intervals: &[u64],
    turn: u64,
    flux_ticks: u64,
    ticks: u64,
) -> Result<Vec<FluxTicks>> {
    let turn = match find_turn_end(intervals, 0, 0, turn) {
        Some(end) => &intervals[1..=end],
        None => intervals,
    };
    convert_intervals(turn.iter(), flux_ticks, ticks)
}

/// Gets the flux transitions of all the whole turns of the captures of a track, one after
/// another, so that the drive reads them in turn as the disk spins. Bits that read differently
/// from one turn to the next, as weak bits do, then differ as they did on the real disk.
///
/// The captures start at the index, a few bit cells apart. The turns start at a transition a
/// little way into the first capture, so that each capture holds it, and end on it again (see
/// `convert_turn()`). A capture with no whole turn gives nothing; when no capture has one, the
/// whole first capture is taken, as one turn. A time of the captures is `flux_ticks` / `ticks`
/// flux ticks. Returns the transitions and the turns they hold.
pub(super) fn convert_turns(
    captures: &[Capture],
    flux_ticks: u64,
    ticks: u64,
) -> Result<(Vec<FluxTicks>, usize)> {
    let Some(first) = captures.first() else {
        return Ok((vec![], 0));
    };
    let start = FOLD_WINDOW.min(first.intervals.len().saturating_sub(1));
    let mut turns = vec![];
    let mut count = 0;
    for (n, capture) in captures.iter().enumerate() {
        let intervals = &capture.intervals;
        let from = if n == 0 {
            start
        } else {
            match find_start(intervals, &first.intervals, start) {
                Some(from) => from,
                None => continue,
            }
        };
        let mut end = from;
        while let Some(next) = find_turn_end(intervals, from, end, capture.turn) {
            end = next;
            count += 1;
        }
        turns.extend_from_slice(&intervals[from + 1..=end]);
    }
    if turns.is_empty() {
        return Ok((
            convert_intervals(first.intervals.iter(), flux_ticks, ticks)?,
            1,
        ));
    }
    Ok((convert_intervals(turns.iter(), flux_ticks, ticks)?, count))
}

/// Converts the times between transitions to flux ticks, from the time since the first, so that
/// the rounding doesn't add up over a turn
fn convert_intervals<'a>(
    intervals: impl Iterator<Item = &'a u64>,
    flux_ticks: u64,
    ticks: u64,
) -> Result<Vec<FluxTicks>> {
    let mut transitions = vec![];
    let mut time = 0;
    let mut flux_time = 0;
    for &interval in intervals {
        time += interval;
        let next = (time * flux_ticks + ticks / 2) / ticks;
        transitions.push(FluxTicks::try_from(next - flux_time).context("Transition too long")?);
        flux_time = next;
    }
    Ok(transitions)
}

/// Finds the transition one turn after transition `from`, `turn` long from index to index, that
/// is transition `start` again: of those near that time, the one after which the intervals best
/// repeat those after `start`. None when the capture ends before enough intervals past it, or when
/// the length of a turn is unknown.
fn find_turn_end(intervals: &[u64], start: usize, from: usize, turn: u64) -> Option<usize> {
    if turn == 0 {
        return None;
    }
    // The transition nearest to a turn after `from`
    let mut time = 0;
    let index = from
        + 1
        + intervals.get(from + 1..)?.iter().position(|&interval| {
            time += interval;
            time >= turn
        })?;
    // Half of what follows the index at most, for the window and the comparison
    let after = intervals.len().checked_sub(index + 2)?;
    let compare = FOLD_COMPARE.min(after / 2);
    if compare < FOLD_COMPARE / 8 {
        return None;
    }
    let lowest = index.saturating_sub(FOLD_WINDOW).max(from + 1);
    let highest = index + FOLD_WINDOW.min(after - compare);
    best_match(
        intervals,
        lowest..=highest,
        &intervals[start + 1..],
        compare,
    )
}

/// Finds the transition of a capture that is transition `at` of the `reference` capture: of the
/// transitions near the same time from the start of the capture, the one after which the
/// intervals best repeat those after `at` in the reference
fn find_start(intervals: &[u64], reference: &[u64], at: usize) -> Option<usize> {
    let time: u64 = reference.get(..=at)?.iter().sum();
    let mut elapsed = 0;
    let index = intervals.iter().position(|&interval| {
        elapsed += interval;
        elapsed >= time
    })?;
    let compare = FOLD_COMPARE.min(reference.len().checked_sub(at + 1)?);
    let highest = (index + FOLD_WINDOW).min(intervals.len().checked_sub(compare + 1)?);
    let lowest = index.saturating_sub(FOLD_WINDOW).min(highest);
    best_match(intervals, lowest..=highest, &reference[at + 1..], compare)
}

/// Of the transitions in `candidates`, the one after which the `compare` intervals are the nearest
/// to the first intervals of `pattern`, by the sum of the squares of their differences
fn best_match(
    intervals: &[u64],
    candidates: std::ops::RangeInclusive<usize>,
    pattern: &[u64],
    compare: usize,
) -> Option<usize> {
    let pattern = pattern.get(..compare)?;
    let mut best = None;
    let mut best_difference = u64::MAX;
    for candidate in candidates {
        let following = intervals.get(candidate + 1..candidate + 1 + compare)?;
        let mut difference = 0;
        for (a, b) in following.iter().zip(pattern) {
            difference += a.abs_diff(*b).pow(2);
            // Already further than the best one
            if difference >= best_difference {
                break;
            }
        }
        if difference < best_difference {
            best_difference = difference;
            best = Some(candidate);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `count` pseudo-random intervals of 16 to 47 ticks, from `seed`
    fn make_intervals(count: usize, mut seed: u32) -> Vec<u64> {
        (0..count)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                16 + u64::from(seed >> 16) % 32
            })
            .collect()
    }

    /// A capture of the disk that `turn` holds, `count` intervals long, from `skip` intervals
    /// into the turn
    fn make_capture(turn: &[u64], skip: usize, count: usize) -> Capture {
        Capture {
            intervals: turn
                .iter()
                .cycle()
                .skip(skip)
                .take(count)
                .copied()
                .collect(),
            turn: turn.iter().sum(),
        }
    }

    /// The intervals of a turn that starts after transition `start`
    fn turn_from(turn: &[u64], start: usize) -> Vec<FluxTicks> {
        turn.iter()
            .cycle()
            .skip(start + 1)
            .take(turn.len())
            .map(|&t| t as FluxTicks)
            .collect()
    }

    #[test]
    fn every_whole_turn_of_every_capture() {
        let turn = make_intervals(6000, 1);
        // A turn and some, then two turns and some a few transitions later
        let captures = [make_capture(&turn, 0, 8000), make_capture(&turn, 3, 14000)];
        let got = convert_turns(&captures, 1, 1).unwrap();
        assert_eq!(got, (turn_from(&turn, FOLD_WINDOW).repeat(3), 3));
    }

    #[test]
    fn turns_that_differ_follow_each_other() {
        let turn = make_intervals(6000, 1);
        let mut other = turn.clone();
        // Weak bits, read differently in the second capture
        other[3000..3010].copy_from_slice(&make_intervals(10, 2));
        let captures = [make_capture(&turn, 0, 8000), make_capture(&other, 0, 8000)];
        let got = convert_turns(&captures, 1, 1).unwrap();
        let mut expected = turn_from(&turn, FOLD_WINDOW);
        expected.extend(turn_from(&other, FOLD_WINDOW));
        assert_eq!(got, (expected, 2));
    }

    #[test]
    fn a_capture_that_starts_earlier_lines_up() {
        let turn = make_intervals(6000, 1);
        let captures = [make_capture(&turn, 5, 8000), make_capture(&turn, 0, 8000)];
        let got = convert_turns(&captures, 1, 1).unwrap();
        assert_eq!(got, (turn_from(&turn, 5 + FOLD_WINDOW).repeat(2), 2));
    }

    #[test]
    fn a_capture_without_a_whole_turn_gives_nothing() {
        let turn = make_intervals(6000, 1);
        let captures = [make_capture(&turn, 0, 8000), make_capture(&turn, 0, 5400)];
        let got = convert_turns(&captures, 1, 1).unwrap();
        assert_eq!(got, (turn_from(&turn, FOLD_WINDOW), 1));
    }

    #[test]
    fn captures_without_index_give_the_first_whole() {
        let turn = make_intervals(1000, 1);
        let mut capture = make_capture(&turn, 0, 1500);
        capture.turn = 0;
        let (got, turns) = convert_turns(&[capture], 1, 1).unwrap();
        assert_eq!(got.len(), 1500);
        assert_eq!(turns, 1);
    }
}
