//! Raw, sector-based image format

use super::FloppyImageLoader;
use crate::{FloppyBitData, FloppySectorData};

use anyhow::{Result, anyhow};

/// Raw image loader
pub struct RawImage {}

impl RawImage {
    /// Parses a raw image: the data of its sectors, a disk of the type of its size
    pub fn parse(data: &[u8], filename: Option<&str>) -> Result<FloppySectorData> {
        FloppySectorData::new(data, filename.unwrap_or_default())
            .map_err(|_| anyhow!("Invalid raw image length: {}", data.len()))
    }
}

impl FloppyImageLoader for RawImage {
    fn load(data: &[u8], filename: Option<&str>) -> Result<FloppyBitData> {
        Self::parse(data, filename)?.encode()
    }
}
