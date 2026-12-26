//! A 5.25" floppy as the bits of its tracks, the floppy data of the Apple IIe Card's 5.25"
//! drives
//!
//! The head stops on quarter-tracks; a map gives the track under each (the WOZ image
//! convention), and each track is a bit stream of its own length. A track nibblized from a
//! sector image is 51 200 cells: the field nibbles are 8 bits, the self-sync bytes are 10 bits
//! (`1111111100`, MAME's `ap2_dsk.cpp` 0x3FC) so the IWM can re-sync on the trailing zeros. The
//! encoding follows MAME's 16-sector save path: the address field carries the PHYSICAL position
//! (the firmware's sector tables seek physical positions), the data comes from the file chunk
//! the skew table maps there, and the 6-and-2 data field uses the running-XOR checksum nibble.
//!
//! A WOZ image brings its own tracks and map, and the rate its bits come at.

use anyhow::{Result, bail};

use crate::loaders::{Woz, WozData};

/// Tracks in a sector image.
pub const TRACKS: usize = 35;
/// The track length in bytes of a nibblized sector-image track (8 cells
/// each).
pub const TRACK_BYTES: usize = 6400;
/// Bit cells per nibblized track: 51 200 cells of 4 µs = one turn at
/// 300 RPM.  Also the turn of a quarter-track with no track.
pub const CELLS: usize = TRACK_BYTES * 8;
/// Quarter-track positions of the head: 40 tracks, as in a WOZ image's
/// map.
pub const QUARTERS: usize = 160;
/// The rate of the bits of a standard disk, in 125 ns units: one every
/// 4 µs
pub const STANDARD_BIT_TIMING: u8 = 32;

/// The DOS 3.3 16-sector order: the logical sector at each physical
/// position (MAME `ap2_dsk.cpp`).
const DOS_SKEW: [u8; 16] = [
    0x0, 0x7, 0xE, 0x6, 0xD, 0x5, 0xC, 0x4, 0xB, 0x3, 0xA, 0x2, 0x9, 0x1, 0x8, 0xF,
];
/// The ProDOS order (MAME `ap2_dsk.cpp`).
const PRODOS_SKEW: [u8; 16] = [
    0x0, 0x8, 0x1, 0x9, 0x2, 0xA, 0x3, 0xB, 0x4, 0xC, 0x5, 0xD, 0x6, 0xE, 0x7, 0xF,
];
/// The 6-and-2 forward table (MAME `flopimg.cpp`).
const GCR62: [u8; 64] = [
    0x96, 0x97, 0x9A, 0x9B, 0x9D, 0x9E, 0x9F, 0xA6, 0xA7, 0xAB, 0xAC, 0xAD, 0xAE, 0xAF, 0xB2, 0xB3,
    0xB4, 0xB5, 0xB6, 0xB7, 0xB9, 0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xCB, 0xCD, 0xCE, 0xCF, 0xD3,
    0xD6, 0xD7, 0xD9, 0xDA, 0xDB, 0xDC, 0xDD, 0xDE, 0xDF, 0xE5, 0xE6, 0xE7, 0xE9, 0xEA, 0xEB, 0xEC,
    0xED, 0xEE, 0xEF, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF9, 0xFA, 0xFB, 0xFC, 0xFD, 0xFE, 0xFF,
];

/// The sector order of a `.dsk` file.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DskOrder {
    /// DOS 3.3 order: chunk n holds sector n (the usual `.dsk`).
    Dos,
    /// ProDOS order: chunk i holds the ProDOS-order i-th sector.
    Prodos,
}

/// One track: a bit stream, MSB first, of `len` cells.
pub struct Track {
    /// The cells, 8 per byte, MSB first.
    bits: Box<[u8]>,
    /// The track length in cells.
    len: usize,
}

impl Track {
    /// The bit at cell `cell` (wrapping around the track).
    fn bit(&self, cell: usize) -> bool {
        let cell = cell % self.len;
        self.bits[cell >> 3] & (0x80 >> (cell & 7)) != 0
    }
}

