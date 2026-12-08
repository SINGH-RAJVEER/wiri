//! Media: what is playing now, and play/pause, next and previous for it.
//!
//! OS API: `Windows.Media.Control.GlobalSystemMediaTransportControlsSessionManager`,
//! the sessions apps publish through the System Media Transport Controls (the
//! source of the Windows media flyout). App names come from
//! `Windows.ApplicationModel.AppInfo` for packaged apps, else from the session's
//! AppUserModelID (an exe name for most desktop apps).
//!
//! Which session: the manager's current session; if there is none, the first
//! session that is playing; else nothing.
//!
//! Wakes: the manager's `CurrentSessionChanged` and `SessionsChanged`; every
//! session's `PlaybackInfoChanged` (so a session that starts playing while
//! there is no current session is noticed); the reported session's
//! `MediaPropertiesChanged`. Events are debounced by 50 ms, then everything is
//! re-read once. `TimelinePropertiesChanged` is deliberately not followed: it
//! fires continuously while playing, and the bar shows no progress.
//!
//! Idle cost: none. The worker sleeps until a session, a track or a play state
//! changes.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Context as _;
use windows::core::{RuntimeType, HSTRING};
use windows::ApplicationModel::AppInfo;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionMediaProperties as Properties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as WinStatus,
};

use super::{Context, Service, Waker};

/// An OS event arrived: (re)start the debounce timer.
const TAG_EVENT: usize = 1;
/// The debounce timer fired: re-read and publish.
const TAG_REFRESH: usize = 2;
/// A track change sends several events in a row (properties, then playback
/// info), and some apps set the title before the artist. One re-read after
/// they settle avoids flicker and redundant cross-process calls.
const DEBOUNCE: Duration = Duration::from_millis(50);

/// The media provider. Start it with `Provider::<Media>::start()`.
pub struct Media {
    manager: Manager,
    waker: Waker,
    current_changed: Option<i64>,
    sessions_changed: Option<i64>,
    /// `PlaybackInfoChanged` on every session.
    watched: Vec<(Session, i64)>,
    /// The session being reported, with its `MediaPropertiesChanged` token.
    reported: Option<(Session, Option<i64>)>,
    /// AppUserModelID → display name. Looking a name up loads app metadata,
    /// so it is done once per app.
    names: HashMap<String, String>,
}

/// What the media widget shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaState {
    /// The session being reported, or `None` when nothing is playing or
    /// paused in a media session.
    pub now_playing: Option<NowPlaying>,
}

/// One media session: its app, track and available controls.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NowPlaying {
    /// The session's `SourceAppUserModelId` (`Spotify.exe`,
    /// `Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic`).
    pub app_id: String,
    /// The app's display name, else a readable name derived from `app_id`.
    pub app_name: String,
    /// Track title; may be empty (an app that has not set it).
    pub title: String,
    /// Track artist, else the album artist; may be empty.
    pub artist: String,
    /// Album title; may be empty.
    pub album: String,
    /// The session is playing (not paused, stopped or changing track).
    pub playing: bool,
    /// [`MediaCommand::PlayPause`] would do something.
    pub can_play_pause: bool,
    /// [`MediaCommand::Next`] would do something.
    pub can_next: bool,
    /// [`MediaCommand::Previous`] would do something.
    pub can_previous: bool,
}

/// What the UI can ask of the reported session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCommand {
    /// Pause if playing, else play.
    PlayPause,
    /// Skip to the next track.
    Next,
    /// Skip to the previous track.
    Previous,
}

impl Service for Media {
    type State = MediaState;
    type Command = MediaCommand;
    const NAME: &'static str = "media";

