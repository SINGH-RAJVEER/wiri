//! wiri-shell: one GPUI bar per monitor, registered as a Windows app bar,
//! with panels and an OSD fed by the core's providers.

mod appbar;
mod banner_guard;
mod bars;
mod caffeine;
mod clock;
mod components;
mod icons;
mod keys;
mod launcher;
mod lifecycle;
mod monitors;
mod osd;
mod panel;
mod popup;
mod popups;
mod services;
mod state;
mod taskbar;
mod theme;
mod ui;
mod widgets;

use std::process::ExitCode;
use std::time::Duration;

use gpui::{App, Application};
use wiri_shell_core::ipc;

use crate::banner_guard::BannerSlot;
use crate::taskbar::Taskbar;

const USAGE: &str = "\
wiri-shell: a status bar for the wiri window manager

USAGE: wiri-shell [OPTIONS]

OPTIONS:
  --pipe <PATH>        wiri's IPC pipe (default: WIRI_PIPE, else wiri's default)
  --hide-taskbar       hide the Windows taskbar while running, whatever the
                       config says (restored on exit)
  --restore-taskbar    restore a taskbar left hidden by a crashed run, then exit
  --restore-notifications
                       restore Windows' notification banners left off by a
                       crashed run, then exit
  --toggle-launcher    open (or close) the app launcher of the wiri-shell
                       running in this session, then exit
  --exit-after <SECS>  debug: quit cleanly after SECS seconds
  -h, --help           print this help

Logging: RUST_LOG (default: info).";

#[derive(Debug, Default, PartialEq)]
struct Args {
    pipe: Option<String>,
    hide_taskbar: bool,
    restore_taskbar: bool,
    restore_notifications: bool,
    toggle_launcher: bool,
    exit_after: Option<Duration>,
    help: bool,
}

impl Args {
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut out = Args::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
                _ => (arg.clone(), None),
            };
            let mut value = |name: &str| {
                inline
                    .clone()
                    .or_else(|| args.next())
                    .ok_or_else(|| format!("{name} needs a value"))
            };
            match flag.as_str() {
                "--pipe" => out.pipe = Some(value("--pipe")?),
                "--exit-after" => {
                    let v = value("--exit-after")?;
                    let secs: f64 = v
                        .parse()
                        .ok()
                        .filter(|s: &f64| s.is_finite() && *s >= 0.0)
                        .ok_or_else(|| format!("--exit-after: not a number of seconds: {v}"))?;
                    out.exit_after = Some(Duration::from_secs_f64(secs));
                }
                "--hide-taskbar" if inline.is_none() => out.hide_taskbar = true,
                "--restore-taskbar" if inline.is_none() => out.restore_taskbar = true,
                "--restore-notifications" if inline.is_none() => out.restore_notifications = true,
                "--toggle-launcher" if inline.is_none() => out.toggle_launcher = true,
                "-h" | "--help" => out.help = true,
                _ => return Err(format!("unknown argument: {arg}")),
            }
        }
        Ok(out)
    }
}

/// Logs to stderr and, when `to_file`, also to `%LOCALAPPDATA%\wiri\wiri-shell.log`
/// (started fresh each run): under wiri the shell has no visible console, so
/// the file is the only place its messages can be read.
fn init_tracing(to_file: bool) {
    use tracing_subscriber::fmt::writer::MakeWriterExt as _;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let file = to_file.then(log_file).flatten();
    // Also captures gpui's `log` records (tracing-subscriber's tracing-log).
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false);
    let _ = match file {
        Some(file) => builder
            .with_writer(std::io::stderr.and(std::sync::Mutex::new(file)))
            .try_init(),
        None => builder.with_writer(std::io::stderr).try_init(),
    };
}

fn log_file() -> Option<std::fs::File> {
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("wiri");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::File::create(dir.join("wiri-shell.log")).ok()
}

/// Removes the app bars on every way out of `main`, including a panic unwind
/// (declared after the taskbar guard, so it drops before it).
struct Cleanup;

impl Drop for Cleanup {
    fn drop(&mut self) {
        appbar::remove_all();
    }
}

