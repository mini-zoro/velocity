//! File-backed Linux font discovery and script/emoji fallback via fontdb (with
//! fontconfig configuration parsing) and swash SFNT metadata/cmap verification.
use super::{FontDescriptor, cluster_characters};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};
use swash::{FontDataRef, FontRef, StringId, Style};

#[derive(Clone, Debug)]
struct Entry {
    face: FontDescriptor,
    index: usize,
    names: Vec<String>,
    families: Vec<String>,
    weight: u16,
    italic: bool,
    monospaced: bool,
    color: bool,
}

impl Entry {
    fn score(&self, bold: bool, italic: bool) -> (bool, u16) {
        (
            self.italic != italic,
            self.weight.abs_diff(if bold { 700 } else { 400 }),
        )
    }

    fn covers(&self, text: &str) -> bool {
        let Ok(file) = fs::File::open(&self.face.path) else {
            return false;
        };
        // SAFETY: Read-only probe mapping of an installed font file; dropped before returning.
        let Ok(data) = (unsafe { memmap2::MmapOptions::new().map(&file) }) else {
            return false;
        };
        FontDataRef::new(&data[..])
            .and_then(|collection| collection.get(self.index))
            .is_some_and(|font| cluster_characters(text).all(|c| font.charmap().map(c) != 0))
    }
}

struct Catalog {
    db: fontdb::Database,
    entries: Vec<Entry>,
    by_path_index: HashMap<(PathBuf, usize), usize>,
}

/// System-owned read-only font roots on Linux distributions (FHS, Flatpak host mounts, NixOS).
/// User-writable directories (`~/.local/share/fonts`, `~/.fonts`, `/tmp`) are intentionally
/// excluded so `map_font_file` snapshots replaceable user font files instead of mapping them.
pub(super) fn is_system_font_path(canonical: &Path) -> bool {
    const SYSTEM_ROOTS: &[&str] = &[
        "/usr/share/fonts",
        "/usr/local/share/fonts",
        "/run/host/fonts",
        "/run/host/local-fonts",
        "/nix/store",
    ];
    SYSTEM_ROOTS
        .iter()
        .any(|root| canonical.starts_with(Path::new(root)))
}

fn face_identifier(font: FontRef<'_>) -> Option<String> {
    for kind in [StringId::PostScript, StringId::Full, StringId::Family] {
        if let Some(value) = font
            .localized_strings()
            .find(|s| s.id() == kind)
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
        {
            return Some(value);
        }
    }
    None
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
        return Vec::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    // SAFETY: Read-only mapping used solely while extracting face headers in this call.
    let Ok(data) = (unsafe { memmap2::MmapOptions::new().map(&file) }) else {
        return Vec::new();
    };
    let Some(collection) = FontDataRef::new(&data[..]) else {
        return Vec::new();
    };
    collection
        .fonts()
        .enumerate()
        .filter_map(|(index, font)| {
            let postscript = face_identifier(font)?;
            let mut names = vec![postscript.to_lowercase()];
            let mut families = Vec::new();
            for string in font.localized_strings() {
                match string.id() {
                    StringId::PostScript | StringId::Full => {
                        let lower = string.to_string().to_lowercase();
                        if !names.contains(&lower) {
                            names.push(lower);
                        }
                    }
                    StringId::Family | StringId::TypographicFamily => {
                        let family = string.to_string();
                        if !family.is_empty() && !families.contains(&family) {
                            families.push(family);
                        }
                    }
                    _ => {}
                }
            }
            let attrs = font.attributes();
            let metrics = font.metrics(&[]);
            let color = [b"sbix", b"COLR", b"CBDT"]
                .iter()
                .any(|tag| font.table(swash::tag_from_bytes(tag)).is_some());
            Some(Entry {
                face: FontDescriptor::file(path.to_owned(), postscript),
                index,
                names,
                families,
                weight: attrs.weight().0,
                italic: attrs.style() != Style::Normal,
                monospaced: metrics.is_monospace,
                color,
            })
        })
        .collect()
}

