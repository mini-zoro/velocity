//! Application resource loading and shared UI-thread theme state.
use std::{cell::RefCell, collections::BTreeMap, path::Path, rc::Rc, sync::Arc};
use vel_config::{
    resources::{ResourceBytes, Resources},
    settings::Settings,
};
use vel_theme::{Appearance, FileIcons, Palette, Theme};
use vel_ui::theme::{SettingsGuard, ThemeUi};
type Compiled = (Arc<Theme>, Option<Arc<Theme>>);
type Sources = Vec<(String, String)>;
thread_local! { static DEFAULT:Rc<RefCell<ThemeUi>>=Rc::new(RefCell::new(ThemeUi::default())); }
pub fn default_ui() -> Rc<RefCell<ThemeUi>> {
    DEFAULT.with(Clone::clone)
}
/// Metadata for one compiled `.velocity-theme` unified theme.
#[derive(Debug, Clone)]
pub struct UnifiedMeta {
    pub display_name: String,
    pub appearance: Option<Appearance>,
    pub file_icons: Option<String>,
    pub scheme_json: String,
}

/// Synthesized theme sources and metadata produced from `.velocity-theme` resources.
#[derive(Debug, Default)]
pub struct UnifiedAssets {
    pub theme_sources: Sources,
    pub meta: BTreeMap<String, UnifiedMeta>,
    pub errors: BTreeMap<String, String>,
}

