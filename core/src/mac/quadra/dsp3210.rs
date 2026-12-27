//! AT&T DSP3210, the digital signal processor of the Quadra 840AV
//!
//! A Rust port of the reference emulator core of the dsp3210-sdk by pappadf,
//! <https://github.com/pappadf/dsp3210-sdk>, commit 0e2e1d5f6a7166ae11a001835d392796fc88febe:
//! dsp3210emu/dsp3210_emu.c, dsp3210_emu.h and dsp3210_dau_double.inc, the approximate DAU,
//! which holds the 40-bit accumulators in host doubles. Its notice:
//!
//! > MIT License
//! >
//! > Copyright (c) 2026 pappadf
//! >
//! > Permission is hereby granted, free of charge, to any person obtaining a copy
//! > of this software and associated documentation files (the "Software"), to deal
//! > in the Software without restriction, including without limitation the rights
//! > to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! > copies of the Software, and to permit persons to whom the Software is
//! > furnished to do so, subject to the following conditions:
//! >
//! > The above copyright notice and this permission notice shall be included in all
//! > copies or substantial portions of the Software.
//! >
//! > THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! > IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! > FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! > AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! > LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! > OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! > SOFTWARE.
//!
//! The core's sources of truth are the AT&T DSP3210 Information Manual (Sept 1991), cited as
//! [IM §x.y] and by instruction page names, and notes verified on real DSP3210 systems. The CA
//! (integer, branch and move) instructions follow the manual to the letter: delayed branches,
//! do loops, the hard-wired r0, pc reading as the instruction + 8, and the 16-bit flag rules.
//! The DA (floating-point) instructions do every addressing side effect exactly; their
//! arithmetic is at least as precise as the hardware's, but its guard-bit rounding isn't exact.
//! The exception model has the vector table at evtp, errors and interrupts, the emr mask, the
//! processing levels, ireturn with its shadow registers, waiti and sftrst.
//!
//! As in QEMU's copy, the on-chip MMIO words and the addresses outside the on-chip window and
//! the external memory go to the host, which models the peripherals it has.

use serde::{Deserialize, Serialize};

/// What a step did
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Executed an instruction
    Ok,
    /// In wait-for-interrupt, with nothing pending
    Waiti,
    /// Executed bkpt
    Breakpoint,
    /// A double error: only a reset recovers
    DoubleError,
}

/// Processing levels [IM §7.5]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Level {
    Base,
    Interrupt,
    Error,
    DoubleError,
}

/// Exception vectors
const VEC_BUSERR: usize = 1;
const VEC_ILLOP: usize = 2;
const VEC_AERR: usize = 4;
const VEC_UV: usize = 5;
const VEC_NAN: usize = 6;
pub const VEC_EXT0: usize = 8;
pub const VEC_TIMER: usize = 9;
pub const VEC_EXT1: usize = 15;

/// ps: the CAU and DAU flags, and the pins
const PS_N_CAU: u16 = 1 << 0;
const PS_Z_CAU: u16 = 1 << 1;
const PS_V_CAU: u16 = 1 << 2;
const PS_C_CAU: u16 = 1 << 3;
const PS_N: u16 = 1 << 4;
const PS_Z: u16 = 1 << 5;
const PS_U: u16 = 1 << 6;
const PS_V: u16 = 1 << 7;
const PS_IBF: u16 = 1 << 8;
const PS_OBE: u16 = 1 << 9;
const PS_SY: u16 = 1 << 10;
const PS_FB: u16 = 1 << 11;
const PS_IR0: u16 = 1 << 12;
const PS_IR1: u16 = 1 << 13;

/// pcw: big-endian, computer mode (the on-chip window at 0) and locked
const PCW_BIG: u16 = 1 << 8;
const PCW_COMPUTER: u16 = 1 << 10;
const PCW_LOCK: u16 = 1 << 13;

/// The on-chip window: its address in processor mode, its size and its MMIO words
pub const CHIP_BASE: u32 = 0x5003_0000;
const CHIP_SIZE: u32 = 0x1_0000;
const CHIP_MMIO: std::ops::Range<u32> = 0x400..0x800;

/// The host of the DSP: the external memory at 0, and the I/O
pub trait DspHost {
    /// The flat external memory, at address 0
    fn mem(&mut self) -> &mut [u8];
    /// A read of `size` bytes of an on-chip MMIO word, in the on-chip window, or of an address
    /// outside the window and the memory. None: a bus error.
    fn io_read(&mut self, addr: u32, size: u32) -> Option<u32>;
    /// A write, as `io_read`. False: a bus error.
    fn io_write(&mut self, addr: u32, val: u32, size: u32) -> bool;
}

const fn bits(w: u32, hi: u32, lo: u32) -> u32 {
    (w >> lo)
        & if hi - lo == 31 {
            u32::MAX
        } else {
            (1 << (hi - lo + 1)) - 1
        }
}

const fn sext16(v: u32) -> u32 {
    v as u16 as i16 as u32
}

/// A CAU register code [IM Table 10-2]: deliberately discontinuous, pc = 15, r15-r19 = 17-21,
/// -n/+n = 22/23, r20-r22 = 24-26, pcsh = 30
enum RegCode {
    Zero,
    Reg(usize),
    Pc,
    Pcsh,
    Plus,
    Minus,
    Reserved,
}

const fn rc_decode(code: u32) -> RegCode {
    match code & 31 {
        0 => RegCode::Zero,
        c @ 1..=14 => RegCode::Reg(c as usize),
        15 => RegCode::Pc,
        c @ 17..=21 => RegCode::Reg(c as usize - 2),
        22 => RegCode::Minus,
        23 => RegCode::Plus,
        c @ 24..=26 => RegCode::Reg(c as usize - 4),
        30 => RegCode::Pcsh,
        _ => RegCode::Reserved,
    }
}

/// A DA memory write's pre-write bytes, overlaid on the DSP's own reads for three instructions
#[derive(Default, Clone, Copy, Serialize, Deserialize)]
struct DaWrite {
    addr: u32,
    size: u8,
    rem: u8,
    live: bool,
    old: [u8; 4],
}

/// The shadow registers of an interrupt
#[derive(Default, Clone, Copy, Serialize, Deserialize)]
struct Shadow {
    ps: u16,
    dauc: u8,
    ctr: u8,
    a: [f64; 4],
    a_pipe: [[f64; 4]; 3],
    dau_flag_pipe: [u8; 4],
    do_active: bool,
    do_lock: bool,
    do_start: u32,
    do_end: u32,
    do_count: u32,
    #[serde(default)]
    do_left: u32,
}

#[derive(Serialize, Deserialize)]
pub struct Dsp3210 {
    /// r0 (hard-wired 0) to r22; r20 is the error trace, r21 the sp, r22 evtp
    r: [u32; 23],
    /// The next instruction, and the one after: a taken branch sets npc
    pc: u32,
    npc: u32,
    /// The program counter shadow: the resume address + 4, as the instruction at the resume
    /// address is held in irsh and replayed by ireturn [IM §7.5.1, Figure 7-6]
    pcsh: u32,
    irsh: u32,
    irsh_addr: u32,
    irsh_pending: bool,
    /// The last word prefetched, at npc
    prefetch: u32,
    prefetch_addr: u32,

    ps: u16,
    emr: u16,
    pcw: u16,
    dauc: u8,
    ctr: u8,
    pcw_locked: bool,

    /// The accumulators, and their values one to three instructions back
    a: [f64; 4],
    a_pipe: [[f64; 4]; 3],
    dau_flag_pipe: [u8; 4],

    do_active: bool,
    do_lock: bool,
    do_start: u32,
    do_end: u32,
    do_count: u32,
    /// Instructions left in the current pass of the do loop
    #[serde(default)]
    do_left: u32,

    level: Level,
    error_nonmaskable: bool,
    /// Pending interrupts: bit n for vector n
    pending: u16,
    waiting: bool,
    /// Run one instruction before taking the interrupt: the one after waiti
    int_defer: bool,
    da_wr: [DaWrite; 4],
    /// An instruction fetch is under way: it bypasses the DA store shadow
    in_fetch: bool,
    /// The slots left of the pulses on the EXT0 and EXT1 pins
    ext_pulse: [u32; 2],
    sh: Shadow,

    /// The on-chip window: at CHIP_BASE in processor mode, at 0 in computer mode
    chip: Vec<u8>,

    /// Instructions run, and the address of the one being run
    icount: u64,
    cur_insn: u32,
}

/// A DA operand [IM Table 10-3]
#[derive(Default)]
struct DaOperand {
    /// An accumulator (or a reserved field), and which
    from_acc: bool,
    acc: usize,
    /// The bits read from memory
    raw: u32,
    /// The value of the accumulator
    val: f64,
    /// A memory operand, its effective address before the post-modification, and its pointer
    /// register
    is_mem: bool,
    ea: u32,
    preg: usize,
}

/// The DAU judges overflow against the 40-bit range, the accumulator's 8 guard bits included,
/// but saturates to the 32-bit one
const DSP32_MAX: f64 = (2.0 - 1.0 / 2_147_483_648.0) * 1.7014118346046923e38;
const DSP32_SAT: f64 = (2.0 - 1.0 / 8_388_608.0) * 1.7014118346046923e38;
/// e = 1, f = 0; and the negative closest to zero, -(1 + 2^-31) * 2^-127
const DSP32_MIN_POS: f64 = 5.877471754111438e-39;
const DSP32_MIN_NEG: f64 = (1.0 + 1.0 / 2_147_483_648.0) * 5.877471754111438e-39;

/// v = m * 2^e with |m| in [0.5, 1), for a finite v other than 0
fn frexp(v: f64) -> (f64, i32) {
    if v == 0.0 || !v.is_finite() {
        return (v, 0);
    }
    let raw = v.to_bits();
    let exp = ((raw >> 52) & 0x7FF) as i32;
    if exp == 0 {
        // Subnormal
        let (m, e) = frexp(v * pow2(64));
        return (m, e - 64);
    }
    (
        f64::from_bits((raw & !(0x7FF << 52)) | (1022 << 52)),
        exp - 1022,
    )
}