fn faces_in(path: &Path) -> Arc<[Entry]> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<[Entry]>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(existing) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
    {
        return Arc::clone(existing);
    }
    let parsed: Arc<[Entry]> = read_faces(path).into();
    Arc::clone(
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_owned())
            .or_insert(parsed),
    )
}

fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        for dir in extra_font_dirs() {
            if dir.is_dir() {
                db.load_fonts_dir(dir);
            }
        }

        let mut seen_paths = BTreeSet::new();
        for info in db.faces() {
            if let Some(path) = source_path(&info.source) {
                seen_paths.insert(path);
            }
        }

        let mut entries = Vec::new();
        let mut by_path_index = HashMap::new();
        for path in seen_paths {
            for entry in faces_in(&path).iter() {
                let slot = entries.len();
                by_path_index.insert((path.clone(), entry.index), slot);
                entries.push(entry.clone());
            }
        }

        configure_generic_defaults(&mut db, &entries);
        Catalog {
            db,
            entries,
            by_path_index,
        }
    })
}

fn source_path(source: &fontdb::Source) -> Option<PathBuf> {
    match source {
        fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => Some(path.clone()),
        fontdb::Source::Binary(_) => None,
    }
}

fn extra_font_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(data_home).join("fonts"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/share/fonts"));
        dirs.push(home.join(".fonts"));
    }
    dirs
}

const MONOSPACE_CANDIDATES: &[&str] = &[
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
    "JetBrains Mono",
    "Fira Code",
    "Hack",
    "Source Code Pro",
    "Droid Sans Mono",
    "FreeMono",
];

const SANS_CANDIDATES: &[&str] = &[
    "Noto Sans",
    "DejaVu Sans",
    "Ubuntu",
    "Cantarell",
    "Liberation Sans",
    "Droid Sans",
    "FreeSans",
];

const SERIF_CANDIDATES: &[&str] = &[
    "DejaVu Serif",
    "Noto Serif",
    "Liberation Serif",
    "FreeSerif",
];

const EMOJI_CANDIDATES: &[&str] = &[
    "Noto Color Emoji",
    "Twemoji Mozilla",
    "Emoji One",
    "Noto Emoji",
    "Symbola",
    "DejaVu Sans",
];

