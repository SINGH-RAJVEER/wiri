//! wiri-shell supervision: wiri starts `wiri-shell.exe` when the config says `shell { on }`,
//! restarts it with backoff when it exits on its own, and stops it gracefully on a reload that
//! turns it off and when wiri exits.
//!
//! One thread (`wiri-shell-supervisor`) owns the shell process and sleeps in `recv` until a
//! command, the shell's exit or a pending restart needs it; a second thread per running shell
//! sleeps in `WaitForSingleObject` on the process and reports its exit.  Nothing polls, and
//! nothing here touches the layout engine.
//!
//! ## Stopping the shell
//!
//! wiri-shell is a console-subsystem program that cleans up (app bars removed, taskbar shown
//! again) on Ctrl+C, Ctrl+Break, console close, logoff and shutdown.  wiri starts it in a
//! process group of its own (`CREATE_NEW_PROCESS_GROUP`) and asks it to quit with
//! `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, <its group>)`.  That needs no change in the shell
//! and reaches only the shell (wiri is not in its group).  The event can only be generated on a
//! console wiri is attached to:
//!
//! * wiri without a console (the release daemon): the shell gets a console of its own without
//!   a window (`CREATE_NO_WINDOW`, so nothing flashes), and wiri attaches to it just for the
//!   call (`AttachConsole` / `GenerateConsoleCtrlEvent` / `FreeConsole`);
//! * wiri with a console (`-v` from a terminal, debug builds): the shell shares it, so its log
//!   shows next to wiri's, and the event is generated on it directly.  Ctrl+C typed there does
//!   not reach the shell (a new process group ignores Ctrl+C); wiri stops it as it quits.
//!
//! When the shell has not exited [`STOP_GRACE`] after the request, it is terminated.
//!
//! The shell runs in a job object that kills it when the job's last handle (wiri's) closes, so
//! a wiri that crashes or is killed does not leave an orphaned bar behind (the shell's own state
//! file brings a hidden taskbar back on its next start).

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tracing::{error, info, warn};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Console::{
    AttachConsole, FreeConsole, GenerateConsoleCtrlEvent, GetConsoleProcessList, CTRL_BREAK_EVENT,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, ResumeThread, TerminateProcess, WaitForSingleObject,
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, INFINITE,
};

use crate::config::shell_config::ShellConfig;

/// The shell's executable, looked for next to `wiri.exe`, then on PATH.
pub const SHELL_EXE: &str = "wiri-shell.exe";

/// How long the shell has to clean up after it is asked to quit before it is terminated.
pub const STOP_GRACE: Duration = Duration::from_secs(3);

/// After `TerminateProcess`, how long to wait for the process to be gone.
const TERMINATE_WAIT: Duration = Duration::from_secs(2);

// ---- the restart policy ----------------------------------------------------------------------

/// What to do after the shell exited without being asked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterExit {
    /// Start it again after this delay.
    RestartIn(Duration),
    /// It exited quickly this many times in a row: leave it stopped.
    GiveUp { exits: u32 },
}

/// Restart backoff: 1 s, doubling to 30 s; a shell that ran [`Backoff::STABLE`] starts over at
/// 1 s; the [`Backoff::MAX_QUICK_EXITS`]th quick exit in a row gives up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backoff {
    next: Duration,
    quick_exits: u32,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

impl Backoff {
    pub const FIRST: Duration = Duration::from_secs(1);
    pub const MAX: Duration = Duration::from_secs(30);
    /// A shell that ran this long was working: its exit is not part of a crash loop.
    pub const STABLE: Duration = Duration::from_secs(60);
    /// Quick exits in a row after which the shell is left stopped (restarts in between:
    /// 1, 2, 4, 8, 16, 30, 30 s).
    pub const MAX_QUICK_EXITS: u32 = 8;

    pub fn new() -> Self {
        Self {
            next: Self::FIRST,
            quick_exits: 0,
        }
    }

    /// The shell exited on its own after running for `ran_for`.
    pub fn after_exit(&mut self, ran_for: Duration) -> AfterExit {
        if ran_for >= Self::STABLE {
            *self = Self::new();
        }
        self.quick_exits += 1;
        if self.quick_exits >= Self::MAX_QUICK_EXITS {
            return AfterExit::GiveUp {
                exits: self.quick_exits,
            };
        }
        let delay = self.next;
        self.next = (self.next * 2).min(Self::MAX);
        AfterExit::RestartIn(delay)
    }
}