/// The content of a 5.25" floppy in memory, as the bits of its tracks
///
/// A 5.25" drive's head stops on quarter-tracks: a map gives the track under each one, and each
/// track is a stream of bit cells of its own length. Each disk also has its own bit rate. This
/// is the floppy data of the Apple IIe Card's 5.25" drives; it is never converted to or from
/// the 3.5" forms.
pub struct Floppy525BitData {
    /// The tracks, in the image's order.
    tracks: Vec<Track>,
    /// The index in `tracks` of the track under each quarter-track, or
    /// None where there is none.
    map: [Option<u8>; QUARTERS],
    /// The rate the drive delivers the bits at, in 125 ns units.
    bit_timing: u8,
}

impl Floppy525BitData {
    /// Encodes the sectors of a 143 360-byte `.dsk` (35×16×256) into tracks.
    pub fn from_dsk(bytes: &[u8], order: DskOrder) -> Option<Self> {
        if bytes.len() != TRACKS * 16 * 256 {
            return None;
        }
        let mut tracks = Vec::with_capacity(TRACKS);
        for t in 0..TRACKS {
            let mut buf = [0u8; TRACK_BYTES];
            encode_track(bytes, t, order, &mut buf);
            tracks.push(Track {
                bits: buf.to_vec().into_boxed_slice(),
                len: CELLS,
            });
        }
        Some(Self {
            tracks,
            map: whole_track_map(TRACKS),
            bit_timing: STANDARD_BIT_TIMING,
        })
    }

    /// Builds the image from a 5.25" WOZ image. Its FLUX tracks are not
    /// read: the quarter-tracks that only have one stay empty.
    pub fn from_woz(woz: &WozData) -> Result<Self> {
        if woz.disk_type != Woz::DISK_525 {
            bail!("not a 5.25\" WOZ image");
        }
        if (0..QUARTERS).any(|q| woz.track(q).is_none() && woz.flux_track(q).is_some()) {
            log::warn!("WOZ flux tracks are not supported, they read as empty");
        }
        let tracks = woz
            .tracks
            .iter()
            .map(|t| Track {
                // Only the tracks of the map are checked, and read
                bits: t.data.get(..t.count.div_ceil(8)).unwrap_or_default().into(),
                len: t.count,
            })
            .collect();
        let mut map = [None; QUARTERS];
        for (quarter, entry) in map.iter_mut().enumerate() {
            if woz.track(quarter).is_some() {
                *entry = Some(woz.tmap[quarter]);
            }
        }
        Ok(Self {
            tracks,
            map,
            bit_timing: woz.bit_timing,
        })
    }

    /// The track under quarter-track `quarter`, if any.
    fn track_at(&self, quarter: usize) -> Option<&Track> {
        let i = (*self.map.get(quarter)?)?;
        self.tracks.get(i as usize)
    }

    /// The cells in one turn under quarter-track `quarter`: those of a
    /// standard track where the disk has none.
    pub fn track_len(&self, quarter: usize) -> usize {
        self.track_at(quarter).map_or(CELLS, |t| t.len)
    }

    /// The bit at cell `cell` under quarter-track `quarter` (0 where
    /// the disk has no track).
    pub fn bit(&self, quarter: usize, cell: usize) -> bool {
        self.track_at(quarter).is_some_and(|t| t.bit(cell))
    }

    /// The rate the drive delivers the bits at, in 125 ns units.
    pub fn bit_timing(&self) -> u8 {
        self.bit_timing
    }
}

/// The quarter-track map of whole tracks 0..`count`: track t is read
/// from quarter-tracks 4t-1 to 4t+1, and nothing between (the WOZ
/// reference's convention for images made from sectors).
fn whole_track_map(count: usize) -> [Option<u8>; QUARTERS] {
    let mut map = [None; QUARTERS];
    for (quarter, entry) in map.iter_mut().enumerate() {
        let track = (quarter + 1) / 4;
        if quarter % 4 != 2 && track < count {
            *entry = Some(track as u8);
        }
    }
    map
}

/// 4-and-4 encode of an address-field value: two nibbles with bit 7
/// set (MAME's `gcr4_encode` = `(va << 7) | va | 0xaaaa`).
fn gcr4(va: u8) -> (u8, u8) {
    let v = (va as u16) << 7 | va as u16 | 0xaaaa;
    ((v >> 8) as u8, v as u8)
}

/// A writing cursor into the fixed-size track bit stream.
struct BitWriter<'a> {
    out: &'a mut [u8; TRACK_BYTES],
    /// The bit-cell position (0..=CELLS).
    pos: usize,
}

