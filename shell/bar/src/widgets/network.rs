//! The network module (one glyph: Ethernet, the Wi-Fi signal, off or
//! disconnected; the warning colour without internet) and its panel (the
//! Wi-Fi switch, the connected network with Disconnect, the scanned networks).
//! Data: the network provider's [`NetworkState`]. The panel asks for a scan
//! when it opens (`panel::PanelKind::opening`).

use gpui::{div, prelude::*, px, AnyElement, App, SharedString};
use wiri_shell_core::providers::network::{
    Connectivity, NetworkCommand, NetworkState, WifiNetwork, WifiState,
};

use super::{caption, empty_glyph};
use crate::components::{control, switch, Controls};
use crate::icons::{self, Tone, WifiIcon};
use crate::panel;
use crate::popup;
use crate::services::Services;
use crate::theme::Theme;

/// Where an unknown network is joined (Windows asks for the password there).
const WIFI_SETTINGS: &str = "ms-settings:network-wifi";
/// Where "Let desktop apps access your location" is.
const LOCATION_SETTINGS: &str = "ms-settings:privacy-location";

fn send(cx: &App, command: NetworkCommand) {
    cx.global::<Services>().network.read(cx).send(command);
}

/// The module's glyph and its colour. Ethernet wins over Wi-Fi; a connection
/// without full internet gets the warning colour; off and disconnected are
/// muted.
pub fn icon(state: &NetworkState) -> (char, Tone) {
    let degraded = state.connectivity != Connectivity::Internet;
    let tone = |connected: bool| match (connected, degraded) {
        (false, _) => Tone::Muted,
        (true, true) => Tone::Warning,
        (true, false) => Tone::Normal,
    };
    if state.ethernet {
        return (icons::ETHERNET, tone(true));
    }
    match &state.wifi {
        Some(WifiState { enabled: false, .. }) => (icons::wifi(WifiIcon::Off), tone(false)),
        Some(WifiState {
            connected: Some(n), ..
        }) => (icons::wifi(WifiIcon::Signal(n.signal)), tone(true)),
        Some(_) => (icons::wifi(WifiIcon::Disconnected), tone(false)),
        None => (icons::NETWORK_OFFLINE, tone(false)),
    }
}

/// What clicking a network in the list does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowAction {
    /// Already connected: nothing (its row has Disconnect).
    None,
    /// A saved network: connect with its profile.
    Connect(String),
    /// Unknown: Windows' Wi-Fi settings ask for the password.
    OpenSettings,
}

pub fn row_action(network: &WifiNetwork) -> RowAction {
    if network.connected {
        RowAction::None
    } else if network.known {
        RowAction::Connect(network.ssid.clone())
    } else {
        RowAction::OpenSettings
    }
}

/// "Connected", "No internet", ...: the connectivity in words.
pub fn connectivity_text(connectivity: Connectivity) -> &'static str {
    match connectivity {
        Connectivity::Internet => "Connected",
        Connectivity::ConstrainedInternet => "Sign-in may be needed",
        Connectivity::LocalOnly => "No internet",
        Connectivity::None => "Not connected",
    }
}

/// What the bar draws.
pub fn module(theme: &Theme, state: &NetworkState) -> AnyElement {
    let (glyph, tone) = icon(state);
    icons::icon(glyph, theme.icon_size)
        .text_color(tone.color(theme))
        .into_any_element()
}