    fn start(cx: &Context<MediaState>) -> anyhow::Result<Self> {
        let manager = Manager::RequestAsync()
            .and_then(|op| op.get())
            .context("GlobalSystemMediaTransportControlsSessionManager::RequestAsync")?;
        let waker = cx.waker();
        // Built before subscribing, so a failure below unsubscribes in Drop.
        let mut media = Self {
            manager,
            waker,
            current_changed: None,
            sessions_changed: None,
            watched: Vec::new(),
            reported: None,
            names: HashMap::new(),
        };
        media.current_changed = Some(
            media
                .manager
                .CurrentSessionChanged(&wake_handler(waker))
                .context("CurrentSessionChanged")?,
        );
        media.sessions_changed = Some(
            media
                .manager
                .SessionsChanged(&wake_handler(waker))
                .context("SessionsChanged")?,
        );
        media.refresh(cx);
        Ok(media)
    }

    fn wake(&mut self, tag: usize, cx: &Context<MediaState>) {
        match tag {
            TAG_EVENT => cx.set_timer(TAG_REFRESH, DEBOUNCE, false),
            _ => self.refresh(cx),
        }
    }

    fn command(&mut self, command: MediaCommand, _cx: &Context<MediaState>) {
        let Some((session, _)) = &self.reported else {
            tracing::debug!(?command, "media: no session");
            return;
        };
        // No re-read here: the session's PlaybackInfoChanged/MediaPropertiesChanged
        // report the result.
        match send_command(session, command) {
            Ok(true) => tracing::debug!(?command, "media: command sent"),
            Ok(false) => tracing::debug!(?command, "media: the app refused the command"),
            Err(e) => tracing::warn!(?command, "media: command failed: {e:#}"),
        }
    }
}

impl Media {
    /// Re-read the sessions, follow the right ones and publish.
    fn refresh(&mut self, cx: &Context<MediaState>) {
        let current = self.manager.GetCurrentSession().ok();
        let mut sessions = self.sessions();
        if let Some(c) = &current {
            if !sessions.contains(c) {
                sessions.push(c.clone());
            }
        }

        let statuses: Vec<Status> = sessions.iter().map(status_of).collect();
        let reported = match pick_session(current.as_ref().map(status_of), &statuses) {
            Pick::Current => current,
            Pick::Other(i) => Some(sessions[i].clone()),
            Pick::None => None,
        };
        self.follow(&sessions, reported.as_ref());

        let now_playing = reported.and_then(|s| match self.read(&s) {
            Ok(n) => Some(n),
            Err(e) => {
                // A session closing between the listing and the read.
                tracing::debug!("media: reading the session failed: {e:#}");
                None
            }
        });
        cx.publish(MediaState { now_playing });
    }

    fn sessions(&self) -> Vec<Session> {
        let Ok(list) = self.manager.GetSessions() else {
            return Vec::new();
        };
        let n = list.Size().unwrap_or(0);
        (0..n).filter_map(|i| list.GetAt(i).ok()).collect()
    }

    /// Subscribe `PlaybackInfoChanged` on every session (dropping sessions
    /// that are gone) and `MediaPropertiesChanged` on the reported one.
    fn follow(&mut self, sessions: &[Session], reported: Option<&Session>) {
        self.watched.retain(|(s, token)| {
            let keep = sessions.contains(s);
            if !keep {
                // Fails when the app is gone, which is fine.
                let _ = s.RemovePlaybackInfoChanged(*token);
            }
            keep
        });
        for s in sessions {
            if self.watched.iter().any(|(w, _)| w == s) {
                continue;
            }
            match s.PlaybackInfoChanged(&wake_handler(self.waker)) {
                Ok(token) => self.watched.push((s.clone(), token)),
                Err(e) => tracing::debug!("media: PlaybackInfoChanged: {e}"),
            }
        }

        if self.reported.as_ref().map(|(s, _)| s) == reported {
            return;
        }
        if let Some((s, Some(token))) = self.reported.take() {
            let _ = s.RemoveMediaPropertiesChanged(token);
        }
        self.reported = reported.map(|s| {
            let token = s
                .MediaPropertiesChanged(&wake_handler(self.waker))
                .map_err(|e| tracing::debug!("media: MediaPropertiesChanged: {e}"))
                .ok();
            (s.clone(), token)
        });
    }

