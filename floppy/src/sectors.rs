//! A floppy as its sectors, the second form of floppy data

#[cfg(feature = "fluxfox")]
use crate::loaders::FloppyImageLoader;
#[cfg(feature = "fluxfox")]
use crate::loaders::fluxfox::Fluxfox;
use crate::macformat::MacFormatEncoder;
use crate::{FloppyBitData, FloppyType};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use strum::IntoEnumIterator;

/// The content of a floppy in memory, as the data of its sectors
///
/// This is what a drive that reads and writes blocks works on, such as the UniDisk 3.5, and what
/// the sector image formats (raw, DiskCopy 4.2, 2IMG) store. It holds no bit cells: what only the
/// tracks hold, such as copy protection, isn't there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloppySectorData {
    /// The type of the disk, which says how many sectors it has
    pub floppy_type: FloppyType,
    /// The data of every sector, in logical order: track, then side, then sector. On a Mac
    /// disk this is also the order of the blocks of a ProDOS disk.
    pub data: Vec<u8>,
    /// The 12-byte tags of every sector of a GCR disk, in the same order. Empty for an MFM
    /// disk, or a GCR disk whose image has no tags.
    pub tags: Vec<u8>,
    /// The name of the disk
    pub title: String,
    /// The image says the disk is write-protected, as a locked 2IMG does
    pub write_protected: bool,
}

impl FloppySectorData {
    /// The sectors of `data`, a disk of the type of its size, without tags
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
            write_protected: false,
        })
    }

    /// Encodes the sectors into the bit cells of tracks, as a drive formats and writes them:
    /// GCR for a 400K or 800K disk, MFM for a 1.44MB disk (which needs the fluxfox feature)
    pub fn encode(&self) -> Result<FloppyBitData> {
        let mut bits = if self.floppy_type == FloppyType::Mfm144M {
            #[cfg(feature = "fluxfox")]
            {
                Fluxfox::load(&self.data, Some(&self.title))?
            }
            #[cfg(not(feature = "fluxfox"))]
            {
                bail!("Requires fluxfox feature");
            }
        } else {
            let tags = (!self.tags.is_empty()).then_some(&self.tags[..]);
            MacFormatEncoder::encode(self.floppy_type, &self.data, tags, &self.title)?
        };
        if self.write_protected {
            bits.set_force_wp();
        }
        Ok(bits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Floppy;

    #[test]
    fn a_disk_takes_the_type_of_its_size() {
        for floppy_type in [FloppyType::Mac400K, FloppyType::Mac800K] {
            let data = vec![0x5A; floppy_type.get_logical_size()];
            let sectors = FloppySectorData::new(&data, "Disk").unwrap();
            assert_eq!(sectors.floppy_type, floppy_type);
        }
        assert!(FloppySectorData::new(&[0; 1000], "Disk").is_err());
    }

    #[test]
    fn sectors_encode_into_tracks() {
        let mut sectors =
            FloppySectorData::new(&vec![0; FloppyType::Mac800K.get_logical_size()], "Disk")
                .unwrap();
        let bits = sectors.encode().unwrap();
        assert_eq!(bits.get_type(), FloppyType::Mac800K);
        assert_eq!(bits.get_title(), "Disk");
        assert!(!bits.get_write_protect());

        sectors.write_protected = true;
        assert!(sectors.encode().unwrap().get_write_protect());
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
}
