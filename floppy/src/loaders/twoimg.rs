//! Apple II 2IMG ('.2mg') format
//! A 64-byte header in front of a sector image. Only the ProDOS order 3.5"
//! disk sizes make sense in a Macintosh drive; the data is then a raw image.
//! The Apple IIe Card's 5.25" drives take the header apart with [`TwoImg::parse`].
//! https://gswv.apple2.org.za/a2zine/Docs/DiskImage_2MG_Info.txt

use super::{FloppyImageLoader, RawImage};
use crate::{FloppyBitData, FloppySectorData};

use anyhow::{Result, bail};

/// Flags field: the disk is write-protected
const FLAG_LOCKED: u32 = 1 << 31;

pub struct TwoImg {}

/// The parts of a 2IMG file
pub struct TwoImgData<'a> {
    /// Image format field (`TwoImg::FORMAT_DOS`, `TwoImg::FORMAT_PRODOS`, 2 = nibbles)
    pub format: u32,
    /// The disk is write-protected
    pub locked: bool,
    /// The sector image
    pub data: &'a [u8],
    /// What the file holds before the sector image: the header
    pub header: &'a [u8],
    /// What the file holds after the sector image: a comment and the creator's data, if any
    pub trailer: &'a [u8],
}

impl TwoImg {
    /// Image format field: the data is in DOS 3.3 sector order
    pub const FORMAT_DOS: u32 = 0;
    /// Image format field: the data is in ProDOS block order
    pub const FORMAT_PRODOS: u32 = 1;

    pub fn detect(data: &[u8]) -> bool {
        data.len() >= 64 && data[0..4] == *b"2IMG"
    }

    /// Whether `header`, the start of a 2IMG file, locks its disk: it is then write-protected
    pub fn locked(header: &[u8]) -> bool {
        Self::detect(header) && le32(header, FLAGS) & FLAG_LOCKED != 0
    }

    pub fn parse(data: &[u8]) -> Result<TwoImgData<'_>> {
        if !Self::detect(data) {
            bail!("Not a 2IMG image");
        }
        let offset = le32(data, DATA_OFFSET) as usize;
        let len = le32(data, 0x1C) as usize;
        let Some(sectors) = data.get(offset..offset + len) else {
            bail!("2IMG data out of bounds");
        };
        if offset < HEADER_LEN {
            bail!("2IMG data inside the header");
        }
        Ok(TwoImgData {
            format: le32(data, 0x0C),
            locked: Self::locked(data),
            data: sectors,
            header: &data[..offset],
            trailer: &data[offset + len..],
        })
    }

    /// The header of a new 2IMG file of a ProDOS order disk, with no data
    pub fn make_header() -> Vec<u8> {
        let mut header = vec![0; HEADER_LEN];
        header[0..4].copy_from_slice(b"2IMG");
        header[4..8].copy_from_slice(b"SNOW");
        header[0x08..0x0A].copy_from_slice(&(HEADER_LEN as u16).to_le_bytes());
        header[0x0A..0x0C].copy_from_slice(&1u16.to_le_bytes());
        set_le32(&mut header, 0x0C, Self::FORMAT_PRODOS);
        set_le32(&mut header, DATA_OFFSET, HEADER_LEN as u32);
        header
    }

    /// Updates `header`, the start of a 2IMG file, for data of `len` bytes: the block count,
    /// the data length, and the offsets of the comment and the creator's data that follow the
    /// data. Those before the data stay. It also clears the lock flag: a disk being saved
    /// isn't write-protected.
    pub fn update_header(header: &mut [u8], len: usize) {
        let old_len = le32(header, DATA_LEN);
        let data_end = le32(header, DATA_OFFSET) + old_len;
        let len = len as u32;
        set_le32(header, FLAGS, le32(header, FLAGS) & !FLAG_LOCKED);
        set_le32(header, BLOCKS, len / 512);
        set_le32(header, DATA_LEN, len);
        for field in [COMMENT_OFFSET, CREATOR_DATA_OFFSET] {
            let offset = le32(header, field);
            if offset != 0 && offset >= data_end {
                set_le32(header, field, offset - old_len + len);
            }
        }
    }

    /// Writes a 2IMG image of `sectors`: `header` (see `update_header()`), the data, and the
    /// `trailer` of the file they came from. The tags are lost: a 2IMG image has none.
    pub fn write(
        sectors: &FloppySectorData,
        header: &[u8],
        trailer: &[u8],
        w: &mut impl std::io::Write,
    ) -> Result<()> {
        w.write_all(header)?;
        w.write_all(&sectors.data)?;
        w.write_all(trailer)?;
        Ok(())
    }
}

/// The length of the header, and the offsets of its fields
const HEADER_LEN: usize = 0x40;
const FLAGS: usize = 0x10;
const BLOCKS: usize = 0x14;
const DATA_OFFSET: usize = 0x18;
const DATA_LEN: usize = 0x1C;
const COMMENT_OFFSET: usize = 0x20;
const CREATOR_DATA_OFFSET: usize = 0x28;

fn le32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn set_le32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

impl TwoImgData<'_> {
    /// The sectors of a 3.5" disk in ProDOS block order, which is also the sector order of a Mac
    /// disk. A locked image gives a write-protected disk.
    pub fn to_sectors(&self, filename: Option<&str>) -> Result<FloppySectorData> {
        if self.format != TwoImg::FORMAT_PRODOS {
            bail!("Unsupported 2IMG image format {}", self.format);
        }
        let mut sectors = RawImage::parse(self.data, filename)?;
        sectors.write_protected = self.locked;
        Ok(sectors)
    }
}

