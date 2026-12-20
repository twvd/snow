//! The card's 5.25" Disk II: two 35-track drives behind the
//! `$C0E0`–`$C0EF` soft switches, with 16-sector DSK and WOZ image
//! support.
//!
//! Read-only for now: the selected drive streams the nibblized track
//! through an IWM-style shift register, and the Q6L/Q6H (`$C0EC`/
//! `$C0ED` — the firmware's `LDA $C08C,X` with X=$60) reads return the
//! data register.  The `$C0EF` write echoes into `$C0EE` for the
//! self-test's IWM round-trip check (the Gemini quirk the old stub
//! had; the real IWM mode/status registers are future work).
//!
//! The head stops on quarter-tracks; a map gives the track under each
//! (the WOZ image convention), and each track is a bit stream of its own
//! length.  A track nibblized from a sector image is 51 200 cells: the
//! field nibbles are 8 bits, the self-sync bytes are 10 bits (`1111111100`, MAME's
//! `ap2_dsk.cpp` 0x3FC) so the IWM can re-sync on the trailing zeros.
//! The encoding follows MAME's 16-sector save path: the address field
//! carries the PHYSICAL position (the firmware's sector tables seek
//! physical positions), the data comes from the file chunk the skew
//! table maps there, and the 6-and-2 data field uses the running-XOR
//! checksum nibble.
//!
//! A WOZ image brings its own tracks and map, and the rate its bits come
//! at: the cell clock follows it.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use snow_floppy::loaders::{TwoImg, Woz, WozData};

use super::unidisk::bus_enabled;
use crate::devices::{
    BusKind, BusOps, DeviceConfig, DeviceModel, DeviceOps, FloppyFunction, FloppyImages,
    FloppyInfo, FloppyStatus, FunctionConfig, FunctionInfo, FunctionMut, MadeDevice, ModelInfo,
};
use crate::mac::swim::device::SwimBusDevice;
use crate::mac::swim::stream::FloppyStream;
use crate::tickable::Ticks;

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
const STANDARD_BIT_TIMING: u8 = 32;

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

/// A 5.25" disk: its tracks and the track under each quarter-track.
pub struct DskImage {
    /// The tracks, in the image's order.
    tracks: Vec<Track>,
    /// The index in `tracks` of the track under each quarter-track, or
    /// None where there is none.
    map: [Option<u8>; QUARTERS],
    /// The rate the drive delivers the bits at, in 125 ns units.
    bit_timing: u8,
}

impl DskImage {
    /// Builds the image from a 143 360-byte `.dsk` (35×16×256).
    pub fn load(bytes: &[u8], order: DskOrder) -> Option<Self> {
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
    pub(crate) fn track_len(&self, quarter: usize) -> usize {
        self.track_at(quarter).map_or(CELLS, |t| t.len)
    }

    /// The bit at cell `cell` under quarter-track `quarter` (0 where
    /// the disk has no track).
    pub(crate) fn bit(&self, quarter: usize, cell: usize) -> bool {
        self.track_at(quarter).is_some_and(|t| t.bit(cell))
    }

    /// The rate the drive delivers the bits at, in 125 ns units.
    pub(crate) fn bit_timing(&self) -> u8 {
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

/// One 5.25" drive: a quarter-track stepper, the 300 RPM spindle and
/// the bit stream of the inserted image (or nothing).  The phase latch
/// is shared by both drives on the IWM (it lives in [`DiskII`]).
#[derive(Serialize, Deserialize)]
pub struct Drive5 {
    /// The inserted image (skipped in save states: the host re-inserts
    /// it from the menu), the head position in quarter-tracks
    /// (0..QUARTERS) and the bit-cell index into the current track.
    pub(super) stream: FloppyStream,
    /// The name of the image's file, which titles the disk.
    #[serde(skip, default)]
    title: String,
    /// The place of the drive on the chain of the disk port, from 0
    connector: usize,
}

/// The IWM's clock, in Hz: half the 14.318 MHz of the card's crystal (measured
/// on a real card)
const IWM_HZ: Ticks = 14_318_180 / 2;

/// The IWM clocks of a bit of a standard disk: 4 cycles of the 65C02 at normal
/// speed, so a byte takes 32 cycles as on the Apple II.  The slot 5 SmartPort
/// send depends on it: it writes most packet bytes without polling the
/// handshake, 32 cycles apart.
const STANDARD_BIT_CLOCKS: Ticks = 28;

/// The fractions of a clock that the bit clock counts in, for disks whose bits
/// come at another rate
const BIT_CLOCK_FRACTION: Ticks = STANDARD_BIT_TIMING as Ticks;

/// The motor-off delay (mode bit 2 clear), in IWM clocks: about 1.2 s (MAME
/// `iwm.cpp`).  Loaders rely on it: Lode Runner's switches the motor off and
/// keeps reading the disk.
const MOTOR_OFF_DELAY: Ticks = 1 << 23;

impl Drive5 {
    pub fn new() -> Self {
        Self {
            stream: FloppyStream::new_525(),
            title: String::new(),
            connector: 0,
        }
    }

    /// The phase latch write: quarter-track stepping (MAME
    /// `floppy_image_device::seek_phase_w`).
    pub fn set_phase(&mut self, phases: u8) {
        let phase = phases & 0x0F;
        let req: i32 = match phase {
            0x1 => 0,
            0x3 => 1,
            0x2 => 2,
            0x6 => 3,
            0x4 => 4,
            0xC => 5,
            0x8 => 6,
            0x9 => 7,
            // The two-coil detent states don't move the head.
            _ => return,
        };
        let cur = self.stream.track as i32;
        // The opposite polarity of the same position: no move.
        if ((cur ^ req) & 7) == 4 {
            return;
        }
        let mut next = (cur & !7) | req;
        if next < cur - 4 {
            next += 8;
        } else if next > cur + 4 {
            next -= 8;
        }
        let old_len = self.stream.track_len_525();
        self.stream.track = next.clamp(0, QUARTERS as i32 - 1) as usize;
        // The disk keeps turning: the head lands at the same angle on a
        // track of another length (the WOZ reference asks for this)
        let new_len = self.stream.track_len_525();
        if new_len != old_len {
            self.stream.track_position = self.stream.track_position * new_len / old_len;
        }
    }
}

fn create(_config: &DeviceConfig) -> Result<MadeDevice> {
    Ok(MadeDevice::Swim(Box::new(Drive5::new())))
}

pub const INFO: ModelInfo = ModelInfo {
    fixed: true,
    create: Some(create),
    ..ModelInfo::base(
        DeviceModel::Apple525Drive,
        "Apple 5.25 Drive",
        BusKind::IieDisk,
        FunctionInfo::Floppy(FloppyInfo {
            images: FloppyImages::Files {
                label: "Apple II 5.25\" disks",
                extensions: &["dsk", "do", "po", "2mg", "woz"],
            },
            blank_formats: &[],
            guest_ejects: false,
            rpm_control: false,
            // The drive never writes to its image
            writable: false,
        }),
    )
};

impl DeviceOps for Drive5 {
    fn info(&self) -> &'static ModelInfo {
        &INFO
    }

    fn config(&self) -> FunctionConfig {
        FunctionConfig::Floppy
    }

    fn name(&self) -> Option<String> {
        Some(format!("Apple IIe 5.25\" drive {}", self.connector + 1))
    }

    fn function(&mut self) -> FunctionMut<'_> {
        FunctionMut::Floppy(self)
    }
}

#[typetag::serde]
impl SwimBusDevice for Drive5 {
    fn connected(&mut self, connector: usize, _tick_rate: Ticks) {
        self.connector = connector;
    }

