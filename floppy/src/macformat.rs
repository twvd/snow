use anyhow::{Result, bail};

use crate::{Floppy, FloppyBitData, FloppyType, OriginalTrackType, TrackLength, TrackType, twiggy};

pub struct MacFormatEncoder<'a> {
    data: &'a [u8],
    tags: Option<&'a [u8]>,
    image: FloppyBitData,

    enc_track: usize,
    enc_side: usize,
}

impl<'a> MacFormatEncoder<'a> {
    /// 6-and-2 encoding table for 6 logical bits to one on-disk byte
    #[rustfmt::skip]
    const GCR_ENCTABLE: [u8; 64] = [
        // 0x00 - 0x0F
        0x96, 0x97, 0x9A, 0x9B, 0x9D, 0x9E, 0x9F, 0xA6, 0xA7, 0xAB, 0xAC, 0xAD, 0xAE, 0xAF, 0xB2, 0xB3,
        // 0x10 - 0x1F
        0xB4, 0xB5, 0xB6, 0xB7, 0xB9, 0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xCB, 0xCD, 0xCE, 0xCF, 0xD3,
        // 0x20 - 0x2F
        0xD6, 0xD7, 0xD9, 0xDA, 0xDB, 0xDC, 0xDD, 0xDE, 0xDF, 0xE5, 0xE6, 0xE7, 0xE9, 0xEA, 0xEB, 0xEC,
        // 0x30 - 0x3F
        0xED, 0xEE, 0xEF, 0xF2, 0xF3, 0xF4, 0xf5, 0xF6, 0xF7, 0xF9, 0xFA, 0xFB, 0xFC, 0xFD, 0xFE, 0xFF,
    ];

    /// Sector interleaving per speed group
    const SECTOR_INTERLEAVE: [&'static [usize]; 5] = [
        &[0, 6, 1, 7, 2, 8, 3, 9, 4, 10, 5, 11],
        &[0, 6, 1, 7, 2, 8, 3, 9, 4, 10, 5],
        &[0, 5, 1, 6, 2, 7, 3, 8, 4, 9],
        &[0, 5, 1, 6, 2, 7, 3, 8, 4],
        &[0, 4, 1, 5, 2, 6, 3, 7],
    ];

    /// Sector tag size, in bytes.
    const SECTOR_TAG_SIZE: usize = 12;

    /// Sector data size, in bytes.
    const SECTOR_DATA_SIZE: usize = 512;

    /// Full sector size (tag + data), in bytes.
    const SECTOR_SIZE: usize = Self::SECTOR_TAG_SIZE + Self::SECTOR_DATA_SIZE;

    /// Auto sync group
    const AUTO_SYNC_GROUP: &'static [u8] = &[0xFF, 0x3F, 0xCF, 0xF3, 0xFC, 0xFF];

    /// Address mark
    const ADDRESS_MARK: &'static [u8] = &[0xD5, 0xAA, 0x96];

    /// Data mark
    const DATA_MARK: &'static [u8] = &[0xD5, 0xAA, 0xAD];

    /// Bit slip sequence
    const BIT_SLIP_SEQ: &'static [u8] = &[0xDE, 0xAA, 0xFF, 0xFF];

    fn push_physical(&mut self, data: &[u8]) {
        for b in data {
            self.image.push_byte(self.enc_side, self.enc_track, *b);
        }
    }

    fn push_physical_enc(&mut self, data: &[u8]) {
        for b in data {
            self.image.push_byte(
                self.enc_side,
                self.enc_track,
                Self::GCR_ENCTABLE[*b as usize],
            );
        }
    }

