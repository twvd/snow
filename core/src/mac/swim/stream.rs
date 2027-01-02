//! The disk under the heads of a floppy drive

use serde::{Deserialize, Serialize};
use snow_floppy::bits525::CELLS;
use snow_floppy::flux::{FluxTicks, NS_PER_TICK};
use snow_floppy::{Floppy, Floppy525BitData, FloppyBitData, TrackLength, TrackType};

use super::WeakBitRng;
use crate::devices::floppy_manager::FloppyDisk;
use crate::tickable::Ticks;

/// Flux ticks per second
pub(super) const FLUX_TICK_RATE: i64 = 1_000_000_000 / NS_PER_TICK as i64;

fn flux_tick_rate() -> i64 {
    FLUX_TICK_RATE
}

/// The disk of a stream
// A Mac disk image is much the larger of the two. It stays in line: a Box would add a pointer
// to follow for each bit the Mac's controller reads.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize)]
enum Disk {
    /// The disk in a Mac drive, if it has one
    Mac(Option<FloppyDisk<FloppyBitData>>),
    /// The disk in a 5.25" drive of an Apple IIe Card, if it has one. It isn't in save
    /// states: the frontend inserts it again.
    Apple525 {
        #[serde(skip)]
        disk: Option<FloppyDisk<Floppy525BitData>>,
    },
}

/// A track of 90,000 cells or more is MFM, a shorter one is GCR. A turn of a GCR track is 49,760
/// to 74,640 cells, of a 720K MFM track 100,000.
const MFM_TRACK_CELLS: usize = 90_000;

/// The cells in a row without a flux transition that a drive reads as they are. From the next one
/// on, it picks up noise (see `FloppyStream::read_cell()`). Valid data has at most 2 in GCR and 3
/// in MFM.
const MAX_EMPTY_CELLS: usize = 4;

/// The length of the pulse a drive puts out on RD at each flux transition, in ns: 400 to 800 ns
/// (400K drive spec 699-0285-A, 3.4.6, T4). A real Macintosh SE's drive gives about 400 ns.
const RD_PULSE_NS: Ticks = 400;

/// A write that goes on cell after cell
struct WriteRun {
    head: usize,
    track: usize,
    /// The cells of a turn in the mode it writes in
    turn_cells: usize,
    /// The cell it started at
    start: usize,
    /// The cell it wrote last
    last: usize,
    /// The cells it wrote
    cells: usize,
}

/// Where the disk is in its turn under a head (see `FloppyStream::turn_angle()`)
#[derive(Clone, Copy)]
struct Angle {
    /// The turn of the track's turns it is in, on a flux track that holds several
    turn: u128,
    /// The time from the start of that turn
    passed: u128,
    /// The time of a turn, in the unit of `passed`
    length: u128,
}

/// Where a head is on its track, while the other head reads
#[derive(Serialize, Deserialize, Default, Clone, Copy)]
struct HeadPlace {
    position: usize,
    position_bits: usize,
    flux_ticks: FluxTicks,
    flux_left: i64,
    /// The ticks the disk turned since the head was left
    ticks: Ticks,
}

/// The disk under the heads of a floppy drive, which the controller reads and writes bit by bit.
///
/// This is a struct with ordinary methods, and not a trait, on purpose. The controller reads
/// the bits of a disk one by one for as long as the drive turns: a method of this struct is a
/// direct call, which the compiler can inline.
///
/// The fields are for the drive the stream belongs to, which moves the head and changes the
/// disk. The controller only calls the methods.
#[derive(Serialize, Deserialize)]
pub struct FloppyStream {
    /// The disk in the drive
    disk: Disk,

    /// The track under the heads: a track of a Mac disk, a quarter-track of a 5.25" disk
    pub(crate) track: usize,

    /// The position on the track: a bit of a bitstream track, a transition of a flux track
    pub(crate) track_position: usize,

    /// The bits of the bitstream track that `track_position` counts in, 0 before the first
    #[serde(default)]
    pub(crate) position_bits: usize,

    /// The head `track_position` is for
    #[serde(default)]
    selected_head: usize,

    /// The place of the other head, which the disk turns under as well
    #[serde(default)]
    other_place: HeadPlace,

    /// Amount of ticks a physical bit is under the drive head on a track of the nominal
    /// length, rounded up
    pub(super) ticks_per_bit: Ticks,

