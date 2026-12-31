//! A GeoPort Telecom Adapter on the modem port
//!
//! The adapter (the "pod") is a phone line interface whose modem is software: Apple's GeoPort
//! drivers stream the line's samples through the SCC, and on the Quadra 840AV the DSP3210 does
//! the modem's work. Emulated here is what the drivers need to find the adapter and start its
//! stream; there is no phone line behind it, so the line is silent.
//!
//! - DTR rising wakes the adapter, which answers with its ID packet: sync A5 5A, the ID 0001 (the
//!   original adapter), a second word whose low byte the adapter handler takes as a mode (2 to
//!   5), and the sum of the four bytes less one. The driver reads it either by DMA or by polling
//!   RR0, so the packet goes out 1 ms after the receiver switches to DMA, or at the first poll.
//! - A5 from the Mac, while the adapter is awake, starts the stream. The adapter clocks it, both
//!   ways, at 19200 bytes a second; DTR falling ends it.
//! - The adapter tells the 840AV it is there on the DSP's BIO3 pin (see `DspPort::set_pins()`).

use serde::{Deserialize, Serialize};

use crate::tickable::Ticks;

/// The ID packet, for the original adapter
const ID_PACKET: [u8; 7] = {
    // Mode 4: 4-byte frames, a sample each way at 8 kHz
    let id = [0x00, 0x01, 0x00, 0x04];
    let sum = 0xFFu8
        .wrapping_add(id[0])
        .wrapping_add(id[1])
        .wrapping_add(id[2])
        .wrapping_add(id[3]);
    [0xA5, 0x5A, id[0], id[1], id[2], id[3], sum]
};

/// Bytes a second of the stream, each way
const STREAM_RATE: Ticks = 32000;

/// Bytes the receiver may hold before the adapter waits for the Mac to take them
const RX_ROOM: usize = 16;

/// Bytes the adapter's clock lets out that the Mac hasn't sent yet, at most, before the
/// Mac's stream comes
const TX_CREDIT_MAX: u32 = 64;

/// The same once the Mac sends its stream: a second. When the machine falls behind, the
/// frames and the bytes they are due catch up at once, and the Mac's DMA must take all of
/// them, or its block switches would move in the frames, to where the DSP writes.
const TX_CREDIT_LATE: u32 = STREAM_RATE as u32;

