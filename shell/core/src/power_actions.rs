//! The power menu's actions: lock, sleep, sign out, restart and shut down.
//!
//! Each is one documented Win32 call, run when the user picks it (no state, no
//! thread, nothing while idle):
//!
//! - **Lock:** `LockWorkStation`.
//! - **Sleep:** `SetSuspendState` after enabling `SeShutdownPrivilege` (wake events allowed).
//! - **Sign out:** `ExitWindowsEx(EWX_LOGOFF)`.
//! - **Restart / Shut down:** `ExitWindowsEx(EWX_REBOOT / EWX_POWEROFF)` after
//!   enabling `SeShutdownPrivilege` on our token (a standard user has it, but
//!   disabled). Apps are asked to close as usual (no force flag), so one with
//!   unsaved work can still hold the shutdown, as with Start's menu.
//!
//! Restart and shut down pass the `planned` reason code that Start's own menu
//! uses, so the event log reads the same.

use anyhow::{Context, Result};
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_SUCCESS, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Power::SetSuspendState;
use windows::Win32::System::Shutdown::{
    ExitWindowsEx, LockWorkStation, EWX_LOGOFF, EWX_POWEROFF, EWX_REBOOT, EXIT_WINDOWS_FLAGS,
    SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_OTHER, SHTDN_REASON_MINOR_OTHER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// What the power menu offers, in the order it lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Lock,
    Sleep,
    SignOut,
    Restart,
    ShutDown,
}

impl PowerAction {
    pub const ALL: [PowerAction; 5] = [
        PowerAction::Lock,
        PowerAction::Sleep,
        PowerAction::SignOut,
        PowerAction::Restart,
        PowerAction::ShutDown,
    ];

    /// The menu label.
    pub fn label(self) -> &'static str {
        match self {
            PowerAction::Lock => "Lock",
            PowerAction::Sleep => "Sleep",
            PowerAction::SignOut => "Sign out",
            PowerAction::Restart => "Restart",
            PowerAction::ShutDown => "Shut down",
        }
    }

    /// The `ExitWindowsEx` flags, for the actions that end the session.
    fn exit_flags(self) -> Option<EXIT_WINDOWS_FLAGS> {
        match self {
            PowerAction::SignOut => Some(EWX_LOGOFF),
            PowerAction::Restart => Some(EWX_REBOOT),
            PowerAction::ShutDown => Some(EWX_POWEROFF),
            PowerAction::Lock | PowerAction::Sleep => None,
        }
    }

    /// Whether the action needs `SeShutdownPrivilege` enabled first.
    fn needs_shutdown_privilege(self) -> bool {
        matches!(
            self,
            PowerAction::Sleep | PowerAction::Restart | PowerAction::ShutDown
        )
    }
}

/// Do `action` now.
pub fn run(action: PowerAction) -> Result<()> {
    tracing::info!(?action, "power action");
    if action.needs_shutdown_privilege() {
        enable_shutdown_privilege()?;
    }
    match action {
        PowerAction::Lock => unsafe { LockWorkStation() }.context("LockWorkStation"),
        PowerAction::Sleep => {
            // FALSE: sleep, not hibernate; FALSE: (ignored); FALSE: wake events allowed.
            if unsafe { SetSuspendState(false, false, false) } {
                Ok(())
            } else {
                Err(windows::core::Error::from_win32()).context("SetSuspendState")
            }
        }
        _ => {
            let flags = action.exit_flags().expect("session-ending action");
            let reason =
                SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_MINOR_OTHER | SHTDN_REASON_FLAG_PLANNED;
            unsafe { ExitWindowsEx(flags, reason) }.context("ExitWindowsEx")
        }
    }
}

/// Enable `SeShutdownPrivilege` on this process's token.
fn enable_shutdown_privilege() -> Result<()> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .context("OpenProcessToken")?;
    let result = (|| {
        let mut luid = LUID::default();
        unsafe { LookupPrivilegeValueW(None, w!("SeShutdownPrivilege"), &mut luid) }
            .context("LookupPrivilegeValueW")?;
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        unsafe { AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None) }
            .context("AdjustTokenPrivileges")?;
        let status = unsafe { GetLastError() };
        if status != ERROR_SUCCESS {
            return Err(windows::core::Error::from(status.to_hresult()))
                .context("Enable SeShutdownPrivilege");
        }
        Ok(())
    })();
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // Never `run` here: every action would act on the machine running the tests.

    #[test]
    fn menu_order_labels_and_flags() {
        let labels: Vec<_> = PowerAction::ALL.iter().map(|a| a.label()).collect();
        assert_eq!(
            labels,
            ["Lock", "Sleep", "Sign out", "Restart", "Shut down"]
        );
        assert_eq!(PowerAction::SignOut.exit_flags(), Some(EWX_LOGOFF));
        assert_eq!(PowerAction::Restart.exit_flags(), Some(EWX_REBOOT));
        assert_eq!(PowerAction::ShutDown.exit_flags(), Some(EWX_POWEROFF));
        assert_eq!(PowerAction::Lock.exit_flags(), None);
        assert_eq!(PowerAction::Sleep.exit_flags(), None);
        assert!(PowerAction::Restart.needs_shutdown_privilege());
        assert!(PowerAction::ShutDown.needs_shutdown_privilege());
        assert!(PowerAction::Sleep.needs_shutdown_privilege());
        assert!(!PowerAction::SignOut.needs_shutdown_privilege());
    }
}
