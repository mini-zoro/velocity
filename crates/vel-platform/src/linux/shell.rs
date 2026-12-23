//! Linux desktop services: clipboard (plain text + HTML), GTK3/portal dialogs,
//! D-Bus `org.freedesktop.FileManager1` / `xdg-open`, and GTK/KDE theme probes.
use crate::Appearance;
use std::{
    cell::RefCell,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

thread_local! {
    /// Retained for the UI thread's lifetime so X11 clipboard ownership survives
    /// after `set_clipboard_text` / `write_clipboard_html` returns.
    static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
}

fn with_clipboard<T>(call: impl FnOnce(&mut arboard::Clipboard) -> Option<T>) -> Option<T> {
    CLIPBOARD.with_borrow_mut(|slot| {
        if slot.is_none() {
            *slot = arboard::Clipboard::new().ok();
        }
        let result = slot.as_mut().and_then(call);
        if result.is_none() {
            // Drop a broken connection so a subsequent call can reconnect cleanly.
            *slot = None;
        }
        result
    })
}

pub(super) fn drop_clipboard() {
    CLIPBOARD.with_borrow_mut(|slot| *slot = None);
}

pub(super) fn clipboard_text() -> Option<String> {
    with_clipboard(|board| board.get_text().ok()).map(|text| text.replace("\r\n", "\n"))
}

pub(super) fn set_clipboard_text(text: &str) -> bool {
    with_clipboard(|board| board.set_text(text.to_owned()).ok()).is_some()
}

pub(super) fn write_clipboard_html(html: &str, plain_text: &str) -> bool {
    with_clipboard(|board| {
        board
            .set_html(html.to_owned(), Some(plain_text.to_owned()))
            .ok()
    })
    .is_some()
}

fn has_gui_display() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

fn sanitize_c_text(text: &str) -> String {
    if text.contains('\0') {
        text.replace('\0', "\u{fffd}")
    } else {
        text.to_owned()
    }
}

pub(super) fn open_files() -> Vec<PathBuf> {
    if !has_gui_display() {
        return Vec::new();
    }
    rfd::FileDialog::new().pick_files().unwrap_or_default()
}

pub(super) fn open_directory() -> Option<PathBuf> {
    if !has_gui_display() {
        return None;
    }
    rfd::FileDialog::new().pick_folder()
}

pub(super) fn save_file_in(
    suggested: &str,
    directory: Option<&Path>,
    captions: Option<(&str, &str)>,
) -> Option<PathBuf> {
    if !has_gui_display() {
        return None;
    }
    let mut dialog = rfd::FileDialog::new();
    if !suggested.is_empty() {
        dialog = dialog.set_file_name(sanitize_c_text(suggested));
    }
    if let Some(dir) = directory.filter(|d| d.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    if let Some((title, _button)) = captions {
        dialog = dialog.set_title(sanitize_c_text(title));
    }
    dialog.save_file()
}

pub(super) fn alert(
    message: &str,
    detail: &str,
    buttons: &[&str],
    cancel: Option<usize>,
    destructive: Option<usize>,
) -> usize {
    let fallback_cancel = cancel.unwrap_or(usize::MAX);
    if !has_gui_display() {
        return fallback_cancel;
    }
    let labels: Vec<String> = if buttons.is_empty() {
        vec!["OK".into()]
    } else {
        buttons.iter().take(3).map(|b| sanitize_c_text(b)).collect()
    };
    let rfd_buttons = match labels.as_slice() {
        [only] => rfd::MessageButtons::OkCustom(only.clone()),
        [first, second] => rfd::MessageButtons::OkCancelCustom(first.clone(), second.clone()),
        [first, second, third, ..] => {
            rfd::MessageButtons::YesNoCancelCustom(first.clone(), second.clone(), third.clone())
        }
        [] => rfd::MessageButtons::Ok,
    };
    let level = if destructive.is_some() {
        rfd::MessageLevel::Warning
    } else {
        rfd::MessageLevel::Info
    };
    let result = rfd::MessageDialog::new()
        .set_level(level)
        .set_title(sanitize_c_text(message))
        .set_description(sanitize_c_text(detail))
        .set_buttons(rfd_buttons)
        .show();
    map_alert_result(&result, &labels, fallback_cancel)
}

fn map_alert_result(
    result: &rfd::MessageDialogResult,
    labels: &[String],
    fallback_cancel: usize,
) -> usize {
    match result {
        rfd::MessageDialogResult::Custom(chosen) => labels
            .iter()
            .position(|label| label == chosen)
            .unwrap_or(fallback_cancel),
        rfd::MessageDialogResult::Ok | rfd::MessageDialogResult::Yes => 0,
        rfd::MessageDialogResult::No => usize::from(labels.len() > 1),
        rfd::MessageDialogResult::Cancel => fallback_cancel,
    }
}

pub(super) fn file_uri(path: &Path) -> Result<String, String> {
    let absolute = std::path::absolute(path).map_err(|e| e.to_string())?;
    let bytes = absolute.as_os_str().as_bytes();
    if bytes.is_empty() || bytes[0] != b'/' {
        return Err("file URI requires an absolute Unix path".into());
    }
    let mut uri = String::with_capacity("file://".len() + bytes.len());
    uri.push_str("file://");
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            uri.push(char::from(b));
        } else {
            use std::fmt::Write;
            let _ = write!(uri, "%{b:02X}");
        }
    }
    Ok(uri)
}

