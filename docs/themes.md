# Velocity Unified Themes

Velocity unifies window chrome (title bar, tab strip, sidebar, status bar, panels, popups, menus, and the Settings window) and editor syntax highlighting into a single **Theme**.

## Built-in Themes

Velocity ships with 15 cohesive themes (8 dark, 7 light):

| Theme | Appearance | Notes |
| --- | --- | --- |
| Velocity | Dark | Default blue-grey dark UI & syntax palette |
| Velocity Light | Light | Default crisp neutral light UI & syntax palette |
| Catppuccin Mocha | Dark | Soft pastel dark palette (MIT) |
| Catppuccin Latte | Light | Soft warm light palette (MIT) |
| Gruvbox Dark | Dark | Warm retro dark palette (MIT) |
| Gruvbox Light | Light | Warm paper retro light palette (MIT) |
| Kessoku · Bocchi Pink (波奇粉) | Light | Bocchi the Rock! Hitori Gotoh palette & artwork |
| Kessoku · Kita Red (喜多红) | Dark | Bocchi the Rock! Ikuyo Kita palette & artwork |
| Kessoku · Nijika Gold (虹夏金) | Light | Bocchi the Rock! Nijika Ijichi palette & artwork |
| Kessoku · Ryo Blue (山田凉蓝) | Dark | Bocchi the Rock! Ryo Yamada palette & artwork |
| Nord | Dark | Arctic blue-grey dark palette (MIT) |
| One Dark | Dark | Atom One Dark palette (MIT) |
| One Light | Light | Atom One Light palette (MIT) |
| Tokyo Night | Dark | Deep indigo dark palette (MIT) |
| Tokyo Night Light | Light | Clean daylight palette (MIT) |

Choose a theme from **Preferences > Theme…**, **Settings > Appearance**, or the Command Palette (**UI: Select Theme**). When **Theme** is set to **Automatic**, Velocity follows the operating system's appearance and applies your chosen **Light theme** and **Dark theme**.

---

## Custom Themes & Theme Packs (`Themes/` Folder)

Open your themes directory via **Preferences > Open Themes Folder** or **Settings > Appearance > Open Themes Folder**.

Velocity automatically discovers and hot-reloads themes placed in `Themes/` (no restart required):

1. **Single theme file**: `Themes/My Theme.velocity-theme`
2. **Theme folder pack**: `Themes/My Pack/My Pack.velocity-theme` alongside optional custom `.png` / `@2x.png` / `@3x.png` textures and `.sublime-file-icons` mappings
3. **Theme archive pack**: `Themes/My Pack.zip` or `Themes/My Pack.velocity-theme-pack` (a ZIP archive containing a `.velocity-theme` file and optional textures/icons; a single wrapping root folder inside the ZIP is normalized automatically)
4. **Sublime-compatible packages**: `.sublime-theme` and `.sublime-color-scheme` / `.tmTheme` packages placed in `Packages/` or `Installed Packages/` continue to load and automatically pair when their filenames share a stem (or when `.sublime-theme` sets `"color_scheme"`)

### `.velocity-theme` Format

A `.velocity-theme` file is lenient JSON (line comments `//`, block comments `/* */`, and trailing commas are supported).

#### Minimal Example

Because `.velocity-theme` automatically inherits Velocity's UI widget rules and semantic syntax rules, a complete custom theme only needs a palette:

```json
// Save as Themes/Midnight Ocean.velocity-theme
{
  "name": "Midnight Ocean",
  "author": "Your Name",
  "appearance": "dark",
  "variables": {
    "bg": "#111827",
    "surface": "#0b1120",
    "overlay": "#1f2937",
    "inset": "#090e1a",
    "fg": "#e5e7eb",
    "muted": "#9ca3af",
    "accent": "#60a5fa",
    "blue": "#60a5fa",
    "teal": "#2dd4bf",
    "green": "#4ade80",
    "amber": "#fbbf24",
    "violet": "#c084fc",
    "rose": "#f472b6",
    "red": "#f87171",
    "selection": "#334155",
    "editor_line": "#1e293b",
    "guide": "#1f2937",
    "border": "#374151",
    "focus": "#60a5fa",
    "on_focus": "#0b1120"
  }
}
```

#### Full Schema

```json
{
  "name": "My Theme",
  "author": "Author",
  "appearance": "dark",          // "dark" | "light" (inferred from bg/surface if omitted)
  "extends": "Theme - Velocity/Velocity.sublime-theme", // optional base UI theme
  "file_icons": "My Pack.sublime-file-icons",           // optional file icon mapping

  // Shared palette variables usable in both `ui` and `editor`
  "variables": { ... },

  // Optional UI chrome overrides
  "ui": {
    "variables": { ... },        // overrides `variables` for UI chrome only
    "rules": [ ... ]             // .sublime-theme widget rules
  },

  // Optional editor color scheme overrides
  "editor": {
    "inherit_rules": true,       // set false to replace Velocity's default syntax rules completely
    "variables": { ... },        // overrides `variables` for the editor only
    "globals": { ... },          // .sublime-color-scheme globals (background, caret, selection, etc.)
    "rules": [ ... ]             // .sublime-color-scheme scope rules
  }
}
```

### Customizing an Existing Theme

Run **Preferences > Customize Theme…** (or click **Customize Theme…** in **Settings > Appearance**). Velocity opens the active theme's base definition on the left and a personal override file on the right (`Themes/<Theme>.velocity-theme` for unified themes, or `Packages/User/<Theme>.sublime-theme` for Sublime themes). Overrides merge by filename — only specify the variables, globals, or rules you want to change.

### Legacy `color_scheme` JSON Compatibility

By default, `"color_scheme"`, `"dark_color_scheme"`, and `"light_color_scheme"` are set to `"auto"`, which follows the active unified theme. If you explicitly set one of these keys in `Preferences.sublime-settings` (or in syntax-specific / project settings) to a `.sublime-color-scheme` or `.tmTheme`, Velocity honors that override.
