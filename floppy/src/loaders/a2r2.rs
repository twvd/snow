//! Applesauce A2R version 2 file format
//! Raw capture and solved flux format
//! https://applesaucefdc.com/a2r/

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

use super::FloppyImageLoader;
use crate::flux::{FluxTicks, NS_PER_TICK};
use crate::{Floppy, FloppyBitData, FloppyType, OriginalTrackType, TrackLength};

use anyhow::{Context, Result, bail};
use binrw::io::Cursor;
use binrw::{BinRead, binrw};
use log::*;

/// Initial A2R file header
#[binrw]
#[brw(little, magic = b"A2R2\xFF\n\r\n")]
struct A2RHeader {}

/// Standardized chunk header
#[binrw]
#[brw(little)]
#[derive(Debug)]
struct A2RChunkHeader {
    /// ASCII chunk identifier
    pub id: [u8; 4],

    /// Chunk size in bytes
    pub size: u32,
}

/// Disk type
#[binrw]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum A2RDiskType {
    /// 1 = 5.25″
    #[brw(magic = 1u8)]
    FiveQ,
    /// 2 = 3.5"
    #[brw(magic = 2u8)]
    ThreeH,
}

/// INFO chunk (minus header)
#[binrw]
#[brw(little)]
#[derive(Debug)]
struct A2RChunkInfo {
    pub version: u8,
    #[br(args { count: 32 }, map = |s: Vec<u8>| String::from_utf8_lossy(&s).to_string())]
    #[bw(map = |s: &String| s.as_bytes().to_vec(), pad_size_to = 32)]
    pub creator: String,
    pub disktype: A2RDiskType,
    pub writeprotect: u8,
    pub synchronized: u8,
    pub hard_sectors: u8,
}

#[binrw]
#[derive(Debug, PartialEq, Eq)]
enum A2RCaptureType {
    #[brw(magic = 1u8)]
    Timing,
    #[brw(magic = 2u8)]
    Bits,
    #[brw(magic = 3u8)]
    XTiming,
}

#[binrw]
#[brw(little)]
enum A2RCaptureEntry {
    Capture(A2RCapture),
    #[brw(magic = b"\xFF")]
    End,
}

#[binrw]
#[brw(little)]
struct A2RCapture {
    location: u8,
    capture_type: A2RCaptureType,
    capture_size: u32,
    loop_point: u32,
    #[br(count = capture_size)]
    capture: Vec<u8>,
}

impl A2RCapture {
    pub(super) fn get_track(&self) -> usize {
        usize::from(self.location >> 1)
    }

    pub(super) fn get_side(&self) -> usize {
        usize::from(self.location & 1)
    }
}

/// The transitions on each side of the index among which `read_capture_turn()` looks for the end
/// of the turn
const FOLD_WINDOW: usize = 512;

/// The intervals compared to find the end of the turn
const FOLD_COMPARE: usize = 2048;

/// Gets the flux transitions of one turn of an A2R timing capture, which runs on past a turn.
/// `ps_per_tick` is the length of its ticks in picoseconds and `turn` the ticks from its start to
/// the index (0: unknown, the whole capture is taken).
///
/// The index gives the end of the turn only to a few bit cells, and a turn cut there would break
/// the sector across it. The turn ends instead at the transition near the index after which the
/// intervals best repeat those after the first transition: that transition is the first one again.
pub(super) fn read_capture_turn(
    capture: &[u8],
    ps_per_tick: u64,
    turn: u64,
) -> Result<Vec<FluxTicks>> {
    let mut intervals = vec![];
    let mut pulse = 0;
    for &b in capture {
        pulse += u64::from(b);
        if b != 255 {
            intervals.push(pulse);
            pulse = 0;
        }
    }
    let (start, end) = find_turn(&intervals, turn).unwrap_or((0, intervals.len()));

    let ps_per_flux_tick = NS_PER_TICK as u64 * 1000;
    let mut transitions = vec![];
    let mut time = 0;
    let mut flux_time = 0;
    for &interval in &intervals[start..end] {
        time += interval;
        let next = (time * ps_per_tick + ps_per_flux_tick / 2) / ps_per_flux_tick;
        transitions.push(FluxTicks::try_from(next - flux_time).context("Transition too long")?);
        flux_time = next;
    }
    Ok(transitions)
}

/// Finds the intervals of the turn after the first transition of a capture, `turn` ticks long
/// from the index: from the second interval to the one that ends on the first transition again.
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
    let lowest = index.saturating_sub(FOLD_WINDOW).max(1);
    let highest = index + FOLD_WINDOW;
    let compare = FOLD_COMPARE.min(intervals.len().checked_sub(highest + 2)?);
    if compare < FOLD_COMPARE / 8 {
        return None;
    }
    let difference = |end: usize| -> u64 {
        (0..compare)
            .map(|i| intervals[end + 1 + i].abs_diff(intervals[1 + i]).pow(2))
            .sum()
    };
    let end = (lowest..=highest).min_by_key(|&end| difference(end))?;
    Some((1, end + 1))
}