/// A compiled theme: theme name, dark appearance, color scheme and system accent.
type CompiledKey = (String, bool, String, Option<String>);
/// The applied choice: theme, dark appearance, color scheme, file icons and system accent.
type Selection = (String, bool, String, String, Option<String>);
#[derive(Debug)]
pub struct Themes {
    pub ui: Rc<RefCell<ThemeUi>>,
    sources: Sources,
    compiled: BTreeMap<CompiledKey, Result<Compiled, String>>,
    unconditional: Option<Sources>,
    guards: Vec<SettingsGuard>,
    palettes: BTreeMap<String, Palette>,
    paired_schemes: BTreeMap<String, String>,
    unified_file_icons: BTreeMap<String, String>,
    unified_errors: BTreeMap<String, String>,
    mappings: Vec<(String, FileIcons)>,
    icon_paths: BTreeMap<String, String>,
    pub icons: FileIcons,
    selected: Option<Selection>,
    /// The appearance the first window will report, used for its initial selection.
    initial_dark: bool,
}
/// Send-only resource preparation, including compiled appearance variants and decoded PNGs.
#[derive(Debug)]
pub struct Prepared {
    ui: vel_ui::theme::PreparedUi,
    sources: Sources,
    compiled: BTreeMap<CompiledKey, Result<Compiled, String>>,
    unconditional: Option<Sources>,
    guards: Vec<SettingsGuard>,
    palettes: BTreeMap<String, Palette>,
    paired_schemes: BTreeMap<String, String>,
    unified_file_icons: BTreeMap<String, String>,
    unified_errors: BTreeMap<String, String>,
    mappings: Vec<(String, FileIcons)>,
    icon_paths: BTreeMap<String, String>,
    icons: FileIcons,
    selected: Option<Selection>,
    initial_dark: bool,
    images: BTreeMap<String, ResourceBytes>,
}
impl Themes {
    pub fn prepare(
        resources: &Resources,
        schemes: &BTreeMap<String, Arc<vel_color_scheme::ColorScheme>>,
        unified: &UnifiedAssets,
        settings: &Settings,
        first_window: bool,
        messages: &mut Vec<String>,
    ) -> Prepared {
        let mut themes = Self::load(resources, schemes, unified, messages);
        // Changing an installed theme via preferences creates another worker configuration.
        // For the first interactive window with the automatic theme, only the system's
        // current appearance is compiled; the window reports the same appearance in
        // on_start, and the other variant compiles when the appearance changes or a
        // picker asks for it (compile_choice caches it). The query runs here on the
        // worker before the accent wait so it overlaps the main thread's AppKit start-up.
        // Other configurations may choose either appearance before a window exists, so
        // they keep compiling both variants as before.
        let system_dark = first_window
            .then(vel_platform::system_dark_appearance)
            .flatten();
        let only = (settings.string("theme", "auto") == "auto")
            .then_some(system_dark)
            .flatten();
        // A first-window configuration loaded beside AppKit start-up compiles its theme
        // for the accent the main thread is reading meanwhile.
        crate::field_chrome::wait_for_system_accent();
        let variants: &[bool] = match only {
            Some(true) => &[true],
            Some(false) => &[false],
            None => &[false, true],
        };
        for &dark in variants {
            if let Err(error) = themes.select(settings, dark) {
                messages.push(error);
            }
        }
        let images = [".png", ".jpg", ".jpeg", ".gif"]
            .into_iter()
            .flat_map(|suffix| resources.matching(suffix))
            .map(|r| (r.path.clone(), r.bytes.clone()))
            .collect();
        let ui = Rc::try_unwrap(themes.ui)
            .expect("worker theme has a single owner")
            .into_inner()
            .into_prepared();
        Prepared {
            ui,
            sources: themes.sources,
            compiled: themes.compiled,
            unconditional: themes.unconditional,
            guards: themes.guards,
            palettes: themes.palettes,
            paired_schemes: themes.paired_schemes,
            unified_file_icons: themes.unified_file_icons,
            unified_errors: themes.unified_errors,
            mappings: themes.mappings,
            icon_paths: themes.icon_paths,
            icons: themes.icons,
            selected: themes.selected,
            initial_dark: system_dark.unwrap_or(true),
            images,
        }
    }
    pub fn publish(prepared: Prepared) -> Self {
        let ui = ThemeUi::from_prepared(prepared.ui);
        ui.metrics.set_image_resources(prepared.images);
        Self {
            ui: Rc::new(RefCell::new(ui)),
            sources: prepared.sources,
            compiled: prepared.compiled,
            unconditional: prepared.unconditional,
            guards: prepared.guards,
            palettes: prepared.palettes,
            paired_schemes: prepared.paired_schemes,
            unified_file_icons: prepared.unified_file_icons,
            unified_errors: prepared.unified_errors,
            mappings: prepared.mappings,
            icon_paths: prepared.icon_paths,
            icons: prepared.icons,
            selected: prepared.selected,
            initial_dark: prepared.initial_dark,
        }
    }
    /// The system appearance the prepared theme was compiled for, used until the
    /// window reports its effective appearance in `on_start`.
    pub fn initial_dark(&self) -> bool {
        self.initial_dark
    }
    /// Applies newly prepared configuration to this instance, keeping the shared
    /// `ThemeUi` handle and its metrics. Editors that cloned the handle observe the new
    /// theme, and the previous theme's decoded textures are released.
    pub fn republish(&mut self, prepared: Prepared) {
        self.ui.borrow_mut().adopt_prepared(prepared.ui);
        self.ui
            .borrow()
            .metrics
            .set_image_resources(prepared.images);
        self.sources = prepared.sources;
        self.compiled = prepared.compiled;
        self.unconditional = prepared.unconditional;
        self.guards = prepared.guards;
        self.palettes = prepared.palettes;
        self.paired_schemes = prepared.paired_schemes;
        self.unified_file_icons = prepared.unified_file_icons;
        self.unified_errors = prepared.unified_errors;
        self.mappings = prepared.mappings;
        self.icon_paths = prepared.icon_paths;
        self.icons = prepared.icons;
        self.selected = prepared.selected;
        self.initial_dark = prepared.initial_dark;
    }
    pub fn load(
        resources: &Resources,
        schemes: &BTreeMap<String, Arc<vel_color_scheme::ColorScheme>>,
        unified: &UnifiedAssets,
        messages: &mut Vec<String>,
    ) -> Self {
        let mut sources = resources
            .matching(".sublime-theme")
            .into_iter()
            .filter_map(|r| match r.text() {
                Ok(text) => Some((r.path.clone(), text.to_owned())),
                Err(e) => {
                    messages.push(e);
                    None
                }
            })
            .collect::<Vec<_>>();
        sources.extend(unified.theme_sources.iter().cloned());
        let paired_schemes = build_paired_schemes(&sources, schemes, unified);
        let unified_file_icons = unified
            .meta
            .iter()
            .filter_map(|(name, meta)| {
                meta.file_icons
                    .as_ref()
                    .map(|icons| (name.clone(), icons.clone()))
            })
            .collect();
        let unified_errors = unified.errors.clone();
        let mut mappings = Vec::new();
        let (unconditional, guards) = settings_free_sources(&sources);
        for mapping in resources.matching(".sublime-file-icons") {
            match mapping
                .text()
                .map_err(vel_theme::Error::Format)
                .and_then(FileIcons::parse)
            {
                Ok(icons) => mappings.push((mapping.path.clone(), icons)),
                Err(e) => messages.push(e.to_string()),
            }
        }
        let mut icon_paths = BTreeMap::new();
        for r in resources.matching(".png") {
            let relative = r.path.trim_start_matches("Packages/");
            let relative = relative
                .replace("@2x.png", ".png")
                .replace("@3x.png", ".png");
            icon_paths.insert(relative.trim_end_matches(".png").into(), relative.clone());
            if let Some(name) = relative.rsplit('/').next() {
                icon_paths.insert(name.trim_end_matches(".png").into(), relative.clone());
            }
        }
        let mut ui = ThemeUi::default();
        let mut keys = Vec::new();
        let mut literal_settings = true;
        for (_, source) in &sources {
            if let Ok(doc) = vel_config::json::Document::parse(source) {
                let rules = doc
                    .value
                    .as_array()
                    .or_else(|| doc.value.get("rules").and_then(serde_json::Value::as_array));
                for rule in rules.into_iter().flatten() {
                    if let Some(values) = rule.get("settings") {
                        if !values.is_array() && !values.is_object() {
                            literal_settings = false;
                        }
                        if let Some(array) = values.as_array() {
                            literal_settings &= array
                                .iter()
                                .all(|v| v.as_str().is_some_and(|s| !s.contains("var(")));
                            keys.extend(
                                array
                                    .iter()
                                    .filter_map(serde_json::Value::as_str)
                                    .map(|s| s.trim_start_matches('!').to_owned()),
                            );
                        }
                        if let Some(object) = values.as_object() {
                            keys.extend(object.keys().cloned());
                        }
                    }
                }
            }
        }
        if literal_settings {
            ui.set_setting_keys(keys);
        }
        let mut palettes: BTreeMap<String, Palette> = schemes
            .iter()
            .map(|(name, scheme)| (name.clone(), Palette::from_scheme(scheme)))
            .collect();
        for (name, palette) in &mut palettes {
            let mut vars = palette.variables.clone();
            let mut explicit = BTreeMap::new();
            for resource in resources
                .matching(".sublime-color-scheme")
                .into_iter()
                .filter(|r| r.path.rsplit('/').next() == Some(name.as_str()))
            {
                if let Ok(source) = resource.text().and_then(vel_config::json::Document::parse)
                    && let Some(variables) = source
                        .value
                        .get("variables")
                        .and_then(serde_json::Value::as_object)
                {
                    for (key, value) in variables {
                        if let Some(value) = value.as_str() {
                            vars.insert(key.clone(), value.into());
                            explicit.insert(key.clone(), value.to_owned());
                        }
                    }
                }
            }
            if let Some(meta) = unified.meta.get(name)
                && let Ok(source) = vel_config::json::Document::parse(&meta.scheme_json)
                && let Some(variables) = source
                    .value
                    .get("variables")
                    .and_then(serde_json::Value::as_object)
            {
                for (key, value) in variables {
                    if let Some(value) = value.as_str() {
                        vars.insert(key.clone(), value.into());
                        explicit.insert(key.clone(), value.to_owned());
                    }
                }
            }
            for key in palette.variables.keys().cloned().collect::<Vec<_>>() {
                if let Some(value) = explicit
                    .get(&key)
                    .or_else(|| explicit.get(key.trim_start_matches("--")))
                    && let Ok(color) = vel_theme::Color::parse(value, &vars)
                {
                    palette.set(&key, color);
                }
            }
            for (key, value) in explicit.into_iter().filter(|(k, _)| k.starts_with("--")) {
                if let Ok(color) = vel_theme::Color::parse(&value, &vars) {
                    palette.set(&key, color);
                } else {
                    palette.variables.insert(key, value);
                }
            }
        }
        Self {
            ui: Rc::new(RefCell::new(ui)),
            sources,
            unconditional,
            guards,
            compiled: BTreeMap::new(),
            palettes,
            paired_schemes,
            unified_file_icons,
            unified_errors,
            mappings,
            icon_paths,
            icons: FileIcons::default(),
            selected: None,
            initial_dark: true,
        }
    }
    /// Resolves the active theme filename from settings and appearance.
    pub fn resolved_theme(settings: &Settings, dark: bool) -> &str {
        let request = settings.string("theme", "auto");
        if request == "auto" {
            settings.string(
                if dark { "dark_theme" } else { "light_theme" },
                if dark {
                    "Velocity.sublime-theme"
                } else {
                    "Velocity Light.sublime-theme"
                },
            )
        } else {
            request
        }
    }
    /// Returns the color scheme paired with a theme filename, if any.
    pub fn paired_scheme(&self, theme_name: &str) -> Option<&str> {
        let key = theme_name.rsplit('/').next().unwrap_or(theme_name);
        self.paired_schemes.get(key).map(String::as_str)
    }
    /// Resolves the effective editor color scheme for the active unified theme,
    /// honoring explicit JSON `color_scheme` / `dark_color_scheme` / `light_color_scheme` overrides.
    pub fn resolved_scheme(&self, settings: &Settings, dark: bool) -> String {
        let explicit = settings.string("color_scheme", "auto");
        if explicit != "auto" && !explicit.is_empty() {
            return explicit.to_owned();
        }
        let mode_key = if dark {
            "dark_color_scheme"
        } else {
            "light_color_scheme"
        };
        let mode_scheme = settings.string(mode_key, "auto");
        if mode_scheme != "auto" && !mode_scheme.is_empty() {
            return mode_scheme.to_owned();
        }
        let active_theme = Self::resolved_theme(settings, dark);
        if let Some(paired) = self.paired_scheme(active_theme) {
            return paired.to_owned();
        }
        if dark {
            "Velocity Dark.sublime-color-scheme".into()
        } else {
            "Velocity Light.sublime-color-scheme".into()
        }
    }
    pub fn select(&mut self, settings: &Settings, dark: bool) -> Result<(), String> {
        let name = Self::resolved_theme(settings, dark);
        let scheme = self.resolved_scheme(settings, dark);
        let scheme = scheme.as_str();
        let global_icons = settings.string("file_icon_theme", "Velocity.sublime-file-icons");
        let accent = crate::field_chrome::system_accent_hex();
        if self
            .selected
            .as_ref()
            .is_some_and(|(old, appearance, old_scheme, icons, old_accent)| {
                old == name
                    && *appearance == dark
                    && old_scheme == scheme
                    && icons == global_icons
                    && *old_accent == accent
            })
        {
            return Ok(());
        }
        let key = (name.to_owned(), dark, scheme.to_owned());
        let palette = self
            .palettes
            .get(scheme.rsplit('/').next().unwrap_or(scheme))
            .or_else(|| {
                self.palettes.get(if dark {
                    "Velocity Dark.sublime-color-scheme"
                } else {
                    "Velocity Light.sublime-color-scheme"
                })
            })
            .cloned()
            .unwrap_or_default();
        let mut icons = FileIcons::default();
        let stem = name
            .trim_end_matches(".velocity-theme")
            .trim_end_matches(".sublime-theme");
        let theme_icons = format!("{stem}.sublime-file-icons");
        let explicit_icons = self.unified_file_icons.get(name).map(String::as_str);
        for wanted in [
            Some(global_icons),
            Some(theme_icons.as_str()),
            explicit_icons,
        ]
        .into_iter()
        .flatten()
        {
            for (path, mapping) in &self.mappings {
                if path == wanted || path.rsplit('/').next() == Some(wanted) {
                    icons.merge(mapping);
                }
            }
        }
        self.icons = icons;
        let compiled = self.compile_choice(name, dark, scheme, &palette);
        let error = compiled.as_ref().err().cloned();
        let theme = compiled.unwrap_or_else(|_| {
            (
                Arc::new(Theme::velocity(
                    if dark {
                        Appearance::Dark
                    } else {
                        Appearance::Light
                    },
                    &palette,
                )),
                None,
            )
        });
        let mut ui = self.ui.borrow_mut();
        ui.replace(theme.0, palette);
        if let Some(unconditional) = theme.1 {
            ui.set_unconditional(unconditional, self.guards.clone());
        }
        self.selected = Some((key.0, key.1, key.2, global_icons.into(), accent));
        error.map_or(Ok(()), Err)
    }
    /// Validates a picker entry without changing the selected UI theme.
    /// The appearance a theme was authored for, compiled with a standard scheme palette.
    /// Themes whose window foreground is unknown return `None`.
    pub(crate) fn appearance(&mut self, name: &str, settings: &Settings) -> Option<Appearance> {
        let scheme = self
            .paired_scheme(name)
            .map(str::to_owned)
            .unwrap_or_else(|| self.resolved_scheme(settings, true));
        let palette = self
            .palettes
            .get(scheme.rsplit('/').next().unwrap_or(&scheme))
            .cloned()
            .unwrap_or_default();
        self.compile_choice(name, true, &scheme, &palette)
            .ok()
            .and_then(|(theme, _)| theme.appearance())
    }
    pub(crate) fn validate_choice(
        &mut self,
        name: &str,
        settings: &Settings,
        dark: bool,
    ) -> Result<(), String> {
        if name == "auto" {
            return Ok(());
        }
        if let Some(error) = self.unified_errors.get(name) {
            return Err(error.clone());
        }
        let scheme = self
            .paired_scheme(name)
            .map(str::to_owned)
            .unwrap_or_else(|| self.resolved_scheme(settings, dark));
        let palette = self
            .palettes
            .get(scheme.rsplit('/').next().unwrap_or(&scheme))
            .cloned()
            .unwrap_or_default();
        self.compile_choice(name, dark, &scheme, &palette)
            .map(|_| ())
    }
    fn compile_choice(
        &mut self,
        name: &str,
        dark: bool,
        scheme: &str,
        palette: &Palette,
    ) -> Result<Compiled, String> {
        let accent = crate::field_chrome::system_accent_hex();
        let key = (name.to_owned(), dark, scheme.to_owned(), accent.clone());
        if let Some(compiled) = self.compiled.get(&key) {
            return compiled.clone();
        }
        // The bundled themes take selection and focus fills from the `focus` variable; with a
        // system accent, a fragment after the Velocity package (and before User) sets it.
        // Themes that do not extend Velocity's never read the variable.
        let fragment = accent.as_deref().map(accent_fragment);
        let resources = self
            .sources
            .iter()
            .map(|(path, contents)| vel_theme::Resource { path, contents })
            .chain(fragment.iter().flat_map(|contents| {
                ACCENT_FRAGMENTS
                    .iter()
                    .map(move |path| vel_theme::Resource { path, contents })
            }))
            .collect::<Vec<_>>();
        let compiled = vel_theme::load_resources(&resources, name, palette)
            .map(|full| {
                let unconditional = self.unconditional.as_ref().and_then(|sources| {
                    let resources = sources
                        .iter()
                        .map(|(path, contents)| vel_theme::Resource { path, contents })
                        .collect::<Vec<_>>();
                    vel_theme::load_resources(&resources, name, palette)
                        .ok()
                        .map(Arc::new)
                });
                (Arc::new(full), unconditional)
            })
            .map_err(|error| error.to_string());
        self.compiled.insert(key, compiled.clone());
        compiled
    }
    pub fn file_icon(&self, path: &Path) -> Option<&str> {
        self.icons
            .resolve(path)
            .and_then(|icon| {
                self.icon_paths.get(
                    icon.trim_start_matches("Packages/")
                        .trim_end_matches(".png"),
                )
            })
            .map(String::as_str)
            .or(Some("Theme - Velocity/file.png"))
    }
}
/// Builds the theme-filename -> color-scheme-filename pairing table for unified themes
/// and matching `.sublime-theme` + `.sublime-color-scheme` pairs.
fn build_paired_schemes(
    sources: &[(String, String)],
    schemes: &BTreeMap<String, Arc<vel_color_scheme::ColorScheme>>,
    unified: &UnifiedAssets,
) -> BTreeMap<String, String> {
    let mut pairs = BTreeMap::new();
    pairs.insert(
        "Velocity.sublime-theme".into(),
        "Velocity Dark.sublime-color-scheme".into(),
    );
    pairs.insert(
        "Velocity Light.sublime-theme".into(),
        "Velocity Light.sublime-color-scheme".into(),
    );
    for (path, source) in sources {
        let name = path.rsplit('/').next().unwrap_or(path);
        if !name.ends_with(".sublime-theme") {
            continue;
        }
        if let Ok(doc) = vel_config::json::Document::parse(source)
            && let Some(explicit) = doc
                .value
                .get("color_scheme")
                .and_then(serde_json::Value::as_str)
            && !explicit.is_empty()
        {
            pairs.insert(name.to_owned(), explicit.to_owned());
            continue;
        }
        if pairs.contains_key(name) {
            continue;
        }
        let stem = name.trim_end_matches(".sublime-theme");
        for ext in [".sublime-color-scheme", ".tmTheme"] {
            let candidate = format!("{stem}{ext}");
            if schemes.contains_key(&candidate) {
                pairs.insert(name.to_owned(), candidate);
                break;
            }
        }
    }
    for name in unified.meta.keys() {
        pairs.insert(name.clone(), name.clone());
    }
    pairs
}

