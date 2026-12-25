use anyhow::{Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use snow_core::renderer::{
    AudioBuffer, AudioProvider, AudioReceiver, AudioSink, AudioSource, ChannelAudioSink,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct CpalAudioCallback {
    recv: AudioReceiver,
    exch: Arc<CpalAudioExchange>,
    /// When true, play silence while waiting for the audio receiver to fill up.
    /// Prebuffering prevents audio interruptions if the emulator doesn't deliver
    /// samples in time for playback.
    prebuffering: bool,
    /// An extra layer of buffering to solve the problem that users may submit audio
    /// buffers that don't line up with the host's expected callback length.
    active_samples: VecDeque<f32>,
}

impl CpalAudioCallback {
    fn fill(&mut self, out: &mut [f32]) {
        // Audio samples are already in standard f32 range (-1.0 to 1.0)
        // The amplitude is reduced from theoretical 1.0 to 0.5 because
        // if the audio reaches max volume on MacOS hosts with CERTAIN audio outputs, the sound
        // in the OS will be distorted for as long as the emulator is running.
        // Reducing the maximum sample amplitude seems to not trigger this, so that
        // is the workaround for now.

        if self.prebuffering {
            if self.recv.is_full() {
                self.prebuffering = false;
            } else {
                out.fill(0.0);
                return;
            }
        }

        // Collect audio samples into the active buffer
        while self.active_samples.len() < out.len() {
            if let Ok(new_samples) = self.recv.try_recv() {
                self.active_samples.extend(new_samples.iter().copied());
            } else {
                break;
            }
        }

        let submit_samples = |out: &mut [f32], active_samples: &mut VecDeque<f32>| {
            if self.exch.mute.load(Ordering::Relaxed) {
                // Discard active samples and play silence
                for out_sample in out.iter_mut() {
                    *out_sample = 0.0;
                    active_samples.pop_front();
                }
            } else {
                // Feed active samples to the output
                for out_sample in out.iter_mut() {
                    *out_sample = active_samples.pop_front().unwrap().clamp(-1.0, 1.0) * 0.5;
                }
            }
        };

        if self.active_samples.len() >= out.len() {
            submit_samples(out, &mut self.active_samples);
            self.exch.underrun.store(false, Ordering::Relaxed);
        } else {
            // log::warn!("Audio buffer underrun. Audio may skip.");

            // Audio is late. Submit any remaining active samples and enter prebuffering mode.
            let sample_count = self.active_samples.len();
            submit_samples(&mut out[..sample_count], &mut self.active_samples);
            out[sample_count..].fill(0.0);
            self.active_samples.clear();

            self.prebuffering = true;
            self.exch.underrun.store(true, Ordering::Relaxed);
        }
    }
}

/// Exchanges state between the audio callback and the provider
#[derive(Default)]
struct CpalAudioExchange {
    mute: AtomicBool,
    underrun: AtomicBool,
    /// The stream had an error, and is given up
    dead: AtomicBool,
}

pub struct CpalAudioStream {
    /// None once stopped after an error
    stream: Mutex<Option<Stream>>,
    channel_sink: ChannelAudioSink,
    exch: Arc<CpalAudioExchange>,
    /// Time a sample frame plays for, and channels per frame, to pace the
    /// emulator once the stream is dead
    frame_time: Duration,
    channels: usize,
}

impl CpalAudioStream {
    pub fn new(freq: i32, channels: u8, samples: u16) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("No default audio output device"))?;

        let config = StreamConfig {
            channels: channels as u16,
            sample_rate: freq as u32,
            buffer_size: BufferSize::Fixed(samples as u32),
        };

        log::debug!(
            "Audio: device={:?} freq={} channels={} buffer={}",
            device.description().ok(),
            freq,
            channels,
            samples
        );

        let channel_sink = ChannelAudioSink::new();
        let exch = Arc::new(CpalAudioExchange::default());

        let mut cb = CpalAudioCallback {
            recv: channel_sink.receiver(),
            exch: exch.clone(),
            prebuffering: true,
            active_samples: VecDeque::new(),
        };

        // cpal goes on reporting an error for as long as the device does,
        // without recovering, which can be in a tight loop (a persistent
        // POLLERR from ALSA). Give up on the stream at the first error: the
        // provider stops it, and its sink drops the samples from then on.
        let err_exch = exch.clone();
        let err_fn = move |err| {
            if !err_exch.dead.swap(true, Ordering::AcqRel) {
                log::error!("Audio stream error, giving up on the stream: {}", err);
            }
        };

        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| cb.fill(data),
                err_fn,
                None,
            )
            .map_err(|e| anyhow!("Failed to build audio output stream: {}", e))?;

        // Sanity check the supported format. cpal will try to honor the config
        // regardless; we only log a warning if it looks off.
        if let Ok(supported) = device.default_output_config()
            && supported.sample_format() != SampleFormat::F32
        {
            log::debug!(
                "Default device sample format is {:?}; requesting F32 anyway.",
                supported.sample_format()
            );
        }

        stream
            .play()
            .map_err(|e| anyhow!("Failed to start audio stream: {}", e))?;

        Ok(Self {
            stream: Mutex::new(Some(stream)),
            channel_sink,
            exch,
            frame_time: Duration::from_secs(1) / freq as u32,
            channels: usize::from(channels),
        })
    }

    pub fn is_dead(&self) -> bool {
        self.exch.dead.load(Ordering::Acquire)
    }

    /// Stops the stream if it is dead, which ends cpal's thread for it.
    /// Returns true if it stopped it.
    fn stop_if_dead(&self) -> bool {
        if !self.is_dead() {
            return false;
        }
        let Some(stream) = self.stream.lock().unwrap().take() else {
            return false;
        };
        drop(stream);
        // Let a sender blocked on a full queue go: nothing plays it anymore
        self.channel_sink.clear();
        true
    }

    pub fn is_underrun(&self) -> bool {
        self.exch.underrun.load(Ordering::Relaxed)
    }

    pub fn is_muted(&self) -> bool {
        self.exch.mute.load(Ordering::Relaxed)
    }

    pub fn set_mute(&self, mute: bool) {
        self.exch.mute.store(mute, Ordering::Release);
    }
}

