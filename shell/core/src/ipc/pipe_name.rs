//! The pipe the daemon serves on, worked out exactly as the daemon does it
//! (`src/ipc/mod.rs` in the wiri repository): `WIRI_PIPE` first, else
//! `\\.\pipe\wiri_control_<user>_<session>` (docs/IPC_PROTOCOL.md §1).

/// The environment variable that names the pipe; it overrides the default.
pub const PIPE_ENV_VAR: &str = "WIRI_PIPE";

/// The pipe name without the user/session suffix.
const PIPE_PREFIX: &str = r"\\.\pipe\wiri_control";

/// The pipe to connect to: `explicit` if given and not blank, else `WIRI_PIPE`,
/// else the daemon's default for this user and session.
pub fn resolve(explicit: Option<&str>) -> String {
    if let Some(name) = explicit.map(str::trim).filter(|name| !name.is_empty()) {
        return name.to_string();
    }
    let over = std::env::var(PIPE_ENV_VAR).ok();
    pipe_path_with(over.as_deref(), &current_user_name(), current_session_id())
}

/// The pipe name for a given override, user and session.
pub(crate) fn pipe_path_with(over: Option<&str>, user: &str, session: u32) -> String {
    match over.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => name.to_string(),
        None => format!("{}_{}_{}", PIPE_PREFIX, sanitize_user_name(user), session),
    }
}

/// Letters, digits, `-`, `_` and `.` are kept, everything else becomes `_`;
/// an empty name becomes `user`.
pub(crate) fn sanitize_user_name(user: &str) -> String {
    let cleaned: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "user".to_string()
    } else {
        cleaned
    }
}

/// The name in a `GetUserNameW` buffer.  The length `GetUserNameW` reports
/// counts the terminating NUL, which must not become a `_` in the pipe name.
pub(crate) fn user_name_from_wide(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// The user this process runs as; empty when the system does not say.
#[cfg(windows)]
fn current_user_name() -> String {
    use windows::core::PWSTR;
    use windows::Win32::System::WindowsProgramming::GetUserNameW;

    // The first call asks how much room the name needs.
    let mut len: u32 = 0;
    unsafe {
        let _ = GetUserNameW(None, &mut len);
    }
    if len == 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; len as usize];
    let ok = unsafe { GetUserNameW(Some(PWSTR(buffer.as_mut_ptr())), &mut len) };
    if ok.is_err() {
        return String::new();
    }
    user_name_from_wide(&buffer[..(len as usize).min(buffer.len())])
}

#[cfg(not(windows))]
fn current_user_name() -> String {
    std::env::var("USER").unwrap_or_default()
}

/// The session this process runs in; 0 when the system does not say.
#[cfg(windows)]
fn current_session_id() -> u32 {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::GetCurrentProcessId;

    let mut session: u32 = 0;
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
    if ok.is_ok() {
        session
    } else {
        0
    }
}

#[cfg(not(windows))]
fn current_session_id() -> u32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_name_carries_user_and_session() {
        assert_eq!(
            pipe_path_with(None, "alice", 1),
            r"\\.\pipe\wiri_control_alice_1"
        );
    }

    #[test]
    fn user_names_are_made_safe() {
        assert_eq!(sanitize_user_name("Rajveer Singh"), "Rajveer_Singh");
        assert_eq!(sanitize_user_name(r"DOMAIN\bob"), "DOMAIN_bob");
        assert_eq!(sanitize_user_name("a.b-c_d9"), "a.b-c_d9");
        assert_eq!(sanitize_user_name("jörg"), "j_rg");
        assert_eq!(sanitize_user_name(""), "user");
        assert_eq!(
            pipe_path_with(None, "John Doe", 2),
            r"\\.\pipe\wiri_control_John_Doe_2"
        );
    }

    #[test]
    fn override_wins_when_not_blank() {
        assert_eq!(
            pipe_path_with(Some(r" \\.\pipe\custom "), "alice", 1),
            r"\\.\pipe\custom"
        );
        assert_eq!(
            pipe_path_with(Some("   "), "alice", 1),
            r"\\.\pipe\wiri_control_alice_1"
        );
        assert_eq!(resolve(Some(r"\\.\pipe\explicit")), r"\\.\pipe\explicit");
    }

    #[test]
    fn the_terminating_nul_is_not_part_of_the_name() {
        let wide: Vec<u16> = "ark\0".encode_utf16().collect();
        assert_eq!(user_name_from_wide(&wide), "ark");
        assert_eq!(pipe_path_with(None, &user_name_from_wide(&wide), 1), r"\\.\pipe\wiri_control_ark_1");
        let no_nul: Vec<u16> = "ark".encode_utf16().collect();
        assert_eq!(user_name_from_wide(&no_nul), "ark");
    }

    #[cfg(windows)]
    #[test]
    fn the_live_user_name_has_no_nul() {
        let user = current_user_name();
        assert!(!user.contains('\0'), "{user:?}");
        let name = pipe_path_with(None, &user, current_session_id());
        assert!(name.starts_with(r"\\.\pipe\wiri_control_"), "{name}");
    }
}