/// The ID packet, waiting for the driver to look for it, or when it goes out
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Reply {
    Unread,
    At(Ticks),
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GeoPortAdapter {
    /// DTR is high
    awake: bool,
    reply: Option<Reply>,
    /// When the stream's next byte is due, while it runs
    stream: Option<Ticks>,
    tx_credit: u32,
    #[serde(skip)]
    phase: u32,
    /// Where the next byte from the Mac falls in its frame, once the stream's sync is past
    #[serde(skip)]
    tx_pos: Option<u8>,
    #[serde(skip)]
    tx_hi: u8,
    #[serde(skip)]
    line: Line,
    /// The Mac's sound frames clock the stream: the last frame's time, the time between
    /// frames, the bytes due by the last frame, and the bytes made due since the stream began
    #[serde(skip)]
    frame_at: Option<Ticks>,
    #[serde(skip)]
    frame_period: Ticks,
    #[serde(skip)]
    frame_target: u64,
    #[serde(skip)]
    made_due: u64,
    /// Bytes due that the receiver had no room for yet
    #[serde(skip)]
    rx_pending: u32,
    /// When the adapter last sent and took bytes: the place in its frame of a block switch
    #[serde(skip)]
    last_tick: Ticks,
    /// Moving the DMA's block switches to their places in the sound frames
    #[serde(skip)]
    switches: Switches,
    /// Bytes of the adapter's clock that let none out of the Mac, to move its switches later
    #[serde(skip)]
    tx_hold: u32,
}

/// Where the receive blocks of the stream's DMA switch in a sound frame: 9 ms in. The DSP
/// reads the block done before the frame, mostly at once, but busy (training a modem) as
/// late as some 7.5 ms in; and the switch must come before the next frame.
const RX_SWITCH_AT: u64 = 288;

/// Where the transmit blocks switch: as a frame begins. The DSP writes the next block
/// anywhere in the frame, as soon as the modem code gets to it, so the DMA sends the block
/// of the frame before while the DSP fills the other.
const TX_SWITCH_AT: u64 = 0;

/// Receive blocks to let by before moving the switches: the stream comes onto the frame
/// clock only after its first frames
const SWITCH_SETTLE: u32 = 50;

/// Where the DMA's block switches fall in the frames depends on when the driver started
/// it; the adapter moves them once, after the stream settled
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Switches {
    /// No receive block yet since the stream began
    #[default]
    Settling,
    /// Receive blocks since the stream began, and where in its frame the last one switched
    Counting {
        blocks: u32,
        last: u64,
    },
    /// The receive switches moved; receive blocks since, before the transmit switches move
    RxMoved {
        blocks: u32,
    },
    Done,
}

/// Bytes of the stream in a sound frame, each way: 80 frames of 4 bytes
const FRAME_BYTES: u64 = 320;

/// How far the stream's bytes run behind the sound frames. The DSP refills the block the
/// PSC's DMA sends from at each frame; this many bytes behind, the DMA never takes a block
/// the DSP is still writing (found by testing two machines on one line).
const FRAME_PHASE: u64 = 36;

/// Samples of delay on a call, 120 ms: the far end's samples wait in the inbox until it holds
/// this many, for the two emulators, each paced by its own sound output, run in bursts
const LINE_DELAY: usize = 960;

/// The most the inbox holds, 0.5 s
const LINE_INBOX_MAX: usize = 4000;

/// The UDP ports on 127.0.0.1 the lines listen on, each taking the first one free: a line that
/// has dialled calls the others, and the first that isn't on a call answers. Any number dialled
/// reaches another emulator on this computer whose modem is listening.
const EXCHANGE_PORTS: std::ops::Range<u16> = 47_360..47_376;

/// Samples of audio in a datagram, 5 ms
const DATAGRAM_SAMPLES: usize = 40;

/// The datagrams between lines: a magic, a kind, and for audio the samples, 16-bit LE
const MAGIC: [u8; 4] = *b"SnwL";
const MSG_CALL: u8 = 1;
const MSG_ACCEPT: u8 = 2;
const MSG_AUDIO: u8 = 3;
const MSG_HANGUP: u8 = 4;

/// What a line heard from the exchange
#[derive(Debug, PartialEq, Eq)]
enum Signal {
    Call(std::net::SocketAddr),
    Accept(std::net::SocketAddr),
    Hangup,
}

/// A line's connection to the other lines
#[derive(Debug)]
struct Exchange {
    ports: std::ops::Range<u16>,
    /// Bound once the line is in use; None after a failed try
    socket: Option<Option<std::net::UdpSocket>>,
    peer: Option<std::net::SocketAddr>,
    /// Samples from the far end
    inbox: std::collections::VecDeque<i16>,
    /// The inbox has filled to its delay: samples are taken from it
    primed: bool,
    /// Samples for the far end, sent a datagram at a time
    outbox: Vec<i16>,
    /// What came in besides audio, for the line
    signals: Vec<Signal>,
}

impl Default for Exchange {
    fn default() -> Self {
        Self {
            ports: EXCHANGE_PORTS,
            socket: None,
            peer: None,
            inbox: std::collections::VecDeque::new(),
            primed: false,
            outbox: Vec::new(),
            signals: Vec::new(),
        }
    }
}

impl Exchange {
    fn socket(&mut self) -> Option<&std::net::UdpSocket> {
        let ports = self.ports.clone();
        self.socket
            .get_or_insert_with(|| {
                let s = ports.into_iter().find_map(|p| {
                    std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, p)).ok()
                });
                match &s {
                    Some(s) if s.set_nonblocking(true).is_ok() => {
                        log::info!("GeoPort line: on the exchange at {:?}", s.local_addr());
                    }
                    _ => log::warn!("GeoPort line: no exchange port free"),
                }
                s
            })
            .as_ref()
    }

    fn send(&mut self, to: std::net::SocketAddr, kind: u8, samples: &[i16]) {
        let Some(sock) = self.socket() else {
            return;
        };
        let mut msg = Vec::with_capacity(5 + 2 * samples.len());
        msg.extend_from_slice(&MAGIC);
        msg.push(kind);
        for v in samples {
            msg.extend_from_slice(&v.to_le_bytes());
        }
        let _ = sock.send_to(&msg, to);
    }

    /// Calls every other line
    fn call(&mut self) {
        let Some(me) = self.socket().and_then(|s| s.local_addr().ok()) else {
            return;
        };
        for p in self.ports.clone() {
            if p != me.port() {
                self.send((std::net::Ipv4Addr::LOCALHOST, p).into(), MSG_CALL, &[]);
            }
        }
    }

    fn connect(&mut self, peer: std::net::SocketAddr) {
        self.peer = Some(peer);
        self.inbox.clear();
        self.primed = false;
        self.outbox.clear();
    }

    fn hang_up(&mut self) {
        if let Some(peer) = self.peer.take() {
            self.send(peer, MSG_HANGUP, &[]);
        }
    }

    /// Takes what came in: audio from the far end goes in the inbox, the rest in `signals`
    fn poll(&mut self) {
        let out = &mut self.signals;
        let mut buf = [0u8; 2048];
        let Some(Some(sock)) = &self.socket else {
            return;
        };
        while let Ok((n, from)) = sock.recv_from(&mut buf) {
            let msg = &buf[..n];
            if n < 5 || msg[..4] != MAGIC {
                continue;
            }
            match msg[4] {
                MSG_CALL => out.push(Signal::Call(from)),
                MSG_ACCEPT => out.push(Signal::Accept(from)),
                MSG_HANGUP if self.peer == Some(from) => {
                    self.peer = None;
                    out.push(Signal::Hangup);
                }
                MSG_AUDIO if self.peer == Some(from) => {
                    self.inbox.extend(
                        msg[5..]
                            .chunks_exact(2)
                            .map(|b| i16::from_le_bytes([b[0], b[1]])),
                    );
                    if self.inbox.len() > LINE_INBOX_MAX {
                        log::warn!(
                            "GeoPort line: {} samples from the far end dropped",
                            self.inbox.len() - LINE_INBOX_MAX
                        );
                    }
                    while self.inbox.len() > LINE_INBOX_MAX {
                        self.inbox.pop_front();
                    }
                }
                _ => (),
            }
        }
    }

    /// A sample from this end
    fn put(&mut self, v: i16) {
        let Some(peer) = self.peer else {
            return;
        };
        self.outbox.push(v);
        if self.outbox.len() >= DATAGRAM_SAMPLES {
            let samples = std::mem::take(&mut self.outbox);
            self.send(peer, MSG_AUDIO, &samples);
        }
    }

    /// A sample from the far end, LINE_DELAY behind. With none there, the far end fell
    /// behind: the line is the two machines' clock, as a real line's samples are the two
    /// modems', so this end waits for it: a window that stalls pauses the other, and neither
    /// end makes up or drops samples, which the modems would hear as a dropout. The samples on
    /// the way both ways stay twice the delay, so the two ends never wait for each other at
    /// once. Only a far end stopped for LINE_WAIT, paused or closed, gets silence.
    fn take(&mut self) -> i16 {
        const LINE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
        if !self.primed {
            if self.inbox.len() < LINE_DELAY {
                return 0;
            }
            self.primed = true;
        }
        if self.inbox.is_empty() && self.peer.is_some() {
            let until = std::time::Instant::now() + LINE_WAIT;
            while self.inbox.is_empty() && self.peer.is_some() && std::time::Instant::now() < until
            {
                std::thread::sleep(std::time::Duration::from_micros(200));
                self.poll();
            }
        }
        self.inbox.pop_front().unwrap_or_else(|| {
            // The far end is gone or stopped: wait for the delay to fill again
            if self.peer.is_some() {
                log::warn!(
                    "GeoPort line: no samples from the far end for {:?}",
                    LINE_WAIT
                );
            }
            self.primed = false;
            0
        })
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.hang_up();
    }
}

