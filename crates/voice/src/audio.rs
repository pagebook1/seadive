use std::f64::consts::PI;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{bail, Context};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Sample, SampleFormat, SizedSample, Stream, StreamConfig};

use crate::Recording;

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
pub const MAX_RECORDING_SECS: u32 = 60;
pub const MAX_SAMPLES: usize = (TARGET_SAMPLE_RATE * MAX_RECORDING_SECS) as usize;

pub(crate) const LEVEL_SMOOTHING_ALPHA: f32 = 0.35;
const MIN_DB: f32 = -50.0;
const ANTIALIAS_CUTOFF_RATIO: f64 = 0.40625; // 6500 Hz at 16 kHz target (Nyquist = 8 kHz)
const SCRATCH_FRAMES: usize = 8192;

/// Downmix interleaved multi-channel f32 audio into a reusable mono buffer.
pub fn downmix_to_mono_into(interleaved: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    if channels <= 1 {
        out.extend_from_slice(interleaved);
        return;
    }
    let inv = 1.0 / channels as f32;
    out.extend(
        interleaved
            .chunks_exact(channels)
            .map(|frame| frame.iter().copied().sum::<f32>() * inv),
    );
}

/// Downmix interleaved multi-channel f32 audio into mono.
#[cfg(test)]
pub fn downmix_to_mono(interleaved: &[f32], channels: usize) -> Vec<f32> {
    let mut out = Vec::new();
    downmix_to_mono_into(interleaved, channels, &mut out);
    out
}

/// Compute root-mean-square amplitude of a slice of samples.
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = f64::from(s);
            v * v
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Map an RMS amplitude into `0.0..=1.0` using a perceptual dB scale.
pub fn rms_to_level(rms_val: f32) -> f32 {
    if !rms_val.is_finite() || rms_val <= 1e-6 {
        return 0.0;
    }
    let db = 20.0 * rms_val.log10();
    ((db - MIN_DB) / -MIN_DB).clamp(0.0, 1.0)
}

/// Thread-safe smoothed RMS level meter backed by `AtomicU32` storing `f32` bits.
#[derive(Debug, Clone)]
pub struct LevelMeter {
    bits: Arc<AtomicU32>,
    alpha: f32,
}

impl LevelMeter {
    pub fn new(alpha: f32) -> Self {
        Self {
            bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            alpha: alpha.clamp(0.0, 1.0),
        }
    }

    pub fn update(&self, samples: &[f32]) -> f32 {
        let instant = rms_to_level(rms(samples));
        let prev = f32::from_bits(self.bits.load(Ordering::Relaxed));
        let smoothed = (self.alpha * instant + (1.0 - self.alpha) * prev).clamp(0.0, 1.0);
        self.bits.store(smoothed.to_bits(), Ordering::Relaxed);
        smoothed
    }

    pub fn get(&self) -> f32 {
        f32::from_bits(self.bits.load(Ordering::Relaxed))
    }

    pub fn reset(&self) {
        self.bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }
}

