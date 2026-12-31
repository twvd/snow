//! One turn of a flux capture that runs on past a turn of the disk

use crate::flux::FluxTicks;

use anyhow::{Context, Result};

/// The transitions on each side of the index among which `find_turn()` looks for the end of the
/// turn
const FOLD_WINDOW: usize = 512;

/// The intervals compared to find the end of the turn
const FOLD_COMPARE: usize = 2048;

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
    let (start, end) = find_turn(intervals, turn).unwrap_or((0, intervals.len()));
    // From the time since the start, so that the rounding doesn't add up over a turn
    let mut transitions = vec![];
    let mut time = 0;
    let mut flux_time = 0;
    for &interval in &intervals[start..end] {
        time += interval;
        let next = (time * flux_ticks + ticks / 2) / ticks;
        transitions.push(FluxTicks::try_from(next - flux_time).context("Transition too long")?);
        flux_time = next;
    }
    Ok(transitions)
}

/// Finds the intervals of the turn after the first transition of a capture, `turn` long from the
/// index: from the second interval to the one that ends on the first transition again.
fn find_turn(intervals: &[u64], turn: u64) -> Option<(usize, usize)> {
    if turn == 0 {
        return None;
    }
    // The transition nearest to a turn after the first one
    let mut time = 0;
    let first = *intervals.first()?;
    let index = intervals.iter().position(|&interval| {
        time += interval;
        time >= first + turn
    })?;
    // Half of what follows the index at most, for the window and the comparison
    let after = intervals.len().checked_sub(index + 2)?;
    let compare = FOLD_COMPARE.min(after / 2);
    if compare < FOLD_COMPARE / 8 {
        return None;
    }
    let lowest = index.saturating_sub(FOLD_WINDOW).max(1);
    let highest = index + FOLD_WINDOW.min(after - compare);
    let difference = |end: usize| -> u64 {
        (0..compare)
            .map(|i| intervals[end + 1 + i].abs_diff(intervals[1 + i]).pow(2))
            .sum()
    };
    let end = (lowest..=highest).min_by_key(|&end| difference(end))?;
    Some((1, end + 1))
}
