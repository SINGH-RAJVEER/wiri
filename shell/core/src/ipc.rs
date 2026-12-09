//! The named-pipe client: subscribes to wiri's event stream, keeps a
//! [`ShellState`] from it and sends [`Command`]s.
//!
//! CONTRACT (the bar crate depends on exactly this surface):
//!
//! ```ignore
//! let sub = wiri_shell_core::ipc::spawn(None);   // None: WIRI_PIPE or the default pipe name
//! // sub.updates: async_channel::Receiver<ShellState>; a full state after every change,
//! //              and `connected: false` while the daemon is unreachable (it reconnects).
//! // sub.keys: async_channel::Receiver<ShellKey>; each claimed key wiri reports.
//! // sub.commands: CommandSender (Clone + Send); `send` never blocks the caller.
//! sub.commands.send(Command::FocusWorkspace { id });
//! sub.commands.send(Command::ShellClaims(vec![Claim::Launcher]));
//! ```
//!
//! Two std threads do the work:
//!
//! - **events**: opens the pipe, sends `subscribe_events` (all types), reads the
//!   ack and then applies every event line to a [`ShellState`]
//!   (docs/IPC_PROTOCOL.md §6.2).  `updates` is a channel of capacity 1 fed
//!   with `force_send`, so the receiver always finds the newest full state and
//!   never a backlog.  A state is published when it differs from the last one
//!   published and no further complete line is already buffered (a burst, such
//!   as the replay after the ack, is published once, at its end).
//!   When the connection fails or ends, it publishes `ShellState::default()`
//!   (`connected: false`, everything else empty: ids from a daemon that is gone
//!   mean nothing to its successor, and the replay on reconnect rebuilds the
//!   whole state anyway) *except* `config`, the last `shell_config_changed`,
//!   which is kept, and seeds the next connection, until a daemon sends a new
//!   one.  A daemon restart then does not flip the bars to the default layout
//!   and position (re-registering every app bar twice) or show and re-hide the
//!   taskbar; wiri stops the shell when it exits for good, and a config that
//!   changed meanwhile arrives in the new daemon's replay.  It retries after
//!   250 ms, doubling to 5 s.  It exits
//!   when `updates` is closed (checked on every publish and between retries).
//!   `shell_key` events are not state: each goes to `keys` (capacity
//!   [`KEY_BACKLOG`]; a key that finds it full is dropped) as soon as it is
//!   read.  After every acked subscription it tells the command thread the
//!   daemon is (back) up.
//! - **commands**: takes [`Command`]s off an unbounded channel and sends each in
//!   niri's typed `Action` form on one persistent request connection (the event
//!   connection is dedicated to events), reconnecting when that connection is
//!   gone.  It exits when every [`CommandSender`] is dropped.
//!
//! **Claims.** wiri keeps a connection's `ShellClaims` only while that
//! connection is open, so a daemon restart loses them.  The command thread
//! remembers the last set sent and, when the event thread reports a new
//! subscription (the only sign of a restart that costs nothing while idle:
//! the command connection is never read between requests), sends it again;
//! a write to the old daemon's connection fails and is retried on a new one.
//! Re-sending to a daemon that never went away is harmless (the set replaces
//! itself).

mod events;
mod pipe_name;

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

use serde_json::{json, Value};
use tracing::{debug, info, trace, warn};

use crate::model::{Claim, Command, ShellKey, ShellState};
use events::{Applied, Tracker};

pub use pipe_name::PIPE_ENV_VAR;

/// A running client.  Dropping it stops nothing on its own; the worker threads
/// exit when both channels are closed.
pub struct Subscription {
    pub updates: async_channel::Receiver<ShellState>,
    /// Claimed keys wiri reported, in order.
    pub keys: async_channel::Receiver<ShellKey>,
    pub commands: CommandSender,
}

/// How many reported keys may wait for the bar before new ones are dropped.
pub const KEY_BACKLOG: usize = 32;

/// What the command thread takes off its channel.
#[derive(Debug)]
enum Request {
    Command(Command),
    /// The event thread's subscription was acked: the daemon is up, maybe a
    /// new one; re-send the claims.
    Subscribed,
}

#[derive(Clone)]
pub struct CommandSender {
    tx: async_channel::Sender<Request>,
}