    /// On a drive that formats a double-density disk in either mode, GCR or MFM (the
    /// SuperDrive), the cells of a turn of the track under the heads in its current mode. 0 on
    /// another drive, or with another disk.
    pub(super) turn_cells: usize,

    /// The write going on: where it started and how many cells it wrote
    #[serde(skip)]
    write_run: Option<WriteRun>,

    /// The turns of the disk in a minute, 0 when it doesn't turn
    pub(super) rpm: Ticks,

    /// The ticks of a minute
    pub(super) minute_ticks: Ticks,

    /// The disk spins under the heads: the controller reads and writes it only then
    pub(super) spinning: bool,

    /// The drive is not ready (e.g. stepping, spindle motor changing speed): its heads read
    /// garbage
    pub(super) not_ready: bool,

    /// The drive has two heads
    double_sided: bool,

    /// Amount of flux ticks for current transition (for flux tracks)
    pub(super) flux_ticks: FluxTicks,

    /// Time left to the current transition (for flux tracks), in a unit that both clocks
    /// count whole: a tick of the controller is `FLUX_TICK_RATE` of it, and a flux tick
    /// `tick_rate`. The disk turns `flux_step` of it in a tick.
    pub(super) flux_left: i64,

    /// Ticks of the controller per second
    pub(super) tick_rate: Ticks,

    /// How far a flux track turns in a tick of the controller, in the unit of `flux_left`:
    /// `FLUX_TICK_RATE` when the disk turns at the speed the track was recorded at, 0 when it
    /// doesn't turn
    #[serde(default = "flux_tick_rate")]
    pub(super) flux_step: i64,

    /// How far the cell under the heads has turned, in the unit of the controller's disk phase
    /// (ticks times the cell rate), as the controller last ran (bitstream tracks)
    #[serde(default)]
    pub(super) cell_phase: Ticks,

    /// Cells in a row without a flux transition, as they came off the disk
    empty_cells: usize,

    /// The noise drawn ahead for the cell turning under the head, on a bitstream track: RD
    /// shows it before the controller reads it
    #[serde(default)]
    next_noise: Option<bool>,

    /// Noise source for garbage read while the drive is not ready, and for weak bits
    weak_bit_rng: WeakBitRng,
}

impl FloppyStream {
    /// The stream of a Mac drive, with no disk
    pub(super) fn new(double_sided: bool) -> Self {
        Self::with_disk(Disk::Mac(None), 4, double_sided)
    }

    /// The stream of a 5.25" drive, with no disk. It always says it spins: the Disk II
    /// controller of the Apple IIe Card runs the motor itself, and doesn't read `spinning`.
    pub(crate) fn new_525() -> Self {
        let mut stream = Self::with_disk(Disk::Apple525 { disk: None }, 0, false);
        stream.spinning = true;
        stream
    }

    fn with_disk(disk: Disk, track: usize, double_sided: bool) -> Self {
        Self {
            disk,
            track,
            track_position: 0,
            position_bits: 0,
            selected_head: 0,
            other_place: HeadPlace::default(),
            ticks_per_bit: Ticks::MAX,
            turn_cells: 0,
            write_run: None,
            rpm: 0,
            minute_ticks: 0,
            spinning: false,
            not_ready: false,
            double_sided,
            flux_ticks: 0,
            flux_left: 0,
            tick_rate: FLUX_TICK_RATE as Ticks,
            flux_step: FLUX_TICK_RATE,
            cell_phase: 0,
            empty_cells: 0,
            next_noise: None,
            weak_bit_rng: WeakBitRng::default(),
        }
    }

    /// Gets the disk of a Mac drive, if it has one
    pub(super) fn disk(&self) -> Option<&FloppyDisk<FloppyBitData>> {
        match &self.disk {
            Disk::Mac(disk) => disk.as_ref(),
            Disk::Apple525 { .. } => unreachable!("Not the stream of a Mac drive"),
        }
    }

    /// Gets the disk of a Mac drive, if it has one, to change it
    pub(super) fn disk_mut(&mut self) -> Option<&mut FloppyDisk<FloppyBitData>> {
        match &mut self.disk {
            Disk::Mac(disk) => disk.as_mut(),
            Disk::Apple525 { .. } => unreachable!("Not the stream of a Mac drive"),
        }
    }

