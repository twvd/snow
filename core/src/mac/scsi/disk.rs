//! SCSI hard disk drive (block device)

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::debuggable::Debuggable;
use crate::devices::disk_image::{DiskImage, FileDiskImage};
use crate::devices::{
    BusKind, DEFAULT_SCSI_NAME, DeviceConfig, DeviceModel, DeviceOps, FunctionConfig, FunctionInfo,
    FunctionMut, HardDiskConfig, HardDiskFunction, HardDiskStatus, MadeDevice, ModelInfo,
    check_scsi_name,
};
use crate::mac::scsi::ASC_INVALID_COMMAND;
use crate::mac::scsi::ASC_MEDIUM_NOT_PRESENT;
use crate::mac::scsi::CC_KEY_ILLEGAL_REQUEST;
use crate::mac::scsi::CC_KEY_NOT_READY;
use crate::mac::scsi::STATUS_CHECK_CONDITION;
use crate::mac::scsi::STATUS_GOOD;
use crate::mac::scsi::ScsiCmdResult;
use crate::mac::scsi::target::{ScsiTarget, ScsiTargetCommon};

pub const DISK_BLOCKSIZE: usize = 512;

/// The geometry reported in the format device and rigid disk geometry pages. An image has
/// none: these are classic values, and the cylinder count follows from the image size.
const SECTORS_PER_TRACK: u8 = 63;
const HEADS: u8 = 16;
const ROTATION_RPM: u16 = 3600;

#[derive(Serialize, Deserialize)]
pub(super) struct ScsiTargetDisk {
    common: ScsiTargetCommon,

    /// The disk's storage. A disk with none answers Not Ready.
    #[serde(skip)]
    backend: Option<Box<dyn DiskImage>>,

    /// The vendor and product of the INQUIRY data. None: `DEFAULT_SCSI_NAME`.
    scsi_name: Option<String>,
}

impl ScsiTargetDisk {
    /// A disk with the image file `media`, or with no storage yet.
    ///
    /// This locks the file on disk and memory maps the file for use by
    /// the emulator for fast access and automatic writes back to disk,
    /// at the discretion of the operating system.
    fn new(media: Option<&Path>) -> Result<Self> {
        let mut disk = Self {
            common: Default::default(),
            backend: None,
            scsi_name: None,
        };
        if let Some(filename) = media {
            if !filename.exists() {
                bail!("File {} does not exist", filename.to_string_lossy());
            }
            disk.backend = Some(Box::new(FileDiskImage::open_block_sized(
                filename,
                true,
                DISK_BLOCKSIZE,
            )?));
        }
        Ok(disk)
    }

    fn scsi_name(&self) -> &str {
        self.scsi_name.as_deref().unwrap_or(DEFAULT_SCSI_NAME)
    }

    fn backend(&self) -> &dyn DiskImage {
        self.backend.as_deref().expect("SCSI disk backend missing")
    }

    fn backend_mut(&mut self) -> &mut dyn DiskImage {
        self.backend
            .as_deref_mut()
            .expect("SCSI disk backend missing")
    }

    fn not_ready(&mut self) -> Result<ScsiCmdResult> {
        self.common.set_cc(CC_KEY_NOT_READY, ASC_MEDIUM_NOT_PRESENT);
        Ok(ScsiCmdResult::Status(STATUS_CHECK_CONDITION))
    }
}

pub const INFO: ModelInfo = ModelInfo {
    create: Some(create),
    ..ModelInfo::base(
        DeviceModel::ScsiHardDisk,
        "Hard disk",
        BusKind::Scsi,
        FunctionInfo::HardDisk,
    )
};

fn create(config: &DeviceConfig) -> Result<MadeDevice> {
    let FunctionConfig::HardDisk(disk) = &config.function else {
        bail!("A hard disk needs a hard disk's config");
    };
    let mut target = ScsiTargetDisk::new(disk.media.as_deref())?;
    target.set_scsi_name(disk.scsi_name.clone())?;
    Ok(MadeDevice::Scsi(Box::new(target)))
}