// ---- how the shell is started ----------------------------------------------------------------

/// What the running shell was started with: a change needs a new process.
///
/// Empty today: every option, `replace-taskbar` included, reaches the running
/// shell over IPC (`shell_config_changed`) and is applied live, so only `on`
/// starts or stops the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Launch {}

fn launch_of(config: &ShellConfig) -> Option<Launch> {
    config.on.then_some(Launch {})
}

/// The shell's arguments (after its own path).
fn shell_args(pipe: &str, _launch: Launch) -> Vec<String> {
    vec!["--pipe".to_string(), pipe.to_string()]
}

/// `wiri-shell.exe` next to the running `wiri.exe`, else the one the child PATH finds.
fn locate_with(
    beside: Option<PathBuf>,
    exists: impl Fn(&Path) -> bool,
    on_path: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    beside.filter(|path| exists(path)).or_else(on_path)
}

fn locate() -> Option<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(SHELL_EXE)));
    locate_with(
        beside,
        |path| path.is_file(),
        || super::spawner::find_on_child_path(SHELL_EXE),
    )
}

/// Whether wiri is attached to a console (the shell then shares it).
fn has_console() -> bool {
    let mut ids = [0u32; 1];
    // SAFETY: the buffer is valid for its length; the call only writes process ids into it.
    unsafe { GetConsoleProcessList(&mut ids) > 0 }
}

/// The job every shell runs in; it is killed when wiri's handle closes (wiri exits).
fn job() -> Option<HANDLE> {
    static JOB: OnceLock<Option<isize>> = OnceLock::new();
    let raw = JOB.get_or_init(|| {
        // SAFETY: plain Win32 calls; the limit structure outlives the call that reads it.
        unsafe {
            let job = match CreateJobObjectW(None, None) {
                Ok(job) => job,
                Err(e) => {
                    warn!("wiri-shell: no job object ({e}); it will outlive a crashed wiri");
                    return None;
                }
            };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if let Err(e) = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) {
                warn!("wiri-shell: job limits not set ({e})");
            }
            // Never closed: wiri's exit closes it, which is what ends the shell after a crash.
            Some(job.0 as isize)
        }
    });
    raw.map(|raw| HANDLE(raw as *mut std::ffi::c_void))
}

/// A started shell.
struct Child {
    process: Arc<OwnedHandle>,
    pid: u32,
    started: Instant,
    generation: u64,
    shares_console: bool,
}

impl Child {
    fn handle(&self) -> HANDLE {
        HANDLE(self.process.as_raw_handle())
    }

    /// Wait up to `timeout` for the process to end.
    fn wait(&self, timeout: Duration) -> bool {
        let ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
        // SAFETY: the handle is open for as long as `self.process` lives.
        unsafe { WaitForSingleObject(self.handle(), ms) == WAIT_OBJECT_0 }
    }
}

fn start(exe: &Path, launch: Launch, generation: u64) -> anyhow::Result<Child> {
    let shares_console = has_console();
    let mut flags = CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED;
    if !shares_console {
        // A console of its own, without a window: nothing flashes, and wiri can still send it
        // Ctrl+Break.
        flags |= CREATE_NO_WINDOW;
    }
    let mut argv = vec![exe.display().to_string()];
    argv.extend(shell_args(&crate::ipc::pipe_path(), launch));
    let pi = super::spawner::spawn_owned(exe, &argv, flags)?;
    // SAFETY: CreateProcessW handed these handles to us; each is owned exactly once from here.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(pi.hProcess.0),
            OwnedHandle::from_raw_handle(pi.hThread.0),
        )
    };
    if let Some(job) = job() {
        // SAFETY: both handles are open; the process has not run any code yet (suspended).
        if let Err(e) = unsafe { AssignProcessToJobObject(job, HANDLE(process.as_raw_handle())) } {
            warn!("wiri-shell: not placed in wiri's job ({e}); it will outlive a crashed wiri");
        }
    }
    // SAFETY: the primary thread handle is open and was created suspended.
    if unsafe { ResumeThread(HANDLE(thread.as_raw_handle())) } == u32::MAX {
        // SAFETY: the process handle is open.
        unsafe {
            let _ = TerminateProcess(HANDLE(process.as_raw_handle()), 1);
        }
        anyhow::bail!(
            "could not resume wiri-shell: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(Child {
        process: Arc::new(process),
        pid: pi.dwProcessId,
        started: Instant::now(),
        generation,
        shares_console,
    })
}

