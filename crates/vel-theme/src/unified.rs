//! Unified `.velocity-theme` format: one declarative JSON file describing both
//! window chrome (`ui`) and editor syntax highlighting (`editor`), with shared
//! palette `variables`, automatic inheritance, and partial override merging.
use crate::{Appearance, Error};
use serde_json::{Map, Value, json};

/// A merged, expanded unified theme ready to feed Velocity's theme and color-scheme engines.
#[derive(Debug, Clone)]
pub struct UnifiedTheme {
    /// Display name (from `"name"` or filename stem).
    pub name: String,
    /// Optional author metadata.
    pub author: Option<String>,
    /// Declared or inferred appearance (`dark` or `light`).
    pub appearance: Option<Appearance>,
    /// Optional file icon mapping filename (e.g. `"My Pack.sublime-file-icons"`).
    pub file_icons: Option<String>,
    /// Synthesized `.sublime-theme` JSON source for `vel-theme`.
    pub theme_json: String,
    /// Synthesized `.sublime-color-scheme` JSON source for `vel-color-scheme`.
    pub scheme_json: String,
}

/// Parses and merges one or more `.velocity-theme` layers (lowest to highest priority)
/// into a unified theme producing both UI theme JSON and editor color-scheme JSON.
pub fn compile_layers<'a>(
    filename: &str,
    layers: impl IntoIterator<Item = &'a str>,
) -> Result<UnifiedTheme, Error> {
    let default_name = filename
        .rsplit('/')
        .next()
        .unwrap_or(filename)
        .trim_end_matches(".velocity-theme")
        .to_owned();

    let mut name: Option<String> = None;
    let mut author: Option<String> = None;
    let mut appearance: Option<Appearance> = None;
    let mut extends: Option<String> = None;
    let mut file_icons: Option<String> = None;
    let mut shared_vars = Map::new();
    let mut ui_vars = Map::new();
    let mut ui_rules: Vec<Value> = Vec::new();
    let mut editor_vars = Map::new();
    let mut editor_globals = Map::new();
    let mut editor_rules: Vec<Value> = Vec::new();
    let mut inherit_editor_rules = true;
    let mut saw_layer = false;

    for source in layers {
        saw_layer = true;
        let doc = vel_config::json::Document::parse(source).map_err(Error::Format)?;
        let obj = doc
            .value
            .as_object()
            .ok_or_else(|| Error::Format("unified theme root must be a JSON object".into()))?;

        if let Some(v) = obj.get("name") {
            let s = v
                .as_str()
                .ok_or_else(|| Error::Format("name must be a string".into()))?;
            if !s.is_empty() {
                name = Some(s.to_owned());
            }
        }
        if let Some(v) = obj.get("author") {
            let s = v
                .as_str()
                .ok_or_else(|| Error::Format("author must be a string".into()))?;
            if !s.is_empty() {
                author = Some(s.to_owned());
            }
        }
        if let Some(v) = obj.get("appearance") {
            let s = v
                .as_str()
                .ok_or_else(|| Error::Format("appearance must be \"dark\" or \"light\"".into()))?;
            appearance = Some(match s {
                "dark" => Appearance::Dark,
                "light" => Appearance::Light,
                other => {
                    return Err(Error::Format(format!(
                        "unknown appearance {other:?} (expected \"dark\" or \"light\")"
                    )));
                }
            });
        }
        if let Some(v) = obj.get("extends") {
            let s = v
                .as_str()
                .ok_or_else(|| Error::Format("extends must be a string".into()))?;
            if !s.is_empty() {
                extends = Some(s.to_owned());
            }
        }
        if let Some(v) = obj.get("file_icons") {
            let s = v
                .as_str()
                .ok_or_else(|| Error::Format("file_icons must be a string".into()))?;
            if !s.is_empty() {
                file_icons = Some(s.to_owned());
            }
        }
        if let Some(v) = obj.get("variables") {
            merge_string_map(&mut shared_vars, v, "variables")?;
        }
        if let Some(v) = obj.get("ui") {
            let ui = v
                .as_object()
                .ok_or_else(|| Error::Format("ui must be an object".into()))?;
            if let Some(vars) = ui.get("variables") {
                merge_string_map(&mut ui_vars, vars, "ui.variables")?;
            }
            if let Some(rules) = ui.get("rules") {
                extend_array(&mut ui_rules, rules, "ui.rules")?;
            }
        }
        if let Some(v) = obj.get("editor") {
            let editor = v
                .as_object()
                .ok_or_else(|| Error::Format("editor must be an object".into()))?;
            if let Some(inherit) = editor.get("inherit_rules") {
                inherit_editor_rules = inherit.as_bool().ok_or_else(|| {
                    Error::Format("editor.inherit_rules must be a boolean".into())
                })?;
            }
            if let Some(vars) = editor.get("variables") {
                merge_string_map(&mut editor_vars, vars, "editor.variables")?;
            }
            if let Some(globals) = editor.get("globals") {
                let map = globals
                    .as_object()
                    .ok_or_else(|| Error::Format("editor.globals must be an object".into()))?;
                for (k, val) in map {
                    editor_globals.insert(k.clone(), val.clone());
                }
            }
            if let Some(rules) = editor.get("rules") {
                extend_array(&mut editor_rules, rules, "editor.rules")?;
            }
        }
    }

    if !saw_layer {
        return Err(Error::Format(format!(
            "unified theme resource not found: {filename}"
        )));
    }

    // Infer appearance from bg/surface luminance when not explicitly declared.
    let inferred_appearance =
        appearance.or_else(|| infer_appearance(&shared_vars, &ui_vars, &editor_vars));
    let is_light = inferred_appearance == Some(Appearance::Light);

    // Build UI theme variables: shared variables overlaid by ui.variables.
    let mut final_ui_vars = shared_vars.clone();
    for (k, v) in &ui_vars {
        final_ui_vars.insert(k.clone(), v.clone());
    }
    // Derive convenience defaults for minimal custom themes.
    if !final_ui_vars.contains_key("surface")
        && let Some(bg) = final_ui_vars.get("bg").cloned()
    {
        final_ui_vars.insert("surface".into(), bg);
    }
    if !final_ui_vars.contains_key("accent")
        && let Some(blue) = final_ui_vars.get("blue").cloned()
    {
        final_ui_vars.insert("accent".into(), blue);
    }
    if !final_ui_vars.contains_key("focus")
        && let Some(accent) = final_ui_vars.get("accent").cloned()
    {
        final_ui_vars.insert("focus".into(), accent);
    }

    let base_extends = extends.unwrap_or_else(|| {
        if is_light {
            "Theme - Velocity/Velocity Light.sublime-theme".into()
        } else {
            "Theme - Velocity/Velocity.sublime-theme".into()
        }
    });

    let mut theme_obj = Map::new();
    theme_obj.insert("extends".into(), Value::String(base_extends));
    theme_obj.insert("variables".into(), Value::Object(final_ui_vars));
    if !ui_rules.is_empty() {
        theme_obj.insert("rules".into(), Value::Array(ui_rules));
    }
    let theme_json = Value::Object(theme_obj).to_string();

    // Build Editor color-scheme variables: defaults -> shared -> editor.variables.
    let mut final_editor_vars = default_editor_variables(is_light);
    for (k, v) in &shared_vars {
        final_editor_vars.insert(k.clone(), v.clone());
    }
    for (k, v) in &editor_vars {
        final_editor_vars.insert(k.clone(), v.clone());
    }
    if !shared_vars.contains_key("bg")
        && !editor_vars.contains_key("bg")
        && let Some(surface) = shared_vars.get("surface").cloned()
    {
        final_editor_vars.insert("bg".into(), surface);
    }
    // In unified themes, `line` is often used for UI chrome hairlines while `editor_line`
    // (or `editor.variables.line`) sets the editor's current-line highlight.
    if !editor_vars.contains_key("line")
        && let Some(editor_line) = shared_vars.get("editor_line").cloned()
    {
        final_editor_vars.insert("line".into(), editor_line);
    }

    let mut final_globals = default_editor_globals(is_light);
    for (k, v) in editor_globals {
        final_globals.insert(k, v);
    }

    let mut final_rules = if inherit_editor_rules {
        default_editor_rules()
    } else {
        Vec::new()
    };
    final_rules.extend(editor_rules);

    let display_name = name.unwrap_or(default_name);
    let mut scheme_obj = Map::new();
    scheme_obj.insert("name".into(), Value::String(display_name.clone()));
    if let Some(ref author) = author {
        scheme_obj.insert("author".into(), Value::String(author.clone()));
    }
    scheme_obj.insert("variables".into(), Value::Object(final_editor_vars));
    scheme_obj.insert("globals".into(), Value::Object(final_globals));
    scheme_obj.insert("rules".into(), Value::Array(final_rules));
    let scheme_json = Value::Object(scheme_obj).to_string();

    Ok(UnifiedTheme {
        name: display_name,
        author,
        appearance: inferred_appearance,
        file_icons,
        theme_json,
        scheme_json,
    })
}

