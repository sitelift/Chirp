//! The focused window, what kind of app it is, and how to paste into it.
//!
//! Carries Chirp's Windows rules (`src-tauri/src/context.rs`, `inject.rs`,
//! `router.rs`) over to Wayland window classes: the server gets the app,
//! title and a coarse kind; password managers and private browser windows
//! send no title; terminals paste with Ctrl+Shift+V, everything else Ctrl+V.
use serde::{Deserialize, Serialize};

/// The window that had focus when dictation started.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    /// Hyprland's window address (`0x...`), used to aim the paste.
    pub address: Option<String>,
    pub class: String,
    pub title: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Terminal,
    Chat,
    Email,
    Code,
    Other,
}

/// The `context` object of the protocol's `start` message.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Context {
    pub app: String,
    pub title: String,
    pub kind: Kind,
}

const TERMINALS: &[&str] = &[
    "kitty", "foot", "footclient", "alacritty", "wezterm", "ghostty", "konsole", "terminal",
    "kgx", "console", "ptyxis", "xterm", "uxterm", "urxvt", "rxvt", "st", "tilix", "terminator",
    "rio", "warp", "blackbox", "contour", "yakuake", "guake", "tabby", "terminology", "cool-retro-term",
];
const CODE: &[&str] = &[
    "code", "codium", "vscodium", "cursor", "windsurf", "zed", "jetbrains", "idea", "pycharm",
    "webstorm", "clion", "rustrover", "goland", "rider", "phpstorm", "sublime", "neovide",
    "emacs", "gvim", "lapce", "kate", "helix",
];
const EMAIL: &[&str] = &[
    "thunderbird", "betterbird", "evolution", "geary", "mailspring", "kmail", "claws", "mail",
    "mutt", "aerc",
];
const CHAT: &[&str] = &[
    "slack", "discord", "vesktop", "webcord", "signal", "telegram", "telegramdesktop", "element",
    "whatsapp", "zapzap", "teams", "fractal", "nheko", "dino", "zulip", "mattermost", "beeper",
    "ferdium", "caprine", "chatterino", "messenger",
];
const BROWSERS: &[&str] = &[
    "firefox", "chromium", "chrome", "brave", "zen", "librewolf", "vivaldi", "edge", "floorp",
    "waterfox", "epiphany", "qutebrowser", "opera", "thorium",
];
const PASSWORD_MANAGERS: &[&str] = &[
    "1password", "bitwarden", "keepass", "keepassxc", "lastpass", "dashlane", "keeper", "enpass",
    "nordpass", "protonpass", "pass", "seahorse", "passwordsafe", "secrets",
];
/// Web apps recognised by the page title when the window is a browser.
const WEB_EMAIL: &[&str] = &["gmail", "outlook", "proton mail", "fastmail", "inbox", "mail"];
const WEB_CHAT: &[&str] = &[
    "slack", "discord", "whatsapp", "messenger", "telegram", "microsoft teams", "element", "signal",
];

/// Lower-cased words of a window class: "org.wezfurlong.wezterm" ->
/// ["org", "wezfurlong", "wezterm"], "gnome-terminal-server" -> [.., "terminal", ..].
fn class_words(class: &str) -> Vec<String> {
    let lower = class.to_lowercase();
    let mut words: Vec<String> =
        lower.split(['.', '-', '_', ' ']).filter(|w| !w.is_empty()).map(str::to_string).collect();
    words.push(lower);
    words
}

fn class_is(class: &str, list: &[&str]) -> bool {
    class_words(class).iter().any(|w| list.contains(&w.as_str()))
}

/// Whole-word, case-insensitive phrase match in a title.
fn title_has(title: &str, phrases: &[&str]) -> bool {
    let norm: String =
        title.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    let padded = format!(" {} ", norm.split_whitespace().collect::<Vec<_>>().join(" "));
    phrases.iter().any(|p| padded.contains(&format!(" {p} ")))
}

pub fn is_browser(class: &str) -> bool {
    class_is(class, BROWSERS)
}

pub fn is_password_manager(class: &str) -> bool {
    class_is(class, PASSWORD_MANAGERS) || class.to_lowercase().contains("password")
}

/// Title markers of private windows (Chirp's Windows list).
fn title_marks_private(title: &str) -> bool {
    let t = title.to_lowercase();
    ["inprivate", "incognito", "private browsing", "(private)", "(guest)"].iter().any(|m| t.contains(m))
}