impl CommandSender {
    /// Queue a command for the daemon.  Never blocks; drops it if the client is gone.
    pub fn send(&self, command: Command) {
        let _ = self.tx.try_send(Request::Command(command));
    }
}

/// Start the client on background threads.  `pipe` overrides the pipe path.
pub fn spawn(pipe: Option<String>) -> Subscription {
    let pipe = pipe_name::resolve(pipe.as_deref());
    info!(%pipe, "wiri IPC client starting");

    let (updates_tx, updates_rx) = async_channel::bounded(1);
    let (keys_tx, keys_rx) = async_channel::bounded(KEY_BACKLOG);
    let (commands_tx, commands_rx) = async_channel::unbounded();
    // Weak, so the command thread still exits when every `CommandSender` is gone.
    let subscribed = commands_tx.downgrade();

    let event_pipe = pipe.clone();
    std::thread::Builder::new()
        .name("wiri-shell-ipc-events".into())
        .spawn(move || {
            let sinks = Sinks {
                keys: &keys_tx,
                subscribed: &subscribed,
            };
            run_events(&event_pipe, &updates_tx, &sinks)
        })
        .expect("spawn the IPC event thread");
    std::thread::Builder::new()
        .name("wiri-shell-ipc-commands".into())
        .spawn(move || run_commands(&pipe, &commands_rx))
        .expect("spawn the IPC command thread");

    Subscription {
        updates: updates_rx,
        keys: keys_rx,
        commands: CommandSender { tx: commands_tx },
    }
}

/// The pipe [`spawn`]`(None)` connects to: `WIRI_PIPE`, else
/// `\\.\pipe\wiri_control_<user>_<session>` (docs/IPC_PROTOCOL.md §1).
pub fn pipe_path() -> String {
    pipe_name::resolve(None)
}

// ---- events ------------------------------------------------------------------------

const BACKOFF_FIRST: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(5);

/// The subscription request: every event type (docs/IPC_PROTOCOL.md §6.1).
const SUBSCRIBE: &str = "{\"type\":\"subscribe_events\",\"data\":{\"event_types\":[]}}\n";

/// Publishes states, skipping repeats.
struct Publisher<'a> {
    tx: &'a async_channel::Sender<ShellState>,
    last: Option<ShellState>,
}

impl Publisher<'_> {
    /// Publish `state` unless it is what was published last.  `false` when the
    /// receiver is gone and the thread should exit.
    fn publish(&mut self, state: &ShellState) -> bool {
        if self.last.as_ref() == Some(state) {
            return !self.tx.is_closed();
        }
        if self.tx.force_send(state.clone()).is_err() {
            return false;
        }
        self.last = Some(state.clone());
        true
    }
}

/// Where the event thread sends what is not state.
struct Sinks<'a> {
    keys: &'a async_channel::Sender<ShellKey>,
    /// The command thread, told after every acked subscription.
    subscribed: &'a async_channel::WeakSender<Request>,
}

impl Sinks<'_> {
    fn key(&self, key: ShellKey) {
        match self.keys.try_send(key) {
            Ok(()) => {}
            Err(async_channel::TrySendError::Full(_)) => {
                warn!(?key, "the bar is not taking keys; dropped one")
            }
            // Nobody listens for keys (a client without a bar).
            Err(async_channel::TrySendError::Closed(_)) => {}
        }
    }

    fn subscribed(&self) {
        if let Some(tx) = self.subscribed.upgrade() {
            let _ = tx.try_send(Request::Subscribed);
        }
    }
}

/// How one connection ended.
enum SessionEnd {
    /// The `updates` receiver is gone.
    ReceiverClosed,
    /// The connection failed or ended; `subscribed` when the daemon had acked.
    Lost { subscribed: bool, reason: String },
}