impl BitWriter<'_> {
    fn put_bit(&mut self, bit: bool) {
        if self.pos < CELLS {
            if bit {
                self.out[self.pos >> 3] |= 0x80 >> (self.pos & 7);
            }
            self.pos += 1;
        }
    }

    /// One 8-bit nibble, MSB first.
    fn put_nibble(&mut self, b: u8) {
        for i in (0..8).rev() {
            self.put_bit(b & (1 << i) != 0);
        }
    }

    /// One 10-bit self-sync byte (`1111111100`, MAME's 0x3FC): the two
    /// trailing zeros give the IWM its re-sync boundary.
    fn put_sync(&mut self) {
        for _ in 0..8 {
            self.put_bit(true);
        }
        for _ in 0..2 {
            self.put_bit(false);
        }
    }

    fn put_syncs(&mut self, n: usize) {
        for _ in 0..n {
            self.put_sync();
        }
    }
}

/// One 16-sector track: 16 sectors with the classic layout, padded to
/// the full track with self-sync bytes (MAME `ap2_dsk.cpp`).
fn encode_track(img: &[u8], track: usize, order: DskOrder, out: &mut [u8; TRACK_BYTES]) {
    let skew = match order {
        DskOrder::Dos => &DOS_SKEW,
        DskOrder::Prodos => &PRODOS_SKEW,
    };
    let base = track * 4096;
    let mut cur = BitWriter { out, pos: 0 };
    for (i, &sector) in skew.iter().enumerate() {
        // The data: the file chunk the skew table maps to this
        // physical position (the file is in logical sector order).
        let data = &img[base + 256 * sector as usize..base + 256 * sector as usize + 256];

        // Address field: self-sync, prologue, 4-and-4 volume/track/
        // sector/checksum, epilogue, gap.  The sector number in the
        // address field is the PHYSICAL position i — the firmware's
        // sector tables seek physical positions.
        cur.put_syncs(13);
        cur.put_nibble(0xD5);
        cur.put_nibble(0xAA);
        cur.put_nibble(0x96);
        let (h, l) = gcr4(0xFE);
        cur.put_nibble(h);
        cur.put_nibble(l);
        let (h, l) = gcr4(track as u8);
        cur.put_nibble(h);
        cur.put_nibble(l);
        let (h, l) = gcr4(i as u8);
        cur.put_nibble(h);
        cur.put_nibble(l);
        let (h, l) = gcr4(0xFE ^ track as u8 ^ i as u8);
        cur.put_nibble(h);
        cur.put_nibble(l);
        cur.put_nibble(0xDE);
        cur.put_nibble(0xAA);
        cur.put_nibble(0xEB);
        cur.put_syncs(5);

        // Data field: self-sync, prologue, 343 6-and-2 nibbles,
        // epilogue, gap.
        cur.put_syncs(6);
        cur.put_nibble(0xD5);
        cur.put_nibble(0xAA);
        cur.put_nibble(0xAD);
        encode62(data, |b| cur.put_nibble(b));
        cur.put_nibble(0xDE);
        cur.put_nibble(0xAA);
        cur.put_nibble(0xEB);
        cur.put_syncs(5);
    }
    // The trailing gap (the last sync may be cut short by the track
    // end; the drive wraps at the seam, which the firmware never
    // reads across during boot).
    while cur.pos < CELLS {
        cur.put_sync();
    }
}