    /// The phase lines move the head.
    fn set_lines(&mut self, lines: u8) {
        self.set_phase(lines);
    }

    fn strobe(&mut self, _lines: u8) -> bool {
        false
    }

    /// The sense line: write-protect OR phase 1.  The model is
    /// read-only, so an inserted disk is always write-protected.
    fn sense(&self, lines: u8) -> bool {
        self.stream.disk_525().is_some() || lines & 0x02 != 0
    }

    fn tick(&mut self, _ticks: Ticks) {}

    /// The drive has its stream with no disk too: it reads zeroes.
    fn stream(&mut self) -> Option<&mut FloppyStream> {
        Some(&mut self.stream)
    }

    #[cfg(test)]
    fn as_drive5(&mut self) -> &mut Drive5 {
        self
    }
}

/// The sectors in a `.dsk` file and their order: a 2IMG header names
/// the order, else the extension does.
fn dsk_sectors<'a>(file: &'a [u8], path: &Path) -> Result<(&'a [u8], DskOrder)> {
    if TwoImg::detect(file) {
        let img = TwoImg::parse(file)?;
        let order = if img.format == TwoImg::FORMAT_PRODOS {
            DskOrder::Prodos
        } else {
            DskOrder::Dos
        };
        Ok((img.data, order))
    } else if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("po"))
    {
        Ok((file, DskOrder::Prodos))
    } else {
        Ok((file, DskOrder::Dos))
    }
}

