//! The DSP3210 of the Quadra 840AV, as the PSC hosts it
//!
//! The DSP runs at 66.67 MHz, an instruction every 4 clocks, in processor mode: the Mac's RAM
//! is its external memory from 0, its on-chip window is at $50030000, and the Mac's I/O from
//! $50800000 is at $F0000000. DSPRESET in the PSC's DSPOVERRUN register holds it in reset. Each
//! sound frame gives it a pulse on IR1; a frame whose pulse it hasn't taken yet is an overrun.
//! A change of its BIO0 pin rings the host on level 5. BIO3 is high when a GeoPort adapter is on
//! the modem port.
//!
//! Of its peripherals, the timer and the BIO pins are here, as the on-chip MMIO words. The
//! serial I/O and its DMA have their registers, but nothing moves: on the 840AV nothing is
//! connected to the serial pins (sound comes and goes through the PSC's buffers in RAM, the
//! GeoPort through the SCC and the PSC's DMA), so no serial clock ever shifts a bit. The output
//! buffer reads empty, the input buffer never fills, and the DMA counters stay where they are
//! set.
//!
//! The DSP runs on a thread of its own, a slice of its time at a time, while the 68040 runs on:
//! the two meet only through the RAM, the frame pulse and the doorbell, and the DSP's few
//! accesses to the host's I/O are handed to the machine's thread. A slice's results reach the
//! machine when the next slice starts, a slice later than the DSP's time, as the two chips of
//! the real machine run side by side too.

use std::sync::{Arc, Mutex, MutexGuard};

use crossbeam_channel::{Receiver, Sender};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::dsp3210::{CHIP_BASE, Dsp3210, DspHost, Step, VEC_EXT1, VEC_TIMER};

/// Instructions a second
pub const STEPS_PER_SECOND: u64 = 66_666_667 / 4;

/// The host's I/O, as the DSP sees it, and where it is for the host
pub const IO_ALIAS: u32 = 0xF000_0000;
pub const IO_SIZE: u32 = 0x0080_0000;
pub const IO_HOST: u32 = 0x5080_0000;

/// The on-chip MMIO words: the timer's control and count, and the BIO pins' directions and
/// levels
const MMIO_TCON: u32 = 0x410;
const MMIO_TIMER: u32 = 0x414;
const MMIO_BIOC: u32 = 0x418;
const MMIO_BIO: u32 = 0x41C;

/// The serial I/O's input and output buffers and its control, and its DMA's input and output
/// pointers and counters and its control
const MMIO_IBUF: u32 = 0x404;
const MMIO_SIO: std::ops::RangeInclusive<u32> = 0x404..=0x40C;
const MMIO_DMA: std::ops::RangeInclusive<u32> = 0x420..=0x430;

/// tcon: the timer counts, and reloads when it reaches 0
const TCON_RUN: u8 = 0x01;
const TCON_RELOAD: u8 = 0x02;

#[derive(Serialize, Deserialize)]
pub struct DspPort {
    /// The core and its peripherals, the worker's while a slice runs
    #[serde(flatten)]
    side: Shared,
    /// Out of reset, and not stopped on a breakpoint or a double error
    pub(super) running: bool,
    pub(super) dead: bool,
    /// Bus ticks not run yet, in units of 1/STEPS_PER_SECOND of a bus tick's worth
    pub(super) owed: u64,
    #[serde(skip)]
    worker: Option<Worker>,
}

/// The DSP's side: the core, its on-chip peripherals, and what the last slices left for the
/// machine
#[derive(Serialize, Deserialize)]
pub struct DspSide {
    pub(super) core: Option<Box<Dsp3210>>,
    #[serde(flatten)]
    pub(super) regs: DspRegs,
    #[serde(skip)]
    out: SliceOut,
}

impl Default for DspSide {
    fn default() -> Self {
        Self {
            core: Some(Box::default()),
            regs: DspRegs::default(),
            out: SliceOut::default(),
        }
    }
}

