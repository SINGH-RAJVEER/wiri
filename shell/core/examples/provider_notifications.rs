//! Print every snapshot the notifications provider publishes for N seconds
//! (default 20). Read-only, unless `--test-toast` is given.
//!
//! ```text
//! cargo run -p wiri-shell-core --features provider-notifications --example provider_notifications [-- <seconds>]
//! RUST_LOG=wiri_shell_core=debug cargo run ...   (each "database changed" or
//!                                                 "notification settings changed" line is one wake)
//! cargo run ... -- --test-toast [--screenshots <dir>]
//! ```
//!
//! `--test-toast` touches nothing but a scratch app of its own,
//! `WiriShellProbe.Test`: it registers that AppUserModelID under
//! `HKCU\Software\Classes\AppUserModelId`, raises a toast as it (Windows then
//! creates its `Notifications\Settings` key), checks the provider publishes
//! it with title, body, name and icon, and dismisses it. Then it turns the
//! probe's banner off with `BannerGuard::suppress`, raises a second toast,
//! checks the listener still sees it, dismisses it and drops the guard,
//! checking `ShowBanner` is exactly as before. A third toast is then removed
//! by the "app" itself (`History.Clear`), and the probe reports whether the
//! provider noticed within 5 s (informational: such a removal may write
//! nothing the provider can see). With `--screenshots`, the bottom-right of
//! the primary screen is captured 1 s after the first two toasts (the first
//! shows a banner; the second must not). At the end it removes both registry
//! keys and the probe's notification history, and checks that no probe toast
//! is left.

#[cfg(feature = "provider-notifications")]
fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wiri_shell_core=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let secs: u64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(20);
    if args.iter().any(|a| a == "--test-toast") {
        let shots = args
            .iter()
            .position(|a| a == "--screenshots")
            .and_then(|i| args.get(i + 1))
            .map(std::path::PathBuf::from);
        let ok = probe::run(shots);
        std::process::exit(if ok { 0 } else { 1 });
    }
    listen(secs);
}

#[cfg(feature = "provider-notifications")]
fn listen(secs: u64) {
    use std::time::{Duration, Instant};
    use wiri_shell_core::providers::notifications::Notifications;
    use wiri_shell_core::providers::Provider;

    let started = Instant::now();
    let provider = Provider::<Notifications>::start().expect("start the notifications provider");
    let updates = provider.updates.clone();
    let printer = std::thread::spawn(move || {
        let mut snapshots = 0u32;
        while let Ok(state) = updates.recv_blocking() {
            snapshots += 1;
            let t = started.elapsed().as_secs_f32();
            println!(
                "[{t:6.2}s] access={:?}, {} notification(s)",
                state.access,
                state.items.len()
            );
            for n in &state.items {
                println!("          {}", describe(n));
            }
        }
        snapshots
    });
    std::thread::sleep(Duration::from_secs(secs));
    let closed_early = provider.updates.is_closed();
    drop(provider);
    let snapshots = printer.join().unwrap_or(0);
    println!("{snapshots} snapshot(s) in {secs} s");
    if closed_early {
        eprintln!("the provider stopped early (unavailable; see the log)");
    }
}

#[cfg(feature = "provider-notifications")]
fn describe(n: &wiri_shell_core::providers::notifications::Notification) -> String {
    let icon = match &n.icon {
        Some(bytes) => format!(
            "{} bytes{}",
            bytes.len(),
            if bytes.starts_with(b"\x89PNG") {
                " PNG"
            } else {
                ""
            }
        ),
        None => "none".into(),
    };
    format!(
        "#{} {} ({}) at {} | {:?} / {:?} | icon: {icon}",
        n.id, n.app_name, n.app_id, n.arrived_unix_ms, n.title, n.body
    )
}

#[cfg(feature = "provider-notifications")]
mod probe {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use wiri_shell_core::banners::BannerGuard;
    use wiri_shell_core::providers::notifications::{
        Notification, Notifications, NotificationsCommand, NotificationsState,
    };
    use wiri_shell_core::providers::Provider;

    const AUMID: &str = "WiriShellProbe.Test";
    const NAME: &str = "Wiri shell probe";
    const ICON: &str = r"C:\Windows\System32\@WLOGO_96x96.png";
    const CLASSES_KEY: &str = r"HKCU\Software\Classes\AppUserModelId\WiriShellProbe.Test";
    const SETTINGS_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\WiriShellProbe.Test";