impl DeviceOps for ScsiTargetDisk {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::HardDisk(HardDiskConfig {
            media: self.status().media,
            scsi_name: self.scsi_name.clone(),
            ..Default::default()
        })
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::HardDisk(self)
    }

    fn debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        self.get_debug_properties()
    }
}

impl HardDiskFunction for ScsiTargetDisk {
    fn status(&self) -> HardDiskStatus {
        HardDiskStatus {
            media: self
                .backend
                .as_ref()
                .and_then(|backend| backend.image_path())
                .map(Path::to_path_buf),
            capacity: self.capacity().unwrap_or(0),
            scsi_name: Some(self.scsi_name().into()),
        }
    }

    fn set_scsi_name(&mut self, name: Option<String>) -> Result<()> {
        if let Some(name) = &name {
            check_scsi_name(name)?;
        }
        self.scsi_name = name;
        Ok(())
    }

    fn branch(&mut self, path: &Path) -> Result<()> {
        self.backend
            .as_deref_mut()
            .context("The disk has no image")?
            .branch_media(path)
    }

    fn load_image(&mut self, image: Box<dyn DiskImage>) -> Result<()> {
        if self.backend.is_some() {
            bail!("The disk already has an image");
        }
        self.backend = Some(image);
        Ok(())
    }

    fn savestate_image(&self) -> Option<&[u8]> {
        self.backend.as_ref()?.media_bytes()
    }
}

#[typetag::serde]
impl ScsiTarget for ScsiTargetDisk {
    fn common(&mut self) -> &mut ScsiTargetCommon {
        &mut self.common
    }

    fn take_event(&mut self) -> Option<super::target::ScsiTargetEvent> {
        None
    }

    fn unit_ready(&mut self) -> Result<ScsiCmdResult> {
        if self.backend.is_none() {
            return self.not_ready();
        }
        Ok(ScsiCmdResult::Status(STATUS_GOOD))
    }

    fn inquiry(&mut self, cmd: &[u8]) -> Result<ScsiCmdResult> {
        let mut result = vec![0; 36];

        // 0 Peripheral qualifier (5-7), peripheral device type (4-0)
        result[0] = 0; // Magnetic disk
        // Device Type Modifier
        result[1] = 0;

        // SCSI version compliance
        result[2] = 0x02; // ANSI-2
        result[3] = 0x02; // ANSI-2

        // 4 Additional length (N-4), min. 32
        result[4] = result.len() as u8 - 4;

        // 8..16 Vendor identification, 16..32 Product identification
        let name = self.scsi_name().as_bytes();
        result[8..32].fill(b' ');
        result[8..8 + name.len()].copy_from_slice(name);

        // 32..36 Revision
        result[32..35].copy_from_slice(b"1.0");

        // Honour the initiator's allocation length (cmd[4] for 6-byte INQUIRY).
        let alloc = cmd.get(4).copied().unwrap_or(0) as usize;
        if alloc > 0 && alloc < result.len() {
            result.truncate(alloc);
        }

        Ok(ScsiCmdResult::DataIn(result))
    }