    /// Encodes/mangles logical data into pre-GCR encoded sector data and
    /// appends the checksum calculated using the GCR checksum algorithm.
    fn encode_sector_data(data: &[u8]) -> Vec<u8> {
        // This function has been adapted from Greaseweazle, which in turn
        // incorporates code from FluxEngine by David Given, which in turn is
        // extremely inspired from MESS by Nathan Woods and R. Belmont.

        const LOOKUP_LEN: usize = MacFormatEncoder::SECTOR_SIZE / 3;

        let mut b1: [u8; LOOKUP_LEN + 1] = [0; LOOKUP_LEN + 1];
        let mut b2: [u8; LOOKUP_LEN + 1] = [0; LOOKUP_LEN + 1];
        let mut b3: [u8; LOOKUP_LEN + 1] = [0; LOOKUP_LEN + 1];
        let mut c1: u32 = 0;
        let mut c2: u32 = 0;
        let mut c3: u32 = 0;

        let mut din = data.iter().peekable();

        for j in 0.. {
            c1 = (c1 & 0xff) << 1;
            if (c1 & 0x0100) != 0 {
                c1 += 1;
            }

            let val = *din.next().unwrap();
            c3 += val as u32;
            if (c1 & 0x0100) != 0 {
                c3 += 1;
                c1 &= 0xff;
            }
            b1[j] = val ^ (c1 as u8);

            let val = *din.next().unwrap();
            c2 += val as u32;
            if c3 > 0xff {
                c2 += 1;
                c3 &= 0xff;
            }
            b2[j] = val ^ (c3 as u8);

            if din.peek().is_none() {
                // End of input
                break;
            }

            let val = *din.next().unwrap();
            c1 += val as u32;
            if c2 > 0xff {
                c1 += 1;
                c2 &= 0xff;
            }
            b3[j] = val ^ (c2 as u8);
        }
        let c4 = ((c1 & 0xc0) >> 6) | ((c2 & 0xc0) >> 4) | ((c3 & 0xc0) >> 2);
        b3[LOOKUP_LEN] = 0;

        let mut out = vec![];
        for i in 0..=LOOKUP_LEN {
            let w1 = b1[i] & 0x3f;
            let w2 = b2[i] & 0x3f;
            let w3 = b3[i] & 0x3f;
            let w4 = ((b1[i] & 0xc0) >> 2) | ((b2[i] & 0xc0) >> 4) | ((b3[i] & 0xc0) >> 6);

            out.push(w4);
            out.push(w1);
            out.push(w2);

            if i != LOOKUP_LEN {
                out.push(w3);
            }
        }

        assert_eq!(din.count(), 0);

        // Append GCR checksum
        out.push(c4 as u8 & 0x3f);
        out.push(c3 as u8 & 0x3f);
        out.push(c2 as u8 & 0x3f);
        out.push(c1 as u8 & 0x3f);
        out
    }

    fn push_sector_header(&mut self, side: usize, track: usize, tsector: usize) {
        let mut checksum = 0u8;
        // Auto sync groups
        for _ in 0..6 {
            self.push_physical(Self::AUTO_SYNC_GROUP);
        }

        // Address mark
        self.push_physical(Self::ADDRESS_MARK);

        // Track number low
        self.push_physical_enc(&[(track as u8) & 0x3F]);
        checksum ^= (track as u8) & 0x3F;
        // Sector number
        let tsector = tsector & 0x1F;
        self.push_physical_enc(&[tsector as u8]);
        checksum ^= tsector as u8;
        // Head and track number high. A Twiggy disk has the side alone: its 46 tracks need
        // no high bits, and the Twiggy Mac's driver compares the side with bit 0.
        let hthigh = if self.image.floppy_type == FloppyType::Twiggy {
            side as u8
        } else {
            ((side as u8) << 5) | (((track as u8) >> 6) & 1)
        };
        self.push_physical_enc(&[hthigh]);
        checksum ^= hthigh;
        // Format
        let format = match self.image.floppy_type {
            FloppyType::Mac400K => 0x02,
            FloppyType::Mac800K => 0x22,
            FloppyType::Mfm144M | FloppyType::Mfm720K | FloppyType::Mfm288M => todo!(),
            // What the images in circulation have in their header: the Twiggy Mac's
            // driver doesn't look at it
            FloppyType::Twiggy => 0x01,
        };
        self.push_physical_enc(&[format]);
        checksum ^= format;

        // Checksum
        self.push_physical_enc(&[checksum]);

        // Bit slip sequence
        self.push_physical(Self::BIT_SLIP_SEQ);
    }