pub fn kind_of(class: &str, title: &str) -> Kind {
    if class_is(class, TERMINALS) {
        Kind::Terminal
    } else if class_is(class, CODE) {
        Kind::Code
    } else if class_is(class, EMAIL) {
        Kind::Email
    } else if class_is(class, CHAT) {
        Kind::Chat
    } else if is_browser(class) && title_has(title, WEB_EMAIL) {
        Kind::Email
    } else if is_browser(class) && title_has(title, WEB_CHAT) {
        Kind::Chat
    } else {
        Kind::Other
    }
}

/// What the server is told about the window. No window: empty app and title.
pub fn describe(window: Option<&Window>) -> Context {
    let Some(w) = window else {
        return Context { app: String::new(), title: String::new(), kind: Kind::Other };
    };
    let private = is_password_manager(&w.class) || (is_browser(&w.class) && title_marks_private(&w.title));
    let title = if private { String::new() } else { w.title.trim().to_string() };
    let kind = if is_password_manager(&w.class) { Kind::Other } else { kind_of(&w.class, &title) };
    Context { app: w.class.clone(), title, kind }
}

/// Modifiers for Hyprland's `sendshortcut`: terminals take Ctrl+Shift+V
/// (Ctrl+V is a control character there), every other app Ctrl+V.
pub fn paste_modifiers(kind: Kind) -> &'static str {
    match kind {
        Kind::Terminal => "CTRL SHIFT",
        _ => "CTRL",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(class: &str, title: &str) -> Window {
        Window { address: Some("0x1".into()), class: class.into(), title: title.into() }
    }

    #[test]
    fn terminals_paste_with_ctrl_shift_v() {
        for class in [
            "kitty", "foot", "Alacritty", "org.wezfurlong.wezterm", "com.mitchellh.ghostty",
            "org.gnome.Ptyxis", "org.kde.konsole", "gnome-terminal-server", "org.gnome.Console", "XTerm",
        ] {
            assert_eq!(kind_of(class, ""), Kind::Terminal, "{class}");
            assert_eq!(paste_modifiers(kind_of(class, "")), "CTRL SHIFT", "{class}");
        }
    }

    #[test]
    fn everything_else_pastes_with_ctrl_v() {
        for class in ["firefox", "code", "Slack", "thunderbird", "org.gnome.TextEditor", "", "dev.zed.Zed"] {
            assert_ne!(kind_of(class, ""), Kind::Terminal, "{class}");
            assert_eq!(paste_modifiers(kind_of(class, "")), "CTRL", "{class}");
        }
    }

    #[test]
    fn kinds_from_class() {
        assert_eq!(kind_of("code", "main.rs - chirp"), Kind::Code);
        assert_eq!(kind_of("Code", ""), Kind::Code);
        assert_eq!(kind_of("dev.zed.Zed", ""), Kind::Code);
        assert_eq!(kind_of("jetbrains-idea", ""), Kind::Code);
        assert_eq!(kind_of("thunderbird", ""), Kind::Email);
        assert_eq!(kind_of("org.gnome.Evolution", ""), Kind::Email);
        assert_eq!(kind_of("Slack", ""), Kind::Chat);
        assert_eq!(kind_of("org.telegram.desktop", ""), Kind::Chat);
        assert_eq!(kind_of("vesktop", ""), Kind::Chat);
        assert_eq!(kind_of("org.gnome.Nautilus", ""), Kind::Other);
        // "Codex"-like names must not match "code" by substring.
        assert_eq!(kind_of("codex", ""), Kind::Other);
    }

    #[test]
    fn browser_kinds_from_title() {
        assert_eq!(kind_of("firefox", "Inbox (3) - me - Gmail — Mozilla Firefox"), Kind::Email);
        assert_eq!(kind_of("chromium", "general - Acme - Slack"), Kind::Chat);
        assert_eq!(kind_of("firefox", "Pull request #42 · GitHub"), Kind::Other);
        // Only browsers read the title: a terminal titled "mail" stays a terminal.
        assert_eq!(kind_of("kitty", "mail"), Kind::Terminal);
    }

    #[test]
    fn privacy() {
        let c = describe(Some(&w("org.keepassxc.KeePassXC", "Bank - KeePassXC")));
        assert_eq!((c.title.as_str(), c.kind), ("", Kind::Other));
        let c = describe(Some(&w("Bitwarden", "Vault")));
        assert_eq!(c.title, "");
        let c = describe(Some(&w("firefox", "Bank — Private Browsing")));
        assert_eq!(c.title, "");
        let c = describe(Some(&w("firefox", "Docs")));
        assert_eq!((c.app.as_str(), c.title.as_str()), ("firefox", "Docs"));
        assert_eq!(describe(None), Context { app: String::new(), title: String::new(), kind: Kind::Other });
    }
}
