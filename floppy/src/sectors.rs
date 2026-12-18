//! A floppy as its sectors, the second form of floppy data

#[cfg(feature = "fluxfox")]
use crate::loaders::FloppyImageLoader;
#[cfg(feature = "fluxfox")]
use crate::loaders::fluxfox::Fluxfox;
use crate::macformat::MacFormatEncoder;
use crate::{FLOPPY_MAX_TRACKS, FloppyBitData, FloppyType, twiggy};

use std::ops::Range;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use strum::IntoEnumIterator;

/// The bytes of the tag of a sector
const TAG_SIZE: usize = 12;

/// The content of a floppy in memory, as the data of its sectors
///
/// This is what a drive that reads and writes blocks works on, such as the UniDisk 3.5, and what
/// the sector image formats (raw, DiskCopy 4.2, 2IMG) store. It holds no bit cells: what only the
/// tracks hold, such as copy protection, isn't there. A track can be unformatted, as on a blank
/// disk: it has no sectors, and a drive can't read or write there until the guest formats it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloppySectorData {
    /// The type of the disk, which says how many sectors it has
    pub floppy_type: FloppyType,
    /// The data of every sector, in logical order: track, then side, then sector. On a Mac
    /// disk this is also the order of the blocks of a ProDOS disk. On a Twiggy disk, side 0 of
    /// every track comes before side 1.
    pub data: Vec<u8>,
    /// The 12-byte tags of every sector of a GCR disk, in the same order. Empty for an MFM
    /// disk, or a GCR disk whose image has no tags.
    pub tags: Vec<u8>,
    /// The name of the disk
    pub title: String,
    /// Which tracks are formatted, in the order of their data: side 0 of track 0, then side 1 if
    /// the type has two sides, then track 1, and so on. On a Twiggy disk, side 0 of every track,
    /// then side 1. The data of an unformatted track is zeros, and means nothing.
    formatted: Vec<bool>,
}

impl FloppySectorData {
    /// The sectors of `data`, a formatted disk of the type of its size, without tags
    pub fn new(data: &[u8], title: &str) -> Result<Self> {
        let Some(floppy_type) = FloppyType::iter().find(|t| t.get_logical_size() == data.len())
        else {
            bail!("Invalid disk size: {} bytes", data.len())
        };
        Ok(Self {
            floppy_type,
            data: data.to_vec(),
            tags: vec![],
            title: title.to_owned(),
            formatted: vec![
                true;
                floppy_type.get_track_count() * floppy_type.get_formatted_sides()
            ],
        })
    }

    /// A blank disk of the type `floppy_type`: no track is formatted
    pub fn new_blank(floppy_type: FloppyType, title: &str) -> Self {
        Self {
            floppy_type,
            data: vec![0; floppy_type.get_logical_size()],
            tags: vec![],
            title: title.to_owned(),
            formatted: vec![
                false;
                floppy_type.get_track_count() * floppy_type.get_formatted_sides()
            ],
        }
    }

    /// Formats the whole disk as the type `floppy_type`, whatever it was: every sector is zeros,
    /// and its tag if the disk has tags
    pub fn format(&mut self, floppy_type: FloppyType) {
        let has_tags = !self.tags.is_empty();
        *self = Self::new_blank(floppy_type, &self.title);
        if has_tags {
            self.tags = vec![0; floppy_type.get_sector_count() * TAG_SIZE];
        }
        self.formatted.fill(true);
    }

    /// The side and the track of the entry `i` of `formatted`
    fn track_at(&self, i: usize) -> (usize, usize) {
        if self.floppy_type == FloppyType::Twiggy {
            return (i / twiggy::TRACKS, i % twiggy::TRACKS);
        }
        let sides = self.floppy_type.get_formatted_sides();
        (i % sides, i / sides)
    }

    /// The entry of a side of a track in `formatted`, None past the sides or tracks of the type
    fn track_index(&self, side: usize, track: usize) -> Option<usize> {
        let sides = self.floppy_type.get_formatted_sides();
        if side >= sides || track >= self.floppy_type.get_track_count() {
            return None;
        }
        Some(match self.floppy_type {
            FloppyType::Twiggy => side * twiggy::TRACKS + track,
            _ => track * sides + side,
        })
    }

    /// The sectors of a side of a track, counted in logical order from the start of the disk
    pub fn track_sectors(&self, side: usize, track: usize) -> Option<Range<usize>> {
        let first = (0..self.track_index(side, track)?)
            .map(|i| self.floppy_type.get_sectors_on_track(self.track_at(i).1))
            .sum();
        Some(first..first + self.floppy_type.get_sectors_on_track(track))
    }

    /// A side of a track is formatted
    pub fn is_track_formatted(&self, side: usize, track: usize) -> bool {
        self.track_index(side, track)
            .is_some_and(|i| self.formatted[i])
    }