/// 2^e, for e from -1022 to 1023
fn pow2(e: i32) -> f64 {
    f64::from_bits(((e + 1023) as u64) << 52)
}

fn ldexp(m: f64, e: i32) -> f64 {
    // In two steps, so that neither power leaves the range
    let half = e / 2;
    m * pow2(half) * pow2(e - half)
}

/// A DSP32 floating-point word: mantissa in bits 31-8, a single two's complement s(!s).fff…f
/// whose implicit second bit is !s, and the exponent in bits 7-0. 0 is zero.
pub fn dsp32_to_f64(w: u32) -> f64 {
    let e = (w & 0xFF) as i32;
    if e == 0 {
        // "Dirty zeros" too
        return 0.0;
    }
    let mant = (w & 0xFFFF_FF00) as i32 >> 8;
    let m = f64::from(mant) / 8_388_608.0 + if mant >= 0 { 1.0 } else { -1.0 };
    ldexp(m, e - 128)
}

pub fn f64_to_dsp32(v: f64) -> u32 {
    if v == 0.0 || !v.is_finite() {
        return if v > 0.0 {
            0x7FFF_FFFF
        } else if v.is_nan() || v == 0.0 {
            0
        } else {
            0x8000_00FF
        };
    }
    let (m, exp) = frexp(v);
    let (mut m, mut exp) = (m * 2.0, exp - 1);
    let mant24 = if m >= 0.0 {
        let mut f = (m - 1.0).mul_add(8_388_608.0, 0.5).floor() as i64;
        if f == 1 << 23 {
            f = 0;
            exp += 1;
        }
        f as u32
    } else {
        // Renormalise: -1 = -2 * 2^-1
        if m == -1.0 {
            m = -2.0;
            exp -= 1;
        }
        let mut f = (m + 2.0).mul_add(8_388_608.0, 0.5).floor() as i64;
        if f == 1 << 23 {
            f = 0;
            exp -= 1;
        }
        0x80_0000 | f as u32
    };
    // Saturated [IM §8.2.4.1], or flushed to zero
    if exp + 128 > 255 {
        return if v > 0.0 { 0x7FFF_FFFF } else { 0x8000_00FF };
    }
    if exp + 128 < 1 {
        return 0;
    }
    (mant24 << 8) | (exp + 128) as u32
}

/// The exponent field of the accumulator holding `v`: 0 means zero
fn acc_expfield_of(v: f64) -> i32 {
    if v == 0.0 {
        return 0;
    }
    let (m, e) = frexp(v);
    let (m, mut e) = (m * 2.0, e - 1);
    if m == -1.0 {
        e -= 1;
    }
    e + 128
}

/// The integer lane of an accumulator, bits 39-8: its mantissa and guard bits. The INT32,
/// INT16 and OC pages store their result there, and ic, float16 and float32 read their
/// accumulator operand from there; float32(int32(x)) is a round trip that shipped code uses.
/// The accumulators are doubles here, so the lane is made from the value.
fn acc_lane_of(v: f64) -> i32 {
    if v == 0.0 {
        return 0;
    }
    let (m, _) = frexp(v);
    let mut m = m * 2.0;
    if m >= 0.0 {
        let mut f = (m - 1.0).mul_add(2_147_483_648.0, 0.5).floor() as i64;
        if f == 1 << 31 {
            // Rounded up: the lane wraps
            f = 0;
        }
        return f as i32;
    }
    if m == -1.0 {
        m = -2.0;
    }
    let mut f = (m + 2.0).mul_add(2_147_483_648.0, 0.5).floor() as i64;
    if f == 1 << 31 {
        f = 0;
    }
    (0x8000_0000 | f as u32) as i32
}

/// The value an integer deposited in the lane leaves, with the exponent of the adder's input:
/// the manual calls the exponent unpredictable, and a zero one would erase the lane
fn acc_int_lane(lane: i32, adder: f64) -> f64 {
    let ef = acc_expfield_of(adder);
    if ef == 0 {
        return 0.0;
    }
    let m = if lane >= 0 {
        i64::from(lane) + (1 << 31)
    } else {
        i64::from(lane) - (1 << 31)
    };
    ldexp(m as f64, ef - 128 - 31)
}

/// µ-law byte (bit 0 first): ~m0 ~m1 ~m2 ~m3 ~n0 ~n1 ~n2 ~s, Y = (-1)^s * ((16.5+M)*2^N - 16.5)
/// [IM §8.2.4.2]
fn mulaw_decode(b: u32) -> f64 {
    let u = !b & 0xFF;
    let (m, n, s) = (u & 15, (u >> 4) & 7, (u >> 7) & 1);
    let y = (16.5 + f64::from(m)).mul_add(f64::from(1u32 << n), -16.5);
    if s != 0 { -y } else { y }
}

/// A-law byte: ~m0 m1 ~m2 m3 ~n0 n1 ~n2 ~s (XOR $D5), Y = (-1)^s * (16.5+M)*2^N for N >= 1,
/// (-1)^s * (0.5+M)*2 for N = 0
fn alaw_decode(b: u32) -> f64 {
    let u = (b ^ 0xD5) & 0xFF;
    let (m, n, s) = (u & 15, (u >> 4) & 7, (u >> 7) & 1);
    let y = if n != 0 {
        (16.5 + f64::from(m)) * f64::from(1u32 << n)
    } else {
        (0.5 + f64::from(m)) * 2.0
    };
    if s != 0 { -y } else { y }
}

/// The nearest code, by searching all 256: exact with respect to the decode
fn companded_encode(y: f64, alaw: bool) -> u32 {
    let mut best = (0, f64::INFINITY);
    for b in 0..256 {
        let d = (if alaw {
            alaw_decode(b)
        } else {
            mulaw_decode(b)
        } - y)
            .abs();
        if d < best.1 {
            best = (b, d);
        }
    }
    best.0
}

/// The bits of an IEEE single
fn ieee_bits(v: f64) -> u32 {
    (v as f32).to_bits()
}

fn bitrev(x: u32, nbits: u32) -> u32 {
    x.reverse_bits() >> (32 - nbits)
}

/// The CA ALU functions [IM Table 10-2, "CA - F Field"]
const F_ADD: u32 = 0;
const F_SHL: u32 = 1;
const F_RSUB: u32 = 2;
const F_CRADD: u32 = 3;
const F_SUB: u32 = 4;
const F_ANDC: u32 = 6;
const F_CMP: u32 = 7;
const F_XOR: u32 = 8;
const F_ROR: u32 = 9;
const F_OR: u32 = 10;
const F_ROL: u32 = 11;
const F_SHR: u32 = 12;
const F_ASR: u32 = 13;
const F_AND: u32 = 14;
const F_BTST: u32 = 15;

/// The DA special functions [IM Table 4-4]
const G_IC: u32 = 0;
const G_OC: u32 = 1;
const G_FLOAT16: u32 = 2;
const G_INT16: u32 = 3;
const G_ROUND: u32 = 4;
const G_IFALT: u32 = 5;
const G_IFAEQ: u32 = 6;
const G_IFAGT: u32 = 7;
const G_FLOAT32: u32 = 8;
const G_INT32: u32 = 9;
const G_IEEE: u32 = 12;
const G_DSP: u32 = 13;
const G_SEED: u32 = 14;

/// The side effects of a write to spc, told apart by the size written
enum Spc {
    None,
    SoftReset,
    Breakpoint,
    Waiti,
}

impl Default for Dsp3210 {
    fn default() -> Self {
        Self::new()
    }
}

impl Dsp3210 {
    pub fn new() -> Self {
        let mut s = Self {
            r: [0; 23],
            pc: 0,
            npc: 0,
            pcsh: 0,
            irsh: 0,
            irsh_addr: 0,
            irsh_pending: false,
            prefetch: 0,
            prefetch_addr: 1,
            ps: 0,
            emr: 0,
            pcw: 0,
            dauc: 0,
            ctr: 0,
            pcw_locked: false,
            a: [0.0; 4],
            a_pipe: [[0.0; 4]; 3],
            dau_flag_pipe: [0; 4],
            do_active: false,
            do_lock: false,
            do_start: 0,
            do_end: 0,
            do_count: 0,
            do_left: 0,
            level: Level::Base,
            error_nonmaskable: false,
            pending: 0,
            waiting: false,
            int_defer: false,
            da_wr: [DaWrite::default(); 4],
            in_fetch: false,
            ext_pulse: [0; 2],
            sh: Shadow::default(),
            chip: vec![0; CHIP_SIZE as usize],
            icount: 0,
            cur_insn: 0,
        };
        s.reset(0);
        s
    }

    /// The state after RESTN [IM Table 7-4], with the mode straps. r1-r19, r21, a0-a3, ps and
    /// ctr are undefined: they are cleared.
    pub fn reset(&mut self, straps: u16) {
        let prev_pc = self.pc;
        self.r = [0; 23];
        self.a = [0.0; 4];
        // r20 gets the previous pc; the reset vector is evtp + 0, evtp cleared
        self.r[20] = prev_pc;
        self.pc = 0;
        self.npc = 4;
        self.pcsh = 0;
        self.emr = 0;
        self.pcw = 0x38F | ((straps & 0xF) << 10);
        self.pcw_locked = false;
        self.dauc = 0;
        self.ctr = 0;
        self.do_active = false;
        self.do_lock = false;
        self.level = Level::Base;
        self.error_nonmaskable = false;
        self.pending = 0;
        self.waiting = false;
        self.int_defer = false;
        self.irsh_pending = false;
        self.irsh = 0;
        self.irsh_addr = 0;
        self.prefetch_addr = 1;
        self.cur_insn = 0;
        self.a_pipe = [[0.0; 4]; 3];
        self.dau_flag_pipe = [0; 4];
        self.da_wr = [DaWrite::default(); 4];
        self.in_fetch = false;
        self.ext_pulse = [0; 2];
        // The EXT pins are active low: idle, they read 1. With no serial I/O, the output
        // buffer is empty, or code waiting on obe would hang.
        self.ps = PS_IR0 | PS_IR1 | PS_OBE;
    }