/// Second-order biquad filter in Direct Form II Transposed.
#[derive(Debug, Clone)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn low_pass(sample_rate: f64, cutoff_hz: f64, q: f64) -> Self {
        let w0 = 2.0 * PI * cutoff_hz / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process_sample(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    #[inline]
    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// 4th-order Butterworth low-pass filter (two cascaded biquad sections).
#[derive(Debug, Clone)]
struct LowPass4 {
    stage1: Biquad,
    stage2: Biquad,
}

impl LowPass4 {
    fn new(sample_rate: f64, cutoff_hz: f64) -> Self {
        // 4th-order Butterworth pole Q factors: 1 / (2 cos(pi/8)) and 1 / (2 cos(3 pi/8)).
        const Q1: f64 = 0.541_196_100_146_197;
        const Q2: f64 = 1.306_562_964_876_376_6;
        Self {
            stage1: Biquad::low_pass(sample_rate, cutoff_hz, Q1),
            stage2: Biquad::low_pass(sample_rate, cutoff_hz, Q2),
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.stage1.reset();
        self.stage2.reset();
    }

    #[inline]
    fn process_sample(&mut self, x: f32) -> f32 {
        let clean = if x.is_finite() { f64::from(x) } else { 0.0 };
        let y1 = self.stage1.process_sample(clean);
        let y2 = self.stage2.process_sample(y1);
        if !y1.is_finite() || !y2.is_finite() {
            self.reset();
            return 0.0;
        }
        y2 as f32
    }
}

/// Stateful anti-aliased linear resampler for mono `f32` audio across arbitrary buffer boundaries.
#[derive(Debug, Clone)]
pub struct LinearResampler {
    src_rate: u32,
    dst_rate: u32,
    step: f64,
    pos: f64,
    prev_sample: Option<f32>,
    low_pass: Option<LowPass4>,
    filtered_scratch: Vec<f32>,
}

impl LinearResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        assert!(src_rate > 0 && dst_rate > 0, "sample rates must be > 0");
        let low_pass = if src_rate > dst_rate {
            let cutoff = (f64::from(dst_rate) * ANTIALIAS_CUTOFF_RATIO)
                .min(f64::from(src_rate) * 0.45);
            Some(LowPass4::new(f64::from(src_rate), cutoff))
        } else {
            None
        };
        Self {
            src_rate,
            dst_rate,
            step: f64::from(src_rate) / f64::from(dst_rate),
            pos: 0.0,
            prev_sample: None,
            low_pass,
            filtered_scratch: Vec::with_capacity(SCRATCH_FRAMES),
        }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        if self.src_rate == self.dst_rate {
            out.extend(input.iter().map(|&s| if s.is_finite() { s } else { 0.0 }));
            self.prev_sample = out.last().copied();
            return;
        }

        let source: &[f32] = if let Some(lp) = self.low_pass.as_mut() {
            self.filtered_scratch.clear();
            self.filtered_scratch.reserve(input.len());
            for &sample in input {
                self.filtered_scratch.push(lp.process_sample(sample));
            }
            &self.filtered_scratch
        } else {
            self.filtered_scratch.clear();
            self.filtered_scratch.reserve(input.len());
            for &sample in input {
                self.filtered_scratch
                    .push(if sample.is_finite() { sample } else { 0.0 });
            }
            &self.filtered_scratch
        };

        let last_idx = (source.len() - 1) as f64;
        while self.pos < last_idx {
            let i0 = self.pos.floor() as isize;
            let frac = (self.pos - i0 as f64) as f32;
            let s0 = if i0 < 0 {
                self.prev_sample.unwrap_or(source[0])
            } else {
                source[i0 as usize]
            };
            let s1 = source[(i0 + 1) as usize];
            out.push(s0 + (s1 - s0) * frac);
            self.pos += self.step;
        }

        self.prev_sample = source.last().copied();
        self.pos -= source.len() as f64;
    }
}

/// Convert a normalized `f32` sample (`-1.0..=1.0`) to 16-bit signed PCM.
pub fn f32_to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

/// Write a [`Recording`] as a 16-bit mono WAV into any [`Write`] + [`std::io::Seek`] sink.
pub fn write_wav_to<W: Write + std::io::Seek>(
    writer: W,
    recording: &Recording,
) -> anyhow::Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: recording.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::new(writer, spec).context("failed to initialize WAV writer")?;
    for &sample in &recording.samples {
        wav.write_sample(sample)
            .context("failed to write WAV sample")?;
    }
    wav.finalize().context("failed to finalize WAV stream")?;
    Ok(())
}

/// Write a [`Recording`] to a 16-bit mono WAV file at `path`.
pub fn write_wav(path: &Path, recording: &Recording) -> anyhow::Result<()> {
    let file = std::fs::File::create(path)
        .with_context(|| format!("failed to create WAV file at {}", path.display()))?;
    write_wav_to(std::io::BufWriter::new(file), recording)
}

/// Read a 16-bit mono WAV file into a [`Recording`].
#[cfg(test)]
pub fn read_wav(path: &Path) -> anyhow::Result<Recording> {
    let mut reader = hound::WavReader::open(path)
        .with_context(|| format!("failed to open WAV file at {}", path.display()))?;
    let spec = reader.spec();
    let samples: Vec<i16> = reader
        .samples::<i16>()
        .collect::<Result<Vec<_>, _>>()
        .context("failed to decode WAV samples")?;
    Ok(Recording {
        samples,
        sample_rate: spec.sample_rate,
    })
}