impl FloppyImageLoader for TwoImg {
    fn load(data: &[u8], filename: Option<&str>) -> Result<FloppyBitData> {
        Self::parse(data)?.to_sectors(filename)?.encode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Floppy;

    fn image(format: u32, flags: u32, len: usize) -> Vec<u8> {
        let mut v = vec![0; 64 + len];
        v[0..4].copy_from_slice(b"2IMG");
        v[0x08..0x0A].copy_from_slice(&64u16.to_le_bytes());
        v[0x0C..0x10].copy_from_slice(&format.to_le_bytes());
        v[0x10..0x14].copy_from_slice(&flags.to_le_bytes());
        v[0x14..0x18].copy_from_slice(&((len / 512) as u32).to_le_bytes());
        v[0x18..0x1C].copy_from_slice(&64u32.to_le_bytes());
        v[0x1C..0x20].copy_from_slice(&(len as u32).to_le_bytes());
        v
    }

    #[test]
    fn prodos_800k() {
        let img = TwoImg::load(&image(TwoImg::FORMAT_PRODOS, 0, 819200), None).unwrap();
        assert!(!img.get_write_protect());
    }

    #[test]
    fn locked() {
        let img = TwoImg::load(&image(TwoImg::FORMAT_PRODOS, FLAG_LOCKED, 819200), None).unwrap();
        assert!(img.get_write_protect());
    }

    #[test]
    fn dos_order_rejected() {
        assert!(TwoImg::load(&image(TwoImg::FORMAT_DOS, 0, 819200), None).is_err());
    }

    #[test]
    fn a_comment_before_the_data_stays_where_it_is() {
        let image = image(TwoImg::FORMAT_PRODOS, 0, 819200);
        let mut file = image[..64].to_vec();
        file.extend_from_slice(b"Hello");
        file.extend_from_slice(&image[64..]);
        file[0x18..0x1C].copy_from_slice(&69u32.to_le_bytes());
        file[0x20..0x24].copy_from_slice(&64u32.to_le_bytes());
        file[0x24..0x28].copy_from_slice(&5u32.to_le_bytes());

        let img = TwoImg::parse(&file).unwrap();
        let mut header = img.header.to_vec();
        TwoImg::update_header(&mut header, 409600);
        assert_eq!(le32(&header, COMMENT_OFFSET), 64);
        assert_eq!(&header[64..], b"Hello");
    }

    #[test]
    fn a_written_image_keeps_its_header_and_comment() {
        let mut file = image(TwoImg::FORMAT_PRODOS, 0, 819200);
        // A comment after the data
        file[0x20..0x24].copy_from_slice(&(64u32 + 819200).to_le_bytes());
        file[0x24..0x28].copy_from_slice(&5u32.to_le_bytes());
        file.extend_from_slice(b"Hello");

        // Written as a 400K disk: the data is shorter, the comment follows it
        let img = TwoImg::parse(&file).unwrap();
        let sectors = FloppySectorData::new(&vec![7; 409600], "").unwrap();
        let mut header = img.header.to_vec();
        TwoImg::update_header(&mut header, sectors.data.len());
        let mut out = vec![];
        TwoImg::write(&sectors, &header, img.trailer, &mut out).unwrap();
        let img = TwoImg::parse(&out).unwrap();
        assert_eq!(img.format, TwoImg::FORMAT_PRODOS);
        assert_eq!(img.data, &sectors.data[..]);
        assert_eq!(le32(&out, BLOCKS), 800);
        assert_eq!(le32(&out, COMMENT_OFFSET), 64 + 409600);
        assert_eq!(&out[64 + 409600..], b"Hello");
    }

    #[test]
    fn a_written_image_is_not_locked() {
        let file = image(TwoImg::FORMAT_PRODOS, FLAG_LOCKED, 819200);
        let img = TwoImg::parse(&file).unwrap();
        let sectors = FloppySectorData::new(img.data, "").unwrap();
        let mut header = img.header.to_vec();
        TwoImg::update_header(&mut header, sectors.data.len());
        let mut out = vec![];
        TwoImg::write(&sectors, &header, img.trailer, &mut out).unwrap();
        assert!(!TwoImg::parse(&out).unwrap().locked);
    }

    #[test]
    fn a_new_image_is_a_prodos_order_one() {
        let sectors = FloppySectorData::new(&vec![3; 819200], "").unwrap();
        let mut header = TwoImg::make_header();
        TwoImg::update_header(&mut header, sectors.data.len());
        let mut out = vec![];
        TwoImg::write(&sectors, &header, &[], &mut out).unwrap();
        let img = TwoImg::parse(&out).unwrap();
        assert_eq!(img.format, TwoImg::FORMAT_PRODOS);
        assert!(!img.locked);
        assert_eq!(img.data, &sectors.data[..]);
        assert!(img.trailer.is_empty());
    }

    #[test]
    fn short_data_rejected() {
        let mut v = image(TwoImg::FORMAT_PRODOS, 0, 819200);
        v.truncate(1000);
        assert!(TwoImg::load(&v, None).is_err());
    }
}
