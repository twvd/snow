pub mod bits525;
pub mod files;
pub mod flux;
pub mod loaders;
mod macformat;
mod mfmformat;
mod sectors;
pub mod twiggy;

pub use bits525::Floppy525BitData;
pub use sectors::FloppySectorData;

use std::collections::HashMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_big_array::{Array, BigArray};
use strum::EnumIter;

use flux::FluxTicks;

pub mod built_info {
    include!(concat!(env!("OUT_DIR"), "/built.rs"));
}

/// Key/value collection of floppy metadata.
/// Loaders should convert keys to lowercase.
pub type FloppyMetadata = HashMap<String, String>;

/// Types of emulated floppies - 3.5" only
#[derive(Copy, Clone, EnumIter, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum FloppyType {
    /// Macintosh GCR CLV 3.5", single sided
    Mac400K,
    /// Macintosh GCR CLV 3.5", double sided
    Mac800K,
    /// MFM CAV 3.5", double sided, high density
    Mfm144M,
    /// MFM CAV 3.5", double sided, double density: a PC disk, on the medium of an 800K disk
    Mfm720K,
    /// Apple FileWare ("Twiggy") 5.25", double sided, of the Lisa 1 and the Twiggy Mac:
    /// GCR, 46 tracks a side in zones of 22 down to 15 sectors
    Twiggy,
    /// MFM CAV 3.5", double sided, extra-high density: the disk of the NeXT's 2.88MB drive
    Mfm288M,
}

/// Type of the original track when loaded from the image
#[derive(Copy, Clone, EnumIter, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum OriginalTrackType {
    /// Unknown
    #[default]
    Unknown,
    /// Logical sector data
    Sector,
    /// Physical bitstream data
    Bitstream,
    /// Flux transitions, solved
    Flux,
    /// Flux transitions, raw
    RawFlux,
}

/// Current track type
#[derive(Debug, Copy, Clone, EnumIter, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum TrackType {
    /// Physical bitstream data
    #[default]
    Bitstream,
    /// Flux transitions
    Flux,
}

/// Length of a track in different units
#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum TrackLength {
    Bits(usize),
    Transitions(usize),
}

impl FloppyType {
    /// The disk is in the IBM MFM format
    pub fn is_mfm(self) -> bool {
        matches!(self, Self::Mfm144M | Self::Mfm720K | Self::Mfm288M)
    }

    /// Gets the (approximate) track length in bits
    pub fn get_approx_track_length(self, track: usize) -> usize {
        match self {
            Self::Mac400K | Self::Mac800K => match track {
                0..=15 => 74640,
                16..=31 => 68240,
                32..=47 => 62200,
                48..=63 => 55980,
                64..=79 => 49760,
                _ => unreachable!(),
            },
            Self::Mfm144M => 200000,
            // As many cells as 1.44MB at half the turn: the SuperDrive spins a 720K disk at
            // 600 rpm, twice as fast (TIL04677)
            Self::Mfm720K => 100000,
            Self::Twiggy => twiggy::track_bits(track),
            // Twice the cells of 1.44MB: twice the data rate, at the same speed
            Self::Mfm288M => 400000,
        }
    }

    /// Gets the sector size for this format
    pub fn get_sector_size(self) -> usize {
        512
    }

    /// Gets the amount of sectors for this format
    pub fn get_sector_count(self) -> usize {
        self.get_logical_size() / self.get_sector_size()
    }

    /// Gets the amount of sides this format uses. The medium itself always has two.
    pub fn get_formatted_sides(self) -> usize {
        match self {
            Self::Mac400K => 1,
            Self::Mac800K | Self::Mfm144M | Self::Mfm720K | Self::Mfm288M | Self::Twiggy => 2,
        }
    }

    /// Gets the amount of tracks on a side for this format
    pub fn get_track_count(self) -> usize {
        match self {
            Self::Twiggy => twiggy::TRACKS,
            _ => FLOPPY_MAX_TRACKS,
        }
    }

    /// Gets the amount of sectors on a side of a track for this format
    pub fn get_sectors_on_track(self, track: usize) -> usize {
        match self {
            // One less for each group of 16 tracks towards the center
            Self::Mac400K | Self::Mac800K => 12 - track / 16,
            Self::Mfm144M => 18,
            Self::Mfm720K => 9,
            Self::Twiggy => twiggy::sectors_on_track(track),
            Self::Mfm288M => 36,
        }
    }

    /// Gets the logical size of the total image
    pub fn get_logical_size(self) -> usize {
        match self {
            Self::Mac400K => 400 * 1024,
            Self::Mac800K => 800 * 1024,
            Self::Mfm144M => 1440 * 1024,
            Self::Mfm720K => 720 * 1024,
            Self::Twiggy => twiggy::SECTORS * 512,
            Self::Mfm288M => 2880 * 1024,
        }
    }
}