/// The theme fragment that sets Velocity's `focus` variable to a system accent.
fn accent_fragment(hex: &str) -> String {
    format!("{{\"variables\": {{\"focus\": \"{hex}\"}}}}")
}
/// Synthetic fragments carrying the system accent, merged into the bundled themes by name.
const ACCENT_FRAGMENTS: [&str; 2] = [
    "Packages/Velocity System Accent/Velocity.sublime-theme",
    "Packages/Velocity System Accent/Velocity Light.sublime-theme",
];
fn settings_free_sources(sources: &[(String, String)]) -> (Option<Sources>, Vec<SettingsGuard>) {
    let mut guards = Vec::new();
    let mut filtered = Vec::new();
    for (path, source) in sources {
        let Ok(mut doc) = vel_config::json::Document::parse(source) else {
            return (None, Vec::new());
        };
        let rules = if doc.value.is_array() {
            doc.value.as_array_mut()
        } else {
            doc.value
                .get_mut("rules")
                .and_then(serde_json::Value::as_array_mut)
        };
        if let Some(rules) = rules {
            for rule in rules.iter().filter(|r| r.get("settings").is_some()) {
                let Some(guard) = SettingsGuard::from_rule(rule) else {
                    return (None, Vec::new());
                };
                if !guards.contains(&guard) {
                    guards.push(guard);
                }
            }
            rules.retain(|r| r.get("settings").is_none());
        }
        filtered.push((path.clone(), doc.value.to_string()));
    }
    (Some(filtered), guards)
}
/// Inserts only original, redistributable Velocity resources; installed packages/User load later.
pub fn bundled(resources: &mut Resources) {
    let origin = std::path::PathBuf::from("<embedded>");
    for &(name, bytes) in BUNDLED.iter().chain(PALETTE_MASKS) {
        resources.insert_embedded(
            &format!("Packages/Theme - Velocity/{name}"),
            bytes,
            origin.clone(),
        );
    }
    for &(name, bytes) in KESSOKU_BAND_THEMES.iter().chain(KESSOKU_BAND_TEXTURES) {
        resources.insert_embedded(
            &format!("Packages/Theme - Kessoku Band/{name}"),
            bytes,
            origin.clone(),
        );
    }
}