fn merge_string_map(
    target: &mut Map<String, Value>,
    value: &Value,
    label: &str,
) -> Result<(), Error> {
    let map = value
        .as_object()
        .ok_or_else(|| Error::Format(format!("{label} must be an object")))?;
    for (k, v) in map {
        if !v.is_string() {
            return Err(Error::Format(format!("{label}.{k} must be a string")));
        }
        target.insert(k.clone(), v.clone());
    }
    Ok(())
}

fn extend_array(target: &mut Vec<Value>, value: &Value, label: &str) -> Result<(), Error> {
    let array = value
        .as_array()
        .ok_or_else(|| Error::Format(format!("{label} must be an array")))?;
    target.extend(array.iter().cloned());
    Ok(())
}

fn infer_appearance(
    shared: &Map<String, Value>,
    ui: &Map<String, Value>,
    editor: &Map<String, Value>,
) -> Option<Appearance> {
    let probe = editor
        .get("bg")
        .or_else(|| shared.get("bg"))
        .or_else(|| ui.get("surface"))
        .or_else(|| shared.get("surface"))
        .and_then(Value::as_str)?;
    let color = vel_color_scheme::Color::parse(probe, &Default::default()).ok()?;
    Some(if color.luminance() > 0.35 {
        Appearance::Light
    } else {
        Appearance::Dark
    })
}

