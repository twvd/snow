//! Raw, sector-based image format

use super::FloppyImageLoader;
use crate::{FloppyBitData, FloppySectorData, FloppyType};

use anyhow::{Result, anyhow};

/// Raw image loader
pub struct RawImage {}

impl RawImage {
    /// Parses a raw image: the data of its sectors, a disk of the type of its size
    pub fn parse(data: &[u8], filename: Option<&str>) -> Result<FloppySectorData> {
        FloppySectorData::new(data, filename.unwrap_or_default())
            .map_err(|_| anyhow!("Invalid raw image length: {}", data.len()))
    }

    /// Parses a raw image shorter than a disk, as some boot floppy images are: the start of a
    /// disk of the smallest of `types` that holds it, the rest blank. None if none holds it.
    pub fn parse_short(
        data: &[u8],
        filename: Option<&str>,
        types: &[FloppyType],
    ) -> Option<FloppySectorData> {
        let floppy_type = types
            .iter()
            .copied()
            .filter(|t| !data.is_empty() && data.len() < t.get_logical_size())
            .min_by_key(|t| t.get_logical_size())?;
        let mut padded = data.to_vec();
        padded.resize(floppy_type.get_logical_size(), 0);
        Some(FloppySectorData {
            floppy_type,
            data: padded,
            tags: vec![],
            title: filename.unwrap_or_default().to_owned(),
            write_protected: false,
        })
    }

    /// Writes a raw image of `sectors`: their data. The tags are lost: a raw image has none.
    pub fn write(sectors: &FloppySectorData, w: &mut impl std::io::Write) -> Result<()> {
        w.write_all(&sectors.data)?;
        Ok(())
    }

    /// Writes a raw image of `sectors` shorter than the disk: `length` bytes, the length of the
    /// file they came from, or more to hold the last sector that isn't blank. Gives the length
    /// written.
    pub fn write_short(
        sectors: &FloppySectorData,
        length: usize,
        w: &mut impl std::io::Write,
    ) -> Result<usize> {
        let size = sectors.floppy_type.get_sector_size();
        let used = sectors
            .data
            .chunks(size)
            .rposition(|sector| sector.iter().any(|&b| b != 0))
            .map_or(0, |last| (last + 1) * size);
        let length = length.max(used).min(sectors.data.len());
        w.write_all(&sectors.data[..length])?;
        Ok(length)
    }
}

impl FloppyImageLoader for RawImage {
    fn load(data: &[u8], filename: Option<&str>) -> Result<FloppyBitData> {
        Self::parse(data, filename)?.encode()
    }
}