    fn push_sector_data(&mut self, id: u8, tag: &[u8], data: &[u8]) {
        // Auto sync group
        self.push_physical(Self::AUTO_SYNC_GROUP);

        // Data mark
        self.push_physical(Self::DATA_MARK);

        // Sector identifier
        self.push_physical_enc(&[id & 0x1F]);

        // Encode tag + data
        let mut sectordata = Vec::with_capacity(Self::SECTOR_SIZE);
        sectordata.extend(tag);
        sectordata.extend(data);
        assert_eq!(sectordata.len(), Self::SECTOR_SIZE);
        let encoded = Self::encode_sector_data(&sectordata);
        self.push_physical_enc(&encoded);

        // Bit slip sequence
        self.push_physical(Self::BIT_SLIP_SEQ);
    }

    /// Encodes logical sectors into a GCR, CLV Macintosh format bitstream
    pub fn encode(
        format: FloppyType,
        data: &'a [u8],
        tags: Option<&'a [u8]>,
        name: &str,
    ) -> Result<FloppyBitData> {
        let mut encoder = Self::new(format, data, tags, name)?;
        encoder.run()?;
        Ok(encoder.image)
    }

    fn run(&mut self) -> Result<()> {
        if self.image.floppy_type == FloppyType::Twiggy {
            self.run_twiggy();
            return Ok(());
        }
        let mut sector_offset = 0usize;

        for track in 0..self.image.get_track_count() {
            self.enc_track = track;
            for side in 0..self.image.get_side_count() {
                self.enc_side = side;

                // Clear the track
                self.image.set_actual_track_length(side, track, 0);

                let speedgroup = track / 16;
                for &tsector in Self::SECTOR_INTERLEAVE[speedgroup] {
                    let sector = sector_offset + tsector;
                    let data = &self.data[(sector * Self::SECTOR_DATA_SIZE)
                        ..((sector + 1) * Self::SECTOR_DATA_SIZE)];
                    let tag = if let Some(t) = self.tags.as_ref() {
                        &t[(sector * Self::SECTOR_TAG_SIZE)..((sector + 1) * Self::SECTOR_TAG_SIZE)]
                    } else {
                        &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
                    };
                    self.push_sector_header(side, track, tsector);
                    self.push_sector_data(tsector as u8, tag, data);
                }
                sector_offset += self.image.floppy_type.get_sectors_on_track(track);

                self.image.origtracktype[side][track] = OriginalTrackType::Sector;
            }
        }
        Ok(())
    }

    /// A Twiggy disk: side 0 has the first half of the sectors, track after track, then
    /// side 1 the second half, as the images in circulation have them. Tracks are padded
    /// with self sync bytes to the length of their zone.
    fn run_twiggy(&mut self) {
        let mut sector_offset = 0usize;
        for side in [0, 1] {
            self.enc_side = side;
            for track in 0..twiggy::TRACKS {
                self.enc_track = track;
                self.image.set_actual_track_length(side, track, 0);
                let count = twiggy::sectors_on_track(track);
                for tsector in interleave_2_to_1(count) {
                    let sector = sector_offset + tsector;
                    let data = &self.data
                        [sector * Self::SECTOR_DATA_SIZE..(sector + 1) * Self::SECTOR_DATA_SIZE];
                    let tag = match self.tags {
                        Some(t) => {
                            &t[sector * Self::SECTOR_TAG_SIZE..(sector + 1) * Self::SECTOR_TAG_SIZE]
                        }
                        None => &[0; Self::SECTOR_TAG_SIZE],
                    };
                    self.push_sector_header(side, track, tsector);
                    self.push_sector_data(tsector as u8, tag, data);
                }
                sector_offset += count;
                let TrackLength::Bits(bits) = self.image.get_track_length(side, track) else {
                    unreachable!()
                };
                for _ in bits / 8..twiggy::track_bits(track).div_ceil(8) {
                    self.push_physical(&[0xFF]);
                }
                self.image.origtracktype[side][track] = OriginalTrackType::Sector;
            }
        }
    }

