//! Print every snapshot the media provider publishes for N seconds (default
//! 20). Read-only: it never sends a command.
//!
//! ```text
//! cargo run -p wiri-shell-core --features provider-media --example provider_media [-- <seconds>]
//! RUST_LOG=wiri_shell_core=debug cargo run ... (to see events and refusals)
//! ```

#[cfg(feature = "provider-media")]
fn main() {
    use std::time::{Duration, Instant};
    use wiri_shell_core::providers::media::Media;
    use wiri_shell_core::providers::Provider;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wiri_shell_core=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let started = Instant::now();
    let provider = Provider::<Media>::start().expect("start the media provider");
    let updates = provider.updates.clone();
    let printer = std::thread::spawn(move || {
        while let Ok(state) = updates.recv_blocking() {
            let t = started.elapsed().as_secs_f32();
            match state.now_playing {
                None => println!("[{t:6.2}s] nothing playing"),
                Some(n) => println!(
                    "[{t:6.2}s] {} ({}) {} | {:?} - {:?} [{:?}] \
                     play_pause={} next={} previous={}",
                    n.app_name,
                    n.app_id,
                    if n.playing { "playing" } else { "paused" },
                    n.artist,
                    n.title,
                    n.album,
                    n.can_play_pause,
                    n.can_next,
                    n.can_previous,
                ),
            }
        }
    });
    std::thread::sleep(Duration::from_secs(secs));
    let closed_early = provider.updates.is_closed();
    drop(provider);
    let _ = printer.join();
    if closed_early {
        eprintln!("the provider stopped early (unavailable; see the log)");
    }
}

#[cfg(not(feature = "provider-media"))]
fn main() {
    eprintln!("build with --features provider-media");
}