    /// Gets the bits of the disk of a Mac drive, if it has one
    pub(super) fn floppy(&self) -> Option<&FloppyBitData> {
        self.disk().map(|disk| &disk.data)
    }

    /// Puts a disk in a Mac drive, or takes it out with `None`. Returns the disk it held.
    pub(super) fn set_disk(
        &mut self,
        disk: Option<FloppyDisk<FloppyBitData>>,
    ) -> Option<FloppyDisk<FloppyBitData>> {
        match &mut self.disk {
            Disk::Mac(held) => std::mem::replace(held, disk),
            Disk::Apple525 { .. } => unreachable!("Not the stream of a Mac drive"),
        }
    }

    /// Gets the disk of a 5.25" drive, if it has one
    pub(crate) fn disk_525(&self) -> Option<&FloppyDisk<Floppy525BitData>> {
        match &self.disk {
            Disk::Apple525 { disk } => disk.as_ref(),
            Disk::Mac(_) => None,
        }
    }

    /// Gets the disk of a 5.25" drive, if it has one, to change it
    pub(crate) fn disk_525_mut(&mut self) -> Option<&mut FloppyDisk<Floppy525BitData>> {
        match &mut self.disk {
            Disk::Apple525 { disk } => disk.as_mut(),
            Disk::Mac(_) => None,
        }
    }

    /// Puts a disk in a 5.25" drive, or takes it out with `None`. Returns the disk it held.
    pub(crate) fn set_disk_525(
        &mut self,
        disk: Option<FloppyDisk<Floppy525BitData>>,
    ) -> Option<FloppyDisk<Floppy525BitData>> {
        match &mut self.disk {
            Disk::Apple525 { disk: held } => std::mem::replace(held, disk),
            Disk::Mac(_) => unreachable!("Not the stream of a 5.25\" drive"),
        }
    }

    /// Gets the amount of cells in one turn of the track under the head of a 5.25" drive
    pub(crate) fn track_len_525(&self) -> usize {
        self.disk_525()
            .map_or(CELLS, |disk| disk.data.track_len(self.track))
    }

    /// Gets the time a bit of a 5.25" disk is under the head, in units of 125 ns
    pub fn bit_timing_525(&self) -> Option<u8> {
        self.disk_525().map(|disk| disk.data.bit_timing())
    }

    /// Seeds the noise source, for runs that must repeat. `None` reverts to non-deterministic
    /// randomness.
    pub(super) fn seed_weak_bits(&self, seed: Option<u64>) {
        self.weak_bit_rng.seed(seed);
    }

    /// Gets the amount of ticks a physical bit is under the drive head
    #[inline]
    pub fn ticks_per_bit(&self) -> Ticks {
        self.ticks_per_bit
    }

    /// Gets the bits of the bitstream track under `head`, None on a flux track, with no disk, or
    /// on a 5.25" disk
    pub fn track_bits(&self, head: usize) -> Option<usize> {
        let Disk::Mac(Some(disk)) = &self.disk else {
            return None;
        };
        match disk.data.get_track_length(head, self.track) {
            TrackLength::Bits(bits) => Some(bits),
            TrackLength::Transitions(_) => None,
        }
    }

    /// How far the disk turns in a tick, in units of a cell / `minute_ticks`: a turn holds
    /// the track's bits, so a cell lasts minute_ticks / (rpm x bits) ticks. 0 when the disk
    /// doesn't turn.
    #[inline]
    pub fn cell_rate(&self, head: usize) -> Ticks {
        if self.rpm == 0 {
            return 0;
        }
        self.track_bits(head)
            .map_or(0, |bits| self.rpm * bits as Ticks)
    }

    /// Gets the head that reads and writes, from the level of the SEL line. Every disk has two
    /// sides, a 400K one too: only the drive can lack the upper head.
    #[inline]
    pub fn head(&self, sel: bool) -> usize {
        if self.double_sided && sel { 1 } else { 0 }
    }

    /// Gets the head that `track_position` is for
    pub(super) fn selected_head(&self) -> usize {
        self.selected_head
    }