    fn read(&mut self, session: &Session) -> anyhow::Result<NowPlaying> {
        let app_id = session.SourceAppUserModelId()?.to_string();
        let info = session.GetPlaybackInfo()?;
        let status = Status::from(info.PlaybackStatus()?);
        let controls = info.Controls()?;
        // Some apps never answer with properties; report the session anyway.
        let props = session
            .TryGetMediaPropertiesAsync()
            .and_then(|op| op.get())
            .map_err(|e| tracing::debug!(app_id = %app_id, "media: no media properties: {e}"))
            .ok();
        let text = |f: fn(&Properties) -> windows::core::Result<HSTRING>| {
            props
                .as_ref()
                .and_then(|p| f(p).ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        };
        let raw = RawSession {
            title: text(|p| p.Title()),
            artist: text(|p| p.Artist()),
            album_artist: text(|p| p.AlbumArtist()),
            album: text(|p| p.AlbumTitle()),
            status,
            play: controls.IsPlayEnabled().unwrap_or(false),
            pause: controls.IsPauseEnabled().unwrap_or(false),
            toggle: controls.IsPlayPauseToggleEnabled().unwrap_or(false),
            next: controls.IsNextEnabled().unwrap_or(false),
            previous: controls.IsPreviousEnabled().unwrap_or(false),
            app_id,
        };
        let app_name = self
            .names
            .entry(raw.app_id.clone())
            .or_insert_with(|| app_name(&raw.app_id))
            .clone();
        Ok(now_playing(raw, app_name))
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        if let Some(token) = self.current_changed.take() {
            let _ = self.manager.RemoveCurrentSessionChanged(token);
        }
        if let Some(token) = self.sessions_changed.take() {
            let _ = self.manager.RemoveSessionsChanged(token);
        }
        for (s, token) in self.watched.drain(..) {
            let _ = s.RemovePlaybackInfoChanged(token);
        }
        if let Some((s, Some(token))) = self.reported.take() {
            let _ = s.RemoveMediaPropertiesChanged(token);
        }
    }
}

/// An event handler that only wakes the worker: it runs on a WinRT thread.
fn wake_handler<S, A>(waker: Waker) -> TypedEventHandler<S, A>
where
    S: RuntimeType + 'static,
    A: RuntimeType + 'static,
{
    TypedEventHandler::new(move |_, _| {
        waker.wake(TAG_EVENT);
        Ok(())
    })
}

fn status_of(session: &Session) -> Status {
    session
        .GetPlaybackInfo()
        .and_then(|i| i.PlaybackStatus())
        .map(Status::from)
        // Unreadable: the app is gone.
        .unwrap_or(Status::Closed)
}

fn send_command(session: &Session, command: MediaCommand) -> anyhow::Result<bool> {
    let op = match command {
        MediaCommand::PlayPause => {
            let info = session.GetPlaybackInfo()?;
            let controls = info.Controls()?;
            let action = play_pause_action(
                Status::from(info.PlaybackStatus()?) == Status::Playing,
                controls.IsPlayPauseToggleEnabled().unwrap_or(false),
                controls.IsPlayEnabled().unwrap_or(false),
                controls.IsPauseEnabled().unwrap_or(false),
            );
            match action {
                PlayPause::Toggle => session.TryTogglePlayPauseAsync()?,
                PlayPause::Play => session.TryPlayAsync()?,
                PlayPause::Pause => session.TryPauseAsync()?,
                PlayPause::Unavailable => return Ok(false),
            }
        }
        MediaCommand::Next => session.TrySkipNextAsync()?,
        MediaCommand::Previous => session.TrySkipPreviousAsync()?,
    };
    // Waits for the app to answer, on the provider's own thread.
    Ok(op.get()?)
}

/// The app's display name: from its package for packaged apps, else derived
/// from the AppUserModelID.
fn app_name(app_id: &str) -> String {
    match packaged_app_name(app_id) {
        Ok(name) if !name.trim().is_empty() => name.trim().to_string(),
        Ok(_) => fallback_app_name(app_id),
        Err(e) => {
            // Expected for desktop apps (no package).
            tracing::debug!(app_id = %app_id, "media: AppInfo: {e}");
            fallback_app_name(app_id)
        }
    }
}

fn packaged_app_name(app_id: &str) -> windows::core::Result<String> {
    let info = AppInfo::GetFromAppUserModelId(&HSTRING::from(app_id))?;
    Ok(info.DisplayInfo()?.DisplayName()?.to_string())
}

// ---------------------------------------------------------------------------
// Pure logic.

/// A session's playback status, as plain data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Closed,
    Opened,
    Changing,
    Stopped,
    Playing,
    Paused,
}