fn default_editor_variables(light: bool) -> Map<String, Value> {
    let pairs: &[(&str, &str)] = if light {
        &[
            ("bg", "#ffffff"),
            ("fg", "#263743"),
            ("muted", "#607279"),
            ("blue", "#175c8a"),
            ("teal", "#176557"),
            ("green", "#416824"),
            ("amber", "#815409"),
            ("violet", "#69419b"),
            ("rose", "#8a375d"),
            ("red", "#a3312e"),
            ("selection", "#cfe0f1"),
            ("line", "#f0f3f6"),
            ("guide", "#e3e5e9"),
            ("border", "#cbd2d9"),
            ("find_bg", "#fbe38e"),
        ]
    } else {
        &[
            ("bg", "#14232e"),
            ("fg", "#e3ebee"),
            ("muted", "#8b9da5"),
            ("blue", "#83c5e8"),
            ("teal", "#7dd2c2"),
            ("green", "#a6ce8d"),
            ("amber", "#efc17b"),
            ("violet", "#c9acf1"),
            ("rose", "#e9a8c0"),
            ("red", "#ff9b93"),
            ("selection", "#304e63"),
            ("line", "#1d303d"),
            ("guide", "#253949"),
            ("border", "#486777"),
            ("find_bg", "#efc17b"),
        ]
    };
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), Value::String((*v).into())))
        .collect()
}