struct CpalAudioStreamSink {
    stream: Arc<CpalAudioStream>,
}

impl AudioSink for CpalAudioStreamSink {
    fn send(&self, buffer: AudioBuffer) -> Result<()> {
        if self.stream.is_dead() {
            // Take the time the samples would play for, as the emulator paces
            // itself on the audio
            let frames = (buffer.len() / self.stream.channels) as u32;
            std::thread::sleep(self.stream.frame_time * frames);
            return Ok(());
        }
        self.stream.channel_sink.send(buffer)
    }

    fn is_full(&self) -> bool {
        !self.stream.is_dead() && self.stream.channel_sink.is_full()
    }

    fn is_empty(&self) -> bool {
        self.stream.is_dead() || self.stream.channel_sink.is_empty()
    }
}

/// The host's default sound input, open while the machine records, at the rate and with the
/// channels the machine asked for.
///
/// A thread of its own opens and closes it: opening an input can take a while, and with some
/// devices, such as a Bluetooth headset, it stalls the output for a moment too. It stays open for
/// a little while after the machine stops recording, as a machine may stop and start again soon.
pub struct CpalAudioSource {
    shared: Arc<SourceShared>,
}

#[derive(Default)]
struct SourceShared {
    /// The machine records
    wanted: AtomicBool,
    /// The source is gone: the thread ends
    quit: AtomicBool,
    samples: Mutex<VecDeque<f32>>,
}

/// The user lets the machines record from the host's input. Off, the input stays closed, and a
/// machine records nothing: opening an input can upset some devices.
static HOST_INPUT: AtomicBool = AtomicBool::new(false);

pub fn set_host_input(on: bool) {
    HOST_INPUT.store(on, Ordering::Release);
}

pub fn host_input() -> bool {
    HOST_INPUT.load(Ordering::Acquire)
}