#[derive(Debug, Clone, Copy)]
struct StreamMeta {
    native_sample_rate: u32,
    channels: u16,
    sample_format: SampleFormat,
}

#[derive(Debug, Default)]
struct CaptureStats {
    callbacks: AtomicU64,
    input_frames: AtomicU64,
    stream_errors: AtomicU64,
    dropped_buffers: AtomicU64,
}

pub(crate) fn debug_audio_enabled() -> bool {
    std::env::var("UPDRAFT_DEBUG_AUDIO").as_deref() == Ok("1")
}

fn debug_last_recording_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home).join("Library/Application Support/Updraft/debug-last-recording.wav")
    })
}

/// Active microphone recorder exposing a live input level.
///
/// The underlying `cpal::Stream` (`!Send`) is owned by a dedicated OS thread so
/// `Recorder` itself is `Send + Sync`.
pub struct Recorder {
    stop_tx: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
    level: LevelMeter,
    samples: Arc<Mutex<Vec<f32>>>,
    stopped: Arc<AtomicBool>,
    meta: StreamMeta,
    stats: Arc<CaptureStats>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Recorder>();
};

impl fmt::Debug for Recorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recorder")
            .field("active", &self.thread.is_some())
            .field("level", &self.level.get())
            .finish()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Recorder {
    pub fn start() -> anyhow::Result<Recorder> {
        let level = LevelMeter::new(LEVEL_SMOOTHING_ALPHA);
        let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(MAX_SAMPLES)));
        let stopped = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(CaptureStats::default());

        let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<anyhow::Result<StreamMeta>>(1);

        let thread_level = level.clone();
        let thread_samples = Arc::clone(&samples);
        let thread_stopped = Arc::clone(&stopped);
        let thread_stats = Arc::clone(&stats);
        let cap_stop_tx = stop_tx.clone();

        let handle = thread::Builder::new()
            .name("updraft-voice-recorder".to_string())
            .spawn(move || {
                let stream_res = open_and_start_stream(
                    thread_level.clone(),
                    thread_samples,
                    Arc::clone(&thread_stopped),
                    thread_stats,
                    cap_stop_tx,
                );
                let stream = match stream_res {
                    Ok((stream, meta)) => {
                        let _ = ready_tx.send(Ok(meta));
                        stream
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                // Block until either Recorder::stop()/Drop or the 60 s cap signals stop.
                let _ = stop_rx.recv();
                thread_stopped.store(true, Ordering::Release);
                let _ = stream.pause();
                drop(stream);
                thread_level.reset();
            })
            .context("failed to spawn microphone recorder thread")?;

        match ready_rx.recv() {
            Ok(Ok(meta)) => Ok(Recorder {
                stop_tx: Some(stop_tx),
                thread: Some(handle),
                level,
                samples,
                stopped,
                meta,
                stats,
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                bail!("microphone recorder thread exited before signaling readiness")
            }
        }
    }

    /// Current microphone level in `0.0..=1.0`, updated per audio buffer.
    pub fn level(&self) -> f32 {
        self.level.get()
    }

    pub fn stop(mut self) -> anyhow::Result<Recording> {
        self.shutdown();

        let guard = self
            .samples
            .lock()
            .map_err(|_| anyhow::anyhow!("recorder sample buffer lock poisoned"))?;
        let pcm: Vec<i16> = guard.iter().copied().map(f32_to_i16).collect();
        drop(guard);

        let recording = Recording {
            samples: pcm,
            sample_rate: TARGET_SAMPLE_RATE,
        };

        if debug_audio_enabled() {
            let callbacks = self.stats.callbacks.load(Ordering::Relaxed);
            let input_frames = self.stats.input_frames.load(Ordering::Relaxed);
            let stream_errors = self.stats.stream_errors.load(Ordering::Relaxed);
            let dropped_buffers = self.stats.dropped_buffers.load(Ordering::Relaxed);
            let output_samples = recording.samples.len();

            let dump_status = match debug_last_recording_path() {
                Some(path) => {
                    if let Some(parent) = path.parent() {
                        if let Err(err) = std::fs::create_dir_all(parent) {
                            format!("mkdir_error={err}")
                        } else if let Err(err) = write_wav(&path, &recording) {
                            format!("write_error={err}")
                        } else {
                            format!("path={}", path.display())
                        }
                    } else if let Err(err) = write_wav(&path, &recording) {
                        format!("write_error={err}")
                    } else {
                        format!("path={}", path.display())
                    }
                }
                None => "path_error=HOME_unset".to_string(),
            };

            tracing::info!(
                native_sample_rate = self.meta.native_sample_rate,
                channels = self.meta.channels,
                sample_format = ?self.meta.sample_format,
                callbacks,
                input_frames,
                stream_errors,
                dropped_buffers,
                output_samples,
                dump = %dump_status,
                "updraft-voice debug audio summary"
            );
        }

        Ok(recording)
    }

    fn shutdown(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.try_send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        self.level.reset();
    }
}

fn open_and_start_stream(
    level: LevelMeter,
    samples: Arc<Mutex<Vec<f32>>>,
    stopped: Arc<AtomicBool>,
    stats: Arc<CaptureStats>,
    cap_stop_tx: mpsc::SyncSender<()>,
) -> anyhow::Result<(Stream, StreamMeta)> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("no default microphone input device found")?;
    let supported = device
        .default_input_config()
        .context("failed to query default input device configuration")?;

    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = config.channels as usize;
    let src_rate = config.sample_rate;
    let meta = StreamMeta {
        native_sample_rate: src_rate,
        channels: config.channels,
        sample_format,
    };

    let stream = match sample_format {
        SampleFormat::F32 => build_stream::<f32>(
            &device,
            config,
            channels,
            src_rate,
            level,
            samples,
            stopped,
            stats,
            cap_stop_tx,
        )?,
        SampleFormat::I16 => build_stream::<i16>(
            &device,
            config,
            channels,
            src_rate,
            level,
            samples,
            stopped,
            stats,
            cap_stop_tx,
        )?,
        SampleFormat::U16 => build_stream::<u16>(
            &device,
            config,
            channels,
            src_rate,
            level,
            samples,
            stopped,
            stats,
            cap_stop_tx,
        )?,
        SampleFormat::I32 => build_stream::<i32>(
            &device,
            config,
            channels,
            src_rate,
            level,
            samples,
            stopped,
            stats,
            cap_stop_tx,
        )?,
        SampleFormat::F64 => build_stream::<f64>(
            &device,
            config,
            channels,
            src_rate,
            level,
            samples,
            stopped,
            stats,
            cap_stop_tx,
        )?,
        other => bail!("unsupported microphone sample format: {other:?}"),
    };

    stream
        .play()
        .context("failed to start microphone input stream")?;

    Ok((stream, meta))
}

