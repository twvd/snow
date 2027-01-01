//! Simulation of a ProFile or Widget hard disk on the parallel port of the Lisa
//!
//! A parallel port connector is a `LisaParallel` bus of the device model (`ParallelPort`). Its
//! slot trait, `ParallelDevice`, is the lines of the port, which the machine drives from the
//! pins of the VIAs behind the connector.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::devices::{
    BusKind, DeviceConfig, DeviceModel, DeviceOps, FunctionConfig, FunctionInfo, FunctionMut,
    HardDiskConfig, HardDiskFunction, HardDiskStatus, MadeDevice, ModelInfo,
};
use crate::mac::MacModel;
use crate::mac::scsi::disk_image::{DiskImage, FileDiskImage};
use crate::tickable::Ticks;

/// What the parallel port of a Lisa sees of the device plugged in it: the lines of the port
#[typetag::serde(tag = "type")]
pub(crate) trait ParallelDevice: DeviceOps + Send {
    /// The reset line was asserted. Called by the machine when the guest pulses the line, and
    /// when the machine resets.
    fn reset(&mut self);
    /// The level of the BSY line: high is not busy. Called by the machine after each of the
    /// other methods, to give the line to the VIA.
    fn not_busy(&self) -> bool;
    /// What the device puts on the data lines. Called by the machine with `not_busy()`.
    fn port(&self) -> u8;
    /// The CMD line, with what the host has on the data lines. Called by the machine at each
    /// write to the VIA.
    fn set_cmd(&mut self, asserted: bool, port: u8);
    /// The host read a byte with the strobe. Called by the machine when the guest reads
    /// port A of the VIA.
    fn strobe_read(&mut self);
    /// The host wrote a byte with the strobe. Called by the machine when the guest writes
    /// port A of the VIA.
    fn strobe_write(&mut self, val: u8);
    /// Time passing, in clocks of the CPU. Called by the machine at each of its ticks.
    fn tick(&mut self, ticks: Ticks);
}

pub const BLOCK_SIZE: usize = 532;
const STATUS_SIZE: usize = 4;
const COMMAND_SIZE: usize = 6;
/// The opcode and the block number. The protocol has 6 command bytes, but a ProFile doesn't
/// count them, and XENIX leaves out the retry count and the sparing threshold of a write:
/// with 6 needed, it gets $01 back and stops ("pfcmd: handshake err 0103").
const COMMAND_SIZE_MIN: usize = 4;
const LABEL_SIZE: usize = 20;
const DATA_SIZE: usize = BLOCK_SIZE - LABEL_SIZE;
/// The length of a Widget frame is in 4 bits, then a check byte
const FRAME_SIZE_MAX: usize = 16;

const BLOCKS_5MB: usize = 9728;

/// The most blocks a drive reports, the most the Office System takes, unless its
/// HardDiskConfig asks for its full size
///
/// A real Widget reports 19456 whatever its disk. The Office System's Widget driver takes the
/// count only up to 30000 blocks, and takes a disk that reports more for one of 5 MB; its
/// ProFile driver wasn't checked. A larger image is used up to here.
pub const MAX_BLOCKS: usize = 30_000;
const DEVICE_BLOCK: usize = 0xFF_FFFF;

const CMD_READ: u8 = 0;
const CMD_WRITE: u8 = 1;
/// A write read back after (ProFile communications protocol, "Write/Verify"). A read of an
/// image can't fail, so it's a write here.
const CMD_WRITE_VERIFY: u8 = 2;

const STATE_READY: u8 = 0x01;
const STATE_READ: u8 = 0x02;
const STATE_WRITE: u8 = 0x03;
const STATE_WRITE_VERIFY: u8 = 0x04;
const STATE_WRITTEN: u8 = 0x06;

const STATE_MULTI_READ: u8 = 0x22;
const STATE_MULTI_WRITE: u8 = 0x23;
const STATE_MULTI_DONE: u8 = 0x27;
const STATE_SPARE_READ: u8 = 0x0F;
const STATE_SPARE_WRITE: u8 = 0x10;

const FRAME_MULTI: u8 = 0x26;
const FRAME_READ_STATE: u8 = 0x13;
const FRAME_SPARE_READ: u8 = 0x12;
const FRAME_SPARE_WRITE: u8 = 0x16;

const SPARE_TABLE_SIZE: usize = 512;
/// The driver wants these to accept the format of a Widget
const SPARE_FORMAT_INTERLEAVE: usize = 9;
const SPARE_SOFT_INTERLEAVE: usize = 454;
const SPARE_SOFT_INTERLEAVE_START: [u8; 4] = [0x00, 0x0C, 0x05, 0x11];

const REPLY_OK: u8 = 0x55;

/// Status byte 0 for a block past the end of the disk
const STATUS_BAD_BLOCK: u8 = 0x40;