/// When the input last opened
static INPUT_OPENED: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// A device that goes away this soon after its input opened was knocked off by it
const INPUT_KNOCKOUT: Duration = Duration::from_secs(3);

/// The default output went away. If the input had just opened, opening it is what made the
/// device go (some USB headsets reset when their microphone starts): the input is switched off,
/// or it would open again as soon as the device is back, over and over. True if it did.
pub fn input_knocked_out_device() -> bool {
    let opened = INPUT_OPENED.lock().unwrap().take();
    if host_input() && opened.is_some_and(|t| t.elapsed() < INPUT_KNOCKOUT) {
        set_host_input(false);
        return true;
    }
    false
}

/// How long the input stays open after the machine stopped recording
const SOURCE_LINGER: Duration = Duration::from_secs(2);

impl CpalAudioSource {
    fn new(freq: i32, channels: u8) -> Result<Self> {
        let shared = Arc::new(SourceShared::default());
        let thread_shared = shared.clone();
        let (freq, channels) = (freq as u32, usize::from(channels));
        std::thread::Builder::new()
            .name("sound input".into())
            .spawn(move || Self::run(&thread_shared, freq, channels))?;
        Ok(Self { shared })
    }

    /// Opens the input while it is wanted, and closes it once it hasn't been for a while
    fn run(shared: &Arc<SourceShared>, freq: u32, channels: usize) {
        let mut stream: Option<Stream> = None;
        let mut failed = false;
        let mut unwanted_since: Option<std::time::Instant> = None;
        while !shared.quit.load(Ordering::Acquire) {
            if !host_input() {
                // Switched off: closed at once
                stream = None;
                failed = false;
                unwanted_since = None;
            } else if shared.wanted.load(Ordering::Acquire) {
                unwanted_since = None;
                // Tried once each time the machine starts recording
                if stream.is_none() && !failed {
                    match Self::open(shared, freq, channels) {
                        Ok(s) => {
                            stream = Some(s);
                            *INPUT_OPENED.lock().unwrap() = Some(std::time::Instant::now());
                        }
                        Err(e) => {
                            log::error!("Sound input: {:#}", e);
                            failed = true;
                        }
                    }
                }
            } else {
                failed = false;
                if stream.is_some()
                    && unwanted_since
                        .get_or_insert_with(std::time::Instant::now)
                        .elapsed()
                        >= SOURCE_LINGER
                {
                    stream = None;
                    unwanted_since = None;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn open(shared: &Arc<SourceShared>, freq: u32, channels: usize) -> Result<Stream> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or_else(|| anyhow!("No default audio input device"))?;
        // At the rate the machine wants, if the device has it. On macOS a stream sets its
        // device's rate, and the output, which may be on the same device (a USB headset), runs at
        // that rate already: another rate would break the output's stream.
        let default = device
            .default_input_config()
            .map_err(|e| anyhow!("No input config: {}", e))?;
        let supported = device
            .supported_input_configs()
            .ok()
            .and_then(|mut configs| {
                configs.find_map(|c| {
                    (c.sample_format() == default.sample_format())
                        .then(|| c.try_with_sample_rate(freq))
                        .flatten()
                })
            })
            .unwrap_or(default);
        let config = supported.config();
        log::info!(
            "Sound input: device={:?} freq={} channels={} format={:?}",
            device.description().ok(),
            config.sample_rate,
            config.channels,
            supported.sample_format()
        );
        let stream = match supported.sample_format() {
            SampleFormat::F32 => Self::build::<f32>(shared, &device, &config, freq, channels),
            SampleFormat::I16 => Self::build::<i16>(shared, &device, &config, freq, channels),
            SampleFormat::I32 => Self::build::<i32>(shared, &device, &config, freq, channels),
            SampleFormat::U16 => Self::build::<u16>(shared, &device, &config, freq, channels),
            f => Err(anyhow!("Unsupported input sample format {:?}", f)),
        }?;
        stream
            .play()
            .map_err(|e| anyhow!("Failed to start audio input: {}", e))?;
        Ok(stream)
    }

    fn build<T>(
        shared: &Arc<SourceShared>,
        device: &cpal::Device,
        config: &StreamConfig,
        freq: u32,
        channels: usize,
    ) -> Result<Stream>
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        let in_channels = usize::from(config.channels).max(1);
        // Host frames for each frame given, and where the next one is between the last two, in
        // 1/65536ths
        let step = (u64::from(config.sample_rate) << 16) / u64::from(freq);
        let mut pos = 0u64;
        let mut prev = vec![0.0f32; channels];
        let limit = freq as usize * channels;
        let shared = shared.clone();
        device
            .build_input_stream(
                config,
                move |data: &[T], _: &cpal::InputCallbackInfo| {
                    // While it lingers, nobody takes what it records
                    if !shared.wanted.load(Ordering::Relaxed) || !host_input() {
                        return;
                    }
                    let mut samples = shared.samples.lock().unwrap();
                    for frame in data.chunks_exact(in_channels) {
                        // Mono goes to both channels, channels past those wanted are dropped
                        let cur: Vec<f32> = (0..channels)
                            .map(|ch| frame[ch.min(in_channels - 1)].to_sample::<f32>())
                            .collect();
                        while pos < 1 << 16 {
                            let t = pos as f32 / 65536.0;
                            samples.extend(prev.iter().zip(&cur).map(|(a, b)| a + (b - a) * t));
                            pos += step;
                        }
                        pos -= 1 << 16;
                        prev = cur;
                    }
                    // Nobody takes them: keep a second
                    if samples.len() > limit {
                        let excess = samples.len() - limit;
                        samples.drain(..excess);
                    }
                },
                |err| log::error!("Sound input error: {}", err),
                None,
            )
            .map_err(|e| anyhow!("Failed to build audio input stream: {}", e))
    }
}

impl Drop for CpalAudioSource {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Release);
    }
}