    fn new(
        format: FloppyType,
        data: &'a [u8],
        tags: Option<&'a [u8]>,
        title: &str,
    ) -> Result<Self> {
        match format {
            FloppyType::Mac400K | FloppyType::Mac800K | FloppyType::Twiggy => (),
            _ => bail!("Unsupported disk format: {:?}", format),
        }
        if data.len() != format.get_logical_size() {
            bail!(
                "Invalid data length: {} (expected {})",
                data.len(),
                format.get_logical_size()
            );
        }
        if let Some(t) = tags.as_ref()
            && t.len() != format.get_sector_count() * Self::SECTOR_TAG_SIZE
        {
            bail!(
                "Invalid tags length: {} (expected {})",
                t.len(),
                format.get_sector_count() * Self::SECTOR_TAG_SIZE
            );
        }

        Ok(Self {
            data,
            tags,
            image: FloppyBitData::new_empty(format, title),
            enc_track: 0,
            enc_side: 0,
        })
    }
}

/// A sector read from a GCR track
struct Sector {
    number: usize,
    /// The format byte of its address field: the number of sides and the interleave
    format: u8,
    /// Its tag and data
    contents: Vec<u8>,
}

/// Reads the sectors back from a GCR Macintosh format bitstream, the way a disk controller reads
/// them
pub struct MacFormatDecoder {
    /// The 6 bits each on-disk byte stands for, `INVALID` for a byte that isn't one
    dectable: [u8; 256],
}

impl MacFormatDecoder {
    const INVALID: u8 = 0xFF;

    /// Nibbles from an address mark to the data mark: past the end of the header and the gap
    /// before the data, a data mark belongs to another sector
    const DATA_MARK_WITHIN: usize = 64;

    /// Nibbles of the encoded tag and data, and of the checksum
    const DATA_NIBBLES: usize = 699;
    const CHECKSUM_NIBBLES: usize = 4;

    /// The bit of the format byte of an address field that is set for a two-sided format
    const FORMAT_TWO_SIDED: u8 = 0x20;

    fn new() -> Self {
        let mut dectable = [Self::INVALID; 256];
        for (value, &byte) in MacFormatEncoder::GCR_ENCTABLE.iter().enumerate() {
            dectable[byte as usize] = value as u8;
        }
        Self { dectable }
    }

    /// The GCR type a disk is formatted as, from the format byte of the first sector on side 0
    /// of track 0: 800K for a two-sided format, 400K for a one-sided one. A one-sided format
    /// writes side 0 only, so the sectors that an earlier two-sided format left on side 1 don't
    /// count. None: no GCR sectors.
    pub fn formatted_type(image: &FloppyBitData) -> Option<FloppyType> {
        if image.get_track_type(0, 0) != TrackType::Bitstream {
            return None;
        }
        let sectors = Self::new().find_sectors(&image.read_track_bytes(0, 0), 0, 0);
        let first = sectors.first()?;
        if first.format & Self::FORMAT_TWO_SIDED != 0 {
            Some(FloppyType::Mac800K)
        } else {
            Some(FloppyType::Mac400K)
        }
    }

    /// A track holds GCR sectors
    pub fn has_sectors(image: &FloppyBitData, side: usize, track: usize) -> bool {
        !Self::new()
            .find_sectors(&image.read_track_bytes(side, track), side, track)
            .is_empty()
    }