    /// Makes a 400K disk an 800K one, whose side 1 isn't formatted
    fn add_side_1(&mut self) {
        let mut disk = Self::new_blank(FloppyType::Mac800K, &self.title);
        if !self.tags.is_empty() {
            disk.tags = vec![0; disk.floppy_type.get_sector_count() * TAG_SIZE];
        }
        let size = self.floppy_type.get_sector_size();
        for track in 0..FLOPPY_MAX_TRACKS {
            let (Some(from), Some(to), Some(i)) = (
                self.track_sectors(0, track),
                disk.track_sectors(0, track),
                disk.track_index(0, track),
            ) else {
                continue;
            };
            disk.formatted[i] = self.is_track_formatted(0, track);
            disk.data[to.start * size..to.end * size]
                .copy_from_slice(&self.data[from.start * size..from.end * size]);
            if !self.tags.is_empty() {
                disk.tags[to.start * TAG_SIZE..to.end * TAG_SIZE]
                    .copy_from_slice(&self.tags[from.start * TAG_SIZE..from.end * TAG_SIZE]);
            }
        }
        *self = disk;
    }

    /// Formats a side of a track: its sectors, and their tags if the disk has tags, are zeros. A
    /// 400K disk becomes an 800K one when its side 1 is formatted.
    pub fn format_track(&mut self, side: usize, track: usize) {
        if side == 1 && self.floppy_type == FloppyType::Mac400K {
            self.add_side_1();
        }
        let (Some(i), Some(sectors)) = (
            self.track_index(side, track),
            self.track_sectors(side, track),
        ) else {
            return;
        };
        self.formatted[i] = true;
        let size = self.floppy_type.get_sector_size();
        self.data[sectors.start * size..sectors.end * size].fill(0);
        if !self.tags.is_empty() {
            self.tags[sectors.start * TAG_SIZE..sectors.end * TAG_SIZE].fill(0);
        }
    }

    /// The sector `sector`, counted in logical order from the start of the disk, is on a
    /// formatted track
    pub fn is_sector_formatted(&self, sector: usize) -> bool {
        let mut end = 0;
        for (i, &formatted) in self.formatted.iter().enumerate() {
            let (_, track) = self.track_at(i);
            end += self.floppy_type.get_sectors_on_track(track);
            if sector < end {
                return formatted;
            }
        }
        false
    }

    /// Fails if a track isn't formatted: a sector image can't say so
    pub fn check_formatted(&self) -> Result<()> {
        if let Some(i) = self.formatted.iter().position(|&formatted| !formatted) {
            let (side, track) = self.track_at(i);
            bail!("Track {} side {} isn't formatted", track, side);
        }
        Ok(())
    }

    /// Encodes the sectors into the bit cells of tracks, as a drive formats and writes them:
    /// GCR for a 400K, 800K or Twiggy disk, MFM for a 720K, 1.44MB or 2.88MB disk (which needs
    /// the fluxfox feature). An unformatted track is empty.
    pub fn encode(&self) -> Result<FloppyBitData> {
        let mut bits = self.encode_formatted()?;
        for (i, &formatted) in self.formatted.iter().enumerate() {
            if !formatted {
                let (side, track) = self.track_at(i);
                bits.unformat_track(side, track);
            }
        }
        Ok(bits)
    }