impl AudioSource for CpalAudioSource {
    fn set_active(&self, active: bool) {
        // What was recorded before belongs to no recording
        self.shared.samples.lock().unwrap().clear();
        self.shared.wanted.store(active, Ordering::Release);
    }

    fn read(&self, into: &mut VecDeque<f32>) {
        into.extend(self.shared.samples.lock().unwrap().drain(..));
    }
}

pub struct CpalAudioProvider {
    streams: Vec<Arc<CpalAudioStream>>,
}

impl CpalAudioProvider {
    pub fn new() -> Result<Self> {
        Ok(Self { streams: vec![] })
    }

    pub fn is_underrun(&self) -> bool {
        // Only report underrun for the first stream
        self.streams
            .first()
            .map(|stream| stream.is_underrun())
            .unwrap_or(false)
    }

    pub fn is_muted(&self) -> bool {
        self.streams.iter().all(|stream| stream.is_muted())
    }

    pub fn set_mute(&self, mute: bool) {
        for stream in &self.streams {
            stream.set_mute(mute);
        }
    }

    /// Stops the streams that had an error. Returns true if it stopped one.
    pub fn stop_dead_streams(&self) -> bool {
        // Not short-circuited: stop them all
        self.streams
            .iter()
            .fold(false, |stopped, stream| stream.stop_if_dead() | stopped)
    }

    /// Clears the sinks of all channels from samples
    pub fn clear_channels(&self) {
        for stream in &self.streams {
            stream.channel_sink.clear();
        }
    }
}

impl AudioProvider for CpalAudioProvider {
    fn create_stream(
        &mut self,
        freq: i32,
        channels: u8,
        samples: u16,
    ) -> Result<Box<dyn AudioSink>> {
        let stream = Arc::new(CpalAudioStream::new(freq, channels, samples)?);
        self.streams.push(stream.clone());
        let stream_sink = CpalAudioStreamSink { stream };
        Ok(Box::new(stream_sink))
    }

    fn create_source(&mut self, freq: i32, channels: u8) -> Result<Box<dyn AudioSource>> {
        Ok(Box::new(CpalAudioSource::new(freq, channels)?))
    }
}
