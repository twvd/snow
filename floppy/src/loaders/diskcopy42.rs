//! Apple DiskCopy 4.2 format
//! Sector-based image format
//! https://www.discferret.com/wiki/Apple_DiskCopy_4.2

use super::FloppyImageLoader;
use crate::{FloppyBitData, FloppySectorData, FloppyType};

use anyhow::{Result, bail};
use binrw::io::Cursor;
use binrw::{BinRead, BinWrite, binrw};
use encoding_rs::MACINTOSH;

#[binrw]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dc42Encoding {
    /// 00 = GCR CLV ssdd (400k)
    #[brw(magic = 0u8)]
    GcrClvSsDd,
    /// 01 = GCR CLV dsdd (800k)
    #[brw(magic = 1u8)]
    GcrClvDsDd,
    /// 02 = MFM CAV dsdd (720k)
    #[brw(magic = 2u8)]
    MfmCavDsDd,
    /// 03 = MFM CAV dshd (1440k)
    #[brw(magic = 3u8)]
    MfmCavDsHd,
    /// $54 = Twiggy, as in the images of the Lisa 1 and the Twiggy Mac in circulation
    #[brw(magic = 0x54u8)]
    Twiggy,
}

#[binrw]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dc42Format {
    /// $01 = Lisa, as in the Twiggy images in circulation
    #[brw(magic = 0x01u8)]
    Lisa,
    /// $02 = Mac 400k
    #[brw(magic = 0x02u8)]
    Mac400K,
    /// $12 = Lisa 400k (observed, documentation error claims this is for mac 400k disks, but this is wrong)
    #[brw(magic = 0x12u8)]
    Lisa400K,
    /// $22 = Disk formatted as Mac 800k
    #[brw(magic = 0x22u8)]
    Mac800K,
    /// $24 = Disk formatted as Prodos 800k (AppleIIgs format)
    #[brw(magic = 0x24u8)]
    Prodos800K,
    /// $96 = INVALID
    #[brw(magic = 0x96u8)]
    Invalid,
}

#[binrw]
#[brw(big)]
#[derive(Debug)]
struct Dc42Raw {
    #[bw(calc = name.len() as u8)]
    pub name_len: u8,
    /// The bytes of the name, in the Mac's character set
    #[br(args { count: name_len as usize }, pad_size_to = 63)]
    #[bw(pad_size_to = 63)]
    pub name: Vec<u8>,
    #[bw(calc = data.len() as u32)]
    pub data_size: u32,
    #[bw(calc = tags.len() as u32)]
    pub tag_size: u32,
    pub data_crc: u32,
    pub tag_crc: u32,
    pub encoding: Dc42Encoding,
    pub format: Dc42Format,
    #[brw(magic = 0x0100u16)]
    #[br(args { count: data_size as usize })]
    pub data: Vec<u8>,
    #[br(args { count: tag_size as usize })]
    pub tags: Vec<u8>,
}

impl Dc42Raw {
    pub fn get_type(&self) -> Result<FloppyType> {
        match (self.encoding, self.format) {
            (Dc42Encoding::GcrClvSsDd, Dc42Format::Mac400K) => Ok(FloppyType::Mac400K),
            (Dc42Encoding::GcrClvSsDd, Dc42Format::Lisa400K) => Ok(FloppyType::Mac400K),
            (Dc42Encoding::GcrClvDsDd, Dc42Format::Mac800K) => Ok(FloppyType::Mac800K),
            (Dc42Encoding::GcrClvDsDd, Dc42Format::Prodos800K) => Ok(FloppyType::Mac800K),
            (Dc42Encoding::MfmCavDsHd, _) => Ok(FloppyType::Mfm144M),
            (Dc42Encoding::MfmCavDsDd, _) => Ok(FloppyType::Mfm720K),
            (Dc42Encoding::Twiggy, _) => Ok(FloppyType::Twiggy),
            _ => bail!(
                "Unknown type, encoding: {:?} format: {:?}",
                self.encoding,
                self.format
            ),
        }
    }
}