/// CMD to busy, and a reply to not busy
const HANDSHAKE_TICKS: Ticks = 41;
/// Reading or writing a block
const BLOCK_TICKS: Ticks = 10_188;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
enum Phase {
    /// Waiting for a command, or sending data, which any handshake ends
    Ready,
    /// Taking the bytes of a command
    Command,
    /// Taking the block to write
    WriteData,
    /// Widget: blocks left to send
    MultiRead,
    /// Widget: taking blocks to write
    MultiWrite,
    /// Widget: all blocks written
    MultiWriteDone,
    /// Widget: taking the spare table
    SpareData,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum HardDiskKind {
    Profile,
    Widget,
}

/// A checked command frame of the Widget
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Frame {
    Multi {
        write: bool,
        count: usize,
        block: usize,
    },
    ReadState,
    SpareRead,
    SpareWrite,
}

#[derive(Serialize, Deserialize)]
pub struct ProfileSim {
    kind: HardDiskKind,
    /// The image. None only while a save state is restored, which holds the image apart,
    /// through `HardDiskFunction::savestate_image()`.
    #[serde(skip)]
    backend: Option<Box<dyn DiskImage>>,
    /// The drive reports all of its image, not at most MAX_BLOCKS
    full_size: bool,

    now: Ticks,
    phase: Phase,
    busy: bool,
    /// When busy changes
    busy_at: Option<Ticks>,
    /// CMD as last seen
    cmd: bool,
    /// The byte on the port while talking
    state_byte: u8,
    /// In a handshake, between CMD asserted and the reply
    in_handshake: bool,

    /// The block the write data goes to, or the next to read
    write_target: usize,
    /// Widget: blocks left of a multi-block command
    multi_left: usize,
    /// Widget: its spare table, which an image has no room for
    spare_table: Vec<u8>,
    /// Bytes coming in
    incoming: Vec<u8>,
    /// Bytes going out, the next at `outgoing_pos`
    outgoing: Vec<u8>,
    outgoing_pos: usize,
}

impl ProfileSim {
    pub fn new(kind: HardDiskKind) -> Self {
        let mut spare_table = vec![0; SPARE_TABLE_SIZE];
        spare_table[SPARE_FORMAT_INTERLEAVE] = 1;
        spare_table[SPARE_SOFT_INTERLEAVE..SPARE_SOFT_INTERLEAVE + 4]
            .copy_from_slice(&SPARE_SOFT_INTERLEAVE_START);
        Self {
            kind,
            backend: None,
            full_size: false,
            now: 0,
            phase: Phase::Ready,
            busy: false,
            busy_at: None,
            cmd: false,
            state_byte: STATE_READY,
            in_handshake: false,
            write_target: 0,
            multi_left: 0,
            spare_table,
            incoming: Vec::with_capacity(BLOCK_SIZE),
            outgoing: Vec::with_capacity(BLOCK_SIZE + STATUS_SIZE),
            outgoing_pos: 0,
        }
    }

    /// A drive with its image file
    pub fn open(kind: HardDiskKind, path: &Path) -> Result<Self> {
        let mut drive = Self::new(kind);
        drive.set_image(Box::new(FileDiskImage::open(path, true)?))?;
        Ok(drive)
    }

    /// An image made for a Mac disk has a part block at the end, which isn't used
    fn set_image(&mut self, image: Box<dyn DiskImage>) -> Result<()> {
        if image.byte_len() / BLOCK_SIZE < BLOCKS_5MB {
            bail!(
                "A Lisa hard disk has at least {} blocks of {} bytes",
                BLOCKS_5MB,
                BLOCK_SIZE
            );
        }
        self.backend = Some(image);
        Ok(())
    }

    /// The path of the image file
    fn media(&self) -> Option<PathBuf> {
        Some(self.backend.as_ref()?.image_path()?.to_path_buf())
    }

    pub fn kind(&self) -> HardDiskKind {
        self.kind
    }

    pub fn reset(&mut self) {
        self.phase = Phase::Ready;
        self.busy = false;
        self.busy_at = None;
        self.in_handshake = false;
        self.incoming.clear();
        self.outgoing.clear();
        self.outgoing_pos = 0;
    }

    /// BSY pin: high is not busy
    pub fn not_busy(&self) -> bool {
        !self.busy
    }

    /// What the drive puts on the data lines
    pub fn port(&self) -> u8 {
        if self.in_handshake {
            self.state_byte
        } else {
            self.outgoing
                .get(self.outgoing_pos)
                .copied()
                .unwrap_or(0xFF)
        }
    }

    pub fn tick(&mut self, ticks: Ticks) {
        self.now += ticks;
        if let Some(at) = self.busy_at
            && self.now >= at
        {
            self.busy_at = None;
            self.busy = self.in_handshake;
        }
    }

    /// The CMD line, with what the host has on the data lines
    pub fn set_cmd(&mut self, asserted: bool, port: u8) {
        if asserted == self.cmd {
            return;
        }
        self.cmd = asserted;
        if asserted {
            self.start_handshake();
        } else if self.in_handshake {
            self.end_handshake(port);
        }
    }

