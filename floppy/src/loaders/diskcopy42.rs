//! Apple DiskCopy 4.2 format
//! Sector-based image format
//! https://www.discferret.com/wiki/Apple_DiskCopy_4.2

use super::FloppyImageLoader;
use crate::{FloppyBitData, FloppySectorData, FloppyType};

use anyhow::{Result, bail};
use binrw::io::Cursor;
use binrw::{BinRead, binrw};

#[binrw]
#[derive(Debug, Clone, Copy)]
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
}

#[binrw]
#[derive(Debug, Clone, Copy)]
enum Dc42Format {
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
    #[br(args { count: name_len as usize }, pad_size_to = 63, map = |s: Vec<u8>| String::from_utf8_lossy(&s).to_string())]
    #[bw(map = |s: &String| s.as_bytes().to_vec(), pad_size_to = 63)]
    pub name: String,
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
            _ => bail!(
                "Unknown type, encoding: {:?} format: {:?}",
                self.encoding,
                self.format
            ),
        }
    }
}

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
    /// header fit the size of the image, with padding after the tags or not. This is stricter
    /// than `Autodetect`, for a drive that also takes raw images, whose first sector could
    /// hold the magic word.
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

    /// Parses a DiskCopy 4.2 image: the data and tags of its sectors. The disk takes the name
    /// the image gives it, or `filename` if it has none.
    pub fn parse(data: &[u8], filename: Option<&str>) -> Result<FloppySectorData> {
        let mut cursor = Cursor::new(data);
        let raw = Dc42Raw::read(&mut cursor)?;
        let title = if raw.name.is_empty() {
            filename.unwrap_or_default()
        } else {
            &raw.name
        };

        let floppytype = raw.get_type()?;
        if raw.data.len() != floppytype.get_logical_size() {
            bail!(
                "Image data length is {}, but expected {}",
                raw.data.len(),
                floppytype.get_logical_size()
            );
        }
        Ok(FloppySectorData {
            floppy_type: floppytype,
            data: raw.data,
            tags: raw.tags,
            title: title.to_owned(),
            write_protected: false,
        })
    }
}

impl FloppyImageLoader for Diskcopy42 {
    fn load(data: &[u8], filename: Option<&str>) -> Result<FloppyBitData> {
        Self::parse(data, filename)?.encode()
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
}
