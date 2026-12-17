use serde::{Deserialize, Serialize};

fn default_floating_in_taskbar() -> bool {
    false
}

fn default_dark_theme() -> bool {
    true
}

fn default_translate_target() -> String {
    "en".into()
}

fn default_translate_favs() -> Vec<String> {
    ["en", "es", "fr", "de", "it", "pt", "ru", "ar"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn default_upload_service() -> String {
    "catbox".into()
}

fn default_imgur_client_id() -> String {
    String::new()
}

fn default_language() -> String {
    "auto".into()
}

fn default_thumb_size_index() -> i32 {
    1 // Medium
}
use std::path::PathBuf;

use crate::paths;

/// Every field falls back to its default when absent, so a settings file from
/// an older build, or a hand-written one holding a single key, loads instead
/// of failing whole. Unknown keys — from a newer build — are ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub save_dir: PathBuf,
    pub default_format: String, // "png" | "jpg" | "bmp"
    pub border_color_active: [u8; 3],
    pub hotkey_snip: String,
    pub hotkey_snip_clip: String,
    pub hotkey_clip_only: String,
    pub hotkey_toggle_visibility: String,
    pub hotkey_gallery: String,
    /// When false (default), floating snip windows get WS_EX_TOOLWINDOW
    /// applied so they don't clutter the taskbar / alt-tab list while
    /// still floating on top of everything. Toggle from the toolbar.
    #[serde(default = "default_floating_in_taskbar")]
    pub floating_in_taskbar: bool,
    /// Visual theme for the Slint shell.
    #[serde(default = "default_dark_theme")]
    pub dark_theme: bool,
    /// Last target language picked in the OCR-translate popup, remembered
    /// across sessions (an endpoint code like "tr"/"en"). There is no
    /// settings window — this is set straight from the popup's language strip.
    #[serde(default = "default_translate_target")]
    pub translate_target: String,
    /// Favourite target languages shown as quick-pick pills in the translate
    /// popup. Editable straight from the popup (star a row in "More"); the
    /// order is the pill order. Never empty (the popup keeps at least one).
    #[serde(default = "default_translate_favs")]
    pub translate_favs: Vec<String>,
    /// The user has agreed, once, that "OCR + Translate" sends the recognised
    /// text to Google Translate. Until then the popup asks before sending.
    pub translate_consented: bool,
    /// Which host the "Upload" action uploads to: "catbox" (default, no key /
    /// no login), "imgur" (needs `imgur_client_id`), or "custom:<name>" for
    /// one of `upload_hosts`. Anything unknown falls back to catbox. Picked
    /// from the gallery's ⋯ → Upload to.
    #[serde(default = "default_upload_service")]
    pub upload_service: String,
    /// Hosts the user imported as ShareX custom uploaders (`.sxcu`), stored in
    /// ShareX's own field names. Headers and arguments can hold API keys, in
    /// plain text here as in ShareX's own settings.
    pub upload_hosts: Vec<crate::sxcu::Uploader>,
    /// Imgur "Client-ID" for anonymous uploads when `upload_service` is "imgur".
    /// Empty by default; the user registers a free application at imgur.com
    /// (Settings → Applications → Register, "OAuth 2 without a callback URL")
    /// and pastes the Client-ID here. No user login or Client-Secret is needed.
    #[serde(default = "default_imgur_client_id")]
    pub imgur_client_id: String,
    /// UI language: "auto" (detect from the OS locale) or a supported code such
    /// as "de" / "zh-CN". Persisted when the user picks one from the toolbar.
    #[serde(default = "default_language")]
    pub language: String,
    /// Gallery card / thumbnail size step: 0 = Small, 1 = Medium (default),
    /// 2 = Large. Set from the filter-bar S/M/L toggle.
    #[serde(default = "default_thumb_size_index")]
    pub thumb_size_index: i32,
}

/// The capture and gallery hotkeys' modifiers.
///
/// Ctrl+Alt+Shift, not Ctrl+Shift: Ctrl+Shift+C is copy in every terminal
/// (GNOME Terminal, Ptyxis, Konsole, Windows Terminal) and Ctrl+Shift+A/G are
/// taken in browsers, and a global hotkey takes the combination away from
/// every application while Snipdeck runs.
///
/// Win+Alt+Shift on macOS, which reads Win as Control there
/// (`hotkeys::modifier`): ⌃⌥⇧A. A global hotkey without ⌘ takes no app's
/// shortcut away — the apps' own are ⌘ ones — and it is what Win+Alt+Shift+A
/// on a PC keyboard arrives as through a KVM that hands the Mac Command for
/// Ctrl and Control for the Windows key. Ctrl+Alt+Shift would be ⌥⇧⌘ there,
/// which such a KVM cannot send: it reads Ctrl with the left Alt as AltGr and
/// passes the Option alone, ⌥⇧A, a letter.
const CAPTURE_MODS: &str = if cfg!(target_os = "macos") { "WinAltShift" } else { "CtrlAltShift" };

impl Default for Settings {
    fn default() -> Self {
        Self {
            save_dir: paths::default_save_dir(),
            default_format: "png".into(),
            border_color_active: [255, 138, 61], // Snipdeck orange
            // See `CAPTURE_MODS` for the modifiers.
            hotkey_snip: format!("{CAPTURE_MODS}+A"),
            hotkey_snip_clip: format!("{CAPTURE_MODS}+C"),
            hotkey_clip_only: format!("{CAPTURE_MODS}+X"),
            // ⌃⌥H on macOS, off ⌥⌘H ("Hide Others").
            hotkey_toggle_visibility: "WinAlt+H".into(),
            hotkey_gallery: format!("{CAPTURE_MODS}+G"),
            floating_in_taskbar: default_floating_in_taskbar(),
            dark_theme: default_dark_theme(),
            translate_target: default_translate_target(),
            translate_favs: default_translate_favs(),
            translate_consented: false,
            upload_service: default_upload_service(),
            upload_hosts: Vec::new(),
            imgur_client_id: default_imgur_client_id(),
            language: default_language(),
            thumb_size_index: default_thumb_size_index(),
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let path = paths::settings_file();
        let mut s: Self = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(s) => s,
                Err(e) => set_aside(&path, &e),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                log::warn!("settings could not be read ({e}); using defaults for this session");
                Self::default()
            }
        };
        // The translate popup always needs at least one quick-pick pill.
        if s.translate_favs.is_empty() {
            s.translate_favs = default_translate_favs();
        }
        // The "show / hide all snips" hotkey moved from Ctrl+Shift+H to
        // Win+Alt+H. Migrate anyone still on the old default so they pick up the
        // new combo (a user who chose a different value of their own is left be).
        if s.hotkey_toggle_visibility == "CtrlShift+H" {
            s.hotkey_toggle_visibility = "WinAlt+H".into();
        }
        // The capture and gallery hotkeys moved off Ctrl+Shift for the same
        // reason (see `Default`): anyone still on the old defaults gets the new
        // ones, and a combination someone chose themselves is left alone.
        for (field, old, key) in [
            (&mut s.hotkey_snip, "CtrlShift+A", 'A'),
            (&mut s.hotkey_snip_clip, "CtrlShift+C", 'C'),
            (&mut s.hotkey_clip_only, "CtrlShift+X", 'X'),
            (&mut s.hotkey_gallery, "CtrlShift+G", 'G'),
        ] {
            if field == old {
                *field = format!("{CAPTURE_MODS}+{key}");
            }
        }
        s
    }

    /// Atomic, like every other file Snipdeck rewrites: a crash mid-write
    /// leaves the previous settings, not a truncated file that resets them all.
    pub fn save(&self) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        crate::atomic_file::replace(&paths::settings_file(), |w| {
            std::io::Write::write_all(w, &bytes)?;
            Ok(())
        })
    }
}