    fn mode_sense(&mut self, page: u8) -> Option<Vec<u8>> {
        match page {
            0x01 => {
                // Read/write error recovery page
                Some(vec![
                    0b1100_0000, // DCR, DTE, PER, EER, RC, TB, ARRE, AWRE
                    8,           // Read retry count
                    0,           // Correction span
                    0,           // Head offset count
                    0,           // Data strobe offset count
                    0,           // Reserved
                    0,           // Write retry count
                    0,           // Reserved
                    0,           // Recovery time limit (MSB)
                    0,           // Recovery time limit (LSB)
                ])
            }
            0x02 => {
                // Disconnect-reconnect page
                Some(vec![
                    0, // Buffer full ratio
                    0, // Buffer empty ratio
                    0, // Bus inactivity limit (MSB)
                    0, // Bus inactivity limit (LSB)
                    0, // Disconnect time limit (MSB)
                    0, // Disconnect time limit (LSB)
                    0, // Connect time limit (MSB)
                    0, // Connect time limit (LSB)
                    0, // Maximum burst size (MSB)
                    0, // Maximum burst size (LSB)
                    0, // DID, DTDC
                    0, // Reserved
                    0, // Reserved
                    0, // Reserved
                ])
            }
            0x03 => {
                // Format device page
                Some(vec![
                    0,                             // Reserved
                    0,                             // Reserved
                    0,                             // Tracks per zone (MSB)
                    0,                             // Tracks per zone (LSB)
                    0,                             // Alternate sectors per zone (MSB)
                    0,                             // Alternate sectors per zone (LSB)
                    0,                             // Alternate tracks per zone (MSB)
                    0,                             // Alternate tracks per zone (LSB)
                    0,                             // Alternate tracks per volume (MSB)
                    0,                             // Alternate tracks per volume (LSB)
                    0,                             // Sectors per track (MSB)
                    SECTORS_PER_TRACK,             // Sectors per track (LSB)
                    (DISK_BLOCKSIZE >> 8) as u8,   // Bytes per physical sector (MSB)
                    (DISK_BLOCKSIZE & 0xFF) as u8, // Bytes per physical sector (LSB)
                    0,                             // Interleave (MSB)
                    0,                             // Interleave (LSB)
                    0,                             // Track skew factor (MSB)
                    0,                             // Track skew factor (LSB)
                    0,                             // Cylinder skew factor (MSB)
                    0,                             // Cylinder skew factor (LSB)
                    0,                             // Flags
                    0,                             // Reserved
                ])
            }
            0x04 => {
                // Rigid disk drive geometry page (SCSI-2 9.3.3.7)
                let track_blocks = usize::from(SECTORS_PER_TRACK) * usize::from(HEADS);
                let cylinders = self.blocks().unwrap_or(0).div_ceil(track_blocks) as u32;
                let [_, c2, c1, c0] = cylinders.to_be_bytes();
                let [r1, r0] = ROTATION_RPM.to_be_bytes();
                Some(vec![
                    c2,    // Number of cylinders (MSB)
                    c1,    // Number of cylinders
                    c0,    // Number of cylinders (LSB)
                    HEADS, // Number of heads
                    c2,    // Starting cylinder, write precompensation (MSB)
                    c1,    // (= cylinders: none)
                    c0,    // Starting cylinder, write precompensation (LSB)
                    c2,    // Starting cylinder, reduced write current (MSB)
                    c1,    // (= cylinders: none)
                    c0,    // Starting cylinder, reduced write current (LSB)
                    0,     // Drive step rate (MSB)
                    0,     // Drive step rate (LSB)
                    0,     // Landing zone cylinder (MSB)
                    0,     // Landing zone cylinder
                    0,     // Landing zone cylinder (LSB)
                    0,     // RPL
                    0,     // Rotational offset
                    0,     // Reserved
                    r1,    // Medium rotation rate (MSB)
                    r0,    // Medium rotation rate (LSB)
                    0,     // Reserved
                    0,     // Reserved
                ])
            }
            0x30 => {
                // ? Non-standard mode page

                let mut result = vec![0; 20];

                // The string below has to appear for HD SC Setup and possibly other tools to work.
                // https://68kmla.org/bb/index.php?threads/apple-rom-hard-disks.44920/post-493863
                result[0..20].copy_from_slice(b"APPLE COMPUTER, INC.");

                Some(result)
            }
            0x31 => {
                // BlueSCSI vendor page
                let mut result = vec![0; 42];
                // A joke based on https://www.folklore.org/Stolen_From_Apple.html
                result[0..42].copy_from_slice(b"BlueSCSI is the BEST STOLEN FROM BLUESCSI\x00");

                Some(result)
            }
            _ => None,
        }
    }