impl From<WinStatus> for Status {
    fn from(s: WinStatus) -> Self {
        match s {
            WinStatus::Opened => Status::Opened,
            WinStatus::Changing => Status::Changing,
            WinStatus::Stopped => Status::Stopped,
            WinStatus::Playing => Status::Playing,
            WinStatus::Paused => Status::Paused,
            _ => Status::Closed,
        }
    }
}

/// Which session to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    Current,
    Other(usize),
    None,
}

/// The current session if there is one and it is not closed; else the first
/// of `sessions` that is playing; else none.
fn pick_session(current: Option<Status>, sessions: &[Status]) -> Pick {
    if matches!(current, Some(s) if s != Status::Closed) {
        return Pick::Current;
    }
    match sessions.iter().position(|s| *s == Status::Playing) {
        Some(i) => Pick::Other(i),
        None => Pick::None,
    }
}

/// What the OS reported for a session, as plain data.
#[derive(Debug, Clone, PartialEq)]
struct RawSession {
    app_id: String,
    title: String,
    artist: String,
    album_artist: String,
    album: String,
    status: Status,
    play: bool,
    pause: bool,
    toggle: bool,
    next: bool,
    previous: bool,
}

fn now_playing(raw: RawSession, app_name: String) -> NowPlaying {
    let playing = raw.status == Status::Playing;
    let artist = if raw.artist.trim().is_empty() {
        raw.album_artist.trim()
    } else {
        raw.artist.trim()
    };
    NowPlaying {
        app_name,
        title: raw.title.trim().to_string(),
        artist: artist.to_string(),
        album: raw.album.trim().to_string(),
        playing,
        can_play_pause: play_pause_action(playing, raw.toggle, raw.play, raw.pause)
            != PlayPause::Unavailable,
        can_next: raw.next,
        can_previous: raw.previous,
        app_id: raw.app_id,
    }
}

/// How to carry out [`MediaCommand::PlayPause`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayPause {
    Toggle,
    Play,
    Pause,
    Unavailable,
}

fn play_pause_action(playing: bool, toggle: bool, play: bool, pause: bool) -> PlayPause {
    if toggle {
        PlayPause::Toggle
    } else if playing && pause {
        PlayPause::Pause
    } else if !playing && play {
        PlayPause::Play
    } else {
        PlayPause::Unavailable
    }
}

/// Names for AppUserModelIDs (or exe stems / package names, lowercase) that
/// do not derive well.
const KNOWN_APPS: &[(&str, &str)] = &[
    ("msedge", "Microsoft Edge"),
    ("chrome", "Google Chrome"),
    ("firefox", "Firefox"),
    // Firefox's AUMID is a hash of its install folder; this one is the
    // default `C:\Program Files\Mozilla Firefox`.
    ("308046b0af4a39cb", "Firefox"),
    ("vlc", "VLC"),
    ("wmplayer", "Windows Media Player"),
    ("microsoft.zunemusic", "Media Player"),
    ("microsoft.zunevideo", "Movies & TV"),
    ("spotifyab.spotifymusic", "Spotify"),
];