    /// Raise a toast as the probe and, with `shot`, capture the bottom-right of
    /// the primary screen 1 s later. Everything slow (compiling the DPI
    /// helper, loading WinForms) happens before `Show`.
    const SCRIPT: &str = r#"param([string]$Aumid, [string]$Title, [string]$Shot)
$ErrorActionPreference = 'Stop'
Add-Type 'using System.Runtime.InteropServices; public static class WiriProbeDpi { [DllImport("user32.dll")] public static extern bool SetProcessDPIAware(); }'
[WiriProbeDpi]::SetProcessDPIAware() | Out-Null
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
$null = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$Title</text><text>Body line one</text><text>Body line two</text></binding></visual></toast>")
$toast = New-Object Windows.UI.Notifications.ToastNotification $xml
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($Aumid).Show($toast)
if ($Shot) {
  Start-Sleep -Milliseconds 1000
  $s = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $w = [int]($s.Width * 0.35); $h = [int]($s.Height * 0.5)
  $bmp = New-Object System.Drawing.Bitmap $w, $h
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($s.Right - $w, $s.Bottom - $h, 0, 0, $bmp.Size)
  $bmp.Save($Shot, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose(); $bmp.Dispose()
}
"#;

    const CLEAR_HISTORY: &str = r#"param([string]$Aumid)
$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
[Windows.UI.Notifications.ToastNotificationManager]::History.Clear($Aumid)
"#;

    pub fn run(shots: Option<PathBuf>) -> bool {
        if let Some(dir) = &shots {
            let _ = std::fs::create_dir_all(dir);
        }
        let settings_existed = reg_exists(SETTINGS_KEY);
        let classes_existed = reg_exists(CLASSES_KEY);
        println!(
            "before: settings key exists={settings_existed}, registration exists={classes_existed}"
        );
        let mut ok = register() && steps(shots.as_deref());
        // Cleanup, whatever happened.
        powershell(CLEAR_HISTORY, &[AUMID]);
        let left = probe_toasts_left();
        println!("probe toasts left in the notification centre: {left}");
        ok &= left == 0;
        if !classes_existed {
            reg(&["delete", CLASSES_KEY, "/f"]);
        }
        if !settings_existed {
            reg(&["delete", SETTINGS_KEY, "/f"]);
        }
        println!(
            "after cleanup: settings key exists={}, registration exists={}, state file exists={}",
            reg_exists(SETTINGS_KEY),
            reg_exists(CLASSES_KEY),
            state_file().exists()
        );
        println!("{}", if ok { "PROBE OK" } else { "PROBE FAILED" });
        ok
    }

    fn register() -> bool {
        reg(&[
            "add",
            CLASSES_KEY,
            "/v",
            "DisplayName",
            "/t",
            "REG_SZ",
            "/d",
            NAME,
            "/f",
        ]) && reg(&[
            "add",
            CLASSES_KEY,
            "/v",
            "IconUri",
            "/t",
            "REG_SZ",
            "/d",
            ICON,
            "/f",
        ])
    }

    fn steps(shots: Option<&Path>) -> bool {
        let started = Instant::now();
        let provider = Provider::<Notifications>::start().expect("start the provider");
        let latest: Arc<Mutex<Option<NotificationsState>>> = Arc::default();
        let printer = {
            let updates = provider.updates.clone();
            let latest = latest.clone();
            std::thread::spawn(move || {
                while let Ok(state) = updates.recv_blocking() {
                    let t = started.elapsed().as_secs_f32();
                    let probes: Vec<String> = state
                        .items
                        .iter()
                        .filter(|n| n.app_id == AUMID)
                        .map(super::describe)
                        .collect();
                    println!(
                        "[{t:6.2}s] access={:?}, {} notification(s); probe: {probes:?}",
                        state.access,
                        state.items.len()
                    );
                    *latest.lock().unwrap() = Some(state);
                }
            })
        };
        let wait = |what: &str, f: &dyn Fn(&NotificationsState) -> bool| -> bool {
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if latest.lock().unwrap().as_ref().is_some_and(f) {
                    println!("[{:6.2}s] ok: {what}", started.elapsed().as_secs_f32());
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            println!("FAILED: {what} (15 s)");
            false
        };
        let find = |title: &str| -> Option<Notification> {
            latest
                .lock()
                .unwrap()
                .as_ref()?
                .items
                .iter()
                .find(|n| n.app_id == AUMID && n.title == title)
                .cloned()
        };

        let mut ok = wait("first snapshot", &|_| true);

        // 1. A plain toast: listed with everything, then dismissed.
        if ok {
            let shot = shots.map(|d| d.join("probe-a-banner-on.png"));
            let t = Instant::now();
            ok = toast("Probe A", shot.as_deref())
                && wait("probe A listed", &|s| {
                    s.items
                        .iter()
                        .any(|n| n.app_id == AUMID && n.title == "Probe A")
                });
            println!("  (toast script + listing took {:?})", t.elapsed());
        }
        if ok {
            let n = find("Probe A").unwrap();
            println!("  {}", super::describe(&n));
            let checks = [
                ("body", n.body == "Body line one\nBody line two"),
                ("app name", n.app_name == NAME),
                (
                    "icon is a PNG",
                    n.icon.as_ref().is_some_and(|b| b.starts_with(b"\x89PNG")),
                ),
                (
                    "arrival time",
                    (now_ms() - n.arrived_unix_ms).abs() < 60_000,
                ),
            ];
            for (what, good) in checks {
                println!("  check {what}: {}", if good { "ok" } else { "FAILED" });
                ok &= good;
            }
            if let (Some(dir), Some(icon)) = (shots, &n.icon) {
                let _ = std::fs::write(dir.join("probe-icon.png"), &icon[..]);
            }
            provider.send(NotificationsCommand::Dismiss(n.id));
            ok &= wait("probe A dismissed", &|s| {
                !s.items.iter().any(|n| n.app_id == AUMID)
            });
        }

        // 2. With the probe's banner off: still listed.
        if ok {
            let before = show_banner();
            println!("ShowBanner before: {before:?}");
            let mut guard = BannerGuard::new().expect("banner guard");
            guard.suppress(AUMID).expect("suppress the probe");
            println!(
                "ShowBanner while suppressed: {:?}; state file exists={}",
                show_banner(),
                state_file().exists()
            );
            let shot = shots.map(|d| d.join("probe-b-banner-off.png"));
            ok = toast("Probe B", shot.as_deref())
                && wait("probe B listed with its banner off", &|s| {
                    s.items
                        .iter()
                        .any(|n| n.app_id == AUMID && n.title == "Probe B")
                });
            if let Some(n) = find("Probe B") {
                provider.send(NotificationsCommand::Dismiss(n.id));
                ok &= wait("probe B dismissed", &|s| {
                    !s.items.iter().any(|n| n.app_id == AUMID)
                });
            }
            drop(guard);
            let after = show_banner();
            let same = before == after && !state_file().exists();
            println!(
                "ShowBanner after the guard dropped: {after:?} ({}); state file exists={}",
                if same { "as before" } else { "CHANGED" },
                state_file().exists()
            );
            ok &= same;
        }

        // 3. The app retracts its toast (History.Clear). Informational.
        if ok {
            ok = toast("Probe C", None)
                && wait("probe C listed", &|s| {
                    s.items
                        .iter()
                        .any(|n| n.app_id == AUMID && n.title == "Probe C")
                })
                && powershell(CLEAR_HISTORY, &[AUMID]);
            if ok {
                let deadline = Instant::now() + Duration::from_secs(5);
                let gone = loop {
                    let gone = latest
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|s| !s.items.iter().any(|n| n.app_id == AUMID));
                    if gone || Instant::now() > deadline {
                        break gone;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                };
                println!(
                    "removal by the app itself seen within 5 s: {}",
                    if gone {
                        "yes"
                    } else {
                        "no (it wrote nothing the provider watches)"
                    }
                );
            }
        }

        drop(provider);
        let _ = printer.join();
        ok
    }

    /// Probe toasts in a fresh listing.
    fn probe_toasts_left() -> usize {
        let provider = Provider::<Notifications>::start().expect("start the provider");
        let n = provider
            .updates
            .recv_blocking()
            .map(|s| s.items.iter().filter(|n| n.app_id == AUMID).count())
            .unwrap_or(usize::MAX);
        drop(provider);
        n
    }

    fn toast(title: &str, shot: Option<&Path>) -> bool {
        let shot = shot.map(|p| p.display().to_string()).unwrap_or_default();
        powershell(SCRIPT, &[AUMID, title, &shot])
    }

    fn powershell(script: &str, args: &[&str]) -> bool {
        let file =
            std::env::temp_dir().join(format!("wiri-shell-probe-{}.ps1", std::process::id()));
        if std::fs::write(&file, script).is_err() {
            return false;
        }
        let status = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&file)
            .args(args)
            .status();
        let _ = std::fs::remove_file(&file);
        matches!(status, Ok(s) if s.success())
    }

    fn reg(args: &[&str]) -> bool {
        Command::new("reg.exe")
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn reg_exists(key: &str) -> bool {
        reg(&["query", key])
    }

    /// The probe's `ShowBanner`, as `reg query` prints it (`None` = absent).
    fn show_banner() -> Option<String> {
        let out = Command::new("reg.exe")
            .args(["query", SETTINGS_KEY, "/v", "ShowBanner"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find(|l| l.contains("ShowBanner"))
            .and_then(|l| l.split_whitespace().last().map(str::to_string))
    }

    fn state_file() -> PathBuf {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default())
            .join("wiri")
            .join("shell-banners-state.json")
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

#[cfg(not(feature = "provider-notifications"))]
fn main() {
    eprintln!("build with --features provider-notifications");
}
