//! PCE PFI format
//! Flux format
//! http://www.hampa.ch/pce/index.html

use std::collections::HashMap;
use std::io::{Seek, SeekFrom};

use super::FloppyImageLoader;
use super::turn::convert_turn;
use crate::flux::NS_PER_TICK;
use crate::{Floppy, FloppyBitData, FloppyType, OriginalTrackType, TrackLength};

use anyhow::{Context, Result, bail};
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

        // The clock rate and the data of each track, and its index positions in clocks
        let mut tracks: HashMap<(usize, usize), (u32, &[u8])> = HashMap::new();
        let mut indices: HashMap<(usize, usize), Vec<u64>> = HashMap::new();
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
                            &data[startpos as usize..(startpos as usize + chunk.size as usize)],
                        ),
                    );
                }
                b"INDX" => {
                    let positions =
                        &data[startpos as usize..(startpos as usize + chunk.size as usize)];
                    indices.insert(
                        (cur_side, cur_track),
                        positions
                            .chunks_exact(4)
                            .map(|p| u64::from(read_be(p)))
                            .collect(),
                    );
                }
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

            let mut intervals = vec![];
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
                intervals.push(u64::from(pulse));
                p += size;
            }
            // A capture of more than a turn gives the next index
            let turn = match indices.get(&(side, track)).map(Vec::as_slice) {
                Some([first, second, ..]) => second.saturating_sub(*first),
                _ => 0,
            };
            let transitions = convert_turn(&intervals, turn, TICKS_PER_SECOND, u64::from(clock))
                .with_context(|| format!("Side {} track {}", side, track))?;
            for transition in transitions {
                img.push_flux(side, track, transition);
            }
        }

        Ok(img)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flux::FluxTicks;

    /// A chunk: its ID, size, payload and CRC
    fn make_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut chunk = id.to_vec();
        chunk.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        chunk.extend_from_slice(payload);
        let crc = crc::Crc::<u32>::new(&CRC_PFI).checksum(&chunk);
        chunk.extend_from_slice(&crc.to_be_bytes());
        chunk
    }

    /// Pulse lengths as PCE writes them, in the shortest code
    fn encode_pulses(pulses: &[u32]) -> Vec<u8> {
        let mut data = vec![];
        for &pulse in pulses {
            let bytes = pulse.to_be_bytes();
            match pulse {
                0..8 => data.extend_from_slice(&[4, pulse as u8]),
                8..256 => data.push(pulse as u8),
                256..1024 => data.extend_from_slice(&[4 | (pulse >> 8) as u8, pulse as u8]),
                1024..0x10000 => data.extend_from_slice(&[1, bytes[2], bytes[3]]),
                0x10000..0x100_0000 => data.extend_from_slice(&[2, bytes[1], bytes[2], bytes[3]]),
                _ => data.extend_from_slice(&[3, bytes[0], bytes[1], bytes[2], bytes[3]]),
            }
        }
        data
    }

    /// A PFI image of track 0 side 0
    fn make_image(clock: u32, indices: &[u32], pulses: &[u32]) -> Vec<u8> {
        let mut track = vec![];
        for value in [0, 0, clock] {
            track.extend_from_slice(&value.to_be_bytes());
        }
        let positions: Vec<u8> = indices.iter().flat_map(|i| i.to_be_bytes()).collect();
        let mut image = make_chunk(b"PFI ", &[0; 4]);
        image.extend(make_chunk(b"TRAK", &track));
        if !indices.is_empty() {
            image.extend(make_chunk(b"INDX", &positions));
        }
        image.extend(make_chunk(b"DATA", &encode_pulses(pulses)));
        image.extend(make_chunk(b"END ", &[]));
        image
    }

    fn load_track(image: &[u8]) -> Result<Vec<FluxTicks>> {
        let img = PFI::load(image, None)?;
        let TrackLength::Transitions(count) = img.get_track_length(0, 0) else {
            bail!("No flux track");
        };
        Ok((0..count)
            .map(|i| img.get_track_transition(0, 0, i))
            .collect())
    }

    #[test]
    fn pulses_of_every_code_from_the_first_byte() {
        let pulses = [2000, 300, 70_000, 20_000_000, 5, 40, 255, 1000, 65_535, 32];
        let got = load_track(&make_image(8_000_000, &[], &pulses)).unwrap();
        let expected: Vec<FluxTicks> = pulses.iter().map(|&p| p as FluxTicks).collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn pulse_too_long() {
        assert!(load_track(&make_image(8_000_000, &[], &[32, 3_000_000_000, 32])).is_err());
    }

    #[test]
    fn capture_at_16_mhz() {
        // Halves of odd lengths round over the track, not pulse by pulse
        let got = load_track(&make_image(16_000_000, &[], &[64, 33, 33, 64])).unwrap();
        assert_eq!(got, [32, 17, 16, 32]);
    }

    #[test]
    fn capture_of_two_turns_gives_one() {
        let mut seed = 1u32;
        let turn: Vec<u32> = (0..6000)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                16 + (seed >> 16) % 32
            })
            .collect();
        let length: u32 = turn.iter().sum();
        let pulses: Vec<u32> = turn.iter().chain(&turn).copied().collect();
        // The index a few cells off
        let got = load_track(&make_image(
            8_000_000,
            &[0, length + 50, 2 * length],
            &pulses,
        ))
        .unwrap();
        let expected: Vec<FluxTicks> = turn[1..]
            .iter()
            .chain(&turn[..1])
            .map(|&p| p as FluxTicks)
            .collect();
        assert_eq!(got, expected);
    }
}
