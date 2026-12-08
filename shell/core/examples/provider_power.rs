//! Live check for the power provider: starts it and prints every snapshot for
//! N seconds (default 20). Read-only.
//!
//! ```text
//! cargo run -p wiri-shell-core --features provider-power --example provider_power -- [SECS]
//! ```

#[cfg(all(windows, feature = "provider-power"))]
fn main() {
    use std::time::{Duration, Instant};
    use wiri_shell_core::providers::power::Power;
    use wiri_shell_core::providers::Provider;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug")),
        )
        .init();
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let provider = Provider::<Power>::start().expect("start the power provider");
    let end = Instant::now() + Duration::from_secs(secs);
    let start = Instant::now();
    while Instant::now() < end {
        match provider.updates.try_recv() {
            Ok(state) => println!("{:>7.3}s {state:?}", start.elapsed().as_secs_f64()),
            Err(async_channel::TryRecvError::Closed) => {
                println!("provider unavailable (channel closed)");
                return;
            }
            Err(async_channel::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(50))
            }
        }
    }
}

#[cfg(not(all(windows, feature = "provider-power")))]
fn main() {
    eprintln!("build with --features provider-power");
}
