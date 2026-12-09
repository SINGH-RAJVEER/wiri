//! The IPC client against a fake daemon: a named pipe served by the test.
#![cfg(windows)]

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_PIPE_CONNECTED, HANDLE};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use wiri_shell_core::{Claim, Command, ShellKey, ShellState};

fn unique_pipe() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        r"\\.\pipe\wiri_shell_test_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// One server instance of the pipe, not yet connected.
struct Instance(File);

impl Instance {
    fn create(name: &str) -> Instance {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let handle: HANDLE = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                None,
            )
        };
        assert!(!handle.is_invalid(), "CreateNamedPipeW failed");
        Instance(unsafe { File::from_raw_handle(handle.0) })
    }

    /// Wait for a client.
    fn accept(self) -> Conn {
        use std::os::windows::io::AsRawHandle;
        let handle = HANDLE(self.0.as_raw_handle());
        if let Err(e) = unsafe { ConnectNamedPipe(handle, None) } {
            assert_eq!(e.code(), ERROR_PIPE_CONNECTED.to_hresult(), "ConnectNamedPipe: {e}");
        }
        Conn(BufReader::new(self.0))
    }
}

struct Conn(BufReader<File>);

impl Conn {
    fn read_json(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.0.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_str(line.trim_end()).expect("client sent JSON")),
        }
    }

    fn send(&mut self, lines: &[Value]) {
        let mut out = String::new();
        for line in lines {
            out.push_str(&line.to_string());
            out.push('\n');
        }
        self.0.get_mut().write_all(out.as_bytes()).unwrap();
    }

    /// Wait for the client to read everything, then close.
    fn close(self) {
        let file = self.0.into_inner();
        let _ = file.sync_all();
        drop(file);
    }
}

/// Wait until a published state satisfies `pred` and return it.  States may be
/// skipped (the channel holds only the newest), so `pred` names an end state.
fn wait_for(
    rx: &async_channel::Receiver<ShellState>,
    what: &str,
    pred: impl Fn(&ShellState) -> bool,
) -> ShellState {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = None;
    while Instant::now() < deadline {
        match rx.try_recv() {
            Ok(state) => {
                if pred(&state) {
                    return state;
                }
                last = Some(state);
            }
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => panic!("updates closed: {e}"),
        }
    }
    panic!("timed out waiting for {what}; last state: {last:#?}");
}

fn ack() -> Value {
    json!({"success":true,"subscription_id":1,"schema_version":"1.3"})
}

fn replay(focused_window: u64) -> Vec<Value> {
    vec![
        json!({"type":"workspaces_changed","data":{"workspaces":[
            {"id":4294967296u64,"idx":1,"name":null,"output":"\\\\.\\DISPLAY1","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":328756},
            {"id":4294967297u64,"idx":2,"name":"dev","output":"\\\\.\\DISPLAY1","is_urgent":false,"is_active":false,"is_focused":false,"active_window_id":null}
        ]}}),
        json!({"type":"windows_changed","data":{"windows":[
            {"id":328756,"title":"Terminal","app_id":"WindowsTerminal.exe","pid":4242,"workspace_id":4294967296u64,"is_focused":focused_window == 328756,"is_floating":false,"is_urgent":false,"class_name":"CASCADIA_HOSTING_WINDOW_CLASS","output":"\\\\.\\DISPLAY1"},
            {"id":400000,"title":"Notes","app_id":"notepad.exe","pid":1,"workspace_id":4294967297u64,"is_focused":focused_window == 400000,"is_floating":false,"is_urgent":false,"class_name":"Notepad","output":"\\\\.\\DISPLAY1"}
        ]}}),
        json!({"type":"overview_opened_or_closed","data":{"is_open":false}}),
        json!({"type":"keyboard_layouts_changed","data":{"keyboard_layouts":{"names":["US","German"],"current_idx":0}}}),
        json!({"type":"config_loaded","data":{"failed":false}}),
    ]
}

