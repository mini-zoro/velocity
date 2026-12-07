//! File-backed Windows fonts, with collection members selected by PostScript name.
//!
//! The registered font list maps a family to its files, so the faces a launch
//! needs parse only their own files. Scanning every installed face is reserved
//! for the font chooser and for a family the registry does not know.
use super::{FontDescriptor, cluster_characters};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};
use swash::{FontDataRef, FontRef, StringId, Style};
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegEnumValueW,
    RegOpenKeyExW,
};

#[derive(Clone, Debug)]
struct Entry {
    face: FontDescriptor,
    names: Vec<String>,
    families: Vec<String>,
    weight: u16,
    italic: bool,
}
impl Entry {
    fn score(&self, bold: bool, italic: bool) -> (bool, u16) {
        (
            self.italic != italic,
            self.weight.abs_diff(if bold { 700 } else { 400 }),
        )
    }
    fn covers(&self, text: &str) -> bool {
        // A probe used to read the whole file into the heap, up to the 128 MiB
        // limit, for every candidate face. A read-only mapping keeps the cost
        // file-backed and evictable instead of adding a private-commit spike.
        let Ok(file) = fs::File::open(&self.face.path) else {
            return false;
        };
        // SAFETY: a read-only mapping of an installed font that is only read
        // while this probe runs; the mapping is dropped at the end.
        let Ok(data) = (unsafe { memmap2::MmapOptions::new().map(&file) }) else {
            return false;
        };
        FontDataRef::new(&data[..]).is_some_and(|collection| {
            collection.fonts().any(|font| {
                postscript(font).as_deref() == Some(&self.face.postscript_name)
                    && cluster_characters(text).all(|c| font.charmap().map(c) != 0)
            })
        })
    }
}

fn postscript(font: FontRef<'_>) -> Option<String> {
    font.localized_strings()
        .find(|name| name.id() == StringId::PostScript)
        .map(|name| name.to_string())
}

fn read_faces(path: &Path) -> Vec<Entry> {
    if !path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ["ttf", "otf", "ttc", "otc"]
                .iter()
                .any(|valid| ext.eq_ignore_ascii_case(valid))
        })
        || !fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= 128 * 1024 * 1024)
    {
        return vec![];
    }
    let Ok(file) = fs::File::open(path) else {
        return vec![];
    };
    // SAFETY: a read-only mapping of an installed font, read only while this
    // function runs; the mapping is dropped when the entries are built.
    let Ok(data) = (unsafe { memmap2::MmapOptions::new().map(&file) }) else {
        return vec![];
    };
    let Some(collection) = FontDataRef::new(&data[..]) else {
        return vec![];
    };
    collection
        .fonts()
        .filter_map(|font| {
            let postscript = postscript(font)?;
            let mut names = vec![postscript.to_lowercase()];
            let mut families = vec![];
            for name in font.localized_strings() {
                match name.id() {
                    StringId::Full => names.push(name.to_string().to_lowercase()),
                    StringId::Family | StringId::TypographicFamily => {
                        families.push(name.to_string())
                    }
                    _ => {}
                }
            }
            let attrs = font.attributes();
            Some(Entry {
                face: FontDescriptor::file(path.to_owned(), postscript),
                names,
                families,
                weight: attrs.weight().0,
                italic: attrs.style() != Style::Normal,
            })
        })
        .collect()
}

fn database() -> &'static [Entry] {
    static DATABASE: OnceLock<Vec<Entry>> = OnceLock::new();
    DATABASE.get_or_init(|| {
        user_font_dir()
            .into_iter()
            .chain(system_font_dir())
            .filter_map(|dir| fs::read_dir(dir).ok())
            .flat_map(|dir| {
                let mut paths: Vec<_> = dir.flatten().map(|entry| entry.path()).collect();
                paths.sort_unstable();
                paths
            })
            .flat_map(|path| read_faces(&path))
            .collect()
    })
}

fn user_font_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("Microsoft/Windows/Fonts"))
}

fn system_font_dir() -> Option<PathBuf> {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(|root| PathBuf::from(root).join("Fonts"))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Visits the machine and per-user registered font lists: the value name names
/// a family and style, and the value is the file under a font directory.
fn registered_fonts(mut visit: impl FnMut(&str, &str)) {
    for (root, subkey) in [
        (
            HKEY_LOCAL_MACHINE,
            "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Fonts",
        ),
        (
            HKEY_CURRENT_USER,
            "Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts",
        ),
    ] {
        let subkey = wide(subkey);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: the key path is NUL-terminated and `key` is closed below.
        if unsafe { RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_READ, &mut key) } != ERROR_SUCCESS {
            continue;
        }
        let mut index = 0;
        loop {
            let mut name = [0u16; 1024];
            let mut name_len = name.len() as u32;
            let mut data = [0u16; 4096];
            let mut data_len = (data.len() * std::mem::size_of::<u16>()) as u32;
            // SAFETY: both buffers are writable and their lengths describe them.
            let status = unsafe {
                RegEnumValueW(
                    key,
                    index,
                    name.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null::<u32>(),
                    std::ptr::null_mut(),
                    data.as_mut_ptr().cast(),
                    &mut data_len,
                )
            };
            if status == ERROR_NO_MORE_ITEMS {
                break;
            }
            index += 1;
            if status != ERROR_SUCCESS {
                continue;
            }
            let value_name = String::from_utf16_lossy(&name[..name_len as usize]);
            let units = (data_len as usize / std::mem::size_of::<u16>()).min(data.len());
            let value = String::from_utf16_lossy(&data[..units]);
            visit(&value_name, value.trim_end_matches('\0'));
        }
        // SAFETY: `key` is the live handle opened above.
        unsafe { RegCloseKey(key) };
    }
}