/// Applesauce A2R v2.x image file loader
pub struct A2Rv2 {}

impl A2Rv2 {
    fn parse_meta(meta: &str) -> HashMap<&str, &str> {
        let mut result = HashMap::new();

        for l in meta.lines() {
            let Some((k, v)) = l.split_once('\t') else {
                continue;
            };
            result.insert(k, v);
        }

        result
    }
}

impl FloppyImageLoader for A2Rv2 {
    fn load(data: &[u8], filename: Option<&str>) -> Result<FloppyBitData> {
        let mut cursor = Cursor::new(data);
        let _header = A2RHeader::read(&mut cursor)?;

        let mut info = None;
        let mut meta = String::new();
        let mut captures = vec![];

        // Parse chunks from file
        while let Ok(chunk) = A2RChunkHeader::read(&mut cursor) {
            let startpos = cursor.position();

            match &chunk.id {
                b"INFO" => info = Some(A2RChunkInfo::read(&mut cursor)?),
                b"STRM" => {
                    while let A2RCaptureEntry::Capture(capture) =
                        A2RCaptureEntry::read(&mut cursor)?
                    {
                        if capture.capture_type != A2RCaptureType::Timing {
                            continue;
                        }

                        captures.push(capture);
                    }
                }
                b"META" => {
                    let mut metaraw = vec![0u8; chunk.size as usize];
                    cursor.read_exact(&mut metaraw)?;
                    meta = String::from_utf8_lossy(&metaraw).to_string();
                }
                _ => {
                    warn!(
                        "Found unsupported chunk '{}', skipping",
                        String::from_utf8_lossy(&chunk.id)
                    );
                }
            }

            // Always consume the amount of bytes the chunk header reports
            cursor.seek(SeekFrom::Start(startpos + u64::from(chunk.size)))?;
        }

        let info = info.context("No INFO chunk in file")?;
        if info.disktype != A2RDiskType::ThreeH {
            bail!("Image is not of a 3.5 inch disk");
        }
        let metadata = Self::parse_meta(&meta);
        let title = metadata
            .get("title")
            .copied()
            .unwrap_or_else(|| filename.unwrap_or_default());

        let mut img = FloppyBitData::new_empty(
            if captures.iter().any(|c| c.get_side() > 0) {
                FloppyType::Mac800K
            } else {
                FloppyType::Mac400K
            },
            title,
        );

        // Fill metadata
        for (k, v) in metadata {
            img.set_metadata(k, v);
        }

        for capture in captures {
            let side = capture.get_side();
            let track = capture.get_track();
            if let TrackLength::Transitions(t) = img.get_track_length(side, track)
                && t > 0
            {
                // Multiple captures encountered, we just use the first and hope it's good.
                continue;
            }
            img.origtracktype[side][track] = OriginalTrackType::RawFlux;
            // The loop point is in ticks of 125 ns (A2R 2 reference, STRM chunk)
            let turn = read_capture_turn(&capture.capture, 125_000, u64::from(capture.loop_point))?;
            for transition in turn {
                img.push_flux(side, track, transition);
            }
        }

        Ok(img)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn of `count` pseudo-random intervals of 16 to 47 ticks
    fn make_turn(count: usize) -> Vec<u8> {
        let mut seed = 1u32;
        (0..count)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                16 + (seed >> 16) as u8 % 32
            })
            .collect()
    }

    /// A capture of a turn and a half, as bytes
    fn make_capture(turn: &[u8]) -> Vec<u8> {
        turn.iter()
            .chain(&turn[..turn.len() / 2])
            .copied()
            .collect()
    }

    fn sum_ticks(turn: &[u8]) -> u64 {
        turn.iter().map(|&t| u64::from(t)).sum()
    }

    #[test]
    fn capture_turn_ends_where_the_capture_repeats() {
        let turn = make_turn(6000);
        let capture = make_capture(&turn);
        let ticks = sum_ticks(&turn);
        // An index a few cells off either way
        for index in [ticks - 70, ticks, ticks + 70] {
            let got = read_capture_turn(&capture, 125_000, index).unwrap();
            let expected: Vec<FluxTicks> = turn[1..]
                .iter()
                .chain(&turn[..1])
                .map(|&t| FluxTicks::from(t))
                .collect();
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn capture_turn_at_another_resolution() {
        // 62.5 ns ticks: half as many flux ticks, rounded over the turn and not interval by interval
        let turn = make_turn(6000);
        let ticks = sum_ticks(&turn);
        let got = read_capture_turn(&make_capture(&turn), 62_500, ticks).unwrap();
        assert_eq!(got.len(), turn.len());
        let total: FluxTicks = got.iter().sum();
        assert!(u64::try_from(total).unwrap().abs_diff(ticks / 2) <= 1);
    }

    #[test]
    fn capture_without_index_is_taken_whole() {
        let turn = make_turn(1000);
        let got = read_capture_turn(&make_capture(&turn), 125_000, 0).unwrap();
        assert_eq!(got.len(), 1500);
    }
}