/// The panel's content.
pub fn panel_body(
    theme: &Theme,
    state: &NetworkState,
    controls: &mut Controls,
    cx: &App,
) -> AnyElement {
    let mut ids = controls.counter();
    let mut body = div().flex().flex_col().gap(theme.space_sm);

    if state.ethernet {
        body = body.child(status_row(
            theme,
            icons::ETHERNET,
            "Ethernet",
            connectivity_text(state.connectivity),
        ));
    }
    let Some(wifi) = &state.wifi else {
        if !state.ethernet {
            body = body.child(status_row(
                theme,
                icons::NETWORK_OFFLINE,
                "No network adapter",
                connectivity_text(state.connectivity),
            ));
        }
        return body.into_any_element();
    };

    let enabled = wifi.enabled;
    body = body.child(switch(
        theme,
        "wifi",
        &ids.next(cx),
        "Wi-Fi",
        enabled,
        |on, cx| send(cx, NetworkCommand::SetWifiEnabled(on)),
    ));
    if !enabled {
        return body.into_any_element();
    }

    if let Some(n) = &wifi.connected {
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space_md)
                .px(theme.space_md)
                .child(icons::icon(
                    icons::wifi(WifiIcon::Signal(n.signal)),
                    theme.icon_size,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(div().truncate().child(SharedString::from(n.ssid.clone())))
                        .child(
                            div()
                                .text_size(theme.text_size_small)
                                .text_color(if state.connectivity == Connectivity::Internet {
                                    theme.fg_muted
                                } else {
                                    theme.warning
                                })
                                .child(connectivity_text(state.connectivity)),
                        ),
                )
                .child(
                    control(theme, "disconnect", &ids.next(cx))
                        .text_size(theme.text_size_small)
                        .on_click(|_, _, cx| send(cx, NetworkCommand::Disconnect))
                        .child("Disconnect"),
                ),
        );
    }

    if wifi.names_hidden {
        body = body
            .child(
                div()
                    .px(theme.space_md)
                    .text_color(theme.fg_muted)
                    .child("Turn on location access to list Wi-Fi networks"),
            )
            .child(
                control(theme, "location", &ids.next(cx))
                    .text_color(theme.link)
                    .on_click(|_, _, cx| {
                        popup::open_uri(LOCATION_SETTINGS);
                        panel::close(cx);
                    })
                    .child(icons::icon(icons::SETTINGS, theme.icon_size))
                    .child("Location settings"),
            );
        return body.into_any_element();
    }

    let others: Vec<&WifiNetwork> = wifi.networks.iter().filter(|n| !n.connected).collect();
    body = body.child(caption(
        theme,
        if wifi.scanning {
            "Scanning for networks…"
        } else {
            "Available networks"
        },
    ));
    if others.is_empty() && !wifi.scanning {
        body = body.child(
            div()
                .px(theme.space_md)
                .text_color(theme.fg_muted)
                .child("No networks found"),
        );
    }
    let mut list = div()
        .id("networks")
        .flex()
        .flex_col()
        .max_h(px(280.))
        .overflow_y_scroll();
    for (i, n) in others.into_iter().enumerate() {
        let action = row_action(n);
        list = list.child(
            control(theme, ("network", i), &ids.next(cx))
                .on_click(move |_, _, cx| match &action {
                    RowAction::Connect(ssid) => {
                        send(cx, NetworkCommand::Connect { ssid: ssid.clone() })
                    }
                    RowAction::OpenSettings => {
                        popup::open_uri(WIFI_SETTINGS);
                        panel::close(cx);
                    }
                    RowAction::None => {}
                })
                .child(icons::icon(
                    icons::wifi(WifiIcon::Signal(n.signal)),
                    theme.icon_size,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(n.ssid.clone())),
                )
                .when(n.known, |d| {
                    d.child(
                        div()
                            .text_size(theme.text_size_small)
                            .text_color(theme.fg_muted)
                            .child("Saved"),
                    )
                })
                .child(if n.secured {
                    icons::icon(icons::LOCK, theme.icon_size).text_color(theme.fg_muted)
                } else {
                    empty_glyph(theme)
                }),
        );
    }
    body.child(list).into_any_element()
}

fn status_row(
    theme: &Theme,
    glyph: char,
    name: &'static str,
    status: &'static str,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(theme.space_md)
        .px(theme.space_md)
        .child(icons::icon(glyph, theme.icon_size))
        .child(div().flex_1().child(name))
        .child(div().text_color(theme.fg_muted).child(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(ssid: &str, signal: u8, known: bool, connected: bool) -> WifiNetwork {
        WifiNetwork {
            ssid: ssid.into(),
            signal,
            secured: true,
            known,
            connected,
        }
    }

    fn wifi(enabled: bool, connected: Option<WifiNetwork>) -> NetworkState {
        NetworkState {
            connectivity: if connected.is_some() {
                Connectivity::Internet
            } else {
                Connectivity::None
            },
            ethernet: false,
            wifi: Some(WifiState {
                enabled,
                connected,
                ..WifiState::default()
            }),
        }
    }

    #[test]
    fn icons_by_state() {
        let home = net("home", 80, true, true);
        assert_eq!(
            icon(&wifi(true, Some(home.clone()))),
            (icons::WIFI[3], Tone::Normal)
        );
        let weak = net("home", 20, true, true);
        assert_eq!(
            icon(&wifi(true, Some(weak))),
            (icons::WIFI[0], Tone::Normal)
        );
        assert_eq!(
            icon(&wifi(false, None)),
            (icons::NETWORK_OFFLINE, Tone::Muted)
        );
        assert_eq!(
            icon(&wifi(true, None)),
            (icons::WIFI_DISCONNECTED, Tone::Muted)
        );
        assert_eq!(
            icon(&NetworkState::default()),
            (icons::NETWORK_OFFLINE, Tone::Muted)
        );

        // Connected without full internet: warning.
        let mut s = wifi(true, Some(home));
        s.connectivity = Connectivity::LocalOnly;
        assert_eq!(icon(&s).1, Tone::Warning);
        s.connectivity = Connectivity::ConstrainedInternet;
        assert_eq!(icon(&s).1, Tone::Warning);

        // Ethernet wins.
        s.ethernet = true;
        s.connectivity = Connectivity::Internet;
        assert_eq!(icon(&s), (icons::ETHERNET, Tone::Normal));
    }

    #[test]
    fn row_actions() {
        assert_eq!(row_action(&net("a", 50, true, true)), RowAction::None);
        assert_eq!(
            row_action(&net("b", 50, true, false)),
            RowAction::Connect("b".into())
        );
        assert_eq!(
            row_action(&net("c", 50, false, false)),
            RowAction::OpenSettings
        );
    }

    #[test]
    fn connectivity_words() {
        assert_eq!(connectivity_text(Connectivity::Internet), "Connected");
        assert_eq!(connectivity_text(Connectivity::LocalOnly), "No internet");
    }
}