/// What slices of the DSP's time leave for the machine
#[derive(Default)]
pub struct SliceOut {
    /// Changes of BIO0, each a ring of the host
    pub doorbells: u32,
    /// Frame pulses that came while the last one was still pending
    pub overruns: u32,
    /// The core stopped on a breakpoint or a double error
    pub stopped: bool,
}

/// The side, locked by whoever runs or reads it
struct Shared(Arc<Mutex<DspSide>>);

impl Serialize for Shared {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.lock().unwrap().serialize(s)
    }
}

impl<'de> Deserialize<'de> for Shared {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        DspSide::deserialize(d).map(|side| Self(Arc::new(Mutex::new(side))))
    }
}

/// The on-chip peripherals: the timer, the BIO pins, and the serial I/O's registers
#[derive(Default, Serialize, Deserialize)]
pub struct DspRegs {
    tcon: u8,
    timer_count: u32,
    timer_reload: u32,
    bioc: u8,
    bio: u8,
    /// The levels the outside drives on the BIO pins that are inputs
    #[serde(default)]
    pins_in: u8,
    /// The serial I/O's and its DMA's registers, from $404 to $430 a word each; ibuf reads
    /// what last came in, which is nothing
    #[serde(default)]
    sio: [u32; 12],
    /// The DSP has been seen setting them up, for the log
    #[serde(skip)]
    sio_seen: bool,
}

impl Default for DspPort {
    fn default() -> Self {
        Self {
            side: Shared(Arc::new(Mutex::new(DspSide::default()))),
            running: false,
            dead: false,
            owed: 0,
            worker: None,
        }
    }
}

/// The RAM of the machine, for the DSP's thread. Both chips use it at once, as on the real
/// machine; neither moves or resizes it.
#[derive(Clone, Copy)]
pub struct RamPtr {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the RAM outlives the worker's slices, which the machine joins before it goes
unsafe impl Send for RamPtr {}

impl RamPtr {
    pub fn new(ram: &mut [u8]) -> Self {
        Self {
            ptr: ram.as_mut_ptr(),
            len: ram.len(),
        }
    }
}

/// An access of the DSP to the host's I/O, which the machine's thread makes
#[derive(Clone, Copy, Debug)]
pub enum HostIo {
    Read { addr: u32, size: u32 },
    Write { addr: u32, val: u32, size: u32 },
}

/// The host of the core during a slice
struct SliceHost<'a> {
    ram: RamPtr,
    regs: &'a mut DspRegs,
    doorbells: u32,
    io: &'a mut dyn FnMut(HostIo) -> Option<u32>,
}

impl DspHost for SliceHost<'_> {
    fn mem(&mut self) -> &mut [u8] {
        // SAFETY: see RamPtr
        unsafe { std::slice::from_raw_parts_mut(self.ram.ptr, self.ram.len) }
    }

    fn io_read(&mut self, addr: u32, size: u32) -> Option<u32> {
        if addr.wrapping_sub(CHIP_BASE) < 0x1_0000 {
            return Some(self.regs.mmio_read(addr, size));
        }
        (self.io)(HostIo::Read { addr, size })
    }

    fn io_write(&mut self, addr: u32, val: u32, size: u32) -> bool {
        if addr.wrapping_sub(CHIP_BASE) < 0x1_0000 {
            if self.regs.mmio_write(addr, val, size) {
                self.doorbells += 1;
            }
            return true;
        }
        (self.io)(HostIo::Write { addr, val, size }).is_some()
    }
}