    /// Encodes the sectors as if every track was formatted
    fn encode_formatted(&self) -> Result<FloppyBitData> {
        if self.floppy_type.is_mfm() {
            #[cfg(feature = "fluxfox")]
            {
                Fluxfox::load(&self.data, Some(&self.title))
            }
            #[cfg(not(feature = "fluxfox"))]
            {
                bail!("Requires fluxfox feature");
            }
        } else {
            let tags = (!self.tags.is_empty()).then_some(&self.tags[..]);
            MacFormatEncoder::encode(self.floppy_type, &self.data, tags, &self.title)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Floppy;

    #[test]
    fn a_disk_takes_the_type_of_its_size() {
        for floppy_type in FloppyType::iter() {
            let data = vec![0x5A; floppy_type.get_logical_size()];
            let sectors = FloppySectorData::new(&data, "Disk").unwrap();
            assert_eq!(sectors.floppy_type, floppy_type);
        }
        assert!(FloppySectorData::new(&[0; 1000], "Disk").is_err());
    }

    #[test]
    fn sectors_encode_into_tracks() {
        let sectors =
            FloppySectorData::new(&vec![0; FloppyType::Mac800K.get_logical_size()], "Disk")
                .unwrap();
        let bits = sectors.encode().unwrap();
        assert_eq!(bits.get_type(), FloppyType::Mac800K);
        assert_eq!(bits.get_title(), "Disk");
    }

    #[test]
    fn encoded_sectors_decode_back() {
        for floppy_type in [FloppyType::Mac400K, FloppyType::Mac800K] {
            let data: Vec<u8> = (0..floppy_type.get_logical_size())
                .map(|i| (i / 512) as u8)
                .collect();
            let mut sectors = FloppySectorData::new(&data, "Disk").unwrap();
            sectors.tags = vec![0x33; floppy_type.get_sector_count() * 12];
            let bits = sectors.encode().unwrap();
            assert_eq!(bits.formatted_type(), floppy_type);
            assert_eq!(bits.decode().unwrap(), sectors);
        }
    }

    #[test]
    fn a_sector_is_on_the_track_that_holds_it() {
        // Track 16 is the first of 11 sectors on a GCR disk
        let first = [(1, 16 * 12), (2, 16 * 24)];
        for (floppy_type, (sides, sector)) in [FloppyType::Mac400K, FloppyType::Mac800K]
            .into_iter()
            .zip(first)
        {
            let mut sectors = FloppySectorData::new_blank(floppy_type, "");
            sectors.formatted[16 * sides] = true;
            assert!(!sectors.is_sector_formatted(sector - 1));
            assert!(sectors.is_sector_formatted(sector));
            assert!(sectors.is_sector_formatted(sector + 10));
            assert!(!sectors.is_sector_formatted(sector + 11));
        }
        for floppy_type in FloppyType::iter() {
            let mut sectors = FloppySectorData::new_blank(floppy_type, "");
            sectors.format(floppy_type);
            let count = floppy_type.get_sector_count();
            assert!(sectors.is_sector_formatted(count - 1));
            assert!(!sectors.is_sector_formatted(count));
        }
    }

    #[test]
    fn a_track_is_formatted_alone() {
        for (floppy_type, side, first, count) in [
            (FloppyType::Mac400K, 0, 192, 11),
            (FloppyType::Mac800K, 1, 395, 11),
            // 4 tracks of 22 sectors, 7 of 21 and 5 of 20 before it, after side 0
            (FloppyType::Twiggy, 1, 851 + 335, 20),
        ] {
            let mut sectors = FloppySectorData::new_blank(floppy_type, "");
            assert_eq!(sectors.track_sectors(side, 16), Some(first..first + count));
            sectors.format_track(side, 16);
            assert!(sectors.is_track_formatted(side, 16));
            assert!(!sectors.is_track_formatted(side, 15));
            assert!(sectors.is_sector_formatted(first));
            assert!(!sectors.is_sector_formatted(first - 1));
            assert!(!sectors.is_sector_formatted(first + count));
        }
        let mut sectors = FloppySectorData::new_blank(FloppyType::Mac400K, "");
        assert!(!sectors.is_track_formatted(1, 0));
        assert_eq!(sectors.track_sectors(1, 0), None);
        assert!(!sectors.is_track_formatted(0, 80));
        sectors.format(FloppyType::Mac400K);
        assert!(sectors.is_track_formatted(0, 79));
    }

    #[test]
    fn a_400k_disk_formatted_on_side_1_is_an_800k_disk() {
        let data: Vec<u8> = (0..409600).map(|i| (i / 512) as u8).collect();
        let mut sectors = FloppySectorData::new(&data, "Disk").unwrap();
        sectors.tags = (0..800 * TAG_SIZE).map(|i| (i / TAG_SIZE) as u8).collect();
        sectors.format_track(1, 79);
        assert_eq!(sectors.floppy_type, FloppyType::Mac800K);
        assert!(sectors.is_track_formatted(1, 79));
        assert!(!sectors.is_track_formatted(1, 78));
        // Side 0 keeps its sectors: track 36 starts at sector 408 of a side
        let at = sectors.track_sectors(0, 36).unwrap().start;
        assert_eq!(at, 2 * 408);
        assert!(sectors.is_track_formatted(0, 36));
        assert_eq!(sectors.data[at * 512], (408 % 256) as u8);
        assert_eq!(sectors.tags[at * TAG_SIZE], (408 % 256) as u8);
    }

    #[test]
    fn a_blank_disk_stays_blank_in_either_form() {
        for floppy_type in [FloppyType::Mac400K, FloppyType::Mac800K] {
            let blank = FloppySectorData::new_blank(floppy_type, "Disk");
            assert!(blank.check_formatted().is_err());
            let bits = blank.encode().unwrap();
            assert_eq!(bits.get_type(), floppy_type);
            assert_eq!(bits.decode().unwrap(), blank);
        }
    }

    #[test]
    fn an_unformatted_track_encodes_as_empty() {
        let mut sectors = FloppySectorData::new_blank(FloppyType::Mac800K, "");
        sectors.format(FloppyType::Mac800K);
        sectors.formatted[2 * 5 + 1] = false;
        let e = sectors.check_formatted().unwrap_err();
        assert_eq!(e.to_string(), "Track 5 side 1 isn't formatted");
        // The rest of the disk is formatted, so the track isn't one of a blank disk
        let e = sectors.encode().unwrap().decode().unwrap_err();
        assert!(e.to_string().starts_with("Track 5 side 1: sector"), "{e}");
    }
}
