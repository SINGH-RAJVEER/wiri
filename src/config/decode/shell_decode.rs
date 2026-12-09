//! `shell { }`: wiri-shell's section, decoded here and forwarded to the shell over IPC.
use super::{norm, suggestion, Decoder};
use crate::config::kdl::Node;
use crate::config::shell_config::{
    ShellBarConfig, ShellBarPosition, ShellConfig, ShellModule, BAR_HEIGHT_MAX, BAR_HEIGHT_MIN,
};

const SHELL_KEYS: &[&str] = &[
    "on",
    "off",
    "replace-taskbar",
    "bar",
    "clock",
    "osd",
    "notifications",
];
const BAR_KEYS: &[&str] = &["position", "height", "autohide", "left", "center", "right"];
const NOTIFICATION_KEYS: &[&str] = &["on", "off", "replace-windows"];

impl Decoder {
    /// A second `shell { }` (in an included file) changes the options it names and keeps the
    /// others, like a second `layout { }`.
    pub(super) fn decode_shell(&mut self, node: &Node, cfg: &mut ShellConfig) {
        self.section(node);
        for child in node.kids() {
            match norm(&child.name).as_str() {
                "on" => {
                    if let Some(on) = self.flag(child) {
                        cfg.on = on;
                    }
                }
                "off" => {
                    if let Some(off) = self.flag(child) {
                        cfg.on = !off;
                    }
                }
                "replace-taskbar" => {
                    if let Some(value) = self.flag(child) {
                        cfg.replace_taskbar = value;
                    }
                }
                "bar" => self.decode_shell_bar(child, &mut cfg.bar),
                "clock" => {
                    self.section(child);
                    for option in child.kids() {
                        match norm(&option.name).as_str() {
                            "format" => {
                                if let Some(format) = self.arg_text(option) {
                                    if format.trim().is_empty() {
                                        self.error(
                                            option.args[0].pos,
                                            "'format' must not be empty",
                                        );
                                    } else {
                                        cfg.clock.format = format;
                                    }
                                }
                            }
                            _ => self.unknown(option, "'clock'", &["format"]),
                        }
                    }
                }
                "osd" => {
                    self.section(child);
                    for option in child.kids() {
                        match norm(&option.name).as_str() {
                            "volume" => {
                                if let Some(value) = self.flag(option) {
                                    cfg.osd.volume = value;
                                }
                            }
                            "brightness" => {
                                if let Some(value) = self.flag(option) {
                                    cfg.osd.brightness = value;
                                }
                            }
                            _ => self.unknown(option, "'osd'", &["volume", "brightness"]),
                        }
                    }
                }
                "notifications" => {
                    self.section(child);
                    for option in child.kids() {
                        match norm(&option.name).as_str() {
                            "on" => {
                                if let Some(on) = self.flag(option) {
                                    cfg.notifications.on = on;
                                }
                            }
                            "off" => {
                                if let Some(off) = self.flag(option) {
                                    cfg.notifications.on = !off;
                                }
                            }
                            "replace-windows" => {
                                if let Some(value) = self.flag(option) {
                                    cfg.notifications.replace_windows = value;
                                }
                            }
                            _ => self.unknown(option, "'notifications'", NOTIFICATION_KEYS),
                        }
                    }
                }
                _ => self.unknown(child, "'shell'", SHELL_KEYS),
            }
        }
    }