#[test]
fn events_are_published_and_the_client_reconnects() {
    let name = unique_pipe();
    // The client starts before the daemon: it reports `connected: false`.
    let sub = wiri_shell_core::ipc::spawn(Some(name.clone()));
    let first = wait_for(&sub.updates, "the disconnected state", |_| true);
    assert_eq!(first, ShellState::default());

    // The daemon appears; the client retries and subscribes.
    let mut conn = Instance::create(&name).accept();
    assert_eq!(
        conn.read_json().unwrap(),
        json!({"type":"subscribe_events","data":{"event_types":[]}})
    );
    conn.send(&[ack()]);
    conn.send(&replay(328756));
    let s = wait_for(&sub.updates, "the replayed state", |s| {
        s.connected && s.keyboard_layout.is_some()
    });
    assert_eq!(s.workspaces.len(), 2);
    assert_eq!(s.windows.len(), 2);
    assert_eq!(s.focused_window().unwrap().id, 328756);
    assert_eq!(s.keyboard_layout.as_deref(), Some("US"));

    // Deltas, mixed with legacy and malformed lines.
    conn.send(&[
        json!({"type":"window_focused","data":{"window_hwnd":400000}}),
        json!({"type":"workspace_activated","data":{"id":4294967297u64,"focused":true}}),
        json!({"type":"window_focus_changed","data":{"id":400000}}),
        json!({"type":"window_focus_changed","data":{"id":"garbage"}}),
    ]);
    let s = wait_for(&sub.updates, "the focus change", |s| {
        s.focused_window().map(|w| w.id) == Some(400000)
    });
    let dev = s.workspaces.iter().find(|w| w.id == 4294967297).unwrap();
    assert!(dev.is_active && dev.is_focused);
    assert!(!s.workspaces.iter().find(|w| w.id == 4294967296).unwrap().is_active);

    conn.send(&[json!({"type":"window_closed","data":{"window_hwnd":328756,"id":328756}})]);
    conn.send(&[json!({"type":"keyboard_layout_switched","data":{"idx":1}})]);
    let s = wait_for(&sub.updates, "close + layout switch", |s| {
        s.keyboard_layout.as_deref() == Some("German")
    });
    assert!(s.window(328756).is_none());

    // The daemon goes away: the state is cleared and marked disconnected.
    conn.close();
    let s = wait_for(&sub.updates, "the disconnect", |s| !s.connected);
    assert_eq!(s, ShellState::default());

    // It comes back: a fresh subscription and replay.
    let mut conn = Instance::create(&name).accept();
    assert_eq!(
        conn.read_json().unwrap()["type"],
        json!("subscribe_events")
    );
    conn.send(&[ack()]);
    conn.send(&replay(400000));
    let s = wait_for(&sub.updates, "the state after reconnecting", |s| {
        s.connected && s.windows.len() == 2 && s.keyboard_layout.is_some()
    });
    assert_eq!(s.focused_window().unwrap().id, 400000);
    assert_eq!(s.keyboard_layout.as_deref(), Some("US"));
    drop(conn);
}

#[test]
fn the_shell_config_survives_a_daemon_restart() {
    use wiri_shell_core::config::{BarPosition, Module};

    let name = unique_pipe();
    let sub = wiri_shell_core::ipc::spawn(Some(name.clone()));

    let mut conn = Instance::create(&name).accept();
    conn.read_json().unwrap();
    conn.send(&[ack()]);
    let mut lines = replay(328756);
    lines.push(json!({"type":"shell_config_changed","data":{"config":{
        "on":true,"bar":{"position":"bottom","height":40,"left":["workspaces","sparkles"],"center":[],"right":["clock"]},
        "clock":{"format":"%H:%M:%S"}}}}));
    conn.send(&lines);
    let s = wait_for(&sub.updates, "the replay with a config", |s| {
        s.connected && s.config.is_some()
    });
    let config = s.config.clone().unwrap();
    assert_eq!(config.bar.position, BarPosition::Bottom);
    assert_eq!(config.bar.left, [Module::Workspaces, Module::Unknown]);
    assert_eq!(s.windows.len(), 2);

    // The daemon goes away: everything is cleared but the config.
    conn.close();
    let s = wait_for(&sub.updates, "the disconnect", |s| !s.connected);
    assert_eq!(
        s,
        ShellState {
            config: Some(config.clone()),
            ..ShellState::default()
        }
    );

    // A new daemon whose replay has no config yet: the old one is kept.
    let mut conn = Instance::create(&name).accept();
    conn.read_json().unwrap();
    conn.send(&[ack()]);
    conn.send(&replay(400000));
    let s = wait_for(&sub.updates, "the reconnect", |s| {
        s.connected && s.keyboard_layout.is_some()
    });
    assert_eq!(s.config.as_ref(), Some(&config));

    // Then it sends its own, which replaces it.
    conn.send(&[json!({"type":"shell_config_changed","data":{"config":{"bar":{"position":"top"}}}})]);
    let s = wait_for(&sub.updates, "the new config", |s| {
        s.config.as_ref().is_some_and(|c| c.bar.position == BarPosition::Top)
    });
    assert_eq!(s.config().bar.height, 32);
    drop(conn);
}