    /// Makes `head` the one that reads and writes for the next `ticks`. Both heads are on
    /// the disk, which turns under the one left as well (800K drive ERS 669-0452-A, 3.2.4.5:
    /// SEL chooses the side that RDDATA comes from). Bitstream tracks on both sides share one
    /// position, kept at the same place in the turn (see `keep_angle()`). A flux track counts
    /// its transitions instead: with one on either side, each head keeps its own place, and
    /// the one left moves on by the ticks that passed when it is selected again.
    pub(super) fn select_head(&mut self, head: usize, ticks: Ticks) {
        if head != self.selected_head {
            let left = HeadPlace {
                position: self.track_position,
                position_bits: self.position_bits,
                flux_ticks: self.flux_ticks,
                flux_left: self.flux_left,
                ticks: 0,
            };
            self.selected_head = head;
            if self.track_type(0) == TrackType::Bitstream
                && self.track_type(1) == TrackType::Bitstream
            {
                self.other_place = left;
            } else {
                let place = std::mem::replace(&mut self.other_place, left);
                self.track_position = place.position;
                self.position_bits = place.position_bits;
                self.flux_ticks = place.flux_ticks;
                self.flux_left = place.flux_left;
                self.turn_unread(head, place.ticks);
            }
        }
        self.other_place.ticks += ticks;
    }

    /// Moves the place of `head` on by `ticks` of the disk turning, with nothing read
    fn turn_unread(&mut self, head: usize, ticks: Ticks) {
        let Disk::Mac(Some(disk)) = &self.disk else {
            return;
        };
        match disk.data.get_track_length(head, self.track) {
            TrackLength::Bits(0) => (),
            TrackLength::Bits(tracklen) => {
                self.keep_angle(tracklen);
                let rate = u128::from(self.cell_rate(head));
                if let Some(cells) =
                    (u128::from(ticks) * rate).checked_div(self.minute_ticks.into())
                {
                    let cells = (cells % tracklen as u128) as usize;
                    self.track_position = (self.track_position + cells) % tracklen;
                }
            }
            TrackLength::Transitions(0) => (),
            TrackLength::Transitions(count) => {
                let mut time = i128::from(ticks) * i128::from(self.flux_step);
                // Whole passes over the track bring the head back where it was: after more than
                // about two turns, the time is taken modulo the track's
                if self.rpm != 0 && ticks > 2 * self.minute_ticks / self.rpm {
                    let total: i128 = (0..count)
                        .map(|n| i128::from(disk.data.get_track_transition(head, self.track, n)))
                        .sum();
                    if let Some(rest) = time.checked_rem(total * i128::from(self.tick_rate)) {
                        time = rest;
                    }
                }
                self.flux_left -= time as i64;
                while self.flux_left <= 0 {
                    self.next_transition(head);
                }
            }
        }
    }

    /// Moves the heads to `track`. The disk stays where it is in its turn: each head is put at
    /// the same fraction of the new track's turn, in time. A flux track's turn is the sum of
    /// its intervals, over the turns it holds; a bitstream track's turn holds its bits at equal
    /// lengths.
    pub(super) fn step_to(&mut self, track: usize) {
        let head = self.selected_head;
        let mut place = HeadPlace {
            position: self.track_position,
            position_bits: self.position_bits,
            flux_ticks: self.flux_ticks,
            flux_left: self.flux_left,
            ticks: 0,
        };
        let mut other = self.other_place;
        let angle = self.turn_angle(head, &place);
        let other_angle = self.turn_angle(head ^ 1, &other);

        self.track = track;
        place.flux_ticks = 0;
        place.flux_left = 0;
        if let Some(angle) = angle {
            self.put_at_angle(head, angle, &mut place);
        }
        if let Some(angle) = other_angle {
            self.put_at_angle(head ^ 1, angle, &mut other);
        }
        self.track_position = place.position;
        self.position_bits = place.position_bits;
        self.flux_ticks = place.flux_ticks;
        self.flux_left = place.flux_left;
        self.other_place = other;
    }

