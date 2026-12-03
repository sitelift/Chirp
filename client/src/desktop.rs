//! The desktop side on Wayland + Hyprland: which window has focus
//! (`hyprctl activewindow -j`), and pasting into it the way Chirp does on
//! Windows: put the text on the clipboard (`wl-copy`), send the paste
//! shortcut to that window (Hyprland's send-shortcut dispatcher), and put the
//! previous clipboard back 800 ms later if it still holds our text.
use crate::context::{paste_modifiers, Kind, Window};
use std::future::Future;
use std::process::Stdio;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::task::JoinHandle;

/// What the dictation needs from the desktop. Tests use a fake.
pub trait Desktop: Send + Sync + 'static {
    /// The focused window, or `None` when it can't be known.
    fn focused_window(&self) -> impl Future<Output = Option<Window>> + Send;
    /// Called on release, while the server works: get ready to paste
    /// (snapshot the clipboard) so the paste itself is quick.
    fn prepare_paste(&self);
    /// Paste `text` into `window`. True only if the paste shortcut was sent;
    /// on false the text may be left on the clipboard.
    fn paste(&self, text: &str, window: Option<&Window>, kind: Kind) -> impl Future<Output = bool> + Send;
    /// Wait for background work (clipboard restore) before exiting.
    fn settle(&self) -> impl Future<Output = ()> + Send;
}

/// Restoring waits this long, as on Windows: the target app reads the
/// clipboard asynchronously after the shortcut.
const RESTORE_AFTER: Duration = Duration::from_millis(800);
const TOOL_TIMEOUT: Duration = Duration::from_millis(500);
/// Clipboard contents bigger than this are not saved (and not restored).
const MAX_SAVED_BYTES: usize = 32 << 20;

#[derive(Debug, Clone, PartialEq)]
enum Clip {
    /// Couldn't read it (no wl-paste): leave the clipboard alone.
    Unknown,
    Empty,
    Data { mime: String, bytes: Vec<u8> },
}

#[derive(Default)]
struct ClipState {
    snapshot: Option<JoinHandle<Clip>>,
    /// A restore that hasn't run yet, with the clipboard it will put back.
    restore: Option<(Arc<Clip>, JoinHandle<()>)>,
}

pub struct Hyprland {
    paste: bool,
    hyprctl: bool,
    /// Which `sendshortcut` form this Hyprland took last (index into
    /// `shortcut_commands`), tried first next time.
    form: AtomicU8,
    state: Mutex<ClipState>,
}

impl Hyprland {
    /// `paste: false` is `--no-paste`: the window is still read for context.
    pub fn new(paste: bool) -> Self {
        let hyprctl = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && in_path("hyprctl");
        Hyprland { paste, hyprctl, form: AtomicU8::new(0), state: Mutex::default() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ClipState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The clipboard to put back after this paste. A restore still pending
    /// from the previous dictation holds the real original: take it over.
    async fn saved_clipboard(&self) -> Arc<Clip> {
        let (pending, snapshot) = {
            let mut s = self.lock();
            (s.restore.take(), s.snapshot.take())
        };
        if let Some((clip, handle)) = pending {
            if !handle.is_finished() {
                handle.abort();
                if let Some(s) = snapshot {
                    s.abort();
                }
                return clip;
            }
        }
        match snapshot {
            Some(handle) => Arc::new(handle.await.unwrap_or(Clip::Unknown)),
            None => Arc::new(snapshot_clipboard().await),
        }
    }
}

fn in_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// Run a tool with a timeout. `capture` reads stdout; it must stay off for
/// `wl-copy`, whose background process would otherwise hold the pipe (and
/// our own stdout, if inherited) open.
async fn run(program: &str, args: &[&str], input: Option<&[u8]>, capture: bool) -> Option<(bool, Vec<u8>)> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(if capture { Stdio::piped() } else { Stdio::null() })
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let work = async {
        if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin.write_all(data).await.ok()?;
            drop(stdin);
        }
        let out = child.wait_with_output().await.ok()?;
        Some((out.status.success(), out.stdout))
    };
    tokio::time::timeout(TOOL_TIMEOUT, work).await.ok().flatten()
}