#[test]
fn a_refused_subscription_is_retried() {
    let name = unique_pipe();
    let sub = wiri_shell_core::ipc::spawn(Some(name.clone()));
    let mut conn = Instance::create(&name).accept();
    conn.read_json().unwrap();
    conn.send(&[json!({"success":false,"error":"no"})]);
    conn.close();
    let mut conn = Instance::create(&name).accept();
    conn.read_json().unwrap();
    conn.send(&[ack()]);
    conn.send(&replay(328756));
    let s = wait_for(&sub.updates, "the state after a retry", |s| {
        s.connected && s.keyboard_layout.is_some()
    });
    assert_eq!(s.windows.len(), 2);
    drop(conn);
}

#[test]
fn commands_are_sent_as_typed_actions_and_survive_a_closed_connection() {
    let name = unique_pipe();
    let (requests_tx, requests_rx) = mpsc::channel::<Value>();
    let (closed_tx, closed_rx) = mpsc::channel::<()>();

    // A daemon that answers the event subscription with an ack and nothing
    // else, and every request with `{"Ok":"Handled"}`.  The first request
    // connection is closed after its first reply.
    let server_name = name.clone();
    // A spare instance always listens, as the daemon's does, so a client never
    // finds the pipe without a free instance.  The first exists before the
    // client starts: a command sent while the daemon is not there is dropped.
    let mut current = Instance::create(&server_name);
    std::thread::spawn(move || {
        let request_connections = std::sync::Arc::new(AtomicU32::new(0));
        loop {
            let spare = Instance::create(&server_name);
            let mut conn = current.accept();
            current = spare;
            let requests = requests_tx.clone();
            let closed = closed_tx.clone();
            let request_connections = request_connections.clone();
            std::thread::spawn(move || {
                let Some(first) = conn.read_json() else { return };
                if first["type"] == "subscribe_events" {
                    conn.send(&[ack()]);
                    // Hold the stream open until the client goes.
                    let _ = conn.read_json();
                    return;
                }
                let close_after_first = request_connections.fetch_add(1, Ordering::SeqCst) == 0;
                let mut next = Some(first);
                while let Some(request) = next {
                    let _ = requests.send(request);
                    conn.send(&[json!({"Ok":"Handled"})]);
                    if close_after_first {
                        conn.close();
                        let _ = closed.send(());
                        return;
                    }
                    next = conn.read_json();
                }
            });
        }
    });

    let sub = wiri_shell_core::ipc::spawn(Some(name));
    let recv = || requests_rx.recv_timeout(Duration::from_secs(10)).expect("a request");
    // As a bar would: commands once the daemon is there.
    wait_for(&sub.updates, "the subscription", |s| s.connected);

    sub.commands.send(Command::FocusWorkspace { id: 4294967297 });
    assert_eq!(
        recv(),
        json!({"Action":{"FocusWorkspace":{"reference":{"Id":4294967297u64}}}})
    );
    // The daemon closed that connection; the next command reconnects.
    closed_rx.recv_timeout(Duration::from_secs(10)).unwrap();

    let sender = sub.commands.clone();
    sender.send(Command::FocusWindow { id: 328756 });
    assert_eq!(recv(), json!({"Action":{"FocusWindow":{"id":328756}}}));
    sender.send(Command::ToggleOverview);
    assert_eq!(recv(), json!({"Action":{"ToggleOverview":{}}}));
}