    /// Where `place` is in the turn of the track under `head`. None with no disk, or on a track
    /// with nothing on it.
    ///
    /// A flux track can hold several turns, one after another: each is taken as the time of
    /// all of them over their count. They differ by the speed of the drive that captured them,
    /// a fraction of a percent.
    fn turn_angle(&self, head: usize, place: &HeadPlace) -> Option<Angle> {
        let Disk::Mac(Some(disk)) = &self.disk else {
            return None;
        };
        match disk.data.get_track_length(head, self.track) {
            TrackLength::Bits(0) if place.position_bits == 0 => None,
            TrackLength::Bits(bits) => {
                let bits = if place.position_bits != 0 {
                    place.position_bits
                } else {
                    bits
                };
                Some(Angle {
                    turn: 0,
                    passed: (place.position % bits) as u128,
                    length: bits as u128,
                })
            }
            TrackLength::Transitions(0) => None,
            TrackLength::Transitions(count) => {
                // In the unit of flux_left: up to the transition ahead, less the time left to it
                let tick_rate = self.tick_rate as u128;
                let ahead = place.position % count;
                let mut total = 0;
                let mut passed = 0;
                for n in 0..count {
                    total += disk.data.get_track_transition(head, self.track, n).max(0) as u128;
                    if n == ahead {
                        passed = total;
                    }
                }
                let passed = (passed * tick_rate).saturating_sub(place.flux_left.max(0) as u128);
                let turns = disk.data.get_flux_turns(head, self.track) as u128;
                let length = (total * tick_rate / turns).max(1);
                let turn = (passed / length).min(turns - 1);
                Some(Angle {
                    turn,
                    passed: passed - turn * length,
                    length,
                })
            }
        }
    }

    /// Puts `place` at `angle` (see `turn_angle()`) in the turn of the track under `head`
    /// A flux track that holds several turns takes it to the turn of the same number, counted
    /// round its turns.
    fn put_at_angle(&self, head: usize, angle: Angle, place: &mut HeadPlace) {
        let Disk::Mac(Some(disk)) = &self.disk else {
            return;
        };
        match disk.data.get_track_length(head, self.track) {
            TrackLength::Bits(bits) => {
                place.position = (angle.passed * bits as u128 / angle.length) as usize;
                place.position_bits = bits;
            }
            TrackLength::Transitions(0) => (),
            TrackLength::Transitions(count) => {
                let tick_rate = self.tick_rate as u128;
                let interval = |n| disk.data.get_track_transition(head, self.track, n);
                let total: u128 = (0..count).map(|n| interval(n).max(0) as u128).sum();
                let turns = disk.data.get_flux_turns(head, self.track) as u128;
                let length = (total * tick_rate / turns).max(1);
                let target = angle.turn % turns * length + angle.passed * length / angle.length;
                let mut time = 0;
                for n in 0..count {
                    time += interval(n).max(0) as u128 * tick_rate;
                    if time > target || n == count - 1 {
                        place.position = n;
                        place.flux_ticks = interval(n);
                        place.flux_left = (time.saturating_sub(target)) as i64;
                        return;
                    }
                }
            }
        }
    }

    /// Puts both heads at the start of the track, as when the motor starts
    pub(super) fn rewind(&mut self) {
        self.track_position = 0;
        self.other_place = HeadPlace::default();
    }

    /// On a bitstream track of `tracklen` bits: when `track_position` counts in the bits of
    /// another track or head, of another length, takes it to the same place in the turn
    fn keep_angle(&mut self, tracklen: usize) {
        if tracklen != self.position_bits {
            if let Some(position) = (self.track_position * tracklen).checked_div(self.position_bits)
            {
                self.track_position = position;
            }
            self.position_bits = tracklen;
        }
    }

    /// Gets the track under the heads
    pub fn track(&self) -> usize {
        self.track
    }

    /// Gets the type of the track under a head
    #[inline]
    pub fn track_type(&self, head: usize) -> TrackType {
        match &self.disk {
            Disk::Mac(Some(disk)) => disk.data.get_track_type(head, self.track),
            Disk::Mac(None) | Disk::Apple525 { .. } => TrackType::Bitstream,
        }
    }

    /// Gets a bit of noise, as a head reads when there is nothing to read
    #[inline]
    pub fn weak_bit(&self) -> bool {
        self.weak_bit_rng.random_bool()
    }