#[allow(clippy::too_many_arguments)]
fn build_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    channels: usize,
    src_rate: u32,
    level: LevelMeter,
    samples: Arc<Mutex<Vec<f32>>>,
    stopped: Arc<AtomicBool>,
    stats: Arc<CaptureStats>,
    cap_stop_tx: mpsc::SyncSender<()>,
) -> anyhow::Result<Stream>
where
    T: SizedSample + Sample,
    f32: cpal::FromSample<T>,
{
    let mut resampler = LinearResampler::new(src_rate, TARGET_SAMPLE_RATE);
    let mut f32_scratch = Vec::<f32>::with_capacity(SCRATCH_FRAMES * channels.max(1));
    let mut mono_scratch = Vec::<f32>::with_capacity(SCRATCH_FRAMES);
    let mut resampled_scratch = Vec::<f32>::with_capacity(SCRATCH_FRAMES);

    let err_stats = Arc::clone(&stats);
    let err_fn = move |_err| {
        err_stats.stream_errors.fetch_add(1, Ordering::Relaxed);
    };

    let stream = device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                if stopped.load(Ordering::Acquire) {
                    return;
                }

                stats.callbacks.fetch_add(1, Ordering::Relaxed);
                let frames = data.len().checked_div(channels).unwrap_or(data.len());
                stats
                    .input_frames
                    .fetch_add(frames as u64, Ordering::Relaxed);

                f32_scratch.clear();
                f32_scratch.extend(data.iter().map(|&s| s.to_sample::<f32>()));
                downmix_to_mono_into(&f32_scratch, channels, &mut mono_scratch);
                level.update(&mono_scratch);

                resampled_scratch.clear();
                resampler.process(&mono_scratch, &mut resampled_scratch);

                match samples.try_lock() {
                    Ok(mut buf) => {
                        let remaining = MAX_SAMPLES.saturating_sub(buf.len());
                        if remaining == 0 {
                            stopped.store(true, Ordering::Release);
                            level.reset();
                            let _ = cap_stop_tx.try_send(());
                            return;
                        }
                        let take = resampled_scratch.len().min(remaining);
                        buf.extend_from_slice(&resampled_scratch[..take]);
                        if buf.len() >= MAX_SAMPLES {
                            stopped.store(true, Ordering::Release);
                            level.reset();
                            let _ = cap_stop_tx.try_send(());
                        }
                    }
                    Err(_) => {
                        stats.dropped_buffers.fetch_add(1, Ordering::Relaxed);
                    }
                }
            },
            err_fn,
            None,
        )
        .context("failed to build microphone input stream")?;

    Ok(stream)
}