async fn snapshot_clipboard() -> Clip {
    let Some((ok, types)) = run("wl-paste", &["--list-types"], None, true).await else {
        return Clip::Unknown;
    };
    if !ok {
        return Clip::Empty; // "No selection"
    }
    let types = String::from_utf8_lossy(&types);
    let Some(mime) = pick_mime(types.lines()) else { return Clip::Empty };
    match run("wl-paste", &["--no-newline", "--type", &mime], None, true).await {
        Some((true, bytes)) if bytes.len() <= MAX_SAVED_BYTES => Clip::Data { mime, bytes },
        _ => Clip::Unknown,
    }
}

/// The one type worth saving: an image if there is one, else UTF-8 text,
/// else the first real MIME type (X11 atoms like TARGETS are skipped).
fn pick_mime<'a>(types: impl Iterator<Item = &'a str>) -> Option<String> {
    let types: Vec<&str> = types.map(str::trim).filter(|t| t.contains('/')).collect();
    types
        .iter()
        .find(|t| t.starts_with("image/"))
        .or_else(|| types.iter().find(|t| t.eq_ignore_ascii_case("text/plain;charset=utf-8")))
        .or_else(|| types.iter().find(|t| **t == "text/plain"))
        .or_else(|| types.first())
        .map(|t| t.to_string())
}

async fn copy_text(text: &str) -> bool {
    matches!(run("wl-copy", &[], Some(text.as_bytes()), false).await, Some((true, _)))
}

async fn restore(saved: &Clip, ours: &str) {
    if *saved == Clip::Unknown {
        return;
    }
    // Only if the clipboard still holds our text: the user may have copied since.
    match run("wl-paste", &["--no-newline"], None, true).await {
        Some((true, now)) if now == ours.as_bytes() => {}
        _ => return,
    }
    match saved {
        Clip::Empty => {
            run("wl-copy", &["--clear"], None, false).await;
        }
        Clip::Data { mime, bytes } => {
            run("wl-copy", &["--type", mime], Some(bytes), false).await;
        }
        Clip::Unknown => {}
    }
}

/// `hyprctl` arguments that send the paste shortcut to `window` (the
/// focused one when there is no address), in the two dispatcher syntaxes:
/// Hyprland with a Lua config (0.55 and later) runs `dispatch` arguments as
/// Lua, older configs take `sendshortcut MODS, KEY, WINDOW`. Both answer `ok`.
pub fn shortcut_commands(kind: Kind, window: Option<&Window>) -> [Vec<String>; 2] {
    let mods = paste_modifiers(kind);
    // Addresses are hex from hyprctl; anything else is not passed on.
    let address = window
        .and_then(|w| w.address.as_deref())
        .filter(|a| a.starts_with("0x") && a.len() > 2 && a[2..].bytes().all(|b| b.is_ascii_hexdigit()));
    let (lua, legacy) = match address {
        Some(a) => (
            format!("hl.dsp.send_shortcut({{ mods = \"{mods}\", key = \"V\", window = \"address:{a}\" }})"),
            format!("{mods}, V, address:{a}"),
        ),
        None => (format!("hl.dsp.send_shortcut({{ mods = \"{mods}\", key = \"V\" }})"), format!("{mods}, V")),
    };
    [
        vec!["dispatch".into(), lua],
        vec!["dispatch".into(), "sendshortcut".into(), legacy],
    ]
}

/// Parse `hyprctl activewindow -j`.
pub fn parse_active_window(json: &[u8]) -> Option<Window> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let class = v.get("class")?.as_str()?.to_string();
    let title = v.get("title").and_then(|t| t.as_str()).unwrap_or_default().to_string();
    let address = v.get("address").and_then(|a| a.as_str()).filter(|a| !a.is_empty()).map(str::to_string);
    Some(Window { address, class, title })
}

impl Desktop for Hyprland {
    async fn focused_window(&self) -> Option<Window> {
        if !self.hyprctl {
            return None;
        }
        let (ok, out) = run("hyprctl", &["activewindow", "-j"], None, true).await?;
        if ok { parse_active_window(&out) } else { None }
    }