/// Decodes `file://` URIs (from X11/Wayland URI drag-and-drop lists) back into exact Unix paths.
#[allow(dead_code)]
pub(super) fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let uri = uri.trim();
    let rest = uri.strip_prefix("file://")?;
    let path_part = if let Some(local) = rest.strip_prefix("localhost/") {
        format!("/{local}")
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        return None;
    };
    let bytes = percent_decode(path_part.as_bytes())?;
    if bytes.contains(&0) {
        return None;
    }
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[allow(dead_code)]
fn percent_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' {
            let hi = char::from(*input.get(i + 1)?).to_digit(16)?;
            let lo = char::from(*input.get(i + 2)?).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    Some(out)
}

pub(super) fn reveal_file(path: &Path) -> Result<(), String> {
    let canonical = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let uri = file_uri(&canonical)?;
    // Prefer org.freedesktop.FileManager1.ShowItems so Dolphin/Nautilus/Thunar
    // highlights the exact item rather than executing it.
    let dbus_ok = Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply",
            "--dest=org.freedesktop.FileManager1",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
            &format!("array:string:{uri}"),
            "string:",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if dbus_ok {
        return Ok(());
    }
    let folder = if canonical.is_dir() {
        canonical.as_path()
    } else {
        canonical
            .parent()
            .ok_or("path has no parent directory to reveal")?
    };
    xdg_open(folder.as_os_str())
}

pub(super) fn show_directory(path: &Path) -> Result<(), String> {
    if !path.is_dir() {
        return Err("not a directory".into());
    }
    let canonical = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    xdg_open(canonical.as_os_str())
}

pub(super) fn open_local_html(path: &Path) -> bool {
    path.is_file()
        && std::fs::canonicalize(path)
            .ok()
            .is_some_and(|canonical| xdg_open(canonical.as_os_str()).is_ok())
}

pub(super) fn open_url(url: &str) -> Result<(), String> {
    if !is_allowed_http_url(url) {
        return Err("unsupported URL".into());
    }
    xdg_open(std::ffi::OsStr::new(url))
}

fn is_allowed_http_url(url: &str) -> bool {
    let allowed = url.split_once(':').is_some_and(|(scheme, rest)| {
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && rest.starts_with("//")
    });
    allowed && !url.chars().any(char::is_control)
}

fn xdg_open(target: &std::ffi::OsStr) -> Result<(), String> {
    Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("xdg-open: {e}"))
}

/// Probes desktop configuration files (`GTK_THEME`, GTK `settings.ini`, KDE `kdeglobals`)
/// without spawning subprocesses or blocking startup. Returns `None` when unspecified.
pub(crate) fn system_dark_appearance() -> Option<bool> {
    if let Ok(gtk_theme) = std::env::var("GTK_THEME")
        && let Some(dark) = parse_gtk_theme_env(&gtk_theme)
    {
        return Some(dark);
    }
    let config = config_home()?;
    for rel in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
        if let Ok(contents) = std::fs::read_to_string(config.join(rel))
            && let Some(dark) = parse_gtk_settings_dark(&contents)
        {
            return Some(dark);
        }
    }
    if let Ok(kde) = std::fs::read_to_string(config.join("kdeglobals"))
        && let Some(dark) = parse_kde_dark(&kde)
    {
        return Some(dark);
    }
    None
}

pub(crate) fn default_appearance() -> Appearance {
    match system_dark_appearance() {
        Some(false) => Appearance::Light,
        Some(true) | None => Appearance::Dark,
    }
}

/// Reads the user's KDE accent color from `kdeglobals` if configured; `None` otherwise.
pub(crate) fn accent_color() -> Option<[f32; 4]> {
    let config = config_home()?;
    let kde = std::fs::read_to_string(config.join("kdeglobals")).ok()?;
    parse_kde_accent(&kde)
}

fn config_home() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".config"))
}

fn parse_gtk_theme_env(theme: &str) -> Option<bool> {
    let lower = theme.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.ends_with(":dark") || lower.ends_with("-dark") {
        Some(true)
    } else if lower.ends_with(":light") || lower.ends_with("-light") {
        Some(false)
    } else {
        None
    }
}

fn parse_gtk_settings_dark(ini: &str) -> Option<bool> {
    let mut theme_hint = None;
    for line in ini.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "gtk-application-prefer-dark-theme" => {
                return match value.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" => Some(true),
                    "0" | "false" | "no" => Some(false),
                    _ => None,
                };
            }
            "gtk-theme-name" => {
                theme_hint = parse_gtk_theme_env(value.trim().trim_matches(['"', '\'']));
            }
            _ => {}
        }
    }
    theme_hint
}