    /// In wait-for-interrupt
    pub fn waiting(&self) -> bool {
        self.waiting
    }

    /// Asleep, with nothing left to change from one slot to the next: no interrupt to wake
    /// it, the pulses on the EXT pins over, no DA write in flight, and the DAU pipeline
    /// settled. A slot of it then does nothing, so any number of them may be skipped.
    pub fn asleep_steady(&self) -> bool {
        let flags = ((self.ps >> 4) & 0xF) as u8;
        self.waiting
            && self.pending_vector().is_none()
            && self.ext_pulse.iter().all(|&p| p == 0)
            && self.da_wr.iter().all(|w| !w.live)
            && self.dau_flag_pipe.iter().all(|&f| f == flags)
            && self.a_pipe.iter().all(|a| {
                a.iter()
                    .zip(&self.a)
                    .all(|(x, y)| x.to_bits() == y.to_bits())
            })
    }

    /// Whether an interrupt of `vector` is pending
    pub fn is_pending(&self, vector: usize) -> bool {
        self.pending & (1 << vector) != 0
    }

    /// The address of the instruction being run
    pub fn cur_insn(&self) -> u32 {
        self.cur_insn
    }

    pub fn icount(&self) -> u64 {
        self.icount
    }

    pub fn request_interrupt(&mut self, vector: usize) {
        if (8..=15).contains(&vector) {
            self.pending |= 1 << vector;
        }
    }

    /// A low pulse of `slots` on EXT0 or EXT1, which requests its interrupt
    pub fn ext_pulse(&mut self, vector: usize, slots: u32) {
        let idx = match vector {
            VEC_EXT0 => 0,
            VEC_EXT1 => 1,
            _ => return,
        };
        self.pending |= 1 << vector;
        if slots > 0 {
            self.ext_pulse[idx] = slots;
            self.ps &= !if idx == 1 { PS_IR1 } else { PS_IR0 };
        }
    }

    // ----- registers

    /// An operand. pc reads the address of the instruction after the latent one, the
    /// instruction + 8 [IM CALL page]. -n/+n read as -1/+1 in ALU source positions; the sp
    /// bump by 4 is the ALU's. Reserved codes read 0.
    fn opval(&self, code: u32) -> u32 {
        match rc_decode(code) {
            RegCode::Reg(i) => self.r[i],
            RegCode::Pc => self.cur_insn.wrapping_add(8),
            RegCode::Pcsh => self.pcsh,
            RegCode::Plus => 1,
            RegCode::Minus => u32::MAX,
            RegCode::Zero | RegCode::Reserved => 0,
        }
    }

    /// A register write: r0, the pseudo-operands and reserved codes discard it. pcsh is
    /// writable. A write to pc is taken as an immediate branch.
    fn regw(&mut self, code: u32, v: u32) {
        match rc_decode(code) {
            RegCode::Reg(i) => self.r[i] = v,
            RegCode::Pc => self.npc = v,
            RegCode::Pcsh => self.pcsh = v,
            _ => (),
        }
    }

    // ----- exceptions [IM §7.5]

    /// Raises an exception. True if it is taken and the instruction must abort; false if it was
    /// masked or ignored, and the instruction goes on.
    fn take_error(&mut self, vn: usize) -> bool {
        if vn >= 4 && self.emr & (1 << vn) == 0 {
            return false;
        }
        match self.level {
            Level::DoubleError => return true,
            Level::Error => {
                // Maskable at the error level: ignored [IM §7.5.2]
                if vn >= 4 {
                    return false;
                }
                // Non-maskable during non-maskable: a double error
                if self.error_nonmaskable {
                    self.level = Level::DoubleError;
                    return true;
                }
            }
            _ => (),
        }
        // Do loops killed, interrupts disabled, pcw unlocked [IM §7.5.2, Table 7-3]
        self.do_active = false;
        self.waiting = false;
        self.error_nonmaskable = vn < 4;
        self.level = Level::Error;
        self.pcw &= !PCW_LOCK;
        self.pcw_locked = false;
        // A call to evtp + vn*8; r20 gets the address of the prefetched instruction
        self.r[20] = self.cur_insn.wrapping_add(8);
        self.pc = self.r[22].wrapping_add(vn as u32 * 8);
        self.npc = self.pc.wrapping_add(4);
        true
    }

    fn pending_vector(&self) -> Option<usize> {
        let p = self.pending & self.emr & 0xFF00;
        // EXT0 (8) has the highest priority
        (8..=15).find(|&vn| p & (1 << vn) != 0)
    }

    fn take_interrupt(&mut self, h: &mut dyn DspHost, vn: usize) {
        self.pending &= !(1 << vn);
        // The hardware's context save [IM §7.5.1]
        self.sh = Shadow {
            ps: self.ps,
            dauc: self.dauc,
            ctr: self.ctr,
            a: self.a,
            a_pipe: self.a_pipe,
            dau_flag_pipe: self.dau_flag_pipe,
            do_active: self.do_active,
            do_lock: self.do_lock,
            do_start: self.do_start,
            do_end: self.do_end,
            do_count: self.do_count,
            do_left: self.do_left,
        };
        self.do_active = false;
        // The instruction at the resume address goes in irsh as it was prefetched, under the
        // memory map of the previous instruction; pcsh points at the next to fetch
        if self.prefetch_addr == self.pc {
            self.irsh = self.prefetch;
        } else {
            // nop if it can't be read
            self.irsh = self.raw_read(h, self.pc, 4).unwrap_or(0x8000_0000);
        }
        self.irsh_addr = self.pc;
        self.pcsh = self.pc.wrapping_add(4);
        self.level = Level::Interrupt;
        self.pc = self.r[22].wrapping_add(vn as u32 * 8);
        self.npc = self.pc.wrapping_add(4);
    }

    fn ireturn(&mut self) {
        if self.level == Level::Interrupt {
            let sh = self.sh;
            self.ps = sh.ps;
            self.dauc = sh.dauc;
            self.ctr = sh.ctr;
            self.a = sh.a;
            self.a_pipe = sh.a_pipe;
            self.dau_flag_pipe = sh.dau_flag_pipe;
            self.do_active = sh.do_active;
            self.do_lock = sh.do_lock;
            self.do_start = sh.do_start;
            self.do_end = sh.do_end;
            self.do_count = sh.do_count;
            self.do_left = sh.do_left;
            self.level = Level::Base;
        }
        // No latent instruction: the one prefetched before the interrupt runs from irsh, and
        // fetching resumes at pcsh [IM IRETURN page]
        self.pc = self.pcsh;
        self.npc = self.pcsh.wrapping_add(4);
        self.irsh_pending = true;
    }

    // ----- memory

    /// The on-chip window is decoded at $0000xxxx in computer mode and at $5003xxxx in
    /// processor mode [IM Figure 3-4]; the external memory has the rest
    fn window_base(&self) -> u32 {
        if self.pcw & PCW_COMPUTER != 0 {
            0
        } else {
            CHIP_BASE
        }
    }

    fn byte_mut<'a>(&'a mut self, h: &'a mut dyn DspHost, addr: u32) -> Option<&'a mut u8> {
        let off = addr.wrapping_sub(self.window_base());
        if off < CHIP_SIZE {
            return Some(&mut self.chip[off as usize]);
        }
        h.mem().get_mut(addr as usize)
    }

    fn shift(&self, size: u32, i: u32) -> u32 {
        8 * if self.pcw & PCW_BIG != 0 {
            size - 1 - i
        } else {
            i
        }
    }

    /// A read without exceptions, for the core's own use and the host's
    fn raw_read(&mut self, h: &mut dyn DspHost, addr: u32, size: u32) -> Option<u32> {
        if addr & (size - 1) != 0 {
            return None;
        }
        // An aligned word lies all in the window or all in the memory: read it at once
        if matches!(size, 1 | 2 | 4) {
            let off = addr.wrapping_sub(self.window_base());
            let (a, n) = (off as usize, size as usize);
            let b: &[u8] = if off < CHIP_SIZE {
                &self.chip[a..a + n]
            } else {
                h.mem().get(addr as usize..addr as usize + n)?
            };
            let big = self.pcw & PCW_BIG != 0;
            return Some(match (n, big) {
                (1, _) => u32::from(b[0]),
                (2, true) => u32::from(u16::from_be_bytes([b[0], b[1]])),
                (2, false) => u32::from(u16::from_le_bytes([b[0], b[1]])),
                (_, true) => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                (_, false) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            });
        }
        let mut v = 0;
        for i in 0..size {
            let shift = self.shift(size, i);
            v |= u32::from(*self.byte_mut(h, addr.wrapping_add(i))?) << shift;
        }
        Some(v)
    }