/// Runs `steps` instruction slots of the DSP, then gives it the frame pulse if `frame`
pub fn run_slice(
    side: &mut DspSide,
    ram: RamPtr,
    io: &mut dyn FnMut(HostIo) -> Option<u32>,
    mut steps: u64,
    frame: bool,
) {
    let Some(mut core) = side.core.take() else {
        return;
    };
    let mut host = SliceHost {
        ram,
        regs: &mut side.regs,
        doorbells: 0,
        io,
    };
    while steps > 0 {
        steps -= 1;
        let st = core.step(&mut host);
        if host.regs.timer_on() {
            host.regs.timer_tick(&mut core);
        } else if st == Step::Waiti {
            // Asleep: nothing more to run
            break;
        }
        if st == Step::Waiti && core.asleep_steady() {
            // Asleep with the timer running: nothing happens but its count, up to the slot
            // it interrupts in, which runs one at a time again
            let left = host.regs.timer_slots_left(&core).unwrap_or(steps + 1);
            let skip = steps.min(left - 1);
            host.regs.timer_skip(skip);
            steps -= skip;
        }
        if matches!(st, Step::Breakpoint | Step::DoubleError) {
            log::warn!("DSP3210 stopped ({:?}) at {:08X}", st, core.cur_insn());
            side.out.stopped = true;
            break;
        }
    }
    side.out.doorbells += host.doorbells;
    if frame && !side.out.stopped {
        if core.is_pending(VEC_EXT1) {
            side.out.overruns += 1;
        } else {
            // A short low pulse: the kernel times a frame by waiting for two pulses in a row
            core.ext_pulse(VEC_EXT1, 4);
        }
    }
    side.core = Some(core);
}

/// A slice for the worker
struct Job {
    ram: RamPtr,
    steps: u64,
    frame: bool,
}

/// The DSP's thread, and the slice it runs
struct Worker {
    jobs: Sender<Job>,
    done: Receiver<()>,
    io_req: Receiver<HostIo>,
    io_reply: Sender<Option<u32>>,
    busy: bool,
}

impl Worker {
    fn spawn(side: Arc<Mutex<DspSide>>) -> Self {
        let (jobs, jobs_rx) = crossbeam_channel::bounded::<Job>(1);
        let (done_tx, done) = crossbeam_channel::bounded(1);
        let (io_tx, io_req) = crossbeam_channel::bounded(1);
        let (io_reply, reply_rx) = crossbeam_channel::bounded::<Option<u32>>(1);
        std::thread::Builder::new()
            .name("DSP3210".into())
            .spawn(move || {
                while let Ok(job) = jobs_rx.recv() {
                    let mut side = side.lock().unwrap();
                    let mut io = |req| {
                        io_tx.send(req).ok()?;
                        reply_rx.recv().ok().flatten()
                    };
                    run_slice(&mut side, job.ram, &mut io, job.steps, job.frame);
                    drop(side);
                    if done_tx.send(()).is_err() {
                        break;
                    }
                }
            })
            .expect("the DSP3210's thread");
        Self {
            jobs,
            done,
            io_req,
            io_reply,
            busy: false,
        }
    }
}

impl Drop for Worker {
    /// A slice that runs uses the machine's RAM: it ends before the machine goes. What it
    /// asks of the I/O meanwhile is a bus error.
    fn drop(&mut self) {
        while self.busy {
            crossbeam_channel::select! {
                recv(self.done) -> _ => self.busy = false,
                recv(self.io_req) -> req => {
                    if req.is_err() || self.io_reply.send(None).is_err() {
                        self.busy = false;
                    }
                }
            }
        }
    }
}

/// What the machine is asked for while it waits for a slice
pub enum Join {
    /// The slice is over: what it left
    Done(SliceOut),
    /// An access to the host's I/O, to answer with `io_reply`
    Io(HostIo),
}

/// Whether slices run on a thread of their own. Tests run them on the machine's thread, for
/// their results to be the same each time.
const fn threaded() -> bool {
    !cfg!(test)
}