/// The 6-and-2 data field: 256 data bytes → 343 nibbles with the
/// running-XOR checksum (MAME `ap2_dsk.cpp`).
fn encode62(data: &[u8], mut put: impl FnMut(u8)) {
    let mut buf = [0u8; 257];
    buf[..256].copy_from_slice(data);
    let mut pval = 0u8;
    for i in 0..342 {
        let nval = if i >= 0x56 {
            buf[i - 0x56] >> 2
        } else {
            let mut v = ((buf[i] & 1) << 1)
                | ((buf[i] & 2) >> 1)
                | ((buf[i + 0x56] & 1) << 3)
                | ((buf[i + 0x56] & 2) << 1);
            if i < 0x54 {
                v |= ((buf[i + 0xAC] & 1) << 5) | ((buf[i + 0xAC] & 2) << 3);
            }
            v
        };
        put(GCR62[(nval ^ pval) as usize]);
        pval = nval;
    }
    put(GCR62[pval as usize]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loaders::WozTrack;

    /// The inverse of the 6-and-2 forward table (index = nibble).
    fn gcr62_inv() -> [u8; 256] {
        let mut inv = [0u8; 256];
        for (i, &n) in GCR62.iter().enumerate() {
            inv[n as usize] = i as u8;
        }
        inv
    }

    /// Decodes a 343-nibble data field back to the 256 data bytes
    /// (the inverse of `encode62`: undo the running XOR, split the
    /// 2-bit and 6-bit streams).
    fn decode62(nibbles: &[u8]) -> [u8; 256] {
        let inv = gcr62_inv();
        let mut vals = [0u8; 343];
        let mut prev = 0u8;
        for i in 0..343 {
            let v = prev ^ inv[nibbles[i] as usize];
            vals[i] = v;
            prev = v;
        }
        let mut data = [0u8; 256];
        // The 2-bit stream (86 values) holds the low 2 bits of three
        // interleaved 0x56-byte streams, bit-swapped (MAME's
        // `decode_sector_data`); the 6-bit stream holds the plain low
        // 6 bits.
        const BIT_SWAP: [u8; 4] = [0, 2, 1, 3];
        for i in 0..0x56 {
            data[i] |= BIT_SWAP[(vals[i] & 0x03) as usize];
            data[i + 0x56] |= BIT_SWAP[((vals[i] >> 2) & 0x03) as usize];
            if i < 0x54 {
                data[i + 0xAC] |= BIT_SWAP[((vals[i] >> 4) & 0x03) as usize];
            }
        }
        for i in 0..256 {
            data[i] |= vals[i + 0x56] << 2;
        }
        data
    }

    #[test]
    fn data_field_round_trip() {
        // The 6-and-2 nibblize round-trips directly.
        let mut data = [0u8; 256];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i * 7 + 3) as u8;
        }
        let mut nibbles = [0u8; 343];
        let mut pos = 0;
        encode62(&data, |b| {
            nibbles[pos] = b;
            pos += 1;
        });
        assert_eq!(pos, 343);
        let back = decode62(&nibbles);
        assert_eq!(back, data);
    }

    #[test]
    fn whole_tracks_are_read_around_their_quarter_track() {
        let map = whole_track_map(TRACKS);
        assert_eq!(
            &map[0..8],
            &[
                Some(0),
                Some(0),
                None,
                Some(1),
                Some(1),
                Some(1),
                None,
                Some(2)
            ]
        );
        assert_eq!(map[4 * 34 + 1], Some(34));
        assert_eq!(map[4 * 34 + 2], None);
        assert_eq!(map[4 * 34 + 3], None, "no track 35");
    }

    /// A 5.25" WOZ image with two tracks, under quarter-tracks 0-1 and 5
    fn woz(bits: &[u8], bit_timing: u8) -> WozData<'_> {
        let mut tmap = [Woz::NO_TRACK; QUARTERS];
        tmap[0] = 0;
        tmap[1] = 0;
        tmap[5] = 1;
        WozData {
            disk_type: Woz::DISK_525,
            write_protected: false,
            sides: 1,
            bit_timing,
            tmap,
            flux_map: None,
            tracks: vec![
                WozTrack {
                    data: bits,
                    count: 20,
                },
                WozTrack {
                    data: bits,
                    count: 24,
                },
            ],
            metadata: Default::default(),
        }
    }

    #[test]
    fn woz_tracks_are_under_their_map() {
        let bits = [0xD5, 0xAA, 0x96];
        let img = Floppy525BitData::from_woz(&woz(&bits, 32)).unwrap();
        assert_eq!(img.track_at(1).unwrap().len, 20);
        assert!(img.track_at(2).is_none());
        assert_eq!(img.track_at(5).unwrap().len, 24);
        assert_eq!(img.bit_timing(), 32);
    }

    #[test]
    fn a_35_woz_is_refused() {
        let bits = [0xFF; 3];
        let mut img = woz(&bits, 16);
        img.disk_type = Woz::DISK_35;
        assert!(Floppy525BitData::from_woz(&img).is_err());
    }
}