fn main() -> ExitCode {
    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("wiri-shell: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    // Before the single-instance check (it talks to the running instance)
    // and without the log file (the running instance's).
    if args.toggle_launcher {
        init_tracing(false);
        return match launcher::signal_running_instance() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                tracing::error!("{e:#}");
                ExitCode::FAILURE
            }
        };
    }
    // Before logging to the file, so a second instance can't truncate the
    // running one's log.
    let Some(_instance) = lifecycle::claim_single_instance() else {
        init_tracing(false);
        tracing::error!(
            "another wiri-shell is already running in this session; quit it first \
             (if wiri starts the shell, remove any `spawn-at-startup \"wiri-shell.exe\"`)"
        );
        return ExitCode::from(3);
    };
    init_tracing(true);

    if args.restore_taskbar {
        return match wiri_shell_core::taskbar::restore_after_crash() {
            Ok(()) => {
                tracing::info!("taskbar restored");
                ExitCode::SUCCESS
            }
            Err(e) => {
                tracing::error!("restoring the taskbar: {e:#}");
                ExitCode::FAILURE
            }
        };
    }

    if args.restore_notifications {
        return match wiri_shell_core::banners::restore_after_crash() {
            Ok(()) => {
                tracing::info!("notification banners restored");
                ExitCode::SUCCESS
            }
            Err(e) => {
                tracing::error!("restoring notification banners: {e:#}");
                ExitCode::FAILURE
            }
        };
    }

    lifecycle::make_dpi_aware();
    if let Err(e) = wiri_shell_core::taskbar::restore_after_crash() {
        tracing::warn!("restoring the taskbar after a previous run: {e:#}");
    }
    if let Err(e) = wiri_shell_core::banners::restore_after_crash() {
        tracing::warn!("restoring notification banners after a previous run: {e:#}");
    }

    // Declaration order is drop order reversed: `_cleanup` (app bars) drops
    // first, then `_taskbar` (taskbar shown again, if the flag or the config
    // hid it), then `_banners` (Windows' notification banners back on), then
    // we signal the console handler.
    let (banners, _banners) = BannerSlot::new();
    let (taskbar, _taskbar) = Taskbar::new();
    if args.hide_taskbar {
        // The forced override: hidden before the first bar opens, and kept
        // whatever the config says.
        taskbar.set_wanted(true);
    }
    let _cleanup = Cleanup;

    let (quit_tx, quit_rx) = async_channel::bounded::<()>(1);
    lifecycle::install_ctrl_handler(quit_tx);

    let (events_tx, events_rx) = async_channel::unbounded();
    appbar::set_event_sink(events_tx.clone());

    let ipc::Subscription {
        updates,
        keys,
        commands,
    } = ipc::spawn(args.pipe.clone());
    let exit_after = args.exit_after;
    let hide_taskbar = args.hide_taskbar;

    Application::new().run(move |cx: &mut App| {
        let store = state::Store::start(
            cx,
            updates,
            events_tx,
            taskbar,
            hide_taskbar,
            banners.clone(),
            commands.clone(),
        );
        icons::init(cx);
        services::init(cx, &store, banners);
        launcher::listen(cx);
        cx.spawn(async move |cx| keys::run(keys, cx).await).detach();

        cx.on_app_quit(|_| {
            appbar::remove_all();
            async {}
        })
        .detach();

        cx.spawn(async move |cx| bars::run(cx, store, commands, events_rx).await)
            .detach();

        cx.spawn(async move |cx| {
            if quit_rx.recv().await.is_ok() {
                let _ = cx.update(|cx| cx.quit());
            }
        })
        .detach();

        if let Some(after) = exit_after {
            cx.spawn(async move |cx| {
                cx.background_executor().timer(after).await;
                tracing::info!("--exit-after elapsed: quitting");
                let _ = cx.update(|cx| cx.quit());
            })
            .detach();
        }
    });

    tracing::info!("event loop ended; cleaning up");
    drop(_cleanup);
    drop(_taskbar);
    drop(_banners);
    lifecycle::signal_done();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        Args::parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn no_args() {
        assert_eq!(parse(&[]).unwrap(), Args::default());
    }

    #[test]
    fn all_flags() {
        let a = parse(&[
            "--pipe",
            r"\\.\pipe\x",
            "--hide-taskbar",
            "--exit-after",
            "8",
        ])
        .unwrap();
        assert_eq!(a.pipe.as_deref(), Some(r"\\.\pipe\x"));
        assert!(a.hide_taskbar);
        assert!(!a.restore_taskbar);
        assert_eq!(a.exit_after, Some(Duration::from_secs(8)));
    }

    #[test]
    fn inline_values_and_fractions() {
        let a = parse(&["--pipe=p", "--exit-after=0.5", "--restore-taskbar"]).unwrap();
        assert!(
            parse(&["--restore-notifications"])
                .unwrap()
                .restore_notifications
        );
        assert!(parse(&["--restore-notifications=1"]).is_err());
        assert!(parse(&["--toggle-launcher"]).unwrap().toggle_launcher);
        assert!(parse(&["--toggle-launcher=1"]).is_err());
        assert_eq!(a.pipe.as_deref(), Some("p"));
        assert_eq!(a.exit_after, Some(Duration::from_millis(500)));
        assert!(a.restore_taskbar);
    }

    #[test]
    fn errors() {
        assert!(parse(&["--pipe"]).is_err());
        assert!(parse(&["--exit-after", "soon"]).is_err());
        assert!(parse(&["--exit-after", "-1"]).is_err());
        assert!(parse(&["--frobnicate"]).is_err());
        assert!(parse(&["--hide-taskbar=yes"]).is_err());
    }
}
