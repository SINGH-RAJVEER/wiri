//! Print every audio snapshot for a while. Read-only by default.
//!
//! ```text
//! cargo run -p wiri-shell-core --features provider-audio --example provider_audio [-- <seconds> [--set-same] [--own-session]]
//! ```
//!
//! `--set-same` exercises the setters harmlessly: after the first snapshot it
//! sends `SetVolume` and `SetMuted` with the values just read.
//!
//! `--own-session` checks the session callbacks without touching anyone
//! else's audio: this process opens a silent (never started) shared-mode
//! stream on the default output, which creates a session for it; it then sets
//! that session's volume directly (the provider should follow through
//! `IAudioSessionEvents`), mutes it through the provider, and closes it.

#[cfg(feature = "provider-audio")]
fn main() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use wiri_shell_core::providers::audio::{Audio, AudioCommand, AudioState};
    use wiri_shell_core::providers::Provider;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wiri_shell_core=debug".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let seconds: u64 = args.iter().find_map(|a| a.parse().ok()).unwrap_or(20);
    let set_same = args.iter().any(|a| a == "--set-same");
    let own_session = args.iter().any(|a| a == "--own-session");

    let provider = Provider::<Audio>::start().expect("spawning the provider thread");
    let latest: Arc<Mutex<Option<AudioState>>> = Arc::default();
    let reader = {
        let updates = provider.updates.clone();
        let latest = latest.clone();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let mut n = 0u64;
            while let Ok(state) = updates.recv_blocking() {
                n += 1;
                println!("#{n} at {:.2}s", start.elapsed().as_secs_f32());
                print!("{}", render(&state));
                *latest.lock().unwrap() = Some(state);
            }
            println!("(updates closed)");
        })
    };

    if set_same {
        std::thread::sleep(Duration::from_secs(1));
        let output = latest
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|s| s.output.clone());
        match output {
            Some(o) => {
                println!("sending SetVolume({}) and SetMuted({})", o.volume, o.muted);
                provider.send(AudioCommand::SetVolume(o.volume));
                provider.send(AudioCommand::SetMuted(o.muted));
            }
            None => println!("no output: nothing to set"),
        }
    }

    if own_session {
        std::thread::sleep(Duration::from_secs(1));
        own_session_check(&provider, &latest);
    }

    std::thread::sleep(Duration::from_secs(seconds));
    drop(provider);
    reader.join().unwrap();
}

/// Open a silent session for this process, change it, close it. See the
/// module docs.
#[cfg(feature = "provider-audio")]
fn own_session_check(
    provider: &wiri_shell_core::providers::Provider<wiri_shell_core::providers::audio::Audio>,
    latest: &std::sync::Mutex<Option<wiri_shell_core::providers::audio::AudioState>>,
) {
    use std::time::Duration;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IMMDeviceEnumerator, ISimpleAudioVolume,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use wiri_shell_core::providers::audio::AudioCommand;

    let opened = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        (|| -> windows::core::Result<(IAudioClient, ISimpleAudioVolume)> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, format, None);
            CoTaskMemFree(Some(format as *const _));
            init?;
            let volume: ISimpleAudioVolume = client.GetService()?;
            Ok((client, volume))
        })()
    };
    let (client, volume) = match opened {
        Ok(v) => v,
        Err(e) => {
            println!("own session: could not open a stream: {e}");
            return;
        }
    };
    let own_id = || {
        let stem = std::env::current_exe()
            .ok()?
            .file_stem()?
            .to_string_lossy()
            .into_owned();
        latest
            .lock()
            .unwrap()
            .as_ref()?
            .sessions
            .iter()
            .find(|s| s.id.contains(&format!("{stem}.exe")))
            .map(|s| s.id.clone())
    };
    std::thread::sleep(Duration::from_millis(500));
    println!(
        "own session: opened; id seen by the provider: {:?}",
        own_id()
    );
    println!("own session: setting its volume to 0.3 directly");
    unsafe { volume.SetMasterVolume(0.3, std::ptr::null()) }.unwrap();
    std::thread::sleep(Duration::from_millis(500));
    if let Some(id) = own_id() {
        println!("own session: muting it through the provider");
        provider.send(AudioCommand::SetSessionMuted { id, muted: true });
    }
    std::thread::sleep(Duration::from_millis(500));
    // Windows remembers per-app volume by executable: leave this one as new.
    println!("own session: restoring 100%, unmuted, and closing it");
    unsafe {
        let _ = volume.SetMasterVolume(1.0, std::ptr::null());
        let _ = volume.SetMute(false, std::ptr::null());
    }
    std::thread::sleep(Duration::from_millis(300));
    drop(volume);
    drop(client);
}

#[cfg(feature = "provider-audio")]
fn render(s: &wiri_shell_core::providers::audio::AudioState) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    match &s.output {
        Some(o) => writeln!(
            out,
            "  output: {} {:.0}%{}  [{}]",
            o.name,
            o.volume * 100.0,
            if o.muted { " muted" } else { "" },
            o.id
        ),
        None => writeln!(out, "  output: none"),
    }
    .unwrap();
    for d in &s.outputs {
        let mark = if d.is_default { '*' } else { ' ' };
        writeln!(out, "   {mark} {}  [{}]", d.name, d.id).unwrap();
    }
    for a in &s.sessions {
        writeln!(
            out,
            "  session: {} {:.0}%{}{}  [{}]",
            a.name,
            a.volume * 100.0,
            if a.muted { " muted" } else { "" },
            if a.active { " active" } else { "" },
            a.id
        )
        .unwrap();
    }
    out
}

#[cfg(not(feature = "provider-audio"))]
fn main() {
    eprintln!("build with --features provider-audio");
}
