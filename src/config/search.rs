//! niri's explicit/user search policy, mapped to Windows. No profile mutation for
//! an explicit CLI or environment path, even when that path does not exist.
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPath {
    pub path: PathBuf,
    pub explicit: bool,
}

pub fn select(
    cli: Option<PathBuf>,
    wiri: Option<OsString>,
    niri: Option<OsString>,
    appdata: Option<OsString>,
) -> ConfigPath {
    let env = wiri
        .filter(|v| !v.is_empty())
        .or_else(|| niri.filter(|v| !v.is_empty()));
    if let Some(path) = cli.or_else(|| env.map(PathBuf::from)) {
        ConfigPath {
            path,
            explicit: true,
        }
    } else {
        ConfigPath {
            path: appdata
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join("wiri")
                .join("config.kdl"),
            explicit: false,
        }
    }
}

pub fn resolve(cli: Option<PathBuf>) -> ConfigPath {
    select(
        cli,
        std::env::var_os("WIRI_CONFIG"),
        std::env::var_os("NIRI_CONFIG"),
        std::env::var_os("APPDATA"),
    )
}

impl ConfigPath {
    /// Returns true only for the process that created the implicit default.
    pub fn create_default(&self) -> std::io::Result<bool> {
        use std::io::Write;
        if self.explicit || self.path.exists() {
            return Ok(false);
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
        {
            Ok(mut file) => {
                file.write_all(default_config_text(shell_installed()).as_bytes())?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Whether `wiri-shell.exe` sits next to the running `wiri.exe` (the installer puts it there
/// unless "Wiri only" was chosen).
fn shell_installed() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(crate::window::SHELL_COMPANION_EXE)))
        .is_some_and(|path| path.is_file())
}

/// The bundled default config, with the shell turned off when it is not installed, so a
/// "Wiri only" install never reports a missing status bar.
fn default_config_text(shell_installed: bool) -> std::borrow::Cow<'static, str> {
    let text = super::DEFAULT_CONFIG;
    if shell_installed {
        return text.into();
    }
    // The `on` flag on the line after `shell {`.
    let Some(section) = text.find("\nshell {") else {
        return text.into();
    };
    let after = section + "\nshell {".len();
    let line_start = after + text[after..].find('\n').map_or(0, |i| i + 1);
    let line_end = line_start + text[line_start..].find(['\r', '\n']).unwrap_or(0);
    if text[line_start..line_end].trim() != "on" {
        return text.into();
    }
    let indent = &text[line_start..line_start + text[line_start..].find("on").unwrap_or(0)];
    format!(
        "{}{indent}off                   // wiri-shell.exe is not installed; `on` once it is{}",
        &text[..line_start],
        &text[line_end..]
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn env(s: &str) -> Option<OsString> {
        Some(s.into())
    }
    #[test]
    fn explicit_order_and_empty_environment() {
        let cli = Some(PathBuf::from("cli.kdl"));
        assert_eq!(
            select(cli, env("wiri"), env("niri"), env("profile")).path,
            PathBuf::from("cli.kdl")
        );
        assert_eq!(
            select(None, env("wiri"), env("niri"), env("profile")).path,
            PathBuf::from("wiri")
        );
        assert_eq!(
            select(None, env(""), env("niri"), env("profile")).path,
            PathBuf::from("niri")
        );
        let regular = select(None, env(""), env(""), env("profile"));
        assert!(!regular.explicit);
        assert_eq!(
            regular.path,
            PathBuf::from("profile").join("wiri/config.kdl")
        );
    }
    #[test]
    fn default_config_turns_the_shell_off_when_it_is_not_installed() {
        assert_eq!(default_config_text(true), crate::config::DEFAULT_CONFIG);
        let without = default_config_text(false);
        assert_ne!(without, crate::config::DEFAULT_CONFIG);
        let shell = crate::config::parse_kdl_config(&without).expect("still parses").shell;
        assert!(!shell.on, "the shell stays off without wiri-shell.exe");
        let with = crate::config::parse_kdl_config(crate::config::DEFAULT_CONFIG).unwrap();
        assert!(with.shell.on);
        // Only that one line changes.
        assert_eq!(
            without.lines().count(),
            crate::config::DEFAULT_CONFIG.lines().count()
        );
    }

    #[test]
    fn explicit_missing_file_is_never_created() {
        let missing = ConfigPath {
            path: PathBuf::from(".scratch/nonexistent-c2-explicit/config.kdl"),
            explicit: true,
        };
        assert!(!missing.create_default().unwrap());
        assert!(!missing.path.exists());
    }
}