    fn start_handshake(&mut self) {
        self.in_handshake = true;
        self.state_byte = match self.phase {
            Phase::Ready => STATE_READY,
            Phase::Command => match (self.incoming.first(), self.frame()) {
                (Some(&CMD_READ), _) if self.incoming.len() >= COMMAND_SIZE_MIN => STATE_READ,
                (Some(&CMD_WRITE), _) if self.incoming.len() >= COMMAND_SIZE_MIN => STATE_WRITE,
                (Some(&CMD_WRITE_VERIFY), _) if self.incoming.len() >= COMMAND_SIZE_MIN => {
                    STATE_WRITE_VERIFY
                }
                (_, Some(Frame::Multi { write: false, .. })) => STATE_MULTI_READ,
                (_, Some(Frame::SpareRead)) => STATE_SPARE_READ,
                (_, Some(Frame::SpareWrite)) => STATE_SPARE_WRITE,
                _ => STATE_READY,
            },
            Phase::WriteData | Phase::SpareData => STATE_WRITTEN,
            Phase::MultiRead => STATE_MULTI_READ,
            Phase::MultiWrite => STATE_MULTI_WRITE,
            Phase::MultiWriteDone => STATE_MULTI_DONE,
        };
        self.busy_at = Some(self.now + HANDSHAKE_TICKS);
    }

    fn end_handshake(&mut self, reply: u8) {
        self.in_handshake = false;
        let mut release = HANDSHAKE_TICKS;
        let phase = self.phase;
        let state = self.state_byte;
        self.phase = Phase::Ready;
        self.outgoing.clear();
        self.outgoing_pos = 0;
        if state == STATE_MULTI_DONE {
            // Whatever the reply: the driver's is $69
            self.outgoing.extend_from_slice(&[0; STATUS_SIZE]);
        } else if reply == REPLY_OK {
            match (phase, state) {
                (Phase::Ready, _) => {
                    self.incoming.clear();
                    self.phase = Phase::Command;
                }
                (Phase::Command, STATE_READ) => {
                    self.read_block();
                    release = BLOCK_TICKS;
                }
                (Phase::Command, STATE_WRITE | STATE_WRITE_VERIFY) => {
                    self.write_target = self.command_block();
                    self.incoming.clear();
                    self.phase = Phase::WriteData;
                }
                (Phase::WriteData, _) => {
                    match self.kind {
                        HardDiskKind::Profile => self.write_block(),
                        // Data first, as a single read sends it
                        HardDiskKind::Widget => self.multi_write_block(),
                    }
                    release = BLOCK_TICKS;
                }
                (Phase::Command, STATE_MULTI_READ) | (Phase::MultiRead, _) => {
                    if phase == Phase::Command {
                        self.start_multi();
                    }
                    self.multi_read_block();
                    release = BLOCK_TICKS;
                }
                (Phase::MultiWrite, _) => {
                    self.multi_write_block();
                    self.multi_left -= 1;
                    self.write_target += 1;
                    if self.multi_left > 0 {
                        self.start_multi_write_data();
                    } else {
                        self.phase = Phase::MultiWriteDone;
                    }
                    release = BLOCK_TICKS;
                }
                (Phase::Command, STATE_SPARE_READ) => {
                    self.outgoing.extend_from_slice(&[0; STATUS_SIZE]);
                    self.outgoing.extend_from_slice(&self.spare_table);
                    release = BLOCK_TICKS;
                }
                (Phase::Command, STATE_SPARE_WRITE) => {
                    self.incoming.clear();
                    self.phase = Phase::SpareData;
                }
                (Phase::SpareData, _) => {
                    if self.incoming.len() == SPARE_TABLE_SIZE {
                        self.spare_table.copy_from_slice(&self.incoming);
                    }
                    self.incoming.clear();
                    self.outgoing.extend_from_slice(&[0; STATUS_SIZE]);
                    release = BLOCK_TICKS;
                }
                (Phase::Command, STATE_READY) if self.frame() == Some(Frame::ReadState) => {
                    self.outgoing.extend_from_slice(&[0; STATUS_SIZE]);
                }
                _ => (),
            }
        }
        self.busy_at = Some(self.now + release);
    }

    /// The command taken, if a good frame of the Widget
    fn frame(&self) -> Option<Frame> {
        if self.kind != HardDiskKind::Widget {
            return None;
        }
        let first = *self.incoming.first()?;
        let length = usize::from(first & 0x0F);
        if first < 2 || self.incoming.len() != length + 1 {
            return None;
        }
        let sum = self.incoming[..length]
            .iter()
            .fold(0_u8, |sum, &b| sum.wrapping_add(b));
        if self.incoming[length] != !sum {
            return None;
        }
        match first {
            FRAME_MULTI => {
                let block = &self.incoming[3..6];
                Some(Frame::Multi {
                    write: self.incoming[1] == CMD_WRITE,
                    count: usize::from(self.incoming[2]).max(1),
                    block: block.iter().fold(0, |b, &v| (b << 8) | usize::from(v)),
                })
            }
            FRAME_READ_STATE => Some(Frame::ReadState),
            FRAME_SPARE_READ => Some(Frame::SpareRead),
            FRAME_SPARE_WRITE => Some(Frame::SpareWrite),
            _ => None,
        }
    }

    fn start_multi(&mut self) {
        if let Some(Frame::Multi { count, block, .. }) = self.frame() {
            self.multi_left = count;
            self.write_target = block;
        }
    }