/// Why the settings file was not used, if it was not — for the banner.
static LOAD_PROBLEM: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Set by [`Settings::load`] when it had to fall back to defaults because the
/// file did not parse. Shown once, as a banner.
pub fn load_problem() -> Option<&'static str> {
    LOAD_PROBLEM.get().map(String::as_str)
}

/// The file exists but does not parse — a typo from a hand edit (the upload
/// help asks for one), or a crash from before saves were atomic. Loading the
/// defaults is fine; the first save writing them over the user's file is not,
/// so the file is moved to `settings.json.bak` first, and the user is told.
fn set_aside(path: &std::path::Path, err: &serde_json::Error) -> Settings {
    let backup = path.with_extension("json.bak");
    let kept = std::fs::rename(path, &backup).is_ok();
    log::warn!(
        "settings file does not parse ({err}); using defaults{}",
        if kept { format!(", the old file is kept as {}", backup.display()) } else { String::new() }
    );
    if kept {
        let _ = LOAD_PROBLEM.set(backup.display().to_string());
    }
    Settings::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The upload help tells people to add `imgur_client_id` by hand. A file
    /// holding only that key used to fail to parse as a whole — 13 fields were
    /// required — and silently reset everything else.
    #[test]
    fn a_partial_file_keeps_its_key_and_defaults_the_rest() {
        let s: Settings = serde_json::from_str(r#"{"imgur_client_id": "abc"}"#).unwrap();
        assert_eq!(s.imgur_client_id, "abc");
        assert_eq!(s.hotkey_snip, Settings::default().hotkey_snip);
    }

    /// The old defaults took Ctrl+Shift+C — copy in every terminal — away
    /// from every application.
    #[test]
    fn defaults_stay_off_terminal_and_browser_shortcuts() {
        let s = Settings::default();
        // On macOS ⌃⌥⇧ (see `CAPTURE_MODS`).
        let mods = if cfg!(target_os = "macos") { "WinAltShift+" } else { "CtrlAltShift+" };
        for hotkey in [&s.hotkey_snip, &s.hotkey_snip_clip, &s.hotkey_clip_only, &s.hotkey_gallery] {
            assert!(hotkey.starts_with(mods), "{hotkey}");
        }
    }

    #[test]
    fn unknown_keys_from_a_newer_build_are_ignored() {
        let s: Settings = serde_json::from_str(r#"{"dark_theme": false, "added_in_v9": 1}"#).unwrap();
        assert!(!s.dark_theme);
    }
}