/// Lock-free, allocation-free single-producer single-consumer ring buffer of `f32` PCM samples.
///
/// Used to move resampled 16 kHz mono audio out of the realtime `cpal` callback without locking
/// or allocating.
pub(crate) struct PcmRingBuffer {
    buf: Box<[AtomicU32]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}

impl PcmRingBuffer {
    pub(crate) fn new(capacity: usize) -> Self {
        let slots = capacity.max(1) + 1;
        let buf: Vec<AtomicU32> = (0..slots).map(|_| AtomicU32::new(0)).collect();
        Self {
            buf: buf.into_boxed_slice(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// Push as many samples as fit without blocking or allocating. Returns count written.
    pub(crate) fn push_slice(&self, samples: &[f32]) -> usize {
        let len = self.buf.len();
        let mut tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let mut written = 0;

        for &sample in samples {
            let next_tail = if tail + 1 == len { 0 } else { tail + 1 };
            if next_tail == head {
                break;
            }
            let clean = if sample.is_finite() { sample } else { 0.0 };
            self.buf[tail].store(clean.to_bits(), Ordering::Relaxed);
            tail = next_tail;
            written += 1;
        }

        if written > 0 {
            self.tail.store(tail, Ordering::Release);
        }
        written
    }

    /// Pop up to `max_samples` into `out`. Returns count read.
    pub(crate) fn pop_into(&self, out: &mut Vec<f32>, max_samples: usize) -> usize {
        let len = self.buf.len();
        let mut head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let mut read = 0;

        while head != tail && read < max_samples {
            let bits = self.buf[head].load(Ordering::Relaxed);
            out.push(f32::from_bits(bits));
            head = if head + 1 == len { 0 } else { head + 1 };
            read += 1;
        }

        if read > 0 {
            self.head.store(head, Ordering::Release);
        }
        read
    }
}

/// Active microphone capture feeding 16 kHz mono `f32` PCM into a [`PcmRingBuffer`].
///
/// Reuses the exact same `cpal -> mono -> LowPass4 -> LinearResampler` path with pre-allocated
/// scratch buffers and zero allocations inside the realtime audio callback.
pub(crate) struct LiveAudioCapture {
    stop_tx: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
    stopped: Arc<AtomicBool>,
}

impl LiveAudioCapture {
    pub(crate) fn start(
        ring: Arc<PcmRingBuffer>,
        stopped: Arc<AtomicBool>,
    ) -> anyhow::Result<Self> {
        let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<anyhow::Result<()>>(1);
        let thread_stopped = Arc::clone(&stopped);

        let handle = thread::Builder::new()
            .name("updraft-voice-live-mic".to_string())
            .spawn(move || {
                let stream_res = open_and_start_live_stream(ring, Arc::clone(&thread_stopped));
                let stream = match stream_res {
                    Ok(stream) => {
                        let _ = ready_tx.send(Ok(()));
                        stream
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                let _ = stop_rx.recv();
                thread_stopped.store(true, Ordering::Release);
                let _ = stream.pause();
                drop(stream);
            })
            .context("failed to spawn live microphone capture thread")?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_tx: Some(stop_tx),
                thread: Some(handle),
                stopped,
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                bail!("live microphone capture thread exited before signaling readiness")
            }
        }
    }

    pub(crate) fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.try_send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveAudioCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn open_and_start_live_stream(
    ring: Arc<PcmRingBuffer>,
    stopped: Arc<AtomicBool>,
) -> anyhow::Result<Stream> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("no default microphone input device found")?;
    let supported = device
        .default_input_config()
        .context("failed to query default input device configuration")?;

    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let channels = config.channels as usize;
    let src_rate = config.sample_rate;

    let stream = match sample_format {
        SampleFormat::F32 => {
            build_live_stream::<f32>(&device, config, channels, src_rate, ring, stopped)?
        }
        SampleFormat::I16 => {
            build_live_stream::<i16>(&device, config, channels, src_rate, ring, stopped)?
        }
        SampleFormat::U16 => {
            build_live_stream::<u16>(&device, config, channels, src_rate, ring, stopped)?
        }
        SampleFormat::I32 => {
            build_live_stream::<i32>(&device, config, channels, src_rate, ring, stopped)?
        }
        SampleFormat::F64 => {
            build_live_stream::<f64>(&device, config, channels, src_rate, ring, stopped)?
        }
        other => bail!("unsupported microphone sample format: {other:?}"),
    };

    stream
        .play()
        .context("failed to start live microphone input stream")?;

    Ok(stream)
}

/// Max input frames processed per inner step of the live callback, so scratch buffers never grow
/// regardless of how large the device callback is.
pub(crate) const LIVE_CALLBACK_CHUNK_FRAMES: usize = 2048;

/// Realtime-safe live capture pipeline: `T -> f32 -> mono -> LowPass4 -> resampler -> ring`.
/// All scratch buffers are sized up front for the worst case (including upsampling from low
/// rates such as 8 kHz Bluetooth) and the callback data is processed in bounded chunks.
pub(crate) struct LiveCallbackProcessor {
    channels: usize,
    resampler: LinearResampler,
    f32_scratch: Vec<f32>,
    mono_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
}

impl LiveCallbackProcessor {
    pub(crate) fn new(src_rate: u32, channels: usize) -> Self {
        let channels = channels.max(1);
        let ratio = (f64::from(TARGET_SAMPLE_RATE) / f64::from(src_rate)).max(1.0);
        let out_cap = (LIVE_CALLBACK_CHUNK_FRAMES as f64 * ratio).ceil() as usize + 16;
        Self {
            channels,
            resampler: LinearResampler::new(src_rate, TARGET_SAMPLE_RATE),
            f32_scratch: Vec::with_capacity(LIVE_CALLBACK_CHUNK_FRAMES * channels),
            mono_scratch: Vec::with_capacity(LIVE_CALLBACK_CHUNK_FRAMES),
            resampled_scratch: Vec::with_capacity(out_cap),
        }
    }

    pub(crate) fn process<T>(&mut self, data: &[T], ring: &PcmRingBuffer)
    where
        T: SizedSample + Sample,
        f32: cpal::FromSample<T>,
    {
        let chunk_len = LIVE_CALLBACK_CHUNK_FRAMES * self.channels;
        for chunk in data.chunks(chunk_len) {
            self.f32_scratch.clear();
            self.f32_scratch
                .extend(chunk.iter().map(|&s| s.to_sample::<f32>()));
            downmix_to_mono_into(&self.f32_scratch, self.channels, &mut self.mono_scratch);

            self.resampled_scratch.clear();
            self.resampler
                .process(&self.mono_scratch, &mut self.resampled_scratch);

            ring.push_slice(&self.resampled_scratch);
        }
    }

    #[cfg(test)]
    pub(crate) fn capacities(&self) -> (usize, usize, usize) {
        (
            self.f32_scratch.capacity(),
            self.mono_scratch.capacity(),
            self.resampled_scratch.capacity(),
        )
    }
}

fn build_live_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    channels: usize,
    src_rate: u32,
    ring: Arc<PcmRingBuffer>,
    stopped: Arc<AtomicBool>,
) -> anyhow::Result<Stream>
where
    T: SizedSample + Sample,
    f32: cpal::FromSample<T>,
{
    let mut processor = LiveCallbackProcessor::new(src_rate, channels);

    let stream = device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                processor.process(data, &ring);
            },
            |_err| {},
            None,
        )
        .context("failed to build live microphone input stream")?;

    Ok(stream)
}