impl std::fmt::Display for FloppyType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Mac400K => "Macintosh GCR 400KB",
                Self::Mac800K => "Macintosh GCR 800KB",
                Self::Mfm144M => "MFM 1.44MB",
                Self::Mfm720K => "MFM 720KB",
                Self::Twiggy => "Twiggy GCR 851KB",
                Self::Mfm288M => "MFM 2.88MB",
            }
        )
    }
}

const FLOPPY_MAX_SIDES: usize = 2;
const FLOPPY_MAX_TRACKS: usize = 80;

/// A read/writable floppy interface that can be used with Snow
/// This exposes the physical disk bits, as they are outputted by the IWM
pub trait Floppy {
    /// Gets the type of the emulated floppy
    fn get_type(&self) -> FloppyType;

    /// Gets the amount of tracks per side
    fn get_track_count(&self) -> usize;

    /// Gets a specific bit on a track and side
    fn get_track_bit(&self, side: usize, track: usize, position: usize) -> bool;

    /// Sets a specific bit on a track and side
    fn set_track_bit(&mut self, side: usize, track: usize, position: usize, value: bool);

    /// Gets the length of a specific track
    fn get_track_length(&self, side: usize, track: usize) -> TrackLength;

    /// Gets the amount of sides a floppy of this type is formatted on. The medium itself always
    /// has two.
    fn get_side_count(&self) -> usize;

    /// A generic, user readable identification of the image
    /// For example: the title, label or filename
    fn get_title(&self) -> &str;

    /// Gets the metadata of the image as key/value.
    /// May be empty if the initial format did not support it or there is no metadata.
    fn get_metadata(&self) -> FloppyMetadata;

    /// Gets the write protect status of the medium.
    fn get_write_protect(&self) -> bool;
}

/// The content of a floppy in memory, as the bits of its tracks
///
/// Each track holds the bit cells a drive reads and writes, or the flux transitions of a track
/// read from a flux image. It is made from an image file, which is what "image" means.
#[derive(Clone, Serialize, Deserialize)]
pub struct FloppyBitData {
    floppy_type: FloppyType,

    /// Bitstream track data
    /// Only tracks with bitstream accuracy are filled in here
    #[serde(with = "BigArray")]
    pub(crate) trackdata: [Array<Vec<u8>, FLOPPY_MAX_TRACKS>; FLOPPY_MAX_SIDES],

    /// Bit length of bitstream tracks
    #[serde(with = "BigArray")]
    bitlen: [Array<usize, FLOPPY_MAX_TRACKS>; FLOPPY_MAX_SIDES],

    /// Flux track data, stored in flux transition time (in ticks)
    /// Only tracks with flux accuracy are filled in here
    #[serde(with = "BigArray")]
    pub(crate) flux_trackdata: [Array<Vec<FluxTicks>, FLOPPY_MAX_TRACKS>; FLOPPY_MAX_SIDES],

    /// The turns of the disk a flux track holds, one after another (0: one)
    #[serde(default, with = "BigArray")]
    pub(crate) flux_turns: [Array<usize, FLOPPY_MAX_TRACKS>; FLOPPY_MAX_SIDES],

    /// Original track types at load time
    #[serde(with = "BigArray")]
    pub(crate) origtracktype: [Array<OriginalTrackType, FLOPPY_MAX_TRACKS>; FLOPPY_MAX_SIDES],

    /// Some way to represent what is on this floppy (e.g. the label)
    title: String,

    /// Key/value store of metadata
    metadata: FloppyMetadata,
}

impl FloppyBitData {
    /// Creates a new, empty image for the specified type
    /// Tracks are sized to their approximate size
    ///
    /// The tracks have no flux transitions, as on a disk that was never written: a drive reads
    /// noise there
    pub fn new(floppy_type: FloppyType, title: &str) -> Self {
        let mut img = Self::new_internal(floppy_type, title);
        for side in 0..FLOPPY_MAX_SIDES {
            for track in 0..FLOPPY_MAX_TRACKS {
                img.set_actual_track_length(
                    side,
                    track,
                    floppy_type.get_approx_track_length(track),
                );
            }
        }
        img
    }

    /// Legacy function, kept for possible future differentiation to create
    /// images faster.
    pub fn new_empty(floppy_type: FloppyType, title: &str) -> Self {
        Self::new(floppy_type, title)
    }

    /// Creates a new, empty image for the specified type
    /// Tracks are sized to empty so they can be filled
    fn new_internal(floppy_type: FloppyType, title: &str) -> Self {
        Self {
            floppy_type,
            trackdata: core::array::from_fn(|_| Default::default()),
            flux_trackdata: core::array::from_fn(|_| Default::default()),
            flux_turns: [Default::default(); FLOPPY_MAX_SIDES],
            bitlen: [Default::default(); FLOPPY_MAX_SIDES],
            title: title.to_owned(),
            metadata: FloppyMetadata::from([("title".to_string(), title.to_string())]),
            origtracktype: [Default::default(); FLOPPY_MAX_SIDES],
        }
    }