    fn blocksize(&self) -> Option<usize> {
        Some(DISK_BLOCKSIZE)
    }

    fn blocks(&self) -> Option<usize> {
        Some(self.backend.as_ref()?.byte_len() / DISK_BLOCKSIZE)
    }

    fn read(&mut self, block_offset: usize, block_count: usize) -> Result<ScsiCmdResult> {
        if self.blocks() == Some(0) {
            // An empty image: nothing to read
            self.common.set_cc(CC_KEY_NOT_READY, ASC_MEDIUM_NOT_PRESENT);
            return Ok(ScsiCmdResult::Status(STATUS_CHECK_CONDITION));
        }
        let offset = block_offset * DISK_BLOCKSIZE;
        let length = block_count * DISK_BLOCKSIZE;
        Ok(ScsiCmdResult::DataIn(
            self.backend().read_bytes(offset, length),
        ))
    }

    fn write(&mut self, block_offset: usize, data: &[u8]) {
        let offset = block_offset * DISK_BLOCKSIZE;
        self.backend_mut().write_bytes(offset, data);
    }

    fn specific_cmd(&mut self, cmd: &[u8], _outdata: Option<&[u8]>) -> Result<ScsiCmdResult> {
        // READ(6) and WRITE(6) are only left to the device when it has no storage
        if matches!(cmd[0], 0x08 | 0x0A) {
            return self.not_ready();
        }
        if cmd[0] == 0x1B {
            // START STOP UNIT (SCSI-2 9.2.17). A stopped unit should refuse media access until
            // started again; an image has no spindle, so the disk stays ready.
            return Ok(ScsiCmdResult::Status(STATUS_GOOD));
        }
        log::error!("Unknown command {:02X}h", cmd[0]);
        self.common
            .set_cc(CC_KEY_ILLEGAL_REQUEST, ASC_INVALID_COMMAND);
        Ok(ScsiCmdResult::Status(STATUS_CHECK_CONDITION))
    }

    fn ms_density(&self) -> u8 {
        0
    }

    fn ms_media_type(&self) -> u8 {
        0
    }

    fn ms_device_specific(&self) -> u8 {
        0
    }

    fn set_blocksize(&mut self, _blocksize: usize) -> bool {
        false
    }

    #[cfg(feature = "savestates")]
    fn after_deserialize(&mut self, _imgfn: &Path) -> Result<()> {
        Ok(())
    }
}

impl Debuggable for ScsiTargetDisk {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A disk image in memory, which notes the file it is branched to
    struct MemoryImage {
        data: Vec<u8>,
        path: Option<PathBuf>,
    }

    impl DiskImage for MemoryImage {
        fn byte_len(&self) -> usize {
            self.data.len()
        }

        fn read_bytes(&self, offset: usize, length: usize) -> Vec<u8> {
            self.data[offset..offset + length].to_vec()
        }

        fn write_bytes(&mut self, offset: usize, data: &[u8]) {
            self.data[offset..offset + data.len()].copy_from_slice(data);
        }

        fn media_bytes(&self) -> Option<&[u8]> {
            Some(&self.data)
        }

        fn image_path(&self) -> Option<&Path> {
            self.path.as_deref()
        }

        fn branch_media(&mut self, path: &Path) -> Result<()> {
            self.path = Some(path.to_path_buf());
            Ok(())
        }
    }

    fn image() -> Box<dyn DiskImage> {
        Box::new(MemoryImage {
            data: vec![0; 4 * DISK_BLOCKSIZE],
            path: None,
        })
    }

    fn function(disk: &mut ScsiTargetDisk) -> &mut dyn HardDiskFunction {
        match disk.function() {
            FunctionMut::HardDisk(disk) => disk,
            _ => panic!("A hard disk has the HardDisk function"),
        }
    }