/// A readable name from an AppUserModelID alone:
/// `Spotify.exe` → `Spotify`, `C:\…\vlc.exe` → `VLC`,
/// `Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic` → `Media Player`,
/// `Contoso.CoolPlayer_abc!App` → `Cool Player`.
fn fallback_app_name(app_id: &str) -> String {
    const UNKNOWN: &str = "Unknown app";
    let id = app_id.trim();
    let known = |key: &str| {
        let key = key.to_ascii_lowercase();
        KNOWN_APPS
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, name)| name.to_string())
    };
    if let Some(name) = known(id) {
        return name;
    }

    // Packaged: `<Name>_<PublisherId>!<AppId>`. The package name says more
    // than the app id, which is often just `App`.
    if let Some((family, _app)) = id.split_once('!') {
        let package = family.split('_').next().unwrap_or(family);
        if let Some(name) = known(package) {
            return name;
        }
        let mut parts: Vec<&str> = package.split('.').filter(|p| !p.is_empty()).collect();
        // `Publisher.App`: drop the publisher.
        if parts.len() > 1 {
            parts.remove(0);
        }
        // `MicrosoftEdge.Stable`: drop the release channel.
        if parts.len() > 1 {
            let last = parts[parts.len() - 1].to_ascii_lowercase();
            if matches!(
                last.as_str(),
                "stable" | "beta" | "dev" | "canary" | "preview"
            ) {
                parts.pop();
            }
        }
        let name = parts
            .iter()
            .map(|p| split_words(p))
            .collect::<Vec<_>>()
            .join(" ");
        return if name.is_empty() {
            UNKNOWN.to_string()
        } else {
            name
        };
    }

    // Desktop: an exe name or a path to one.
    let file = id.rsplit(['\\', '/']).next().unwrap_or(id);
    let stem = match file.len().checked_sub(4) {
        Some(n) if file.is_char_boundary(n) && file[n..].eq_ignore_ascii_case(".exe") => &file[..n],
        _ => file,
    };
    if let Some(name) = known(stem) {
        return name;
    }
    // A hash (Firefox from another folder, some Chromium builds): nothing to
    // read.
    if stem.len() >= 8 && stem.chars().all(|c| c.is_ascii_hexdigit()) {
        return UNKNOWN.to_string();
    }
    let name = split_words(stem);
    if name.is_empty() {
        UNKNOWN.to_string()
    } else {
        name
    }
}

