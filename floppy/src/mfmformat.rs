//! Reads the sectors back from an MFM bitstream of a 720K, 1.44MB or 2.88MB disk, in the IBM
//! format: on each track, 9 (720K), 18 (1.44MB) or 36 (2.88MB) sectors of 512 bytes, each an ID
//! field (C, H, R, N) and a data field, both behind three A1 sync marks with a missing clock bit
//! and checked by a CRC.

use anyhow::{Result, bail};

use crate::{Floppy, FloppyBitData, FloppyType, TrackType};

/// A1 with the clock bit between bits 4 and 5 missing, as the cells read it
const SYNC: u16 = 0x4489;
/// The mark of an ID field
const ID_MARK: u8 = 0xFE;
/// The marks of a data field, and of a deleted data field
const DATA_MARKS: [u8; 2] = [0xFB, 0xF8];
/// The cells from the end of an ID field to its data field's mark: past the gap after the ID,
/// a data mark belongs to another sector
const DATA_MARK_WITHIN: usize = 64 * 16;

const SECTOR_SIZE: usize = 512;
/// The N of a 512-byte sector: 128 << N bytes
const SECTOR_SIZE_CODE: u8 = 2;

const CRC: crc::Crc<u16> = crc::Crc::<u16>::new(&crc::CRC_16_IBM_3740);

/// The data of every sector of a disk of the type `format`, in logical order: track, then
/// side, then sector. Fails if a sector can't be read: the image would lose it.
pub fn decode(image: &FloppyBitData, format: FloppyType) -> Result<Vec<u8>> {
    if !format.is_mfm() {
        bail!("Not an MFM disk: {}", format);
    }
    let tracks = image.get_track_count();
    let per_track = format.get_sectors_on_track(0);
    let mut data = vec![0; format.get_logical_size()];
    for track in 0..tracks {
        for side in 0..2 {
            if image.get_track_type(side, track) != TrackType::Bitstream {
                bail!("Track {} side {} is not a bitstream", track, side);
            }
            let mut found = vec![false; per_track];
            let first = (track * 2 + side) * per_track;
            let cells = image.read_track_cells(side, track);
            for (sector, contents) in find_sectors(&cells, side, track, per_track) {
                if found[sector] {
                    continue;
                }
                found[sector] = true;
                data[(first + sector) * SECTOR_SIZE..][..SECTOR_SIZE].copy_from_slice(&contents);
            }
            if let Some(missing) = found.iter().position(|&f| !f) {
                bail!(
                    "Track {} side {}: sector {} can't be read",
                    track,
                    side,
                    missing + 1
                );
            }
        }
    }
    Ok(data)
}

/// A track holds MFM sectors
pub fn has_sectors(image: &FloppyBitData, side: usize, track: usize) -> bool {
    !find_sectors(&image.read_track_cells(side, track), side, track, 18).is_empty()
}

/// The data bits of the 16 cells at `at`, None past the end
fn read_byte(cells: &[bool], at: usize) -> Option<u8> {
    let cells = cells.get(at..at + 16)?;
    Some(
        cells
            .chunks(2)
            .fold(0, |byte, cell| (byte << 1) | u8::from(cell[1])),
    )
}

/// The `count` bytes at `at`
fn read_bytes(cells: &[bool], at: usize, count: usize) -> Option<Vec<u8>> {
    (0..count).map(|i| read_byte(cells, at + i * 16)).collect()
}

/// The 16 cells at `at` as they are, clock bits included
fn read_cells(cells: &[bool], at: usize) -> Option<u16> {
    let cells = cells.get(at..at + 16)?;
    Some(cells.iter().fold(0, |w, &c| (w << 1) | u16::from(c)))
}

/// The CRC of a field is right: over the three A1, the mark, the field and the CRC
fn crc_ok(mark: u8, field: &[u8]) -> bool {
    let mut digest = CRC.digest();
    digest.update(&[0xA1, 0xA1, 0xA1, mark]);
    digest.update(field);
    digest.finalize() == 0
}