impl DspPort {
    /// The side, for the machine's thread to run a slice on or read; it waits for a slice that
    /// runs
    pub fn side(&self) -> MutexGuard<'_, DspSide> {
        self.side.0.lock().unwrap()
    }

    /// The side itself, to run a slice on while the machine answers its I/O
    pub fn shared(&self) -> Arc<Mutex<DspSide>> {
        self.side.0.clone()
    }

    /// Whether slices go to the DSP's thread
    pub fn threaded(&self) -> bool {
        threaded()
    }

    /// Starts a slice on the DSP's thread. The last one must have been joined.
    pub fn dispatch(&mut self, ram: RamPtr, steps: u64, frame: bool) {
        let side = &self.side;
        let worker = self
            .worker
            .get_or_insert_with(|| Worker::spawn(side.0.clone()));
        debug_assert!(!worker.busy);
        worker
            .jobs
            .send(Job { ram, steps, frame })
            .expect("the DSP3210's thread runs");
        worker.busy = true;
    }

    /// Waits for the slice that runs, if any: its end, or an access to the host's I/O
    pub fn join(&mut self) -> Join {
        if let Some(w) = &mut self.worker
            && w.busy
        {
            crossbeam_channel::select! {
                recv(w.done) -> _ => w.busy = false,
                recv(w.io_req) -> req => {
                    if let Ok(req) = req {
                        return Join::Io(req);
                    }
                    w.busy = false;
                }
            }
        }
        let out = std::mem::take(&mut self.side().out);
        if out.stopped {
            self.dead = true;
        }
        Join::Done(out)
    }

    /// The answer to an access to the host's I/O that `join` handed over
    pub fn io_reply(&mut self, val: Option<u32>) {
        if let Some(w) = &self.worker {
            let _ = w.io_reply.send(val);
        }
    }

    /// Whether a slice runs on the DSP's thread
    pub fn busy(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.busy)
    }

    /// What slices run on the machine's thread left
    pub fn take_out(&mut self) -> SliceOut {
        let out = std::mem::take(&mut self.side().out);
        if out.stopped {
            self.dead = true;
        }
        out
    }

    /// RESTN held or released. Released, it starts in processor mode.
    pub fn set_held(&mut self, held: bool) {
        if held != self.running {
            return;
        }
        self.running = !held;
        log::debug!(
            "DSP3210 {}",
            if held { "held in reset" } else { "released" }
        );
        if held {
            return;
        }
        let mut side = self.side();
        if let Some(core) = &mut side.core {
            core.reset(0);
        }
        side.regs.bio = 0;
        side.regs.sio = [0; 12];
        side.out = SliceOut::default();
        drop(side);
        self.dead = false;
        self.owed = 0;
    }

    /// The levels the outside drives on the BIO pins: a GeoPort adapter on the modem port
    /// pulls BIO3 high
    pub fn set_pins(&mut self, pins: u8) {
        self.side().regs.pins_in = pins;
    }
}

impl DspRegs {
    /// Whether the timer counts, so that the DSP's time can't be skipped while it sleeps
    pub fn timer_on(&self) -> bool {
        self.tcon & TCON_RUN != 0
    }

    /// The BIO register reads each pin, then its output bit
    fn bio_read(&self) -> u32 {
        let pins = (self.bio & self.bioc) | (self.pins_in & !self.bioc);
        (0..8).fold(0, |v, i| {
            v | (u32::from((pins >> i) & 1) << (2 * i))
                | (u32::from((self.bio >> i) & 1) << (2 * i + 1))
        })
    }

    fn word(&self, off: u32) -> u32 {
        match off {
            MMIO_TCON => u32::from(self.tcon),
            MMIO_TIMER => self.timer_count,
            MMIO_BIOC => u32::from(self.bioc),
            MMIO_BIO => self.bio_read(),
            MMIO_IBUF => 0,
            o if MMIO_SIO.contains(&o) || MMIO_DMA.contains(&o) => {
                self.sio[((o - MMIO_IBUF) / 4) as usize]
            }
            _ => 0,
        }
    }

    /// A read of `size` bytes of an on-chip MMIO word, at a DSP address in its window
    pub fn mmio_read(&self, addr: u32, size: u32) -> u32 {
        let off = addr - CHIP_BASE;
        let shift = 8 * (4 - (off & 3) - size);
        let mask = if size == 4 {
            u32::MAX
        } else {
            (1 << (8 * size)) - 1
        };
        (self.word(off & !3) >> shift) & mask
    }