/// What a DiskCopy 4.2 image says of its disk, besides the sectors: its name and how it is
/// formatted, and the bytes past its tags. Saving the sectors back keeps what still holds.
#[derive(Debug, Clone)]
pub struct Dc42Header {
    /// The name, as stored in the file
    name: Vec<u8>,
    encoding: Dc42Encoding,
    format: Dc42Format,
    /// The bytes after the tags, written back as they are: some tools pad their images, such
    /// as BLU, the Lisa's disk utility, with $1A
    trailer: Vec<u8>,
}

impl Dc42Header {
    /// The header of an image of `sectors`, from `kept`, the header of the file they came from,
    /// or of a new file named as the disk:
    ///
    /// - the encoding is the one of the type of the disk;
    /// - the format byte is $02 for a 400K disk, unless the file says it is a Lisa disk ($12);
    /// - the format byte of an 800K disk is $22 for an HFS or MFS volume, $24 for a ProDOS
    ///   volume, or else the one the file had ($22 for a new file);
    /// - the format byte of an MFM disk is $22;
    /// - the encoding byte of a Twiggy disk is $54, and its format byte the one the file had, or
    ///   $01 for a new file, as in the Twiggy images in circulation;
    /// - the bytes after the tags are those the file had, none for a new file.
    ///
    /// Fails for a 2.88MB disk: DiskCopy 4.2 has no encoding for it.
    pub fn new(sectors: &FloppySectorData, kept: Option<&Self>) -> Result<Self> {
        let encoding = match sectors.floppy_type {
            FloppyType::Mac400K => Dc42Encoding::GcrClvSsDd,
            FloppyType::Mac800K => Dc42Encoding::GcrClvDsDd,
            FloppyType::Mfm144M => Dc42Encoding::MfmCavDsHd,
            FloppyType::Mfm720K => Dc42Encoding::MfmCavDsDd,
            FloppyType::Twiggy => Dc42Encoding::Twiggy,
            FloppyType::Mfm288M => bail!("DiskCopy 4.2 has no {} disk type", sectors.floppy_type),
        };
        // The format byte the file had, for a disk of the same encoding
        let kept_format = kept
            .filter(|kept| kept.encoding == encoding)
            .map(|kept| kept.format);
        let format = match sectors.floppy_type {
            FloppyType::Mac400K => match kept_format {
                Some(Dc42Format::Lisa400K) => Dc42Format::Lisa400K,
                _ => Dc42Format::Mac400K,
            },
            FloppyType::Mac800K => match detect_volume_format(&sectors.data) {
                Some(format) => format,
                None => kept_format.unwrap_or(Dc42Format::Mac800K),
            },
            FloppyType::Mfm144M | FloppyType::Mfm720K | FloppyType::Mfm288M => Dc42Format::Mac800K,
            FloppyType::Twiggy => kept_format.unwrap_or(Dc42Format::Lisa),
        };
        let name = match kept {
            Some(kept) => kept.name.clone(),
            None => encode_mac_roman_name(&sectors.title),
        };
        let trailer = kept.map(|kept| kept.trailer.clone()).unwrap_or_default();
        Ok(Self {
            name,
            encoding,
            format,
            trailer,
        })
    }
}

/// The name of a disk in a new file: its title in the Mac's character set, MacRoman, with "?"
/// for a character MacRoman lacks, cut to NAME_MAX characters, which are a byte each.
fn encode_mac_roman_name(title: &str) -> Vec<u8> {
    let mut name = Vec::new();
    let mut utf8 = [0; 4];
    for c in title.chars().take(NAME_MAX) {
        // encode() writes a character MacRoman lacks as an HTML character reference
        let (bytes, _, unmappable) = MACINTOSH.encode(c.encode_utf8(&mut utf8));
        if unmappable {
            name.push(b'?');
        } else {
            name.push(bytes[0]);
        }
    }
    name
}

/// The format byte an 800K disk takes from the volume on it, from its block 2: $22 for the
/// master directory block of an HFS or MFS volume, $24 for the key block of a ProDOS volume
/// directory. None for another disk.
fn detect_volume_format(data: &[u8]) -> Option<Dc42Format> {
    let block = data.get(2 * 512..3 * 512)?;
    match [block[0], block[1]] {
        // "BD", HFS, and MFS
        [0x42, 0x44] | [0xD2, 0xD7] => Some(Dc42Format::Mac800K),
        // No previous block, and the storage type of a volume directory header
        [0, 0] if block[4] & 0xF0 == 0xF0 => Some(Dc42Format::Prodos800K),
        _ => None,
    }
}