    /// Gets the physical disk bit currently under a head
    pub(crate) fn head_bit(&self, head: usize) -> bool {
        let floppy = match &self.disk {
            Disk::Mac(Some(disk)) => &disk.data,
            Disk::Mac(None) => return false,
            // No bit with no disk, or no track there
            Disk::Apple525 { disk } => {
                return disk
                    .as_ref()
                    .is_some_and(|disk| disk.data.bit(self.track, self.track_position));
            }
        };
        match floppy.get_track_type(head, self.track) {
            TrackType::Bitstream => {
                let TrackLength::Bits(tracklen) = floppy.get_track_length(head, self.track) else {
                    unreachable!()
                };
                // Extra modulus here because RDDATAx can be read while the controller is currently
                // has the other side selected or we just changed tracks.
                floppy.get_track_bit(head, self.track, self.track_position % tracklen)
            }
            // No cells: a flux track has no bit under the head
            TrackType::Flux => false,
        }
    }

    /// Whether the drive puts out a read data pulse on RD: for RD_PULSE_NS from each
    /// transition. On a bitstream track, a 1 has its transition in the middle of its cell.
    pub(crate) fn rd_pulse(&self, head: usize) -> bool {
        let Some(floppy) = self.floppy() else {
            return self.head_bit(head);
        };
        match floppy.get_track_length(head, self.track) {
            TrackLength::Bits(tracklen) => {
                // The cell turning under the head follows the last one read. Past the cells a
                // drive reads as they are, it puts out noise there, which the controller reads
                // too (see `read_cell()`).
                let rate = self.cell_rate(head);
                let middle = self.minute_ticks / 2;
                let pulse = rate * self.tick_rate * RD_PULSE_NS / 1_000_000_000;
                (middle..middle + pulse).contains(&self.cell_phase)
                    && (self.next_noise == Some(true)
                        || floppy.get_track_bit(
                            head,
                            self.track,
                            (self.track_position + 1) % tracklen,
                        ))
            }
            TrackLength::Transitions(0) => false,
            TrackLength::Transitions(_) => {
                // The time since the last transition, in the unit of flux_left
                let tick_rate = self.tick_rate as i64;
                let since = i64::from(self.flux_ticks) * tick_rate - self.flux_left;
                since < tick_rate * self.flux_step * RD_PULSE_NS as i64 / 1_000_000_000
            }
        }
    }

    /// Advances to the next bit on the track (bitstream tracks)
    #[inline]
    pub fn next_bit(&mut self, head: usize) -> bool {
        let floppy = match &self.disk {
            Disk::Mac(Some(disk)) => &disk.data,
            // Nothing turns under the heads
            Disk::Mac(None) => return false,
            // A 5.25" drive gives the bit the head leaves
            Disk::Apple525 { .. } => {
                let bit = self.head_bit(head);
                self.track_position += 1;
                if self.track_position >= self.track_len_525() {
                    self.track_position = 0;
                }
                return bit;
            }
        };
        let TrackLength::Bits(tracklen) = floppy.get_track_length(head, self.track) else {
            unreachable!()
        };
        self.keep_angle(tracklen);
        self.track_position = (self.track_position + 1) % tracklen;

        // Garbage if drive is not yet ready
        let bit = if self.not_ready {
            self.weak_bit()
        } else {
            self.head_bit(head)
        };
        let bit = self.read_cell(bit);

        // Draws the noise of the next cell now if it has no transition either, for RD
        let next = (self.track_position + 1) % tracklen;
        if self.empty_cells >= MAX_EMPTY_CELLS
            && self
                .floppy()
                .is_some_and(|floppy| !floppy.get_track_bit(head, self.track, next))
        {
            self.next_noise = Some(self.weak_bit());
        }
        bit
    }

    /// Passes a cell that comes off a Mac disk through the read amplifier of the drive. Returns
    /// the bit the controller gets.
    ///
    /// Valid sequences are 1, 01 and 001 in GCR, and up to 0001 in MFM. With no flux transitions
    /// for longer, the automatic gain control of the drive makes it pick up noise, and give
    /// transitions at random intervals. This is sometimes called 'weak bits'. Some copy
    /// protection schemes rely on it. A track that was never written reads as noise this way.
    #[inline]
    pub fn read_cell(&mut self, bit: bool) -> bool {
        if bit {
            self.empty_cells = 0;
            return true;
        }
        self.empty_cells += 1;
        let noise = self.next_noise.take();
        self.empty_cells > MAX_EMPTY_CELLS && noise.unwrap_or_else(|| self.weak_bit())
    }