fn parse_rgb_triplet(value: &str) -> Option<[u8; 3]> {
    let mut parts = value.split(',').map(|s| s.trim().parse::<u8>().ok());
    let [r, g, b] = [parts.next()??, parts.next()??, parts.next()??];
    Some([r, g, b])
}

fn parse_kde_dark(ini: &str) -> Option<bool> {
    let mut section = "";
    for line in ini.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = name;
            continue;
        }
        if matches!(section, "Colors:Window" | "Colors:View")
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "BackgroundNormal"
            && let Some([r, g, b]) = parse_rgb_triplet(value)
        {
            let lum =
                (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)) / 255.;
            return Some(lum < 0.5);
        }
    }
    None
}

fn parse_kde_accent(ini: &str) -> Option<[f32; 4]> {
    let mut section = "";
    let mut selection_fallback = None;
    for line in ini.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = name;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if section == "General"
            && key == "AccentColor"
            && let Some([r, g, b]) = parse_rgb_triplet(value)
        {
            return Some([
                f32::from(r) / 255.,
                f32::from(g) / 255.,
                f32::from(b) / 255.,
                1.,
            ]);
        }
        if section == "Colors:Selection"
            && key == "BackgroundNormal"
            && let Some([r, g, b]) = parse_rgb_triplet(value)
        {
            selection_fallback = Some([
                f32::from(r) / 255.,
                f32::from(g) / 255.,
                f32::from(b) / 255.,
                1.,
            ]);
        }
    }
    selection_fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uris_round_trip_spaces_and_unicode_and_reject_relative_paths() {
        let path = Path::new("/tmp/Velocity Project/你好 100%.rs");
        let uri = file_uri(path).unwrap();
        assert_eq!(
            uri,
            "file:///tmp/Velocity%20Project/%E4%BD%A0%E5%A5%BD%20100%25.rs"
        );
        assert_eq!(parse_file_uri(&uri).as_deref(), Some(path));
        assert_eq!(
            parse_file_uri("file://localhost/tmp/a.txt").as_deref(),
            Some(Path::new("/tmp/a.txt"))
        );
        assert!(parse_file_uri("https://example.com/a.txt").is_none());
        assert!(parse_file_uri("file://relative/path").is_none());
    }

    #[test]
    fn url_validation_permits_only_clean_http_and_https() {
        assert!(is_allowed_http_url("https://sublimetext.com/docs"));
        assert!(is_allowed_http_url("HTTP://localhost:8080/test"));
        assert!(!is_allowed_http_url("file:///etc/passwd"));
        assert!(!is_allowed_http_url("javascript:alert(1)"));
        assert!(!is_allowed_http_url("https://example.com/\nboom"));
    }

    #[test]
    fn gtk_and_kde_theme_parsers_detect_dark_mode_and_accent_without_guessing() {
        assert_eq!(parse_gtk_theme_env("Adwaita:dark"), Some(true));
        assert_eq!(parse_gtk_theme_env("Yaru-dark"), Some(true));
        assert_eq!(parse_gtk_theme_env("Adwaita:light"), Some(false));
        assert_eq!(parse_gtk_theme_env("Adwaita"), None);

        assert_eq!(
            parse_gtk_settings_dark("[Settings]\ngtk-application-prefer-dark-theme=1\n"),
            Some(true)
        );
        assert_eq!(
            parse_gtk_settings_dark("[Settings]\ngtk-theme-name=Breeze-Dark\n"),
            Some(true)
        );
        assert_eq!(
            parse_gtk_settings_dark("[Settings]\ngtk-cursor-blink=1\n"),
            None
        );

        let kde = "[General]\nAccentColor=61,174,233\n[Colors:Window]\nBackgroundNormal=32,35,38\n";
        assert_eq!(parse_kde_dark(kde), Some(true));
        let accent = parse_kde_accent(kde).unwrap();
        assert!((accent[0] - 61. / 255.).abs() < 1e-5);
        assert!((accent[1] - 174. / 255.).abs() < 1e-5);
        assert!((accent[2] - 233. / 255.).abs() < 1e-5);
        assert_eq!(accent[3], 1.);
    }

    #[test]
    fn alert_result_mapping_preserves_custom_button_index_and_cancel_sentinel() {
        let labels = vec![
            "Save".to_owned(),
            "Cancel".to_owned(),
            "Don't Save".to_owned(),
        ];
        assert_eq!(
            map_alert_result(
                &rfd::MessageDialogResult::Custom("Don't Save".into()),
                &labels,
                1
            ),
            2
        );
        assert_eq!(
            map_alert_result(&rfd::MessageDialogResult::Cancel, &labels, 1),
            1
        );
        assert_eq!(
            map_alert_result(&rfd::MessageDialogResult::Cancel, &labels, usize::MAX),
            usize::MAX
        );
    }
}