    /// The data and the tags of every sector, in logical order, of a disk of the type `format`.
    /// Fails if a sector can't be read: the image would lose it.
    pub fn decode(image: &FloppyBitData, format: FloppyType) -> Result<(Vec<u8>, Vec<u8>)> {
        let sides = match format {
            FloppyType::Mac400K => 1,
            FloppyType::Mac800K => 2,
            _ => bail!("Not a GCR disk: {}", format),
        };
        let decoder = Self::new();
        let sectors = format.get_sector_count();
        let mut data = vec![0; sectors * MacFormatEncoder::SECTOR_DATA_SIZE];
        let mut tags = vec![0; sectors * MacFormatEncoder::SECTOR_TAG_SIZE];

        let mut sector_offset = 0;
        for track in 0..image.get_track_count() {
            let count = format.get_sectors_on_track(track);
            for side in 0..sides {
                if image.get_track_type(side, track) != TrackType::Bitstream {
                    bail!("Track {} side {} is not a bitstream", track, side);
                }
                let mut found = vec![false; count];
                let nibbles = image.read_track_bytes(side, track);
                for sector in decoder.find_sectors(&nibbles, side, track) {
                    if sector.number >= count || found[sector.number] {
                        continue;
                    }
                    found[sector.number] = true;
                    let (tag, sector_data) =
                        sector.contents.split_at(MacFormatEncoder::SECTOR_TAG_SIZE);
                    let n = sector_offset + sector.number;
                    tags[n * MacFormatEncoder::SECTOR_TAG_SIZE..]
                        [..MacFormatEncoder::SECTOR_TAG_SIZE]
                        .copy_from_slice(tag);
                    data[n * MacFormatEncoder::SECTOR_DATA_SIZE..]
                        [..MacFormatEncoder::SECTOR_DATA_SIZE]
                        .copy_from_slice(sector_data);
                }
                if let Some(missing) = found.iter().position(|&f| !f) {
                    bail!(
                        "Track {} side {}: sector {} can't be read",
                        track,
                        side,
                        missing
                    );
                }
                sector_offset += count;
            }
        }
        Ok((data, tags))
    }

    /// The 6-bit values of `nibbles`, None if one isn't a valid on-disk byte
    fn decode_nibbles(&self, nibbles: &[u8]) -> Option<Vec<u8>> {
        nibbles
            .iter()
            .map(|&b| match self.dectable[b as usize] {
                Self::INVALID => None,
                v => Some(v),
            })
            .collect()
    }

    /// The sectors of a track with a good header and data
    fn find_sectors(&self, nibbles: &[u8], side: usize, track: usize) -> Vec<Sector> {
        let mut out = vec![];
        let mut i = 0;
        while let Some(at) = find(&nibbles[i..], MacFormatEncoder::ADDRESS_MARK) {
            let header_at = i + at + MacFormatEncoder::ADDRESS_MARK.len();
            i = header_at;
            // Track, sector, side, format and checksum
            let Some(header) = nibbles
                .get(header_at..header_at + 5)
                .and_then(|h| self.decode_nibbles(h))
            else {
                continue;
            };
            if header[0] ^ header[1] ^ header[2] ^ header[3] != header[4] {
                continue;
            }
            let header_track = usize::from(header[0]) | (usize::from(header[2] & 1) << 6);
            let header_side = usize::from(header[2] >> 5) & 1;
            if header_track != track || header_side != side {
                continue;
            }
            let sector = usize::from(header[1]);
            let window_end = (header_at + Self::DATA_MARK_WITHIN).min(nibbles.len());
            let Some(mark) = find(&nibbles[header_at..window_end], MacFormatEncoder::DATA_MARK)
            else {
                continue;
            };
            let field_at = header_at + mark + MacFormatEncoder::DATA_MARK.len();
            let field_len = 1 + Self::DATA_NIBBLES + Self::CHECKSUM_NIBBLES;
            let Some(field) = nibbles
                .get(field_at..field_at + field_len)
                .and_then(|f| self.decode_nibbles(f))
            else {
                continue;
            };
            if usize::from(field[0]) != sector {
                continue;
            }
            if let Some(contents) = Self::decode_sector_data(&field[1..]) {
                out.push(Sector {
                    number: sector,
                    format: header[3],
                    contents,
                });
            }
        }
        out
    }