    /// Gets the bits of the bitstream track under `head`
    fn read_track(&self, head: usize) -> Vec<bool> {
        let Disk::Mac(Some(disk)) = &self.disk else {
            return Vec::new();
        };
        let TrackLength::Bits(len) = disk.data.get_track_length(head, self.track) else {
            return Vec::new();
        };
        (0..len)
            .map(|position| disk.data.get_track_bit(head, self.track, position))
            .collect()
    }

    /// Gets whether a write records on the disk: there is one, and it isn't write-protected
    fn records_writes(&self) -> bool {
        matches!(&self.disk, Disk::Mac(Some(disk)) if !disk.write_protected)
    }

    /// Replaces the track under `head` with `bits`, a write of a turn that started after bit
    /// `start`. The write keeps its place in the turn, and the head stays on its last bit.
    /// Nothing is recorded on a write-protected disk.
    pub fn replace_track(&mut self, head: usize, start: usize, bits: &[bool]) {
        let Some(old_len) = self.track_bits(head) else {
            return;
        };
        if !self.records_writes() {
            return;
        }
        let first = (start + 1) % old_len * bits.len() / old_len;
        let mut track = bits.to_vec();
        track.rotate_right(first);
        self.put_track(head, &track);
        self.track_position = (first + bits.len() - 1) % bits.len();
        self.position_bits = bits.len();
    }

    /// Puts `bits`, a write that started after bit `start`, in place of the bits that
    /// turned under `head` since then. The track's length changes by the difference, and
    /// the head stays on the last bit written. Nothing is recorded on a write-protected disk.
    pub fn splice_track(&mut self, head: usize, start: usize, bits: &[bool]) {
        if !self.records_writes() {
            return;
        }
        let mut track = self.read_track(head);
        let len = track.len();
        if len == 0 || bits.is_empty() {
            return;
        }
        let first = (start + 1) % len;
        let passed = (self.track_position + len - start) % len;
        track.rotate_left(first);
        track.splice(..passed, bits.iter().copied());
        let first = first.min(track.len() - 1);
        track.rotate_right(first);
        self.put_track(head, &track);
        self.track_position = (first + bits.len() - 1) % track.len();
        self.position_bits = track.len();
    }

    fn put_track(&mut self, head: usize, bits: &[bool]) {
        if let Disk::Mac(Some(disk)) = &mut self.disk {
            disk.data.replace_track_bits(head, self.track, bits);
            disk.dirty = true;
            disk.written = true;
        }
    }

    /// Writes a bit to the current track position. Nothing is recorded on a write-protected
    /// disk. A 5.25" drive doesn't write.
    #[inline]
    pub fn write_bit(&mut self, head: usize, bit: bool) {
        if self.turn_cells != 0 {
            self.reformat(head);
        }
        if let Disk::Mac(Some(disk)) = &mut self.disk
            && !disk.write_protected
        {
            disk.data
                .set_track_bit(head, self.track, self.track_position, bit);
            disk.dirty = true;
            disk.written = true;
        }
    }

    /// Follows a write on a drive that formats in either mode. A write of a whole turn over a
    /// track of the other mode reformats it: the track takes the length of a turn in this mode.
    /// A write of a whole GCR turn over an MFM track cuts the track to that turn. A write in
    /// MFM mode that comes back round to its start over a GCR track gets the missing cells
    /// there, to go on to a whole MFM turn. A write-protected disk isn't changed.
    fn reformat(&mut self, head: usize) {
        let Disk::Mac(Some(disk)) = &mut self.disk else {
            return;
        };
        if disk.write_protected {
            return;
        }
        let floppy = &mut disk.data;
        let TrackLength::Bits(len @ 1..) = floppy.get_track_length(head, self.track) else {
            return;
        };
        let position = self.track_position;
        let run = match &mut self.write_run {
            Some(run)
                if run.head == head
                    && run.track == self.track
                    && run.turn_cells == self.turn_cells
                    && position == (run.last + 1) % len =>
            {
                run
            }
            run => run.insert(WriteRun {
                head,
                track: self.track,
                turn_cells: self.turn_cells,
                start: position,
                last: position,
                cells: 0,
            }),
        };
        run.last = position;
        run.cells += 1;

        let mfm_mode = self.turn_cells >= MFM_TRACK_CELLS;
        let mfm_track = len >= MFM_TRACK_CELLS;
        let whole_turn = if mfm_mode { len } else { self.turn_cells };
        if mfm_mode == mfm_track || run.cells <= whole_turn {
            return;
        }
        // The write comes back to its first cell: everything after it is the turn just written
        let start = run.start;
        let old: Vec<bool> = (0..len)
            .map(|i| floppy.get_track_bit(head, self.track, i))
            .collect();
        let cells: Vec<bool> = if mfm_mode {
            let mut cells = old[..start].to_vec();
            cells.resize(start + self.turn_cells - len, false);
            cells.extend_from_slice(&old[start..]);
            cells
        } else {
            (0..self.turn_cells)
                .map(|i| old[(start + i) % len])
                .collect()
        };
        floppy.set_actual_track_length(head, self.track, cells.len());
        for (i, &cell) in cells.iter().enumerate() {
            floppy.set_track_bit(head, self.track, i, cell);
        }
        self.position_bits = cells.len();
        if !mfm_mode {
            self.track_position = 0;
            run.start = 0;
        }
        run.last = self.track_position;
    }