/// Whether a registered value name ("Consolas Bold (TrueType)") names `family`,
/// which is already lowercase.
fn registered_name_matches(value_name: &str, family: &str) -> bool {
    let stem = value_name
        .rsplit_once(" (")
        .map_or(value_name, |(stem, _)| stem)
        .to_lowercase();
    stem.split(" & ").any(|part| {
        let part = part.trim();
        part == family
            || part
                .strip_prefix(family)
                .is_some_and(|rest| rest.starts_with(' '))
    })
}

fn resolve_registered_file(
    value: &str,
    system: Option<&Path>,
    user: Option<&Path>,
) -> Option<PathBuf> {
    let path = Path::new(value);
    if path.is_absolute() {
        return path.is_file().then(|| path.to_owned());
    }
    [system, user]
        .into_iter()
        .flatten()
        .map(|dir| dir.join(value))
        .find(|path| path.is_file())
}

/// The registered (value name, file) pairs, read once. Files are resolved only
/// when a family asks for them, so this costs no file system access.
fn registered() -> &'static [(String, String)] {
    static REGISTERED: OnceLock<Vec<(String, String)>> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        let mut entries = Vec::new();
        registered_fonts(|name, value| entries.push((name.to_owned(), value.to_owned())));
        entries
    })
}

/// The files the registry associates with `family`, without reading any other
/// installed face.
fn registered_paths(family: &str) -> Vec<PathBuf> {
    let family = family.to_lowercase();
    let (system, user) = (system_font_dir(), user_font_dir());
    let mut paths: Vec<_> = registered()
        .iter()
        .filter(|(name, _)| registered_name_matches(name, &family))
        .filter_map(|(_, value)| resolve_registered_file(value, system.as_deref(), user.as_deref()))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// The faces in one file, parsed once per process: fallback requests and style
/// lookups ask for the same few files again and again.
fn faces_in(path: &Path) -> Arc<[Entry]> {
    static FACES: OnceLock<Mutex<HashMap<PathBuf, Arc<[Entry]>>>> = OnceLock::new();
    let cache = FACES.get_or_init(Default::default);
    if let Some(faces) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
    {
        return Arc::clone(faces);
    }
    // Parse outside the lock; a concurrent parse of the same file keeps the first.
    let faces: Arc<[Entry]> = read_faces(path).into();
    Arc::clone(
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_owned())
            .or_insert(faces),
    )
}

fn quick_faces(family: &str) -> Vec<Entry> {
    registered_paths(family)
        .iter()
        .flat_map(|path| faces_in(path).iter().cloned().collect::<Vec<_>>())
        .collect()
}

/// Windows paths compare without regard to ASCII case; the registry and the
/// directory listing may spell the same file differently.
fn same_file(a: &Path, b: &Path) -> bool {
    a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}

fn family_matches(entry: &Entry, lower: &str) -> bool {
    entry.names.iter().any(|name| name == lower)
        || entry
            .families
            .iter()
            .any(|family| family.to_lowercase() == lower)
}

fn family_rank(entry: &Entry, lower: &str) -> (bool, (bool, u16)) {
    (
        !entry.names.iter().any(|name| name == lower),
        entry.score(false, false),
    )
}

/// A family's best regular face among its registered files, remembered per name
/// (including a miss, so an unregistered family does not enumerate again).
fn quick_family_face(name: &str) -> Option<Entry> {
    static FAMILIES: OnceLock<Mutex<HashMap<String, Option<Entry>>>> = OnceLock::new();
    let cache = FAMILIES.get_or_init(Default::default);
    let lower = name.to_lowercase();
    if let Some(found) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&lower)
    {
        return found.clone();
    }
    let found = quick_faces(&lower)
        .into_iter()
        .filter(|entry| family_matches(entry, &lower))
        .min_by_key(|entry| family_rank(entry, &lower));
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(lower, found.clone());
    found
}

fn family_face(name: &str) -> Option<Entry> {
    let lower = name.to_lowercase();
    database()
        .iter()
        .filter(|entry| family_matches(entry, &lower))
        .min_by_key(|entry| family_rank(entry, &lower))
        .cloned()
}