/// The name of an image's file, which titles the disk in the menus.
pub(super) fn file_title(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl FloppyFunction for Drive5 {
    fn status(&self) -> FloppyStatus {
        FloppyStatus {
            title: self.title.clone(),
            ejected: self.stream.disk_525().is_none(),
            dirty: false,
            writeback_supported: false,
            writeback_enabled: false,
        }
    }

    /// Inserts a 16-sector `.dsk` image, in a 2IMG file or not, or a
    /// 5.25" WOZ image. The drive never writes: `read_only` changes
    /// nothing.
    fn load(&mut self, path: &Path, _read_only: bool) -> Result<()> {
        let cannot_read = |e| anyhow!("Cannot read '{}': {}", path.display(), e);
        let file = std::fs::read(path).map_err(|e| cannot_read(e.into()))?;
        let (bytes, order) = dsk_sectors(&file, path).map_err(cannot_read)?;
        let image = if Woz::detect(bytes) {
            Woz::parse(bytes).and_then(|woz| DskImage::from_woz(&woz))
        } else {
            DskImage::load(bytes, order)
                .ok_or_else(|| anyhow!("not a 143 360-byte 16-sector DSK image"))
        };
        let image =
            image.map_err(|e| anyhow!("Cannot insert IIe disk '{}': {}", path.display(), e))?;
        self.stream.set_disk_525(Some(image));
        self.title = file_title(path);
        log::debug!(
            "IIe Card 5.25\" disk inserted ({} bytes, {:?})",
            bytes.len(),
            order
        );
        Ok(())
    }

    fn eject(&mut self) {
        self.stream.set_disk_525(None);
        self.title.clear();
        log::debug!("IIe Card 5.25\" disk ejected");
    }
}

/// The IWM's register side, per MAME's `iwm.cpp`:
///
/// - Q6/Q7 are set or cleared by ANY access to `$C0EC`–`$C0EF` (the
///   even address clears, the odd sets — the soft-switch parity).
/// - The even-address reads return the data, status or handshake
///   register depending on Q6/Q7; the odd reads return `$FF`.
/// - A write with Q6 and Q7 set loads the mode register while the
///   motor is off, and the write-data register while it's on.
/// - The status register's bits 0–4 mirror the mode, bit 5 is the
///   active flag, and bit 7 is the drive's sense line
///   (write-protect OR phase 1 — the 5.25" drive detection).
/// - The handshake register: bit 7 = "ready for the next byte"
///   (set when the async write shifter consumes a byte), bit 6 = the
///   write underrun (set on entering the write mode, cleared on the
///   underrun and when the IWM goes idle).
///
/// The UniDisk 3.5 on the external port is in `unidisk.rs`.
/// The IWM's read/write mode, following MAME's `m_rw`/`m_active`:
/// Q7 picks the write mode (set) or the read mode (clear) while the
/// motor is on; the motor off puts it back to idle.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
enum Rw {
    #[default]
    Idle,
    Read,
    Write,
}

#[derive(Serialize, Deserialize)]
struct Iwm {
    /// Q6: with Q7, selects the register an even access reads or writes.
    q6: bool,
    /// Q7: with Q6, selects the register; set for the write mode.
    q7: bool,
    /// The read/write mode (Q7 + the motor).
    rw: Rw,
    /// The mode register (bit 1 = async, bit 0 = latched).
    mode: u8,
    /// The data register.
    data: u8,
    /// The status register (bits 0–4 = the mode, bit 5 = active).
    status: u8,
    /// The handshake register (bit 7 = ready, bit 6 = underrun).
    handshake: u8,
    /// The bits read since the last complete byte.  The zeros before the
    /// first 1 leave it at 0, so a byte is complete when bit 7 is set.
    shift: u8,
    /// The pending write byte (a Q6+Q7 write with the motor on), for
    /// the async write shifter.
    write_pending: Option<u8>,
    /// The write shifter's cell counter (every 8 cells it consumes
    /// the pending byte or flags the underrun).
    write_cells: u8,
    /// The byte the write shifter is sending.
    write_shift: Option<u8>,
    /// The write mode has just started, and no byte was loaded yet. If there
    /// is none at the first load, that isn't an underrun (measured on a real
    /// card).
    write_first: bool,
}

impl Default for Iwm {
    fn default() -> Self {
        Self {
            q6: false,
            q7: false,
            rw: Rw::Idle,
            mode: 0,
            data: 0,
            status: 0,
            // MAME starts the handshake at $BF (ready + no underrun).
            handshake: 0xBF,
            shift: 0,
            write_pending: None,
            write_cells: 0,
            write_shift: None,
            write_first: false,
        }
    }
}

impl Iwm {
    /// The length of a bit in clocks: mode bit 4 is for an IWM clocked at
    /// 8 MHz, and bit 3 selects bits of half the length (measured on a real
    /// card).
    fn bit_clocks(&self) -> Ticks {
        let clocks = if self.mode & 0x10 != 0 { 32 } else { 28 };
        if self.mode & 0x08 != 0 {
            clocks / 2
        } else {
            clocks
        }
    }

    /// The clocks from the start of the write mode to the load of the first
    /// byte: 7 of the IWM's CLK, which is half the clock unless mode bit 3 is
    /// set (IWM Specification, rev. 19).
    fn write_start_clocks(&self) -> Ticks {
        if self.mode & 0x08 != 0 { 7 } else { 14 }
    }

    /// One bit cell: `bit` is the read data line.  Returns the byte
    /// the write shifter finished sending in this cell, if any.
    fn cell(&mut self, bit: bool) -> Option<u8> {
        self.shift = (self.shift << 1) | bit as u8;
        if self.shift & 0x80 != 0 {
            self.data = self.shift;
            self.shift = 0;
        } else if self.mode & 0x02 == 0 && (self.shift >= 2 || self.data & 0x80 == 0) {
            // In the sync mode the register shows the bits as they come in.
            // A complete byte stays until two bits of the next one are
            // there (measured on a real card): long enough for the boot
            // ROM's 7-cycle poll, and gone before its 12-cycle re-read.
            self.data = self.shift;
        }

        // The async write shifter (MAME `sync()` MODE_WRITE): it runs
        // only in the write mode and only until the underrun stops it
        // (bit 6 clear — MAME's loop breaks on `!(m_whd & 0x40)`).
        // Every byte time the byte it was sending is out, and it
        // takes the pending write byte and raises the ready flag;
        // with no new byte (the latched mode) it flags the underrun
        // instead, like MAME's `SW_WINDOW_LOAD`, but not at the first
        // load of the write mode.  The non-latched
        // mode underruns straight away, also like MAME (`data_w`
        // never clears bit 7 there).
        let mut sent = None;
        if self.rw == Rw::Write && self.mode & 0x02 != 0 && self.handshake & 0x40 != 0 {
            self.write_cells += 1;
            if self.write_cells >= 8 {
                self.write_cells = 0;
                sent = self.write_shift.take();
                if self.mode & 0x01 != 0 && (self.write_pending.is_some() || self.write_first) {
                    self.write_shift = self.write_pending.take();
                    self.handshake |= 0x80;
                } else {
                    self.handshake &= !0x40;
                }
                self.write_first = false;
            }
        }
        sent
    }

    /// The access side effects for `$C0EC`–`$C0EF` (MAME `control()`):
    /// the Q6/Q7 parity toggle, the read/write mode transitions (Q7
    /// picks the write or read mode with the motor on; the underrun
    /// bit is set only on the transition into the write mode, and the
    /// data register clears on the transition into the read mode), and
    /// the mode/data load on a Q6+Q7 write.
    fn access(&mut self, addr: u16, write: bool, val: u8, motor: bool) {
        let set = addr & 1 != 0;
        match addr & 0x0E {
            0x0C => self.q6 = set,
            0x0E => self.q7 = set,
            _ => {}
        }
        if motor {
            self.status |= 0x20;
            if !self.q7 {
                // Q7 clear: the read mode.  Entering it clears the
                // data register (MAME `m_data = 0x00`), so the last
                // packet byte is not the first thing the next disk
                // read returns.
                if self.rw != Rw::Read {
                    self.rw = Rw::Read;
                    self.data = 0;
                }
            } else if self.rw != Rw::Write {
                // The transition into the write mode sets the
                // underrun bit (MAME `m_whd |= 0x40`); it is NOT
                // re-set on every access, so the probe's underrun
                // wait (`LDA $C0EC / AND #$40 / BNE`) can see it
                // clear.
                self.rw = Rw::Write;
                self.handshake |= 0x40;
                // The first byte loads at the end of the first cell, then
                // one byte per byte time.
                self.write_cells = 7;
                self.write_first = true;
                self.write_shift = None;
            }
        } else if self.rw != Rw::Idle {
            // The motor off idles the IWM and clears the underrun.
            // (The 1-second motor-off delay is still unmodelled.)
            self.rw = Rw::Idle;
            self.status &= !0x20;
            self.handshake &= !0x40;
        }
        if write && self.q6 && self.q7 {
            if motor {
                // The write-data register: queue the byte for the
                // write shifter; the latched mode then clears the
                // ready flag.
                self.data = val;
                self.write_pending = Some(val);
                if self.mode & 0x01 != 0 {
                    self.handshake &= 0x7F;
                }
            } else {
                // The mode register; the status mirrors its low bits.
                self.mode = val;
                self.status = (self.status & 0xE0) | (val & 0x1F);
            }
        }
    }

    /// An even-address read, selected by Q6/Q7.  `sense` is the
    /// drive's sense line (write-protect OR phase 1).
    fn read(&mut self, motor: bool, sense: bool) -> u8 {
        match (self.q6, self.q7) {
            (false, false) => {
                let v = if motor { self.data } else { 0xFF };
                // The async mode holds the byte until read, then
                // clears it.
                if self.mode & 0x02 != 0 {
                    self.data = 0;
                }
                v
            }
            (true, false) => (self.status & 0x7F) | ((sense as u8) << 7),
            (false, true) => self.handshake,
            (true, true) => 0xFF,
        }
    }
}

/// The place on the chain of a slot
fn slot_number(slot: &str) -> Option<usize> {
    DiskII::SLOT_IDS.iter().position(|&id| id == slot)
}

impl BusOps for DiskII {
    fn device(&mut self, slot: &str) -> Option<&mut dyn DeviceOps> {
        let device = self.devices[slot_number(slot)?].as_mut()?;
        // A device on the disk port is a DeviceOps too
        Some(&mut **device)
    }

    fn attach(&mut self, slot: &str, device: MadeDevice) -> Result<()> {
        let place = slot_number(slot).context("No such place on the disk port")?;
        let MadeDevice::Swim(device) = device else {
            bail!("Not a device for the disk port");
        };
        if self.devices[place].is_some() {
            bail!("This place on the disk port already has a device");
        }
        self.put(place, device);
        Ok(())
    }

    fn detach(&mut self, slot: &str) -> Result<()> {
        let place = slot_number(slot).context("No such place on the disk port")?;
        if self.devices[place].take().is_none() {
            bail!("This place on the disk port has no device");
        }
        self.chain_changed();
        Ok(())
    }
}

/// The Disk II controller: the devices on its port, the drive select,
/// the phase latch and the IWM registers.
#[derive(Default, Serialize, Deserialize)]
pub struct DiskII {
    /// The devices on the port, in daisy-chain order.
    devices: [Option<Box<dyn SwimBusDevice>>; 2],
    /// The place on the chain of the device that exchanges bytes on
    /// the SmartPort bus, a UniDisk 3.5, if there is one.  It is first
    /// on the external port: the 5.25" drives are behind it, and it
    /// holds their drive enable off while the SmartPort bus is
    /// enabled.
    smart: Option<usize>,
    /// The places on the chain of the 5.25" drives, drive 1 then drive
    /// 2; `None` is no drive connected (not an empty drive).
    drives: [Option<usize>; 2],
    /// The selected drive (false = drive 1, true = drive 2).
    pub selected: bool,
    /// The phase latch (4 bits), shared by both drives.
    phase: u8,
    /// IWM clocks for which the drive keeps spinning after the motor switch
    /// is off.
    spin_down: Ticks,
    /// The time since the last bit cell, in `BIT_CLOCK_FRACTION`ths of a clock
    acc: Ticks,
    /// The IWM controller.
    iwm: Iwm,
    /// The byte the SmartPort device is sending, and how many of its
    /// bits the IWM is still to get, the high bit first.
    rx_byte: u8,
    rx_bits: u8,
}

impl DiskII {
    /// The ids of the slots of the bus: the places on the chain, counted
    /// from 1
    pub const SLOT_IDS: [&str; 2] = ["1", "2"];

    /// Puts a device at a place on the chain.
    fn put(&mut self, place: usize, mut device: Box<dyn SwimBusDevice>) {
        device.connected(place, IWM_HZ);
        self.devices[place] = Some(device);
        self.chain_changed();
    }

    /// Finds again the SmartPort device and the 5.25" drives on the
    /// chain.  A device with a stream is a 5.25" drive; one with none
    /// exchanges bytes on the SmartPort bus.
    fn chain_changed(&mut self) {
        self.smart = None;
        self.drives = [None; 2];
        for (place, device) in self.devices.iter_mut().enumerate() {
            let Some(device) = device else {
                continue;
            };
            if device.stream().is_none() {
                self.smart.get_or_insert(place);
            } else if let Some(drive) = self.drives.iter_mut().find(|drive| drive.is_none()) {
                *drive = Some(place);
            }
        }
    }

    /// The device at a place on the chain.
    fn drive_at(&mut self, place: Option<usize>) -> Option<&mut dyn SwimBusDevice> {
        let device = self.devices[place?].as_mut()?;
        Some(&mut **device)
    }

    /// Resets the controller. The drives keep their disks, and the
    /// place of their head: rebooting the 65C02 doesn't reach them.
    /// The UniDisk has its own processor and only restarts on a bus
    /// reset; it just sees the phase lines go off.
    pub fn reset(&mut self) {
        self.selected = false;
        self.phase = 0;
        self.spin_down = 0;
        self.acc = 0;
        self.iwm = Iwm::default();
        self.rx_byte = 0;
        self.rx_bits = 0;
        if let Some(unidisk) = self.drive_at(self.smart) {
            unidisk.set_lines(0);
        }
    }

    /// Gives the controller `clocks` clocks of the IWM: runs its bit cells
    /// while it is enabled.
    /// The selected drive's spindle turns with them.  The cells run
    /// with no drive too: the SmartPort send waits on the write
    /// shifter's ready and underrun flags with no time limit, even
    /// when nothing is connected (docs/misc/apple-iie-card.md, section 11.2).
    pub fn tick(&mut self, clocks: Ticks, motor: bool) {
        if motor {
            // Mode bit 2 set: the motor stops immediately.
            self.spin_down = if self.iwm.mode & 0x04 == 0 {
                MOTOR_OFF_DELAY
            } else {
                0
            };
        } else {
            self.spin_down = self.spin_down.saturating_sub(clocks);
        }
        if !self.active(motor) {
            return;
        }
        self.acc += clocks * BIT_CLOCK_FRACTION;
        loop {
            let cell = self.cell_length();
            if self.acc < cell {
                break;
            }
            self.acc -= cell;
            self.cell();
        }
    }

    /// Whether the SmartPort bus is enabled, with a device on it.
    fn smart_bus(&self) -> bool {
        self.smart.is_some() && bus_enabled(self.phase)
    }

    /// The length of a bit cell in `BIT_CLOCK_FRACTION`ths of an IWM clock: a
    /// 5.25" disk that is read delivers its bits at its own rate (a WOZ image's
    /// optimal bit timing), all others come at the IWM's.
    fn cell_length(&mut self) -> Ticks {
        let iwm = self.iwm.bit_clocks() * BIT_CLOCK_FRACTION;
        if self.smart_bus() || self.iwm.rw == Rw::Write {
            return iwm;
        }
        let drive = self.drives[self.selected as usize];
        self.drive_at(drive)
            .and_then(|drive| drive.stream())
            .and_then(|stream| stream.bit_timing_525())
            .map_or(iwm, |t| STANDARD_BIT_CLOCKS * Ticks::from(t))
    }

    /// One bit cell: the read data line goes to the IWM, and a byte
    /// the IWM finished writing goes to the UniDisk.  While the
    /// SmartPort bus is enabled the UniDisk owns the read data line;
    /// otherwise the selected 5.25" drive does.
    fn cell(&mut self) {
        let bus = self.smart_bus();
        let bit = if bus {
            self.smart_bit()
        } else {
            let drive = self.drives[self.selected as usize];
            self.drive_at(drive)
                .and_then(|drive| drive.stream())
                .is_some_and(|stream| stream.next_bit(0))
        };
        let sent = self.iwm.cell(bit);
        if let (Some(byte), true) = (sent, bus)
            && let Some(unidisk) = self.drive_at(self.smart)
        {
            unidisk.write_byte(byte);
        }
    }

    /// The next bit from the device on the SmartPort bus: its bytes go
    /// to the IWM one bit per cell, the high bit first, and 0 while it
    /// sends nothing.  It is asked for its next byte in the cell that
    /// takes the last bit of a byte, so it knows then when it has
    /// sent its last.
    fn smart_bit(&mut self) -> bool {
        if self.rx_bits == 0 {
            self.smart_byte(self.iwm.bit_clocks());
        }
        if self.rx_bits == 0 {
            return false;
        }
        let bit = self.rx_byte & 0x80 != 0;
        self.rx_byte <<= 1;
        self.rx_bits -= 1;
        if self.rx_bits == 0 {
            self.smart_byte(8 * self.iwm.bit_clocks());
        }
        bit
    }

    /// Asks the device on the SmartPort bus for its next byte, `clocks`
    /// after it was last asked.
    fn smart_byte(&mut self, clocks: Ticks) {
        if let Some(byte) = self
            .drive_at(self.smart)
            .and_then(|unidisk| unidisk.read_byte(clocks))
        {
            self.rx_byte = byte;
            self.rx_bits = 8;
        }
    }

    /// Whether the drive is enabled: the motor switch, or the motor-off
    /// delay still running.
    pub fn active(&self, motor: bool) -> bool {
        motor || self.spin_down > 0
    }

    /// A phase-line access (`$C0E0`–`$C0E7`): set or clear phase bit
    /// `p` (shared by both drives).
    pub fn phase_write(&mut self, p: usize, on: bool) {
        self.phase = self.phase & !(1 << p) | ((on as u8) << p);
        let phase = self.phase;
        let drive = self.drives[self.selected as usize];
        if let Some(drive) = self.drive_at(drive) {
            drive.set_lines(phase);
        }
        if let Some(unidisk) = self.drive_at(self.smart) {
            unidisk.set_lines(phase);
        }
    }

    /// Whether phase bit `p` is set.
    pub fn phase_bits(&self, p: usize) -> bool {
        self.phase & (1 << p) != 0
    }

    /// An IWM register access (`$C0EC`–`$C0EF`).
    pub fn iwm_access(&mut self, addr: u16, write: bool, val: u8, motor: bool) {
        let writing = self.iwm.rw == Rw::Write;
        self.iwm.access(addr, write, val, motor);
        if !writing && self.iwm.rw == Rw::Write {
            // The write clock starts with the write mode
            let first_load = self.iwm.bit_clocks() - self.iwm.write_start_clocks();
            self.acc = first_load * BIT_CLOCK_FRACTION;
        }
    }

    /// An even-address IWM read (`$C0EC`/`$C0EE`), selected by Q6/Q7.
    pub fn iwm_read(&mut self, motor: bool) -> u8 {
        // The sense line of the selected 5.25" drive.  With no drive
        // connected the line reads high, as in MAME's iwm.cpp
        // (`!m_floppy`); whether the card pulls it up is not
        // documented.
        // While the SmartPort bus is enabled the UniDisk drives it as
        // /ACK.
        let phase = self.phase;
        let place = if self.smart_bus() {
            self.smart
        } else {
            self.drives[self.selected as usize]
        };
        let sense = self
            .drive_at(place)
            .is_none_or(|device| device.sense(phase));
        self.iwm.read(motor, sense)
    }
}

#[cfg(test)]
use super::unidisk::UniDisk;

#[cfg(test)]
impl DiskII {
    /// A controller with `count` 5.25" drives connected (0 to 2),
    /// behind a UniDisk 3.5 if `unidisk` is set.
    pub fn new(count: usize, unidisk: bool) -> Self {
        let mut disk = Self::default();
        let unidisk = unidisk.then(|| Box::new(UniDisk::new()) as Box<dyn SwimBusDevice>);
        let drives = (0..count).map(|_| Box::new(Drive5::new()) as Box<dyn SwimBusDevice>);
        for (slot, device) in Self::SLOT_IDS.iter().zip(unidisk.into_iter().chain(drives)) {
            disk.attach(slot, MadeDevice::Swim(device)).unwrap();
        }
        disk
    }

    /// A 5.25" drive (0 or 1), if that drive is connected.
    fn drive_525(&mut self, drive: usize) -> Option<&mut dyn SwimBusDevice> {
        self.drive_at(*self.drives.get(drive)?)
    }

    /// The UniDisk 3.5, if one is connected.
    fn unidisk(&mut self) -> Option<&mut dyn SwimBusDevice> {
        self.drive_at(self.smart)
    }

    /// A 5.25" drive that is connected, for the tests that look inside
    /// a drive.
    pub(super) fn drive(&mut self, drive: usize) -> &mut Drive5 {
        self.drive_525(drive).unwrap().as_drive5()
    }

    /// The UniDisk 3.5 that is connected, for the tests that look
    /// inside it.
    pub(super) fn smart_unidisk(&mut self) -> &mut UniDisk {
        self.unidisk().unwrap().as_unidisk()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use snow_floppy::loaders::WozTrack;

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

    /// The drive keeps spinning for about a second after the motor is
    /// switched off (mode bit 2 clear), then stops.
    #[test]
    fn the_motor_off_delay() {
        let img = vec![0u8; TRACKS * 4096];
        let mut disk = DiskII::new(1, false);
        disk.drive(0)
            .stream
            .set_disk_525(DskImage::load(&img, DskOrder::Dos));
        disk.tick(700, true);
        disk.tick(3_500_000, false);
        assert!(disk.active(false));
        let cell = disk.drive(0).stream.track_position;
        disk.tick(700, false);
        assert_ne!(disk.drive(0).stream.track_position, cell, "still spinning");
        disk.tick(5_600_000, false);
        assert!(!disk.active(false));
        let cell = disk.drive(0).stream.track_position;
        disk.tick(700, false);
        assert_eq!(disk.drive(0).stream.track_position, cell, "stopped");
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

    /// The head keeps its angle when it moves to a track of another
    /// length.
    #[test]
    fn the_head_keeps_its_angle_across_tracks() {
        let mut img = DskImage::load(&vec![0u8; TRACKS * 4096], DskOrder::Dos).unwrap();
        img.tracks[1].len = CELLS / 2;
        let mut drive = Drive5::new();
        drive.stream.set_disk_525(Some(img));
        drive.stream.track_position = CELLS / 2;
        // Coil 1, then coil 2: the head moves to quarter-track 2 (no
        // track there), then 4 (track 1)
        drive.set_phase(0x2);
        drive.set_phase(0x4);
        assert_eq!(drive.stream.track, 4);
        assert_eq!(drive.stream.track_position, CELLS / 4);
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
    fn woz_tracks_are_read_under_their_map() {
        let bits = [0xD5, 0xAA, 0x96];
        let img = DskImage::from_woz(&woz(&bits, 32)).unwrap();
        assert_eq!(img.track_at(1).unwrap().len, 20);
        assert!(img.track_at(2).is_none());
        assert_eq!(img.track_at(5).unwrap().len, 24);

        // The turn is the track's length
        let mut drive = Drive5::new();
        drive.stream.set_disk_525(Some(img));
        let turn: Vec<bool> = (0..20).map(|_| drive.stream.next_bit(0)).collect();
        assert_eq!(
            &turn[..8],
            &[true, true, false, true, false, true, false, true]
        );
        assert_eq!(drive.stream.track_position, 0);
    }

    #[test]
    fn a_woz_disk_sets_the_bit_rate() {
        let bits = [0xFF; 3];
        let mut disk = DiskII::new(1, false);
        assert_eq!(disk.cell_length(), 28 * 32);
        disk.drive(0)
            .stream
            .set_disk_525(Some(DskImage::from_woz(&woz(&bits, 31)).unwrap()));
        assert_eq!(disk.cell_length(), 28 * 31);
    }

    /// `STA $C08F,X` reads `$C0EF` one cycle before it writes the byte there.
    /// The read starts the write mode, and the byte is still in time.
    #[test]
    fn the_first_byte_may_come_a_cycle_after_the_write_mode() {
        for phase in 0..STANDARD_BIT_CLOCKS {
            let mut disk = DiskII::new(0, false);
            disk.iwm_access(0xC0ED, false, 0, false);
            disk.iwm_access(0xC0EF, true, 0x07, false);
            disk.tick(phase, true);
            disk.iwm_access(0xC0EF, false, 0, true);
            disk.tick(7, true);
            disk.iwm_access(0xC0EF, true, 0xFF, true);
            disk.tick(7 * STANDARD_BIT_CLOCKS, true);
            disk.iwm_access(0xC0EC, false, 0, true);
            assert_eq!(disk.iwm_read(true) & 0xC0, 0xC0, "phase {phase}");
        }
    }

    /// With `STA $C0EF` alone the byte is out 34 cycles later. After a
    /// `BIT $C0EF` the byte comes too late for the first load, so it goes out
    /// at the second one, and the first is no underrun (measured on a real
    /// card).
    #[test]
    fn the_first_load_of_a_write_is_no_underrun() {
        let mut disk = DiskII::new(0, false);
        disk.iwm_access(0xC0ED, false, 0, false);
        disk.iwm_access(0xC0EF, true, 0x07, false);
        let mut handshake = |early_write_mode: bool, cycles: Ticks| {
            disk.iwm_access(0xC0EC, false, 0, true);
            disk.iwm_access(0xC0EE, false, 0, true);
            disk.iwm_access(0xC0ED, false, 0, true);
            if early_write_mode {
                disk.iwm_access(0xC0EF, false, 0, true);
                disk.tick(4 * 7, true);
            }
            disk.iwm_access(0xC0EF, true, 0xFF, true);
            disk.tick(cycles * 7, true);
            disk.iwm_access(0xC0EC, false, 0, true);
            disk.iwm_read(true) & 0xC0
        };
        assert_eq!(handshake(false, 4), 0xC0);
        assert_eq!(handshake(false, 33), 0xC0);
        assert_eq!(handshake(false, 34), 0x80);
        assert_eq!(handshake(true, 29), 0x40);
        assert_eq!(handshake(true, 30), 0xC0);
        assert_eq!(handshake(true, 53), 0xC0);
    }

    /// The bits of a byte written with no drive, for each clock mode
    #[test]
    fn the_mode_sets_the_length_of_a_bit() {
        for (mode, clocks) in [(0x07, 28), (0x0F, 14), (0x17, 32), (0x1F, 16)] {
            let mut disk = DiskII::new(0, false);
            disk.iwm_access(0xC0ED, false, 0, false);
            disk.iwm_access(0xC0EF, true, mode, false);
            assert_eq!(disk.cell_length(), clocks * BIT_CLOCK_FRACTION);
        }
    }

    #[test]
    fn a_35_woz_is_refused() {
        let bits = [0xFF; 3];
        let mut img = woz(&bits, 16);
        img.disk_type = Woz::DISK_35;
        assert!(DskImage::from_woz(&img).is_err());
    }

    #[test]
    fn the_iwm_streams_the_track() {
        // A 143 360-byte image whose sector 0 = 0..255; spin the drive
        // and read the stream like the Disk II firmware does (LDA
        // $C0EC polling, dedupe repeated register reads).
        let mut img = vec![0u8; TRACKS * 4096];
        for (i, b) in img.iter_mut().take(256).enumerate() {
            *b = i as u8;
        }
        let mut disk = DiskII::new(1, false);
        disk.drive(0)
            .stream
            .set_disk_525(DskImage::load(&img, DskOrder::Dos));
        let mut runs: Vec<(u8, usize)> = Vec::new();
        for _ in 0..(CELLS * 9) / 8 + 16 {
            disk.tick(7, true);
            // The data register is selected with Q6=Q7=0: clear both
            // (the even accesses) before the read.
            disk.iwm_access(0xC0EC, false, 0, true);
            disk.iwm_access(0xC0EE, false, 0, true);
            let v = disk.iwm_read(true);
            if v & 0x80 != 0 {
                match runs.last_mut() {
                    Some((b, n)) if *b == v => *n += 1,
                    _ => runs.push((v, 1)),
                }
            }
        }
        // Incomplete bytes are skipped, so repeated nibbles merge into one
        // run; the sector-0 address field is the run sequence: prologue, the
        // 4-and-4 volume FE, the track and position fields (four AA
        // nibbles — hence a 4x-long run), the checksum and epilogue.
        let values: Vec<u8> = runs.iter().map(|(b, _)| *b).collect();
        let want = [
            0xD5, 0xAA, 0x96, 0xFF, 0xFE, 0xAA, 0xFF, 0xFE, 0xDE, 0xAA, 0xEB,
        ];
        let pos = values
            .windows(want.len())
            .position(|w| w == want.as_slice())
            .expect("the address field run sequence never appeared");
        // The AA run covers the track + position fields: 4 nibbles.
        let (_, n_aa) = runs[pos + 5];
        let (_, n_fe) = runs[pos + 3];
        assert!(
            n_aa >= n_fe * 3 && n_aa <= n_fe * 5,
            "AA run {n_aa} vs FE run {n_fe}"
        );
        // The data prologue follows.
        let want2 = [0xD5, 0xAA, 0xAD];
        assert!(
            values.windows(3).skip(pos).any(|w| w == want2),
            "the data prologue never appeared"
        );
    }

    /// The data register of the sync mode, after each bit
    #[test]
    fn the_data_register_shows_the_bits_as_they_come() {
        let mut iwm = Iwm::default();
        let mut read = |bits: &str| -> Vec<u8> {
            bits.bytes()
                .map(|bit| {
                    iwm.cell(bit == b'1');
                    iwm.data
                })
                .collect()
        };
        assert_eq!(
            read("11010101"),
            [0x01, 0x03, 0x06, 0x0D, 0x1A, 0x35, 0x6A, 0xD5]
        );
        assert_eq!(
            read("10101010"),
            [0xD5, 0x02, 0x05, 0x0A, 0x15, 0x2A, 0x55, 0xAA]
        );
        // The zeros of a self-sync byte before the next byte
        assert_eq!(read("00101")[..4], [0xAA, 0xAA, 0xAA, 0x02]);
    }

    /// The write shifter runs with no drive connected: the SmartPort
    /// send's ready and underrun waits have no time limit.
    #[test]
    fn the_iwm_writes_without_a_drive() {
        let mut disk = DiskII::new(0, false);
        // Mode $07 (latched, async, immediate off) with the motor off.
        disk.iwm_access(0xC0ED, false, 0, false);
        disk.iwm_access(0xC0EF, true, 0x07, false);
        // A byte written with the motor on starts the write mode.
        disk.tick(7, true);
        disk.iwm_access(0xC0EF, true, 0xFF, true);
        // Q6 clear, Q7 set: the handshake register.
        disk.iwm_access(0xC0EC, false, 0, true);
        assert_eq!(disk.iwm_read(true) & 0xC0, 0x40, "the byte is pending");
        disk.tick(56, true);
        assert_eq!(disk.iwm_read(true) & 0xC0, 0xC0, "the byte loaded");
        disk.tick(448, true);
        assert_eq!(disk.iwm_read(true) & 0x40, 0, "the shifter underran");
    }

    /// The sense line of an empty drive follows phase 1; with no drive
    /// connected it reads high whatever the phases.
    #[test]
    fn sense_without_drive() {
        let mut disk = DiskII::new(1, false);
        // Q6 set, Q7 clear: the status register
        disk.iwm_access(0xC0ED, false, 0, false);
        assert_eq!(disk.iwm_read(false) & 0x80, 0, "empty drive");
        disk.phase_write(1, true);
        assert_ne!(disk.iwm_read(false) & 0x80, 0, "empty drive, phase 1");
        disk.phase_write(1, false);

        disk.selected = true;
        assert_ne!(disk.iwm_read(false) & 0x80, 0, "no drive");
        assert!(disk.drive_525(1).is_none());
    }

    #[test]
    fn the_devices_of_the_disk_port_are_reached_by_slot() {
        fn model(disk: &mut DiskII, slot: &str) -> Option<DeviceModel> {
            BusOps::device(disk, slot).map(|device| device.info().model)
        }
        fn drive() -> MadeDevice {
            MadeDevice::Swim(Box::new(Drive5::new()))
        }

        // A UniDisk 3.5, and a 5.25" drive behind it
        let mut disk = DiskII::new(1, true);
        assert_eq!(model(&mut disk, "1"), Some(DeviceModel::UniDisk35));
        assert_eq!(model(&mut disk, "2"), Some(DeviceModel::Apple525Drive));
        assert_eq!(model(&mut disk, "3"), None);
        assert_eq!((disk.smart, disk.drives), (Some(0), [Some(1), None]));

        // A place that is taken is refused, and so is one the port doesn't have
        assert!(disk.attach("2", drive()).is_err());
        assert!(disk.attach("3", drive()).is_err());

        // Without the UniDisk 3.5, the drive behind it is still drive 1
        disk.detach("1").unwrap();
        assert!(disk.detach("1").is_err());
        assert_eq!((disk.smart, disk.drives), (None, [Some(1), None]));

        // A drive put in front of it becomes drive 1
        disk.attach("1", drive()).unwrap();
        assert_eq!((disk.smart, disk.drives), (None, [Some(0), Some(1)]));
    }

    /// A file of its own for a test, removed when the test is done
    pub(in super::super) struct TestFile(pub std::path::PathBuf);

    impl TestFile {
        pub(in super::super) fn new(name: &str, bytes: &[u8]) -> Self {
            let path =
                std::env::temp_dir().join(format!("snow_iie_{}_{}", std::process::id(), name));
            std::fs::write(&path, bytes).unwrap();
            Self(path)
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn a_drive_loads_and_ejects_a_dsk_file() {
        let mut drive = Drive5::new();
        assert!(drive.status().ejected);

        let file = TestFile::new("disk.dsk", &vec![0; TRACKS * 16 * 256]);
        drive.load(&file.0, false).unwrap();
        let status = drive.status();
        assert!(!status.ejected);
        assert!(status.title.ends_with("disk.dsk"));
        assert!(!status.writeback_supported);

        drive.eject();
        assert!(drive.status().ejected);
        assert_eq!(drive.status().title, "");
    }

    #[test]
    fn a_drive_refuses_what_is_not_a_disk() {
        let mut drive = Drive5::new();
        let file = TestFile::new("short.dsk", &[0; 1000]);
        let e = drive.load(&file.0, false).unwrap_err().to_string();
        assert!(e.starts_with("Cannot insert IIe disk"), "{e}");
        assert!(e.ends_with("not a 143 360-byte 16-sector DSK image"), "{e}");

        let e = drive.load(Path::new("/nowhere/none.dsk"), false);
        assert!(e.unwrap_err().to_string().starts_with("Cannot read"));
        assert!(drive.status().ejected);

        // What only a Mac drive does
        assert!(drive.save(&file.0).is_err());
        assert!(drive.set_writeback(true).is_err());
        assert!(drive.set_rpm_adjustment(1).is_err());
        assert!(drive.take_ejected_image().is_none());
    }
}