/// Ask the shell to clean up and quit: Ctrl+Break to its process group (see the module docs).
fn request_quit(child: &Child) -> windows::core::Result<()> {
    // Attaching changes the console of the whole process: one at a time.
    static CONSOLE: parking_lot::Mutex<()> = parking_lot::const_mutex(());
    let _one_at_a_time = CONSOLE.lock();
    // SAFETY: plain console calls; wiri is detached again before the lock is released.
    unsafe {
        if child.shares_console {
            return GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.pid);
        }
        AttachConsole(child.pid)?;
        let sent = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.pid);
        let _ = FreeConsole();
        sent
    }
}

// ---- the supervisor thread -------------------------------------------------------------------

enum Command {
    Configure(ShellConfig),
    Exited { generation: u64, code: u32 },
    Shutdown(mpsc::Sender<()>),
}

/// Owns wiri-shell for the lifetime of wiri.  See the module docs.
pub struct ShellSupervisor {
    commands: mpsc::Sender<Command>,
    thread: parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ShellSupervisor {
    /// Start the (idle) supervisor thread.  Nothing is started until [`Self::configure`] says
    /// `on`.
    pub fn start() -> Self {
        let (commands, receiver) = mpsc::channel();
        let events = commands.clone();
        let thread = std::thread::Builder::new()
            .name("wiri-shell-supervisor".into())
            .spawn(move || Supervisor::new(events).run(receiver))
            .map_err(|e| error!("wiri-shell: the supervisor thread did not start: {e}"))
            .ok();
        Self {
            commands,
            thread: parking_lot::Mutex::new(thread),
        }
    }

    /// The `shell { }` section of a config that loaded (at startup and after every good
    /// reload).  Returns at once; the shell is started, restarted or stopped on the
    /// supervisor's thread.
    pub fn configure(&self, config: &ShellConfig) {
        let _ = self.commands.send(Command::Configure(config.clone()));
    }

    /// Stop the shell gracefully (within [`STOP_GRACE`], then terminated) and the supervisor.
    /// Blocks until both are done.  Called once wiri is quitting; later calls do nothing.
    pub fn shutdown(&self) {
        let Some(thread) = self.thread.lock().take() else {
            return;
        };
        let (done, finished) = mpsc::channel();
        if self.commands.send(Command::Shutdown(done)).is_ok() {
            let _ = finished.recv_timeout(STOP_GRACE + TERMINATE_WAIT + Duration::from_secs(1));
        }
        if thread.is_finished() {
            let _ = thread.join();
        }
    }
}

impl Drop for ShellSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Supervisor {
    /// What the config asks for (`None`: the shell is off).
    wanted: Option<Launch>,
    child: Option<Child>,
    backoff: Backoff,
    restart_at: Option<Instant>,
    /// Numbers the shells started, so that a late exit report of a stopped one is ignored.
    generation: u64,
    missing_reported: bool,
    events: mpsc::Sender<Command>,
}

impl Supervisor {
    fn new(events: mpsc::Sender<Command>) -> Self {
        Self {
            wanted: None,
            child: None,
            backoff: Backoff::new(),
            restart_at: None,
            generation: 0,
            missing_reported: false,
            events,
        }
    }

