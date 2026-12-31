//! PCE PFI format
//! Flux format
//! http://www.hampa.ch/pce/index.html

use std::collections::HashMap;
use std::io::{Seek, SeekFrom};

use super::FloppyImageLoader;
use crate::flux::{FluxTicks, NS_PER_TICK};
use crate::{Floppy, FloppyBitData, FloppyType, OriginalTrackType, TrackLength};

use anyhow::{Result, bail};
use binrw::io::Cursor;
use binrw::{BinRead, binrw};
use log::*;

const CRC_PFI: crc::Algorithm<u32> = crc::Algorithm {
    width: 32,
    poly: 0x1edc6f41,
    init: 0,
    refin: false,
    refout: false,
    xorout: 0,
    check: 0,
    residue: 0,
};

/// Standardized chunk header
#[binrw]
#[brw(big)]
#[derive(Debug)]
struct ChunkHeader {
    /// ASCII chunk identifier
    pub id: [u8; 4],

    /// Chunk size in bytes
    pub size: u32,
}

/// Standardized chunk tail
#[binrw]
#[brw(big)]
#[derive(Debug)]
#[allow(dead_code)]
struct ChunkTail {
    pub crc: u32,
}

/// File header chunk payload
#[binrw]
#[brw(big)]
#[derive(Debug)]
#[allow(dead_code)]
struct PayloadHeader {
    pub version: u8,
}

/// Track header
#[binrw]
#[brw(big)]
#[derive(Debug)]
struct PayloadTrack {
    pub track: u32,
    pub head: u32,
    pub clock: u32,
}

/// PCE PFI image format loader
pub struct PFI {}

/// Flux ticks in a second
const TICKS_PER_SECOND: u64 = 1_000_000_000 / NS_PER_TICK as u64;

/// Reads a big-endian number
fn read_be(bytes: &[u8]) -> u32 {
    let mut value = 0;
    for &b in bytes {
        value = value << 8 | u32::from(b);
    }
    value
}

impl FloppyImageLoader for PFI {
    fn load(data: &[u8], filename: Option<&str>) -> Result<FloppyBitData> {
        let mut cursor = Cursor::new(data);

        // The clock rate and the data of each track
        let mut tracks: HashMap<(usize, usize), (u32, &[u8])> = HashMap::new();
        let mut cur_track = 0;
        let mut cur_side = 0;
        let mut cur_clock = 0;
        let mut saw_header = false;

        // Parse chunks from file
        while let Ok(chunk) = ChunkHeader::read(&mut cursor) {
            let startpos = cursor.position();

            // Check CRC of the entire chunk
            let checksum = crc::Crc::<u32>::new(&CRC_PFI).checksum(
                &data[(startpos as usize - 8)..(startpos as usize + chunk.size as usize)],
            );
            let chunk_checksum = u32::from_be_bytes(
                data[(startpos as usize + chunk.size as usize)
                    ..(startpos as usize + chunk.size as usize + 4)]
                    .try_into()?,
            );
            if checksum != chunk_checksum {
                bail!(
                    "Checksum for chunk '{}' incorrect, saw {:08X}, expected {:08X}",
                    String::from_utf8_lossy(&chunk.id),
                    chunk_checksum,
                    checksum
                );
            }

            if &chunk.id != b"PFI " && !saw_header {
                bail!("File header not found");
            }

            match &chunk.id {
                b"PFI " => {
                    saw_header = true;
                }
                b"TRAK" => {
                    let payload = PayloadTrack::read(&mut cursor)?;

                    cur_track = payload.track as usize;
                    cur_side = payload.head as usize;
                    cur_clock = payload.clock;
                    if cur_clock == 0 {
                        bail!("No clock rate on side {} track {}", cur_side, cur_track);
                    }
                }
                b"TEXT" => (),
                b"DATA" => {
                    tracks.insert(
                        (cur_side, cur_track),
                        (
                            cur_clock,
                            &data[(startpos as usize + 8)
                                ..(startpos as usize + chunk.size as usize)],
                        ),
                    );
                }
                b"INDX" => (),
                b"END " => break,
                _ => {
                    warn!(
                        "Found unsupported chunk '{}', skipping",
                        String::from_utf8_lossy(&chunk.id)
                    );
                }
            }

            // Always consume the amount of bytes the chunk header reports
            cursor.seek(SeekFrom::Start(startpos + u64::from(chunk.size) + 4))?;
        }

        let mut img = FloppyBitData::new_empty(
            if tracks.keys().any(|&(s, _t)| s > 0) {
                FloppyType::Mac800K
            } else {
                FloppyType::Mac400K
            },
            filename.unwrap_or_default(),
        );

        // Fill tracks
        for ((side, track), (clock, data)) in tracks {
            if let TrackLength::Transitions(t) = img.get_track_length(side, track)
                && t > 0
            {
                // Multiple captures encountered, we just use the first and hope it's good.
                continue;
            }
            img.origtracktype[side][track] = OriginalTrackType::RawFlux;

            // The time from the start of the track, in clocks of the capture and in flux ticks:
            // each pulse takes the ticks to its end, so that rounding doesn't add up
            let mut clocks: u64 = 0;
            let mut ticks: u64 = 0;
            let mut p = 0;
            while p < data.len() {
                let code = data[p];
                // Codes 01-03 are followed by a pulse length of 2-4 bytes, 04-07 by its low byte
                let size = match code {
                    0 => bail!(
                        "Invalid 00 in side {}, track {}, position {}",
                        side,
                        track,
                        p
                    ),
                    1..=3 => usize::from(code) + 2,
                    4..=7 => 2,
                    _ => 1,
                };
                let Some(bytes) = data.get(p..p + size) else {
                    bail!(
                        "Pulse cut short: side {}, track {}, position {}",
                        side,
                        track,
                        p
                    );
                };
                let pulse = match code {
                    1..=3 => read_be(&bytes[1..]),
                    4..=7 => u32::from(code - 4) << 8 | u32::from(bytes[1]),
                    _ => u32::from(code),
                };
                clocks += u64::from(pulse);
                let end = (clocks * TICKS_PER_SECOND + u64::from(clock) / 2) / u64::from(clock);
                let Ok(transition) = FluxTicks::try_from(end - ticks) else {
                    bail!(
                        "Transition too long: side {}, track {}, position {}",
                        side,
                        track,
                        p
                    );
                };
                img.push_flux(side, track, transition);
                ticks = end;
                p += size;
            }
        }

        Ok(img)
    }
}
