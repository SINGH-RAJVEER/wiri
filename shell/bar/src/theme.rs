//! Design tokens.  Every colour, size, gap and radius the bar draws comes from
//! a [`Theme`]; components never use literal colours.

use gpui::{px, rgb, rgba, Hsla, Pixels, SharedString, WindowAppearance};

#[derive(Debug, Clone)]
pub struct Theme {
    // Colours.
    /// The bar's background.
    pub bg: Hsla,
    /// Raised elements on the bar (occupied workspace pills, chips).
    pub surface: Hsla,
    /// `surface` under the pointer.
    pub surface_hover: Hsla,
    /// Primary text.
    pub fg: Hsla,
    /// Secondary text (clock, layout, empty workspaces).
    pub fg_muted: Hsla,
    /// De-emphasised text (disconnected notice).
    pub fg_dim: Hsla,
    /// The active workspace.
    pub accent: Hsla,
    /// Text on `accent`.
    pub accent_fg: Hsla,
    /// Urgent workspaces.
    pub urgent: Hsla,
    /// Hairline under the bar.
    pub border: Hsla,

    // Typography.
    pub font_family: SharedString,
    pub text_size: Pixels,
    pub text_size_small: Pixels,

    // Spacing and shape.
    pub space_sm: Pixels,
    pub space_md: Pixels,
    pub space_lg: Pixels,
    pub radius_sm: Pixels,
    pub radius_md: Pixels,
    pub pill_height: Pixels,
    pub pill_min_width: Pixels,
    pub urgent_ring: Pixels,
}

impl Theme {
    pub fn for_appearance(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self::light(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::dark(),
        }
    }

    pub fn dark() -> Self {
        Self {
            bg: rgb(0x16171d).into(),
            surface: rgb(0x262833).into(),
            surface_hover: rgb(0x323543).into(),
            fg: rgb(0xe6e7ee).into(),
            fg_muted: rgb(0x9a9db0).into(),
            fg_dim: rgb(0x60637a).into(),
            accent: rgb(0x7aa2f7).into(),
            accent_fg: rgb(0x111218).into(),
            urgent: rgb(0xf7768e).into(),
            border: rgba(0xffffff14).into(),
            ..Self::shared()
        }
    }

    pub fn light() -> Self {
        Self {
            bg: rgb(0xf3f4f8).into(),
            surface: rgb(0xe1e3ec).into(),
            surface_hover: rgb(0xd2d5e2).into(),
            fg: rgb(0x1d1f2a).into(),
            fg_muted: rgb(0x5b5f75).into(),
            fg_dim: rgb(0x9a9db0).into(),
            accent: rgb(0x3d63d8).into(),
            accent_fg: rgb(0xffffff).into(),
            urgent: rgb(0xd6336c).into(),
            border: rgba(0x0000001a).into(),
            ..Self::shared()
        }
    }

    /// Shrink the pill height to fit a bar this many logical pixels tall
    /// (the config allows 16..=128; the tokens are sized for 32).
    pub fn fit_to_bar(mut self, bar_height: u32) -> Self {
        let room = px(bar_height as f32) - self.space_sm;
        if self.pill_height > room {
            self.pill_height = room.max(px(0.));
        }
        self
    }

    /// Tokens that do not depend on light/dark.
    fn shared() -> Self {
        Self {
            bg: Hsla::default(),
            surface: Hsla::default(),
            surface_hover: Hsla::default(),
            fg: Hsla::default(),
            fg_muted: Hsla::default(),
            fg_dim: Hsla::default(),
            accent: Hsla::default(),
            accent_fg: Hsla::default(),
            urgent: Hsla::default(),
            border: Hsla::default(),
            font_family: "Segoe UI".into(),
            text_size: px(13.),
            text_size_small: px(12.),
            space_sm: px(4.),
            space_md: px(8.),
            space_lg: px(12.),
            radius_sm: px(4.),
            radius_md: px(6.),
            pill_height: px(22.),
            pill_min_width: px(26.),
            urgent_ring: px(2.),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_and_dark_differ_and_keep_shared_tokens() {
        let (d, l) = (Theme::dark(), Theme::light());
        assert_ne!(d.bg, l.bg);
        assert_ne!(d.fg, l.fg);
        assert_eq!(d.text_size, l.text_size);
        assert_eq!(d.pill_height, l.pill_height);
        // Text must be readable: foreground and background lightness far apart.
        assert!((d.fg.l - d.bg.l).abs() > 0.5);
        assert!((l.fg.l - l.bg.l).abs() > 0.5);
        assert!((d.accent_fg.l - d.accent.l).abs() > 0.3);
        assert!((l.accent_fg.l - l.accent.l).abs() > 0.3);
    }

    #[test]
    fn pills_fit_short_bars() {
        assert_eq!(Theme::dark().fit_to_bar(32).pill_height, px(22.));
        assert_eq!(Theme::dark().fit_to_bar(128).pill_height, px(22.));
        assert_eq!(Theme::dark().fit_to_bar(20).pill_height, px(16.));
        assert_eq!(Theme::dark().fit_to_bar(16).pill_height, px(12.));
    }

    #[test]
    fn appearance_maps_to_theme() {
        assert_eq!(
            Theme::for_appearance(WindowAppearance::Dark).bg,
            Theme::dark().bg
        );
        assert_eq!(
            Theme::for_appearance(WindowAppearance::Light).bg,
            Theme::light().bg
        );
    }
}