    /// Resizes the length of a track to the actual size used in the image. Cells past the old
    /// end have no flux transition.
    pub fn set_actual_track_length(&mut self, side: usize, track: usize, sz: usize) {
        let TrackLength::Bits(_old_sz) = self.get_track_length(side, track) else {
            panic!("Invalid operation on a flux track")
        };

        self.bitlen[side][track] = sz;
        self.trackdata[side][track].resize(sz / 8 + 1, 0);
    }

    /// Replaces a bitstream track with these bits, which become its length
    pub fn replace_track_bits(&mut self, side: usize, track: usize, bits: &[bool]) {
        assert_eq!(self.get_track_type(side, track), TrackType::Bitstream);
        let mut data = vec![0u8; bits.len() / 8 + 1];
        for (position, _) in bits.iter().enumerate().filter(|(_, bit)| **bit) {
            data[position / 8] |= 0x80 >> (position % 8);
        }
        self.trackdata[side][track] = data;
        self.bitlen[side][track] = bits.len();
    }

    pub fn get_track_type(&self, side: usize, track: usize) -> TrackType {
        if !self.flux_trackdata[side][track].is_empty() {
            assert!(self.trackdata[side][track].is_empty());
            TrackType::Flux
        } else {
            assert!(self.flux_trackdata[side][track].is_empty());
            TrackType::Bitstream
        }
    }

    pub(crate) fn push_byte(&mut self, side: usize, track: usize, byte: u8) {
        assert!(self.flux_trackdata[side][track].is_empty());
        self.bitlen[side][track] += 8;
        self.trackdata[side][track].push(byte);
    }

    pub(crate) fn push_flux(&mut self, side: usize, track: usize, transition: FluxTicks) {
        self.trackdata[side][track].clear();
        self.flux_trackdata[side][track].push(transition);
    }

    pub(crate) fn set_metadata(&mut self, key: &str, val: &str) {
        self.metadata.insert(key.to_lowercase(), val.to_string());
    }

    /// Names the disk `title`, in its metadata too, which a MOOF image holds
    pub fn set_title(&mut self, title: &str) {
        self.title = title.to_owned();
        self.set_metadata("title", title);
    }

    /// Gets the original type of a track
    pub fn get_original_track_type(&self, side: usize, track: usize) -> OriginalTrackType {
        self.origtracktype[side][track]
    }

    /// Count the amount of tracks of a specific original track type
    pub fn count_original_track_type(&self, origtype: OriginalTrackType) -> usize {
        self.origtracktype
            .iter()
            .fold(0, |a, s| a + s.iter().filter(|&&t| t == origtype).count())
    }

    pub fn get_track_transition(&self, side: usize, track: usize, position: usize) -> FluxTicks {
        assert_eq!(self.get_track_type(side, track), TrackType::Flux);

        self.flux_trackdata[side][track][position]
    }

    /// Gets the turns of the disk a flux track holds, one after another
    pub fn get_flux_turns(&self, side: usize, track: usize) -> usize {
        self.flux_turns[side][track].max(1)
    }

    /// Sets the turns of the disk a flux track holds, one after another
    pub fn set_flux_turns(&mut self, side: usize, track: usize, turns: usize) {
        self.flux_turns[side][track] = turns;
    }

    /// Some track holds flux transitions, which Snow can't write or save
    pub fn has_flux_tracks(&self) -> bool {
        self.flux_trackdata
            .iter()
            .any(|s| s.iter().any(|t| !t.is_empty()))
    }

    /// The bits of a bitstream track, twice around: a sector across the start of the track is
    /// then read whole
    pub(crate) fn read_track_cells(&self, side: usize, track: usize) -> Vec<bool> {
        let TrackLength::Bits(len) = self.get_track_length(side, track) else {
            panic!("Invalid operation on a flux track")
        };
        (0..2 * len)
            .map(|i| self.get_track_bit(side, track, i % len))
            .collect()
    }

    /// The bytes a GCR disk controller reads from a track, twice around: each from a 1 bit to
    /// the 8th bit, so that the zeroes after the self-sync bytes are skipped
    pub(crate) fn read_track_bytes(&self, side: usize, track: usize) -> Vec<u8> {
        let mut bytes = vec![];
        let mut shift = 0u8;
        for bit in self.read_track_cells(side, track) {
            shift = (shift << 1) | u8::from(bit);
            if shift & 0x80 != 0 {
                bytes.push(shift);
                shift = 0;
            }
        }
        bytes
    }