/// The sectors of a track with a good ID and data: their index from 0 and their data
fn find_sectors(
    cells: &[bool],
    side: usize,
    track: usize,
    per_track: usize,
) -> Vec<(usize, Vec<u8>)> {
    let mut out = vec![];
    // The sector of the last good ID field, and the cell its data mark must come before
    let mut id: Option<(usize, usize)> = None;
    let mut shift = 0u16;
    let mut i = 0;
    while i < cells.len() {
        shift = (shift << 1) | u16::from(cells[i]);
        i += 1;
        if shift != SYNC {
            continue;
        }
        // Two more sync marks, then the mark of the field
        let mut at = i;
        let mut syncs = 1;
        while syncs < 3 && read_cells(cells, at) == Some(SYNC) {
            syncs += 1;
            at += 16;
        }
        if syncs < 3 {
            continue;
        }
        let Some(mark) = read_byte(cells, at) else {
            break;
        };
        at += 16;
        if mark == ID_MARK {
            id = None;
            // C, H, R, N and the CRC
            if let Some(field) = read_bytes(cells, at, 6)
                && crc_ok(mark, &field)
                && usize::from(field[0]) == track
                && usize::from(field[1]) == side
                && (1..=per_track).contains(&usize::from(field[2]))
                && field[3] == SECTOR_SIZE_CODE
            {
                id = Some((usize::from(field[2]) - 1, at + 6 * 16 + DATA_MARK_WITHIN));
            }
            i = at;
        } else if DATA_MARKS.contains(&mark) {
            if let Some((sector, before)) = id.take()
                && at <= before
                && let Some(field) = read_bytes(cells, at, SECTOR_SIZE + 2)
                && crc_ok(mark, &field)
            {
                out.push((sector, field[..SECTOR_SIZE].to_vec()));
                i = at + (SECTOR_SIZE + 2) * 16;
            } else {
                i = at;
            }
        } else {
            i = at;
        }
        shift = 0;
    }
    out
}

#[cfg(all(test, feature = "fluxfox"))]
mod tests {
    use super::*;
    use crate::FloppySectorData;

    #[test]
    fn sectors_read_back_as_written() {
        let mut rng = rand::rng();
        for format in [
            FloppyType::Mfm144M,
            FloppyType::Mfm720K,
            FloppyType::Mfm288M,
        ] {
            let data: Vec<u8> = (0..format.get_logical_size())
                .map(|_| rand::Rng::random(&mut rng))
                .collect();
            let image = FloppySectorData::new(&data, "").unwrap().encode().unwrap();
            assert_eq!(image.get_type(), format);
            assert_eq!(
                image.get_track_length(0, 0),
                crate::TrackLength::Bits(format.get_approx_track_length(0))
            );
            assert!(decode(&image, format).unwrap() == data);
        }
    }

    #[test]
    fn a_double_density_disk_formatted_as_720k_reads_as_720k() {
        let data: Vec<u8> = (0..FloppyType::Mfm720K.get_logical_size())
            .map(|i| (i / 512) as u8)
            .collect();
        let mfm = FloppySectorData::new(&data, "").unwrap().encode().unwrap();
        // An 800K disk the guest formats as 720K: its tracks take the length of the MFM ones
        let mut image = FloppyBitData::new(FloppyType::Mac800K, "");
        for side in 0..2 {
            for track in 0..80 {
                let crate::TrackLength::Bits(len) = mfm.get_track_length(side, track) else {
                    unreachable!()
                };
                image.set_actual_track_length(side, track, len);
                for i in 0..len {
                    image.set_track_bit(side, track, i, mfm.get_track_bit(side, track, i));
                }
            }
        }
        assert_eq!(image.formatted_type(), FloppyType::Mfm720K);
        assert!(image.decode().unwrap().data == data);
        // Not formatted: it stays an 800K disk
        let blank = FloppyBitData::new(FloppyType::Mac800K, "");
        assert_eq!(blank.formatted_type(), FloppyType::Mac800K);
    }

    #[test]
    fn a_damaged_sector_fails_the_decode() {
        let format = FloppyType::Mfm144M;
        let data = vec![0x5A; format.get_logical_size()];
        let mut image = FloppySectorData::new(&data, "").unwrap().encode().unwrap();
        // Flip bits all along a track: some sector's CRC fails
        for i in (0..150_000).step_by(1000) {
            let bit = image.get_track_bit(1, 7, i);
            image.set_track_bit(1, 7, i, !bit);
        }
        let e = decode(&image, format).unwrap_err();
        assert!(e.to_string().starts_with("Track 7 side 1: sector"), "{}", e);
    }
}