/// The DiskCopy 4.2 checksum: add each big-endian word, then rotate right by one
fn compute_checksum(bytes: &[u8]) -> u32 {
    bytes.chunks_exact(2).fold(0, |sum: u32, word| {
        sum.wrapping_add(u32::from(u16::from_be_bytes([word[0], word[1]])))
            .rotate_right(1)
    })
}

/// DiskCopy leaves the tags of the first sector out of the tag checksum
const TAG_CHECKSUM_FROM: usize = 12;

/// The disk name takes up to 63 bytes
const NAME_MAX: usize = 63;

/// The tags of a sector of a GCR disk
const TAG_SIZE: usize = 12;

/// Where the header holds the size of the data, the size of the tags, and the magic word
const DATA_SIZE_AT: usize = 0x40;
const TAG_SIZE_AT: usize = 0x44;
const MAGIC_AT: usize = 0x52;
/// The size of the header, which the data follows
const HEADER_SIZE: usize = 0x54;

/// Apple DiskCopy 4.2 image loader
pub struct Diskcopy42 {}

impl Diskcopy42 {
    /// Whether `data` is a DiskCopy 4.2 image: it has the magic word, and the sizes in its
    /// header fit the size of the image, with padding after the tags or not. The sizes are
    /// checked because the first sector of a raw image could hold the magic word.
    pub fn detect(data: &[u8]) -> bool {
        let size = |at: usize| {
            data.get(at..at + 4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
        };
        let (Some(data_size), Some(tag_size)) = (size(DATA_SIZE_AT), size(TAG_SIZE_AT)) else {
            return false;
        };
        data.get(MAGIC_AT..MAGIC_AT + 2) == Some(&[0x01, 0x00])
            && data_size > 0
            && data_size % 512 == 0
            && HEADER_SIZE + data_size + tag_size <= data.len()
    }

    /// Parses a DiskCopy 4.2 image: the data and tags of its sectors, and its header. The disk
    /// takes the name the image gives it, or `filename` if it has none.
    pub fn parse(data: &[u8], filename: Option<&str>) -> Result<(FloppySectorData, Dc42Header)> {
        let mut cursor = Cursor::new(data);
        let raw = Dc42Raw::read(&mut cursor)?;
        let title = if raw.name.is_empty() {
            filename.unwrap_or_default().to_owned()
        } else {
            // Every byte is a MacRoman character
            MACINTOSH
                .decode_without_bom_handling(&raw.name)
                .0
                .into_owned()
        };

        let floppytype = raw.get_type()?;
        if raw.data.len() != floppytype.get_logical_size() {
            bail!(
                "Image data length is {}, but expected {}",
                raw.data.len(),
                floppytype.get_logical_size()
            );
        }
        let header = Dc42Header {
            name: raw.name.clone(),
            encoding: raw.encoding,
            format: raw.format,
            trailer: data[cursor.position() as usize..].to_vec(),
        };
        let mut sectors = FloppySectorData::new(&raw.data, &title)?;
        sectors.tags = raw.tags;
        Ok((sectors, header))
    }

    /// Writes a DiskCopy 4.2 image of `sectors`, with `header` (see `Dc42Header::new()`). A GCR
    /// disk has the tags of its sectors, zeroes if it has none; an MFM disk has none, as
    /// DiskCopy makes them.
    pub fn write(
        sectors: &FloppySectorData,
        header: &Dc42Header,
        w: &mut impl std::io::Write,
    ) -> Result<()> {
        let mut tags = sectors.tags.clone();
        let tag_size = match sectors.floppy_type {
            FloppyType::Mac400K | FloppyType::Mac800K | FloppyType::Twiggy => {
                sectors.floppy_type.get_sector_count() * TAG_SIZE
            }
            FloppyType::Mfm144M | FloppyType::Mfm720K | FloppyType::Mfm288M => 0,
        };
        tags.resize(tag_size, 0);
        let raw = Dc42Raw {
            name: header.name.clone(),
            data_crc: compute_checksum(&sectors.data),
            tag_crc: tags.get(TAG_CHECKSUM_FROM..).map_or(0, compute_checksum),
            encoding: header.encoding,
            format: header.format,
            data: sectors.data.clone(),
            tags,
        };
        let mut cursor = Cursor::new(vec![]);
        raw.write(&mut cursor)?;
        w.write_all(cursor.get_ref())?;
        w.write_all(&header.trailer)?;
        Ok(())
    }
}

impl FloppyImageLoader for Diskcopy42 {
    fn load(data: &[u8], filename: Option<&str>) -> Result<FloppyBitData> {
        Self::parse(data, filename)?.0.encode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_wants_the_sizes_to_fit_the_image() {
        let mut file = vec![0; HEADER_SIZE + 409600 + 9600];
        file[DATA_SIZE_AT..DATA_SIZE_AT + 4].copy_from_slice(&409600u32.to_be_bytes());
        file[TAG_SIZE_AT..TAG_SIZE_AT + 4].copy_from_slice(&9600u32.to_be_bytes());
        file[MAGIC_AT] = 0x01;
        assert!(Diskcopy42::detect(&file));
        // Padding after the tags
        file.push(0x1A);
        assert!(Diskcopy42::detect(&file));
        file.truncate(file.len() - 2);
        assert!(!Diskcopy42::detect(&file));
        // A raw image whose first sector has the magic word
        let mut raw = vec![0; 409600];
        raw[MAGIC_AT] = 0x01;
        assert!(!Diskcopy42::detect(&raw));
    }

    /// A DiskCopy 4.2 image of `sectors`, as a new file
    fn image(sectors: &FloppySectorData) -> Vec<u8> {
        write(sectors, None).0
    }

    /// A DiskCopy 4.2 image of `sectors`, with the header `kept`, and the header written
    fn write(sectors: &FloppySectorData, kept: Option<&Dc42Header>) -> (Vec<u8>, Dc42Header) {
        let header = Dc42Header::new(sectors, kept).unwrap();
        let mut out = vec![];
        Diskcopy42::write(sectors, &header, &mut out).unwrap();
        (out, header)
    }

    /// The encoding and format bytes of an image
    fn type_bytes(image: &[u8]) -> [u8; 2] {
        [image[0x50], image[0x51]]
    }

    #[test]
    fn a_written_image_reads_back() {
        let mut sectors = FloppySectorData::new(&vec![0x55; 819200], "Disk").unwrap();
        sectors.tags = vec![0xAA; 1600 * 12];
        let file = image(&sectors);
        assert_eq!(type_bytes(&file), [0x01, 0x22]);
        let (read, header) = Diskcopy42::parse(&file, None).unwrap();
        assert_eq!(read, sectors);
        assert_eq!(header.name, b"Disk");
        // The checksums are DiskCopy's: of the data, and of the tags past the first sector's
        let crc = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
        assert_eq!(crc(0x48), compute_checksum(&sectors.data));
        assert_eq!(crc(0x4C), compute_checksum(&sectors.tags[12..]));
    }

    #[test]
    fn the_padding_after_the_tags_is_kept() {
        let sectors = FloppySectorData::new(&vec![0; 409600], "").unwrap();
        let mut file = image(&sectors);
        file.extend([0x1A; 100]);
        let (read, header) = Diskcopy42::parse(&file, None).unwrap();
        assert_eq!(write(&read, Some(&header)).0, file);
    }

    #[test]
    fn the_name_is_written_back_as_the_file_holds_it() {
        let sectors = FloppySectorData::new(&vec![0; 409600], "").unwrap();
        let mut file = image(&sectors);
        // 63 bytes in the Mac's character set, which aren't UTF-8
        file[0] = 63;
        file[1..64].fill(0x8F);
        let (read, header) = Diskcopy42::parse(&file, None).unwrap();
        assert_eq!(write(&read, Some(&header)).0, file);
    }

    #[test]
    fn the_name_is_in_macroman() {
        let sectors = FloppySectorData::new(&vec![0; 409600], "Syst\u{e8}me").unwrap();
        let file = image(&sectors);
        assert_eq!(&file[..8], b"\x07Syst\x8Fme");
        let (read, _) = Diskcopy42::parse(&file, None).unwrap();
        assert_eq!(read.title, "Syst\u{e8}me");

        // A character MacRoman lacks is a "?", and the name is cut to 63 characters
        let title = format!("\u{263A}{}", "\u{e9}".repeat(70));
        let sectors = FloppySectorData::new(&vec![0; 409600], &title).unwrap();
        let file = image(&sectors);
        assert_eq!(file[0], 63);
        assert_eq!(file[1], b'?');
        assert_eq!(file[2..64], [0x8E; 62]);
    }

    #[test]
    fn a_twiggy_disk_has_its_own_type_bytes() {
        let data = vec![0; FloppyType::Twiggy.get_logical_size()];
        let sectors = FloppySectorData::new(&data, "").unwrap();
        let file = image(&sectors);
        assert_eq!(type_bytes(&file), [0x54, 0x01]);
        let (read, _) = Diskcopy42::parse(&file, None).unwrap();
        assert_eq!(read.floppy_type, FloppyType::Twiggy);
        assert_eq!(read.tags.len(), 2 * 851 * 12);
    }

    #[test]
    fn a_2_88mb_disk_has_no_diskcopy_type() {
        let sectors = FloppySectorData::new(&vec![0; 2880 * 1024], "").unwrap();
        assert_eq!(sectors.floppy_type, FloppyType::Mfm288M);
        assert!(Dc42Header::new(&sectors, None).is_err());
    }

    #[test]
    fn a_gcr_disk_has_tags_and_an_mfm_disk_none() {
        let sectors = FloppySectorData::new(&vec![0; 409600], "").unwrap();
        let (read, _) = Diskcopy42::parse(&image(&sectors), None).unwrap();
        assert_eq!(read.tags, vec![0; 800 * 12]);

        for (size, encoding) in [(1474560, 0x03), (737280, 0x02)] {
            let sectors = FloppySectorData::new(&vec![0; size], "").unwrap();
            let file = image(&sectors);
            assert_eq!(type_bytes(&file), [encoding, 0x22]);
            let (read, _) = Diskcopy42::parse(&file, None).unwrap();
            assert_eq!(read.floppy_type, sectors.floppy_type);
            assert!(read.tags.is_empty());
        }
    }

    #[test]
    fn the_format_byte_follows_the_volume() {
        let mut sectors = FloppySectorData::new(&vec![0; 819200], "").unwrap();
        let (_, mut kept) = Diskcopy42::parse(&image(&sectors), None).unwrap();

        // A ProDOS volume: $24, then kept for a disk with no volume known
        sectors.data[1024 + 4] = 0xF5;
        let out;
        (out, kept) = write(&sectors, Some(&kept));
        assert_eq!(type_bytes(&out), [0x01, 0x24]);
        sectors.data[1024 + 4] = 0;
        sectors.data[1024] = 0x12;
        let out;
        (out, kept) = write(&sectors, Some(&kept));
        assert_eq!(type_bytes(&out), [0x01, 0x24]);

        // An HFS volume: $22
        sectors.data[1024..1026].copy_from_slice(b"BD");
        assert_eq!(type_bytes(&write(&sectors, Some(&kept)).0), [0x01, 0x22]);
    }

    #[test]
    fn a_disk_formatted_to_another_type_takes_its_type() {
        // An 800K disk reformatted as 400K
        let sectors = FloppySectorData::new(&vec![0; 819200], "").unwrap();
        let (_, kept) = Diskcopy42::parse(&image(&sectors), None).unwrap();
        let sectors = FloppySectorData::new(&vec![0; 409600], "").unwrap();
        assert_eq!(type_bytes(&write(&sectors, Some(&kept)).0), [0x00, 0x02]);
    }

    #[test]
    fn a_lisa_disk_stays_one() {
        let sectors = FloppySectorData::new(&vec![0; 409600], "").unwrap();
        let mut file = image(&sectors);
        file[0x51] = 0x12;
        let (sectors, kept) = Diskcopy42::parse(&file, None).unwrap();
        assert_eq!(type_bytes(&write(&sectors, Some(&kept)).0), [0x00, 0x12]);
    }
}