    fn run(mut self, commands: mpsc::Receiver<Command>) {
        loop {
            let command = match self.restart_at {
                Some(at) => {
                    match commands.recv_timeout(at.saturating_duration_since(Instant::now())) {
                        Ok(command) => Some(command),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match commands.recv() {
                    Ok(command) => Some(command),
                    Err(_) => break,
                },
            };
            match command {
                None => {
                    self.restart_at = None;
                    self.launch();
                }
                Some(Command::Configure(config)) => self.configure(&config),
                Some(Command::Exited { generation, code }) => self.exited(generation, code),
                Some(Command::Shutdown(done)) => {
                    self.stop();
                    let _ = done.send(());
                    return;
                }
            }
        }
        self.stop();
    }

    fn configure(&mut self, config: &ShellConfig) {
        let wanted = launch_of(config);
        if wanted != self.wanted {
            // Turned on, off, or `replace-taskbar` changed (the shell reads it at start).
            self.stop();
            self.wanted = wanted;
            self.restart_at = None;
            self.backoff = Backoff::new();
            match wanted {
                Some(_) => self.launch(),
                None => info!("wiri-shell: off"),
            }
        } else if self.wanted.is_some() && self.child.is_none() && self.restart_at.is_none() {
            // It is on but not running: it was not found, or it gave up.  A reload tries again.
            self.backoff = Backoff::new();
            self.launch();
        }
    }

    fn launch(&mut self) {
        let Some(launch) = self.wanted else {
            return;
        };
        let Some(exe) = locate() else {
            if !self.missing_reported {
                self.missing_reported = true;
                warn!(
                    "wiri-shell: {SHELL_EXE} was found neither next to wiri.exe nor on PATH; \
                     the bar is not shown (set `shell {{ off }}` to stop this message)"
                );
                crate::hooks::tray::balloon(
                    "wiri: status bar not found",
                    &format!(
                        "{SHELL_EXE} is not next to wiri.exe or on PATH, so the bar is not shown. \
                         Install it, or turn it off with shell {{ off }} in the config."
                    ),
                );
            }
            return;
        };
        self.generation += 1;
        match start(&exe, launch, self.generation) {
            Ok(child) => {
                info!("wiri-shell: started {} (pid {})", exe.display(), child.pid);
                self.watch(&child);
                self.child = Some(child);
            }
            Err(e) => {
                warn!("wiri-shell: could not start {}: {e:#}", exe.display());
                // A start that fails is a crash that happened at once.
                self.schedule_restart(Duration::ZERO, None);
            }
        }
    }

    /// Report the shell's exit, whenever it happens, from a thread that sleeps until then.
    fn watch(&self, child: &Child) {
        let process = Arc::clone(&child.process);
        let generation = child.generation;
        let events = self.events.clone();
        let spawned = std::thread::Builder::new()
            .name("wiri-shell-watch".into())
            .spawn(move || {
                let handle = HANDLE(process.as_raw_handle());
                let mut code = 0u32;
                // SAFETY: `process` keeps the handle open for the whole closure.
                unsafe {
                    WaitForSingleObject(handle, INFINITE);
                    let _ = GetExitCodeProcess(handle, &mut code);
                }
                let _ = events.send(Command::Exited { generation, code });
            });
        if let Err(e) = spawned {
            warn!("wiri-shell: its exit cannot be watched ({e}); it will not be restarted");
        }
    }

    fn exited(&mut self, generation: u64, code: u32) {
        if self
            .child
            .as_ref()
            .map_or(true, |child| child.generation != generation)
        {
            return; // A shell that was stopped on purpose.
        }
        let child = self.child.take().expect("checked above");
        self.schedule_restart(child.started.elapsed(), Some(code));
    }

    fn schedule_restart(&mut self, ran_for: Duration, code: Option<u32>) {
        let how = match code {
            Some(code) => format!(
                "exited (code {code:#x}) after {:.1} s",
                ran_for.as_secs_f64()
            ),
            None => "did not start".to_string(),
        };
        match self.backoff.after_exit(ran_for) {
            AfterExit::RestartIn(delay) => {
                warn!("wiri-shell {how}; restarting in {} s", delay.as_secs_f64());
                self.restart_at = Some(Instant::now() + delay);
            }
            AfterExit::GiveUp { exits } => {
                error!(
                    "wiri-shell {how}; it stopped {exits} times in a row within {} s of starting, \
                     so it is not restarted again (reload the config to try again)",
                    Backoff::STABLE.as_secs()
                );
                crate::hooks::tray::balloon(
                    "wiri: status bar stopped",
                    &format!(
                        "wiri-shell stopped {exits} times in a row and is not restarted. \
                         Reload the config to try again."
                    ),
                );
            }
        }
    }

    /// Stop the running shell, if any: ask it to quit, then terminate it after [`STOP_GRACE`].
    fn stop(&mut self) {
        self.restart_at = None;
        let Some(child) = self.child.take() else {
            return;
        };
        info!("wiri-shell: stopping (pid {})", child.pid);
        match request_quit(&child) {
            Ok(()) => {
                if child.wait(STOP_GRACE) {
                    info!("wiri-shell: stopped");
                    return;
                }
                warn!(
                    "wiri-shell: still running {} s after it was asked to quit; terminating it",
                    STOP_GRACE.as_secs()
                );
            }
            Err(e) => {
                if child.wait(Duration::ZERO) {
                    return; // It was gone already.
                }
                warn!("wiri-shell: could not ask it to quit ({e}); terminating it");
            }
        }
        // SAFETY: the process handle is open for as long as `child` lives.
        unsafe {
            let _ = TerminateProcess(child.handle(), 1);
        }
        child.wait(TERMINATE_WAIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn quick_exits_back_off_from_one_second_doubling_to_thirty() {
        let mut backoff = Backoff::new();
        let delays: Vec<AfterExit> = (0..7).map(|_| backoff.after_exit(secs(2))).collect();
        assert_eq!(
            delays,
            [1, 2, 4, 8, 16, 30, 30].map(|s| AfterExit::RestartIn(secs(s)))
        );
    }

    #[test]
    fn the_eighth_quick_exit_in_a_row_gives_up() {
        let mut backoff = Backoff::new();
        for _ in 1..Backoff::MAX_QUICK_EXITS {
            assert!(matches!(
                backoff.after_exit(Duration::ZERO),
                AfterExit::RestartIn(_)
            ));
        }
        assert_eq!(
            backoff.after_exit(Duration::ZERO),
            AfterExit::GiveUp { exits: 8 }
        );
    }

    #[test]
    fn a_shell_that_ran_a_minute_starts_the_backoff_over() {
        let mut backoff = Backoff::new();
        for _ in 0..5 {
            backoff.after_exit(secs(1));
        }
        assert_eq!(
            backoff.after_exit(Backoff::STABLE),
            AfterExit::RestartIn(secs(1))
        );
        assert_eq!(backoff.after_exit(secs(1)), AfterExit::RestartIn(secs(2)));
        // Just under a minute is still a quick exit.
        let mut backoff = Backoff::new();
        backoff.after_exit(secs(1));
        assert_eq!(backoff.after_exit(secs(59)), AfterExit::RestartIn(secs(2)));
    }

    #[test]
    fn long_runs_between_crashes_never_give_up() {
        let mut backoff = Backoff::new();
        for _ in 0..100 {
            assert_eq!(
                backoff.after_exit(secs(3600)),
                AfterExit::RestartIn(secs(1))
            );
        }
    }

    #[test]
    fn the_shell_runs_only_when_on_and_other_options_need_no_restart() {
        let mut config = ShellConfig::default();
        assert_eq!(launch_of(&config), None);
        config.replace_taskbar = true;
        assert_eq!(launch_of(&config), None);
        config.on = true;
        let running = launch_of(&config);
        assert_eq!(running, Some(Launch {}));
        // Everything else reaches the running shell over IPC.
        config.replace_taskbar = false;
        config.bar.height = 48;
        assert_eq!(launch_of(&config), running);
    }

    #[test]
    fn the_shell_is_told_wiri_s_pipe() {
        assert_eq!(
            shell_args(r"\\.\pipe\wiri_control_me_1", Launch {}),
            ["--pipe", r"\\.\pipe\wiri_control_me_1"]
        );
    }

    #[test]
    fn the_shell_next_to_wiri_wins_over_the_one_on_path() {
        let beside = PathBuf::from(r"C:\wiri\wiri-shell.exe");
        let on_path = PathBuf::from(r"C:\tools\wiri-shell.exe");
        assert_eq!(
            locate_with(Some(beside.clone()), |_| true, || Some(on_path.clone())),
            Some(beside.clone())
        );
        assert_eq!(
            locate_with(Some(beside.clone()), |_| false, || Some(on_path.clone())),
            Some(on_path.clone())
        );
        assert_eq!(
            locate_with(None, |_| true, || Some(on_path.clone())),
            Some(on_path)
        );
        assert_eq!(locate_with(Some(beside), |_| false, || None), None);
    }

    /// The supervisor with nothing to run: turning the shell off when it is off, and shutting
    /// down, start nothing and return promptly.
    #[test]
    fn an_idle_supervisor_shuts_down_at_once() {
        let supervisor = ShellSupervisor::start();
        supervisor.configure(&ShellConfig::default());
        let started = Instant::now();
        supervisor.shutdown();
        assert!(started.elapsed() < Duration::from_secs(1));
        supervisor.shutdown();
    }
}