    fn raw_write(&mut self, h: &mut dyn DspHost, addr: u32, size: u32, v: u32) -> bool {
        if addr & (size - 1) != 0 {
            return false;
        }
        if matches!(size, 1 | 2 | 4) {
            let off = addr.wrapping_sub(self.window_base());
            let n = size as usize;
            let big = self.pcw & PCW_BIG != 0;
            let bytes = if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            };
            // The word's bytes are the low `size` of the value
            let src = if big { &bytes[4 - n..] } else { &bytes[..n] };
            let dst = if off < CHIP_SIZE {
                &mut self.chip[off as usize..off as usize + n]
            } else {
                match h.mem().get_mut(addr as usize..addr as usize + n) {
                    Some(d) => d,
                    None => return false,
                }
            };
            dst.copy_from_slice(src);
            return true;
        }
        for i in 0..size {
            let shift = self.shift(size, i);
            let Some(p) = self.byte_mut(h, addr.wrapping_add(i)) else {
                return false;
            };
            *p = (v >> shift) as u8;
        }
        true
    }

    /// Whether an address goes to the host: the on-chip MMIO words, and what is neither in the
    /// window nor in the memory
    fn is_io(&self, h: &mut dyn DspHost, addr: u32) -> bool {
        let off = addr.wrapping_sub(self.window_base());
        if off < CHIP_SIZE {
            return CHIP_MMIO.contains(&off);
        }
        addr as usize >= h.mem().len()
    }

    /// A read of the running code, which raises address and bus errors. A misaligned access
    /// raises the address error; masked, it goes on aligned down: shipped kernel code writes
    /// the byte-wide tcon at $50030413 with a long store. None: an exception was taken.
    fn mem_read(&mut self, h: &mut dyn DspHost, addr: u32, size: u32) -> Option<u32> {
        let mut addr = addr;
        if addr & (size - 1) != 0 {
            if self.take_error(VEC_AERR) {
                return None;
            }
            addr &= !(size - 1);
        }
        if self.is_io(h, addr) {
            let v = h.io_read(addr, size);
            if v.is_none() {
                self.take_error(VEC_BUSERR);
            }
            return v;
        }
        let Some(mut v) = self.raw_read(h, addr, size) else {
            self.take_error(VEC_BUSERR);
            return None;
        };
        if !self.in_fetch {
            self.da_shadow_overlay(addr, size, &mut v);
        }
        Some(v)
    }

    /// A write of the running code. False: an exception was taken.
    fn mem_write(&mut self, h: &mut dyn DspHost, addr: u32, size: u32, val: u32) -> bool {
        let mut addr = addr;
        if addr & (size - 1) != 0 {
            if self.take_error(VEC_AERR) {
                return false;
            }
            addr &= !(size - 1);
        }
        let ok = if self.is_io(h, addr) {
            h.io_write(addr, val, size)
        } else {
            self.raw_write(h, addr, size, val)
        };
        if !ok {
            self.take_error(VEC_BUSERR);
        }
        ok
    }

    /// A DA memory write lands in the fourth stage of the pipeline, so the DSP itself reads the
    /// old value for three more instructions [IM §4.4.2.1]. The write goes to memory at once; a
    /// 4-entry shadow of the old bytes overlays the DSP's own data reads meanwhile.
    fn da_shadowed_write(&mut self, h: &mut dyn DspHost, addr: u32, size: u32, val: u32) -> bool {
        // The old bytes at the aligned address, where the write lands; the write itself gets
        // the address as given, so that a misaligned one raises its address error
        let maddr = addr & !(size - 1);
        let mut old = [0; 4];
        let mut have_old = true;
        for i in 0..size {
            match self.raw_read(h, maddr.wrapping_add(i), 1) {
                Some(b) => old[i as usize] = b as u8,
                None => have_old = false,
            }
        }
        if !self.mem_write(h, addr, size, val) {
            return false;
        }
        if !have_old {
            return true;
        }
        // A free slot, else the oldest
        let mut slot = 0;
        for i in 0..4 {
            if !self.da_wr[i].live {
                slot = i;
                break;
            }
            if self.da_wr[i].rem < self.da_wr[slot].rem {
                slot = i;
            }
        }
        self.da_wr[slot] = DaWrite {
            addr: maddr,
            size: size as u8,
            rem: 3,
            live: true,
            old,
        };
        true
    }

    /// Overlays the bytes still in a store's window with their old values; the oldest store
    /// wins where windows overlap
    fn da_shadow_overlay(&self, addr: u32, size: u32, val: &mut u32) {
        // A read seldom meets a store still in its window: test them all at once first
        let mut hit = false;
        for w in &self.da_wr {
            hit |= w.live
                && (addr.wrapping_sub(w.addr) < u32::from(w.size)
                    || w.addr.wrapping_sub(addr) < size);
        }
        if !hit {
            return;
        }
        for rem in (0..=3).rev() {
            for w in self.da_wr.iter().filter(|w| w.live && w.rem == rem) {
                for i in 0..size {
                    let a = addr.wrapping_add(i);
                    let off = a.wrapping_sub(w.addr);
                    if off < u32::from(w.size) {
                        let shift = self.shift(size, i);
                        *val =
                            (*val & !(0xFF << shift)) | (u32::from(w.old[off as usize]) << shift);
                    }
                }
            }
        }
    }

    // ----- time

    /// One unit of core time: each instruction run moves the DAU's latency pipes on and ages
    /// the DA store shadow
    fn latency_tick(&mut self) {
        self.a_pipe[2] = self.a_pipe[1];
        self.a_pipe[1] = self.a_pipe[0];
        self.a_pipe[0] = self.a;
        self.dau_flag_pipe.copy_within(0..3, 1);
        self.dau_flag_pipe[0] = ((self.ps >> 4) & 0xF) as u8;
        for w in self.da_wr.iter_mut().filter(|w| w.live) {
            if w.rem == 0 {
                w.live = false;
            } else {
                w.rem -= 1;
            }
        }
    }

    /// The IR pins in ps from the pulses (active low: 1 is idle), and one slot of pulse time
    fn pin_tick(&mut self) {
        self.ps &= !(PS_IR0 | PS_IR1);
        if self.ext_pulse[0] == 0 {
            self.ps |= PS_IR0;
        }
        if self.ext_pulse[1] == 0 {
            self.ps |= PS_IR1;
        }
        for p in &mut self.ext_pulse {
            *p = p.saturating_sub(1);
        }
    }

    // ----- CAU flags [IM Table 4-1]

    fn set_flags(&mut self, n: bool, z: bool, v: bool, c: bool) {
        self.ps &= !0xF;
        for (flag, bit) in [(n, PS_N_CAU), (z, PS_Z_CAU), (v, PS_V_CAU), (c, PS_C_CAU)] {
            if flag {
                self.ps |= bit;
            }
        }
    }

    /// Add with carry in; the result sign-extended when short [ADD page]
    fn alu_add(&mut self, a: u32, b: u32, cin: u32, w16: bool, setf: bool) -> u32 {
        if w16 {
            let (ua, ub) = (a & 0xFFFF, b & 0xFFFF);
            let sum = ua + ub + cin;
            let res = sext16(sum);
            if setf {
                self.set_flags(
                    res >> 31 != 0,
                    sum & 0xFFFF == 0,
                    ((!(ua ^ ub) & (ua ^ sum)) >> 15) & 1 != 0,
                    (sum >> 16) & 1 != 0,
                );
            }
            res
        } else {
            let sum = u64::from(a) + u64::from(b) + u64::from(cin);
            let res = sum as u32;
            if setf {
                self.set_flags(
                    res >> 31 != 0,
                    res == 0,
                    ((!(a ^ b) & (a ^ res)) >> 31) & 1 != 0,
                    (sum >> 32) & 1 != 0,
                );
            }
            res
        }
    }

    /// a - b; c is the borrow [SUBTRACT page]
    fn alu_sub(&mut self, a: u32, b: u32, w16: bool, setf: bool) -> u32 {
        if w16 {
            let (ua, ub) = (a & 0xFFFF, b & 0xFFFF);
            let diff = ua.wrapping_sub(ub);
            let res = sext16(diff);
            if setf {
                self.set_flags(
                    res >> 31 != 0,
                    diff & 0xFFFF == 0,
                    (((ua ^ ub) & (ua ^ diff)) >> 15) & 1 != 0,
                    ua < ub,
                );
            }
            res
        } else {
            let res = a.wrapping_sub(b);
            if setf {
                self.set_flags(
                    res >> 31 != 0,
                    res == 0,
                    (((a ^ b) & (a ^ res)) >> 31) & 1 != 0,
                    a < b,
                );
            }
            res
        }
    }

    /// The flags of the logic class: n and z, v = c = 0
    fn flags_nz(&mut self, res: u32, w16: bool) {
        if w16 {
            self.set_flags((res >> 15) & 1 != 0, res & 0xFFFF == 0, false, false);
        } else {
            self.set_flags(res >> 31 != 0, res == 0, false, false);
        }
    }

    /// A condition [IM Table 4-7]. The DAU conditions test the flags of four instructions back
    /// [IM §4.4.2.4].
    fn cond(&self, c: u32) -> bool {
        let ps = self.ps;
        let flag = |bit: u16| ps & bit != 0;
        let (n, z, v, cf) = (
            flag(PS_N_CAU),
            flag(PS_Z_CAU),
            flag(PS_V_CAU),
            flag(PS_C_CAU),
        );
        let dau = self.dau_flag_pipe[3];
        let (an, az, au, av) = (dau & 1 != 0, dau & 2 != 0, dau & 4 != 0, dau & 8 != 0);
        match c & 63 {
            0 => false,
            1 => true,
            2 => !n,
            3 => n,
            4 => !z,
            5 => z,
            6 => !v,
            7 => v,
            8 => !cf,
            9 => cf,
            10 => n == v,
            11 => n != v,
            12 => !(z || n != v),
            13 => z || n != v,
            14 => !(cf || z),
            15 => cf || z,
            16 => !au,
            17 => au,
            18 => !an,
            19 => an,
            20 => !az,
            21 => az,
            22 => !av,
            23 => av,
            24 => !(an || az),
            25 => an || az,
            32 => !flag(PS_IBF),
            33 => flag(PS_IBF),
            34 => !flag(PS_OBE),
            35 => flag(PS_OBE),
            40 => !flag(PS_SY),
            41 => flag(PS_SY),
            42 => !flag(PS_FB),
            43 => flag(PS_FB),
            44 => !flag(PS_IR0),
            45 => flag(PS_IR0),
            46 => !flag(PS_IR1),
            47 => flag(PS_IR1),
            // Reserved: undefined, taken as false
            _ => false,
        }
    }

    // ----- I/O registers

    fn ior_read(&self, n: u32) -> u32 {
        match n & 31 {
            0 => u32::from(self.ps & 0x3FFF),
            8 => u32::from(self.emr),
            12 => u32::from(self.pcw),
            14 => u32::from(self.dauc),
            15 => u32::from(self.ctr & 0x3F),
            // spc is write-only; reserved
            _ => 0,
        }
    }

    fn ior_write(&mut self, n: u32, v: u32, size: u32) -> Spc {
        match n & 31 {
            // Only the CAU flags
            0 => self.ps = (self.ps & !0xF) | (v & 0xF) as u16,
            8 => {
                self.emr = v as u16;
                // An emr write with bit 0 set drops an EXT1 request that wasn't taken
                if v & 1 != 0 {
                    self.pending &= !(1 << VEC_EXT1);
                }
            }
            10 => {
                return match size {
                    1 => Spc::SoftReset,
                    2 => Spc::Breakpoint,
                    _ => Spc::Waiti,
                };
            }
            // Bit 13 locks pcw
            12 => {
                if !self.pcw_locked {
                    self.pcw = v as u16;
                    if v & u32::from(PCW_LOCK) != 0 {
                        self.pcw_locked = true;
                    }
                }
            }
            14 => self.dauc = (v & 0x7F) as u8,
            // ctr is read-only
            _ => (),
        }
        Spc::None
    }

    // ----- CA moves

    const fn w_size(wsz: u32) -> u32 {
        match wsz & 7 {
            0 | 1 | 4 => 1,
            2 | 3 => 2,
            _ => 4,
        }
    }

    const fn w_extend(wsz: u32, raw: u32) -> u32 {
        match wsz & 7 {
            0 => raw & 0xFF,
            1 => raw as u8 as i8 as u32,
            2 => raw & 0xFFFF,
            3 => sext16(raw),
            // (hbyte)
            4 => (raw & 0xFF) << 8,
            _ => raw,
        }
    }

    const fn w_select(wsz: u32, reg: u32) -> u32 {
        match wsz & 7 {
            0 | 1 => reg & 0xFF,
            2 | 3 => reg & 0xFFFF,
            4 => (reg >> 8) & 0xFF,
            _ => reg,
        }
    }

    /// Post-modification of rP by the rI code: r0 is +0, +n/-n the size, any other register
    /// its value
    fn ca_postmod(&mut self, rp: u32, ri: u32, size: u32) {
        let delta = match ri & 31 {
            0 => return,
            23 => size,
            22 => size.wrapping_neg(),
            _ => self.opval(ri),
        };
        self.regw(rp, self.opval(rp).wrapping_add(delta));
    }

    // ----- CA ALU

    /// An ALU function: the result, and whether it is stored (not for cmp and btst)
    fn alu_op(&mut self, f: u32, a: u32, b: u32, w16: bool) -> (u32, bool) {
        let msb = if w16 { 15 } else { 31 };
        let oldc = u32::from(self.ps & PS_C_CAU != 0);
        let logic = |s: &mut Self, res: u32| {
            // Short results sign-extend [AND-COMPLEMENT page]
            let res = if w16 { sext16(res) } else { res };
            s.flags_nz(res, w16);
            (res, true)
        };
        match f {
            F_ADD => (self.alu_add(a, b, 0, w16, true), true),
            F_SUB => (self.alu_sub(a, b, w16, true), true),
            F_RSUB => (self.alu_sub(b, a, w16, true), true),
            F_CRADD => {
                // The carry runs from the MSB to the LSB
                let (nb, mask) = if w16 { (16, 0xFFFF) } else { (32, u32::MAX) };
                let sum = u64::from(bitrev(a & mask, nb)) + u64::from(bitrev(b & mask, nb));
                let mut res = bitrev(sum as u32 & mask, nb);
                if w16 {
                    res = sext16(res);
                }
                self.set_flags(
                    res >> 31 != 0,
                    if w16 { res & 0xFFFF } else { res } == 0,
                    false,
                    (sum >> nb) & 1 != 0,
                );
                (res, true)
            }
            F_ANDC => logic(self, a & !b),
            F_XOR => logic(self, a ^ b),
            F_OR => logic(self, a | b),
            F_AND => logic(self, a & b),
            F_BTST => {
                self.flags_nz(a & b, w16);
                (0, false)
            }
            F_CMP => {
                self.alu_sub(a, b, w16, true);
                (0, false)
            }
            // Logical; short zero-extends
            F_SHL => {
                let res = if w16 {
                    (a << (b & 31)) & 0xFFFF
                } else {
                    a << (b & 31)
                };
                self.flags_nz(res, w16);
                (res, true)
            }
            F_SHR => {
                let res = if w16 { a & 0xFFFF } else { a } >> (b & 31);
                self.flags_nz(res, w16);
                (res, true)
            }
            F_ASR => {
                let sa = if w16 { sext16(a) as i32 } else { a as i32 };
                let mut res = (sa >> (b & 31)) as u32;
                if w16 {
                    res = sext16(res);
                }
                self.flags_nz(res, w16);
                (res, true)
            }
            // Through the carry: a + a + carry in, with the flags of an add
            F_ROL => (self.alu_add(a, a, oldc, w16, true), true),
            F_ROR => {
                let newc = a & 1 != 0;
                let ua = if w16 { a & 0xFFFF } else { a };
                let mut res = (ua >> 1) | (oldc << msb);
                if w16 {
                    res = sext16(res);
                }
                self.set_flags(
                    res >> 31 != 0,
                    if w16 { res & 0xFFFF } else { res } == 0,
                    false,
                    newc,
                );
                (res, true)
            }
            // Reserved
            _ => (0, false),
        }
    }

    fn exec_alu_reg(&mut self, w: u32) {
        let w16 = bits(w, 31, 31) == 0;
        let f = bits(w, 24, 21);
        let rd = bits(w, 20, 16);
        let rs1 = bits(w, 15, 11);
        let c = bits(w, 10, 5);
        let rs2 = bits(w, 4, 0);
        // A false condition stores nothing and sets no flags
        if !self.cond(c) {
            return;
        }
        let a = self.opval(rs1);
        // sp = sp++ and sp = sp-- move by 4 [INCR/DECR page]
        let b = if f == F_ADD && rd == 25 && rs1 == 25 && (rs2 == 22 || rs2 == 23) {
            if rs2 == 23 { 4 } else { 4u32.wrapping_neg() }
        } else {
            self.opval(rs2)
        };
        let (res, store) = self.alu_op(f, a, b, w16);
        if store {
            self.regw(rd, res);
        }
    }

    fn exec_alu_imm(&mut self, w: u32) {
        let w16 = bits(w, 31, 31) == 0;
        let f = bits(w, 24, 21);
        let rd = bits(w, 20, 16);
        let a = self.opval(rd);
        // The rotates rotate rD by 1
        let n = if f == F_ROL || f == F_ROR {
            a
        } else {
            sext16(w)
        };
        let (res, store) = self.alu_op(f, a, n, w16);
        if store {
            self.regw(rd, res);
        }
    }

    /// The moves (formats 7a-7d). A CA register load sets the CAU flags from the value loaded:
    /// n and z, v = c = 0 [IM §4.4.1.3, Restriction 3]; Apple's code branches on them.
    fn exec_move(&mut self, h: &mut dyn DspHost, w: u32) -> Step {
        let direct = bits(w, 31, 31) == 0;
        let io = bits(w, 25, 25) != 0;
        let store = bits(w, 24, 24) != 0;
        let wsz = bits(w, 23, 21);
        let rh = bits(w, 20, 16);
        let size = Self::w_size(wsz);

        if direct {
            // 7a: rH = (w) *L / *L = (w) rH, L a 16-bit address in the on-chip window
            // [IM §3.5.6]
            let addr = self.window_base() | (w & 0xFFFF);
            if io {
                return Step::Ok;
            }
            if store {
                let v = Self::w_select(wsz, self.opval(rh));
                self.mem_write(h, addr, size, v);
            } else if let Some(raw) = self.mem_read(h, addr, size) {
                let v = Self::w_extend(wsz, raw);
                self.regw(rh, v);
                self.flags_nz(v, false);
            }
            return Step::Ok;
        }

        if !io && bits(w, 10, 10) != 0 {
            // 7b: rH = (w) iorN / iorN = (w) rH, and waiti, bkpt and sftrst, which differ only
            // in the W field
            let ior = w & 31;
            if store {
                let v = Self::w_select(wsz, self.opval(rh));
                match self.ior_write(ior, v, size) {
                    // Down to the base level [SFTRST]
                    Spc::SoftReset => {
                        self.level = Level::Base;
                        self.error_nonmaskable = false;
                    }
                    Spc::Breakpoint => return Step::Breakpoint,
                    // Ignored if an interrupt is pending [WAITI]
                    Spc::Waiti => {
                        if self.pending_vector().is_none() {
                            self.waiting = true;
                        }
                    }
                    Spc::None => (),
                }
            } else {
                let v = Self::w_extend(wsz, self.ior_read(ior));
                self.regw(rh, v);
                self.flags_nz(v, false);
            }
            return Step::Ok;
        }

        // 7c: rH <-> memory; 7d: iorH <-> memory
        let rp = bits(w, 15, 11);
        let ri = w & 31;
        let addr = self.opval(rp);
        if store {
            let v = if io {
                Self::w_select(wsz, self.ior_read(rh))
            } else {
                Self::w_select(wsz, self.opval(rh))
            };
            if self.mem_write(h, addr, size, v) {
                self.ca_postmod(rp, ri, size);
            }
        } else if let Some(raw) = self.mem_read(h, addr, size) {
            self.ca_postmod(rp, ri, size);
            if io {
                // A plain sized write; spc as a destination is undefined
                self.ior_write(rh, raw, size);
            } else {
                let v = Self::w_extend(wsz, raw);
                self.regw(rh, v);
                self.flags_nz(v, false);
            }
        }
        Step::Ok
    }

    // ----- DAU

    /// The DAU flags of a result, and the clip-test history; with `affect_vu`, overflow
    /// saturates and underflow flushes to zero
    fn da_flags(&mut self, mut res: f64, affect_vu: bool) -> f64 {
        let (mut v, mut u) = (false, false);
        if affect_vu {
            if res.abs() > DSP32_MAX {
                v = true;
                res = if res < 0.0 { -DSP32_SAT } else { DSP32_SAT };
            } else if res != 0.0
                && if res > 0.0 {
                    res < DSP32_MIN_POS
                } else {
                    res > -DSP32_MIN_NEG
                }
            {
                // The ranges are asymmetric [IM §7.5.3.4]
                u = true;
                res = 0.0;
            }
        }
        let n = res < 0.0;
        // Without branches: these flags change all the time in signal processing code
        self.ps = (self.ps & !0xF0)
            | (u16::from(n) * PS_N)
            | (u16::from(res == 0.0) * PS_Z)
            | (u16::from(u) * PS_U)
            | (u16::from(v) * PS_V);
        // [IM Table 8-4]
        self.ctr = ((self.ctr << 1) | u8::from(n)) & 0x3F;
        if v || u {
            self.take_error(VEC_UV);
        }
        res
    }

    fn da_postmod(&mut self, p: usize, i: u32, size: u32) {
        match i & 7 {
            0 => (),
            6 => self.r[p] = self.r[p].wrapping_sub(size),
            7 => self.r[p] = self.r[p].wrapping_add(size),
            // r15-r19, unscaled
            i => self.r[p] = self.r[p].wrapping_add(self.r[14 + i as usize]),
        }
    }

    /// Reads an X or Y operand. The memory bits aren't interpreted here; an accumulator gives
    /// its value. None on a fault, its exception taken.
    /// `x_preg` is the X operand's pointer register when this is the Y operand
    /// of an instruction whose X is in memory: Y with p = 15 reads through it, as X's
    /// post-modify left it, and post-modifies it with its own I bits. That mirrors Z with
    /// p = 15; Apple's sin/cos and energy loops read their tables as X and Y this way.
    fn da_read(
        &mut self,
        h: &mut dyn DspHost,
        f: u32,
        size: u32,
        x_preg: Option<usize>,
    ) -> Option<DaOperand> {
        let (mut p, i) = (((f >> 3) & 15) as usize, f & 7);
        if p == 15
            && let Some(xp) = x_preg
        {
            p = xp;
        }
        // Register direct, or reserved
        if p == 0 || p == 15 {
            let acc = (i & 3) as usize;
            return Some(DaOperand {
                from_acc: true,
                acc,
                val: self.a[acc],
                ..Default::default()
            });
        }
        let ea = self.r[p];
        let raw = self.mem_read(h, ea, size)?;
        self.da_postmod(p, i, size);
        Some(DaOperand {
            raw,
            is_mem: true,
            ea,
            preg: p,
            ..Default::default()
        })
    }

    /// Whether the Z field stores. p = 1-14 stores through its own pointer register; p = 15
    /// through the Y operand's effective address, its I bits post-modifying Y's pointer, and
    /// not at all with an accumulator Y; p = 0 never.
    fn da_z_writes(z: u32, y: &DaOperand) -> bool {
        match (z >> 3) & 15 {
            0 => false,
            15 => y.is_mem,
            _ => true,
        }
    }

    fn da_store_z(&mut self, h: &mut dyn DspHost, z: u32, y: &DaOperand, size: u32, val: u32) {
        let (p, i) = (((z >> 3) & 15) as usize, z & 7);
        match p {
            0 => (),
            15 => {
                if y.is_mem && self.da_shadowed_write(h, y.ea, size, val) {
                    self.da_postmod(y.preg, i, size);
                }
            }
            _ => {
                if self.da_shadowed_write(h, self.r[p], size, val) {
                    self.da_postmod(p, i, size);
                }
            }
        }
    }

    /// The Z field's post-modification without the store: with dauc[6], the store of
    /// ifalt/ifaeq/ifagt is conditional, but the post-modifications are always done
    fn da_postmod_only(&mut self, z: u32, y: &DaOperand, size: u32) {
        let (p, i) = (((z >> 3) & 15) as usize, z & 7);
        match p {
            0 => (),
            15 => {
                if y.is_mem {
                    self.da_postmod(y.preg, i, size);
                }
            }
            _ => self.da_postmod(p, i, size),
        }
    }

    /// An operand of the multiplier: an accumulator gives its value of three instructions back
    /// [IM §4.4.2.2]
    fn da_float_mul(&self, o: &DaOperand) -> f64 {
        if o.from_acc {
            self.a_pipe[2][o.acc]
        } else {
            dsp32_to_f64(o.raw)
        }
    }

    fn da_float(o: &DaOperand) -> f64 {
        if o.from_acc {
            o.val
        } else {
            dsp32_to_f64(o.raw)
        }
    }

    /// Float to integer rounding [IM Table 8-3]: to nearest (ties up), down, or towards zero
    fn fp_round(&self, y: f64) -> f64 {
        match (self.dauc >> 4) & 3 {
            0 | 2 => (y + 0.5).floor(),
            1 => y.floor(),
            _ => y.trunc(),
        }
    }

    /// The special functions (format 5). The accumulators are numbers here, so oc, int16,
    /// int32 and ieee leave the number in aN rather than the hardware's bit pattern; the Z
    /// write has the right bits.
    fn exec_da_special(&mut self, h: &mut dyn DspHost, w: u32) -> Step {
        let g = bits(w, 26, 23);
        let n = bits(w, 22, 21) as usize;
        let yf = bits(w, 13, 7);
        let z = bits(w, 6, 0);
        let ysz = match g {
            G_IC => 1,
            G_FLOAT16 => 2,
            _ => 4,
        };
        let zsz = match g {
            G_OC => 1,
            G_INT16 => 2,
            _ => 4,
        };
        let Some(y) = self.da_read(h, yf, ysz, None) else {
            return Step::Ok;
        };
        let mut zw = Self::da_z_writes(z, &y);
        let mut res = self.a[n];
        let zbits;
        match g {
            // Byte to float, NZ00. From an accumulator, the top byte of its integer lane.
            G_IC => {
                let code = if y.from_acc {
                    (acc_lane_of(y.val) as u32 >> 24) & 0xFF
                } else {
                    y.raw & 0xFF
                };
                let conv = self.dauc & 15;
                let v = if conv & 4 != 0 {
                    f64::from(code)
                } else if conv & 1 != 0 {
                    alaw_decode(code)
                } else {
                    mulaw_decode(code)
                };
                res = self.da_flags(v, false);
                zbits = f64_to_dsp32(res);
            }
            // Float to byte, no flags
            G_OC => {
                let yv = Self::da_float(&y);
                let conv = self.dauc & 15;
                let code = if conv & 8 != 0 {
                    self.fp_round(yv).clamp(0.0, 255.0) as u32
                } else {
                    companded_encode(yv, conv & 2 != 0)
                };
                res = acc_int_lane((code << 24) as i32, yv);
                zbits = code;
            }
            G_FLOAT16 => {
                let iv = if y.from_acc {
                    (acc_lane_of(y.val) as u32 >> 16) as u16 as i16
                } else {
                    y.raw as u16 as i16
                };
                res = self.da_flags(f64::from(iv), false);
                zbits = f64_to_dsp32(res);
            }
            G_FLOAT32 => {
                let iv = if y.from_acc {
                    acc_lane_of(y.val)
                } else {
                    y.raw as i32
                };
                res = self.da_flags(f64::from(iv), false);
                zbits = f64_to_dsp32(res);
            }
            G_INT16 => {
                let yv = Self::da_float(&y);
                let iv = self.fp_round(yv).clamp(-32768.0, 32767.0) as i32;
                res = acc_int_lane(((iv as u32) << 16) as i32, yv);
                zbits = iv as u32 & 0xFFFF;
            }
            G_INT32 => {
                let yv = Self::da_float(&y);
                let iv = self.fp_round(yv).clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
                res = acc_int_lane(iv, yv);
                zbits = iv as u32;
            }
            // Float40 to float32, NZVU
            G_ROUND => {
                let q = f64_to_dsp32(Self::da_float(&y));
                res = self.da_flags(dsp32_to_f64(q), true);
                zbits = f64_to_dsp32(res);
            }
            // Conditional loads
            G_IFALT | G_IFAEQ | G_IFAGT => {
                let (an, az) = (self.ps & PS_N != 0, self.ps & PS_Z != 0);
                let cond = match g {
                    G_IFALT => an,
                    G_IFAEQ => az,
                    _ => !(an || az),
                };
                if cond {
                    res = Self::da_float(&y);
                }
                zbits = f64_to_dsp32(res);
                if zw && self.dauc & 0x40 != 0 && !cond {
                    self.da_postmod_only(z, &y, zsz);
                    zw = false;
                }
            }
            // DSP32 to IEEE, no flags
            G_IEEE => {
                let yv = Self::da_float(&y);
                zbits = ieee_bits(yv);
                res = yv;
            }
            // IEEE to DSP32, NZVU and NaN
            G_DSP => {
                let iw = if y.from_acc { ieee_bits(y.val) } else { y.raw };
                let (sgn, exp, mant) = (iw >> 31 != 0, (iw >> 23) & 0xFF, iw & 0x7F_FFFF);
                if exp == 255 {
                    // Infinities and NaNs [DSP page]
                    zbits = if sgn { 0x8000_00FF } else { 0x7FFF_FFFF };
                    res = dsp32_to_f64(zbits);
                    self.ps &= !0xF0;
                    if sgn {
                        self.ps |= PS_N;
                    }
                    if !sgn || mant != 0 {
                        self.ps |= PS_V;
                    }
                    self.ctr = ((self.ctr << 1) | u8::from(sgn)) & 0x3F;
                    if mant != 0 {
                        self.take_error(VEC_NAN);
                    }
                } else if exp == 0 {
                    // Zero and denormals: +0
                    res = 0.0;
                    self.ps = (self.ps & !0xF0) | PS_Z | if mant != 0 { PS_U } else { 0 };
                    self.ctr = (self.ctr << 1) & 0x3F;
                    zbits = 0;
                } else {
                    res = self.da_flags(f64::from(f32::from_bits(iw)), true);
                    zbits = f64_to_dsp32(res);
                }
            }
            // Reciprocal seed, NZU, V = 0: every bit but the sign inverted
            G_SEED => {
                let yb = if y.from_acc {
                    f64_to_dsp32(y.val)
                } else {
                    y.raw
                };
                let sb = yb ^ 0x7FFF_FFFF;
                res = self.da_flags(dsp32_to_f64(sb), false);
                zbits = sb;
            }
            // Reserved
            _ => return Step::Ok,
        }
        self.a[n] = res;
        if zw {
            self.da_store_z(h, z, &y, zsz, zbits);
        }
        Step::Ok
    }

    /// Multiply and accumulate (formats 1-4) [IM Table 4-2]
    fn exec_da(&mut self, h: &mut dyn DspHost, w: u32) -> Step {
        let fmt = bits(w, 31, 29);
        let m = bits(w, 28, 26) as usize;
        let n = bits(w, 22, 21) as usize;
        let xf = bits(w, 20, 14);
        let yf = bits(w, 13, 7);
        let zf = bits(w, 6, 0);
        // The signs before the adder operand and the product
        let fs = bits(w, 24, 24) != 0;
        let ss = bits(w, 23, 23) != 0;

        if fmt == 3 && m >= 6 {
            return self.exec_da_special(h, w);
        }
        // X, then Y [IM §8.2.6, Figure 8-12]
        let Some(x) = self.da_read(h, xf, 4, None) else {
            return Step::Ok;
        };
        let x_preg = x.is_mem.then_some(x.preg);
        let Some(y) = self.da_read(h, yf, 4, x_preg) else {
            return Step::Ok;
        };
        let zw = Self::da_z_writes(zf, &y);

        // The multiplier's inputs read accumulators three instructions stale, the adder's
        // live [IM §4.4.2.2]
        let constant = |m: usize| if m == 4 { 0.0 } else { 1.0 };
        let (adder, prod, tap) = if fmt == 1 && m == 6 {
            // FADD-TAP: aN = [-](Z=Y) {+,-} X
            (Self::da_float(&y), self.da_float_mul(&x), true)
        } else if fmt == 1 {
            // aN = [-]Y {+,-} {aM,0,1} * X
            let factor = if m <= 3 {
                self.a_pipe[2][m]
            } else {
                constant(m)
            };
            (Self::da_float(&y), factor * self.da_float_mul(&x), false)
        } else {
            // Formats 2 (tap) and 3 (store): aN = [-]{aM,0,1} {+,-} Y*X
            let adder = if m <= 3 { self.a[m] } else { constant(m) };
            (
                adder,
                self.da_float_mul(&y) * self.da_float_mul(&x),
                fmt == 2,
            )
        };
        let res = if fs { -adder } else { adder } + if ss { -prod } else { prod };
        let res = self.da_flags(res, true);
        self.a[n] = res;

        if zw {
            let zbits = if !tap {
                f64_to_dsp32(res)
            } else if y.from_acc {
                f64_to_dsp32(y.val)
            } else {
                y.raw
            };
            self.da_store_z(h, zf, &y, 4, zbits);
        }
        Step::Ok
    }

    // ----- execution

    /// The seven illegal patterns [IM §7.5.3.2]
    const fn is_illegal(op6: u32) -> bool {
        matches!(op6, 0x00 | 0x01 | 0x02 | 0x0F | 0x16 | 0x17 | 0x22)
    }

    fn exec_insn(&mut self, h: &mut dyn DspHost, w: u32) -> Step {
        let op6 = w >> 26;
        let addr = self.cur_insn;
        if Self::is_illegal(op6) {
            self.take_error(VEC_ILLOP);
            return Step::Ok;
        }
        if (1..=3).contains(&(w >> 29)) {
            return self.exec_da(h, w);
        }
        match op6 {
            // 3a: if (rM-- >= 0) goto: tests the old value, always decrements [GOTO-LOOP]
            0x03 => {
                let (rm, rb) = (bits(w, 25, 21), bits(w, 20, 16));
                let val = self.opval(rm);
                if (val as i32) >= 0 {
                    self.npc = self.opval(rb).wrapping_add(sext16(w));
                }
                self.regw(rm, val.wrapping_sub(1));
            }
            // 4a: call; rM gets the address after the latent instruction [CALL]
            0x04 => {
                let (rm, rb) = (bits(w, 25, 21), bits(w, 20, 16));
                let target = self.opval(rb).wrapping_add(sext16(w));
                self.regw(rm, addr.wrapping_add(8));
                self.npc = target;
            }
            // 5a/5b: rD = (size) rS3 + N, flags nzvc [ADD]
            0x05 | 0x25 => {
                let (rd, rs3) = (bits(w, 25, 21), bits(w, 20, 16));
                let w16 = op6 & 0x20 == 0;
                let res = self.alu_add(self.opval(rs3), sext16(w), 0, w16, true);
                self.regw(rd, res);
            }
            0x06 | 0x26 => {
                if bits(w, 25, 25) != 0 {
                    self.exec_alu_imm(w);
                } else {
                    self.exec_alu_reg(w);
                }
            }
            0x07 | 0x27 => return self.exec_move(h, w),
            // 0b/1b: if (COND) goto, nop, ireturn
            0x20 | 0x21 => {
                let (c, rb) = (bits(w, 26, 21), bits(w, 20, 16));
                if c == 1 && rb == 30 && w & 0xFFFF == 0 {
                    self.ireturn();
                } else if self.cond(c) {
                    self.npc = self.opval(rb).wrapping_add(sext16(w));
                }
            }
            // 3b/3c: do, dolock, doblock
            0x23 => {
                let isreg = bits(w, 25, 25) != 0;
                let (b, m) = (bits(w, 24, 24) != 0, bits(w, 23, 23) != 0);
                let mut k = bits(w, 17, 11);
                let count = if isreg {
                    (self.opval(w & 31) & 0x7FF) + 1
                } else {
                    bits(w, 10, 0) + 1
                };
                // b and m together are reserved
                if !(b && m) {
                    // doblock: a single instruction
                    if m {
                        k = 0;
                    }
                    self.do_active = true;
                    // dolock masks the interrupts
                    self.do_lock = b;
                    self.do_start = self.pc;
                    self.do_end = self.pc.wrapping_add(4 * k);
                    self.do_count = count;
                    // The body is k + 1 instructions; the back edge below counts this do too
                    self.do_left = k + 2;
                }
            }
            // 4b: rD = rS <<| N, N << 16 | rS, always long, flags nz [SHIFT-OR]
            0x24 => {
                let (rd, rs) = (bits(w, 25, 21), bits(w, 20, 16));
                let res = self.opval(rs) | ((w & 0xFFFF) << 16);
                self.flags_nz(res, false);
                self.regw(rd, res);
            }
            // 8a: goto rB + M
            0x28..=0x2F => {
                let rb = bits(w, 20, 16);
                let mm = (bits(w, 28, 21) << 16) | (w & 0xFFFF);
                self.npc = self.opval(rb).wrapping_add(mm);
            }
            // 8b: rD = (ushort24) M, no flags [SET24]
            0x30..=0x37 => {
                let rd = bits(w, 20, 16);
                self.regw(rd, (bits(w, 28, 21) << 16) | (w & 0xFFFF));
            }
            // 8c: call M (rM)
            0x38..=0x3F => {
                let rm = bits(w, 20, 16);
                self.regw(rm, addr.wrapping_add(8));
                self.npc = (bits(w, 28, 21) << 16) | (w & 0xFFFF);
            }
            _ => (),
        }
        Step::Ok
    }

    /// Runs one instruction slot
    pub fn step(&mut self, h: &mut dyn DspHost) -> Step {
        if self.level == Level::DoubleError {
            return Step::DoubleError;
        }
        // A slot of core time passes, run or asleep
        self.pin_tick();

        if self.waiting {
            if self.pending_vector().is_some() {
                // The instruction after waiti runs before the interrupt is taken [WAITI]
                self.waiting = false;
                self.int_defer = true;
            } else {
                // Asleep, the DAU pipeline keeps clocking
                self.latency_tick();
                return Step::Waiti;
            }
        }

        // Interrupts are taken at the base level only, never in the shadow of a delayed
        // branch [IM §7.5.1], in a dolock loop, or before an irsh replay
        if !self.int_defer
            && !self.irsh_pending
            && self.level == Level::Base
            && self.npc == self.pc.wrapping_add(4)
            && !(self.do_active && self.do_lock)
            && let Some(vn) = self.pending_vector()
        {
            self.take_interrupt(h, vn);
        }
        self.int_defer = false;

        let addr;
        let st = if self.irsh_pending {
            // The shadowed instruction is replayed; pc and npc already aim at pcsh
            self.irsh_pending = false;
            addr = self.irsh_addr;
            self.cur_insn = addr;
            self.prefetch_addr = 1;
            self.icount += 1;
            self.latency_tick();
            self.exec_insn(h, self.irsh)
        } else {
            addr = self.pc;
            self.cur_insn = addr;
            // The fetch bypasses the DA store shadow [IM §8.2.6]
            self.in_fetch = true;
            let w = self.mem_read(h, addr, 4);
            self.in_fetch = false;
            // A fault takes its exception
            let Some(w) = w else {
                return Step::Ok;
            };
            self.pc = self.npc;
            self.npc = self.pc.wrapping_add(4);
            self.icount += 1;
            self.latency_tick();
            // The prefetch of the next instruction, under the memory map in force now, before
            // this instruction can change it with a pcw write
            self.prefetch_addr = self.pc;
            match self.raw_read(h, self.pc, 4) {
                Some(next) => self.prefetch = next,
                None => self.prefetch_addr = 1,
            }
            self.exec_insn(h, w)
        };

        // The back edge of a do loop, after as many instructions as its body has [DO page].
        // The loop counts instructions, not addresses: Apple's HDLC transmitter branches from
        // the body to nops past its end, which make up the pass.
        if self.do_active {
            self.do_left -= 1;
            if self.do_left == 0 {
                self.do_count -= 1;
                if self.do_count == 0 {
                    self.do_active = false;
                } else {
                    self.do_left = self.do_end.wrapping_sub(self.do_start) / 4 + 1;
                    self.pc = self.do_start;
                    self.npc = self.do_start.wrapping_add(4);
                }
            }
        }
        st
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 64 KB of memory, and I/O that is a bus error
    struct Host(Vec<u8>);

    impl DspHost for Host {
        fn mem(&mut self) -> &mut [u8] {
            &mut self.0
        }

        fn io_read(&mut self, _addr: u32, _size: u32) -> Option<u32> {
            None
        }

        fn io_write(&mut self, _addr: u32, _val: u32, _size: u32) -> bool {
            false
        }
    }

    /// A DSP in processor mode, big-endian, with `code` at 0
    fn dsp(code: &[u32]) -> (Dsp3210, Host) {
        let mut h = Host(vec![0; 0x1_0000]);
        for (i, w) in code.iter().enumerate() {
            h.0[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        let mut d = Dsp3210::new();
        d.reset(0);
        d.pcw |= PCW_BIG;
        (d, h)
    }

    #[test]
    fn dsp32_format() {
        assert_eq!(dsp32_to_f64(0), 0.0);
        // 1.0 is 0.0 * 2^0 + 1: mantissa 0, exponent 128
        assert_eq!(f64_to_dsp32(1.0), 0x0000_0080);
        assert_eq!(dsp32_to_f64(0x0000_0080), 1.0);
        assert_eq!(dsp32_to_f64(f64_to_dsp32(-1.0)), -1.0);
        for v in [0.5, -0.75, 3.25, -1234.5, 1e-20, -6.0e30] {
            let back = dsp32_to_f64(f64_to_dsp32(v));
            assert!((back - v).abs() <= v.abs() * 1e-6, "{v} {back}");
        }
        // Saturated
        assert_eq!(f64_to_dsp32(1e300), 0x7FFF_FFFF);
        assert_eq!(f64_to_dsp32(-1e300), 0x8000_00FF);
    }

    #[test]
    fn frexp_matches_libm() {
        assert_eq!(frexp(8.0), (0.5, 4));
        assert_eq!(frexp(-3.0), (-0.75, 2));
        assert_eq!(frexp(1e-310).1, -1029);
        assert_eq!(ldexp(0.5, 4), 8.0);
    }

    #[test]
    fn integer_lane_round_trip() {
        for iv in [0, 1, -1, 12345, -987_654, i32::MAX, i32::MIN + 1] {
            let lane = acc_int_lane(iv, 1.0);
            assert_eq!(acc_lane_of(lane), iv, "{iv}");
        }
    }

    #[test]
    fn companding() {
        // Not $7F or $FF: both are a zero in µ-law
        for b in [0u32, 0x55, 0x80, 0x9A] {
            assert_eq!(companded_encode(mulaw_decode(b), false), b);
            assert_eq!(companded_encode(alaw_decode(b), true), b);
        }
    }

    /// set24 r1 = $1234, r2 = $10, then add: r3 = r1 + r2 with the 5b form, then a loop
    #[test]
    fn cau_add_and_loop() {
        // 8b: rD = M, op6 $30: bits 31-29 = 110, M bits 28-21 high, rD in 20-16
        let set24 = |rd: u32, m: u32| 0xC000_0000 | ((m >> 16) << 21) | (rd << 16) | (m & 0xFFFF);
        // 5b: rD = rS3 + N, long
        let addi = |rd: u32, rs: u32, n: u16| (0x25 << 26) | (rd << 21) | (rs << 16) | u32::from(n);
        // 3a: if (rM-- >= 0) goto rB + N
        let dbra = |rm: u32, n: u16| (0x03 << 26) | (rm << 21) | u32::from(n);
        let nop = 0x8000_0000;
        let (mut d, mut h) = dsp(&[
            set24(1, 0x1234),
            set24(2, 3),
            addi(3, 1, 0x10),
            // r4 += 1, again while r2-- >= 0 (3, 2, 1 and 0), with its latent nop
            addi(4, 4, 1),
            dbra(2, 12),
            nop,
            nop,
        ]);
        for _ in 0..19 {
            assert_eq!(d.step(&mut h), Step::Ok);
        }
        assert_eq!(d.pc, 28);
        assert_eq!(d.r[1], 0x1234);
        assert_eq!(d.r[3], 0x1244);
        assert_eq!(d.r[4], 5);
        assert_eq!(d.r[2], 0xFFFF_FFFE);
    }

    /// A do loop counts instructions: a branch from its body to past its end finishes the
    /// pass there, as Apple's HDLC transmitter does
    #[test]
    fn do_loop_counts_instructions() {
        let addi = |rd: u32, rs: u32, n: u16| (0x25 << 26) | (rd << 21) | (rs << 16) | u32::from(n);
        // 3b: do K, N: the next K + 1 instructions, N + 1 times
        let do_ = |k: u32, n: u32| (0x23 << 26) | (k << 11) | n;
        // goto pc + 8 + N
        let goto = |n: u16| 0x802F_0000 | u32::from(n);
        let nop = 0x8000_0000;
        let (mut d, mut h) = dsp(&[
            do_(3, 2),
            addi(4, 4, 1),
            // To 0x14, past the body's last instruction
            goto(4),
            nop,
            addi(5, 5, 1),
            // The fourth instruction of each pass
            nop,
            addi(6, 6, 1),
            nop,
        ]);
        for _ in 0..1 + 3 * 4 {
            d.step(&mut h);
        }
        assert!(!d.do_active);
        assert_eq!((d.r[4], d.r[5], d.r[6]), (3, 0, 0));
        d.step(&mut h);
        assert_eq!(d.r[6], 1);
    }

    /// Y with p = 15 reads through X's pointer register, after X's post-increment, and
    /// post-increments it again
    #[test]
    fn da_y_p15_follows_x() {
        // a1 = 0 + *r1++ * *(r1)++, no store: format 3, M = 4, N = 1
        let w = (3 << 29) | (4 << 26) | (1 << 21) | (0x0F << 14) | (0x7F << 7) | 0x07;
        let nop = 0x8000_0000;
        let (mut d, mut h) = dsp(&[w, nop, nop, nop, nop]);
        h.0[0x1000..0x1004].copy_from_slice(&f64_to_dsp32(2.0).to_be_bytes());
        h.0[0x1004..0x1008].copy_from_slice(&f64_to_dsp32(3.0).to_be_bytes());
        d.r[1] = 0x1000;
        for _ in 0..5 {
            d.step(&mut h);
        }
        assert_eq!(d.r[1], 0x1008);
        assert_eq!(d.a[1], 6.0);
    }

    #[test]
    fn illegal_opcode_calls_its_vector() {
        let (mut d, mut h) = dsp(&[0, 0x8000_0000]);
        d.r[22] = 0x100;
        d.step(&mut h);
        assert_eq!(d.level, Level::Error);
        assert_eq!(d.pc, 0x100 + 8 * VEC_ILLOP as u32);
    }

    #[test]
    fn waiti_wakes_on_an_interrupt() {
        // spc = (long) r0: waiti; 7b with W = long, store, ior 10
        let waiti = (0x27 << 26) | (1 << 24) | (6 << 21) | (1 << 10) | 10;
        let nop = 0x8000_0000u32;
        let (mut d, mut h) = dsp(&[waiti, nop, nop]);
        let vector = 0x200 + 8 * VEC_EXT1;
        h.0[vector..vector + 4].copy_from_slice(&nop.to_be_bytes());
        d.emr = 1 << VEC_EXT1;
        d.r[22] = 0x200;
        assert_eq!(d.step(&mut h), Step::Ok);
        assert_eq!(d.step(&mut h), Step::Waiti);
        d.ext_pulse(VEC_EXT1, 4);
        // The instruction after waiti, then the interrupt
        assert_eq!(d.step(&mut h), Step::Ok);
        d.step(&mut h);
        assert_eq!(d.level, Level::Interrupt);
        assert_eq!(d.cur_insn, 0x200 + 8 * VEC_EXT1 as u32);
    }

    #[test]
    fn asleep_steady_once_the_pulses_are_over() {
        let waiti = (0x27 << 26) | (1 << 24) | (6 << 21) | (1 << 10) | 10;
        let (mut d, mut h) = dsp(&[waiti]);
        d.step(&mut h);
        assert_eq!(d.step(&mut h), Step::Waiti);
        // A pulse on a masked pin doesn't wake it, but changes the pins while it lasts
        d.ext_pulse(VEC_EXT1, 4);
        assert!(!d.asleep_steady());
        for _ in 0..8 {
            assert_eq!(d.step(&mut h), Step::Waiti);
        }
        assert!(d.asleep_steady());
        // An interrupt that would wake it
        d.emr = 1 << VEC_TIMER;
        d.request_interrupt(VEC_TIMER);
        assert!(!d.asleep_steady());
    }
}