    /// Undoes `MacFormatEncoder::encode_sector_data()`: the 524 bytes of tag and data from the
    /// 6-bit values of the field, None if the checksum doesn't match
    fn decode_sector_data(values: &[u8]) -> Option<Vec<u8>> {
        const GROUPS: usize = MacFormatEncoder::SECTOR_SIZE / 3 + 1;

        let mut out = Vec::with_capacity(MacFormatEncoder::SECTOR_SIZE);
        let (mut c1, mut c2, mut c3) = (0u32, 0u32, 0u32);
        let mut v = values.iter().copied();
        for group in 0..GROUPS {
            let w4 = v.next()?;
            let b1 = v.next()? | ((w4 << 2) & 0xC0);
            let b2 = v.next()? | ((w4 << 4) & 0xC0);

            c1 = (c1 & 0xFF) << 1;
            if c1 & 0x100 != 0 {
                c1 += 1;
            }
            let val = b1 ^ c1 as u8;
            c3 += u32::from(val);
            if c1 & 0x100 != 0 {
                c3 += 1;
                c1 &= 0xFF;
            }
            out.push(val);

            let val = b2 ^ c3 as u8;
            c2 += u32::from(val);
            if c3 > 0xFF {
                c2 += 1;
                c3 &= 0xFF;
            }
            out.push(val);

            if group == GROUPS - 1 {
                break;
            }
            let b3 = v.next()? | ((w4 << 6) & 0xC0);
            let val = b3 ^ c2 as u8;
            c1 += u32::from(val);
            if c2 > 0xFF {
                c1 += 1;
                c2 &= 0xFF;
            }
            out.push(val);
        }
        let c4 = ((c1 & 0xC0) >> 6) | ((c2 & 0xC0) >> 4) | ((c3 & 0xC0) >> 2);
        let checksum = [c4, c3, c2, c1].map(|c| c as u8 & 0x3F);
        (v.collect::<Vec<_>>() == checksum).then_some(out)
    }
}

/// Where `pattern` first starts in `bytes`
fn find(bytes: &[u8], pattern: &[u8]) -> Option<usize> {
    bytes.windows(pattern.len()).position(|w| w == pattern)
}