    /// Status, data, label: data first on this wire
    fn multi_read_block(&mut self) {
        let block = self.write_target;
        if block < self.block_count() {
            let stored = self.stored_block(block);
            self.outgoing.extend_from_slice(&[0; STATUS_SIZE]);
            self.outgoing.extend_from_slice(&stored[LABEL_SIZE..]);
            self.outgoing.extend_from_slice(&stored[..LABEL_SIZE]);
        } else {
            log::warn!("Widget read past the end: block {:06X}", block);
            self.outgoing
                .extend_from_slice(&[STATUS_BAD_BLOCK, 0, 0, 0]);
            self.outgoing.resize(STATUS_SIZE + BLOCK_SIZE, 0);
        }
        self.write_target += 1;
        self.multi_left -= 1;
        self.phase = if self.multi_left > 0 {
            Phase::MultiRead
        } else {
            Phase::Ready
        };
    }

    fn start_multi_write_data(&mut self) {
        self.incoming.clear();
        self.outgoing.clear();
        self.outgoing.extend_from_slice(&[0; STATUS_SIZE]);
        self.outgoing_pos = 0;
        self.phase = Phase::MultiWrite;
    }

    /// Stores what came in, data first on this wire, and leaves the status
    fn multi_write_block(&mut self) {
        if self.incoming.len() == BLOCK_SIZE {
            self.incoming.rotate_left(DATA_SIZE);
        }
        self.write_block();
    }

    fn command_block(&self) -> usize {
        self.incoming[1..4]
            .iter()
            .fold(0, |block, &b| (block << 8) | usize::from(b))
    }

    fn block_count(&self) -> usize {
        self.backend
            .as_ref()
            .map_or(0, |image| image.byte_len() / BLOCK_SIZE)
    }

    /// A block of the image, label first. It must be within the image.
    fn stored_block(&self, block: usize) -> Vec<u8> {
        self.backend.as_ref().map_or_else(Vec::new, |image| {
            image.read_bytes(block * BLOCK_SIZE, BLOCK_SIZE)
        })
    }

    fn device_block(&self) -> [u8; BLOCK_SIZE] {
        let blocks = if self.full_size {
            self.block_count()
        } else {
            self.block_count().min(MAX_BLOCKS)
        };
        let mut block = [0; BLOCK_SIZE];
        let (name, device_14, device_15): (&[u8; 13], u8, u8) = match self.kind {
            HardDiskKind::Widget => (b"Widget-10    ", 0x01, 0x00),
            HardDiskKind::Profile if blocks > BLOCKS_5MB => (b"PROFILE 10M  ", 0x00, 0x10),
            HardDiskKind::Profile => (b"PROFILE      ", 0x00, 0x00),
        };
        block[..13].copy_from_slice(name);
        block[14] = device_14;
        block[15] = device_15;
        // Firmware revision
        block[16] = 0x03;
        block[17] = 0x98;
        block[18] = (blocks >> 16) as u8;
        block[19] = (blocks >> 8) as u8;
        block[20] = blocks as u8;
        // Bytes per block
        block[21] = (BLOCK_SIZE >> 8) as u8;
        block[22] = BLOCK_SIZE as u8;
        // Spare blocks
        block[23] = 0x20;
        block
    }

    fn read_block(&mut self) {
        let block = self.command_block();
        self.outgoing.clear();
        self.outgoing_pos = 0;
        if block == DEVICE_BLOCK {
            let device_block = self.device_block();
            self.outgoing.extend_from_slice(&[0; STATUS_SIZE]);
            self.outgoing.extend_from_slice(&device_block);
        } else if block < self.block_count() {
            self.outgoing.extend_from_slice(&[0; STATUS_SIZE]);
            let stored = self.stored_block(block);
            match self.kind {
                HardDiskKind::Profile => self.outgoing.extend_from_slice(&stored),
                // Data first here too: the boot ROM takes the first 20 bytes for
                // a label, and finds the file id it wants in the boot block's data
                HardDiskKind::Widget => {
                    self.outgoing.extend_from_slice(&stored[LABEL_SIZE..]);
                    self.outgoing.extend_from_slice(&stored[..LABEL_SIZE]);
                }
            }
        } else {
            log::warn!("ProFile read past the end: block {:06X}", block);
            self.outgoing
                .extend_from_slice(&[STATUS_BAD_BLOCK, 0, 0, 0]);
            self.outgoing.resize(STATUS_SIZE + BLOCK_SIZE, 0);
        }
    }

    fn write_block(&mut self) {
        let block = self.write_target;
        let mut status = 0;
        if block < self.block_count()
            && self.incoming.len() == BLOCK_SIZE
            && let Some(image) = &mut self.backend
        {
            image.write_bytes(block * BLOCK_SIZE, &self.incoming);
        } else {
            log::warn!(
                "ProFile write of {} bytes to block {:06X}",
                self.incoming.len(),
                block
            );
            status = STATUS_BAD_BLOCK;
        }
        self.incoming.clear();
        self.outgoing.clear();
        self.outgoing.extend_from_slice(&[status, 0, 0, 0]);
        self.outgoing_pos = 0;
    }

