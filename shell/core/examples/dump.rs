//! Print every state the IPC client publishes, compactly.  Read-only: it only
//! subscribes to the event stream and never sends a command.
//!
//! ```text
//! cargo run -p wiri-shell-core --example dump [-- <pipe path>]
//! RUST_LOG=wiri_shell_core=debug cargo run -p wiri-shell-core --example dump
//! ```

use wiri_shell_core::ShellState;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wiri_shell_core=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let pipe = std::env::args().nth(1);
    let sub = wiri_shell_core::ipc::spawn(pipe);
    eprintln!("pipe: {}", wiri_shell_core::ipc::pipe_path());
    let mut n = 0u64;
    while let Ok(state) = sub.updates.recv_blocking() {
        n += 1;
        print!("{}", render(n, &state));
    }
}

fn render(n: u64, s: &ShellState) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "#{n} connected={} overview={} kbd={} workspaces={} windows={}",
        s.connected,
        s.overview_open,
        s.keyboard_layout.as_deref().unwrap_or("-"),
        s.workspaces.len(),
        s.windows.len(),
    );
    for w in &s.workspaces {
        let flags: String = [(w.is_active, 'A'), (w.is_focused, 'F'), (w.is_urgent, 'U')]
            .iter()
            .map(|&(on, c)| if on { c } else { '.' })
            .collect();
        let windows = s.windows.iter().filter(|x| x.workspace_id == Some(w.id)).count();
        let _ = writeln!(
            out,
            "  ws {:>3} {} {:<8} {} id={} active_win={:?} windows={}",
            w.idx,
            flags,
            w.label(),
            w.output.as_deref().unwrap_or("?"),
            w.id,
            w.active_window_id,
            windows,
        );
    }
    if let Some(f) = s.focused_window() {
        let _ = writeln!(
            out,
            "  focus {} [{}] {}",
            f.id,
            f.app_id.as_deref().unwrap_or("?"),
            f.title.as_deref().unwrap_or(""),
        );
    }
    out
}