    fn decode_shell_bar(&mut self, node: &Node, bar: &mut ShellBarConfig) {
        self.section(node);
        for option in node.kids() {
            match norm(&option.name).as_str() {
                "position" => {
                    let Some(value) = self.one_arg(option) else {
                        continue;
                    };
                    let Some(text) = self.value_text(option, value) else {
                        continue;
                    };
                    match ShellBarPosition::from_name(&text.to_ascii_lowercase()) {
                        Some(position) => bar.position = position,
                        None => self.error(
                            value.pos,
                            format!("'position' must be \"top\" or \"bottom\", found \"{text}\""),
                        ),
                    }
                }
                "height" => {
                    if let Some(height) =
                        self.arg_integer(option, BAR_HEIGHT_MIN as f64, BAR_HEIGHT_MAX as f64)
                    {
                        bar.height = height as u32;
                    }
                }
                "autohide" => {
                    if let Some(value) = self.flag(option) {
                        bar.autohide = value;
                    }
                }
                zone @ ("left" | "center" | "right") => {
                    // A zone lists its modules in order; a zone with none is empty.
                    self.no_props(option);
                    self.no_children(option);
                    let mut modules = Vec::with_capacity(option.args.len());
                    let mut ok = true;
                    for value in &option.args {
                        let Some(name) = self.value_text(option, value) else {
                            ok = false;
                            continue;
                        };
                        match ShellModule::from_name(&name) {
                            Some(module) => modules.push(module),
                            None => {
                                ok = false;
                                let known: Vec<&str> = ShellModule::names().collect();
                                let message = match suggestion(&name, &known) {
                                    Some(hint) => format!(
                                        "unknown bar module '{name}' (did you mean '{hint}'?)"
                                    ),
                                    None => format!(
                                        "unknown bar module '{name}' (known: {})",
                                        known.join(", ")
                                    ),
                                };
                                self.error(value.pos, message);
                            }
                        }
                    }
                    if ok {
                        match zone {
                            "left" => bar.left = modules,
                            "center" => bar.center = modules,
                            _ => bar.right = modules,
                        }
                    }
                }
                _ => self.unknown(option, "'bar'", BAR_KEYS),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::decode::{decode_text, Decoded, ValidationSeverity};
    use crate::config::shell_config::{ShellBarPosition, ShellConfig, ShellModule};

    fn load(text: &str) -> Decoded {
        decode_text(text, "test.kdl", None)
    }

    fn shell(text: &str) -> ShellConfig {
        let decoded = load(text);
        assert!(decoded.issues.is_empty(), "{text}: {:?}", decoded.issues);
        decoded.config.shell
    }

    fn errors(text: &str) -> Vec<String> {
        load(text)
            .issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Error)
            .map(|i| i.message.clone())
            .collect()
    }

    /// The one error `body` (inside `shell { }`) produces.
    fn error(body: &str) -> String {
        let text = format!("shell {{\n{body}\n}}");
        let errs = errors(&text);
        assert_eq!(errs.len(), 1, "{text}: {errs:?}");
        errs[0].clone()
    }

    #[test]
    fn without_the_section_the_shell_is_off_with_the_defaults() {
        assert_eq!(shell(""), ShellConfig::default());
        assert!(!shell("").on);
        assert!(!shell("layout { gaps 4; }").on);
    }

    #[test]
    fn an_empty_section_does_not_turn_the_shell_on() {
        assert_eq!(shell("shell { }"), ShellConfig::default());
    }

    #[test]
    fn on_and_off_are_flags() {
        assert!(shell("shell { on; }").on);
        assert!(!shell("shell { on false; }").on);
        assert!(shell("shell { on true; }").on);
        assert!(!shell("shell { off; }").on);
        assert!(shell("shell { off false; }").on);
        // The later line wins.
        assert!(!shell("shell { on; off; }").on);
    }

    #[test]
    fn replace_taskbar_is_a_flag() {
        assert!(!shell("shell { on; }").replace_taskbar);
        assert!(shell("shell { replace-taskbar; }").replace_taskbar);
        assert!(!shell("shell { replace-taskbar false; }").replace_taskbar);
    }

    #[test]
    fn every_bar_option_is_decoded() {
        let config = shell(
            r#"shell {
                on
                bar {
                    position "bottom"
                    height 28
                    left "workspaces" "media"
                    center
                    right "tray" "network" "bluetooth" "volume" "battery" "keyboard-layout" "clock" "title"
                }
            }"#,
        );
        assert!(config.on);
        assert_eq!(config.bar.position, ShellBarPosition::Bottom);
        assert_eq!(config.bar.height, 28);
        assert_eq!(
            config.bar.left,
            vec![ShellModule::Workspaces, ShellModule::Media]
        );
        assert!(config.bar.center.is_empty());
        assert_eq!(
            config.bar.right,
            vec![
                ShellModule::Tray,
                ShellModule::Network,
                ShellModule::Bluetooth,
                ShellModule::Volume,
                ShellModule::Battery,
                ShellModule::KeyboardLayout,
                ShellModule::Clock,
                ShellModule::Title,
            ]
        );
    }

    #[test]
    fn bar_options_left_out_keep_their_defaults() {
        let config = shell("shell { bar { height 40; }; }");
        let defaults = ShellConfig::default();
        assert_eq!(config.bar.height, 40);
        assert_eq!(config.bar.position, defaults.bar.position);
        assert_eq!(config.bar.left, defaults.bar.left);
        assert_eq!(config.bar.center, defaults.bar.center);
        assert_eq!(config.bar.right, defaults.bar.right);
        assert_eq!(
            shell("shell { bar { position top; }; }").bar.position,
            ShellBarPosition::Top
        );
    }

    #[test]
    fn height_bounds_are_inclusive() {
        assert_eq!(shell("shell { bar { height 16; }; }").bar.height, 16);
        assert_eq!(shell("shell { bar { height 128; }; }").bar.height, 128);
    }

    #[test]
    fn autohide_and_notifications_are_decoded() {
        let config = shell("shell { on; }");
        assert!(config.bar.autohide);
        assert!(config.notifications.on && config.notifications.replace_windows);
        let config = shell(
            "shell { bar { autohide false; }; notifications { replace-windows false; }; }",
        );
        assert!(!config.bar.autohide);
        assert!(config.notifications.on && !config.notifications.replace_windows);
        let config = shell("shell { notifications { off; }; }");
        assert!(!config.notifications.on);
        let decoded = load("shell { notifications { replace-window; }; }");
        assert!(
            decoded
                .issues
                .iter()
                .any(|i| i.message.contains("did you mean 'replace-windows'")),
            "{:?}",
            decoded.issues
        );
    }

    #[test]
    fn clock_format_and_osd_are_decoded() {
        let config =
            shell(r#"shell { clock { format "%a %d %b  %H:%M"; }; osd { volume; brightness; }; }"#);
        assert_eq!(config.clock.format, "%a %d %b  %H:%M");
        assert!(config.osd.volume && config.osd.brightness);
        let config = shell("shell { osd { volume; brightness false; }; }");
        assert!(config.osd.volume && !config.osd.brightness);
        assert_eq!(shell("shell { on; }").clock.format, "%a %d %b %H:%M");
    }

    #[test]
    fn the_bundled_config_turns_the_bar_on_and_leaves_the_taskbar_alone() {
        let config = crate::config::Config::default_config().shell;
        assert!(config.on);
        assert!(!config.replace_taskbar);
        assert_eq!(
            ShellConfig {
                on: false,
                ..config
            },
            ShellConfig::default(),
            "the bundled block spells out the defaults"
        );
    }

    #[test]
    fn the_design_sketch_decodes() {
        let config = shell(
            r#"shell {
                on
                replace-taskbar                 // hide the Windows taskbar while the shell runs
                bar {
                    position "top"
                    height 32
                    left   "workspaces"
                    center "title"
                    right  "tray" "media" "network" "bluetooth" "volume" "battery" "clock"
                }
                osd { volume; brightness }      // replace the Windows OSD
                clock { format "%H:%M" }
            }"#,
        );
        assert!(config.on && config.replace_taskbar);
        assert!(config.osd.volume && config.osd.brightness);
    }

    #[test]
    fn a_second_section_in_an_include_changes_only_what_it_names() {
        let dir = std::env::temp_dir().join(format!(
            "wiri-shell-include-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bar.kdl"), "shell { bar { height 24; }; }").unwrap();
        let decoded = decode_text(
            "shell { on; replace-taskbar; bar { position \"bottom\"; }; }\ninclude \"bar.kdl\"",
            "main.kdl",
            Some(&dir),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(decoded.issues.is_empty(), "{:?}", decoded.issues);
        let config = decoded.config.shell;
        assert!(config.on && config.replace_taskbar);
        assert_eq!(config.bar.position, ShellBarPosition::Bottom);
        assert_eq!(config.bar.height, 24);
    }

    #[test]
    fn unknown_options_are_errors_with_a_suggestion() {
        assert_eq!(
            error("replace-taskbr"),
            "unknown option 'replace-taskbr' in 'shell' (did you mean 'replace-taskbar'?)"
        );
        assert_eq!(error("wallpaper"), "unknown option 'wallpaper' in 'shell'");
        assert_eq!(
            error("bar { heigth 30; }"),
            "unknown option 'heigth' in 'bar' (did you mean 'height'?)"
        );
        assert_eq!(
            error("clock { fromat \"%H\"; }"),
            "unknown option 'fromat' in 'clock' (did you mean 'format'?)"
        );
        assert_eq!(
            error("osd { volum; }"),
            "unknown option 'volum' in 'osd' (did you mean 'volume'?)"
        );
    }

    #[test]
    fn the_section_name_is_suggested_for_a_typo() {
        let errs = errors("shel { on; }");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("did you mean 'shell'"), "{}", errs[0]);
    }

    #[test]
    fn unknown_modules_are_errors_with_a_suggestion_or_the_list() {
        assert_eq!(
            error("bar { right \"clok\"; }"),
            "unknown bar module 'clok' (did you mean 'clock'?)"
        );
        let message = error("bar { left \"weather\"; }");
        assert!(
            message.starts_with("unknown bar module 'weather' (known: workspaces, title,"),
            "{message}"
        );
        // A rejected zone keeps its previous modules.
        let decoded = load("shell { bar { left \"weather\"; }; }");
        assert_eq!(
            decoded.config.shell.bar.left,
            ShellConfig::default().bar.left
        );
    }

    #[test]
    fn bad_values_are_errors() {
        assert_eq!(
            error("bar { position \"left\"; }"),
            "'position' must be \"top\" or \"bottom\", found \"left\""
        );
        assert_eq!(error("bar { position; }"), "'position' needs a value");
        assert_eq!(
            error("bar { position 1; }"),
            "'position' expects text (in quotes), found a integer"
        );
        assert_eq!(
            error("bar { height 15; }"),
            "'height' must be between 16 and 128"
        );
        assert_eq!(
            error("bar { height 129; }"),
            "'height' must be between 16 and 128"
        );
        assert_eq!(error("bar { height 20.5; }"), "'height' expects an integer");
        assert_eq!(error("bar { height; }"), "'height' needs a value");
        assert_eq!(
            error("bar { height 20 30; }"),
            "'height' takes one value, not 2"
        );
        assert_eq!(
            error("bar { left 3; }"),
            "'left' expects text (in quotes), found a integer"
        );
        assert_eq!(
            error("bar { left x=1; }"),
            "'left' takes no properties; found 'x'"
        );
        assert_eq!(
            error("bar { left { clock; }; }"),
            "'left' takes no children"
        );
        assert_eq!(
            error("clock { format \"\"; }"),
            "'format' must not be empty"
        );
        assert_eq!(
            error("clock { format \"  \"; }"),
            "'format' must not be empty"
        );
        assert_eq!(error("clock { format; }"), "'format' needs a value");
        assert_eq!(
            error("clock { format 12; }"),
            "'format' expects text (in quotes), found a integer"
        );
        assert_eq!(
            error("on \"maybe\""),
            "'on' expects true or false, found \"maybe\""
        );
        assert_eq!(error("on true false"), "'on' takes at most one value");
        assert_eq!(
            error("replace-taskbar 2"),
            "'replace-taskbar' expects true or false, found a integer"
        );
        assert_eq!(
            error("osd { volume { loud; }; }"),
            "'volume' takes no children"
        );
        assert_eq!(error("bar \"top\" { }"), "'bar' takes no arguments");
        assert_eq!(
            error("clock x=1 { }"),
            "'clock' takes no properties; found 'x'"
        );
    }

    #[test]
    fn the_section_takes_no_arguments_or_properties() {
        let errs = errors("shell \"x\" { on; }");
        assert_eq!(errs, vec!["'shell' takes no arguments".to_string()]);
        let errs = errors("shell x=1 { on; }");
        assert_eq!(
            errs,
            vec!["'shell' takes no properties; found 'x'".to_string()]
        );
    }

    #[test]
    fn duplicate_options_in_one_file_are_errors() {
        for body in [
            "shell { }\nshell { }",
            "shell { bar { height 20; height 30; }; }",
            "shell { bar { }; bar { }; }",
            "shell { clock { format \"%H\"; format \"%M\"; }; }",
            "shell { osd { volume; volume; }; }",
            "shell { on; on; }",
        ] {
            let errs = errors(body);
            assert!(
                errs.iter().any(|e| e.starts_with("duplicate node")),
                "{body}: {errs:?}"
            );
        }
    }
}