    /// The status of a command, and the sense key it left
    fn status_and_key(disk: &mut ScsiTargetDisk, cmd: &[u8]) -> (u8, u8) {
        let ScsiCmdResult::Status(status) = disk.cmd(cmd, None).unwrap() else {
            panic!("Expected a status");
        };
        (status, disk.common.req_sense().0)
    }

    #[test]
    fn branch_changes_the_image_file() {
        let mut disk = ScsiTargetDisk::new(None).unwrap();
        function(&mut disk).load_image(image()).unwrap();
        assert_eq!(
            function(&mut disk).status(),
            HardDiskStatus {
                media: None,
                capacity: 4 * DISK_BLOCKSIZE,
                scsi_name: Some(DEFAULT_SCSI_NAME.into()),
            }
        );

        // The Config follows the image file
        function(&mut disk).branch(Path::new("branch.img")).unwrap();
        let branch = Some(PathBuf::from("branch.img"));
        assert_eq!(function(&mut disk).status().media, branch);
        assert_eq!(
            disk.config(),
            FunctionConfig::HardDisk(HardDiskConfig {
                media: branch,
                ..Default::default()
            })
        );
    }

    #[test]
    fn inquiry_reports_the_chosen_name() {
        fn inquire_name(disk: &mut ScsiTargetDisk) -> Vec<u8> {
            let ScsiCmdResult::DataIn(data) = disk.cmd(&[0x12, 0, 0, 0, 36, 0], None).unwrap()
            else {
                panic!("Expected data");
            };
            data[8..32].to_vec()
        }

        let mut disk = ScsiTargetDisk::new(None).unwrap();
        assert_eq!(inquire_name(&mut disk), b"SNOW    VIRTUAL HDD     ");

        let name = Some("QUANTUM Q280".to_string());
        disk.set_scsi_name(name.clone()).unwrap();
        assert_eq!(inquire_name(&mut disk), b"QUANTUM Q280            ");
        assert_eq!(disk.status().scsi_name, name);
        let FunctionConfig::HardDisk(config) = disk.config() else {
            panic!("A hard disk has a hard disk's config");
        };
        assert_eq!(config.scsi_name, name);

        // A name that doesn't fit leaves the one it has
        for bad in ["", "SNOW    0123456789ABCDEF0", "QUANTUM \u{e9}"] {
            assert!(disk.set_scsi_name(Some(bad.into())).is_err());
        }
        assert_eq!(disk.status().scsi_name, name);

        disk.set_scsi_name(None).unwrap();
        assert_eq!(inquire_name(&mut disk), b"SNOW    VIRTUAL HDD     ");
    }

    #[test]
    fn disk_without_storage_is_not_ready() {
        let mut disk = ScsiTargetDisk::new(None).unwrap();
        assert_eq!(function(&mut disk).status().capacity, 0);
        assert!(function(&mut disk).branch(Path::new("b.img")).is_err());

        let not_ready = (STATUS_CHECK_CONDITION, CC_KEY_NOT_READY);
        // TEST UNIT READY, READ(6), READ CAPACITY(10), READ(10)
        assert_eq!(status_and_key(&mut disk, &[0x00, 0, 0, 0, 0, 0]), not_ready);
        assert_eq!(status_and_key(&mut disk, &[0x08, 0, 0, 0, 1, 0]), not_ready);
        assert_eq!(status_and_key(&mut disk, &[0x25; 10]), not_ready);
        assert_eq!(
            status_and_key(&mut disk, &[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0]),
            not_ready
        );

        // Its storage arrives: it is ready, and takes no other
        function(&mut disk).load_image(image()).unwrap();
        assert_eq!(
            status_and_key(&mut disk, &[0x00, 0, 0, 0, 0, 0]),
            (STATUS_GOOD, 0)
        );
        assert!(function(&mut disk).load_image(image()).is_err());
    }
}
