//! Live check for the Bluetooth provider: starts it and prints every snapshot
//! for N seconds (default 20). Read-only, except `--set-same`, which sends
//! `SetEnabled` with the radio's current state (a no-op) once the first
//! snapshot arrives, to exercise the setter without toggling the radio.
//!
//! ```text
//! cargo run -p wiri-shell-core --features provider-bluetooth --example provider_bluetooth -- [SECS] [--set-same]
//! ```

#[cfg(all(windows, feature = "provider-bluetooth"))]
fn main() {
    use std::time::{Duration, Instant};
    use wiri_shell_core::providers::bluetooth::{Bluetooth, BluetoothCommand, RadioState};
    use wiri_shell_core::providers::Provider;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug")),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let secs: u64 = args.iter().find_map(|s| s.parse().ok()).unwrap_or(20);
    let mut set_same = args.iter().any(|a| a == "--set-same");

    let provider = Provider::<Bluetooth>::start().expect("start the Bluetooth provider");
    let end = Instant::now() + Duration::from_secs(secs);
    let start = Instant::now();
    while Instant::now() < end {
        match provider.updates.try_recv() {
            Ok(state) => {
                println!(
                    "{:>7.3}s radio {:?}",
                    start.elapsed().as_secs_f64(),
                    state.radio
                );
                for d in &state.devices {
                    println!("    {d:?}");
                }
                if set_same {
                    set_same = false;
                    // Only ever the state just read: never toggle the radio.
                    match state.radio {
                        RadioState::On => provider.send(BluetoothCommand::SetEnabled(true)),
                        RadioState::Off => provider.send(BluetoothCommand::SetEnabled(false)),
                        RadioState::Unavailable => println!("no radio: --set-same skipped"),
                    }
                }
            }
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

#[cfg(not(all(windows, feature = "provider-bluetooth")))]
fn main() {
    eprintln!("build with --features provider-bluetooth");
}