    /// A write. True if BIO0 changed: the DSP rings the host, whatever bioc says.
    pub fn mmio_write(&mut self, addr: u32, val: u32, size: u32) -> bool {
        let off = addr - CHIP_BASE;
        let shift = 8 * (4 - (off & 3) - size);
        let mask = if size == 4 {
            u32::MAX
        } else {
            ((1 << (8 * size)) - 1) << shift
        };
        let data = val << shift;
        match off & !3 {
            MMIO_TCON if mask & 0xFF != 0 => self.tcon = data as u8,
            MMIO_TIMER => {
                self.timer_count = (self.timer_count & !mask) | (data & mask);
                self.timer_reload = self.timer_count;
            }
            MMIO_BIOC if mask & 0xFF != 0 => self.bioc = data as u8,
            MMIO_BIO => {
                // Two bits a pin: keep, clear, set or toggle
                let mut bio = self.bio;
                for i in 0..8 {
                    match ((data & mask) >> (2 * i)) & 3 {
                        1 => bio &= !(1 << i),
                        2 => bio |= 1 << i,
                        3 => bio ^= 1 << i,
                        _ => (),
                    }
                }
                let rang = (bio ^ self.bio) & 1 != 0;
                self.bio = bio;
                return rang;
            }
            o if MMIO_SIO.contains(&o) || MMIO_DMA.contains(&o) => {
                let reg = &mut self.sio[((o - MMIO_IBUF) / 4) as usize];
                *reg = (*reg & !mask) | (data & mask);
                if !self.sio_seen {
                    self.sio_seen = true;
                    log::info!(
                        "DSP3210 sets up its serial I/O or DMA ({:03X} = {:08X}): nothing is \
                         connected to its serial pins",
                        o,
                        *reg
                    );
                }
            }
            _ => (),
        }
        false
    }

    /// How many slots the timer counts before it interrupts, if it runs. Run out, it asks
    /// for its interrupt in every slot, which changes nothing while that is pending.
    pub fn timer_slots_left(&self, core: &Dsp3210) -> Option<u64> {
        if self.tcon & TCON_RUN == 0 || self.timer_count == 0 && core.is_pending(VEC_TIMER) {
            return None;
        }
        Some(u64::from(self.timer_count.max(1)))
    }

    /// Counts `slots` slots at once, fewer than timer_slots_left()
    pub fn timer_skip(&mut self, slots: u64) {
        if self.tcon & TCON_RUN != 0 && self.timer_count > 0 {
            debug_assert!(slots < u64::from(self.timer_count));
            self.timer_count -= slots as u32;
        }
    }

    /// The timer counts an instruction slot, if it runs. At 0 it interrupts, and starts over if
    /// it reloads.
    pub fn timer_tick(&mut self, core: &mut Dsp3210) {
        if self.tcon & TCON_RUN == 0 {
            return;
        }
        if self.timer_count > 1 {
            self.timer_count -= 1;
            return;
        }
        self.timer_count = 0;
        core.request_interrupt(VEC_TIMER);
        if self.tcon & TCON_RELOAD != 0 {
            self.timer_count = self.timer_reload;
        }
    }
}

