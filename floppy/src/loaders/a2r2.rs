//! Applesauce A2R version 2 file format
//! Raw capture and solved flux format
//! https://applesaucefdc.com/a2r/

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};

use super::FloppyImageLoader;
use super::turn::{Capture, convert_turns};
use crate::flux::NS_PER_TICK;
use crate::{FloppyBitData, FloppyType, OriginalTrackType};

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

/// Reads the times between the flux transitions of an A2R timing capture, in its ticks: a byte
/// of 255 adds to the next one
pub(super) fn read_capture_intervals(capture: &[u8]) -> Vec<u64> {
    let mut intervals = vec![];
    let mut pulse = 0;
    for &b in capture {
        pulse += u64::from(b);
        if b != 255 {
            intervals.push(pulse);
            pulse = 0;
        }
    }
    intervals
}

/// Puts the captures of each track on its track, as flux: all their whole turns (see
/// `convert_turns()`). `ps_per_tick` is the length of their ticks in picoseconds.
pub(super) fn put_captures(
    img: &mut FloppyBitData,
    tracks: &BTreeMap<(usize, usize), Vec<Capture>>,
    ps_per_tick: u64,
) -> Result<()> {
    for (&(side, track), captures) in tracks {
        img.origtracktype[side][track] = OriginalTrackType::RawFlux;
        let (transitions, turns) = convert_turns(captures, ps_per_tick, NS_PER_TICK as u64 * 1000)?;
        for transition in transitions {
            img.push_flux(side, track, transition);
        }
        img.set_flux_turns(side, track, turns);
    }
    Ok(())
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
                        if capture.capture_type == A2RCaptureType::Bits {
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

        // The timing captures of each track, in the order of the file. The loop point is the
        // index, in ticks of 125 ns (A2R 2 reference, STRM chunk).
        let mut tracks: BTreeMap<_, Vec<Capture>> = BTreeMap::new();
        for capture in captures {
            tracks
                .entry((capture.get_side(), capture.get_track()))
                .or_default()
                .push(Capture {
                    intervals: read_capture_intervals(&capture.capture),
                    turn: u64::from(capture.loop_point),
                });
        }
        put_captures(&mut img, &tracks, 125_000)?;

        Ok(img)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flux::FluxTicks;

    #[test]
    fn long_intervals_carry_over_bytes_of_255() {
        assert_eq!(
            read_capture_intervals(&[20, 255, 10, 255, 255, 0, 30]),
            [20, 265, 510, 30]
        );
    }

    #[test]
    fn captures_at_another_resolution() {
        // 62.5 ns ticks: half as many flux ticks, rounded over the turn and not interval by interval
        let mut seed = 1u32;
        let once: Vec<u64> = (0..6000)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                16 + u64::from(seed >> 16) % 32
            })
            .collect();
        let intervals = once.repeat(2);
        let turn: u64 = once.iter().sum();
        let mut tracks = BTreeMap::new();
        tracks.insert((0, 0), vec![Capture { intervals, turn }]);
        let mut img = FloppyBitData::new_empty(FloppyType::Mac400K, "");
        put_captures(&mut img, &tracks, 62_500).unwrap();
        let got: Vec<FluxTicks> = (0..6000)
            .map(|i| img.get_track_transition(0, 0, i))
            .collect();
        let total: FluxTicks = got.iter().sum();
        assert!(u64::try_from(total).unwrap().abs_diff(turn / 2) <= 1);
    }
}