    /// The type the disk is formatted as, from its track 0, which its sectors are decoded as. A
    /// double-density disk is formatted as GCR on one side (400K) or both (800K), or as MFM
    /// (720K), whatever its type. A high-density disk is only ever 1.44MB, an extra-high-density
    /// disk only ever 2.88MB, a Twiggy disk only ever a Twiggy disk, and a disk that isn't
    /// formatted stays its type.
    pub fn formatted_type(&self) -> FloppyType {
        if matches!(
            self.floppy_type,
            FloppyType::Mfm144M | FloppyType::Mfm288M | FloppyType::Twiggy
        ) || self.get_track_type(0, 0) != TrackType::Bitstream
        {
            return self.floppy_type;
        }
        macformat::MacFormatDecoder::formatted_type(self)
            .or_else(|| mfmformat::has_sectors(self, 0, 0).then_some(FloppyType::Mfm720K))
            .unwrap_or(self.floppy_type)
    }

    /// Decodes the bits of the tracks into the data of the sectors, as a drive reads them, for a
    /// disk of the type it is formatted as (see `formatted_type()`). A GCR disk gives the tags
    /// of its sectors, an MFM disk none. Fails if a sector can't be read, as on a track of copy
    /// protection: the sectors would lose it. A disk with no sector at all is a blank one.
    pub fn decode(&self) -> Result<FloppySectorData> {
        let floppy_type = self.formatted_type();
        if self.is_unformatted() {
            return Ok(FloppySectorData::new_blank(floppy_type, &self.title));
        }
        let (data, tags) = match floppy_type {
            FloppyType::Mac400K | FloppyType::Mac800K => {
                macformat::MacFormatDecoder::decode(self, floppy_type)?
            }
            FloppyType::Mfm144M | FloppyType::Mfm720K | FloppyType::Mfm288M => {
                (mfmformat::decode(self, floppy_type)?, vec![])
            }
            FloppyType::Twiggy => bail!("The tracks of a Twiggy disk can't be decoded"),
        };
        let mut sectors = FloppySectorData::new(&data, &self.title)?;
        sectors.tags = tags;
        Ok(sectors)
    }

    /// No track holds a sector that a drive can read. The search ends at the first sector: on a
    /// formatted disk, on track 0.
    fn is_unformatted(&self) -> bool {
        !self.has_flux_tracks()
            && (0..FLOPPY_MAX_TRACKS).all(|track| {
                (0..FLOPPY_MAX_SIDES).all(|side| {
                    !macformat::MacFormatDecoder::has_sectors(self, side, track)
                        && !mfmformat::has_sectors(self, side, track)
                })
            })
    }

    /// Clears a track, to the length of a track of the disk's type
    pub(crate) fn unformat_track(&mut self, side: usize, track: usize) {
        self.set_actual_track_length(side, track, 0);
        self.trackdata[side][track].clear();
        let length = self.floppy_type.get_approx_track_length(track);
        self.set_actual_track_length(side, track, length);
        self.origtracktype[side][track] = OriginalTrackType::Unknown;
    }

    pub(crate) fn push_track_bit(
        &mut self,
        side: usize,
        track: usize,
        position: usize,
        value: bool,
    ) {
        let byte = position / 8;
        let bit = 7 - position % 8;

        self.trackdata[side][track][byte] &= !(1 << bit);
        if value {
            self.trackdata[side][track][byte] |= 1 << bit;
        }
    }
}

impl Floppy for FloppyBitData {
    fn get_type(&self) -> FloppyType {
        self.floppy_type
    }

    fn get_track_count(&self) -> usize {
        self.floppy_type.get_track_count()
    }

    fn get_track_bit(&self, side: usize, track: usize, position: usize) -> bool {
        assert_eq!(self.get_track_type(side, track), TrackType::Bitstream);

        let byte = position / 8;
        let bit = 7 - position % 8;
        self.trackdata[side][track][byte] & (1 << bit) != 0
    }

    fn set_track_bit(&mut self, side: usize, track: usize, position: usize, value: bool) {
        self.push_track_bit(side, track, position, value);
    }

    fn get_track_length(&self, side: usize, track: usize) -> TrackLength {
        match self.get_track_type(side, track) {
            TrackType::Bitstream => TrackLength::Bits(self.bitlen[side][track]),
            TrackType::Flux => TrackLength::Transitions(self.flux_trackdata[side][track].len()),
        }
    }

    fn get_side_count(&self) -> usize {
        self.floppy_type.get_formatted_sides()
    }

    fn get_title(&self) -> &str {
        &self.title
    }

    fn get_metadata(&self) -> FloppyMetadata {
        self.metadata.clone()
    }

    fn get_write_protect(&self) -> bool {
        // TODO write-protected until write is implemented for flux
        self.has_flux_tracks()
    }
}