/// The phone line behind the adapter: a dial tone until the modem dials, then ringback until
/// another line answers
#[derive(Debug)]
struct Line {
    exchange: Exchange,
    state: LineState,
    /// Samples since the state began
    t: u32,
    dtmf: Dtmf,
    /// The rx frame being sent: its sample
    sample: u16,
    noise: u32,
    echo: std::collections::VecDeque<i16>,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            exchange: Exchange::default(),
            state: LineState::default(),
            t: 0,
            dtmf: Dtmf::default(),
            sample: 0,
            noise: 1,
            echo: std::collections::VecDeque::new(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum LineState {
    #[default]
    DialTone,
    /// Digits have come; ringback starts when they stop
    Dialling,
    Ringback,
    /// Put through to another line
    Connected,
    /// The far end hung up
    Silent,
}

/// Samples a second on the line
const LINE_RATE: u32 = 8000;

impl Line {
    fn tone(t: u32, f1: f64, f2: f64) -> i16 {
        let t = f64::from(t) / f64::from(LINE_RATE);
        let v = ((2.0 * std::f64::consts::PI * f1 * t).sin()
            + (2.0 * std::f64::consts::PI * f2 * t).sin())
            * 4000.0;
        v as i16
    }

    /// The next sample to the Mac, with the echo and the faint noise of a real line: the
    /// modem's software measures the line's levels, and a level of exactly 0 hangs its DSP
    /// code
    fn next(&mut self) -> i16 {
        const NOISE: i32 = 128;
        let v = self.next_clean();
        // The hybrid's echo of what the Mac sends, 1 ms on, at -20 dB
        let echo = self
            .echo
            .get(self.echo.len().wrapping_sub(8))
            .copied()
            .unwrap_or(0)
            / 10;
        self.noise = self.noise.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let n = ((((self.noise >> 16) & 0xFFFF) as i32 * (2 * NOISE + 1)) >> 16) - NOISE;
        v.saturating_add(echo).saturating_add(n as i16)
    }

    /// What came from the exchange, every datagram's worth of samples
    fn poll(&mut self) {
        // On the exchange from the first sample, to be called
        self.exchange.socket();
        if !(self.t as usize).is_multiple_of(DATAGRAM_SAMPLES) {
            return;
        }
        self.exchange.poll();
        for sig in std::mem::take(&mut self.exchange.signals) {
            match (sig, self.state) {
                // Answered when not on a call
                (Signal::Call(from), LineState::DialTone | LineState::Silent) => {
                    log::info!("GeoPort line: a call from {}, put through", from);
                    self.exchange.connect(from);
                    self.exchange.send(from, MSG_ACCEPT, &[]);
                    self.state = LineState::Connected;
                }
                (Signal::Accept(from), LineState::Ringback) => {
                    log::info!("GeoPort line: {} answered", from);
                    self.exchange.connect(from);
                    self.state = LineState::Connected;
                }
                // A second line answered too late
                (Signal::Accept(from), _) if self.exchange.peer != Some(from) => {
                    self.exchange.send(from, MSG_HANGUP, &[]);
                }
                (Signal::Hangup, _) => {
                    log::info!("GeoPort line: the far end hung up");
                    self.state = LineState::Silent;
                }
                _ => (),
            }
        }
    }

    fn next_clean(&mut self) -> i16 {
        self.t = self.t.wrapping_add(1);
        self.poll();
        match self.state {
            LineState::Connected => self.exchange.take(),
            LineState::Silent => 0,
            LineState::DialTone => Self::tone(self.t, 350.0, 440.0),
            LineState::Dialling => {
                // 3 s after the last digit, the far end rings
                if self.dtmf.since_digit > 3 * LINE_RATE {
                    log::info!("GeoPort line: dialled {}", self.dtmf.digits);
                    self.state = LineState::Ringback;
                    self.t = 0;
                }
                0
            }
            // 2 s on, 4 s off; each ring calls the other lines again
            LineState::Ringback => {
                let ring = self.t % (6 * LINE_RATE);
                if ring == 1 {
                    self.exchange.call();
                }
                if ring < 2 * LINE_RATE {
                    Self::tone(self.t, 440.0, 480.0)
                } else {
                    0
                }
            }
        }
    }

    /// A sample from the Mac
    fn heard(&mut self, v: i16) {
        self.echo.push_back(v);
        if self.echo.len() > 8 {
            self.echo.pop_front();
        }
        if self.state == LineState::Connected {
            self.exchange.put(v);
            return;
        }
        if let Some(d) = self.dtmf.feed(v) {
            log::debug!("GeoPort line: digit {}", d);
            if self.state == LineState::DialTone {
                self.state = LineState::Dialling;
                self.t = 0;
            }
        }
    }
}

/// A DTMF detector: Goertzel filters over blocks of 205 samples
#[derive(Debug, Default)]
struct Dtmf {
    block: Vec<i16>,
    /// The digit the last block heard, and the one before
    last: Option<char>,
    held: Option<char>,
    digits: String,
    since_digit: u32,
}

impl Dtmf {
    const N: usize = 205;
    const LOW: [f64; 4] = [697.0, 770.0, 852.0, 941.0];
    const HIGH: [f64; 4] = [1209.0, 1336.0, 1477.0, 1633.0];
    const KEYS: [[char; 4]; 4] = [
        ['1', '2', '3', 'A'],
        ['4', '5', '6', 'B'],
        ['7', '8', '9', 'C'],
        ['*', '0', '#', 'D'],
    ];

    /// The power of a tone in the block, as a share of the mean square
    fn power(x: &[i16], f: f64) -> f64 {
        let k = 2.0 * (2.0 * std::f64::consts::PI * f / f64::from(LINE_RATE)).cos();
        let (mut a, mut b) = (0.0, 0.0);
        for &v in x {
            let n = f64::from(v) + k * a - b;
            b = a;
            a = n;
        }
        let n = x.len() as f64;
        2.0 * (k * a).mul_add(-b, a.mul_add(a, b * b)) / (n * n)
    }

    /// Takes a sample; returns a digit when one starts
    fn feed(&mut self, v: i16) -> Option<char> {
        self.since_digit = self.since_digit.saturating_add(1);
        self.block.push(v);
        if self.block.len() < Self::N {
            return None;
        }
        let x = std::mem::take(&mut self.block);
        let ms = x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / x.len() as f64;
        let best = |fs: &[f64; 4]| {
            fs.iter()
                .enumerate()
                .map(|(i, &f)| (i, Self::power(&x, f)))
                .fold((0, 0.0), |m, p| if p.1 > m.1 { p } else { m })
        };
        let (lo, plo) = best(&Self::LOW);
        let (hi, phi) = best(&Self::HIGH);
        let now =
            (ms > 300.0 * 300.0 && plo + phi > 0.25 * ms && plo > 0.08 * ms && phi > 0.08 * ms)
                .then_some(Self::KEYS[lo][hi]);
        let prev = self.last;
        self.last = now;
        // Two blocks alike make a digit; a gap between digits
        if let Some(d) = now
            && now == prev
            && self.held != now
        {
            self.held = now;
            self.since_digit = 0;
            self.digits.push(d);
            return now;
        }
        if now.is_none() && prev.is_none() {
            self.held = None;
        }
        None
    }
}

impl GeoPortAdapter {
    /// A byte of the stream from the Mac: frames of a 16-bit big-endian sample and two
    /// control bytes, after a 5A
    fn stream_byte(&mut self, val: u8) {
        match self.tx_pos {
            None => {
                if val == 0x5A {
                    self.tx_pos = Some(0);
                }
            }
            Some(pos) => {
                match pos {
                    2 => self.tx_hi = val,
                    3 => self.line.heard(i16::from_be_bytes([self.tx_hi, val])),
                    _ => (),
                }
                self.tx_pos = Some((pos + 1) % 4);
            }
        }
    }
}

impl GeoPortAdapter {
    /// DTR, the adapter's wake-up line
    pub fn dtr(&mut self, high: bool) {
        if high && !self.awake {
            self.reply = Some(Reply::Unread);
        } else if !high {
            self.stream = None;
            self.tx_credit = 0;
            // The modem let go of the line
            self.line.exchange.hang_up();
            // A wake-up nobody looked at goes unanswered
            if self.reply == Some(Reply::Unread) {
                self.reply = None;
            }
        }
        self.awake = high;
    }

    /// The receiver went to DMA: the ID packet follows 1 ms on
    pub fn rx_dma(&mut self, now: Ticks, frequency: Ticks) {
        if self.reply == Some(Reply::Unread) {
            self.reply = Some(Reply::At(now + frequency / 1000));
        }
    }

    /// Whether the stream of the phone line runs
    pub fn streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// The receiver came on: the stream goes on from the start of a frame
    pub fn rx_on(&mut self) {
        self.phase = self.phase.div_ceil(4) * 4 % 32000;
    }

    /// The driver polls RR0: the ID packet comes now
    pub fn rx_poll(&mut self, now: Ticks) {
        if self.awake && self.reply == Some(Reply::Unread) {
            self.reply = Some(Reply::At(now));
        }
    }

    /// A byte from the Mac
    pub fn tx(&mut self, val: u8, now: Ticks) {
        if self.stream.is_some() {
            self.stream_byte(val);
        } else if self.awake && val == 0xA5 {
            self.stream = Some(now);
            self.made_due = 0;
            self.rx_pending = 0;
            self.switches = Switches::default();
            self.tx_hold = 0;
            self.tx_pos = None;
            self.line = Line::default();
        }
    }

    /// Whether the adapter's clock lets one more byte out of the Mac
    pub fn take_tx_credit(&mut self) -> bool {
        let ok = self.tx_credit > 0;
        self.tx_credit = self.tx_credit.saturating_sub(1);
        ok
    }

    /// Where in its sound frame the adapter's last tick fell, in bytes of the stream
    fn place_in_frame(&self) -> Option<u64> {
        let at = self.frame_at?;
        let period = i128::from(self.frame_period);
        if period == 0 {
            return None;
        }
        let into = (i128::from(self.last_tick) - i128::from(at)).rem_euclid(period);
        Some((into * i128::from(FRAME_BYTES) / period) as u64)
    }

    /// The PSC's DMA of the stream switched blocks, of the receiver or the transmitter. The
    /// adapter's clock has no tie to the frames, so the switches fall where the driver's DMA
    /// happened to start; once the stream settled, the adapter sends the bytes of a few frames
    /// at once to bring the receive switches to RX_SWITCH_AT, then gives the transmitter more
    /// or less of its clock, by the nearer way, to bring its switches to TX_SWITCH_AT.
    pub fn block_switch(&mut self, tx: bool) {
        if self.stream.is_none() {
            return;
        }
        let Some(at) = self.place_in_frame() else {
            return;
        };
        self.switches = match (self.switches, tx) {
            (Switches::Settling, false) => Switches::Counting {
                blocks: 1,
                last: at,
            },
            (Switches::Counting { blocks, last }, false) => {
                if blocks + 1 >= SWITCH_SETTLE && at.abs_diff(last) <= 4 {
                    self.rx_pending +=
                        ((at + FRAME_BYTES - RX_SWITCH_AT) % FRAME_BYTES) as u32 & !3;
                    Switches::RxMoved { blocks: 0 }
                } else {
                    Switches::Counting {
                        blocks: blocks + 1,
                        last: at,
                    }
                }
            }
            (Switches::RxMoved { blocks }, false) => Switches::RxMoved { blocks: blocks + 1 },
            (Switches::RxMoved { blocks }, true) if blocks >= 2 => {
                let d = ((at + FRAME_BYTES - TX_SWITCH_AT) % FRAME_BYTES) as u32;
                if d > FRAME_BYTES as u32 / 2 {
                    self.tx_hold += (FRAME_BYTES as u32 - d) & !3;
                } else {
                    self.tx_credit += d & !3;
                }
                Switches::Done
            }
            (s, _) => s,
        };
    }

    /// A sound frame of the Mac began: the stream runs on the sound clock
    pub fn frame(&mut self, now: Ticks) {
        if let Some(last) = self.frame_at {
            let p = now - last;
            // A frame that comes late (the sound engine stopped) doesn't set the period
            if self.frame_period == 0 || p < 2 * self.frame_period {
                self.frame_period = p;
            }
            self.frame_target += FRAME_BYTES;
        }
        self.frame_at = Some(now);
    }

    /// The bytes due by `now` from the frame clock, FRAME_PHASE bytes behind the frames
    fn frame_due(&self, now: Ticks) -> Option<u64> {
        let at = self.frame_at?;
        if self.frame_period == 0 {
            return None;
        }
        let shift = (u128::from(FRAME_PHASE) * self.frame_period as u128 / u128::from(FRAME_BYTES))
            as Ticks;
        let (base, since) = if now - at >= shift {
            (self.frame_target, now - at - shift)
        } else {
            (
                self.frame_target.saturating_sub(FRAME_BYTES),
                now - at + self.frame_period - shift,
            )
        };
        let into = (since as u128 * FRAME_BYTES as u128 / self.frame_period as u128) as u64;
        Some(base + into.min(FRAME_BYTES))
    }

    /// Passes the time: returns what the adapter sends. `rx_held` is what the receiver holds.
    pub fn tick(&mut self, now: Ticks, frequency: Ticks, rx_held: usize) -> Vec<u8> {
        self.last_tick = now;
        let mut out = Vec::new();
        if let Some(Reply::At(at)) = self.reply
            && now >= at
        {
            self.reply = None;
            out.extend_from_slice(&ID_PACKET);
        }
        let framed = self.frame_due(now);
        if let Some(next) = self.stream.as_mut() {
            let step = frequency / STREAM_RATE;
            let mut due = 0;
            if let Some(target) = framed {
                if self.made_due == 0 {
                    self.made_due = target.max(1);
                }
                due = target.saturating_sub(self.made_due) as u32;
                self.made_due += u64::from(due);
                *next = now;
            } else {
                while *next + step <= now {
                    *next += step;
                    due += 1;
                }
            }
            let max = if self.tx_pos.is_some() {
                TX_CREDIT_LATE
            } else {
                TX_CREDIT_MAX
            };
            let held = self.tx_hold.min(due);
            self.tx_hold -= held;
            self.tx_credit = (self.tx_credit + due - held).min(max);
            // The line: 4-byte frames at 8 kHz, the other channel's sample (silent), then
            // the line's, 16-bit big-endian
            let room = RX_ROOM.saturating_sub(rx_held + out.len());
            self.rx_pending += due;
            let n = room.min(self.rx_pending as usize);
            self.rx_pending -= n as u32;
            for _ in 0..n {
                if self.phase.is_multiple_of(4) {
                    self.line.sample = self.line.next() as u16;
                }
                let w = self.line.sample;
                out.push(match self.phase % 4 {
                    2 => (w >> 8) as u8,
                    3 => w as u8,
                    _ => 0,
                });
                self.phase = (self.phase + 1) % 32000;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hears_dtmf_digits() {
        let mut line = Line::default();
        let mut t = 0;
        for d in "1234567890".chars() {
            let (r, c) = (0..16)
                .map(|i| (i / 4, i % 4))
                .find(|&(r, c)| Dtmf::KEYS[r][c] == d)
                .unwrap();
            for _ in 0..800 {
                line.heard(Line::tone(t, Dtmf::LOW[r], Dtmf::HIGH[c]));
                t += 1;
            }
            for _ in 0..800 {
                line.heard(0);
                t += 1;
            }
        }
        assert_eq!(line.dtmf.digits, "1234567890");
        assert_eq!(line.state, LineState::Dialling);
        // The dial tone isn't a digit
        let mut line = Line::default();
        for t in 0..8000 {
            line.heard(Line::tone(t, 350.0, 440.0));
        }
        assert!(line.dtmf.digits.is_empty());
    }

    /// A line that dialled reaches another through the exchange, and they hear each other
    #[test]
    fn a_call_through_the_exchange() {
        let ports = 47_390..47_392;
        let mut a = Line::default();
        let mut b = Line::default();
        a.exchange.ports = ports.clone();
        b.exchange.ports = ports;
        // B listens; A has dialled
        b.next_clean();
        a.state = LineState::Dialling;
        a.dtmf.since_digit = 4 * LINE_RATE;
        // Datagrams take a moment, even on this computer
        let pause = |i: u32| {
            if (i as usize).is_multiple_of(DATAGRAM_SAMPLES) {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        };
        for i in 0..LINE_RATE {
            a.next_clean();
            b.next_clean();
            pause(i);
        }
        assert_eq!(
            (a.state, b.state),
            (LineState::Connected, LineState::Connected)
        );
        // A talks: B hears it, LINE_DELAY on
        let mut heard = 0;
        for i in 0..LINE_RATE / 2 {
            a.heard(1000);
            a.next_clean();
            if b.next_clean() == 1000 {
                heard += 1;
            }
            pause(i);
        }
        assert!(heard > 2000, "{heard}");
        // A hangs up
        a.exchange.hang_up();
        for i in 0..LINE_RATE / 10 {
            b.next_clean();
            pause(i);
        }
        assert_eq!(b.state, LineState::Silent);
    }

    const FREQ: Ticks = 3_686_400;

    #[test]
    fn id_packet_checksum() {
        assert_eq!(ID_PACKET, [0xA5, 0x5A, 0x00, 0x01, 0x00, 0x04, 0x04]);
    }

    #[test]
    fn answers_dtr_when_the_driver_reads() {
        let mut pod = GeoPortAdapter::default();
        assert!(pod.tick(0, FREQ, 0).is_empty());
        pod.dtr(true);
        // Not before the driver looks
        assert!(pod.tick(1000, FREQ, 0).is_empty());
        pod.rx_dma(1000, FREQ);
        assert!(pod.tick(1001, FREQ, 0).is_empty());
        assert_eq!(pod.tick(1000 + FREQ / 1000, FREQ, 0), ID_PACKET);
        // Once
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
    }

    #[test]
    fn polled_reply_and_no_reply_unread() {
        let mut pod = GeoPortAdapter::default();
        pod.dtr(true);
        pod.rx_poll(5);
        assert_eq!(pod.tick(5, FREQ, 0), ID_PACKET);
        pod.dtr(false);
        pod.dtr(true);
        pod.dtr(false);
        pod.rx_poll(10);
        pod.rx_dma(10, FREQ);
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
    }

    #[test]
    fn stream_runs_from_a5_until_dtr_falls() {
        let mut pod = GeoPortAdapter::default();
        pod.tx(0xA5, 0);
        assert!(pod.tick(FREQ, FREQ, 0).is_empty());
        pod.dtr(true);
        pod.rx_poll(0);
        pod.tick(0, FREQ, 0);
        pod.tx(0xA5, 0);
        let step = FREQ / STREAM_RATE;
        assert_eq!(pod.tick(step * 4, FREQ, 0).len(), 4);
        assert!(pod.take_tx_credit());
        // The receiver is full: the adapter waits
        assert!(pod.tick(step * 8, FREQ, RX_ROOM).is_empty());
        pod.dtr(false);
        assert!(!pod.take_tx_credit());
        assert!(pod.tick(step * 100, FREQ, 0).is_empty());
    }

    /// On the sound clock, a frame of the Mac's sound brings 80 4-byte frames of the line
    #[test]
    fn stream_runs_on_the_sound_frames() {
        const P: Ticks = FREQ / 100;
        let mut pod = GeoPortAdapter::default();
        pod.dtr(true);
        pod.rx_poll(0);
        pod.tick(0, FREQ, 0);
        pod.tx(0xA5, 0);
        let mut per_frame = vec![];
        for f in 0..4 {
            pod.frame(f * P);
            let mut n = 0;
            for k in 1..=64 {
                n += pod.tick(f * P + k * P / 64, FREQ, 0).len();
            }
            per_frame.push(n);
        }
        assert_eq!(&per_frame[2..], [FRAME_BYTES as usize; 2]);
    }

    /// Once the stream settled, the DMA's block switches move to their places in the frames
    #[test]
    fn block_switches_move_clear_of_the_dsp() {
        const P: Ticks = FREQ / 100;
        let mut pod = GeoPortAdapter::default();
        pod.dtr(true);
        pod.rx_poll(0);
        pod.tick(0, FREQ, 0);
        pod.tx(0xA5, 0);
        pod.frame(0);
        pod.frame(P);
        let at = |b: u64| P + (b * P).div_ceil(FRAME_BYTES);
        // The receiver's blocks switch 36 bytes into the frames, where the DSP reads
        pod.tick(at(36), FREQ, RX_ROOM);
        for _ in 1..SWITCH_SETTLE {
            pod.block_switch(false);
        }
        let before = pod.rx_pending;
        pod.block_switch(false);
        assert_eq!(
            pod.rx_pending - before,
            36 + FRAME_BYTES as u32 - RX_SWITCH_AT as u32
        );
        // The transmitter's, 255 bytes in: the adapter holds 64 bytes of its clock back
        pod.block_switch(false);
        pod.block_switch(false);
        pod.tick(at(255), FREQ, RX_ROOM);
        pod.block_switch(true);
        assert_eq!(pod.tx_hold, 64);
        assert_eq!(pod.switches, Switches::Done);
        pod.tick(at(255) + 80 * FREQ / STREAM_RATE, FREQ, RX_ROOM);
        assert_eq!(pod.tx_hold, 0);
    }
}
