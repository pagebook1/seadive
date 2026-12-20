use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use updraft_voice::debug::{
    downmix_to_mono_into, start_live_from_feeder, LinearResampler, TARGET_SAMPLE_RATE,
};
use updraft_voice::LiveEvent;

const CHUNK_MS: u64 = 50;
const TRAILING_SILENCE_CHUNKS: usize = 70; // Allow late partials and Apple’s final callback after EOF.

fn read_wav_f32(path: &Path) -> anyhow::Result<(hound::WavSpec, Vec<f32>)> {
    let mut reader = hound::WavReader::open(path)
        .with_context(|| format!("failed to open WAV file at {}", path.display()))?;
    let spec = reader.spec();

    match spec.sample_format {
        hound::SampleFormat::Float => {
            let samples: Vec<f32> = reader
                .samples::<f32>()
                .collect::<Result<Vec<_>, _>>()
                .context("failed to decode float WAV samples")?;
            Ok((spec, samples))
        }
        hound::SampleFormat::Int => {
            if spec.bits_per_sample == 0 || spec.bits_per_sample > 32 {
                bail!("unsupported integer WAV bit depth: {}", spec.bits_per_sample);
            }
            if spec.bits_per_sample == 16 {
                let samples: Vec<f32> = reader
                    .samples::<i16>()
                    .map(|res| res.map(|s| f32::from(s) / 32768.0))
                    .collect::<Result<Vec<_>, _>>()
                    .context("failed to decode 16-bit WAV samples")?;
                Ok((spec, samples))
            } else {
                let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
                let samples: Vec<f32> = reader
                    .samples::<i32>()
                    .map(|res| res.map(|s| s as f32 / scale))
                    .collect::<Result<Vec<_>, _>>()
                    .context("failed to decode integer WAV samples")?;
                Ok((spec, samples))
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    let Some(arg) = std::env::args().nth(1) else {
        eprintln!("Usage: cargo run -p updraft-voice --example live_file -- <input.wav>");
        bail!("missing input WAV path");
    };
    if arg == "-h" || arg == "--help" {
        eprintln!("Usage: cargo run -p updraft-voice --example live_file -- <input.wav>");
        return Ok(());
    }

    let path = PathBuf::from(arg);
    let (spec, interleaved_f32) = read_wav_f32(&path)?;
    if spec.channels == 0 || spec.sample_rate == 0 {
        bail!(
            "invalid WAV header: sample_rate={} channels={}",
            spec.sample_rate,
            spec.channels
        );
    }

    let channels = spec.channels as usize;
    let mut mono = Vec::with_capacity(interleaved_f32.len() / channels);
    downmix_to_mono_into(&interleaved_f32, channels, &mut mono);

    let mut resampler = LinearResampler::new(spec.sample_rate, TARGET_SAMPLE_RATE);
    let mut pcm_16k = Vec::new();
    resampler.process(&mono, &mut pcm_16k);

    let partials = Arc::new(AtomicUsize::new(0));
    let finals = Arc::new(AtomicUsize::new(0));
    let levels = Arc::new(AtomicUsize::new(0));
    let errors = Arc::new(AtomicUsize::new(0));

    let cb_partials = Arc::clone(&partials);
    let cb_finals = Arc::clone(&finals);
    let cb_levels = Arc::clone(&levels);
    let cb_errors = Arc::clone(&errors);
    let start = Instant::now();

    let (listener, mut feeder) = start_live_from_feeder(move |event| {
        let t = start.elapsed().as_secs_f32();
        match event {
            LiveEvent::Partial(text) => {
                cb_partials.fetch_add(1, Ordering::Relaxed);
                println!("[{t:6.2}s] PARTIAL: {text}");
            }
            LiveEvent::Final(text) => {
                cb_finals.fetch_add(1, Ordering::Relaxed);
                println!("[{t:6.2}s] FINAL:   {text}");
            }
            LiveEvent::Level(_) => {
                cb_levels.fetch_add(1, Ordering::Relaxed);
            }
            LiveEvent::Error(err) => {
                cb_errors.fetch_add(1, Ordering::Relaxed);
                eprintln!("[{t:6.2}s] ERROR:   {err}");
            }
        }
    })?;

    let chunk_samples = (TARGET_SAMPLE_RATE as usize * CHUNK_MS as usize) / 1000;
    let chunk_duration = Duration::from_millis(CHUNK_MS);

    let mut next_tick = Instant::now();
    for chunk in pcm_16k.chunks(chunk_samples) {
        feeder.push(chunk);
        next_tick += chunk_duration;
        if let Some(wait) = next_tick.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }

    let silence = vec![0.0f32; chunk_samples];
    for _ in 0..TRAILING_SILENCE_CHUNKS {
        if finals.load(Ordering::Relaxed) > 0 { break; }
        feeder.push(&silence);
        next_tick += chunk_duration;
        if let Some(wait) = next_tick.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }

    listener.stop();

    println!(
        "Summary: partials={} finals={} levels={} errors={}",
        partials.load(Ordering::Relaxed),
        finals.load(Ordering::Relaxed),
        levels.load(Ordering::Relaxed),
        errors.load(Ordering::Relaxed),
    );
    Ok(())
}