fn configure_generic_defaults(db: &mut fontdb::Database, entries: &[Entry]) {
    let has_family = |candidate: &str| {
        entries.iter().any(|entry| {
            entry
                .families
                .iter()
                .any(|f| f.eq_ignore_ascii_case(candidate))
        })
    };
    if db
        .query(&fontdb::Query {
            families: &[fontdb::Family::Monospace],
            ..Default::default()
        })
        .is_none()
        && let Some(mono) = MONOSPACE_CANDIDATES
            .iter()
            .copied()
            .find(|c| has_family(c))
            .or_else(|| {
                entries
                    .iter()
                    .find(|e| e.monospaced)
                    .and_then(|e| e.families.first().map(String::as_str))
            })
    {
        db.set_monospace_family(mono);
    }
    if db
        .query(&fontdb::Query {
            families: &[fontdb::Family::SansSerif],
            ..Default::default()
        })
        .is_none()
        && let Some(sans) = SANS_CANDIDATES
            .iter()
            .copied()
            .find(|c| has_family(c))
            .or_else(|| {
                entries
                    .first()
                    .and_then(|e| e.families.first().map(String::as_str))
            })
    {
        db.set_sans_serif_family(sans);
    }
    if db
        .query(&fontdb::Query {
            families: &[fontdb::Family::Serif],
            ..Default::default()
        })
        .is_none()
        && let Some(serif) = SERIF_CANDIDATES.iter().copied().find(|c| has_family(c))
    {
        db.set_serif_family(serif);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenericAlias {
    Monospace,
    SansSerif,
    Serif,
    Emoji,
}

fn classify_alias(name: &str) -> Option<GenericAlias> {
    let trimmed = name.trim();
    if trimmed.starts_with(".SFNS") {
        return Some(GenericAlias::SansSerif);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "monospace" | "ui-monospace" | "menlo" | "monaco" | "consolas" | "sf mono" => {
            Some(GenericAlias::Monospace)
        }
        "system" | "system-ui" | "sans-serif" | "ui-sans-serif" | ".applesystemuifont"
        | "segoe ui" | "arial" | "helvetica" => Some(GenericAlias::SansSerif),
        "serif" | "ui-serif" | "times" | "times new roman" => Some(GenericAlias::Serif),
        "emoji" | "applecoloremoji" | "apple color emoji" | "segoe ui emoji" => {
            Some(GenericAlias::Emoji)
        }
        _ => None,
    }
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

fn lookup_exact(cat: &Catalog, name: &str) -> Option<Entry> {
    let lower = name.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    cat.entries
        .iter()
        .filter(|entry| family_matches(entry, &lower))
        .min_by_key(|entry| family_rank(entry, &lower))
        .cloned()
}

fn query_fontdb(
    cat: &Catalog,
    families: &[fontdb::Family<'_>],
    bold: bool,
    italic: bool,
) -> Option<Entry> {
    let id = cat.db.query(&fontdb::Query {
        families,
        weight: if bold {
            fontdb::Weight::BOLD
        } else {
            fontdb::Weight::NORMAL
        },
        stretch: fontdb::Stretch::Normal,
        style: if italic {
            fontdb::Style::Italic
        } else {
            fontdb::Style::Normal
        },
    })?;
    let face = cat.db.face(id)?;
    let path = source_path(&face.source)?;
    let &slot = cat.by_path_index.get(&(path, face.index as usize))?;
    cat.entries.get(slot).cloned()
}

fn resolve_generic(cat: &Catalog, alias: GenericAlias) -> Option<Entry> {
    match alias {
        GenericAlias::Monospace => query_fontdb(cat, &[fontdb::Family::Monospace], false, false)
            .or_else(|| {
                MONOSPACE_CANDIDATES
                    .iter()
                    .find_map(|c| lookup_exact(cat, c))
            })
            .or_else(|| {
                cat.entries
                    .iter()
                    .filter(|e| e.monospaced)
                    .min_by_key(|e| e.score(false, false))
                    .cloned()
            })
            .or_else(|| cat.entries.first().cloned()),
        GenericAlias::SansSerif => query_fontdb(cat, &[fontdb::Family::SansSerif], false, false)
            .or_else(|| SANS_CANDIDATES.iter().find_map(|c| lookup_exact(cat, c)))
            .or_else(|| cat.entries.first().cloned()),
        GenericAlias::Serif => query_fontdb(cat, &[fontdb::Family::Serif], false, false)
            .or_else(|| SERIF_CANDIDATES.iter().find_map(|c| lookup_exact(cat, c)))
            .or_else(|| cat.entries.first().cloned()),
        GenericAlias::Emoji => EMOJI_CANDIDATES
            .iter()
            .find_map(|c| lookup_exact(cat, c))
            .or_else(|| cat.entries.iter().find(|e| e.color).cloned()),
    }
}

/// Orders CJK fallback families from the active POSIX locale (`LC_ALL`, `LC_CTYPE`, `LANG`).
/// Defaults to Simplified Chinese (`SC`) first when unset or non-CJK, matching macOS/Windows.
fn locale_cjk_families(locale: Option<&str>) -> [&'static str; 5] {
    let tag = locale.unwrap_or_default().to_ascii_lowercase();
    let base = tag.split('.').next().unwrap_or(&tag);
    if base.starts_with("ja") {
        [
            "Noto Sans CJK JP",
            "Noto Sans CJK SC",
            "Noto Sans CJK TC",
            "Noto Sans CJK KR",
            "Noto Sans CJK HK",
        ]
    } else if base.starts_with("ko") {
        [
            "Noto Sans CJK KR",
            "Noto Sans CJK SC",
            "Noto Sans CJK JP",
            "Noto Sans CJK TC",
            "Noto Sans CJK HK",
        ]
    } else if base.starts_with("zh_hk") || base.starts_with("zh_mo") {
        [
            "Noto Sans CJK HK",
            "Noto Sans CJK TC",
            "Noto Sans CJK SC",
            "Noto Sans CJK JP",
            "Noto Sans CJK KR",
        ]
    } else if base.starts_with("zh_tw") {
        [
            "Noto Sans CJK TC",
            "Noto Sans CJK HK",
            "Noto Sans CJK SC",
            "Noto Sans CJK JP",
            "Noto Sans CJK KR",
        ]
    } else {
        [
            "Noto Sans CJK SC",
            "Noto Sans CJK TC",
            "Noto Sans CJK JP",
            "Noto Sans CJK KR",
            "Noto Sans CJK HK",
        ]
    }
}

fn active_locale() -> Option<String> {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
}

/// Discover an installed Linux face from its family, full name, PostScript name, or generic alias.
pub fn font_named(name: &str) -> Option<FontDescriptor> {
    static NAMED_CACHE: OnceLock<Mutex<HashMap<String, Option<FontDescriptor>>>> = OnceLock::new();
    let cache = NAMED_CACHE.get_or_init(Default::default);
    let key = name.trim().to_lowercase();
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return cached.clone();
    }
    let cat = catalog();
    let resolved = lookup_exact(cat, name)
        .or_else(|| query_fontdb(cat, &[fontdb::Family::Name(name.trim())], false, false))
        .or_else(|| classify_alias(name).and_then(|alias| resolve_generic(cat, alias)))
        .map(|entry| entry.face);
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, resolved.clone());
    resolved
}

/// Sorted family names for the font chooser, sharing the same catalog as rendering.
pub fn font_families() -> Vec<String> {
    catalog()
        .entries
        .iter()
        .flat_map(|entry| entry.families.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Discover the closest available weight and slope within the selected face's family.
pub fn font_style(face: &FontDescriptor, bold: bool, italic: bool) -> Option<FontDescriptor> {
    let cat = catalog();
    let file_faces = faces_in(&face.path);
    let base = file_faces
        .iter()
        .find(|entry| entry.face.postscript_name == face.postscript_name)
        .or_else(|| {
            cat.entries.iter().find(|entry| {
                entry.face.path == face.path && entry.face.postscript_name == face.postscript_name
            })
        })?;
    if !bold && !italic {
        return Some(base.face.clone());
    }
    cat.entries
        .iter()
        .filter(|entry| {
            entry
                .families
                .iter()
                .any(|family| base.families.contains(family))
        })
        .min_by_key(|entry| entry.score(bold, italic))
        .map(|entry| entry.face.clone())
        .or_else(|| {
            base.families
                .first()
                .and_then(|family| query_fontdb(cat, &[fontdb::Family::Name(family)], bold, italic))
                .map(|entry| entry.face)
        })
}

pub(super) fn fallback(primary: &str, text: &str) -> Option<FontDescriptor> {
    cluster_characters(text).next()?;
    let cat = catalog();
    let emoji = matches!(classify_alias(primary), Some(GenericAlias::Emoji))
        || primary.to_ascii_lowercase().contains("emoji");

    if emoji {
        for candidate in EMOJI_CANDIDATES {
            if let Some(entry) = lookup_exact(cat, candidate).filter(|e| e.covers(text)) {
                return Some(entry.face);
            }
        }
        if let Some(entry) = cat.entries.iter().find(|e| e.color && e.covers(text)) {
            return Some(entry.face.clone());
        }
    }

    let cjk = locale_cjk_families(active_locale().as_deref());
    let mut preferred: Vec<&str> = Vec::with_capacity(14);
    preferred.push(primary);
    preferred.extend_from_slice(&cjk);
    preferred.extend_from_slice(&[
        "Noto Sans",
        "DejaVu Sans",
        "DejaVu Sans Mono",
        "Noto Sans Symbols 2",
        "Noto Sans Symbols",
        "Noto Color Emoji",
        "Symbola",
    ]);

    for name in preferred {
        if let Some(entry) = lookup_exact(cat, name).filter(|e| e.covers(text)) {
            return Some(entry.face);
        }
    }

    cat.entries
        .iter()
        .find(|entry| !entry.italic && entry.covers(text))
        .or_else(|| cat.entries.iter().find(|entry| entry.covers(text)))
        .map(|entry| entry.face.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_and_cross_platform_font_aliases_classify_consistently() {
        for mono in ["monospace", "Menlo", "Monaco", "Consolas", "SF Mono"] {
            assert_eq!(
                classify_alias(mono),
                Some(GenericAlias::Monospace),
                "{mono}"
            );
        }
        for sans in [
            "system",
            "system-ui",
            "sans-serif",
            ".AppleSystemUIFont",
            ".SFNS-Regular",
            "Segoe UI",
        ] {
            assert_eq!(
                classify_alias(sans),
                Some(GenericAlias::SansSerif),
                "{sans}"
            );
        }
        for serif in ["serif", "Times", "Times New Roman"] {
            assert_eq!(classify_alias(serif), Some(GenericAlias::Serif), "{serif}");
        }
        for emoji in ["emoji", "AppleColorEmoji", "Segoe UI Emoji"] {
            assert_eq!(classify_alias(emoji), Some(GenericAlias::Emoji), "{emoji}");
        }
        assert_eq!(classify_alias("Custom Velocity Face"), None);
    }

    #[test]
    fn locale_orders_cjk_fallback_families_deterministically() {
        assert_eq!(locale_cjk_families(None)[0], "Noto Sans CJK SC");
        assert_eq!(
            locale_cjk_families(Some("en_US.UTF-8"))[0],
            "Noto Sans CJK SC"
        );
        assert_eq!(
            locale_cjk_families(Some("zh_CN.UTF-8"))[0],
            "Noto Sans CJK SC"
        );
        assert_eq!(
            locale_cjk_families(Some("zh_TW.UTF-8"))[0],
            "Noto Sans CJK TC"
        );
        assert_eq!(
            locale_cjk_families(Some("zh_HK.UTF-8"))[0],
            "Noto Sans CJK HK"
        );
        assert_eq!(
            locale_cjk_families(Some("ja_JP.UTF-8"))[0],
            "Noto Sans CJK JP"
        );
        assert_eq!(
            locale_cjk_families(Some("ko_KR.UTF-8"))[0],
            "Noto Sans CJK KR"
        );
    }

    #[test]
    fn system_font_paths_exclude_mutable_user_and_temp_locations() {
        assert!(is_system_font_path(Path::new(
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"
        )));
        assert!(is_system_font_path(Path::new(
            "/usr/local/share/fonts/Custom.otf"
        )));
        assert!(!is_system_font_path(Path::new(
            "/home/alice/.local/share/fonts/UserFont.ttf"
        )));
        assert!(!is_system_font_path(Path::new(
            "/tmp/replaceable-fixture.ttf"
        )));
    }

    #[test]
    fn linux_system_fonts_resolve_monospace_ui_styles_and_cjk_fallback() {
        let mono = font_named("monospace").expect("Linux monospace font");
        assert!(mono.path.is_file());
        assert_eq!(
            font_named("Menlo").map(|f| f.path),
            Some(mono.path.clone()),
            "Menlo alias resolves to the primary Linux monospace face"
        );
        let ui = font_named("system-ui").expect("Linux system-ui font");
        assert!(ui.path.is_file());
        assert!(!font_families().is_empty());

        if let Some(bold) = font_style(&mono, true, false) {
            assert!(bold.path.is_file());
        }
        if font_named("Noto Sans CJK SC").is_some() {
            let cjk = fallback(&mono.postscript_name, "你好").expect("CJK fallback");
            assert!(cjk.path.is_file());
        }
    }
}