    /// Gets the amount of ticks to the next flux transition, which is at least one tick away
    /// (flux tracks)
    #[inline]
    pub fn ticks_to_transition(&self) -> Ticks {
        if self.flux_step == 0 {
            return Ticks::MAX;
        }
        (self.flux_left.max(1) as u64).div_ceil(self.flux_step as u64) as Ticks
    }

    /// Advances towards the next flux transition. Returns true when it passes under the head.
    #[inline]
    pub fn advance_flux(&mut self, ticks: Ticks) -> bool {
        self.flux_left -= ticks as i64 * self.flux_step;
        self.flux_left <= 0
    }

    /// Counts the edges of a clock `fclks_per_clk` times slower than the controller's in a
    /// `time` that starts `phase` after an edge. Leaves in `phase` the time from the last edge
    /// counted to the end. `time` and `phase` are in the unit of `flux_left`.
    pub fn count_clk_edges(&self, time: i64, fclks_per_clk: Ticks, phase: &mut i64) -> FluxTicks {
        let clk = (self.flux_step * fclks_per_clk as i64).max(1);
        let time = *phase + time;
        *phase = time % clk;
        (time / clk).try_into().unwrap_or(FluxTicks::MAX)
    }

    /// Measures the time from the last flux transition to the current one, in the unit of
    /// `flux_left`
    #[inline]
    pub fn measure_interval(&self) -> i64 {
        i64::from(self.flux_ticks) * self.tick_rate as i64
    }

    /// Measures the time from `ticks` of the controller before its last tick to the flux
    /// transition that passed in that tick, in the unit of `flux_left`
    pub fn measure_since(&self, ticks: Ticks) -> i64 {
        ticks as i64 * self.flux_step + self.flux_left
    }

    /// Advances to the next flux transition on the track (flux tracks)
    pub fn next_transition(&mut self, head: usize) {
        let Some(floppy) = self.floppy() else {
            return;
        };
        let TrackLength::Transitions(tlen) = floppy.get_track_length(head, self.track) else {
            unreachable!()
        };
        let position = (self.track_position + 1) % tlen;
        self.flux_ticks = floppy.get_track_transition(head, self.track, position);
        self.track_position = position;
        // The time past the last transition counts towards this one
        self.flux_left += i64::from(self.flux_ticks) * self.tick_rate as i64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clk_edges_follow_the_phase_of_the_clock() {
        // A controller clock of 7.8336 MHz: a flux tick of 125 ns is 0.9792 of its periods
        let mut stream = FloppyStream::new(true);
        stream.tick_rate = 7_833_600;
        let mut phase = 0;
        let counts: Vec<FluxTicks> = (0..1000)
            .map(|_| stream.count_clk_edges(48 * 7_833_600, 1, &mut phase))
            .collect();

        // 47.0016 periods each: mostly 47, and 48 when the edges add up
        assert!(counts.iter().all(|&count| count == 47 || count == 48));
        let total: i64 = counts.iter().map(|&count| i64::from(count)).sum();
        assert_eq!(total, 1000 * 48 * 7_833_600 / 8_000_000);
        assert_eq!(counts.iter().filter(|&&count| count == 48).count(), 1);
    }
}
