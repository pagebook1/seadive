use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use updraft_voice::{LiveEvent, LiveListener};

fn main() -> anyhow::Result<()> {
    let seconds: u64 = match std::env::args().nth(1) {
        Some(arg) if arg == "-h" || arg == "--help" => {
            eprintln!("Usage: cargo run -p updraft-voice --example live_listen -- [seconds]");
            return Ok(());
        }
        Some(arg) => arg
            .parse::<u64>()
            .with_context(|| format!("invalid duration in seconds: {arg}"))?,
        None => 10,
    };

    if seconds == 0 {
        bail!("duration must be > 0 seconds");
    }

    let start = Instant::now();
    let level_count = Arc::new(AtomicUsize::new(0));
    let cb_levels = Arc::clone(&level_count);

    println!("Listening for {seconds}s...");
    let listener = LiveListener::start(move |event| {
        let t = start.elapsed().as_secs_f32();
        match event {
            LiveEvent::Partial(text) => println!("[{t:6.2}s] PARTIAL: {text}"),
            LiveEvent::Final(text) => println!("[{t:6.2}s] FINAL:   {text}"),
            LiveEvent::Level(level) => {
                let n = cb_levels.fetch_add(1, Ordering::Relaxed);
                if n.is_multiple_of(20) {
                    println!("[{t:6.2}s] LEVEL:   {level:.3}");
                }
            }
            LiveEvent::Error(err) => eprintln!("[{t:6.2}s] ERROR:   {err}"),
        }
    })?;

    std::thread::sleep(Duration::from_secs(seconds));
    listener.stop();

    println!(
        "Stopped (running={}, levels_emitted={}).",
        listener.is_running(),
        level_count.load(Ordering::Relaxed)
    );
    Ok(())
}
