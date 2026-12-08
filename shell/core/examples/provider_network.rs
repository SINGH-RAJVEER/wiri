//! Print every snapshot the network provider publishes for N seconds.
//! Read-only, except that `--scan` asks for one Wi-Fi scan (harmless: Windows
//! scans on its own all the time). It never connects, disconnects or touches
//! the radio.
//!
//! ```text
//! cargo run -p wiri-shell-core --features provider-network --example provider_network [-- <seconds> [--scan]]
//! RUST_LOG=wiri_shell_core=debug cargo run ...
//! ```

#[cfg(feature = "provider-network")]
fn main() {
    use std::time::{Duration, Instant};
    use wiri_shell_core::providers::network::{Network, NetworkCommand};
    use wiri_shell_core::providers::Provider;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wiri_shell_core=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let secs: u64 = args.iter().find_map(|a| a.parse().ok()).unwrap_or(20);
    let scan = args.iter().any(|a| a == "--scan");

    let start = Instant::now();
    let provider = Provider::<Network>::start().expect("spawn the provider thread");
    // Close our end after `secs`, which ends the loop below.
    let updates = provider.updates.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(secs));
        updates.close();
    });

    let mut n = 0u64;
    while let Ok(state) = provider.updates.recv_blocking() {
        n += 1;
        let t = start.elapsed().as_secs_f32();
        println!(
            "#{n} {t:.2}s connectivity={:?} ethernet={}",
            state.connectivity, state.ethernet
        );
        match &state.wifi {
            None => println!("  wifi: none"),
            Some(w) => {
                println!(
                    "  wifi: enabled={} scanning={} connected={:?}",
                    w.enabled,
                    w.scanning,
                    w.connected.as_ref().map(|c| (&c.ssid, c.signal))
                );
                for net in &w.networks {
                    println!(
                        "    {:3} {}{}{} {:?}",
                        net.signal,
                        if net.connected { 'C' } else { '-' },
                        if net.known { 'K' } else { '-' },
                        if net.secured { 'S' } else { '-' },
                        net.ssid
                    );
                }
            }
        }
        if n == 1 && scan {
            println!("  -> Scan");
            provider.send(NetworkCommand::Scan);
        }
    }
    println!("{n} snapshots in {secs} s");
}

#[cfg(not(feature = "provider-network"))]
fn main() {
    eprintln!("build with --features provider-network");
}