impl crate::debuggable::Debuggable for DspPort {
    fn get_debug_properties(&self) -> crate::debuggable::DebuggableProperties {
        use crate::debuggable::*;
        use crate::{dbgprop_bool, dbgprop_byte, dbgprop_long, dbgprop_udec};

        let side = self.side();
        let mut props = vec![
            dbgprop_bool!("Running", self.running),
            dbgprop_bool!("Stopped", self.dead),
            dbgprop_byte!("tcon", side.regs.tcon),
            dbgprop_long!("Timer", side.regs.timer_count),
            dbgprop_byte!("bioc", side.regs.bioc),
            dbgprop_byte!("bio", side.regs.bio),
        ];
        if let Some(core) = &side.core {
            props.push(dbgprop_long!("Instruction", core.cur_insn()));
            props.push(dbgprop_bool!("Waiting", core.waiting()));
            props.push(dbgprop_udec!("Instructions run", core.icount()));
        }
        drop(side);
        props
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bio0_rings_the_host() {
        let mut port = DspRegs::default();
        port.mmio_write(CHIP_BASE + MMIO_BIOC, 0xFF, 4);
        // Set pin 0
        assert!(port.mmio_write(CHIP_BASE + MMIO_BIO, 2, 4));
        assert_eq!(port.mmio_read(CHIP_BASE + MMIO_BIO, 4), 3);
        // Set pin 1: no ring
        assert!(!port.mmio_write(CHIP_BASE + MMIO_BIO, 2 << 2, 4));
        // Toggle pin 0
        assert!(port.mmio_write(CHIP_BASE + MMIO_BIO, 3, 4));
        assert_eq!(port.mmio_read(CHIP_BASE + MMIO_BIO, 4), 0xC);
    }

    #[test]
    fn tcon_takes_a_byte_store() {
        let mut port = DspRegs::default();
        port.mmio_write(CHIP_BASE + MMIO_TCON + 3, TCON_RUN.into(), 1);
        assert!(port.timer_on());
        assert_eq!(port.mmio_read(CHIP_BASE + MMIO_TCON + 3, 1), 1);
    }

    #[test]
    fn timer_interrupts_and_reloads() {
        let mut port = DspRegs::default();
        let mut core = Dsp3210::new();
        port.mmio_write(CHIP_BASE + MMIO_TIMER, 3, 4);
        port.mmio_write(CHIP_BASE + MMIO_TCON, u32::from(TCON_RUN | TCON_RELOAD), 4);
        port.timer_tick(&mut core);
        port.timer_tick(&mut core);
        assert!(!core.is_pending(VEC_TIMER));
        port.timer_tick(&mut core);
        assert!(core.is_pending(VEC_TIMER));
        assert_eq!(port.mmio_read(CHIP_BASE + MMIO_TIMER, 4), 3);
    }

    #[test]
    fn timer_skips_up_to_its_interrupt() {
        let mut port = DspRegs::default();
        let mut core = Dsp3210::new();
        assert_eq!(port.timer_slots_left(&core), None);
        port.mmio_write(CHIP_BASE + MMIO_TIMER, 10, 4);
        port.mmio_write(CHIP_BASE + MMIO_TCON, TCON_RUN.into(), 4);
        assert_eq!(port.timer_slots_left(&core), Some(10));
        port.timer_skip(9);
        assert!(!core.is_pending(VEC_TIMER));
        port.timer_tick(&mut core);
        assert!(core.is_pending(VEC_TIMER));
        // Run out, with its interrupt pending, a slot changes nothing
        assert_eq!(port.timer_slots_left(&core), None);
    }

    #[test]
    fn reset_is_released_once() {
        let mut port = DspPort::default();
        assert!(!port.running);
        port.set_held(false);
        assert!(port.running);
        port.set_held(true);
        assert!(!port.running);
    }

    #[test]
    fn serial_and_dma_registers_keep_what_is_set() {
        let mut dsp = DspPort::default();
        let mut port = std::mem::take(&mut dsp.side().regs);
        let ioc = CHIP_BASE + 0x40C;
        let odp = CHIP_BASE + 0x424;
        port.mmio_write(ioc, 0x0001_2345, 4);
        port.mmio_write(odp, 0x0010_0000, 4);
        // A byte write keeps the rest of the word
        port.mmio_write(odp + 3, 0x80, 1);
        assert_eq!(port.mmio_read(ioc, 4), 0x0001_2345);
        assert_eq!(port.mmio_read(odp, 4), 0x0010_0080);
        // Nothing comes in, whatever is written to the input buffer
        port.mmio_write(CHIP_BASE + 0x404, 0x55, 4);
        assert_eq!(port.mmio_read(CHIP_BASE + 0x404, 4), 0);
        // A reset clears them
        dsp.side().regs = port;
        dsp.set_held(true);
        dsp.set_held(false);
        assert_eq!(dsp.side().regs.mmio_read(ioc, 4), 0);
    }
}