macro_rules! kessoku_textures {
    ($($id:literal),+ $(,)?) => {
        &[$(
            (concat!($id, ".png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, ".png"))),
            (concat!($id, "@2x.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, "@2x.png"))),
            (concat!($id, "@3x.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, "@3x.png"))),
            (concat!($id, "-bg.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, "-bg.png"))),
            (concat!($id, "-bg@2x.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, "-bg@2x.png"))),
            (concat!($id, "-bg@3x.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, "-bg@3x.png"))),
            (concat!($id, "-dot.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, "-dot.png"))),
            (concat!($id, "-dot@2x.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, "-dot@2x.png"))),
            (concat!($id, "-dot@3x.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Kessoku Band/", $id, "-dot@3x.png"))),
        )+]
    };
}

const KESSOKU_BAND_THEMES: &[(&str, &[u8])] = &[
    (
        "Kessoku - Bocchi Pink.velocity-theme",
        include_bytes!(
            "../resources/Packages/Theme - Kessoku Band/Kessoku - Bocchi Pink.velocity-theme"
        ),
    ),
    (
        "Kessoku - Kita Red.velocity-theme",
        include_bytes!(
            "../resources/Packages/Theme - Kessoku Band/Kessoku - Kita Red.velocity-theme"
        ),
    ),
    (
        "Kessoku - Nijika Gold.velocity-theme",
        include_bytes!(
            "../resources/Packages/Theme - Kessoku Band/Kessoku - Nijika Gold.velocity-theme"
        ),
    ),
    (
        "Kessoku - Ryo Blue.velocity-theme",
        include_bytes!(
            "../resources/Packages/Theme - Kessoku Band/Kessoku - Ryo Blue.velocity-theme"
        ),
    ),
];

const KESSOKU_BAND_TEXTURES: &[(&str, &[u8])] =
    kessoku_textures!["bocchi", "kita", "nijika", "ryo"];

macro_rules! palette_masks {
    ($($id:literal),+ $(,)?) => {
        &[$(
            (concat!("palette-", $id, ".png"),
                include_bytes!(concat!("../resources/Packages/Theme - Velocity/palette-", $id, ".png"))),
            (concat!("palette-", $id, "@2x.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Velocity/palette-", $id, "@2x.png"))),
            (concat!("palette-", $id, "@3x.png"),
                include_bytes!(concat!("../resources/Packages/Theme - Velocity/palette-", $id, "@3x.png"))),
        )+]
    };
}
const PALETTE_MASKS: &[(&str, &[u8])] = palette_masks![
    "file",
    "edit",
    "view",
    "selection",
    "goto",
    "find",
    "project",
    "build",
    "package",
    "settings",
    "syntax",
    "snippet",
    "bookmarks",
    "neutral",
    "keys",
    "appearance",
];

const BUNDLED: &[(&str, &[u8])] = &[
    (
        "Velocity.sublime-theme",
        include_bytes!("../resources/Packages/Theme - Velocity/Velocity.sublime-theme"),
    ),
    (
        "Velocity Light.sublime-theme",
        include_bytes!("../resources/Packages/Theme - Velocity/Velocity Light.sublime-theme"),
    ),
    (
        "Velocity.sublime-file-icons",
        include_bytes!("../resources/Packages/Theme - Velocity/Velocity.sublime-file-icons"),
    ),
    (
        "branch.png",
        include_bytes!("../resources/Packages/Theme - Velocity/branch.png"),
    ),
    (
        "branch@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/branch@2x.png"),
    ),
    (
        "branch@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/branch@3x.png"),
    ),
    (
        "buffer.png",
        include_bytes!("../resources/Packages/Theme - Velocity/buffer.png"),
    ),
    (
        "buffer@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/buffer@2x.png"),
    ),
    (
        "buffer@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/buffer@3x.png"),
    ),
    (
        "case.png",
        include_bytes!("../resources/Packages/Theme - Velocity/case.png"),
    ),
    (
        "case@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/case@2x.png"),
    ),
    (
        "case@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/case@3x.png"),
    ),
    (
        "chevron-down.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron-down.png"),
    ),
    (
        "chevron-down@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron-down@2x.png"),
    ),
    (
        "chevron-down@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron-down@3x.png"),
    ),
    (
        "chevron-left.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron-left.png"),
    ),
    (
        "chevron-left@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron-left@2x.png"),
    ),
    (
        "chevron-left@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron-left@3x.png"),
    ),
    (
        "chevron.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron.png"),
    ),
    (
        "chevron@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron@2x.png"),
    ),
    (
        "chevron@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/chevron@3x.png"),
    ),
    (
        "check.png",
        include_bytes!("../resources/Packages/Theme - Velocity/check.png"),
    ),
    (
        "check@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/check@2x.png"),
    ),
    (
        "check@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/check@3x.png"),
    ),
    (
        "close.png",
        include_bytes!("../resources/Packages/Theme - Velocity/close.png"),
    ),
    (
        "close@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/close@2x.png"),
    ),
    (
        "close@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/close@3x.png"),
    ),
    (
        "context.png",
        include_bytes!("../resources/Packages/Theme - Velocity/context.png"),
    ),
    (
        "context@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/context@2x.png"),
    ),
    (
        "context@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/context@3x.png"),
    ),
    (
        "dot.png",
        include_bytes!("../resources/Packages/Theme - Velocity/dot.png"),
    ),
    (
        "dot@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/dot@2x.png"),
    ),
    (
        "dot@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/dot@3x.png"),
    ),
    (
        "file.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file.png"),
    ),
    (
        "file@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file@2x.png"),
    ),
    (
        "file@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file@3x.png"),
    ),
    (
        "edge-bottom.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-bottom.png"),
    ),
    (
        "edge-bottom@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-bottom@2x.png"),
    ),
    (
        "edge-bottom@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-bottom@3x.png"),
    ),
    (
        "edge-right.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-right.png"),
    ),
    (
        "edge-right@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-right@2x.png"),
    ),
    (
        "edge-right@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-right@3x.png"),
    ),
    (
        "edge-top.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-top.png"),
    ),
    (
        "edge-top@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-top@2x.png"),
    ),
    (
        "edge-top@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/edge-top@3x.png"),
    ),
    (
        "file-code.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-code.png"),
    ),
    (
        "file-code@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-code@2x.png"),
    ),
    (
        "file-code@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-code@3x.png"),
    ),
    (
        "file-config.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-config.png"),
    ),
    (
        "file-config@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-config@2x.png"),
    ),
    (
        "file-config@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-config@3x.png"),
    ),
    (
        "file-image.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-image.png"),
    ),
    (
        "file-image@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-image@2x.png"),
    ),
    (
        "file-image@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-image@3x.png"),
    ),
    (
        "file-text.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-text.png"),
    ),
    (
        "file-text@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-text@2x.png"),
    ),
    (
        "file-text@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/file-text@3x.png"),
    ),
    (
        "folder.png",
        include_bytes!("../resources/Packages/Theme - Velocity/folder.png"),
    ),
    (
        "folder@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/folder@2x.png"),
    ),
    (
        "folder@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/folder@3x.png"),
    ),
    (
        "gitignore.png",
        include_bytes!("../resources/Packages/Theme - Velocity/gitignore.png"),
    ),
    (
        "gitignore@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/gitignore@2x.png"),
    ),
    (
        "gitignore@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/gitignore@3x.png"),
    ),
    (
        "highlight.png",
        include_bytes!("../resources/Packages/Theme - Velocity/highlight.png"),
    ),
    (
        "highlight@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/highlight@2x.png"),
    ),
    (
        "highlight@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/highlight@3x.png"),
    ),
    (
        "plus.png",
        include_bytes!("../resources/Packages/Theme - Velocity/plus.png"),
    ),
    (
        "plus@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/plus@2x.png"),
    ),
    (
        "plus@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/plus@3x.png"),
    ),
    (
        "preserve-case.png",
        include_bytes!("../resources/Packages/Theme - Velocity/preserve-case.png"),
    ),
    (
        "preserve-case@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/preserve-case@2x.png"),
    ),
    (
        "preserve-case@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/preserve-case@3x.png"),
    ),
    (
        "regex.png",
        include_bytes!("../resources/Packages/Theme - Velocity/regex.png"),
    ),
    (
        "regex@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/regex@2x.png"),
    ),
    (
        "regex@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/regex@3x.png"),
    ),
    (
        "selection.png",
        include_bytes!("../resources/Packages/Theme - Velocity/selection.png"),
    ),
    (
        "selection@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/selection@2x.png"),
    ),
    (
        "selection@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/selection@3x.png"),
    ),
    (
        "sidebar-right.png",
        include_bytes!("../resources/Packages/Theme - Velocity/sidebar-right.png"),
    ),
    (
        "sidebar-right@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/sidebar-right@2x.png"),
    ),
    (
        "sidebar-right@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/sidebar-right@3x.png"),
    ),
    (
        "sidebar.png",
        include_bytes!("../resources/Packages/Theme - Velocity/sidebar.png"),
    ),
    (
        "sidebar@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/sidebar@2x.png"),
    ),
    (
        "sidebar@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/sidebar@3x.png"),
    ),
    (
        "whole-word.png",
        include_bytes!("../resources/Packages/Theme - Velocity/whole-word.png"),
    ),
    (
        "whole-word@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/whole-word@2x.png"),
    ),
    (
        "whole-word@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/whole-word@3x.png"),
    ),
    (
        "tab-divider.png",
        include_bytes!("../resources/Packages/Theme - Velocity/tab-divider.png"),
    ),
    (
        "tab-divider@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/tab-divider@2x.png"),
    ),
    (
        "tab-divider@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/tab-divider@3x.png"),
    ),
    (
        "tab-indicator.png",
        include_bytes!("../resources/Packages/Theme - Velocity/tab-indicator.png"),
    ),
    (
        "tab-indicator@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/tab-indicator@2x.png"),
    ),
    (
        "tab-indicator@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/tab-indicator@3x.png"),
    ),
    (
        "updown.png",
        include_bytes!("../resources/Packages/Theme - Velocity/updown.png"),
    ),
    (
        "updown@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/updown@2x.png"),
    ),
    (
        "updown@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/updown@3x.png"),
    ),
    (
        "wrap.png",
        include_bytes!("../resources/Packages/Theme - Velocity/wrap.png"),
    ),
    (
        "wrap@2x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/wrap@2x.png"),
    ),
    (
        "wrap@3x.png",
        include_bytes!("../resources/Packages/Theme - Velocity/wrap@3x.png"),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The system accent reaches Velocity's selection fills through its `focus` variable; a
    /// theme that does not extend Velocity's never reads it and renders the same.
    #[test]
    fn system_accent_fragment_drives_velocity_focus_and_leaves_other_themes_alone() {
        use vel_theme::{Element, ElementPath};
        let mut sources: Vec<(String, String)> = BUNDLED
            .iter()
            .filter(|(name, _)| name.ends_with(".sublime-theme"))
            .map(|(name, bytes)| {
                (
                    format!("Packages/Theme - Velocity/{name}"),
                    String::from_utf8(bytes.to_vec()).unwrap(),
                )
            })
            .collect();
        sources.push((
            "Packages/Other/Other.sublime-theme".into(),
            r##"{"rules":[{"class":"quick_panel_row","attributes":["selected"],"layer0.tint":"#123456","layer0.opacity":1.0,"radius":2}]}"##.into(),
        ));
        let fragment = accent_fragment("#ff2d55");
        let palette = Palette::default();
        let fill = |name: &str, accent: bool| {
            let resources =
                sources
                    .iter()
                    .map(|(path, contents)| vel_theme::Resource { path, contents })
                    .chain(ACCENT_FRAGMENTS.iter().filter(|_| accent).map(|path| {
                        vel_theme::Resource {
                            path,
                            contents: &fragment,
                        }
                    }))
                    .collect::<Vec<_>>();
            let theme = vel_theme::load_resources(&resources, name, &palette).unwrap();
            let mut ui = ThemeUi::new(Arc::new(theme), palette.clone());
            let style = ui.style(
                1,
                &ElementPath(&[
                    Element::new("quick_panel", &[]),
                    Element::new("quick_panel_row", &["selected"]),
                ]),
                &Settings::default(),
            );
            let mut layer = vel_render::scene::Layer::default();
            let row = vel_platform::Rect {
                x: 0.,
                y: 0.,
                width: 200.,
                height: 24.,
            };
            ui.surface(&mut layer, &style, row, row);
            layer
                .surfaces
                .iter()
                .find_map(|surface| match surface {
                    vel_render::scene::Surface::Fill(fill) => Some((fill.color, fill.rect)),
                    _ => None,
                })
                .expect("selected row fill")
        };
        for name in ["Velocity.sublime-theme", "Velocity Light.sublime-theme"] {
            let (with, pill) = fill(name, true);
            assert_eq!(
                with[..3],
                [1., 0x2d as f32 / 255., 0x55 as f32 / 255.],
                "{name}"
            );
            assert!(with[3] < 1., "{name}: a translucent accent tint");
            assert!(pill.x > 0. && pill.width < 200., "{name}: an inset pill");
            assert_ne!(fill(name, false).0[..3], with[..3], "{name}");
        }
        assert_eq!(
            fill("Other.sublime-theme", true),
            fill("Other.sublime-theme", false)
        );
        assert_eq!(
            fill("Other.sublime-theme", true).0,
            [
                0x12 as f32 / 255.,
                0x34 as f32 / 255.,
                0x56 as f32 / 255.,
                1.
            ]
        );
    }

    /// Every texture the bundled themes and file icons name is embedded at 1x, 2x and 3x
    /// (a missing `tab-indicator-rounded.png` once dropped the rounded tab's accent line).
    /// The angled/square strip still uses `tab-indicator`; rounded card tabs use no texture.
    #[test]
    fn every_texture_named_by_a_bundled_theme_is_bundled_at_every_density() {
        let names: std::collections::BTreeSet<_> = BUNDLED
            .iter()
            .chain(PALETTE_MASKS)
            .map(|(name, _)| *name)
            .collect();
        let mut referenced = std::collections::BTreeSet::new();
        for (name, bytes) in BUNDLED {
            if name.ends_with(".png") {
                continue;
            }
            let text = std::str::from_utf8(bytes).unwrap();
            for piece in text.split("Theme - Velocity/").skip(1) {
                // Themes name the file; file icons name it without the extension.
                let texture = piece.split('"').next().unwrap();
                referenced.insert(texture.strip_suffix(".png").unwrap_or(texture));
            }
        }
        assert!(referenced.contains("tab-indicator") && referenced.contains("tab-divider"));
        assert!(!referenced.contains("tab-indicator-rounded"));
        assert!(referenced.contains("file-code"));
        for stem in referenced {
            for variant in [
                format!("{stem}.png"),
                format!("{stem}@2x.png"),
                format!("{stem}@3x.png"),
            ] {
                assert!(names.contains(variant.as_str()), "{variant} is not bundled");
            }
        }
        let kessoku_names: std::collections::BTreeSet<_> = KESSOKU_BAND_TEXTURES
            .iter()
            .map(|(name, _)| *name)
            .collect();
        let mut kessoku_referenced = std::collections::BTreeSet::new();
        for (_name, bytes) in KESSOKU_BAND_THEMES {
            let text = std::str::from_utf8(bytes).unwrap();
            for piece in text.split("Theme - Kessoku Band/").skip(1) {
                let texture = piece.split('"').next().unwrap();
                kessoku_referenced.insert(texture.strip_suffix(".png").unwrap_or(texture));
            }
            for piece in text.split("Theme - Velocity/").skip(1) {
                let texture = piece.split('"').next().unwrap();
                let stem = texture.strip_suffix(".png").unwrap_or(texture);
                for variant in [
                    format!("{stem}.png"),
                    format!("{stem}@2x.png"),
                    format!("{stem}@3x.png"),
                ] {
                    assert!(names.contains(variant.as_str()), "{variant} is not bundled");
                }
            }
        }
        assert_eq!(kessoku_referenced.len(), 12);
        for stem in kessoku_referenced {
            for variant in [
                format!("{stem}.png"),
                format!("{stem}@2x.png"),
                format!("{stem}@3x.png"),
            ] {
                assert!(
                    kessoku_names.contains(variant.as_str()),
                    "{variant} is not bundled"
                );
            }
        }
    }
}
