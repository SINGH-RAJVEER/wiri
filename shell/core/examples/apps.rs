//! List what the launcher would offer: every `AppsFolder` entry, kept or left
//! out (and why), with the enumeration time. Read-only.
//!
//! ```text
//! cargo run -p wiri-shell-core --features apps --example apps [-- --excluded] [-- --icon <ID>]
//! ```

#[cfg(all(windows, feature = "apps"))]
fn main() {
    use std::time::Instant;
    use wiri_shell_core::apps;

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--icon") {
        let id = &args[i + 1];
        let t = Instant::now();
        match apps::icon(id, 48) {
            Ok(icon) => println!(
                "{}x{} icon, {} bytes, {:?}",
                icon.width,
                icon.height,
                icon.bgra.len(),
                t.elapsed()
            ),
            Err(e) => println!("icon: {e:#}"),
        }
        return;
    }
    for run in 0..3 {
        let t = Instant::now();
        let found = apps::enumerate().expect("enumerate AppsFolder");
        let took = t.elapsed();
        if run == 0 {
            for app in &found.apps {
                println!("{:<50} {}", app.name, app.id);
            }
            println!("\nexcluded:");
            for (name, id, why) in &found.excluded {
                println!("  {why:?}: {name} ({id})");
            }
        }
        println!(
            "run {run}: {} apps, {} excluded, {:.1} ms",
            found.apps.len(),
            found.excluded.len(),
            took.as_secs_f64() * 1000.0
        );
    }
}

#[cfg(not(all(windows, feature = "apps")))]
fn main() {
    eprintln!("build with --features apps on Windows");
}