    /// The host read a byte with the strobe
    pub fn strobe_read(&mut self) {
        if self.outgoing_pos < self.outgoing.len() {
            self.outgoing_pos += 1;
        }
    }

    /// The host wrote a byte with the strobe
    pub fn strobe_write(&mut self, val: u8) {
        match self.phase {
            Phase::Command => {
                let limit = match self.kind {
                    HardDiskKind::Profile => COMMAND_SIZE,
                    HardDiskKind::Widget => FRAME_SIZE_MAX,
                };
                if self.incoming.len() < limit {
                    self.incoming.push(val);
                }
                // The data of the first block follows right after the frame
                if let Some(Frame::Multi { write: true, .. }) = self.frame() {
                    self.start_multi();
                    self.start_multi_write_data();
                }
            }
            Phase::WriteData | Phase::MultiWrite if self.incoming.len() < BLOCK_SIZE => {
                self.incoming.push(val);
            }
            Phase::SpareData if self.incoming.len() < SPARE_TABLE_SIZE => self.incoming.push(val),
            _ => (),
        }
    }
}

/// The lines of the parallel port
#[typetag::serde]
impl ParallelDevice for ProfileSim {
    fn reset(&mut self) {
        Self::reset(self);
    }

    fn not_busy(&self) -> bool {
        Self::not_busy(self)
    }

    fn port(&self) -> u8 {
        Self::port(self)
    }

    fn set_cmd(&mut self, asserted: bool, port: u8) {
        Self::set_cmd(self, asserted, port);
    }

    fn strobe_read(&mut self) {
        Self::strobe_read(self);
    }

    fn strobe_write(&mut self, val: u8) {
        Self::strobe_write(self, val);
    }

    fn tick(&mut self, ticks: Ticks) {
        Self::tick(self, ticks);
    }
}

impl DeviceOps for ProfileSim {
    fn info(&self) -> &'static ModelInfo {
        match self.kind {
            HardDiskKind::Profile => &INFO_PROFILE,
            HardDiskKind::Widget => &INFO_WIDGET,
        }
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::HardDisk(HardDiskConfig {
            media: self.media(),
            full_size: self.full_size,
            scsi_name: None,
        })
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::HardDisk(self)
    }
}

/// The HardDisk function of the drive
impl HardDiskFunction for ProfileSim {
    fn status(&self) -> HardDiskStatus {
        HardDiskStatus {
            media: self.media(),
            capacity: self.block_count() * BLOCK_SIZE,
            scsi_name: None,
        }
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
        self.set_image(image)
    }

    fn savestate_image(&self) -> Option<&[u8]> {
        self.backend.as_ref()?.media_bytes()
    }

    fn set_full_size(&mut self, full_size: bool) -> Result<()> {
        self.full_size = full_size;
        Ok(())
    }
}

fn create_profile(config: &DeviceConfig) -> Result<MadeDevice> {
    create(HardDiskKind::Profile, config)
}

fn create_widget(config: &DeviceConfig) -> Result<MadeDevice> {
    create(HardDiskKind::Widget, config)
}

fn create(kind: HardDiskKind, config: &DeviceConfig) -> Result<MadeDevice> {
    let FunctionConfig::HardDisk(disk) = &config.function else {
        bail!("A Lisa hard disk needs a hard disk's config");
    };
    let media = disk
        .media
        .as_ref()
        .context("A Lisa hard disk needs its image file")?;
    let mut drive = ProfileSim::open(kind, media)?;
    drive.full_size = disk.full_size;
    Ok(MadeDevice::LisaParallel(Box::new(drive)))
}

fn fits_profile(mac: MacModel) -> bool {
    matches!(mac, MacModel::Lisa1 | MacModel::Lisa25)
}

/// The 2/10 has one inside, on its parallel port
fn fits_widget(mac: MacModel) -> bool {
    mac == MacModel::Lisa210
}

pub const INFO_PROFILE: ModelInfo = ModelInfo {
    fits: fits_profile,
    create: Some(create_profile),
    ..ModelInfo::base(
        DeviceModel::ProFile,
        "ProFile",
        BusKind::LisaParallel,
        FunctionInfo::HardDisk,
    )
};