fn run_events(pipe: &str, tx: &async_channel::Sender<ShellState>, sinks: &Sinks<'_>) {
    let mut publisher = Publisher { tx, last: None };
    let mut backoff = BACKOFF_FIRST;
    let mut logged_failure = false;
    // The last shell config, kept across connections (see the module docs).
    let mut config = None;
    loop {
        let mut tracker = Tracker::default();
        tracker.state.config = config.take();
        let end = event_session(pipe, &mut publisher, &mut tracker, sinks);
        config = tracker.state.config.take();
        match end {
            SessionEnd::ReceiverClosed => break,
            SessionEnd::Lost { subscribed, reason } => {
                if subscribed {
                    info!(%reason, "wiri event stream ended; reconnecting");
                    backoff = BACKOFF_FIRST;
                    logged_failure = false;
                } else if !logged_failure {
                    // Logged once per outage; the retries are quiet.
                    info!(%pipe, %reason, "wiri is not reachable; retrying");
                    logged_failure = true;
                } else {
                    trace!(%reason, "wiri still not reachable");
                }
            }
        }
        let disconnected = ShellState {
            config: config.clone(),
            ..ShellState::default()
        };
        if !publisher.publish(&disconnected) {
            break;
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(BACKOFF_MAX);
        if tx.is_closed() {
            break;
        }
    }
    debug!("wiri IPC event thread exits: the receiver is gone");
}

fn open_pipe(pipe: &str) -> std::io::Result<File> {
    std::fs::OpenOptions::new().read(true).write(true).open(pipe)
}

/// `ERROR_PIPE_BUSY`: every instance of the pipe is taken for a moment.
const ERROR_PIPE_BUSY: i32 = 231;

/// [`open_pipe`] for a request: a busy pipe is retried for up to half a
/// second, since the command would otherwise be dropped.
fn open_request_pipe(pipe: &str) -> std::io::Result<File> {
    let mut tries = 0;
    loop {
        match open_pipe(pipe) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

/// One line without its `\n`/`\r\n`; `None` at the end of the stream.
fn read_line(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> std::io::Result<Option<()>> {
    buf.clear();
    if reader.read_until(b'\n', buf)? == 0 {
        return Ok(None);
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    Ok(Some(()))
}

/// One connection: subscribe, then apply events to `tracker` (which starts
/// disconnected, holding only the config kept from before) and publish.
fn event_session(
    pipe: &str,
    publisher: &mut Publisher<'_>,
    tracker: &mut Tracker,
    sinks: &Sinks<'_>,
) -> SessionEnd {
    let lost = |subscribed: bool, reason: String| SessionEnd::Lost { subscribed, reason };

    let mut file = match open_pipe(pipe) {
        Ok(file) => file,
        Err(e) => return lost(false, format!("connect: {e}")),
    };
    if let Err(e) = file.write_all(SUBSCRIBE.as_bytes()) {
        return lost(false, format!("subscribe: {e}"));
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line = Vec::new();

    // The ack (docs/IPC_PROTOCOL.md §5.3): {"success":true,"subscription_id":1,...}
    match read_line(&mut reader, &mut line) {
        Ok(Some(())) => {}
        Ok(None) => return lost(false, "closed before the ack".into()),
        Err(e) => return lost(false, format!("read the ack: {e}")),
    }
    let ack: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
    if ack.get("success") != Some(&Value::Bool(true)) {
        return lost(
            false,
            format!("subscription refused: {}", String::from_utf8_lossy(&line)),
        );
    }
    debug!(%ack, "subscribed to wiri's event stream");
    sinks.subscribed();

    tracker.state.connected = true;
    loop {
        // Publish once the burst that arrived is applied: when no further
        // complete line is waiting in the buffer, the next read may block.
        if !reader.buffer().contains(&b'\n') && !publisher.publish(&tracker.state) {
            return SessionEnd::ReceiverClosed;
        }
        match read_line(&mut reader, &mut line) {
            Ok(Some(())) => {}
            Ok(None) => return lost(true, "the daemon closed the stream".into()),
            Err(e) => return lost(true, format!("read: {e}")),
        }
        if line.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            debug!("ignoring an event line that is not UTF-8");
            continue;
        };
        match tracker.apply_line(text) {
            Ok(Applied::Known) => trace!(event = %text, "applied"),
            Ok(Applied::Key(key)) => {
                debug!(?key, "shell key");
                sinks.key(key);
            }
            Ok(Applied::Ignored) => {}
            Err(error) => debug!(%error, line = %text, "ignoring a malformed event line"),
        }
    }
}

// ---- commands ----------------------------------------------------------------------

/// A command as the request line wiri reads: niri's typed `Action` forms
/// (docs/IPC_PROTOCOL.md §3.2, §4.8), so wiri replies in niri's dialect
/// (`{"Ok":"Handled"}` / `{"Err":"..."}`).
pub(crate) fn command_json(command: &Command) -> Value {
    match command {
        // §4.8 "Typed workspace actions": `Id` is the workspace object's id.
        Command::FocusWorkspace { id } => {
            json!({"Action":{"FocusWorkspace":{"reference":{"Id":id}}}})
        }
        // niri's `FocusWindow { id }`; wiri runs `focus-window --id <hwnd>`.
        Command::FocusWindow { id } => json!({"Action":{"FocusWindow":{"id":id}}}),
        // niri's `ToggleOverview {}`; wiri runs `toggle-overview`.
        Command::ToggleOverview => json!({"Action":{"ToggleOverview":{}}}),
        // wiri's own request (wiri dialect only), not an `Action`.
        Command::ShellClaims(claims) => {
            let names: Vec<&str> = claims.iter().map(|c| c.name()).collect();
            json!({"ShellClaims":{"claims":names}})
        }
    }
}

/// What the command thread sends for one request: the command, or the
/// remembered claims after a (re)subscription (`None`: nothing to re-send).
/// Updates `claims` when the command is a new set.
fn next_command(request: Request, claims: &mut Vec<Claim>) -> Option<Command> {
    match request {
        Request::Command(command) => {
            if let Command::ShellClaims(set) = &command {
                claims.clone_from(set);
            }
            Some(command)
        }
        // A new daemon starts with no claims, so an empty set needs no message.
        Request::Subscribed if claims.is_empty() => None,
        Request::Subscribed => {
            debug!(?claims, "re-sending the shell's claims");
            Some(Command::ShellClaims(claims.clone()))
        }
    }
}

fn run_commands(pipe: &str, rx: &async_channel::Receiver<Request>) {
    let mut connection: Option<BufReader<File>> = None;
    // The last claims sent (or meant to be), kept for the next daemon.
    let mut claims = Vec::new();
    while let Ok(request) = rx.recv_blocking() {
        let Some(command) = next_command(request, &mut claims) else {
            continue;
        };
        let mut line = command_json(&command).to_string();
        line.push('\n');
        match send_request(pipe, &mut connection, &line) {
            Ok(reply) => match reply.get("Err") {
                Some(error) => warn!(?command, %error, "wiri refused a command"),
                None => debug!(?command, %reply, "command sent"),
            },
            Err(error) => {
                connection = None;
                warn!(?command, %error, "could not send a command to wiri; dropped");
            }
        }
    }
    debug!("wiri IPC command thread exits: every sender is gone");
}

/// Send one request line and read its reply, (re)connecting as needed.  A write
/// on a reused connection that fails (the daemon restarted since) is retried
/// once on a new connection: nothing was delivered.  A failure after the write
/// is not retried, since the command may have run.
fn send_request(
    pipe: &str,
    connection: &mut Option<BufReader<File>>,
    line: &str,
) -> std::io::Result<Value> {
    let reused = connection.is_some();
    let mut conn = match connection.take() {
        Some(conn) => conn,
        None => BufReader::new(open_request_pipe(pipe)?),
    };
    if let Err(e) = conn.get_mut().write_all(line.as_bytes()) {
        if !reused {
            return Err(e);
        }
        debug!(error = %e, "the request connection is gone; reconnecting");
        conn = BufReader::new(open_request_pipe(pipe)?);
        conn.get_mut().write_all(line.as_bytes())?;
    }
    let mut buf = Vec::new();
    if read_line(&mut conn, &mut buf)?.is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the daemon closed the connection before replying",
        ));
    }
    let reply = serde_json::from_slice(&buf).unwrap_or_else(|_| {
        Value::String(String::from_utf8_lossy(&buf).into_owned())
    });
    *connection = Some(conn);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_use_niris_typed_actions() {
        assert_eq!(
            command_json(&Command::FocusWorkspace { id: 42 }).to_string(),
            r#"{"Action":{"FocusWorkspace":{"reference":{"Id":42}}}}"#
        );
        assert_eq!(
            command_json(&Command::FocusWindow { id: 328756 }).to_string(),
            r#"{"Action":{"FocusWindow":{"id":328756}}}"#
        );
        assert_eq!(
            command_json(&Command::ToggleOverview).to_string(),
            r#"{"Action":{"ToggleOverview":{}}}"#
        );
    }

    #[test]
    fn claims_use_wiris_own_request() {
        assert_eq!(
            command_json(&Command::ShellClaims(vec![
                Claim::VolumeKeys,
                Claim::QuickSettings,
                Claim::TaskbarKeys,
                Claim::Launcher,
            ]))
            .to_string(),
            r#"{"ShellClaims":{"claims":["volume-keys","quick-settings","taskbar-keys","launcher"]}}"#
        );
        assert_eq!(
            command_json(&Command::ShellClaims(vec![])).to_string(),
            r#"{"ShellClaims":{"claims":[]}}"#
        );
    }

    #[test]
    fn claims_are_remembered_and_resent_after_a_subscription() {
        let mut claims = Vec::new();
        // Nothing claimed yet: a (re)subscription sends nothing.
        assert_eq!(next_command(Request::Subscribed, &mut claims), None);
        let set = vec![Claim::Launcher, Claim::VolumeKeys];
        assert_eq!(
            next_command(Request::Command(Command::ShellClaims(set.clone())), &mut claims),
            Some(Command::ShellClaims(set.clone()))
        );
        // Other commands pass through and keep the claims.
        assert_eq!(
            next_command(Request::Command(Command::ToggleOverview), &mut claims),
            Some(Command::ToggleOverview)
        );
        assert_eq!(
            next_command(Request::Subscribed, &mut claims),
            Some(Command::ShellClaims(set))
        );
        // Releasing them: nothing to re-send afterwards.
        next_command(Request::Command(Command::ShellClaims(vec![])), &mut claims);
        assert_eq!(next_command(Request::Subscribed, &mut claims), None);
    }

    #[test]
    fn ids_keep_their_full_u64_precision() {
        assert_eq!(
            command_json(&Command::FocusWorkspace { id: u64::MAX }).to_string(),
            r#"{"Action":{"FocusWorkspace":{"reference":{"Id":18446744073709551615}}}}"#
        );
        assert_eq!(
            command_json(&Command::FocusWorkspace { id: 4294967297 }).to_string(),
            r#"{"Action":{"FocusWorkspace":{"reference":{"Id":4294967297}}}}"#
        );
    }

    #[test]
    fn the_subscription_asks_for_every_event() {
        let value: Value = serde_json::from_str(SUBSCRIBE.trim_end()).unwrap();
        assert_eq!(value, json!({"type":"subscribe_events","data":{"event_types":[]}}));
        assert!(SUBSCRIBE.ends_with('\n') && !SUBSCRIBE.trim_end().contains('\n'));
    }

    #[test]
    fn lines_lose_their_terminators() {
        let mut input: &[u8] = b"{\"a\":1}\r\n{\"b\":2}\nlast";
        let mut buf = Vec::new();
        assert!(read_line(&mut input, &mut buf).unwrap().is_some());
        assert_eq!(buf, b"{\"a\":1}");
        assert!(read_line(&mut input, &mut buf).unwrap().is_some());
        assert_eq!(buf, b"{\"b\":2}");
        assert!(read_line(&mut input, &mut buf).unwrap().is_some());
        assert_eq!(buf, b"last");
        assert!(read_line(&mut input, &mut buf).unwrap().is_none());
    }

    #[test]
    fn the_publisher_skips_repeats_and_notices_a_closed_receiver() {
        let (tx, rx) = async_channel::bounded(1);
        let mut p = Publisher { tx: &tx, last: None };
        let mut s = ShellState::default();
        assert!(p.publish(&s));
        assert!(p.publish(&s));
        assert_eq!(rx.len(), 1);
        s.connected = true;
        assert!(p.publish(&s));
        // Capacity 1 with force_send: only the newest is waiting.
        assert_eq!(rx.len(), 1);
        assert_eq!(rx.try_recv().unwrap(), s);
        drop(rx);
        s.overview_open = true;
        assert!(!p.publish(&s));
    }
}
