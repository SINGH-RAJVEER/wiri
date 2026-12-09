//! A stand-in for wiri's IPC pipe, for trying the bar without the daemon:
//! it serves an event subscription with a small replay (two workspaces, a
//! window, keyboard layouts) followed by `shell_config_changed`, then sends
//! further configs on a schedule.  Requests are answered `{"Ok":"Handled"}`;
//! a `ShellClaims` request is logged as `fake_daemon: claims [...]`, and the
//! connection's claims are forgotten when it closes, as wiri does.
//!
//! ```text
//! cargo run -p wiri-shell-core --example fake_daemon -- <PIPE> <OUTPUT> <CONFIG> [<SECS> <CONFIG>]...
//! wiri-shell --pipe <PIPE>
//! ```
//!
//! `OUTPUT` is the monitor device the workspaces are on (`\\.\DISPLAY1`);
//! each `CONFIG` is the JSON of a `ShellConfig` (or `@file` holding it), or
//! `switch:<ID>` to make workspace 1, 2 or 3 the active one instead (as a
//! workspace switch in wiri would), or `key:<NAME>` to send
//! `{"type":"shell_key","data":{"key":"<NAME>"}}` (`launcher`,
//! `quick_settings`, `volume_up`, ...), as wiri does for a claimed key; each
//! `SECS` is the delay before the next one is sent.  It serves until killed.
#![cfg(windows)]

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::time::Duration;

use serde_json::{json, Value};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

fn instance(name: &str) -> File {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe {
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
    unsafe { File::from_raw_handle(handle.0) }
}

fn send(conn: &mut File, value: &Value) -> std::io::Result<()> {
    let mut line = value.to_string();
    line.push('\n');
    conn.write_all(line.as_bytes())
}

fn workspaces(output: &str, active: u64) -> Value {
    json!({"type":"workspaces_changed","data":{"workspaces":[
        {"id":1,"idx":1,"name":null,"output":output,"is_active":active == 1,"is_focused":active == 1,"active_window_id":42},
        {"id":2,"idx":2,"name":"dev","output":output,"is_active":active == 2,"is_focused":active == 2,"active_window_id":43},
        {"id":3,"idx":3,"name":null,"output":output,"is_urgent":true,"is_active":active == 3,"is_focused":active == 3}
    ]}})
}

fn replay(output: &str) -> Vec<Value> {
    vec![
        workspaces(output, 1),
        json!({"type":"windows_changed","data":{"windows":[
            {"id":42,"title":"fake_daemon: a long window title that shows how the centre zone truncates when it has to","app_id":"x.exe","workspace_id":1,"is_focused":true,"output":output},
            {"id":43,"title":"Notes","app_id":"notepad.exe","workspace_id":2,"output":output}
        ]}}),
        json!({"type":"keyboard_layouts_changed","data":{"keyboard_layouts":{"names":["US","German"],"current_idx":0}}}),
        json!({"type":"config_loaded","data":{"failed":false}}),
    ]
}

fn config_event(config: &Value) -> Value {
    json!({"type":"shell_config_changed","data":{"config":config}})
}

fn serve(mut conn: File, output: String, schedule: Vec<(Duration, Value)>) {
    let mut reader = BufReader::new(conn.try_clone().expect("clone the pipe"));
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let first: Value = serde_json::from_str(line.trim_end()).unwrap_or(Value::Null);
    if first["type"] != "subscribe_events" {
        // A request connection: answer every line.
        let mut claimed = false;
        loop {
            let request: Value = serde_json::from_str(line.trim_end()).unwrap_or(Value::Null);
            match request.get("ShellClaims") {
                Some(claims) => {
                    claimed = true;
                    eprintln!("fake_daemon: claims {}", claims["claims"]);
                }
                None => eprintln!("fake_daemon: request {}", line.trim_end()),
            }
            if send(&mut conn, &json!({"Ok":"Handled"})).is_err() {
                return;
            }
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                if claimed {
                    eprintln!("fake_daemon: claims released (connection closed)");
                }
                return;
            }
        }
    }
    eprintln!("fake_daemon: subscriber connected");
    let _ = send(
        &mut conn,
        &json!({"success":true,"subscription_id":1,"schema_version":"1.3"}),
    );
    for event in replay(&output) {
        let _ = send(&mut conn, &event);
    }
    for (delay, config) in schedule {
        std::thread::sleep(delay);
        let event = match config.as_str() {
            Some(s) if s.starts_with("switch:") => {
                workspaces(&output, s["switch:".len()..].parse().expect("switch:<ID>"))
            }
            Some(s) if s.starts_with("key:") => {
                json!({"type":"shell_key","data":{"key":&s["key:".len()..]}})
            }
            _ => config_event(&config),
        };
        eprintln!("fake_daemon: sending {event}");
        if send(&mut conn, &event).is_err() {
            return;
        }
    }
    // Hold the stream open until the client goes.
    line.clear();
    let _ = reader.read_line(&mut line);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 || args.len().is_multiple_of(2) {
        eprintln!("usage: fake_daemon <PIPE> <OUTPUT> <CONFIG> [<SECS> <CONFIG>]...");
        std::process::exit(2);
    }
    let pipe = args[0].clone();
    let output = args[1].clone();
    let mut schedule = vec![(Duration::ZERO, parse(&args[2]))];
    for pair in args[3..].chunks(2) {
        let secs: f64 = pair[0].parse().expect("SECS is a number");
        schedule.push((Duration::from_secs_f64(secs), parse(&pair[1])));
    }

    eprintln!("fake_daemon: serving {pipe}");
    let mut next = instance(&pipe);
    loop {
        let spare = instance(&pipe);
        let conn = next;
        next = spare;
        let handle = HANDLE(conn.as_raw_handle());
        // ERROR_PIPE_CONNECTED (a client was quicker) is success too.
        let _ = unsafe { ConnectNamedPipe(handle, None) };
        let (output, schedule) = (output.clone(), schedule.clone());
        std::thread::spawn(move || serve(conn, output, schedule));
    }
}

/// JSON, or `@path` to a file holding it (easier to pass from a script).
fn parse(config: &str) -> Value {
    if config.starts_with("switch:") || config.starts_with("key:") {
        return Value::String(config.to_string());
    }
    let text = match config.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).expect("read the CONFIG file"),
        None => config.to_string(),
    };
    serde_json::from_str(&text).expect("CONFIG is JSON")
}