fn default_editor_globals(light: bool) -> Map<String, Value> {
    let find_fg = if light { "var(fg)" } else { "var(bg)" };
    let shadow = if light { "#0000001c" } else { "#00000038" };
    let value = json!({
        "background": "var(bg)",
        "foreground": "var(fg)",
        "caret": "var(blue)",
        "invisibles": "color(var(muted) alpha(0.6))",
        "line_highlight": "var(line)",
        "selection": "var(selection)",
        "selection_foreground": "var(fg)",
        "selection_border": "var(border)",
        "inactive_selection": "color(var(selection) alpha(0.6))",
        "inactive_selection_foreground": "var(fg)",
        "misspelling": "var(red)",
        "fold_marker": "var(muted)",
        "accent": "var(blue)",
        "gutter": "var(bg)",
        "gutter_foreground": "var(muted)",
        "find_highlight": if light { "var(find_bg)" } else { "var(amber)" },
        "find_highlight_foreground": find_fg,
        "minimap_border": "var(border)",
        "rulers": "var(border)",
        "guide": "var(guide)",
        "active_guide": "var(border)",
        "stack_guide": "var(border)",
        "brackets_options": "underline",
        "brackets_foreground": "var(blue)",
        "bracket_contents_options": "underline",
        "bracket_contents_foreground": "var(teal)",
        "tags_options": "stippled_underline",
        "tags_foreground": "var(violet)",
        "shadow": shadow,
        "shadow_width": 6,
        "line_diff_added": "var(green)",
        "line_diff_modified": "var(amber)",
        "line_diff_deleted": "var(red)"
    });
    value.as_object().expect("globals object").clone()
}