/// A daemon "generation": acks subscriptions (then sends `events`) and
/// forwards every request line, until [`Generation::stop`] drops every
/// connection as a daemon that exits would.
struct Generation {
    name: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// The next JSON line, or `None` once `stop` is set or the client went away.
/// Polls (test code): a blocking read cannot be interrupted from another
/// thread, since synchronous I/O on one pipe handle is serialised.
fn read_json_until(conn: &mut Conn, stop: &std::sync::atomic::AtomicBool) -> Option<Value> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::Pipes::PeekNamedPipe;
    loop {
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        if conn.0.buffer().contains(&b'\n') {
            return conn.read_json();
        }
        let mut available = 0u32;
        let handle = HANDLE(conn.0.get_ref().as_raw_handle());
        if unsafe { PeekNamedPipe(handle, None, 0, None, Some(&mut available), None) }.is_err() {
            return None;
        }
        if available > 0 {
            return conn.read_json();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Generation {
    fn start(name: &str, events: Vec<Value>, requests: mpsc::Sender<Value>) -> Generation {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let stop = Arc::new(AtomicBool::new(false));
        let (pipe, stopped) = (name.to_string(), stop.clone());
        let mut current = Instance::create(name);
        std::thread::spawn(move || loop {
            let spare = Instance::create(&pipe);
            let mut conn = current.accept();
            current = spare;
            if stopped.load(Ordering::SeqCst) {
                return;
            }
            let (events, requests, stop) = (events.clone(), requests.clone(), stopped.clone());
            // Each connection ends (is closed) when `stop` is set.
            std::thread::spawn(move || {
                let Some(first) = read_json_until(&mut conn, &stop) else { return };
                if first["type"] == "subscribe_events" {
                    conn.send(&[ack()]);
                    conn.send(&events);
                    let _ = read_json_until(&mut conn, &stop);
                    return;
                }
                let mut next = Some(first);
                while let Some(request) = next {
                    let _ = requests.send(request);
                    conn.send(&[json!({"Ok":"Handled"})]);
                    next = read_json_until(&mut conn, &stop);
                }
            });
        });
        Generation {
            name: name.to_string(),
            stop,
        }
    }

    fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the listener so it sees `stop` and drops its spare instance.
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.name);
    }
}

#[test]
fn claims_are_resent_to_a_restarted_daemon_and_keys_arrive() {
    let name = unique_pipe();
    let (requests_tx, requests_rx) = mpsc::channel::<Value>();
    let recv = || {
        requests_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("a request")
    };
    let first = Generation::start(
        &name,
        vec![
            json!({"type":"shell_key","data":{"key":"launcher"}}),
            json!({"type":"shell_key","data":{"key":"from_the_future"}}),
            json!({"type":"shell_key","data":{"key":"volume_up"}}),
        ],
        requests_tx.clone(),
    );
    let sub = wiri_shell_core::ipc::spawn(Some(name.clone()));
    wait_for(&sub.updates, "the subscription", |s| s.connected);
    let key = || sub.keys.recv_blocking().expect("a key");
    assert_eq!(key(), ShellKey::Launcher);
    assert_eq!(key(), ShellKey::VolumeUp, "unknown keys are skipped");

    sub.commands
        .send(Command::ShellClaims(vec![Claim::Launcher, Claim::VolumeKeys]));
    let expected = json!({"ShellClaims":{"claims":["launcher","volume-keys"]}});
    assert_eq!(recv(), expected);

    // The daemon restarts: every connection drops, then a new one listens.
    first.stop();
    wait_for(&sub.updates, "the disconnect", |s| !s.connected);
    let _second = Generation::start(&name, vec![], requests_tx);
    wait_for(&sub.updates, "the reconnect", |s| s.connected);
    // Unasked, the claims reach the new daemon.
    assert_eq!(recv(), expected);
}