    fn prepare_paste(&self) {
        if !self.paste {
            return;
        }
        let mut s = self.lock();
        if s.restore.as_ref().is_some_and(|(_, h)| !h.is_finished()) {
            return; // The pending restore already knows the original.
        }
        if let Some(old) = s.snapshot.replace(tokio::spawn(snapshot_clipboard())) {
            old.abort();
        }
    }

    async fn paste(&self, text: &str, window: Option<&Window>, kind: Kind) -> bool {
        if !self.paste {
            return false;
        }
        let saved = self.saved_clipboard().await;
        if !copy_text(text).await {
            return false;
        }
        if !self.hyprctl {
            return false; // Left on the clipboard for the user to paste.
        }
        let commands = shortcut_commands(kind, window);
        let first = self.form.load(Ordering::Relaxed) as usize % commands.len();
        let mut sent = false;
        for i in [first, 1 - first] {
            let args: Vec<&str> = commands[i].iter().map(String::as_str).collect();
            if matches!(
                run("hyprctl", &args, None, true).await,
                Some((true, out)) if String::from_utf8_lossy(&out).trim() == "ok"
            ) {
                self.form.store(i as u8, Ordering::Relaxed);
                sent = true;
                break;
            }
        }
        if sent {
            let ours = text.to_string();
            let clip = saved.clone();
            let handle = tokio::spawn(async move {
                tokio::time::sleep(RESTORE_AFTER).await;
                restore(&clip, &ours).await;
            });
            self.lock().restore = Some((saved, handle));
        }
        sent
    }

    async fn settle(&self) {
        let pending = self.lock().restore.take();
        if let Some((_, handle)) = pending {
            let _ = tokio::time::timeout(RESTORE_AFTER + 2 * TOOL_TIMEOUT, handle).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_goes_to_the_window_focused_at_start() {
        let w = Window { address: Some("0x55d1c0".into()), class: "kitty".into(), title: String::new() };
        let [lua, legacy] = shortcut_commands(Kind::Terminal, Some(&w));
        assert_eq!(lua, ["dispatch", r#"hl.dsp.send_shortcut({ mods = "CTRL SHIFT", key = "V", window = "address:0x55d1c0" })"#]);
        assert_eq!(legacy, ["dispatch", "sendshortcut", "CTRL SHIFT, V, address:0x55d1c0"]);
        let [lua, legacy] = shortcut_commands(Kind::Chat, Some(&w));
        assert_eq!(lua[1], r#"hl.dsp.send_shortcut({ mods = "CTRL", key = "V", window = "address:0x55d1c0" })"#);
        assert_eq!(legacy[2], "CTRL, V, address:0x55d1c0");
    }

    #[test]
    fn without_a_usable_address_the_focused_window_gets_it() {
        let [lua, legacy] = shortcut_commands(Kind::Other, None);
        assert_eq!(lua[1], r#"hl.dsp.send_shortcut({ mods = "CTRL", key = "V" })"#);
        assert_eq!(legacy[2], "CTRL, V");
        let odd = Window { address: Some("0x1\" }) os.exit(".into()), class: "x".into(), title: String::new() };
        assert_eq!(shortcut_commands(Kind::Other, Some(&odd))[0][1], lua[1]);
    }

    #[test]
    fn reads_hyprctl_activewindow() {
        let json = br#"{"address":"0x5f2a","mapped":true,"class":"org.wezfurlong.wezterm","title":"~/src","pid":42}"#;
        assert_eq!(
            parse_active_window(json),
            Some(Window { address: Some("0x5f2a".into()), class: "org.wezfurlong.wezterm".into(), title: "~/src".into() })
        );
        assert_eq!(parse_active_window(b"Invalid"), None);
        assert_eq!(parse_active_window(b"{}"), None);
    }

    #[test]
    fn saves_the_most_useful_clipboard_type() {
        let pick = |s: &str| pick_mime(s.lines());
        assert_eq!(pick("TARGETS\nUTF8_STRING\ntext/plain\ntext/plain;charset=utf-8").as_deref(), Some("text/plain;charset=utf-8"));
        assert_eq!(pick("text/html\nimage/png\ntext/plain").as_deref(), Some("image/png"));
        assert_eq!(pick("text/uri-list\nx-special/gnome-copied-files").as_deref(), Some("text/uri-list"));
        assert_eq!(pick("TARGETS\nSTRING"), None);
    }
}