pub const INFO_WIDGET: ModelInfo = ModelInfo {
    fits: fits_widget,
    create: Some(create_widget),
    ..ModelInfo::base(
        DeviceModel::Widget,
        "Widget",
        BusKind::LisaParallel,
        FunctionInfo::HardDisk,
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    /// An image in memory
    struct MemImage(Vec<u8>);

    impl DiskImage for MemImage {
        fn byte_len(&self) -> usize {
            self.0.len()
        }

        fn read_bytes(&self, offset: usize, length: usize) -> Vec<u8> {
            self.0[offset..offset + length].to_vec()
        }

        fn write_bytes(&mut self, offset: usize, data: &[u8]) {
            self.0[offset..offset + data.len()].copy_from_slice(data);
        }

        fn media_bytes(&self) -> Option<&[u8]> {
            Some(&self.0)
        }

        fn image_path(&self) -> Option<&Path> {
            None
        }
    }

    /// Without the size check of `set_image()`
    fn drive_of(kind: HardDiskKind, blocks: usize) -> ProfileSim {
        let mut drive = ProfileSim::new(kind);
        drive.backend = Some(Box::new(MemImage(vec![0; blocks * BLOCK_SIZE])));
        drive
    }

    fn byte(drive: &ProfileSim, at: usize) -> u8 {
        drive.savestate_image().unwrap()[at]
    }

    fn set_byte(drive: &mut ProfileSim, at: usize, val: u8) {
        drive.backend.as_mut().unwrap().write_bytes(at, &[val]);
    }

    fn drive(blocks: usize) -> ProfileSim {
        let mut drive = drive_of(HardDiskKind::Profile, blocks);
        set_byte(&mut drive, BLOCK_SIZE, 0xAB);
        drive
    }

    /// Expects a state byte and answers OK
    fn handshake(drive: &mut ProfileSim, state: u8) {
        drive.set_cmd(true, 0xFF);
        drive.tick(HANDSHAKE_TICKS);
        assert!(!drive.not_busy());
        assert_eq!(drive.port(), state);
        drive.set_cmd(false, REPLY_OK);
        drive.tick(BLOCK_TICKS);
        assert!(drive.not_busy());
    }

    fn command(drive: &mut ProfileSim, cmd: u8, block: u32) {
        handshake(drive, STATE_READY);
        for b in [
            cmd,
            (block >> 16) as u8,
            (block >> 8) as u8,
            block as u8,
            10,
            3,
        ] {
            drive.strobe_write(b);
        }
    }

    fn read_bytes(drive: &mut ProfileSim, count: usize) -> Vec<u8> {
        (0..count)
            .map(|_| {
                let b = drive.port();
                drive.strobe_read();
                b
            })
            .collect()
    }

    #[test]
    fn read() {
        let mut drive = drive(4);
        command(&mut drive, CMD_READ, 1);
        handshake(&mut drive, STATE_READ);
        assert_eq!(read_bytes(&mut drive, STATUS_SIZE), [0; STATUS_SIZE]);
        assert_eq!(read_bytes(&mut drive, 1), [0xAB]);
    }

    #[test]
    fn write() {
        let mut drive = drive(4);
        command(&mut drive, CMD_WRITE, 2);
        handshake(&mut drive, STATE_WRITE);
        for i in 0..BLOCK_SIZE {
            drive.strobe_write(i as u8);
        }
        handshake(&mut drive, STATE_WRITTEN);
        assert_eq!(read_bytes(&mut drive, STATUS_SIZE), [0; STATUS_SIZE]);
        assert_eq!(byte(&drive, 2 * BLOCK_SIZE + 5), 5);
        // Ready for the next one
        handshake(&mut drive, STATE_READY);
    }

    /// As XENIX sends a write: the opcode and the block number only
    #[test]
    fn write_of_4_command_bytes() {
        let mut drive = drive(4);
        handshake(&mut drive, STATE_READY);
        for b in [CMD_WRITE, 0, 0, 2] {
            drive.strobe_write(b);
        }
        handshake(&mut drive, STATE_WRITE);
        for i in 0..BLOCK_SIZE {
            drive.strobe_write(i as u8);
        }
        handshake(&mut drive, STATE_WRITTEN);
        assert_eq!(read_bytes(&mut drive, STATUS_SIZE), [0; STATUS_SIZE]);
        assert_eq!(byte(&drive, 2 * BLOCK_SIZE + 5), 5);
    }

    #[test]
    fn write_verify() {
        let mut drive = drive(4);
        command(&mut drive, CMD_WRITE_VERIFY, 3);
        handshake(&mut drive, STATE_WRITE_VERIFY);
        for i in 0..BLOCK_SIZE {
            drive.strobe_write(i as u8);
        }
        handshake(&mut drive, STATE_WRITTEN);
        assert_eq!(read_bytes(&mut drive, STATUS_SIZE), [0; STATUS_SIZE]);
        assert_eq!(byte(&drive, 3 * BLOCK_SIZE + 5), 5);
    }

    #[test]
    fn device_block() {
        let mut drive = drive(BLOCKS_5MB);
        command(&mut drive, CMD_READ, DEVICE_BLOCK as u32);
        handshake(&mut drive, STATE_READ);
        let bytes = read_bytes(&mut drive, STATUS_SIZE + BLOCK_SIZE);
        let block = &bytes[STATUS_SIZE..];
        assert_eq!(&block[..7], b"PROFILE");
        assert_eq!(block[14], 0);
        assert_eq!(&block[18..21], [0x00, 0x26, 0x00]);
    }

    #[test]
    fn device_block_of_a_large_image() {
        for (full_size, blocks) in [(false, MAX_BLOCKS), (true, MAX_BLOCKS + 100)] {
            let mut drive = drive(MAX_BLOCKS + 100);
            drive.set_full_size(full_size).unwrap();
            command(&mut drive, CMD_READ, DEVICE_BLOCK as u32);
            handshake(&mut drive, STATE_READ);
            let bytes = read_bytes(&mut drive, STATUS_SIZE + BLOCK_SIZE);
            let reported = bytes[STATUS_SIZE + 18..STATUS_SIZE + 21]
                .iter()
                .fold(0, |n, &b| (n << 8) | usize::from(b));
            assert_eq!(reported, blocks);
        }
    }

    fn widget(blocks: usize) -> ProfileSim {
        drive_of(HardDiskKind::Widget, blocks)
    }

    /// Sends a frame with its check byte
    fn frame(drive: &mut ProfileSim, bytes: &[u8]) {
        handshake(drive, STATE_READY);
        let sum = bytes.iter().fold(0_u8, |sum, &b| sum.wrapping_add(b));
        for &b in bytes {
            drive.strobe_write(b);
        }
        drive.strobe_write(!sum);
    }

    #[test]
    fn widget_device_block() {
        let mut drive = widget(BLOCKS_5MB);
        command(&mut drive, CMD_READ, DEVICE_BLOCK as u32);
        handshake(&mut drive, STATE_READ);
        let bytes = read_bytes(&mut drive, STATUS_SIZE + BLOCK_SIZE);
        let block = &bytes[STATUS_SIZE..];
        assert_eq!(&block[..9], b"Widget-10");
        assert_eq!(block[14], 1);
    }

    /// What the boot ROM relies on to find the boot block
    #[test]
    fn widget_single_read_sends_data_first() {
        let mut drive = widget(4);
        set_byte(&mut drive, LABEL_SIZE + 4, 0xAA);
        set_byte(&mut drive, LABEL_SIZE + 5, 0xAA);
        command(&mut drive, CMD_READ, 0);
        handshake(&mut drive, STATE_READ);
        let bytes = read_bytes(&mut drive, STATUS_SIZE + BLOCK_SIZE);
        assert_eq!(&bytes[STATUS_SIZE + 4..STATUS_SIZE + 6], [0xAA, 0xAA]);
    }

    /// The Office System reads back what it wrote, when it initializes a disk
    #[test]
    fn widget_single_write_reads_back() {
        let mut drive = widget(4);
        command(&mut drive, CMD_WRITE, 1);
        handshake(&mut drive, STATE_WRITE);
        let sent: Vec<u8> = (0..BLOCK_SIZE).map(|i| i as u8).collect();
        for &b in &sent {
            drive.strobe_write(b);
        }
        handshake(&mut drive, STATE_WRITTEN);
        assert_eq!(read_bytes(&mut drive, STATUS_SIZE), [0; STATUS_SIZE]);
        // Stored label first
        assert_eq!(byte(&drive, BLOCK_SIZE), sent[DATA_SIZE]);
        command(&mut drive, CMD_READ, 1);
        handshake(&mut drive, STATE_READ);
        let bytes = read_bytes(&mut drive, STATUS_SIZE + BLOCK_SIZE);
        assert_eq!(bytes[STATUS_SIZE..], sent);
    }

    #[test]
    fn widget_multi_read_sends_data_first() {
        let mut drive = widget(4);
        // Label of block 1, then of block 2
        set_byte(&mut drive, BLOCK_SIZE, 0xA1);
        set_byte(&mut drive, BLOCK_SIZE + LABEL_SIZE, 0xD1);
        set_byte(&mut drive, 2 * BLOCK_SIZE, 0xA2);
        set_byte(&mut drive, 2 * BLOCK_SIZE + LABEL_SIZE, 0xD2);
        frame(&mut drive, &[FRAME_MULTI, 0, 2, 0, 0, 1]);
        for (data, label) in [(0xD1, 0xA1), (0xD2, 0xA2)] {
            handshake(&mut drive, STATE_MULTI_READ);
            let bytes = read_bytes(&mut drive, STATUS_SIZE + BLOCK_SIZE);
            assert_eq!(bytes[STATUS_SIZE], data);
            assert_eq!(bytes[STATUS_SIZE + DATA_SIZE], label);
        }
        handshake(&mut drive, STATE_READY);
    }

    #[test]
    fn widget_multi_write_stores_label_first() {
        let mut drive = widget(4);
        frame(&mut drive, &[FRAME_MULTI, 1, 2, 0, 0, 1]);
        for (data, label) in [(0xD1, 0xA1), (0xD2, 0xA2)] {
            drive.strobe_write(data);
            for _ in 1..DATA_SIZE {
                drive.strobe_write(0);
            }
            drive.strobe_write(label);
            for _ in 1..LABEL_SIZE {
                drive.strobe_write(0);
            }
            handshake(&mut drive, STATE_MULTI_WRITE);
        }
        drive.set_cmd(true, 0xFF);
        drive.tick(HANDSHAKE_TICKS);
        assert_eq!(drive.port(), STATE_MULTI_DONE);
        drive.set_cmd(false, 0x69);
        drive.tick(BLOCK_TICKS);
        assert_eq!(read_bytes(&mut drive, STATUS_SIZE), [0; STATUS_SIZE]);
        assert_eq!(byte(&drive, BLOCK_SIZE), 0xA1);
        assert_eq!(byte(&drive, BLOCK_SIZE + LABEL_SIZE), 0xD1);
        assert_eq!(byte(&drive, 2 * BLOCK_SIZE), 0xA2);
        assert_eq!(byte(&drive, 2 * BLOCK_SIZE + LABEL_SIZE), 0xD2);
        handshake(&mut drive, STATE_READY);
    }

    #[test]
    fn widget_spare_table() {
        let mut drive = widget(4);
        frame(&mut drive, &[FRAME_SPARE_READ, 0x0D]);
        handshake(&mut drive, STATE_SPARE_READ);
        let bytes = read_bytes(&mut drive, STATUS_SIZE + SPARE_TABLE_SIZE);
        assert_eq!(bytes[STATUS_SIZE + 9], 1);
        assert_eq!(
            &bytes[STATUS_SIZE + 454..STATUS_SIZE + 458],
            SPARE_SOFT_INTERLEAVE_START
        );

        frame(
            &mut drive,
            &[FRAME_SPARE_WRITE, 0x0E, 0xF0, 0x78, 0x3C, 0x1E],
        );
        handshake(&mut drive, STATE_SPARE_WRITE);
        for _ in 0..SPARE_TABLE_SIZE {
            drive.strobe_write(0x5A);
        }
        handshake(&mut drive, STATE_WRITTEN);
        assert_eq!(read_bytes(&mut drive, STATUS_SIZE), [0; STATUS_SIZE]);
        assert_eq!(drive.spare_table[100], 0x5A);
    }

    #[test]
    fn widget_bad_check_is_refused() {
        let mut drive = widget(4);
        handshake(&mut drive, STATE_READY);
        for b in [FRAME_MULTI, 0, 1, 0, 0, 1, 0x12] {
            drive.strobe_write(b);
        }
        handshake(&mut drive, STATE_READY);
    }

    /// Writes block 2, full of $22
    fn write_block_2(drive: &mut ProfileSim) {
        command(drive, CMD_WRITE, 2);
        handshake(drive, STATE_WRITE);
        for _ in 0..BLOCK_SIZE {
            drive.strobe_write(0x22);
        }
        handshake(drive, STATE_WRITTEN);
        assert_eq!(read_bytes(drive, STATUS_SIZE), [0; STATUS_SIZE]);
    }

    /// The image file only changes with the `mmap` feature, as a SCSI disk's. The guest reads
    /// back what it wrote either way.
    #[test]
    fn writes_to_the_image_file_need_mmap() {
        let dir = std::env::temp_dir().join(format!("snow-lisa-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.image");
        let image = vec![0x11; BLOCKS_5MB * BLOCK_SIZE];
        let mut written = image.clone();
        written[2 * BLOCK_SIZE..3 * BLOCK_SIZE].fill(0x22);
        std::fs::write(&path, &image).unwrap();

        let mut drive = ProfileSim::open(HardDiskKind::Profile, &path).unwrap();
        write_block_2(&mut drive);
        assert!(drive.savestate_image().unwrap() == written);
        drop(drive);
        let expected = if cfg!(feature = "mmap") {
            &written
        } else {
            &image
        };
        assert!(std::fs::read(&path).unwrap() == *expected);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn branch_carries_on_in_a_copy() {
        let dir = std::env::temp_dir().join(format!("snow-lisa-branch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (original, branch) = (dir.join("original.image"), dir.join("branch.image"));
        // With a part block at the end, which the copy keeps
        let image = vec![0x11; BLOCKS_5MB * BLOCK_SIZE + 100];
        std::fs::write(&original, &image).unwrap();

        let mut drive = ProfileSim::open(HardDiskKind::Profile, &original).unwrap();
        drive.set_full_size(true).unwrap();
        assert!(drive.branch(&dir.join("none").join("b.image")).is_err());
        assert_eq!(
            HardDiskFunction::status(&drive).media,
            Some(original.clone())
        );
        drive.branch(&branch).unwrap();
        assert!(std::fs::read(&branch).unwrap() == image);
        assert_eq!(
            drive.config(),
            FunctionConfig::HardDisk(HardDiskConfig {
                media: Some(branch.clone()),
                full_size: true,
                scsi_name: None,
            })
        );

        write_block_2(&mut drive);
        drop(drive);
        assert!(std::fs::read(&original).unwrap() == image);
        let mut written = image;
        written[2 * BLOCK_SIZE..3 * BLOCK_SIZE].fill(0x22);
        assert!(std::fs::read(&branch).unwrap() == written);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn past_the_end() {
        let mut drive = drive(4);
        command(&mut drive, CMD_READ, 4);
        handshake(&mut drive, STATE_READ);
        assert_eq!(read_bytes(&mut drive, 1), [STATUS_BAD_BLOCK]);
    }

    #[test]
    fn bad_reply_goes_back_to_ready() {
        let mut drive = drive(4);
        drive.set_cmd(true, 0xFF);
        drive.tick(HANDSHAKE_TICKS);
        drive.set_cmd(false, 0x00);
        drive.tick(HANDSHAKE_TICKS);
        assert!(drive.not_busy());
        handshake(&mut drive, STATE_READY);
    }
}