/// `ZuneMusic` → `Zune Music`, `MSEdge` → `MS Edge`, `my_app` → `My app`:
/// words split at `.`/`_`/`-`/spaces and camel-case humps, first letter
/// capitalised.
fn split_words(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if matches!(c, '.' | '_' | '-' | ' ') {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        if c.is_uppercase() && i > 0 && !out.is_empty() && !out.ends_with(' ') {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower) {
                out.push(' ');
            }
        }
        out.push(c);
    }
    let out = out.trim_end();
    let mut chars = out.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names_from_exe_names() {
        assert_eq!(fallback_app_name("Spotify.exe"), "Spotify");
        assert_eq!(fallback_app_name("spotify.EXE"), "Spotify");
        assert_eq!(fallback_app_name("chrome.exe"), "Google Chrome");
        assert_eq!(fallback_app_name("Chrome"), "Google Chrome");
        assert_eq!(fallback_app_name("MSEdge"), "Microsoft Edge");
        assert_eq!(
            fallback_app_name(r"{6D809377-6AF0-444B-8957-A3773F02200E}\VideoLAN\VLC\vlc.exe"),
            "VLC"
        );
        assert_eq!(fallback_app_name("C:/Tools/foobar2000.exe"), "Foobar2000");
        assert_eq!(fallback_app_name("AIMP"), "AIMP");
        assert_eq!(fallback_app_name("my_player.exe"), "My player");
        assert_eq!(fallback_app_name("308046B0AF4A39CB"), "Firefox");
        assert_eq!(fallback_app_name("6F193CCC56814779"), "Unknown app");
        assert_eq!(fallback_app_name(""), "Unknown app");
        assert_eq!(fallback_app_name(".exe"), "Unknown app");
    }

    #[test]
    fn app_names_from_packaged_aumids() {
        assert_eq!(
            fallback_app_name("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"),
            "Media Player"
        );
        assert_eq!(
            fallback_app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(
            fallback_app_name("Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe!App"),
            "Microsoft Edge"
        );
        assert_eq!(
            fallback_app_name("Contoso.CoolPlayer_abc123!App"),
            "Cool Player"
        );
        assert_eq!(fallback_app_name("Player_abc123!App"), "Player");
        assert_eq!(fallback_app_name("_abc!App"), "Unknown app");
    }

    #[test]
    fn split_words_handles_humps_and_acronyms() {
        assert_eq!(split_words("ZuneMusic"), "Zune Music");
        assert_eq!(split_words("MSEdge"), "MS Edge");
        assert_eq!(split_words("HTMLPlayer2Go"), "HTML Player2 Go");
        assert_eq!(split_words("winamp"), "Winamp");
        assert_eq!(split_words("a--b"), "A b");
        assert_eq!(split_words("é"), "É");
    }

    #[test]
    fn picks_the_current_session_first() {
        use Status::*;
        assert_eq!(
            pick_session(Some(Paused), &[Playing, Paused]),
            Pick::Current
        );
        assert_eq!(pick_session(Some(Stopped), &[Playing]), Pick::Current);
        // No current session, or it closed: the first playing one.
        assert_eq!(
            pick_session(None, &[Paused, Playing, Playing]),
            Pick::Other(1)
        );
        assert_eq!(
            pick_session(Some(Closed), &[Closed, Playing]),
            Pick::Other(1)
        );
        // Nothing playing: nothing reported.
        assert_eq!(pick_session(None, &[Paused, Stopped]), Pick::None);
        assert_eq!(pick_session(None, &[]), Pick::None);
    }

    fn raw() -> RawSession {
        RawSession {
            app_id: "Spotify.exe".into(),
            title: " Song ".into(),
            artist: "Artist".into(),
            album_artist: "Album Artist".into(),
            album: "Album".into(),
            status: Status::Playing,
            play: false,
            pause: true,
            toggle: false,
            next: true,
            previous: false,
        }
    }

    #[test]
    fn builds_a_snapshot() {
        let n = now_playing(raw(), "Spotify".into());
        assert_eq!(
            n,
            NowPlaying {
                app_id: "Spotify.exe".into(),
                app_name: "Spotify".into(),
                title: "Song".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                playing: true,
                can_play_pause: true,
                can_next: true,
                can_previous: false,
            }
        );

        // No artist: the album artist.
        let n = now_playing(
            RawSession {
                artist: "  ".into(),
                ..raw()
            },
            "x".into(),
        );
        assert_eq!(n.artist, "Album Artist");

        // Paused with only "pause" enabled: play/pause cannot do anything.
        let n = now_playing(
            RawSession {
                status: Status::Paused,
                ..raw()
            },
            "x".into(),
        );
        assert!(!n.playing);
        assert!(!n.can_play_pause);

        // Changing tracks is not playing.
        let n = now_playing(
            RawSession {
                status: Status::Changing,
                toggle: true,
                ..raw()
            },
            "x".into(),
        );
        assert!(!n.playing);
        assert!(n.can_play_pause);
    }

    #[test]
    fn play_pause_prefers_the_toggle() {
        use PlayPause::*;
        assert_eq!(play_pause_action(true, true, false, false), Toggle);
        assert_eq!(play_pause_action(false, true, true, true), Toggle);
        assert_eq!(play_pause_action(true, false, true, true), Pause);
        assert_eq!(play_pause_action(false, false, true, true), Play);
        assert_eq!(play_pause_action(true, false, true, false), Unavailable);
        assert_eq!(play_pause_action(false, false, false, true), Unavailable);
    }

    #[test]
    fn statuses_map() {
        assert_eq!(Status::from(WinStatus::Playing), Status::Playing);
        assert_eq!(Status::from(WinStatus::Paused), Status::Paused);
        assert_eq!(Status::from(WinStatus::Closed), Status::Closed);
        assert_eq!(Status::from(WinStatus(42)), Status::Closed);
    }

    #[test]
    fn default_is_nothing_playing() {
        assert_eq!(MediaState::default().now_playing, None);
    }
}