/// Discover an installed Windows face from its family, full name, or PostScript name.
pub fn font_named(name: &str) -> Option<FontDescriptor> {
    let alias = match name {
        "system" | "system-ui" | "sans-serif" | ".AppleSystemUIFont" => "Segoe UI",
        "monospace" | "Menlo" => "Consolas",
        "serif" => "Times New Roman",
        _ => name,
    };
    let mut found = quick_family_face(name);
    if found.is_none() && alias != name {
        found = quick_family_face(alias);
    }
    if found.is_none() {
        found = family_face(name);
    }
    if found.is_none() && alias != name {
        found = family_face(alias);
    }
    found.map(|entry| entry.face)
}

/// Family names for the font chooser, using the same catalog as rendering.
pub fn font_families() -> Vec<String> {
    database()
        .iter()
        .flat_map(|entry| &entry.families)
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Discover the closest available weight and slope within the selected face's family.
pub fn font_style(face: &FontDescriptor, bold: bool, italic: bool) -> Option<FontDescriptor> {
    let base_faces = faces_in(&face.path);
    let Some(base) = base_faces
        .iter()
        .find(|entry| entry.face.postscript_name == face.postscript_name)
    else {
        return style_from_database(face, bold, italic);
    };
    let families = &base.families;
    let best = |entries: &mut dyn Iterator<Item = &Entry>| {
        entries
            .filter(|entry| entry.families.iter().any(|name| families.contains(name)))
            .min_by_key(|entry| entry.score(bold, italic))
            .map(|entry| entry.face.clone())
    };
    let registered: Vec<Entry> = families
        .iter()
        .flat_map(|family| quick_faces(family))
        .collect();
    best(&mut registered.iter()).or_else(|| best(&mut database().iter()))
}

fn style_from_database(face: &FontDescriptor, bold: bool, italic: bool) -> Option<FontDescriptor> {
    let base = database().iter().find(|entry| {
        same_file(&entry.face.path, &face.path)
            && entry.face.postscript_name == face.postscript_name
    })?;
    database()
        .iter()
        .filter(|entry| {
            entry
                .families
                .iter()
                .any(|name| base.families.contains(name))
        })
        .min_by_key(|entry| entry.score(bold, italic))
        .map(|entry| entry.face.clone())
}

pub(super) fn fallback(primary: &str, text: &str) -> Option<FontDescriptor> {
    let emoji = primary.eq_ignore_ascii_case("Segoe UI Emoji");
    let candidates = if emoji {
        [primary, "Segoe UI Symbol", "Microsoft YaHei", "Segoe UI"]
    } else {
        [
            primary,
            "Microsoft YaHei",
            "Segoe UI Symbol",
            "Segoe UI Emoji",
        ]
    };
    candidates
        .into_iter()
        .filter_map(quick_family_face)
        .find(|entry| entry.covers(text))
        .or_else(|| {
            database()
                .iter()
                .find(|entry| !entry.italic && entry.covers(text))
                .cloned()
        })
        .map(|entry| entry.face)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registered_value_names_select_a_family_and_its_styles() {
        assert!(registered_name_matches("Consolas (TrueType)", "consolas"));
        assert!(registered_name_matches(
            "Consolas Bold (TrueType)",
            "consolas"
        ));
        assert!(registered_name_matches(
            "Microsoft YaHei & Microsoft YaHei UI (TrueType)",
            "microsoft yahei"
        ));
        assert!(registered_name_matches(
            "Segoe UI Semibold (TrueType)",
            "segoe ui"
        ));
        assert!(!registered_name_matches(
            "Lucida Console (TrueType)",
            "consolas"
        ));
        assert!(!registered_name_matches("Arial (TrueType)", "segoe ui"));
    }

    #[test]
    fn registered_lookups_pick_the_face_a_full_scan_picks() {
        let identity = |face: Option<Entry>| {
            face.map(|entry| {
                (
                    entry.face.postscript_name,
                    entry
                        .face
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_lowercase()),
                )
            })
        };
        for family in ["Consolas", "Segoe UI", "Microsoft YaHei"] {
            let full = identity(family_face(family));
            if full.is_some() {
                assert_eq!(identity(quick_family_face(family)), full, "{family}");
            }
        }
        // A family the registry does not list is remembered as a miss.
        assert!(quick_family_face("No Such Velocity Family").is_none());
        assert!(quick_family_face("No Such Velocity Family").is_none());
    }

    #[test]
    fn styles_resolve_within_the_registered_family() {
        let regular = font_named("Consolas").unwrap();
        let bold = font_style(&regular, true, false).unwrap();
        assert_ne!(bold.postscript_name, regular.postscript_name);
        assert!(bold.postscript_name.to_lowercase().contains("bold"));
        // The same lookup again is served from the parsed-file cache.
        let again = font_style(&regular, true, false).unwrap();
        assert_eq!(
            (again.path, again.postscript_name),
            (bold.path, bold.postscript_name)
        );
    }

    #[test]
    fn windows_server_has_a_monospace_and_system_cascade() {
        assert!(font_named("Consolas").unwrap().path.is_file());
        assert!(font_named("system-ui").unwrap().path.is_file());
        // The East Asian language packs are optional on Windows Server.
        if font_named("Microsoft YaHei").is_some() {
            assert!(fallback("Consolas", "\u{4f60}").is_some());
        }
    }
}
