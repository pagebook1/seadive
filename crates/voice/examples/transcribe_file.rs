use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use updraft_voice::debug::{
    downmix_to_mono_into, f32_to_i16, rms, write_wav, LinearResampler, TARGET_SAMPLE_RATE,
};
use updraft_voice::{transcribe, Recording};

const DEBUG_OUTPUT_WAV: &str = "/tmp/updraft-debug-16k.wav";

fn print_usage() {
    eprintln!(
        "Usage: cargo run -p updraft-voice --example transcribe_file -- <input.wav|.aiff> [--raw]"
    );
}

fn afconvert_hint(path: &Path) -> String {
    format!(
        "Input '{}' is not a supported WAV file. Convert it with afconvert first, e.g.:\n  afconvert -f WAVE -d LEI16 \"{}\" /tmp/converted.wav",
        path.display(),
        path.display()
    )
}

fn read_wav_f32(path: &Path) -> anyhow::Result<(hound::WavSpec, Vec<f32>, Option<Vec<i16>>)> {
    let mut reader = hound::WavReader::open(path).with_context(|| afconvert_hint(path))?;
    let spec = reader.spec();

    match spec.sample_format {
        hound::SampleFormat::Float => {
            let samples: Vec<f32> = reader
                .samples::<f32>()
                .collect::<Result<Vec<_>, _>>()
                .context("failed to decode float WAV samples")?;
            Ok((spec, samples, None))
        }
        hound::SampleFormat::Int => {
            if spec.bits_per_sample == 0 || spec.bits_per_sample > 32 {
                bail!("unsupported integer WAV bit depth: {}", spec.bits_per_sample);
            }
            if spec.bits_per_sample == 16 {
                let raw_i16: Vec<i16> = reader
                    .samples::<i16>()
                    .collect::<Result<Vec<_>, _>>()
                    .context("failed to decode 16-bit WAV samples")?;
                let samples: Vec<f32> = raw_i16.iter().map(|&s| f32::from(s) / 32768.0).collect();
                Ok((spec, samples, Some(raw_i16)))
            } else {
                let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
                let samples: Vec<f32> = reader
                    .samples::<i32>()
                    .map(|res| res.map(|s| s as f32 / scale))
                    .collect::<Result<Vec<_>, _>>()
                    .context("failed to decode integer WAV samples")?;
                Ok((spec, samples, None))
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    let mut input_path: Option<PathBuf> = None;
    let mut raw = false;

    for arg in std::env::args().skip(1) {
        if arg == "--raw" {
            raw = true;
        } else if arg == "-h" || arg == "--help" {
            print_usage();
            return Ok(());
        } else if arg.starts_with('-') {
            print_usage();
            bail!("unknown flag: {arg}");
        } else if input_path.is_none() {
            input_path = Some(PathBuf::from(arg));
        } else {
            print_usage();
            bail!("unexpected extra argument: {arg}");
        }
    }

    let Some(input_path) = input_path else {
        print_usage();
        bail!("missing input audio file path");
    };

    let is_wav = input_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"));
    if !is_wav {
        bail!("{}", afconvert_hint(&input_path));
    }

    let (spec, interleaved_f32, raw_i16) = read_wav_f32(&input_path)?;
    if spec.channels == 0 || spec.sample_rate == 0 {
        bail!(
            "invalid WAV header: sample_rate={} channels={}",
            spec.sample_rate,
            spec.channels
        );
    }

    let channels = spec.channels as usize;
    let input_frames = interleaved_f32.len() / channels;
    let input_duration_secs = input_frames as f64 / f64::from(spec.sample_rate);

    let (pcm, out_f32, skipped_conversion) =
        if raw && spec.sample_rate == TARGET_SAMPLE_RATE && spec.channels == 1 {
            let pcm = match raw_i16 {
                Some(samples) => samples,
                None => interleaved_f32.iter().copied().map(f32_to_i16).collect(),
            };
            let out_f32: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32768.0).collect();
            (pcm, out_f32, true)
        } else {
            if raw {
                eprintln!(
                    "note: --raw requested but input is {} Hz {} ch (not 16 kHz mono); running conversion",
                    spec.sample_rate, spec.channels
                );
            }
            let mut mono = Vec::with_capacity(input_frames);
            downmix_to_mono_into(&interleaved_f32, channels, &mut mono);

            let mut resampler = LinearResampler::new(spec.sample_rate, TARGET_SAMPLE_RATE);
            let mut resampled = Vec::new();
            resampler.process(&mono, &mut resampled);

            let pcm: Vec<i16> = resampled.iter().copied().map(f32_to_i16).collect();
            let out_f32: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32768.0).collect();
            (pcm, out_f32, false)
        };

    let recording = Recording {
        samples: pcm,
        sample_rate: TARGET_SAMPLE_RATE,
    };

    let debug_path = Path::new(DEBUG_OUTPUT_WAV);
    write_wav(debug_path, &recording)?;

    let output_samples = recording.samples.len();
    let output_duration_secs = output_samples as f64 / f64::from(recording.sample_rate);
    let peak = out_f32
        .iter()
        .copied()
        .map(f32::abs)
        .fold(0.0f32, f32::max);
    let out_rms = rms(&out_f32);

    println!(
        "Input:  {} Hz, {} ch, {:.3} s ({} frames)",
        spec.sample_rate, spec.channels, input_duration_secs, input_frames
    );
    println!(
        "Output: {} samples ({:.3} s) @ {} Hz [{}]",
        output_samples,
        output_duration_secs,
        recording.sample_rate,
        if skipped_conversion {
            "raw"
        } else {
            "converted"
        }
    );
    println!("Levels: peak={peak:.4}, rms={out_rms:.4}");
    println!("Wrote:  {}", debug_path.display());

    let transcript = transcribe(&recording)?;
    println!("Transcript: {transcript}");

    Ok(())
}