fn default_editor_rules() -> Vec<Value> {
    let rules = json!([
        {"name": "Comments", "scope": "comment, punctuation.definition.comment", "foreground": "var(muted)", "font_style": "italic"},
        {"name": "Keywords", "scope": "keyword, storage", "foreground": "var(violet)", "font_style": ""},
        {"name": "Operators", "scope": "keyword.operator, punctuation.separator, punctuation.terminator", "foreground": "var(fg)", "font_style": ""},
        {"name": "Strings", "scope": "string", "foreground": "var(green)", "font_style": ""},
        {"name": "Escapes and placeholders", "scope": "constant.character, constant.other.placeholder", "foreground": "var(amber)", "font_style": ""},
        {"name": "Numbers and constants", "scope": "constant, variable.other.constant", "foreground": "var(amber)", "font_style": ""},
        {"name": "Functions", "scope": "entity.name.function, variable.function, support.function", "foreground": "var(blue)", "font_style": ""},
        {"name": "Types", "scope": "entity.name.class, entity.name.struct, entity.name.enum, entity.name.union, entity.name.trait, entity.name.interface, entity.name.impl, entity.name.type, support.type, support.class", "foreground": "var(teal)", "font_style": ""},
        {"name": "Namespaces and modules", "scope": "entity.name.namespace, entity.name.module", "foreground": "var(teal)", "font_style": ""},
        {"name": "Names and attributes", "scope": "entity.name, entity.other.attribute-name", "foreground": "var(blue)", "font_style": ""},
        {"name": "Tags", "scope": "entity.name.tag, punctuation.definition.tag", "foreground": "var(violet)", "font_style": ""},
        {"name": "Variables", "scope": "variable", "foreground": "var(fg)", "font_style": ""},
        {"name": "Parameters", "scope": "variable.parameter", "foreground": "var(rose)", "font_style": ""},
        {"name": "Language values", "scope": "constant.language, variable.language, support.constant", "foreground": "var(rose)", "font_style": ""},
        {"name": "Builtins", "scope": "support", "foreground": "var(teal)", "font_style": ""},
        {"name": "Punctuation", "scope": "punctuation", "foreground": "var(fg)", "font_style": ""},
        {"name": "Headings", "scope": "markup.heading, entity.name.section", "foreground": "var(blue)", "font_style": "bold"},
        {"name": "Emphasis", "scope": "markup.italic", "foreground": "var(fg)", "font_style": "italic"},
        {"name": "Strong", "scope": "markup.bold", "foreground": "var(fg)", "font_style": "bold"},
        {"name": "Links", "scope": "markup.underline.link, markup.link", "foreground": "var(blue)", "font_style": "underline"},
        {"name": "Inline code", "scope": "markup.raw, markup.fenced_code, markup.inline.raw", "foreground": "var(green)", "font_style": ""},
        {"name": "Quotes and lists", "scope": "markup.quote, markup.list", "foreground": "var(teal)", "font_style": ""},
        {"name": "Inserted", "scope": "markup.inserted", "foreground": "var(green)", "font_style": ""},
        {"name": "Deleted", "scope": "markup.deleted", "foreground": "var(red)", "font_style": ""},
        {"name": "Changed", "scope": "markup.changed", "foreground": "var(amber)", "font_style": ""},
        {"name": "Deprecated", "scope": "invalid.deprecated", "foreground": "var(rose)", "font_style": "stippled_underline"},
        {"name": "Invalid", "scope": "invalid.illegal", "foreground": "var(red)", "font_style": "squiggly_underline"}
    ]);
    rules.as_array().expect("rules array").clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Palette, Resource, load_resources};
    use vel_color_scheme::ColorScheme;

    #[test]
    fn minimal_unified_theme_compiles_both_ui_and_editor() {
        let unified = compile_layers(
            "Midnight.velocity-theme",
            [r##"// Custom dark theme
            {
                "name": "Midnight",
                "appearance": "dark",
                "variables": {
                    "bg": "#10141c",
                    "surface": "#0b0e14",
                    "fg": "#d8dee9",
                    "blue": "#88c0d0",
                }
            }"##],
        )
        .unwrap();
        assert_eq!(unified.name, "Midnight");
        assert_eq!(unified.appearance, Some(Appearance::Dark));

        let scheme = ColorScheme::parse(&unified.scheme_json).unwrap();
        assert_eq!(scheme.name, "Midnight");
        assert_eq!(
            scheme.globals.color("background"),
            Some(vel_color_scheme::Color::rgb(0x10, 0x14, 0x1c))
        );
        let base_dark = include_str!(
            "../../velocity/resources/Packages/Theme - Velocity/Velocity.sublime-theme"
        );
        let palette = Palette::from_scheme(&scheme);
        let theme = load_resources(
            &[
                Resource {
                    path: "Packages/Theme - Velocity/Velocity.sublime-theme",
                    contents: base_dark,
                },
                Resource {
                    path: "Packages/Themes/Midnight.velocity-theme",
                    contents: &unified.theme_json,
                },
            ],
            "Midnight.velocity-theme",
            &palette,
        )
        .unwrap();
        assert_eq!(theme.appearance(), Some(Appearance::Dark));
    }

    #[test]
    fn partial_override_layer_merges_variables_globals_and_rules() {
        let base = r##"{
            "name": "Demo",
            "appearance": "light",
            "variables": {"bg": "#ffffff", "fg": "#202020", "blue": "#0055aa"}
        }"##;
        let user = r##"{
            "variables": {"bg": "#fdf6e3"},
            "editor": {
                "rules": [{"scope": "comment", "foreground": "#93a1a1"}]
            }
        }"##;
        let unified = compile_layers("Demo.velocity-theme", [base, user]).unwrap();
        assert_eq!(unified.appearance, Some(Appearance::Light));
        let scheme = ColorScheme::parse(&unified.scheme_json).unwrap();
        assert_eq!(
            scheme.globals.color("background"),
            Some(vel_color_scheme::Color::rgb(0xfd, 0xf6, 0xe3))
        );
    }
}