/// Every other sector, then the ones between
fn interleave_2_to_1(count: usize) -> Vec<usize> {
    let half = count.div_ceil(2);
    (0..count)
        .map(|i| if i % 2 == 0 { i / 2 } else { half + i / 2 })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(len: usize) -> Vec<u8> {
        let mut rng = rand::rng();
        (0..len).map(|_| rand::Rng::random(&mut rng)).collect()
    }

    #[test]
    fn sectors_read_back_as_written() {
        for format in [FloppyType::Mac400K, FloppyType::Mac800K] {
            let data = random(format.get_logical_size());
            let tags = random(format.get_sector_count() * 12);
            let image = MacFormatEncoder::encode(format, &data, Some(&tags), "").unwrap();
            let (read_data, read_tags) = MacFormatDecoder::decode(&image, format).unwrap();
            assert!(read_data == data, "{:?}", format);
            assert!(read_tags == tags, "{:?}", format);
        }
    }

    #[test]
    fn an_800k_disk_formatted_one_sided_reads_as_400k() {
        let data = random(FloppyType::Mac400K.get_logical_size());
        let one_sided = MacFormatEncoder::encode(FloppyType::Mac400K, &data, None, "").unwrap();
        let mut image = FloppyBitData::new(FloppyType::Mac800K, "");
        assert_eq!(image.formatted_type(), FloppyType::Mac800K);
        for track in 0..one_sided.get_track_count() {
            let TrackLength::Bits(len) = one_sided.get_track_length(0, track) else {
                unreachable!()
            };
            for i in 0..len {
                image.set_track_bit(0, track, i, one_sided.get_track_bit(0, track, i));
            }
        }
        let format = image.formatted_type();
        assert_eq!(format, FloppyType::Mac400K);
        let (read_data, _) = MacFormatDecoder::decode(&image, format).unwrap();
        assert!(read_data == data);
    }

    #[test]
    fn a_400k_disk_formatted_two_sided_reads_as_800k() {
        let data = random(FloppyType::Mac800K.get_logical_size());
        let mut image = MacFormatEncoder::encode(FloppyType::Mac800K, &data, None, "").unwrap();
        image.floppy_type = FloppyType::Mac400K;
        assert_eq!(image.formatted_type(), FloppyType::Mac800K);
        assert!(image.decode().unwrap().data == data);
    }

    #[test]
    fn an_800k_disk_reformatted_one_sided_reads_as_400k() {
        // Side 1 keeps the sectors of the earlier two-sided format
        let old = random(FloppyType::Mac800K.get_logical_size());
        let mut image = MacFormatEncoder::encode(FloppyType::Mac800K, &old, None, "").unwrap();
        let data = random(FloppyType::Mac400K.get_logical_size());
        let one_sided = MacFormatEncoder::encode(FloppyType::Mac400K, &data, None, "").unwrap();
        for track in 0..one_sided.get_track_count() {
            let TrackLength::Bits(len) = one_sided.get_track_length(0, track) else {
                unreachable!()
            };
            image.set_actual_track_length(0, track, len);
            for i in 0..len {
                image.set_track_bit(0, track, i, one_sided.get_track_bit(0, track, i));
            }
        }
        let format = image.formatted_type();
        assert_eq!(format, FloppyType::Mac400K);
        let (read_data, _) = MacFormatDecoder::decode(&image, format).unwrap();
        assert!(read_data == data);
    }

    #[test]
    fn a_sector_across_the_start_of_a_track_is_read() {
        let format = FloppyType::Mac800K;
        let data = random(format.get_logical_size());
        let mut image = MacFormatEncoder::encode(format, &data, None, "").unwrap();
        // Turn track 5 side 1 so that its first sector straddles the start of the track
        let TrackLength::Bits(len) = image.get_track_length(1, 5) else {
            unreachable!()
        };
        let bits: Vec<bool> = (0..len).map(|i| image.get_track_bit(1, 5, i)).collect();
        for (i, bit) in bits.iter().cycle().skip(len - 2000).take(len).enumerate() {
            image.set_track_bit(1, 5, i, *bit);
        }
        let (read_data, _) = MacFormatDecoder::decode(&image, format).unwrap();
        assert!(read_data == data);
    }

    #[test]
    fn a_damaged_sector_fails_the_decode() {
        let format = FloppyType::Mac400K;
        let data = random(format.get_logical_size());
        let mut image = MacFormatEncoder::encode(format, &data, None, "").unwrap();
        // Flip bits in the middle of the first sector's data field: its checksum fails
        for i in 2000..2008 {
            let bit = image.get_track_bit(0, 3, i);
            image.set_track_bit(0, 3, i, !bit);
        }
        let e = MacFormatDecoder::decode(&image, format).unwrap_err();
        assert!(e.to_string().starts_with("Track 3 side 0: sector"), "{}", e);
    }

    #[test]
    fn interleave_takes_every_sector() {
        let mut order = interleave_2_to_1(21);
        assert_eq!(order[..4], [0, 11, 1, 12]);
        order.sort();
        assert_eq!(order, (0..21).collect::<Vec<_>>());
    }

    #[test]
    fn twiggy_tracks() {
        let data = vec![0; FloppyType::Twiggy.get_logical_size()];
        let image = MacFormatEncoder::encode(FloppyType::Twiggy, &data, None, "t").unwrap();
        assert_eq!(image.get_track_count(), 46);
        assert_eq!(image.get_side_count(), 2);
        for (track, bits) in [(0, 136_840), (45, 93_304)] {
            assert_eq!(
                image.get_track_length(1, track),
                TrackLength::Bits(bits),
                "track {}",
                track
            );
        }
    }
}
